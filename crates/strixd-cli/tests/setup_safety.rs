//! CLI-level regression tests for `strixd setup` safety (issue #269):
//! fake PATH shims are never executed and a hostile `$USER` never
//! appears unquoted or as a shell command.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "strixd-setup-safety-{label}-{}-{nonce}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_shim(dir: &Path, name: &str, log: &Path) {
    let staged = dir.join(format!("{name}.tmp"));
    fs::write(
        &staged,
        format!(
            "#!/bin/sh\nprintf '%s\\n' '{name}' >> '{}'\nexit 0\n",
            log.display()
        ),
    )
    .expect("write shim");
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    fs::rename(&staged, dir.join(name)).expect("publish shim");
}

#[test]
fn setup_dry_run_ignores_hostile_user_and_never_executes_path_shims() {
    let root = TempRoot::new("dry-run");
    let fake_bin = root.path.join("bin");
    let log = root.path.join("shim.log");
    fs::create_dir_all(&fake_bin).expect("fake bin dir");
    for name in ["tee", "modprobe", "usermod"] {
        write_shim(&fake_bin, name, &log);
    }
    let output = Command::new(env!("CARGO_BIN_EXE_strixd"))
        .arg("setup")
        .env_clear()
        .env("PATH", &fake_bin)
        .env("HOME", &root.path)
        .env("USER", "ops user; rm -rf /")
        .output()
        .expect("run setup dry-run");
    assert!(
        output.status.success(),
        "dry-run failed: status={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains("ops user") && !stderr.contains("ops user"),
        "hostile USER must not be trusted/printed: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stdout.contains("; rm -rf /"),
        "hostile shell text leaked into dry-run: {stdout}"
    );
    assert!(
        stdout.contains("/usr/sbin/usermod -aG render,video"),
        "dry-run must print the absolute trusted usermod command: {stdout}"
    );
    assert!(
        !stdout.contains("'/usr/sbin/usermod'"),
        "absolute program path stays bare: {stdout}"
    );
    assert!(
        !stdout.contains("'/usr/bin/tee'")
            && stdout.contains("/usr/bin/tee /etc/modprobe.d/strixd-ttm.conf"),
        "dry-run must print the absolute trusted tee command: {stdout}"
    );
    assert!(
        !log.exists(),
        "fake PATH shims must never execute: {}",
        log.display()
    );
}

#[test]
fn setup_apply_with_fake_path_fails_before_executing_any_shim() {
    let root = TempRoot::new("apply-fail");
    let fake_bin = root.path.join("bin");
    let log = root.path.join("shim.log");
    fs::create_dir_all(&fake_bin).expect("fake bin dir");
    for name in ["tee", "modprobe", "usermod"] {
        write_shim(&fake_bin, name, &log);
    }
    for sudo_user in [None, Some("ops user; rm -rf /")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_strixd"));
        command
            .args(["setup", "--apply"])
            .env_clear()
            .env("PATH", &fake_bin)
            .env("HOME", &root.path)
            .env("USER", "operator");
        if let Some(sudo_user) = sudo_user {
            command.env("SUDO_USER", sudo_user);
        }
        let output = command.output().expect("run setup --apply");
        assert!(
            !output.status.success(),
            "apply without a validated root target must fail"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stdout.contains("Running:") && !stderr.contains("Running:"),
            "no command may run: stdout={stdout} stderr={stderr}"
        );
        assert!(
            !stdout.contains("ops user") && !stderr.contains("ops user"),
            "hostile SUDO_USER must not be trusted/printed: {stderr}"
        );
        assert!(
            stderr.contains("setup --apply") || stderr.contains("SUDO_USER"),
            "error should explain why apply refused: {stderr}"
        );
        assert!(
            !log.exists(),
            "fake PATH shims must never execute: {}",
            log.display()
        );
    }
}
