//! Integration tests for the M9 management API (`/api/v1/*`),
//! telemetry `SSE`, and the embedded SPA fallback.
//!
//! The gateway runs on an ephemeral loopback listener with a
//! `MockBackend` (shared harness in `tests/common/`); store-backed
//! tests use an in-memory `SQLite` store.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use strixd_core::{
    ArtifactTier, Engine, FootprintSource, Recipe, RecipeArtifact, RecipeMemory, Slot,
    SlotBreakerState, SlotState, SlotTombstone, StrixdConfig, TierStore,
};
use strixd_gateway::{GatewayState, SysfsRoots, UnavailableBackend, api_keys_from_plaintext};
use strixd_runtime::{Downloader, RunnerRegistryClient};
use strixd_store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use common::{
    Captured, FnResponder, MockBackend, loopback_state, spawn_gateway, spawn_mock, test_route,
};

fn sample_slot(id: &str, pinned: bool) -> Slot {
    Slot {
        id: id.to_string(),
        recipe_id: "recipes/test".to_string(),
        engine: Engine::LlamaCpp,
        state: SlotState::Running,
        pinned,
        estimated_ram_bytes: 1024,
        pid: Some(4242),
        last_used_at_unix_ms: 1_700_000_000_000,
        stalled: false,
        requests_served: 0,
        requests_failed: 0,
        last_ttft_ms: None,
        failure_reason: None,
    }
}

fn sample_recipe() -> Recipe {
    Recipe {
        schema: "strixd.recipe.v2".to_string(),
        id: "recipes/test".to_string(),
        name: "Test Recipe".to_string(),
        engine: Engine::LlamaCpp,
        task: strixd_core::RecipeTask::Llm,
        revision: None,
        sha256: None,
        memory: RecipeMemory {
            estimated_ram_gib: 1.0,
            min_host_ram_gib: 32,
            context_assumption: None,
            kv_mib_per_1k_tokens: None,
            source: FootprintSource::default(),
            measured_on: None,
        },
        artifacts: vec![RecipeArtifact {
            kind: "weights".to_string(),
            tier: ArtifactTier::ModelDir,
            source: "local://model.gguf".to_string(),
            revision: None,
            sha256: None,
        }],
        overlays: Vec::new(),
        drafter: None,
        vision: None,
    }
}

async fn store_state(
    routes: Vec<strixd_core::Route>,
    backend: Arc<dyn strixd_gateway::SlotBackend>,
) -> GatewayState {
    let store = Store::connect_memory().await.expect("memory store");
    GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
        Some(store),
    )
    .expect("valid store state")
}

async fn get_json(client: &reqwest::Client, url: &str) -> (u16, Value) {
    let response = client.get(url).send().await.expect("request");
    let status = response.status().as_u16();
    let body = response.json().await.expect("json body");
    (status, body)
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "strixd-gateway-api-{tag}-{}-{nonce}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent");
        }
        std::fs::write(&path, content).expect("write fixture file");
    }

    fn mkdir(&self, relative: &str) {
        std::fs::create_dir_all(self.path.join(relative)).expect("create fixture dir");
    }

    fn roots(&self) -> SysfsRoots {
        SysfsRoots {
            sys: self.path.join("sys"),
            dev: self.path.join("dev"),
            opt: self.path.join("opt"),
            proc_status: self.path.join("proc/self/status"),
            group: self.path.join("etc/group"),
        }
    }

    fn doctor_paths(&self) -> strixd_gateway::doctor::DoctorPaths {
        strixd_gateway::doctor::DoctorPaths {
            audit_root: self.path.clone(),
            passwd: self.path.join("etc/passwd"),
            dynamic_uid_dir: self.path.join("run/systemd/dynamic-uid"),
            data_db_path: Some(self.path.join("state/strixd.db")),
        }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

const RUNNERS_MANIFEST: &str = r#"{
  "schema": "strixd.runners.v1",
  "rocm_base": {
    "target": "gfx1151",
    "source_index": "https://nightly.repo.amd.com/rocm/core/tarball/",
    "channels": {"nightly": null, "verified": null}
  },
  "runners": [
    {
      "id": "libosmos-rocm-gfx1151",
      "engine": "libosmos",
      "upstream_repo": "mrsirg97-rgb/libosmos",
      "configuration": "rocm-gfx1151",
      "recipe_dir": "runners/libosmos",
      "channels": {
        "nightly": {"version": "1.0.0", "url": "https://example.invalid/libosmos.deb", "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
        "verified": null
      }
    },
    {
      "id": "llama-cpp-rocm-gfx1151",
      "engine": "llama-cpp",
      "upstream_repo": "ggml-org/llama.cpp",
      "configuration": "rocm-gfx1151",
      "recipe_dir": "runners/llama-cpp",
      "channels": {
        "nightly": null,
        "verified": {"version": "2.0.0", "url": "https://example.invalid/llama.deb", "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}
      }
    }
  ]
}"#;

#[tokio::test]
async fn health_endpoint_shape() {
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/health")).await;
    assert_eq!(status, 200);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "strixd");
    assert!(body["version"].as_str().is_some_and(|v| !v.is_empty()));
    // The liveness probe stays distinct and public.
    let (status, _) = get_json(&client, &format!("{base}/healthz")).await;
    assert_eq!(status, 200);
    handle.abort();
}

fn seed_host_guard_fixture(root: &TempRoot) {
    root.write(
        "proc/meminfo",
        "MemTotal:       67108864 kB\nMemFree:        50331648 kB\nMemAvailable:   52428800 kB\nCmaFree:        0 kB\n",
    );
    root.write(
        "proc/buddyinfo",
        "Node 0, zone   Normal        1 1 1 1 1 1 1 1 1 4096\n",
    );
}

#[tokio::test]
async fn doctor_endpoint_pass_and_fail_fixtures() {
    let root = TempRoot::new("doctor-pass");
    root.write("sys/class/drm/card1/device/vendor", "0x1002\n");
    root.write("sys/module/ttm/parameters/pages_limit", "29637704\n");
    root.write("dev/kfd", "");
    // S-18: the render node must be a char device (symlink to
    // /dev/null), not a regular file at the renderD128 path.
    root.mkdir("dev/dri");
    #[cfg(unix)]
    std::os::unix::fs::symlink("/dev/null", root.path.join("dev/dri/renderD128"))
        .expect("symlink renderD128 fixture to /dev/null");
    #[cfg(not(unix))]
    root.write("dev/dri/renderD128", "");
    root.write("proc/sys/kernel/osrelease", "6.12.0-test\n");
    root.write("proc/self/status", "Name:\tstrixd\nGroups:\t1000 105 39 \n");
    seed_host_guard_fixture(&root);
    root.write(
        "etc/group",
        "john:x:1000:\nrender:x:105:john\nvideo:x:39:john\n",
    );
    root.mkdir("opt/strixd/rocm/current");
    root.write("nvme/probe.bin", "probe");
    let config = StrixdConfig {
        tier_store: TierStore {
            model_dir: root.path.join("models"),
            nvme_tier_dir: Some(root.path.join("nvme")),
        },
        ..StrixdConfig::default()
    };
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    )
    .with_sysfs_roots(root.roots())
    .with_doctor_paths(root.doctor_paths())
    .with_config(config);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/doctor")).await;
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true, "doctor body: {body}");
    assert_eq!(body["amd_card"], "card1");
    // S-18: the API emits the frozen shared-`doctor()` id list
    // (CLI/API classification identical by construction).
    let api_ids: Vec<&str> = body["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .map(|check| check["id"].as_str().expect("check id"))
        .collect();
    assert_eq!(
        api_ids,
        vec![
            "amd_gpu_card",
            "ttm_pages_limit",
            "host_memory",
            "host_memory_guard",
            "kernel_string",
            "dev_kfd",
            "dev_dri_render",
            "render_node_char_device",
            "user_groups",
            "rocm_current",
            "container_runtime",
            "o_direct_nvme_tier_dir",
            "npu_readiness",
            // #237: CLI-appended checks are now part of the shared
            // API report too.
            "schema_version",
            "context_envelope",
            "permissions",
        ]
    );
    // W4-02: the NPU readout is informational Pass on any host
    // (explicit-only opt-in; presence is never validated).
    let npu = body["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|check| check["id"] == "npu_readiness")
        .expect("npu_readiness check present");
    assert_eq!(npu["status"], "pass");
    assert_eq!(npu["severity"], "ok");
    assert!(
        npu["detail"]
            .as_str()
            .expect("detail string")
            .contains("presence only, not validated"),
        "npu detail: {npu}"
    );
    handle.abort();

    // Empty fixture tree: every required check fails, endpoint
    // still answers 200 with the report.
    let empty = TempRoot::new("doctor-fail");
    empty.mkdir("sys");
    empty.mkdir("dev");
    empty.mkdir("opt");
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    )
    .with_sysfs_roots(empty.roots())
    .with_doctor_paths(empty.doctor_paths());
    let (base, handle) = spawn_gateway(state).await;
    let (status, body) = get_json(&client, &format!("{base}/api/v1/doctor")).await;
    assert_eq!(status, 200);
    assert_eq!(body["ok"], false, "doctor body: {body}");
    assert_eq!(body["amd_card"], Value::Null);
    handle.abort();
}

#[tokio::test]
async fn telemetry_stream_first_event_and_missing_card() {
    // No sysfs fixture at all: the snapshot must be all-None,
    // never a panic, and the stream must still emit `SSE` data.
    let root = TempRoot::new("telemetry");
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    )
    .with_sysfs_roots(root.roots())
    .with_telemetry_interval(Duration::from_millis(50));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/api/v1/telemetry/stream"))
        .send()
        .await
        .expect("telemetry request");
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.contains("text/event-stream"),
        "got {content_type}"
    );
    let mut stream = response.bytes_stream();
    let mut text = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !text.contains("\n\n") {
            let chunk = stream.next().await.expect("telemetry chunk")?;
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
        Ok::<(), reqwest::Error>(())
    })
    .await
    .expect("first telemetry frame within timeout")
    .expect("telemetry bytes");
    let data_line = text
        .lines()
        .find(|line| line.starts_with("data: "))
        .expect("data line");
    let payload: Value = serde_json::from_str(data_line.strip_prefix("data: ").expect("prefix"))
        .expect("snapshot json");
    for field in [
        "gpu_busy_percent",
        "vram_used_bytes",
        "gtt_used_bytes",
        "edge_temp_millicelsius",
        "sclk_mhz",
    ] {
        assert_eq!(payload[field], Value::Null, "field {field} in {payload}");
    }
    handle.abort();
}

#[tokio::test]
async fn slots_pin_unload_logs_and_recipes_via_mock_backend() {
    let backend = Arc::new(
        MockBackend::empty()
            .with_slots(vec![
                sample_slot("slot-1", false),
                sample_slot("slot-2", false),
            ])
            .with_logs(vec!["boot".to_string(), "ready".to_string()])
            .with_recipes(vec![sample_recipe()]),
    );
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, body) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    assert_eq!(status, 200);
    // S-05: envelope `{slots, tombstones}` (additive `tombstones`).
    let ids: Vec<&str> = body["slots"]
        .as_array()
        .expect("slots array")
        .iter()
        .map(|slot| slot["id"].as_str().expect("slot id"))
        .collect();
    assert_eq!(ids, vec!["slot-1", "slot-2"]);
    assert_eq!(body["tombstones"].as_array().expect("tombstones").len(), 0);

    let response = client
        .post(format!("{base}/api/v1/slots/slot-1/pin"))
        .json(&json!({ "pinned": true }))
        .send()
        .await
        .expect("pin request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("pin json");
    assert_eq!(body["pinned"], true);
    let (_, slots) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    let pinned_slot = slots["slots"]
        .as_array()
        .expect("slots array")
        .iter()
        .find(|slot| slot["id"] == "slot-1")
        .expect("slot-1 listed");
    assert_eq!(pinned_slot["pinned"], true);

    let response = client
        .post(format!("{base}/api/v1/slots/missing/pin"))
        .json(&json!({ "pinned": true }))
        .send()
        .await
        .expect("pin missing request");
    assert_eq!(response.status().as_u16(), 404);

    // Slot logs are an SSE stream: snapshot lines first, then
    // keep-alive comments. Read a bounded prefix (the stream is
    // open-ended by design) rather than the whole body.
    let response = client
        .get(format!("{base}/api/v1/slots/slot-1/logs"))
        .send()
        .await
        .expect("logs request");
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.contains("text/event-stream"),
        "expected SSE log stream, got {content_type}"
    );
    let mut stream = response.bytes_stream();
    let mut prefix = String::new();
    while prefix.matches("data:").count() < 2 {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("log line within timeout")
            .expect("log stream item")
            .expect("log chunk");
        prefix.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(prefix.contains("\"boot\""), "prefix: {prefix}");
    assert!(prefix.contains("\"ready\""), "prefix: {prefix}");
    drop(stream);
    let (status, _) = get_json(&client, &format!("{base}/api/v1/slots/missing/logs")).await;
    assert_eq!(status, 404);

    let response = client
        .delete(format!("{base}/api/v1/slots/slot-2"))
        .send()
        .await
        .expect("unload request");
    assert_eq!(response.status().as_u16(), 200);
    let (_, slots) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    assert_eq!(slots["slots"].as_array().expect("slots array").len(), 1);
    let response = client
        .delete(format!("{base}/api/v1/slots/slot-2"))
        .send()
        .await
        .expect("second unload request");
    assert_eq!(response.status().as_u16(), 404);

    let (status, body) = get_json(&client, &format!("{base}/api/v1/recipes")).await;
    assert_eq!(status, 200);
    let recipes = body.as_array().expect("recipes array");
    assert_eq!(recipes.len(), 1);
    assert_eq!(recipes[0]["id"], "recipes/test");
    handle.abort();
}

#[tokio::test]
async fn effective_tune_unknown_assignment_returns_404() {
    // S-27 effective-tune read contract: unknown assignment is 404.
    let backend = Arc::new(MockBackend::empty());
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/assignments/nope/effective-tune"),
    )
    .await;
    handle.abort();
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "not_found");
}

#[tokio::test]
async fn route_create_carries_tune_ref_and_refuses_invalid_binding() {
    // S-26/S-27: route creation passes the optional tune_ref to the
    // implicit Assignment and validates it before registration.
    let backend = Arc::new(MockBackend::empty());
    let state = loopback_state(vec![test_route("test-model")], backend.clone(), Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({
            "alias": "tuned-model",
            "recipe_ids": ["recipes/test"],
            "tune_ref": "tuned-1"
        }))
        .send()
        .await
        .expect("create tuned route");
    assert_eq!(response.status().as_u16(), 201);
    let validated = backend.validated_assignments();
    assert_eq!(validated.len(), 1);
    assert_eq!(validated[0].tune_ref.as_deref(), Some("tuned-1"));
    handle.abort();

    // A backend refusal (slim recipe with no resolvable binding)
    // answers 400 and registers nothing.
    let refusing = Arc::new(MockBackend::empty().with_validate_error(
        "assignment bad has no tune_ref: bind a strixd.tune.v1 Tune via Assignment.tune_ref",
    ));
    let state = loopback_state(vec![test_route("test-model")], refusing.clone(), Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "bad-model", "recipe_ids": ["recipes/test"] }))
        .send()
        .await
        .expect("refused route");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["details"]["fields"][0]["loc"][0], "tune_ref");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("strixd.tune.v1")),
        "body: {body}"
    );
    let (_, routes) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    let aliases: Vec<&str> = routes
        .as_array()
        .expect("routes array")
        .iter()
        .map(|route| route["alias"].as_str().expect("alias"))
        .collect();
    assert_eq!(
        aliases,
        vec!["test-model"],
        "refused route must not register"
    );
    handle.abort();
}

#[tokio::test]
async fn slot_logs_stream_redacts_secrets_on_read() {
    // S-11: engine stdout lines carrying secrets are masked
    // (prefix-preserved) in the SSE payload; the secret bodies
    // never reach the wire.
    let backend = Arc::new(
        MockBackend::empty()
            .with_slots(vec![sample_slot("slot-1", false)])
            .with_logs(vec![
                "HF_TOKEN=supersecretvalue1".to_string(),
                "dial postgres://dbuser:s3cr3tpass@db.internal/app".to_string(),
                "plain ready line".to_string(),
            ]),
    );
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/api/v1/slots/slot-1/logs"))
        .send()
        .await
        .expect("logs request");
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = response.bytes_stream();
    let mut prefix = String::new();
    while prefix.matches("data:").count() < 3 {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("log line within timeout")
            .expect("log stream item")
            .expect("log chunk");
        prefix.push_str(&String::from_utf8_lossy(&chunk));
    }
    drop(stream);
    handle.abort();
    assert!(
        !prefix.contains("supersecretvalue1"),
        "secret must not reach the wire: {prefix}"
    );
    assert!(
        !prefix.contains("s3cr3tpass"),
        "url password must not reach the wire: {prefix}"
    );
    assert!(
        prefix.contains("HF_TOKEN=***REDACTED***"),
        "prefix-preserved mask expected: {prefix}"
    );
    assert!(
        prefix.contains("postgres://dbuser:***REDACTED***@db.internal/app"),
        "url user preserved, password masked: {prefix}"
    );
    assert!(prefix.contains("plain ready line"), "prefix: {prefix}");
}

#[tokio::test]
async fn slot_logs_snapshot_json_is_finite_and_redacted() {
    // #251: the Logs view polls the explicit `?format=json` snapshot
    // (the default route remains the SSE stream). The snapshot must be a
    // finite `{slot_id, lines}` JSON body with secrets redacted on read.
    let backend = Arc::new(
        MockBackend::empty()
            .with_slots(vec![sample_slot("slot-1", false)])
            .with_logs(vec![
                "boot".to_string(),
                "HF_TOKEN=supersecretvalue1".to_string(),
                "ready".to_string(),
            ]),
    );
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .get(format!("{base}/api/v1/slots/slot-1/logs?format=json"))
            .send(),
    )
    .await
    .expect("snapshot response within timeout")
    .expect("logs snapshot request");
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.contains("application/json"),
        "expected JSON snapshot, got {content_type}"
    );
    let body = tokio::time::timeout(Duration::from_secs(5), response.json::<Value>())
        .await
        .expect("snapshot body completes within timeout")
        .expect("snapshot json");
    assert_eq!(body["slot_id"], "slot-1");
    let lines: Vec<&str> = body["lines"]
        .as_array()
        .expect("lines array")
        .iter()
        .map(|line| line.as_str().expect("line string"))
        .collect();
    assert_eq!(lines.len(), 3, "lines: {lines:?}");
    assert_eq!(lines[0], "boot");
    assert!(
        !lines[1].contains("supersecretvalue1"),
        "secret must not reach the snapshot: {lines:?}"
    );
    assert!(
        lines[1].contains("HF_TOKEN=***REDACTED***"),
        "prefix-preserved mask expected: {lines:?}"
    );
    assert_eq!(lines[2], "ready");

    // Explicit SSE selector keeps the streaming contract; the default
    // (no query) is covered by the existing stream tests above.
    let response = client
        .get(format!("{base}/api/v1/slots/slot-1/logs?format=sse"))
        .send()
        .await
        .expect("format=sse request");
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.contains("text/event-stream"),
        "expected SSE stream for format=sse, got {content_type}"
    );
    drop(response);

    let (status, _) = get_json(
        &client,
        &format!("{base}/api/v1/slots/missing/logs?format=json"),
    )
    .await;
    assert_eq!(status, 404);

    let response = client
        .get(format!("{base}/api/v1/slots/slot-1/logs?format=bogus"))
        .send()
        .await
        .expect("invalid format request");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("invalid format json");
    assert_eq!(body["error"]["code"], "invalid_format");
    handle.abort();
}

#[tokio::test]
async fn slots_echo_redacts_tombstone_last_error() {
    // S-11 echo choke point: a secret embedded in free-text
    // `last_error` (innocent key name) is text-scanned on the way out.
    let backend = Arc::new(MockBackend::empty().with_tombstones(vec![SlotTombstone {
        slot_id: "slot-dead".to_string(),
        recipe_id: Some("recipes/test".to_string()),
        pid: Some(4243),
        last_error: "child exited after HF_TOKEN=txtsecretvalue1".to_string(),
        died_at_ms: 1_700_000_500_000,
        exit_code: Some(1),
        exit_signal: None,
        exit_status: Some("exit status: 1".to_string()),
        flap_count: 1,
    }]));
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    handle.abort();
    assert_eq!(status, 200);
    let tombstone = &body["tombstones"][0];
    assert_eq!(
        tombstone["last_error"], "child exited after HF_TOKEN=***REDACTED***",
        "body: {body}"
    );
}

#[tokio::test]
async fn slots_list_carries_stalled_flag_and_tombstones() {
    // S-05 API shape: envelope `{slots, tombstones}`; a hung-but-
    // accepting `Slot` carries additive `stalled: true` (healthy
    // slots omit the key); tombstone fields round-trip.
    let mut hung = sample_slot("slot-hung", false);
    hung.stalled = true;
    let backend = Arc::new(
        MockBackend::empty()
            .with_slots(vec![hung, sample_slot("slot-ok", false)])
            .with_tombstones(vec![SlotTombstone {
                slot_id: "slot-dead".to_string(),
                recipe_id: Some("recipes/test".to_string()),
                pid: Some(4243),
                last_error: "child exited: exit status: 1".to_string(),
                died_at_ms: 1_700_000_500_000,
                exit_code: Some(1),
                exit_signal: None,
                exit_status: Some("exit status: 1".to_string()),
                flap_count: 3,
            }]),
    );
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, body) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    assert_eq!(status, 200);
    let slots = body["slots"].as_array().expect("slots array");
    let hung_slot = slots
        .iter()
        .find(|slot| slot["id"] == "slot-hung")
        .expect("hung slot listed");
    assert_eq!(hung_slot["stalled"], true, "hung slot flagged: {hung_slot}");
    let ok_slot = slots
        .iter()
        .find(|slot| slot["id"] == "slot-ok")
        .expect("healthy slot listed");
    assert!(
        ok_slot.get("stalled").is_none(),
        "healthy slot omits stalled (additive serde): {ok_slot}"
    );
    let tombstones = body["tombstones"].as_array().expect("tombstones array");
    assert_eq!(tombstones.len(), 1, "one tombstone: {body}");
    let tombstone = &tombstones[0];
    assert_eq!(tombstone["slot_id"], "slot-dead");
    assert_eq!(tombstone["recipe_id"], "recipes/test");
    assert_eq!(tombstone["pid"], 4243);
    assert_eq!(tombstone["died_at_ms"], 1_700_000_500_000_i64);
    assert_eq!(tombstone["exit_code"], 1);
    assert_eq!(tombstone["flap_count"], 3);
    assert!(
        tombstone["last_error"]
            .as_str()
            .expect("last_error string")
            .contains("exited"),
        "{tombstone}"
    );
    handle.abort();
}

#[tokio::test]
async fn slots_list_carries_breaker_state_and_unknown_null() {
    // S-77 API shape: every slot entry gains additive `breaker`
    // — the crash-loop snapshot object for ids with recorded
    // failures, explicit `null` (unknown, never a fabricated
    // healthy state) otherwise. Existing fields are untouched.
    let backend = Arc::new(
        MockBackend::empty()
            .with_slots(vec![
                sample_slot("slot-tripped", false),
                sample_slot("slot-ok", false),
            ])
            .with_crash_loop_states(vec![SlotBreakerState {
                slot_id: "slot-tripped".to_string(),
                failures: 5,
                parked: true,
                retry_after_secs: Some(300),
                last_failure_ms: 1_700_000_400_000,
            }]),
    );
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    handle.abort();
    assert_eq!(status, 200);
    let slots = body["slots"].as_array().expect("slots array");
    let tripped = slots
        .iter()
        .find(|slot| slot["id"] == "slot-tripped")
        .expect("tripped slot listed");
    assert_eq!(tripped["breaker"]["slot_id"], "slot-tripped");
    assert_eq!(tripped["breaker"]["failures"], 5);
    assert_eq!(tripped["breaker"]["parked"], true);
    assert_eq!(tripped["breaker"]["retry_after_secs"], 300);
    assert_eq!(tripped["breaker"]["last_failure_ms"], 1_700_000_400_000_i64);
    assert!(tripped.get("users").is_some(), "users enrichment kept");
    assert!(
        tripped.get("failure_reason").is_none(),
        "live slot omits failure_reason: {tripped}"
    );
    let ok = slots
        .iter()
        .find(|slot| slot["id"] == "slot-ok")
        .expect("healthy slot listed");
    assert_eq!(
        ok["breaker"],
        Value::Null,
        "no breaker record reads as unknown null: {ok}"
    );
}

#[tokio::test]
async fn slots_list_merges_persisted_failed_slots() {
    // S-77: persisted `failed` rows (e.g. boot-reconciled
    // `daemon_restart`) merge into the slots DTO after the live
    // slots, carrying `failure_reason`; non-failed rows and
    // failed rows that are live again do not duplicate.
    let store = Store::connect_memory().await.expect("memory store");
    let failed_record = |id: &str, state: &str, reason: Option<&str>| strixd_store::SlotRecord {
        id: id.to_string(),
        recipe_id: "recipes/test".to_string(),
        engine: "llama-cpp".to_string(),
        state: state.to_string(),
        pinned: true,
        estimated_ram_bytes: 1024,
        pid: Some(4242),
        last_used_at_unix_ms: 1_700_000_000_000,
        created_at: 1_700_000_000_000,
        failure_reason: reason.map(str::to_string),
    };
    store
        .insert_slot(&failed_record(
            "slot-dead-restart",
            "failed",
            Some("daemon_restart"),
        ))
        .await
        .expect("seed failed row");
    store
        .insert_slot(&failed_record("slot-still-recorded", "running", None))
        .await
        .expect("seed running row");
    store
        .insert_slot(&failed_record("slot-ok", "failed", Some("daemon_restart")))
        .await
        .expect("seed shadowed failed row");
    let backend = Arc::new(MockBackend::empty().with_slots(vec![sample_slot("slot-ok", false)]));
    let state = GatewayState::with_store(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
        Some(store),
    )
    .expect("valid store state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    handle.abort();
    assert_eq!(status, 200);
    let slots = body["slots"].as_array().expect("slots array");
    assert_eq!(slots.len(), 2, "live + one merged failed: {body}");
    let failed = slots
        .iter()
        .find(|slot| slot["id"] == "slot-dead-restart")
        .expect("failed row merged");
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["failure_reason"], "daemon_restart");
    assert_eq!(failed["engine"], "llama-cpp");
    assert_eq!(failed["recipe_id"], "recipes/test");
    assert_eq!(failed["pinned"], true);
    assert_eq!(failed["breaker"], Value::Null);
    let live = slots
        .iter()
        .find(|slot| slot["id"] == "slot-ok")
        .expect("live slot listed once");
    assert_eq!(live["state"], "running");
    assert!(live.get("failure_reason").is_none(), "live: {live}");
    assert!(
        slots.iter().all(|slot| slot["id"] != "slot-still-recorded"),
        "non-failed persisted rows never merge: {body}"
    );
}

#[tokio::test]
async fn runners_unconfigured_503_and_engine_channel_filters() {
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/runners")).await;
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "runners_not_configured");
    handle.abort();

    let manifest_body = RUNNERS_MANIFEST.as_bytes().to_vec();
    let mock = spawn_mock(FnResponder::new(
        move |_request: &Captured, _parsed: &Value| {
            (200_u16, "application/json", manifest_body.clone())
        },
    ))
    .await;
    let url = format!("http://127.0.0.1:{}/runners.json", mock.addr.port());
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    )
    .with_runners_url(Some(url))
    .with_runner_registry_client(RunnerRegistryClient::with_client_unchecked(
        reqwest::Client::new(),
    ));
    let (base, handle) = spawn_gateway(state).await;
    let runner_ids = |body: &Value| -> Vec<String> {
        body["runners"]
            .as_array()
            .expect("runners array")
            .iter()
            .map(|entry| entry["id"].as_str().expect("runner id").to_string())
            .collect()
    };
    // No ?channel: the configured default_channel applies
    // (loopback_state carries the default nightly config), so
    // only the nightly-populated Runner is returned.
    let (status, body) = get_json(&client, &format!("{base}/api/v1/runners")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(runner_ids(&body), vec!["libosmos-rocm-gfx1151".to_string()]);
    // Engine filter composes with the default channel: llama-cpp
    // has no nightly release, so the default filters it out.
    let (status, body) =
        get_json(&client, &format!("{base}/api/v1/runners?engine=llama-cpp")).await;
    assert_eq!(status, 200);
    assert_eq!(runner_ids(&body), Vec::<String>::new());
    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/runners?engine=llama-cpp&channel=verified"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        runner_ids(&body),
        vec!["llama-cpp-rocm-gfx1151".to_string()]
    );
    let (status, body) =
        get_json(&client, &format!("{base}/api/v1/runners?channel=verified")).await;
    assert_eq!(status, 200);
    assert_eq!(
        runner_ids(&body),
        vec!["llama-cpp-rocm-gfx1151".to_string()]
    );
    let (status, _) = get_json(&client, &format!("{base}/api/v1/runners?channel=bogus")).await;
    assert_eq!(status, 400);
    let (status, _) = get_json(&client, &format!("{base}/api/v1/runners?engine=bogus")).await;
    assert_eq!(status, 400);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn runners_default_channel_verified_from_config() {
    // Regression (S-01 fix round): a config default_channel of
    // verified must filter a param-less GET to verified-only
    // Runners; an explicit ?channel still overrides it.
    let manifest_body = RUNNERS_MANIFEST.as_bytes().to_vec();
    let mock = spawn_mock(FnResponder::new(
        move |_request: &Captured, _parsed: &Value| {
            (200_u16, "application/json", manifest_body.clone())
        },
    ))
    .await;
    let url = format!("http://127.0.0.1:{}/runners.json", mock.addr.port());
    let config = StrixdConfig {
        default_channel: strixd_core::Channel::Verified,
        ..StrixdConfig::default()
    };
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    )
    .with_config(config)
    .with_runners_url(Some(url))
    .with_runner_registry_client(RunnerRegistryClient::with_client_unchecked(
        reqwest::Client::new(),
    ));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let runner_ids = |body: &Value| -> Vec<String> {
        body["runners"]
            .as_array()
            .expect("runners array")
            .iter()
            .map(|entry| entry["id"].as_str().expect("runner id").to_string())
            .collect()
    };
    let (status, body) = get_json(&client, &format!("{base}/api/v1/runners")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(
        runner_ids(&body),
        vec!["llama-cpp-rocm-gfx1151".to_string()],
        "param-less GET must default to the configured verified Channel"
    );
    let (status, body) = get_json(&client, &format!("{base}/api/v1/runners?channel=nightly")).await;
    assert_eq!(status, 200);
    assert_eq!(
        runner_ids(&body),
        vec!["libosmos-rocm-gfx1151".to_string()],
        "explicit ?channel must override the configured default"
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn routes_create_list_duplicate_and_models_shared_state() {
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, body) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    assert_eq!(status, 200);
    assert_eq!(body.as_array().expect("routes array").len(), 1);

    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "new-model", "recipe_ids": ["recipes/test"] }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);
    let body: Value = response.json().await.expect("route json");
    assert_eq!(body["alias"], "new-model");

    let (status, body) = get_json(&client, &format!("{base}/api/v1/routes/new-model")).await;
    assert_eq!(status, 200);
    // S-25 shape: assignment_name replaces recipe_ids (the legacy
    // create derived the implicit assignment named after the alias).
    assert_eq!(body["assignment_name"], json!("new-model"));
    assert!(body.get("recipe_ids").is_none(), "body: {body}");
    let (status, _) = get_json(&client, &format!("{base}/api/v1/routes/missing")).await;
    assert_eq!(status, 404);

    // The shared in-memory routes are visible to `/v1/models`.
    let (_, models) = get_json(&client, &format!("{base}/v1/models")).await;
    let ids: Vec<&str> = models["data"]
        .as_array()
        .expect("models array")
        .iter()
        .map(|entry| entry["id"].as_str().expect("model id"))
        .collect();
    assert!(ids.contains(&"new-model"), "models: {ids:?}");

    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "new-model", "recipe_ids": ["recipes/test"] }))
        .send()
        .await
        .expect("duplicate route");
    assert_eq!(response.status().as_u16(), 409);
    let body: Value = response.json().await.expect("dup json");
    assert_eq!(body["error"]["code"], "route_exists");

    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "empty-model", "recipe_ids": [] }))
        .send()
        .await
        .expect("invalid route");
    assert_eq!(response.status().as_u16(), 400);
    handle.abort();
}

/// S-25 route-create normalization, all three paths against a
/// store-backed state: explicit `assignment_name` (must exist),
/// legacy `recipe_ids` (implicit assignment created), and
/// neither (400 `loc: ["assignment_name"]`).
#[tokio::test]
async fn routes_create_assignment_paths_store_backed() {
    let store = Store::connect_memory().await.expect("memory store");
    // Pre-existing assignment the explicit path binds to.
    store
        .upsert_assignment(&strixd_store::AssignmentRecord {
            name: "shared".to_string(),
            recipe_id: "recipes/test".to_string(),
            tune_ref: None,
            execution_mode: None,
            pinned: false,
            priority: None,
            max_inflight: None,
            overrides_json: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        })
        .await
        .expect("seed assignment");
    let state = GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
        Some(store.clone()),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Neither field: 400 naming assignment_name.
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "bare-model" }))
        .send()
        .await
        .expect("bare create");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("bare json");
    let fields = body["error"]["details"]["fields"]
        .as_array()
        .expect("fields array");
    assert!(
        fields
            .iter()
            .any(|field| field["loc"] == json!(["assignment_name"])),
        "fields: {fields:?}"
    );

    // Explicit assignment that does not exist: 400, nothing stored.
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "ghost-model", "assignment_name": "nope" }))
        .send()
        .await
        .expect("ghost create");
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(
        store.get_route("ghost-model").await.expect("get route"),
        None
    );

    // Explicit existing assignment: 201, joined recipe_id in shape.
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "alias-one", "assignment_name": "shared" }))
        .send()
        .await
        .expect("explicit create");
    assert_eq!(response.status().as_u16(), 201);
    let body: Value = response.json().await.expect("explicit json");
    assert_eq!(body["assignment_name"], json!("shared"));
    assert_eq!(body["recipe_id"], json!("recipes/test"));

    // Legacy recipe_ids: implicit assignment persisted (name :=
    // alias, recipe := [0], tail preserved one release).
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({
            "alias": "legacy-model",
            "recipe_ids": ["recipes/test", "recipes/tail"]
        }))
        .send()
        .await
        .expect("legacy create");
    assert_eq!(response.status().as_u16(), 201);
    let body: Value = response.json().await.expect("legacy json");
    assert_eq!(body["assignment_name"], json!("legacy-model"));
    assert_eq!(body["recipe_id"], json!("recipes/test"));
    assert_eq!(body["legacy_recipe_ids_json"], json!(r#"["recipes/tail"]"#));
    let assignment = store
        .get_assignment("legacy-model")
        .await
        .expect("get assignment")
        .expect("implicit assignment persisted");
    assert_eq!(assignment.recipe_id, "recipes/test");
    let stored_route = store
        .get_route("legacy-model")
        .await
        .expect("get route")
        .expect("route persisted");
    assert_eq!(
        stored_route.assignment_name.as_deref(),
        Some("legacy-model")
    );
    assert_eq!(
        stored_route.legacy_recipe_ids_json.as_deref(),
        Some(r#"["recipes/tail"]"#)
    );
    handle.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // anonymous + recipe-scoped download end-to-end
async fn downloads_503_without_store_and_kickoff_completes_with_store() {
    // No store: both verbs are `503` with the error envelope.
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/downloads")).await;
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "store_not_configured");
    let response = client
        .post(format!("{base}/api/v1/downloads"))
        .json(&json!({ "source": "https://example.invalid/model.gguf" }))
        .send()
        .await
        .expect("post download without store");
    assert_eq!(response.status().as_u16(), 503);
    handle.abort();

    // With a store: POST creates the pending row and kicks the
    // downloader against a loopback mock; the row is the source
    // of truth and reaches `complete` with the file on disk.
    let payload = b"payload-bytes-for-download".to_vec();
    let mock_payload = payload.clone();
    let mock = spawn_mock(FnResponder::new(
        move |_request: &Captured, _parsed: &Value| {
            (200_u16, "application/octet-stream", mock_payload.clone())
        },
    ))
    .await;
    let root = TempRoot::new("downloads");
    let model_dir = root.path.join("models");
    let config = StrixdConfig {
        tier_store: TierStore {
            model_dir,
            nvme_tier_dir: None,
        },
        ..StrixdConfig::default()
    };
    let state = store_state(vec![test_route("test-model")], Arc::new(UnavailableBackend))
        .await
        .with_config(config)
        .with_downloader(Downloader::with_allow_loopback_for_tests(
            reqwest::Client::new(),
        ));
    let (base, handle) = spawn_gateway(state).await;
    let source = format!("http://127.0.0.1:{}/model.gguf", mock.addr.port());
    let response = client
        .post(format!("{base}/api/v1/downloads"))
        .json(&json!({ "source": source }))
        .send()
        .await
        .expect("post download");
    assert_eq!(response.status().as_u16(), 201);
    let created: Value = response.json().await.expect("download json");
    let download_id = created["id"].as_str().expect("download id").to_string();
    assert!(
        ["pending", "downloading", "complete"].contains(&created["state"].as_str().expect("state")),
        "initial row: {created}"
    );

    let mut completed: Option<Value> = None;
    for _ in 0..50 {
        let (_, list) = get_json(&client, &format!("{base}/api/v1/downloads")).await;
        if let Some(row) = list
            .as_array()
            .expect("downloads array")
            .iter()
            .find(|row| row["id"] == download_id)
            && row["state"] == "complete"
        {
            completed = Some(row.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let completed = completed.expect("download reaches complete");
    assert!(completed["downloaded_bytes"].as_i64().expect("bytes") > 0);
    let dest = Path::new(completed["dest_path"].as_str().expect("dest path"));
    let on_disk = std::fs::read(dest).expect("downloaded file on disk");
    assert_eq!(on_disk, payload);

    // Recipe-scoped download: a supplied recipe_id lands in the
    // sanitized per-recipe subdir inside the tier root (F-M6-07).
    let response = client
        .post(format!("{base}/api/v1/downloads"))
        .json(&json!({ "source": source, "recipe_id": "gufo/qwen4-test" }))
        .send()
        .await
        .expect("post scoped download");
    assert_eq!(response.status().as_u16(), 201);
    let scoped: Value = response.json().await.expect("scoped download json");
    let scoped_id = scoped["id"].as_str().expect("scoped id").to_string();
    let mut scoped_completed: Option<Value> = None;
    for _ in 0..50 {
        let (_, list) = get_json(&client, &format!("{base}/api/v1/downloads")).await;
        if let Some(row) = list
            .as_array()
            .expect("downloads array")
            .iter()
            .find(|row| row["id"] == scoped_id)
            && row["state"] == "complete"
        {
            scoped_completed = Some(row.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let scoped_completed = scoped_completed.expect("scoped download reaches complete");
    let scoped_dest = Path::new(scoped_completed["dest_path"].as_str().expect("dest path"));
    assert!(
        scoped_dest.ends_with("gufo%2Fqwen4-test/model.gguf"),
        "scoped dest path: {}",
        scoped_dest.display()
    );
    assert_eq!(std::fs::read(scoped_dest).expect("scoped file"), payload);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn download_create_rejects_non_public_sources_without_requesting_them() {
    let payload = b"must-not-be-fetched".to_vec();
    let mock_payload = payload.clone();
    let mock = spawn_mock(FnResponder::new(
        move |_request: &Captured, _parsed: &Value| {
            (200_u16, "application/octet-stream", mock_payload.clone())
        },
    ))
    .await;
    let root = TempRoot::new("downloads-ssrf");
    let model_dir = root.path.join("models");
    let config = StrixdConfig {
        tier_store: TierStore {
            model_dir: model_dir.clone(),
            nvme_tier_dir: None,
        },
        ..StrixdConfig::default()
    };
    let state = store_state(vec![test_route("test-model")], Arc::new(UnavailableBackend))
        .await
        .with_config(config);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let loopback_source = format!("http://127.0.0.1:{}/model.gguf", mock.addr.port());
    let https_loopback = format!("https://127.0.0.1:{}/model.gguf", mock.addr.port());
    for source in [
        loopback_source.as_str(),
        https_loopback.as_str(),
        "https://10.0.0.1/model.gguf",
        "https://169.254.169.254/latest/meta-data/",
        "https://[::1]/model.gguf",
        "https://localhost/model.gguf",
    ] {
        let response = client
            .post(format!("{base}/api/v1/downloads"))
            .json(&json!({ "source": source }))
            .send()
            .await
            .expect("post download");
        let status = response.status().as_u16();
        let body: Value = response.json().await.expect("json body");
        assert_eq!(status, 400, "source {source} body: {body}");
        assert_eq!(body["error"]["details"]["fields"][0]["loc"][0], "source");
    }
    let (list_status, list) = get_json(&client, &format!("{base}/api/v1/downloads")).await;
    assert_eq!(list_status, 200);
    assert_eq!(list, json!([]), "rejected sources must not insert rows");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        mock.captured().is_empty(),
        "rejected source must never be requested: {:?}",
        mock.captured()
    );
    if model_dir.exists() {
        assert_eq!(
            std::fs::read_dir(&model_dir).expect("model dir").count(),
            0,
            "rejected download must not create .part or destination"
        );
    }
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn download_create_rejects_insufficient_space_with_507_before_inserting_row() {
    const HUGE: u64 = 1 << 50;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_loop = Arc::clone(&seen);
    let mock = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let seen_conn = Arc::clone(&seen_loop);
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 2048];
                loop {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => {
                            request.extend_from_slice(&buffer[..read]);
                            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let text = String::from_utf8_lossy(&request);
                let method = text
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().next())
                    .unwrap_or("")
                    .to_string();
                seen_conn.lock().expect("seen lock").push(method.clone());
                let response = if method == "HEAD" {
                    "HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {HUGE}\r\nConnection: close\r\n\r\n"
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });
    let root = TempRoot::new("downloads-507");
    let model_dir = root.path.join("models");
    let config = StrixdConfig {
        tier_store: TierStore {
            model_dir: model_dir.clone(),
            nvme_tier_dir: None,
        },
        ..StrixdConfig::default()
    };
    let state = store_state(vec![test_route("test-model")], Arc::new(UnavailableBackend))
        .await
        .with_config(config)
        .with_downloader(Downloader::with_allow_loopback_for_tests(
            reqwest::Client::new(),
        ));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let source = format!("http://127.0.0.1:{}/big.gguf", addr.port());
    let response = client
        .post(format!("{base}/api/v1/downloads"))
        .json(&json!({ "source": source }))
        .send()
        .await
        .expect("post download");
    let status = response.status().as_u16();
    let body: Value = response.json().await.expect("json body");
    assert_eq!(status, 507, "body: {body}");
    assert_eq!(body["error"]["code"], "insufficient_storage");
    assert_eq!(body["error"]["type"], "server_error");
    assert_eq!(body["error"]["details"]["required_bytes"], json!(HUGE));
    let available = body["error"]["details"]["available_bytes"]
        .as_u64()
        .expect("available bytes");
    assert!(available < HUGE);
    let (list_status, list) = get_json(&client, &format!("{base}/api/v1/downloads")).await;
    assert_eq!(list_status, 200);
    assert_eq!(list, json!([]), "rejected download must not insert a row");
    assert_eq!(
        std::fs::read_dir(&model_dir).expect("model dir").count(),
        0,
        "rejected download must not create .part or destination"
    );
    let methods = seen.lock().expect("seen lock").clone();
    assert!(
        methods.iter().any(|method| method == "HEAD"),
        "probe should try HEAD first: {methods:?}"
    );
    assert!(
        methods.iter().any(|method| method == "GET"),
        "probe should fall back to Range GET: {methods:?}"
    );
    handle.abort();
    mock.abort();
}

#[tokio::test]
async fn removed_chat_and_prompt_endpoints_return_structured_not_found() {
    // #255: out-of-scope Chat / Prompt Library management endpoints
    // are pruned; unknown `/api/v1/*` routes answer a structured 404
    // envelope (never 200/201).
    let state = store_state(vec![test_route("test-model")], Arc::new(UnavailableBackend)).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let cases = [
        ("GET", "/api/v1/chats"),
        ("POST", "/api/v1/chats"),
        ("GET", "/api/v1/chats/chat-1"),
        ("PUT", "/api/v1/chats/chat-1"),
        ("DELETE", "/api/v1/chats/chat-1"),
        ("GET", "/api/v1/chats/chat-1/messages"),
        ("POST", "/api/v1/chats/chat-1/messages"),
        ("GET", "/api/v1/prompts"),
        ("POST", "/api/v1/prompts"),
        ("GET", "/api/v1/prompts/prompt-1"),
        ("PUT", "/api/v1/prompts/prompt-1"),
        ("DELETE", "/api/v1/prompts/prompt-1"),
    ];
    for (method, path) in cases {
        let response = match method {
            "GET" => client.get(format!("{base}{path}")).send().await,
            "POST" => {
                client
                    .post(format!("{base}{path}"))
                    .json(&json!({}))
                    .send()
                    .await
            }
            "PUT" => {
                client
                    .put(format!("{base}{path}"))
                    .json(&json!({}))
                    .send()
                    .await
            }
            "DELETE" => client.delete(format!("{base}{path}")).send().await,
            other => panic!("unsupported method {other}"),
        }
        .expect("request");
        assert_eq!(response.status().as_u16(), 404, "{method} {path}");
        let body: Value = response.json().await.expect("error envelope");
        assert_eq!(
            body["error"]["code"], "not_found",
            "{method} {path}: {body}"
        );
        assert_eq!(
            body["error"]["type"], "not_found_error",
            "{method} {path}: {body}"
        );
    }
    handle.abort();
}

#[tokio::test]
async fn benchmarks_crud_and_nan_400() {
    let state = store_state(vec![test_route("test-model")], Arc::new(UnavailableBackend)).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/api/v1/benchmarks"))
        .json(&json!({
            "engine": "llama-cpp",
            "route": "test-model",
            "ttft_ms": 12.5,
            "decode_tok_s": 42.0,
            "peak_gtt_bytes": 1_000_000,
            "notes": "first run"
        }))
        .send()
        .await
        .expect("create benchmark");
    assert_eq!(response.status().as_u16(), 201);
    let benchmark: Value = response.json().await.expect("benchmark json");
    let benchmark_id = benchmark["id"].as_str().expect("benchmark id").to_string();
    assert_eq!(benchmark["engine"], "llama-cpp");

    let (status, body) =
        get_json(&client, &format!("{base}/api/v1/benchmarks/{benchmark_id}")).await;
    assert_eq!(status, 200);
    assert_eq!(body["ttft_ms"], 12.5);

    // A raw `NaN` literal is invalid JSON; the body parse fails
    // with `400` before the store layer (which also rejects `NaN`
    // measurements with a mapped `400`, covered in `strixd-store`).
    let response = client
        .post(format!("{base}/api/v1/benchmarks"))
        .header("content-type", "application/json")
        .body(r#"{"engine":"llama-cpp","ttft_ms":NaN}"#)
        .send()
        .await
        .expect("NaN benchmark request");
    assert_eq!(response.status().as_u16(), 400);

    let response = client
        .post(format!("{base}/api/v1/benchmarks"))
        .json(&json!({ "engine": "llama-cpp", "peak_gtt_bytes": -1 }))
        .send()
        .await
        .expect("negative peak benchmark");
    assert_eq!(response.status().as_u16(), 400);

    let response = client
        .delete(format!("{base}/api/v1/benchmarks/{benchmark_id}"))
        .send()
        .await
        .expect("delete benchmark");
    assert_eq!(response.status().as_u16(), 200);
    let (status, _) = get_json(&client, &format!("{base}/api/v1/benchmarks/{benchmark_id}")).await;
    assert_eq!(status, 404);
    handle.abort();
}

#[tokio::test]
async fn spa_fallback_matrix() {
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let root_response = client
        .get(format!("{base}/"))
        .send()
        .await
        .expect("root request");
    // Hermetic in both environments: a CI rust-job checkout embeds
    // only `web/dist/.gitkeep` (no web build ran there), so the
    // contract is the explicit 503; a locally built dist serves 200.
    let root_status = root_response.status().as_u16();
    let root_type = root_response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let root_body = root_response.text().await.expect("root body");
    if root_status == 503 {
        let body: Value = serde_json::from_str(&root_body).expect("503 json");
        assert_eq!(body["error"]["code"], "embedded_ui_missing");
    } else {
        assert_eq!(root_status, 200);
        assert!(root_type.contains("text/html"), "got {root_type}");
        assert!(
            root_body.contains("<div id=\"root\"") || root_body.contains("<html"),
            "index body: {root_body}"
        );
    }

    let spa_response = client
        .get(format!("{base}/some/spa/route"))
        .send()
        .await
        .expect("spa route request");
    assert_eq!(spa_response.status().as_u16(), root_status);
    let spa_body = spa_response.text().await.expect("spa body");
    assert_eq!(spa_body, root_body);

    // A real embedded asset serves its bytes; a missing asset is
    // a JSON `404`, never the index.
    let assets_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist/assets");
    if let Ok(entries) = std::fs::read_dir(&assets_dir)
        && let Some(entry) = entries.flatten().next()
    {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let response = client
            .get(format!("{base}/assets/{file_name}"))
            .send()
            .await
            .expect("asset request");
        assert_eq!(response.status().as_u16(), 200, "asset {file_name}");
        let bytes = response.bytes().await.expect("asset bytes");
        assert!(!bytes.is_empty());
    }
    let (status, body) = get_json(&client, &format!("{base}/assets/missing.js")).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "not_found");

    // API unknowns are JSON `404`, not the SPA.
    let (status, body) = get_json(&client, &format!("{base}/api/v1/unknown")).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "not_found");
    let (status, _) = get_json(&client, &format!("{base}/v1/unknown")).await;
    assert_eq!(status, 404);

    // Non-GET SPA paths do not fall back to the index.
    let response = client
        .post(format!("{base}/some/spa/route"))
        .body("{}")
        .send()
        .await
        .expect("post spa route");
    assert_eq!(response.status().as_u16(), 404);
    handle.abort();
}

#[tokio::test]
async fn spa_fallback_serves_embedded_fonts_with_woff2_mime_never_index() {
    // #250: the Blood & Steel @font-face URLs live under `/fonts/`.
    // When the embedded dist contains them they must be served as
    // `font/woff2` with their exact bytes; missing font/favicon
    // paths are a JSON 404, never the SPA index.
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let fonts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist/fonts");
    for file_name in [
        "cinzel-46932d16.woff2",
        "ibm-plex-sans-868a235a.woff2",
        "jetbrains-mono-0a7197f9.woff2",
    ] {
        let expected = std::fs::read(fonts_dir.join(file_name)).ok();
        let response = client
            .get(format!("{base}/fonts/{file_name}"))
            .send()
            .await
            .expect("font request");
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let bytes = response.bytes().await.expect("font bytes");
        if let Some(expected) = expected {
            assert_eq!(status, 200, "font {file_name}");
            assert_eq!(content_type, "font/woff2", "font {file_name}");
            assert_eq!(bytes.as_ref(), expected.as_slice(), "font {file_name}");
        } else {
            // CI's rust job embeds only `web/dist/.gitkeep`: the
            // contract is still a JSON 404, never index.html/503.
            assert_eq!(status, 404, "missing font {file_name}");
            assert!(
                content_type.contains("application/json"),
                "missing font {file_name} content-type: {content_type}"
            );
            let body: Value = serde_json::from_slice(&bytes).expect("font error json");
            assert_eq!(body["error"]["code"], "not_found", "{file_name}: {body}");
        }
    }

    for path in ["/fonts/missing.woff2", "/favicon.ico"] {
        let response = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("asset probe");
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let bytes = response.bytes().await.expect("probe bytes");
        assert!(
            !content_type.contains("text/html"),
            "{path} must not fall back to index.html (status {status}, content-type {content_type})"
        );
        if status == 404 {
            let body: Value = serde_json::from_slice(&bytes).expect("404 json");
            assert_eq!(body["error"]["code"], "not_found", "{path}: {body}");
        } else {
            assert_eq!(status, 200, "{path}");
            assert!(!bytes.is_empty(), "{path}");
        }
    }
    handle.abort();
}

#[tokio::test]
async fn api_auth_non_loopback_requires_bearer_loopback_open() {
    let keys = api_keys_from_plaintext(&["secret".to_string()]);
    let state = GatewayState::new(
        vec![test_route("test-model")],
        keys,
        None,
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .get(format!("{base}/api/v1/slots"))
        .send()
        .await
        .expect("no-key slots request");
    assert_eq!(response.status().as_u16(), 401);

    let response = client
        .get(format!("{base}/api/v1/slots"))
        .bearer_auth("wrong-key")
        .send()
        .await
        .expect("wrong-key slots request");
    assert_eq!(response.status().as_u16(), 401);

    // S-40: env-minted keys are inference-scoped by default —
    // valid credential, insufficient tier for management (403,
    // distinct from the 401s above for missing/invalid keys).
    let response = client
        .get(format!("{base}/api/v1/slots"))
        .bearer_auth("secret")
        .send()
        .await
        .expect("right-key slots request");
    assert_eq!(response.status().as_u16(), 403);

    // `/healthz` stays public even on a non-loopback bind.
    let (status, _) = get_json(&client, &format!("{base}/healthz")).await;
    assert_eq!(status, 200);
    handle.abort();

    // M9 simplification: the UI token is accepted as a bearer
    // credential on the management API too.
    let state = GatewayState::new(
        vec![test_route("test-model")],
        Vec::new(),
        Some("ui-secret".to_string()),
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("ui-token state");
    let (base, handle) = spawn_gateway(state).await;
    let response = client
        .get(format!("{base}/api/v1/slots"))
        .bearer_auth("ui-secret")
        .send()
        .await
        .expect("ui-token slots request");
    assert_eq!(response.status().as_u16(), 200);
    handle.abort();

    // Loopback binds stay open without any credential (covered
    // implicitly by every other test in this suite).
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let (status, _) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    assert_eq!(status, 200);
    handle.abort();
}

fn assert_rfc3339_utc(value: &str) {
    // `2026-12-21T09:00:00+00:00` shape: fixed separators and the
    // `+00:00` offset the sibling validator requires.
    let bytes = value.as_bytes();
    assert_eq!(bytes.len(), 25, "evaluated_at: {value}");
    assert_eq!(bytes[4], b'-');
    assert_eq!(bytes[7], b'-');
    assert_eq!(bytes[10], b'T');
    assert_eq!(bytes[13], b':');
    assert_eq!(bytes[16], b':');
    assert!(value.ends_with("+00:00"), "evaluated_at: {value}");
    for index in [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18] {
        assert!(
            bytes[index].is_ascii_digit(),
            "evaluated_at digit at {index}: {value}"
        );
    }
}

async fn post_gate_report(client: &reqwest::Client, base: &str, payload: Value) -> (u16, Value) {
    let response = client
        .post(format!("{base}/api/v1/benchmarks/gate-report"))
        .json(&payload)
        .send()
        .await
        .expect("gate report request");
    let status = response.status().as_u16();
    let body = response.json().await.expect("gate report json");
    (status, body)
}

#[tokio::test]
async fn gate_report_valid_document_without_store() {
    // No store configured: the export document is still returned
    // (the benchmark row is skipped).
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let sha256 = "a".repeat(64);
    let (status, body) = post_gate_report(
        &client,
        &base,
        json!({
            "runner_id": "gufo-rocm-gfx1151",
            "version": "1.2.3",
            "sha256": sha256,
            "url": "https://example.invalid/gufo.deb",
            "result": "pass",
            "hardware": { "model": "Strix Halo" },
            "metrics": { "ttft_ms": 12.5, "engine": "gufo" },
            "engine": "gufo"
        }),
    )
    .await;
    assert_eq!(status, 200, "body: {body}");
    let keys: std::collections::BTreeSet<&str> = body
        .as_object()
        .expect("document object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "evaluated_at",
            "hardware",
            "metrics",
            "result",
            "runner_id",
            "schema",
            "sha256",
            "url",
            "version"
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(body["schema"], "strixd.verified-gate.v1");
    assert_eq!(body["runner_id"], "gufo-rocm-gfx1151");
    assert_eq!(body["result"], "pass");
    assert_eq!(body["sha256"], sha256.as_str());
    assert_eq!(body["version"], "1.2.3");
    assert_eq!(body["url"], "https://example.invalid/gufo.deb");
    assert_eq!(body["hardware"], json!({ "model": "Strix Halo" }));
    assert_rfc3339_utc(body["evaluated_at"].as_str().expect("evaluated_at"));
    handle.abort();
}

#[tokio::test]
async fn gate_report_minimal_document_omits_optionals() {
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = post_gate_report(
        &client,
        &base,
        json!({
            "runner_id": "gufo-rocm-gfx1151",
            "version": "1.2.3",
            "sha256": "b".repeat(64),
            "result": "fail"
        }),
    )
    .await;
    assert_eq!(status, 200, "body: {body}");
    let keys: std::collections::BTreeSet<&str> = body
        .as_object()
        .expect("document object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "evaluated_at",
            "result",
            "runner_id",
            "schema",
            "sha256",
            "version"
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(body["result"], "fail");
    handle.abort();
}

#[tokio::test]
async fn gate_report_rejects_uppercase_sha_bad_url_and_bad_result() {
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let valid = json!({
        "runner_id": "gufo-rocm-gfx1151",
        "version": "1.2.3",
        "sha256": "a".repeat(64),
        "result": "pass"
    });

    let mut uppercase = valid.clone();
    uppercase["sha256"] = json!("A".repeat(64));
    let (status, body) = post_gate_report(&client, &base, uppercase).await;
    assert_eq!(status, 400, "uppercase sha body: {body}");
    assert_eq!(body["error"]["code"], "invalid_request");

    let mut short = valid.clone();
    short["sha256"] = json!("abc");
    let (status, _) = post_gate_report(&client, &base, short).await;
    assert_eq!(status, 400);

    let mut bad_url = valid.clone();
    bad_url["url"] = json!("http://example.invalid/gufo.deb");
    let (status, _) = post_gate_report(&client, &base, bad_url).await;
    assert_eq!(status, 400);

    let mut empty_host = valid.clone();
    empty_host["url"] = json!("https:///gufo.deb");
    let (status, _) = post_gate_report(&client, &base, empty_host).await;
    assert_eq!(status, 400);

    let mut bad_result = valid.clone();
    bad_result["result"] = json!("passed");
    let (status, _) = post_gate_report(&client, &base, bad_result).await;
    assert_eq!(status, 400);

    let mut spaced_runner = valid.clone();
    spaced_runner["runner_id"] = json!("gufo rocm");
    let (status, _) = post_gate_report(&client, &base, spaced_runner).await;
    assert_eq!(status, 400);

    let mut bad_metrics = valid.clone();
    bad_metrics["metrics"] = json!("not-an-object");
    let (status, _) = post_gate_report(&client, &base, bad_metrics).await;
    assert_eq!(status, 400);

    handle.abort();
}

#[tokio::test]
async fn gate_report_with_store_persists_benchmark_row() {
    let state = store_state(vec![test_route("test-model")], Arc::new(UnavailableBackend)).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = post_gate_report(
        &client,
        &base,
        json!({
            "runner_id": "gufo-rocm-gfx1151",
            "version": "1.2.3",
            "sha256": "c".repeat(64),
            "result": "pass",
            "metrics": {
                "engine": "gufo",
                "ttft_ms": 42.5,
                "decode_tok_s": 7.0,
                "peak_gtt_bytes": 2048,
                "route": "test-model"
            }
        }),
    )
    .await;
    assert_eq!(status, 200, "body: {body}");

    let (status, benchmarks) = get_json(&client, &format!("{base}/api/v1/benchmarks")).await;
    assert_eq!(status, 200);
    let rows = benchmarks.as_array().expect("benchmarks array");
    assert_eq!(rows.len(), 1, "rows: {benchmarks}");
    assert_eq!(rows[0]["engine"], "gufo");
    assert_eq!(rows[0]["ttft_ms"], 42.5);
    assert_eq!(rows[0]["route"], "test-model");
    let stored: Value = serde_json::from_str(rows[0]["report_json"].as_str().expect("report_json"))
        .expect("stored report json");
    assert_eq!(stored["schema"], "strixd.verified-gate.v1");
    assert_eq!(stored["runner_id"], "gufo-rocm-gfx1151");
    assert_eq!(stored["sha256"], "c".repeat(64).as_str());
    handle.abort();
}

#[tokio::test]
async fn memory_endpoint_returns_503_for_backend_without_memory_status() {
    let state = common::loopback_state(
        Vec::new(),
        Arc::new(strixd_gateway::UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = common::spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/api/v1/memory"))
        .send()
        .await
        .expect("memory request");
    assert_eq!(response.status().as_u16(), 503);
    handle.abort();
}

#[tokio::test]
async fn connect_endpoint_generates_per_route_snippets_and_ignores_bad_origin() {
    use strixd_core::{Assignment, FootprintSource, RecipeMemory, RecipeTask, TuneOverrides};
    let llm = sample_recipe();
    let mut embed = sample_recipe();
    embed.id = "recipes/embed".to_string();
    embed.name = "Embed Recipe".to_string();
    embed.task = RecipeTask::Embedding;
    embed.memory = RecipeMemory {
        estimated_ram_gib: 1.0,
        min_host_ram_gib: 16,
        context_assumption: None,
        kv_mib_per_1k_tokens: None,
        source: FootprintSource::Measured,
        measured_on: Some("2026-12-01".to_string()),
    };
    let assignments = vec![
        Assignment {
            name: "fast-chat".to_string(),
            recipe_id: llm.id.clone(),
            tune_ref: None,
            execution_mode: None,
            pinned: false,
            priority: None,
            overrides: TuneOverrides::default(),
            max_inflight: None,
        },
        Assignment {
            name: "embed".to_string(),
            recipe_id: embed.id.clone(),
            tune_ref: None,
            execution_mode: None,
            pinned: false,
            priority: None,
            overrides: TuneOverrides::default(),
            max_inflight: None,
        },
    ];
    let backend = Arc::new(
        MockBackend::empty()
            .with_recipes(vec![llm, embed])
            .with_assignments(assignments),
    );
    let state = loopback_state(
        vec![test_route("fast-chat"), test_route("embed")],
        backend,
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/connect?origin=http%3A%2F%2Fgateway.local%3A8080"),
    )
    .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["base_url"], "http://gateway.local:8080");
    let routes = body["routes"].as_array().expect("routes");
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0]["alias"], "fast-chat");
    assert_eq!(routes[0]["task"], "llm");
    assert_eq!(routes[0]["openai_base_url"], "http://gateway.local:8080/v1");
    let curl = routes[0]["snippets"][0]["text"].as_str().expect("curl");
    assert!(curl.contains("/v1/chat/completions"), "{curl}");
    assert!(curl.contains("\"model\":\"fast-chat\""), "{curl}");
    assert!(!curl.contains("secret"), "no credentials embedded: {curl}");
    assert_eq!(routes[1]["task"], "embedding");
    let embed_curl = routes[1]["snippets"][0]["text"].as_str().expect("curl");
    assert!(embed_curl.contains("/v1/embeddings"), "{embed_curl}");

    // Invalid origin values are never echoed into generated commands.
    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/connect?origin=javascript%3Aalert(1)"),
    )
    .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["base_url"], "http://127.0.0.1:8080");
    assert!(!body.to_string().contains("javascript:"), "{body}");
    handle.abort();
}

#[tokio::test]
async fn settings_status_reports_ports_restart_flag_and_secret_booleans_only() {
    let root = TempRoot::new("settings-status");
    let config_path = root.path.join("config.toml");
    std::fs::write(&config_path, "bind_addr = \"127.0.0.1:9090\"\n").expect("write config");
    let boot_config = StrixdConfig {
        bind_addr: "127.0.0.1:8080".to_string(),
        ..StrixdConfig::default()
    };
    let keys = api_keys_from_plaintext(&["super-secret-env-key".to_string()]);
    let state = GatewayState::new(
        Vec::new(),
        keys,
        Some("ui-token-secret".to_string()),
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("state")
    .with_config(boot_config)
    .with_config_path(Some(config_path.clone()));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/settings/status")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["running_port"], 8080);
    assert_eq!(body["configured_port"], 9090);
    assert_eq!(body["restart_required"], true);
    assert_eq!(body["config_readable"], true);
    assert_eq!(body["secrets"]["ui_token_set"], true);
    assert_eq!(body["secrets"]["api_key_set"], true);
    let text = body.to_string();
    assert!(!text.contains("ui-token-secret"), "{text}");
    assert!(!text.contains("super-secret-env-key"), "{text}");
    assert!(!text.contains("key_hash"), "{text}");

    // Editing the on-disk config back to the running port clears
    // restart_required without restarting the process.
    std::fs::write(&config_path, "bind_addr = \"127.0.0.1:8080\"\n").expect("rewrite config");
    let (status, body) = get_json(&client, &format!("{base}/api/v1/settings/status")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["configured_port"], 8080);
    assert_eq!(body["restart_required"], false);

    // Missing/illegal config path content (jam invalid TOML) reports
    // unreadable/unknown without leaking file contents or secrets.
    std::fs::write(&config_path, "bind_addr = [\nnot-valid-toml").expect("write broken");
    let (status, body) = get_json(&client, &format!("{base}/api/v1/settings/status")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["config_readable"], false);
    assert_eq!(body["configured_port"], Value::Null);
    assert!(!body.to_string().contains("not-valid-toml"), "{body}");
    handle.abort();
}

#[tokio::test]
async fn settings_status_without_secrets_reports_false_booleans() {
    let state = loopback_state(Vec::new(), Arc::new(UnavailableBackend), Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/settings/status")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["secrets"]["ui_token_set"], false);
    assert_eq!(body["secrets"]["api_key_set"], false);
    assert_eq!(body["running_port"], 8080);
    assert_eq!(body["configured_port"], 8080);
    assert_eq!(body["restart_required"], false);
    handle.abort();
}

#[tokio::test]
async fn unload_refuses_in_use_slot_with_409_and_keeps_it_loaded() {
    let backend = Arc::new(
        MockBackend::empty()
            .with_slots(vec![sample_slot("busy", false)])
            .with_in_use(2),
    );
    let state = loopback_state(Vec::new(), backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .delete(format!("{base}/api/v1/slots/busy"))
        .send()
        .await
        .expect("unload request");
    assert_eq!(response.status().as_u16(), 409);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "slot_in_use");
    assert_eq!(body["error"]["details"]["in_use"], 2);
    let (_, slots) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    assert_eq!(slots["slots"].as_array().expect("slots").len(), 1);
    handle.abort();

    // Once drained (in_use == 0) the same unload succeeds.
    let backend = Arc::new(
        MockBackend::empty()
            .with_slots(vec![sample_slot("busy", false)])
            .with_in_use(0),
    );
    let state = loopback_state(Vec::new(), backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let response = client
        .delete(format!("{base}/api/v1/slots/busy"))
        .send()
        .await
        .expect("unload request");
    assert_eq!(response.status().as_u16(), 200);
    handle.abort();
}

#[tokio::test]
async fn startup_models_restore_loads_primary_first_and_failures_are_non_fatal() {
    use strixd_core::StartupModel;
    let backend = Arc::new(MockBackend::with_target(
        "http://127.0.0.1:1".to_string(),
        Engine::LlamaCpp,
    ));
    let config = StrixdConfig {
        startup_models: vec![
            StartupModel {
                model: "alpha".to_string(),
                primary: false,
            },
            StartupModel {
                model: "beta".to_string(),
                primary: true,
            },
            StartupModel {
                model: "gamma".to_string(),
                primary: false,
            },
        ],
        ..StrixdConfig::default()
    };
    let state = GatewayState::new(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
    )
    .expect("state")
    .with_config(config);
    let outcomes = state.spawn_startup_models().await.expect("join");
    let order: Vec<&str> = outcomes.iter().map(|o| o.model.as_str()).collect();
    assert_eq!(order, vec!["beta", "alpha", "gamma"]);
    assert!(outcomes[0].primary);
    assert!(
        outcomes
            .iter()
            .all(|o| o.status == strixd_gateway::StartupOutcomeStatus::Loaded)
    );
    assert_eq!(backend.ensure_calls(), vec!["beta", "alpha", "gamma"]);

    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/startup-models")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["models"][0]["model"], "beta");
    assert_eq!(body["models"][0]["primary"], true);
    assert_eq!(body["outcomes"][0]["status"], "loaded");
    handle.abort();

    // Per-entry failure is recorded and boot/gateway stays healthy.
    let failing = Arc::new(MockBackend::failing("slot adapter unavailable"));
    let config = StrixdConfig {
        startup_models: vec![StartupModel {
            model: "broken".to_string(),
            primary: true,
        }],
        ..StrixdConfig::default()
    };
    let state = GatewayState::new(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        failing,
    )
    .expect("state")
    .with_config(config);
    let outcomes = state.spawn_startup_models().await.expect("join");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        outcomes[0].status,
        strixd_gateway::StartupOutcomeStatus::Failed
    );
    assert!(
        outcomes[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("unavailable"))
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/health")).await;
    assert_eq!(status, 200, "health body: {body}");
    handle.abort();
}

#[tokio::test]
async fn startup_models_put_normalizes_and_writes_atomically() {
    use strixd_core::StartupModel;
    let root = TempRoot::new("startup-put");
    let config_path = root.path.join("config.toml");
    std::fs::write(&config_path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed config");
    let state = GatewayState::new(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("state")
    .with_config(StrixdConfig::default())
    .with_config_path(Some(config_path.clone()));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .put(format!("{base}/api/v1/startup-models"))
        .json(&json!({
            "models": [
                { "model": " beta ", "primary": false },
                { "model": "alpha", "primary": false },
                { "model": "beta", "primary": false }
            ]
        }))
        .send()
        .await
        .expect("put startup models");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("json");
    assert_eq!(
        body["models"],
        json!([
            { "model": "beta", "primary": true },
            { "model": "alpha" }
        ])
    );
    assert_eq!(body["requires_restart"], true);
    let disk = StrixdConfig::load_or_default(&config_path).expect("disk config");
    assert_eq!(
        disk.startup_models,
        vec![
            StartupModel {
                model: "beta".to_string(),
                primary: true,
            },
            StartupModel {
                model: "alpha".to_string(),
                primary: false,
            }
        ]
    );

    let (status, list) = get_json(&client, &format!("{base}/api/v1/startup-models")).await;
    assert_eq!(status, 200, "list body: {list}");
    assert_eq!(list["models"][0]["model"], "beta");
    assert_eq!(list["models"][0]["primary"], true);

    // A second edit (the normal Add/Remove workflow) uses the persisted
    // config as its base and must not 409 against the stale boot snapshot.
    let response = client
        .put(format!("{base}/api/v1/startup-models"))
        .json(&json!({
            "models": [
                { "model": "beta", "primary": true },
                { "model": "alpha", "primary": false },
                { "model": "gamma", "primary": false }
            ]
        }))
        .send()
        .await
        .expect("second put startup models");
    assert_eq!(response.status().as_u16(), 200);
    let disk = StrixdConfig::load_or_default(&config_path).expect("disk config after second put");
    let models: Vec<&str> = disk
        .startup_models
        .iter()
        .map(|entry| entry.model.as_str())
        .collect();
    assert_eq!(models, vec!["beta", "alpha", "gamma"]);

    // Invalid name is validated before write: 400 and disk untouched.
    let before = std::fs::read(&config_path).expect("read before");
    let response = client
        .put(format!("{base}/api/v1/startup-models"))
        .json(&json!({ "models": [{ "model": "bad name", "primary": false }] }))
        .send()
        .await
        .expect("invalid put");
    assert_eq!(response.status().as_u16(), 400);
    let error: Value = response.json().await.expect("error json");
    assert_eq!(error["error"]["code"], "invalid_request");
    assert_eq!(std::fs::read(&config_path).expect("read after"), before);
    handle.abort();
}

#[tokio::test]
async fn startup_models_put_without_config_path_is_503() {
    let state = loopback_state(Vec::new(), Arc::new(UnavailableBackend), Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .put(format!("{base}/api/v1/startup-models"))
        .json(&json!({ "models": [] }))
        .send()
        .await
        .expect("put");
    assert_eq!(response.status().as_u16(), 503);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "config_not_configured");
    handle.abort();
}

#[tokio::test]
async fn local_model_scan_pairs_companions_and_reports_incomplete_split() {
    let root = TempRoot::new("local-scan");
    let models = root.path.join("models");
    std::fs::create_dir_all(models.join("qwen4")).expect("mkdir");
    std::fs::write(models.join("qwen4/qwen4-00001-of-00002.gguf"), b"12345").expect("shard1");
    std::fs::write(models.join("qwen4/qwen4-00002-of-00002.gguf"), b"67").expect("shard2");
    std::fs::write(models.join("qwen4/partial-00001-of-00003.gguf"), b"x").expect("partial");
    std::fs::write(models.join("qwen4/mmproj-qwen4-BF16.gguf"), b"mm").expect("mmproj");
    let config = StrixdConfig {
        tier_store: TierStore {
            model_dir: models.clone(),
            nvme_tier_dir: None,
        },
        ..StrixdConfig::default()
    };
    let state = GatewayState::new(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("state")
    .with_config(config);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/models/scan")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["scan_roots"][0]["exists"], true);
    let entries = body["entries"].as_array().expect("entries");
    let complete = entries
        .iter()
        .find(|entry| entry["name"] == "qwen4.gguf")
        .expect("complete main entry");
    assert_eq!(complete["actionable"], true);
    assert_eq!(complete["shard_total"], 2);
    assert_eq!(complete["shards_present"], 2);
    let companions = complete["companions"].as_array().expect("companions");
    assert_eq!(companions.len(), 1);
    assert_eq!(companions[0]["role"], "mmproj");
    let partial = entries
        .iter()
        .find(|entry| entry["name"] == "partial.gguf")
        .expect("incomplete entry");
    assert_eq!(partial["actionable"], false);
    assert_eq!(
        partial["reason"],
        "incomplete split GGUF: 1 of 3 shards present"
    );
    assert!(!body.to_string().contains("Runtime Only"));
    handle.abort();
}

#[tokio::test]
async fn model_scan_and_download_dest_paths_are_absolute() {
    let root = TempRoot::new("absolute-tier");
    let model_dir = root.path.join("models");
    let config = StrixdConfig {
        tier_store: TierStore {
            model_dir: model_dir.clone(),
            nvme_tier_dir: None,
        },
        ..StrixdConfig::default()
    };
    let state = store_state(vec![], Arc::new(UnavailableBackend))
        .await
        .with_config(config)
        .with_downloader(Downloader::with_allow_loopback_for_tests(
            reqwest::Client::new(),
        ));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, body) = get_json(&client, &format!("{base}/api/v1/models/scan")).await;
    assert_eq!(status, 200, "scan body: {body}");
    let scan_root = body["scan_roots"][0]["path"]
        .as_str()
        .expect("scan root path");
    assert_eq!(Path::new(scan_root), model_dir.as_path());
    assert!(
        Path::new(scan_root).is_absolute(),
        "scan root must be absolute: {scan_root}"
    );

    let response = client
        .post(format!("{base}/api/v1/downloads"))
        .json(&json!({
            "source": "http://127.0.0.1:1/model.gguf",
            "dest_path": "cwd-probe.bin"
        }))
        .send()
        .await
        .expect("post download");
    assert_eq!(response.status().as_u16(), 201);
    let created: Value = response.json().await.expect("download json");
    let dest_path = created["dest_path"].as_str().expect("dest_path");
    let dest = Path::new(dest_path);
    assert!(
        dest.is_absolute(),
        "dest_path must be absolute: {dest_path}"
    );
    let canonical_model_dir = std::fs::canonicalize(&model_dir).expect("canonical model_dir");
    assert_eq!(dest.parent(), Some(canonical_model_dir.as_path()));
    assert_eq!(
        dest.file_name().and_then(|name| name.to_str()),
        Some("cwd-probe.bin")
    );
    handle.abort();
}

/// Minimal backend exposing only fit/memory fixtures for MB-08 API tests.
struct StatusBackend {
    fit: strixd_runtime::FitAssessment,
    memory: strixd_gateway::MemoryStatus,
}

impl strixd_gateway::SlotBackend for StatusBackend {
    fn ensure_loaded(
        &self,
        _alias: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<strixd_gateway::UpstreamTarget, strixd_gateway::GatewayError>,
                > + Send,
        >,
    > {
        Box::pin(async {
            Err(strixd_gateway::GatewayError::Backend(
                "fixture backend".to_string(),
            ))
        })
    }

    fn touch(
        &self,
        _alias: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async {})
    }

    fn assess_fit(
        &self,
        recipe_id: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<strixd_runtime::FitAssessment, strixd_gateway::GatewayError>,
                > + Send,
        >,
    > {
        let recipe_id = recipe_id.to_string();
        let fit = self.fit.clone();
        Box::pin(async move {
            if fit.recipe_id == recipe_id {
                Ok(fit)
            } else {
                Err(strixd_gateway::GatewayError::Backend(
                    "recipe not found".to_string(),
                ))
            }
        })
    }

    fn memory_status(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<strixd_gateway::MemoryStatus, strixd_gateway::GatewayError>,
                > + Send,
        >,
    > {
        let memory = self.memory;
        Box::pin(async move { Ok(memory) })
    }
}

fn status_backend() -> Arc<StatusBackend> {
    const GIB: u64 = 1024 * 1024 * 1024;
    Arc::new(StatusBackend {
        fit: strixd_runtime::FitAssessment {
            recipe_id: "test".to_string(),
            verdict: strixd_runtime::FitVerdict::Unknown,
            reason: "fixture fit".to_string(),
            need_bytes: 100 * GIB,
            free_bytes: None,
            allocatable_bytes: 250 * GIB,
            context_advisory: None,
            memory_source: strixd_core::FootprintSource::default(),
            measured_on: None,
            context_assumption: None,
            kv_mib_per_1k_tokens: 8,
            demand_bytes: Some(75 * GIB),
        },
        memory: strixd_gateway::MemoryStatus {
            configured_max_bytes: 128 * GIB,
            configured_reserve_bytes: 8 * GIB,
            configured_allocatable_bytes: 120 * GIB,
            live_pool_bytes: Some(120 * GIB),
            effective_allocatable_bytes: 120 * GIB,
            estimated_used_bytes: 40 * GIB,
            live_used_bytes: Some(28 * GIB),
            live_total_bytes: Some(120 * GIB),
            host_ram_gib: Some(128),
            headroom_bytes: 0,
            outstanding_promised_bytes: Some(12 * GIB),
            host_guard: Some(strixd_core::host_guard::HostGuardStatus {
                gpu_usable_free_bytes: Some(32 * GIB),
                order9_free_bytes: Some(16 * GIB),
                reserve_bytes: 4 * GIB,
                buddy_margin_bytes: 512 * 1024 * 1024,
                gpu_usable_after_reserve_bytes: Some(28 * GIB),
                contiguous_after_margin_bytes: Some(16 * GIB - 512 * 1024 * 1024),
                ok: Some(true),
            }),
        },
    })
}

#[test]
fn host_guard_constants_match_between_sysfs_and_core() {
    assert_eq!(
        strixd_sysfs::guard::DEFAULT_HOST_RESERVE_BYTES,
        strixd_core::host_guard::DEFAULT_HOST_RESERVE_BYTES
    );
    assert_eq!(
        strixd_sysfs::guard::DEFAULT_BUDDY_MARGIN_BYTES,
        strixd_core::host_guard::DEFAULT_BUDDY_MARGIN_BYTES
    );
    assert_eq!(
        strixd_sysfs::guard::ORDER9_BLOCK_BYTES,
        strixd_core::host_guard::ORDER9_BLOCK_BYTES
    );
}

#[tokio::test]
async fn recipe_fit_sessions_query_returns_demand_mapped_session_fit() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let backend = status_backend();
    let state = loopback_state(Vec::new(), backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, body) = get_json(&client, &format!("{base}/api/v1/recipes/test/fit")).await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["demand_bytes"], json!(75 * GIB));
    assert!(
        body.get("session_fit").is_none(),
        "no sessions query: {body}"
    );

    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/recipes/test/fit?sessions=4"),
    )
    .await;
    assert_eq!(status, 200, "body: {body}");
    let fit = &body["session_fit"];
    assert_eq!(fit["kind"], "shared", "fit: {fit}");
    assert_eq!(fit["full_sessions"], 2);
    assert_eq!(fit["cap_bytes"], json!(100 * GIB));
    assert_eq!(fit["sessions"], 4);
    assert_eq!(fit["session_bytes"], json!(100 * GIB));
    assert_eq!(fit["demand_bytes"], json!(75 * GIB));
    assert_eq!(fit["capacity_bytes"], json!(250 * GIB));

    // Zero-session edge returns fits/full_sessions 0/cap 0 as coded.
    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/recipes/test/fit?sessions=0"),
    )
    .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["session_fit"]["kind"], "fits");
    assert_eq!(body["session_fit"]["full_sessions"], 0);
    assert_eq!(body["session_fit"]["cap_bytes"], 0);

    let response = client
        .get(format!("{base}/api/v1/recipes/test/fit?sessions=abc"))
        .send()
        .await
        .expect("invalid sessions request");
    assert_eq!(response.status().as_u16(), 400);
    handle.abort();
}

#[tokio::test]
async fn memory_endpoint_serializes_host_guard_and_promised_vs_mapped() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let backend = status_backend();
    let state = loopback_state(Vec::new(), backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/memory")).await;
    assert_eq!(status, 200, "body: {body}");
    // PB-02 fields remain present (additive serialization).
    assert_eq!(body["configured_max_bytes"], json!(128 * GIB));
    assert_eq!(body["estimated_used_bytes"], json!(40 * GIB));
    assert_eq!(body["live_used_bytes"], json!(28 * GIB));
    assert_eq!(body["outstanding_promised_bytes"], json!(12 * GIB));
    let guard = &body["host_guard"];
    assert_eq!(guard["gpu_usable_free_bytes"], json!(32 * GIB));
    assert_eq!(guard["order9_free_bytes"], json!(16 * GIB));
    assert_eq!(guard["reserve_bytes"], json!(4 * GIB));
    assert_eq!(guard["buddy_margin_bytes"], json!(512 * 1024 * 1024));
    assert_eq!(guard["ok"], true);
    handle.abort();
}
