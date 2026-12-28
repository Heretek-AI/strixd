use super::*;
use strixd_core::{Engine, ExecutionMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::adapters::{LaunchCommand, llama_cpp_adapter};

fn slot() -> Slot {
    Slot {
        id: "slot-test".to_string(),
        recipe_id: "test/model".to_string(),
        engine: Engine::LlamaCpp,
        state: SlotState::Pending,
        pinned: false,
        estimated_ram_bytes: 1024,
        pid: None,
        last_used_at_unix_ms: 1_700_000_000_000,
        stalled: false,
        requests_served: 0,
        requests_failed: 0,
        last_ttft_ms: None,
        failure_reason: None,
    }
}

fn command(program: &str, args: &[&str]) -> LaunchCommand {
    LaunchCommand {
        program: program.to_string(),
        args: args.iter().map(|arg| (*arg).to_string()).collect(),
        env: Vec::new(),
        mode: ExecutionMode::Native,
        container_image: None,
        container_name: None,
    }
}

async fn spawn_health_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind health");
    let addr = listener.local_addr().expect("health addr");
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = socket.flush().await;
            });
        }
    });
    (format!("http://{addr}/health"), handle)
}

fn closed_health_url() -> String {
    // Port 1 on loopback refuses connections on any normal host;
    // the supervisor must time out quickly and kill the child.
    "http://127.0.0.1:1/health".to_string()
}

async fn pid_gone(pid: u32) -> bool {
    for _ in 0..50 {
        if std::fs::metadata(format!("/proc/{pid}")).is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

const ENV_CANARY_CHILD_TOKEN: &str = "STRXD_ENV_CANARY_CHILD_TOKEN";

async fn child_env_probe() {
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let mut launch_command = command("/usr/bin/env", &[]);
    launch_command
        .env
        .push(("LAUNCH_ENV_ALLOWED".to_string(), "present".to_string()));
    let launch = SlotLaunch::new(slot(), launch_command, closed_health_url())
        .with_health(Duration::from_millis(200), Duration::from_millis(20));
    let _ = supervisor.start(launch).await;
    let lines = supervisor.log_lines();
    let joined = lines.join("\n");
    assert!(
        !joined.contains("canary-api-leak-0123456789"),
        "daemon STRIXD_API_KEYS leaked to child env: {joined}"
    );
    assert!(
        !joined.contains("canary-ui-leak-0123456789"),
        "daemon STRIXD_UI_TOKEN leaked to child env: {joined}"
    );
    assert!(
        !joined.contains("canary-host-secret"),
        "unrelated host env leaked to child env: {joined}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("PATH=") && line.len() > "PATH=".len()),
        "required PATH missing from child env: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line == "LAUNCH_ENV_ALLOWED=present"),
        "explicit launch.command.env missing: {lines:?}"
    );
}

#[tokio::test]
async fn child_env_clears_daemon_secrets_and_preserves_path() {
    if std::env::var_os(ENV_CANARY_CHILD_TOKEN).is_some() {
        child_env_probe().await;
        return;
    }
    let exe = std::env::current_exe().expect("current test executable");
    let output = new_std_command(&exe.to_string_lossy())
        .args([
            "--exact",
            "supervisor::tests::child_env_clears_daemon_secrets_and_preserves_path",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ENV_CANARY_CHILD_TOKEN, "1")
        .env("STRIXD_API_KEYS", "canary-api-leak-0123456789")
        .env("STRIXD_UI_TOKEN", "canary-ui-leak-0123456789")
        .env("UNRELATED_HOST_SECRET", "canary-host-secret")
        .output()
        .expect("spawn isolated child test");
    assert!(
        output.status.success(),
        "child env probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn log_ring_snapshot_tracks_sequence_after_wrap() {
    let mut ring = LogRing::default();
    for index in 0..500 {
        ring.push_line(format!("L{index}"));
    }
    let before = ring.snapshot();
    assert_eq!(before.next_seq, 500);
    assert_eq!(before.lines.len(), 500);
    ring.push_line("L500".to_string());
    let after = ring.snapshot();
    assert_eq!(after.next_seq, 501);
    assert_eq!(after.base_seq(), 1);
    assert_eq!(after.lines.len(), 500);
    assert_eq!(after.lines.last().map(String::as_str), Some("L500"));
    ring.clear_lines();
    ring.push_line("fresh".to_string());
    let cleared = ring.snapshot();
    assert_eq!(cleared.next_seq, 502);
    assert_eq!(cleared.base_seq(), 501);
    assert_eq!(cleared.lines, vec!["fresh".to_string()]);
}

#[tokio::test]
async fn lifecycle_start_captures_logs_and_stops_gracefully() {
    let (health_url, server) = spawn_health_server().await;
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    // `yes` is a coreutils binary spawned by argv (no shell); it
    // prints `y` lines until stopped, exercising the log pump.
    let launch = SlotLaunch::new(slot(), command("yes", &[]), health_url)
        .with_health(Duration::from_secs(5), Duration::from_millis(25));
    supervisor
        .start(launch)
        .await
        .expect("start yes under health");
    assert_eq!(supervisor.state(), Some(SlotState::Running));
    assert!(supervisor.is_running());
    assert_eq!(supervisor.adapter().engine(), Engine::LlamaCpp);
    let pid = supervisor
        .slot()
        .and_then(|s| s.pid)
        .expect("child pid recorded");
    assert!(
        std::fs::metadata(format!("/proc/{pid}")).is_ok(),
        "child alive"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let lines = supervisor.log_lines();
        if lines.iter().any(|line| line == "y") {
            break;
        }
        assert!(Instant::now() < deadline, "log pump never delivered a line");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let started = Instant::now();
    supervisor.stop().await.expect("stop");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "stop took {:?}",
        started.elapsed()
    );
    assert_eq!(supervisor.state(), Some(SlotState::Stopped));
    assert!(!supervisor.is_running());
    assert!(pid_gone(pid).await, "child pid {pid} must be reaped");
    // Stopping again is a no-op success.
    supervisor.stop().await.expect("idempotent stop");
    server.abort();
}

#[tokio::test]
async fn sleep_child_reaches_running_via_sleep_argv() {
    // `sleep 30` by argv (not a shell) held by the health server.
    let (health_url, server) = spawn_health_server().await;
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = SlotLaunch::new(slot(), command("sleep", &["30"]), health_url)
        .with_health(Duration::from_secs(5), Duration::from_millis(25));
    supervisor.start(launch).await.expect("start sleep");
    assert_eq!(supervisor.state(), Some(SlotState::Running));
    assert!(supervisor.is_running());
    supervisor.stop().await.expect("stop sleep");
    assert_eq!(supervisor.state(), Some(SlotState::Stopped));
    server.abort();
}

#[tokio::test]
async fn stop_with_drifted_state_forces_stopped_after_confirmed_exit() {
    // S-06 forced path at the real call site: drift the record
    // to Pending (illegal -> Stopping and -> Stopped) while the
    // child is live; stop() must still terminate/reap the child
    // and land on Stopped via the confirmed-cleanup force.
    let (health_url, server) = spawn_health_server().await;
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = SlotLaunch::new(slot(), command("sleep", &["30"]), health_url)
        .with_health(Duration::from_secs(5), Duration::from_millis(25));
    supervisor.start(launch).await.expect("start sleep");
    let pid = supervisor.slot().and_then(|s| s.pid).expect("pid recorded");
    if let Some(record) = supervisor.slot.as_mut() {
        record.state = SlotState::Pending;
    }
    supervisor
        .stop()
        .await
        .expect("drifted stop still confirms");
    assert_eq!(supervisor.state(), Some(SlotState::Stopped));
    assert!(pid_gone(pid).await, "child pid {pid} must be reaped");
    server.abort();
}

#[tokio::test]
async fn dropping_spawned_child_kills_it() {
    let launch = SlotLaunch::new(
        slot(),
        command("sleep", &["30"]),
        "http://127.0.0.1:1/health".to_string(),
    );
    let child = build_spawn_command(&launch).spawn().expect("spawn sleep");
    let pid = child.id().expect("pid");
    drop(child);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let alive = std::path::Path::new(&format!("/proc/{pid}")).exists();
    let _ = new_tokio_command("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .await;
    assert!(!alive, "T02-11: dropping Child left pid {pid} alive");
}

#[tokio::test]
async fn dropping_supervisor_kills_process_group_and_grandchild() {
    let (health_url, server) = spawn_health_server().await;
    let dir = std::env::temp_dir().join(format!(
        "strixd-supervisor-group-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let pidfile = dir.join("grandchild.pid");
    let script = format!("sleep 30 & echo $! > '{}'; wait", pidfile.display());
    let launch = SlotLaunch::new(slot(), command("sh", &["-c", &script]), health_url)
        .with_health(Duration::from_secs(5), Duration::from_millis(25));
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    supervisor.start(launch).await.expect("start sh");
    let child_pid = supervisor.slot().and_then(|s| s.pid).expect("child pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    let grandchild_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "grandchild pidfile missing");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(std::path::Path::new(&format!("/proc/{grandchild_pid}")).exists());
    drop(supervisor);
    assert!(
        pid_gone(child_pid).await,
        "child pid {child_pid} must be gone after supervisor drop"
    );
    assert!(
        pid_gone(grandchild_pid).await,
        "grandchild pid {grandchild_pid} must be gone after process-group kill"
    );
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn health_failure_kills_child_and_marks_failed() {
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = SlotLaunch::new(slot(), command("sleep", &["30"]), closed_health_url())
        .with_health(Duration::from_millis(300), Duration::from_millis(25));
    let error = supervisor
        .start(launch)
        .await
        .expect_err("closed health port must fail the launch");
    assert!(
        matches!(&error, RuntimeError::HealthTimeout { url, timeout_secs }
            if url == &closed_health_url() && *timeout_secs == 0),
        "got {error:?}"
    );
    assert_eq!(supervisor.state(), Some(SlotState::Failed));
    assert!(!supervisor.is_running());
    let pid = supervisor.slot().and_then(|s| s.pid).expect("pid recorded");
    assert!(
        pid_gone(pid).await,
        "failed child pid {pid} must not be orphaned"
    );
}

#[tokio::test]
async fn wait_health_reports_false_on_timeout() {
    let (health_url, server) = spawn_health_server().await;
    let supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    assert!(
        supervisor
            .wait_health(
                &health_url,
                Duration::from_secs(2),
                Duration::from_millis(25)
            )
            .await
    );
    assert!(
        !supervisor
            .wait_health(
                &closed_health_url(),
                Duration::from_millis(150),
                Duration::from_millis(25)
            )
            .await
    );
    server.abort();
}

/// Configurable fake upstream for layered readiness (S-04):
/// `/health` always 200, `/v1/models` serves `models_body`
/// after `models_delay`, chat completions serve `chat_body`.
struct FakeUpstreamConfig {
    models_body: String,
    models_delay: Duration,
    chat_body: String,
}

async fn spawn_fake_upstream(config: FakeUpstreamConfig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake upstream");
    let addr = listener.local_addr().expect("fake upstream addr");
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let models_body = config.models_body.clone();
            let models_delay = config.models_delay;
            let chat_body = config.chat_body.clone();
            tokio::spawn(async move {
                let request = read_http_request(&mut socket).await;
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                let (status, body) = if path.starts_with("/v1/models") {
                    if !models_delay.is_zero() {
                        tokio::time::sleep(models_delay).await;
                    }
                    ("200 OK", models_body)
                } else if path.starts_with("/v1/chat/completions") {
                    ("200 OK", chat_body)
                } else {
                    ("200 OK", "ok".to_string())
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}

/// Reads one HTTP request (headers + `Content-Length` body)
/// with a bounded wait, returning what arrived.
async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buffer: Vec<u8> = Vec::new();
    let read_more = async {
        let mut chunk = [0_u8; 1024];
        loop {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    buffer.extend_from_slice(&chunk[..count]);
                    let text = String::from_utf8_lossy(&buffer);
                    if let Some(header_end) = text.find("\r\n\r\n") {
                        let content_length: usize = text[..header_end]
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buffer.len() >= header_end + 4 + content_length {
                            break;
                        }
                    }
                }
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), read_more).await;
    String::from_utf8_lossy(&buffer).to_string()
}

const MODELS_OK: &str = r#"{"object":"list","data":[{"id":"fixture-model","object":"model"}]}"#;
const CHAT_GARBAGE: &str = r#"{"choices":[{"message":{"role":"assistant","content":""}}]}"#;
const CHAT_OK: &str =
    r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"pong"}}]}"#;

fn readiness_launch(base: &str, timeout: Duration) -> SlotLaunch {
    SlotLaunch::new(slot(), command("sleep", &["30"]), format!("{base}/health"))
        .with_health(timeout, Duration::from_millis(25))
        .with_readiness(Some(format!("{base}/v1/models")))
        .with_sentinel_timeout(Duration::from_secs(2))
}

#[tokio::test]
async fn readiness_empty_models_fails_and_reaps_child() {
    let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
        models_body: r#"{"object":"list","data":[]}"#.to_string(),
        models_delay: Duration::ZERO,
        chat_body: CHAT_OK.to_string(),
    })
    .await;
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = readiness_launch(&base, Duration::from_millis(700));
    let error = supervisor
        .start(launch)
        .await
        .expect_err("empty models list must fail readiness");
    assert!(
        matches!(&error, RuntimeError::ReadinessFailed { url, .. }
            if url.ends_with("/v1/models")),
        "got {error:?}"
    );
    assert_eq!(supervisor.state(), Some(SlotState::Failed));
    let pid = supervisor.slot().and_then(|s| s.pid).expect("pid recorded");
    assert!(pid_gone(pid).await, "readiness-failed child must be reaped");
    server.abort();
}

#[tokio::test]
async fn readiness_garbage_models_body_fails() {
    let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
        models_body: "ok".to_string(),
        models_delay: Duration::ZERO,
        chat_body: CHAT_OK.to_string(),
    })
    .await;
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = readiness_launch(&base, Duration::from_millis(700));
    let error = supervisor
        .start(launch)
        .await
        .expect_err("garbage models body must fail readiness");
    assert!(
        matches!(&error, RuntimeError::ReadinessFailed { .. }),
        "got {error:?}"
    );
    assert_eq!(supervisor.state(), Some(SlotState::Failed));
    server.abort();
}

#[tokio::test]
async fn readiness_slow_but_correct_models_reach_running_via_warming() {
    // Slow-but-correct within budget => Running, and the
    // Warming transition is observable on the state sink
    // between Starting and Running (S-04).
    let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
        models_body: MODELS_OK.to_string(),
        models_delay: Duration::from_millis(400),
        chat_body: CHAT_OK.to_string(),
    })
    .await;
    let (state_tx, state_rx) = std::sync::mpsc::channel::<Slot>();
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = readiness_launch(&base, Duration::from_secs(5)).with_state_tx(state_tx);
    supervisor
        .start(launch)
        .await
        .expect("slow models must pass");
    assert_eq!(supervisor.state(), Some(SlotState::Running));
    let mut states = Vec::new();
    while let Ok(snapshot) = state_rx.try_recv() {
        states.push(snapshot.state);
    }
    let warming = states.iter().position(|state| *state == SlotState::Warming);
    let running = states.iter().position(|state| *state == SlotState::Running);
    assert!(
        warming.is_some_and(|index| running.is_some_and(|end| index < end)),
        "expected Starting -> Warming -> Running, got {states:?}"
    );
    supervisor.stop().await.expect("stop");
    server.abort();
}

#[tokio::test]
async fn sentinel_on_garbage_completion_fails_distinct_and_reaps() {
    let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
        models_body: MODELS_OK.to_string(),
        models_delay: Duration::ZERO,
        chat_body: CHAT_GARBAGE.to_string(),
    })
    .await;
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = readiness_launch(&base, Duration::from_secs(5)).with_sentinel(true);
    let error = supervisor
        .start(launch)
        .await
        .expect_err("garbage sentinel completion must fail");
    assert!(
        matches!(&error, RuntimeError::SentinelFailed { .. }),
        "got {error:?} (must be distinct from ReadinessFailed)"
    );
    assert_eq!(supervisor.state(), Some(SlotState::Failed));
    let pid = supervisor.slot().and_then(|s| s.pid).expect("pid recorded");
    assert!(pid_gone(pid).await, "sentinel-failed child must be reaped");
    server.abort();
}

#[tokio::test]
async fn sentinel_off_garbage_would_be_completion_still_running() {
    // Documented tradeoff (S-04): sentinel off (default) does
    // not probe completions at all — the same garbage chat
    // body is irrelevant and the slot runs.
    let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
        models_body: MODELS_OK.to_string(),
        models_delay: Duration::ZERO,
        chat_body: CHAT_GARBAGE.to_string(),
    })
    .await;
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = readiness_launch(&base, Duration::from_secs(5));
    supervisor
        .start(launch)
        .await
        .expect("sentinel off must reach Running");
    assert_eq!(supervisor.state(), Some(SlotState::Running));
    supervisor.stop().await.expect("stop");
    server.abort();
}

#[tokio::test]
async fn sentinel_on_coherent_completion_reaches_running() {
    let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
        models_body: MODELS_OK.to_string(),
        models_delay: Duration::ZERO,
        chat_body: CHAT_OK.to_string(),
    })
    .await;
    let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
    let launch = readiness_launch(&base, Duration::from_secs(5)).with_sentinel(true);
    supervisor
        .start(launch)
        .await
        .expect("coherent sentinel must pass");
    assert_eq!(supervisor.state(), Some(SlotState::Running));
    supervisor.stop().await.expect("stop");
    server.abort();
}

#[test]
fn models_and_sentinel_parsers_are_defensive() {
    assert_eq!(models_first_id(MODELS_OK).as_deref(), Some("fixture-model"));
    assert_eq!(models_first_id(r#"{"data":[{}]}"#).as_deref(), Some(""));
    for body in [
        "ok",
        "",
        "{}",
        r#"{"data":[]}"#,
        r#"{"data":{}}"#,
        r#"[{"id":"x"}]"#,
        "{not json",
    ] {
        assert_eq!(
            models_first_id(body),
            None,
            "body {body:?} must not be ready"
        );
    }
    assert!(sentinel_coherent(CHAT_OK));
    assert!(sentinel_coherent(r#"{"choices":[{"text":"hi"}]}"#));
    assert!(sentinel_coherent(
        r#"{"choices":[{"message":{"content":[{"type":"text","text":"hi"}]}}]}"#
    ));
    for body in [
        CHAT_GARBAGE,
        r#"{"choices":[]}"#,
        r#"{"choices":[{"message":{"content":"  "}}]}"#,
        "not json",
        "{}",
    ] {
        assert!(!sentinel_coherent(body), "body {body:?} must be incoherent");
    }
    assert_eq!(
        upstream_origin("http://127.0.0.1:19000/v1/models"),
        "http://127.0.0.1:19000"
    );
    assert_eq!(
        upstream_origin("http://[::1]:8080/ready"),
        "http://[::1]:8080"
    );
    assert_eq!(upstream_origin("http://127.0.0.1:1"), "http://127.0.0.1:1");
}

#[test]
fn merged_runner_path_prepends_runner_bin_and_preserves_inherited_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let runner_bin = Path::new("/opt/strixd/runners/gufo/bin");
    assert_eq!(
        merged_runner_path(runner_bin, None),
        OsString::from("/opt/strixd/runners/gufo/bin")
    );
    assert_eq!(
        merged_runner_path(runner_bin, Some(OsStr::new(""))),
        OsString::from("/opt/strixd/runners/gufo/bin")
    );
    let inherited = OsStr::from_bytes(b"/usr/bin:/opt/\xffbin");
    let merged = merged_runner_path(runner_bin, Some(inherited));
    assert_eq!(
        merged.as_os_str().as_bytes(),
        b"/opt/strixd/runners/gufo/bin:/usr/bin:/opt/\xffbin"
    );
}
