//! Issue #262: raw download/tune/assignment secrets must never be
//! persisted verbatim in SQLite/WAL while API echoes stay redacted.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use strixd_core::{StrixdConfig, TierStore, Tune, TuneLaunch, TuneResolver};
use strixd_gateway::{GatewayState, UnavailableBackend};
use strixd_store::Store;

use strixd_runtime::Downloader;

use common::{FnResponder, spawn_gateway, spawn_mock, test_route};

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
            "strixd-secret-persist-{tag}-{}-{nonce}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn contains_bytes(path: &Path, needle: &[u8]) -> bool {
    std::fs::read(path)
        .is_ok_and(|bytes| bytes.windows(needle.len()).any(|window| window == needle))
}

fn assert_secret_absent_from_sqlite(root: &Path, secret: &str) {
    for name in ["strixd.db", "strixd.db-wal", "strixd.db-shm"] {
        let path = root.join(name);
        if path.exists() {
            assert!(
                !contains_bytes(&path, secret.as_bytes()),
                "raw secret {secret:?} leaked into {}",
                path.display()
            );
        }
    }
}

#[tokio::test]
async fn download_sources_are_redacted_in_db_wal_and_echo_after_restart() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            200_u16,
            "application/octet-stream",
            b"download bytes".to_vec(),
        )
    }))
    .await;
    let root = TempRoot::new("downloads");
    let db_path = root.path.join("strixd.db");
    let store = Store::connect(&db_path).await.expect("file store");
    let model_dir = root.path.join("models");
    let config = StrixdConfig {
        tier_store: TierStore {
            model_dir,
            nvme_tier_dir: None,
        },
        ..StrixdConfig::default()
    };
    let state = GatewayState::with_store(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
        Some(store.clone()),
    )
    .expect("state")
    .with_config(config)
    .with_downloader(Downloader::with_allow_loopback_for_tests(
        reqwest::Client::new(),
    ));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let userinfo_source = format!(
        "http://127.0.0.1:{}/model.gguf?token=DBLEAK_PASS_67890",
        mock.addr.port()
    );
    let token_source = format!(
        "http://127.0.0.1:{}/other.gguf?token=DBLEAK_TOKEN_12345",
        mock.addr.port()
    );
    for (source, dest) in [
        (&userinfo_source, "userinfo.bin"),
        (&token_source, "token.bin"),
    ] {
        let response = client
            .post(format!("{base}/api/v1/downloads"))
            .json(&json!({"source": source, "dest_path": dest}))
            .send()
            .await
            .expect("create download");
        assert_eq!(response.status().as_u16(), 201);
        let body: Value = response.json().await.expect("download json");
        let echoed = body["source"].as_str().unwrap_or_default();
        assert!(
            !echoed.contains("DBLEAK_PASS_67890") && !echoed.contains("DBLEAK_TOKEN_12345"),
            "API echo must remain redacted: {echoed}"
        );
        assert!(echoed.contains("***REDACTED***"), "echo: {echoed}");
    }
    // Give the spawned downloader a moment to settle the rows before
    // inspecting files; secrets must already be absent from the
    // draft insert and its WAL frames either way.
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.abort();
    let _ = handle.await;
    drop(store);

    assert_secret_absent_from_sqlite(&root.path, "DBLEAK_PASS_67890");
    assert_secret_absent_from_sqlite(&root.path, "DBLEAK_TOKEN_12345");

    // Restart: stored rows still carry redacted sources and API echoes.
    let reopened = Store::connect(&db_path).await.expect("reopen store");
    let rows = reopened.list_downloads().await.expect("list downloads");
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert!(
            !row.source.contains("DBLEAK_PASS_67890") && !row.source.contains("DBLEAK_TOKEN_12345"),
            "stored source leaked secret: {}",
            row.source
        );
        assert!(row.source.contains("***REDACTED***"), "{}", row.source);
    }
    let state = GatewayState::with_store(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
        Some(reopened),
    )
    .expect("restarted state");
    let (base, handle) = spawn_gateway(state).await;
    let response = client
        .get(format!("{base}/api/v1/downloads"))
        .send()
        .await
        .expect("list downloads");
    let text = response.text().await.expect("list text");
    handle.abort();
    assert!(!text.contains("DBLEAK_PASS_67890"));
    assert!(!text.contains("DBLEAK_TOKEN_12345"));
    assert!(text.contains("***REDACTED***"), "{text}");
    mock.stop();
}

#[tokio::test]
async fn seeded_and_reconciled_tune_rows_never_persist_raw_secrets() {
    let store = Store::connect_memory().await.expect("memory store");
    let tune = Tune {
        schema: strixd_core::TUNE_SCHEMA.to_string(),
        id: "seed-secret".to_string(),
        name: "Seed Secret".to_string(),
        engine: None,
        context_length: 32_768,
        launch: TuneLaunch {
            extra_args: vec![
                "--api-key".to_string(),
                "SEEDLEAK_SECRET_24680".to_string(),
                "--flash-attn".to_string(),
            ],
            sentinel: false,
            runner_configuration: None,
        },
        vision: false,
        speculation: false,
        speculation_mode: None,
        kv_cache_quant: None,
        enable_thinking: false,
    };
    let mut resolver = TuneResolver::default();
    let outcome = strixd_gateway::load_tunes_from_store(
        Vec::new(),
        &[(tune.id.clone(), tune.clone())],
        &mut resolver,
        Some(&store),
    )
    .await;
    assert_eq!(outcome.quarantined.len(), 0);
    let row = store
        .get_tune("seed-secret")
        .await
        .expect("get tune")
        .expect("seeded row");
    assert!(
        !row.tune_json.contains("SEEDLEAK_SECRET_24680"),
        "seeded tune persisted raw secret: {}",
        row.tune_json
    );
    assert!(
        row.tune_json.contains("***REDACTED***"),
        "seeded tune carries redacted marker: {}",
        row.tune_json
    );

    // Editing a tune preserves live behavior while persisting only
    // the redacted representation.
    let root = TempRoot::new("tune-db");
    let db_path = root.path.join("strixd.db");
    let file_store = Store::connect(&db_path).await.expect("file store");
    let mut edited = tune.clone();
    edited.id = "edit-secret".to_string();
    edited.launch.extra_args = vec![
        "--api-key".to_string(),
        "EDITLEAK_SECRET_13579".to_string(),
        "--flash-attn".to_string(),
    ];
    let mut resolver = TuneResolver::default();
    strixd_gateway::load_tunes_from_store(
        Vec::new(),
        &[(edited.id.clone(), edited.clone())],
        &mut resolver,
        Some(&file_store),
    )
    .await;
    assert_secret_absent_from_sqlite(&root.path, "EDITLEAK_SECRET_13579");
    let row = file_store
        .get_tune("edit-secret")
        .await
        .expect("get")
        .expect("row");
    assert!(
        !row.tune_json.contains("EDITLEAK_SECRET_13579"),
        "{}",
        row.tune_json
    );
    assert!(
        row.tune_json.contains("***REDACTED***"),
        "{}",
        row.tune_json
    );
    drop(file_store);
    assert_secret_absent_from_sqlite(&root.path, "EDITLEAK_SECRET_13579");
}

#[test]
fn assignment_overrides_serialize_redacted_secret_argv() {
    use strixd_core::{Assignment, TuneLaunchOverrides, TuneOverrides};

    let assignment = Assignment {
        name: "secret-assignment".to_string(),
        recipe_id: "recipes/test".to_string(),
        tune_ref: None,
        execution_mode: None,
        pinned: false,
        priority: None,
        max_inflight: None,
        overrides: TuneOverrides {
            launch: Some(TuneLaunchOverrides {
                extra_args: Some(vec![
                    "--api-key".to_string(),
                    "ASSIGNLEAK_SECRET_77777".to_string(),
                    "--flash-attn".to_string(),
                ]),
                sentinel: None,
            }),
            ..TuneOverrides::default()
        },
    };
    let record = strixd_gateway::assignment_record_from_core(&assignment, 1);
    let json = record.overrides_json.expect("overrides serialized");
    assert!(!json.contains("ASSIGNLEAK_SECRET_77777"), "{json}");
    assert!(json.contains("***REDACTED***"), "{json}");
    assert!(json.contains("--flash-attn"), "{json}");
    assert!(json.contains("--api-key"), "{json}");
}
