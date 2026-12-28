//! CLI/API doctor parity (#237): `strixd doctor --json` and
//! `GET /api/v1/doctor` must report the same check set and diagnosis
//! fields for the same configuration and store.
//!
//! Spawns the real packaged binary on an ephemeral loopback port with
//! isolated `HOME`/`XDG_*`/`STATE_DIRECTORY`/`CONFIGURATION_DIRECTORY`
//! under a temp dir and tears it down before returning.

use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn unique_temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "strixd-doctor-parity-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn free_loopback_port() -> u16 {
    for port in 18_100..19_000 {
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free loopback port in 18100..19000");
}

fn apply_isolated_env(command: &mut tokio::process::Command, root: &std::path::Path) {
    command
        .env_remove("CONFIGURATION_DIRECTORY")
        .env_remove("STATE_DIRECTORY")
        .env_remove("STRIXD_API_KEYS")
        .env_remove("STRIXD_UI_TOKEN")
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_STATE_HOME", root.join("xdg-state"))
        .env("STATE_DIRECTORY", root.join("state"))
        .env("CONFIGURATION_DIRECTORY", root.join("config"))
        .env("RUST_LOG", "warn");
}

fn apply_isolated_env_std(command: &mut std::process::Command, root: &std::path::Path) {
    command
        .env_remove("CONFIGURATION_DIRECTORY")
        .env_remove("STATE_DIRECTORY")
        .env_remove("STRIXD_API_KEYS")
        .env_remove("STRIXD_UI_TOKEN")
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_STATE_HOME", root.join("xdg-state"))
        .env("STATE_DIRECTORY", root.join("state"))
        .env("CONFIGURATION_DIRECTORY", root.join("config"))
        .env("RUST_LOG", "warn");
}

fn check_ids(report: &Value) -> Vec<String> {
    report["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .map(|check| check["id"].as_str().expect("check id").to_string())
        .collect()
}

/// Compares two checks field-by-field, allowing volatile live host
/// counters in `host_memory_guard` (MemFree/buddyinfo move between
/// the CLI and API calls) while keeping every identity/diagnosis
/// field exact.
fn assert_check_parity(cli: &Value, api: &Value) {
    let id = cli["id"].as_str().expect("check id");
    assert_eq!(cli["id"], api["id"], "id parity for {id}");
    assert_eq!(cli["name"], api["name"], "name parity for {id}");
    assert_eq!(cli["status"], api["status"], "status parity for {id}");
    assert_eq!(cli["severity"], api["severity"], "severity parity for {id}");
    assert_eq!(
        cli["confidence"], api["confidence"],
        "confidence parity for {id}"
    );
    assert_eq!(cli["fixable"], api["fixable"], "fixable parity for {id}");
    assert_eq!(
        cli["next_steps"], api["next_steps"],
        "next_steps parity for {id}"
    );
    if id != "host_memory_guard" {
        assert_eq!(cli["detail"], api["detail"], "detail parity for {id}");
        assert_eq!(cli["evidence"], api["evidence"], "evidence parity for {id}");
    }
}

#[tokio::test]
async fn cli_doctor_json_and_api_doctor_checks_have_parity() {
    let root = unique_temp_dir();
    for sub in [
        "home",
        "xdg-config",
        "xdg-data",
        "xdg-state",
        "state",
        "config",
    ] {
        std::fs::create_dir_all(root.join(sub)).expect("create isolated dir");
    }
    let port = free_loopback_port();
    let base = format!("http://127.0.0.1:{port}");
    let mut serve = tokio::process::Command::new(env!("CARGO_BIN_EXE_strixd"));
    serve
        .arg("serve")
        .arg("--bind")
        .arg(format!("127.0.0.1:{port}"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    apply_isolated_env(&mut serve, &root);
    let mut child = serve.spawn().expect("spawn isolated serve");
    let client = reqwest::Client::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(response) = client.get(format!("{base}/healthz")).send().await
            && response.status().is_success()
        {
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            let output = child.wait_with_output().await.expect("serve output");
            panic!(
                "isolated serve exited early ({status}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "isolated serve never became healthy"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let api_response = client
        .get(format!("{base}/api/v1/doctor"))
        .send()
        .await
        .expect("api doctor request");
    assert_eq!(api_response.status().as_u16(), 200);
    let api: Value = api_response.json().await.expect("api doctor json");

    let mut cli_command = std::process::Command::new(env!("CARGO_BIN_EXE_strixd"));
    cli_command.arg("doctor").arg("--json");
    apply_isolated_env_std(&mut cli_command, &root);
    let output = cli_command.output().expect("run cli doctor");
    assert!(
        output.status.success(),
        "cli doctor failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cli: Value = serde_json::from_slice(&output.stdout).expect("cli doctor json");

    let _ = child.kill().await;
    let _ = child.wait().await;
    let _ = std::fs::remove_dir_all(&root);

    let cli_ids = check_ids(&cli);
    let api_ids = check_ids(&api);
    assert_eq!(
        cli_ids, api_ids,
        "CLI and API doctor check ids must match (#237)"
    );
    for required in ["schema_version", "context_envelope", "permissions"] {
        assert!(
            api_ids.iter().any(|id| id == required),
            "API doctor must surface CLI check {required}: {api_ids:?}"
        );
    }
    assert_eq!(cli["ok"], api["ok"], "ok parity");
    assert_eq!(cli["amd_card"], api["amd_card"], "amd_card parity");
    let cli_checks = cli["checks"].as_array().expect("cli checks");
    let api_checks = api["checks"].as_array().expect("api checks");
    for (cli_check, api_check) in cli_checks.iter().zip(api_checks) {
        assert_check_parity(cli_check, api_check);
    }
}
