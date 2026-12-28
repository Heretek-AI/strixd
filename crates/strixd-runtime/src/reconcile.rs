//! Boot-time cleanup of verified orphaned Engine processes (#239).
//!
//! Persisted `Slot` rows left live by a previous daemon are
//! reconciled to `failed` with their DB `pid` cleared; the returned
//! pre-reconcile rows still carry the stale PID so this module can
//! verify and terminate the actual Engine process. Verification is
//! deliberately conservative: the process must be a process-group
//! leader with either our explicit `STRXD_SLOT_OWNER` marker in
//! `/proc/<pid>/environ`, or a matching Engine/runtime command line.
//! Unrelated PIDs (including reused PIDs) are never signalled.

use std::path::Path;

use strixd_store::SlotRecord;

use crate::supervisor::{container_remove, send_signal, send_signal_pid};

/// Marker environment variable injected into every spawned Engine/
/// runtime child so boot reconciliation can prove process identity
/// before signalling a stale PID.
pub(crate) const SLOT_OWNER_ENV: &str = "STRXD_SLOT_OWNER";

/// Outcome of one boot-time orphan reconciliation pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrphanCleanup {
    /// Stale PIDs verified as strixd Engine processes and signalled.
    pub killed: Vec<u32>,
    /// Stale PIDs left untouched because identity verification failed.
    pub skipped: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VerifiedOrphan {
    Native,
    Container { runtime: String, name: String },
}

fn engine_binary_names(engine: &str) -> &'static [&'static str] {
    match engine {
        "libosmos" => &["osmos-api"],
        "project-maya" => &["maya.sh"],
        "gufo" => &["gufo"],
        "crucible-strix-halo" => &["crucible"],
        "llama-cpp" => &["llama-server"],
        _ => &[],
    }
}

fn read_proc_file(pid: u32, name: &str) -> Option<Vec<u8>> {
    std::fs::read(format!("/proc/{pid}/{name}")).ok()
}

fn stat_pgrp(stat: &str) -> Option<u32> {
    // `pid (comm) state ppid pgrp ...`: comm may contain spaces or
    // parentheses, so split after the LAST ')'.
    let end_comm = stat.rfind(')')?;
    stat[end_comm + 1..]
        .split_whitespace()
        .nth(2)
        .and_then(|field| field.parse::<u32>().ok())
}

fn is_process_group_leader(pid: u32) -> bool {
    let Some(stat) = read_proc_file(pid, "stat") else {
        return false;
    };
    stat_pgrp(&String::from_utf8_lossy(&stat)) == Some(pid)
}

fn has_owner_marker(pid: u32, record: &SlotRecord) -> bool {
    let expected = format!("{}:{}", record.id, record.engine);
    let Some(environ) = read_proc_file(pid, "environ") else {
        return false;
    };
    environ.split(|byte| *byte == 0).any(|entry| {
        entry
            .strip_prefix(format!("{SLOT_OWNER_ENV}=").as_bytes())
            .is_some_and(|value| value == expected.as_bytes())
    })
}

fn arg_basename(arg: &str) -> Option<&str> {
    Path::new(arg).file_name().and_then(std::ffi::OsStr::to_str)
}

fn verify_cmdline(record: &SlotRecord, pid: u32) -> Option<VerifiedOrphan> {
    let raw = read_proc_file(pid, "cmdline")?;
    let args: Vec<&str> = raw
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| std::str::from_utf8(arg).ok())
        .collect::<Option<Vec<_>>>()?;
    let first = args.first().copied()?;
    let first_base = arg_basename(first).unwrap_or(first);
    if matches!(first_base, "podman" | "docker") {
        let name = crate::adapters::sanitize_slot_name(&record.id);
        let has_run = args.contains(&"run");
        let has_network = args.contains(&"--network=host");
        let has_kfd = args.contains(&"--device=/dev/kfd");
        let has_dri = args.contains(&"--device=/dev/dri");
        let expected_name_arg = format!("--name={name}");
        let has_name = args
            .windows(2)
            .any(|window| window[0] == "--name" && window[1] == name)
            || args.iter().any(|arg| *arg == expected_name_arg);
        if has_run && has_network && has_kfd && has_dri && has_name {
            return Some(VerifiedOrphan::Container {
                runtime: first_base.to_string(),
                name,
            });
        }
        return None;
    }
    let binaries = engine_binary_names(&record.engine);
    if binaries.is_empty() {
        return None;
    }
    let matches_binary = args
        .iter()
        .any(|arg| arg_basename(arg).is_some_and(|base| binaries.contains(&base)));
    let has_host = args.contains(&"--host");
    let has_port = args.contains(&"--port");
    (matches_binary && has_host && has_port).then_some(VerifiedOrphan::Native)
}

fn verify_orphan(record: &SlotRecord, pid: u32) -> Option<VerifiedOrphan> {
    if pid <= 1 || pid == std::process::id() {
        return None;
    }
    if !Path::new(&format!("/proc/{pid}")).exists() {
        return None;
    }
    if has_owner_marker(pid, record) {
        // Marker is authoritative; container-vs-native shape still
        // determines whether the container runtime cleanup runs.
        let raw = read_proc_file(pid, "cmdline")?;
        let first = raw.split(|byte| *byte == 0).next()?;
        let first = String::from_utf8_lossy(first);
        let first_base = arg_basename(&first).unwrap_or(&first);
        return Some(if matches!(first_base, "podman" | "docker") {
            VerifiedOrphan::Container {
                runtime: first_base.to_string(),
                name: crate::adapters::sanitize_slot_name(&record.id),
            }
        } else {
            VerifiedOrphan::Native
        });
    }
    verify_cmdline(record, pid)
}

async fn wait_pid_gone(pid: u32) {
    for _ in 0..30 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Verifies each stale row's PID via `/proc` and terminates only
/// verified strixd Engine processes (process-group SIGKILL plus
/// container removal when applicable). Returns killed/skipped PIDs.
pub async fn reconcile_orphan_slot_pids(rows: &[SlotRecord]) -> OrphanCleanup {
    let mut outcome = OrphanCleanup::default();
    for record in rows {
        let Some(pid) = record.pid else {
            continue;
        };
        let Some(verified) = verify_orphan(record, pid) else {
            outcome.skipped.push(pid);
            tracing::warn!(
                slot_id = %record.id,
                pid,
                engine = %record.engine,
                "stale slot pid failed /proc identity verification; not killing"
            );
            continue;
        };
        let signalled = if is_process_group_leader(pid) {
            send_signal(pid, "-KILL").await
        } else {
            // Older daemon builds spawned children in the daemon's
            // process group; signal only the verified PID itself so
            // we never signal an unrelated group.
            send_signal_pid(pid, "-KILL").await
        };
        if let VerifiedOrphan::Container { runtime, name } = &verified {
            let _ = container_remove(runtime, name).await;
        }
        wait_pid_gone(pid).await;
        if signalled {
            outcome.killed.push(pid);
            tracing::warn!(
                slot_id = %record.id,
                pid,
                "killed verified orphaned Engine process from previous daemon run"
            );
        } else {
            outcome.skipped.push(pid);
            tracing::warn!(
                slot_id = %record.id,
                pid,
                "verified orphaned Engine process could not be signalled"
            );
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, engine: &str, pid: u32) -> SlotRecord {
        SlotRecord {
            id: id.to_string(),
            recipe_id: "recipes/test".to_string(),
            engine: engine.to_string(),
            state: "running".to_string(),
            pinned: false,
            estimated_ram_bytes: 1024,
            pid: Some(pid),
            last_used_at_unix_ms: 1_700_000_000_000,
            created_at: 1_700_000_000_000,
            failure_reason: None,
        }
    }

    fn spawn_group_leader(
        program: &std::path::Path,
        args: &[&str],
        extra_env: &[(String, String)],
    ) -> tokio::process::Child {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .envs(extra_env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        command.spawn().expect("spawn test process")
    }

    fn wait_pid_alive(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    #[tokio::test]
    async fn kills_verified_marked_orphan_and_spares_unrelated_pid() {
        let dir = std::env::temp_dir().join(format!(
            "strixd-reconcile-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let fake_engine = dir.join("llama-server");
        std::fs::write(&fake_engine, "#!/bin/sh\nsleep 30\n").expect("write fake engine");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&fake_engine)
                .expect("metadata")
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&fake_engine, permissions).expect("chmod");
        }
        let mut orphan = spawn_group_leader(
            &fake_engine,
            &["--host", "127.0.0.1", "--port", "1"],
            &[
                (
                    SLOT_OWNER_ENV.to_string(),
                    "slot-orphan:llama-cpp".to_string(),
                ),
                (
                    "PATH".to_string(),
                    std::env::var("PATH").unwrap_or_default(),
                ),
            ],
        );
        let orphan_pid = orphan.id().expect("orphan pid");
        let mut unrelated = spawn_group_leader(
            Path::new("/bin/sleep"),
            &["30"],
            &[("PATH".to_string(), "/usr/bin:/bin".to_string())],
        );
        let unrelated_pid = unrelated.id().expect("unrelated pid");
        // Wait for the freshly spawned script to finish exec'ing so
        // /proc/<pid>/{cmdline,environ} are populated (a real orphan
        // from a crashed daemon was exec'd long ago).
        let orphan_record = record("slot-orphan", "llama-cpp", orphan_pid);
        let ready_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !(has_owner_marker(orphan_pid, &orphan_record)
            && is_process_group_leader(orphan_pid)
            && read_proc_file(orphan_pid, "cmdline").is_some_and(|cmdline| !cmdline.is_empty()))
            && tokio::time::Instant::now() < ready_deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let outcome = reconcile_orphan_slot_pids(&[
            orphan_record,
            record("slot-unrelated", "llama-cpp", unrelated_pid),
            record("slot-null", "llama-cpp", 0),
        ])
        .await;
        assert!(
            outcome.killed.contains(&orphan_pid),
            "verified orphan must be killed: {outcome:?}"
        );
        assert!(
            outcome.skipped.contains(&unrelated_pid),
            "unrelated pid must be skipped: {outcome:?}"
        );
        // This test is the orphan's parent, so reap it before asserting
        // the PID is gone (production orphans are reaped by init).
        let _ = orphan.wait().await;
        assert!(
            !wait_pid_alive(orphan_pid),
            "orphan pid {orphan_pid} must be gone"
        );
        assert!(
            wait_pid_alive(unrelated_pid),
            "unrelated pid {unrelated_pid} must still be alive"
        );
        // Cleanup: kill the unrelated test process.
        let _ = unrelated.kill().await;
        let _ = unrelated.wait().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stat_pgrp_handles_comm_with_spaces_and_parentheses() {
        assert_eq!(stat_pgrp("42 (foo bar) S 1 42 42 0 -1"), Some(42));
        assert_eq!(stat_pgrp("7 (weird) name) S 1 9 7"), Some(9));
        assert_eq!(stat_pgrp("malformed"), None);
    }
}
