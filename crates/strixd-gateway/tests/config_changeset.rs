//! S-28 (#52): `POST /api/v1/config/preview` +
//! `PUT /api/v1/config` over the atomic locked writer.
//!
//! Acceptance coverage: preview changeset deep-equals the PUT
//! changeset; an external edit between preview and PUT answers
//! `409 config_conflict` with the external version intact; a
//! held sidecar lock answers `503 config.lock_busy`; unknown
//! leaves answer S-10 `400` details; `memory_budget` patches
//! report `requires_restart`; PUT is audited, preview is not.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::StrixdConfig;
use strixd_gateway::GatewayState;
use strixd_store::Store;

use common::{MockBackend, spawn_gateway};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "strixd-config-http-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Seeds `config.toml` with an explicit small memory budget so
/// patches have room to grow, and returns its path.
fn seed_config(dir: &Path) -> PathBuf {
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "bind_addr = \"127.0.0.1:8080\"\n\n[memory_budget]\nmax_bytes = 100000000000\nreserve_bytes = 1000000000\n",
    )
    .expect("seed config");
    path
}

fn config_state(store: Store, config_path: Option<PathBuf>) -> GatewayState {
    let config = match &config_path {
        Some(path) => StrixdConfig::load_or_default(path).expect("seeded config loads"),
        None => StrixdConfig::default(),
    };
    GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
        Some(store),
    )
    .expect("valid state")
    .with_config(config)
    .with_config_path(config_path)
}

const PATCH: &str = r#"{"patch":{"memory_budget":{"max_bytes":300000000000}}}"#;

#[tokio::test]
async fn preview_deep_equals_put_and_put_is_audited_not_preview() {
    let dir = unique_temp_dir("preview-put");
    let path = seed_config(&dir);
    let store = Store::connect_memory().await.expect("memory store");
    let audit_store = store.clone();
    let state = config_state(store, Some(path.clone()));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Preview: compute only, file untouched, no audit row.
    let preview = client
        .post(format!("{base}/api/v1/config/preview"))
        .body(PATCH)
        .send()
        .await
        .expect("preview request");
    assert_eq!(preview.status().as_u16(), 200);
    let preview_body: Value = preview.json().await.expect("preview body");
    assert_eq!(preview_body["requires_restart"], json!(true));
    assert_eq!(
        preview_body["changes"][0]["path"],
        json!("memory_budget.max_bytes")
    );
    assert_eq!(
        preview_body["changes"][0]["apply_class"],
        json!("restart-required")
    );
    assert!(
        std::fs::read_to_string(&path)
            .expect("read seed")
            .contains("max_bytes = 100000000000"),
        "preview must not modify the file"
    );

    // PUT: the applied changeset deep-equals the preview.
    let put = client
        .put(format!("{base}/api/v1/config"))
        .body(PATCH)
        .send()
        .await
        .expect("put request");
    assert_eq!(put.status().as_u16(), 200);
    let put_body: Value = put.json().await.expect("put body");
    assert_eq!(
        put_body["changeset"], preview_body,
        "preview ≡ PUT changeset"
    );
    assert_eq!(put_body["requires_restart"], json!(true));
    assert_eq!(
        put_body["config"]["memory_budget"]["max_bytes"],
        json!(300_000_000_000_u64)
    );
    let on_disk = StrixdConfig::load_or_default(&path).expect("disk config loads");
    assert_eq!(on_disk.memory_budget.max_bytes, 300_000_000_000);

    // Exactly one audit row (the PUT), with applied-config after.
    let rows = audit_store
        .list_audit(None, Some("config.update"), Some("ok"), 10)
        .await
        .expect("list audit");
    assert_eq!(rows.len(), 1, "preview writes no audit row; PUT writes one");
    let after: Value = serde_json::from_str(rows[0].after_json.as_deref().expect("after snapshot"))
        .expect("after is JSON");
    assert_eq!(
        after["memory_budget"]["max_bytes"],
        json!(300_000_000_000_u64)
    );
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn external_edit_between_preview_and_put_conflicts_409() {
    let dir = unique_temp_dir("conflict");
    let path = seed_config(&dir);
    let store = Store::connect_memory().await.expect("memory store");
    let state = config_state(store, Some(path.clone()));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let preview = client
        .post(format!("{base}/api/v1/config/preview"))
        .body(r#"{"patch":{"bind_addr":"127.0.0.1:9090"}}"#)
        .send()
        .await
        .expect("preview request");
    assert_eq!(preview.status().as_u16(), 200);

    // External edit lands after the preview: PUT must conflict
    // (the in-lock expected-before check), never blind-overwrite.
    std::fs::write(&path, "bind_addr = \"127.0.0.1:7070\"\n").expect("external edit");
    let put = client
        .put(format!("{base}/api/v1/config"))
        .body(r#"{"patch":{"bind_addr":"127.0.0.1:9090"}}"#)
        .send()
        .await
        .expect("put request");
    assert_eq!(put.status().as_u16(), 409);
    let body: Value = put.json().await.expect("conflict body");
    assert_eq!(body["error"]["code"], json!("config_conflict"));
    // The external rewrite also dropped the seeded
    // memory_budget leaves (they diverge from the boot base);
    // bind_addr must be named among the diverging paths.
    let paths = body["error"]["details"]["paths"]
        .as_array()
        .expect("paths array");
    assert!(paths.iter().any(|p| p == "bind_addr"), "{paths:?}");
    assert_eq!(
        StrixdConfig::load_or_default(&path)
            .expect("disk loads")
            .bind_addr,
        "127.0.0.1:7070",
        "external version intact"
    );
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn held_sidecar_lock_answers_503_lock_busy() {
    let dir = unique_temp_dir("lockbusy");
    let path = seed_config(&dir);
    // Pre-create a fresh sidecar lockfile, as another live
    // writer process would hold it. The writer spins its full
    // 5s timeout before answering — this test takes ~5s.
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(".lock");
    std::fs::write(PathBuf::from(sidecar), "999999 0\n").expect("plant lockfile");
    let store = Store::connect_memory().await.expect("memory store");
    let state = config_state(store, Some(path.clone()));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let put = client
        .put(format!("{base}/api/v1/config"))
        .body(PATCH)
        .send()
        .await
        .expect("put request");
    assert_eq!(put.status().as_u16(), 503);
    assert_eq!(
        put.headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    let body: Value = put.json().await.expect("busy body");
    assert_eq!(body["error"]["code"], json!("config.lock_busy"));
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unknown_leaf_answers_400_with_loc_details() {
    let dir = unique_temp_dir("unknown");
    let path = seed_config(&dir);
    let store = Store::connect_memory().await.expect("memory store");
    let state = config_state(store, Some(path.clone()));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    for target in ["preview", ""] {
        let url = if target.is_empty() {
            format!("{base}/api/v1/config")
        } else {
            format!("{base}/api/v1/config/preview")
        };
        let request = if target.is_empty() {
            client.put(&url)
        } else {
            client.post(&url)
        };
        let response = request
            .body(r#"{"patch":{"bogus":1}}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(response.status().as_u16(), 400, "{url}");
        let body: Value = response.json().await.expect("error body");
        assert_eq!(body["error"]["code"], json!("invalid_request"));
        assert_eq!(
            body["error"]["details"]["fields"][0]["loc"],
            json!(["bogus"])
        );
    }
    // Neither attempt wrote anything.
    assert!(
        std::fs::read_to_string(&path)
            .expect("read seed")
            .contains("max_bytes = 100000000000")
    );
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn put_without_configured_path_answers_503_but_preview_works() {
    let store = Store::connect_memory().await.expect("memory store");
    let state = config_state(store, None);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let preview = client
        .post(format!("{base}/api/v1/config/preview"))
        .body(PATCH)
        .send()
        .await
        .expect("preview request");
    assert_eq!(
        preview.status().as_u16(),
        200,
        "preview uses in-memory config"
    );

    let put = client
        .put(format!("{base}/api/v1/config"))
        .body(PATCH)
        .send()
        .await
        .expect("put request");
    assert_eq!(put.status().as_u16(), 503);
    let body: Value = put.json().await.expect("put body");
    assert_eq!(body["error"]["code"], json!("config_not_configured"));
    handle.abort();
}
