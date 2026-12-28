//! W2-08 tune-store API (issue #165, ADR-0007): edit in place
//! with stamps, edit-back drop, shipped-default drift
//! (`default_updated` with the edit intact), restore, S-07
//! screening refusal, audit rows, and resolver precedence
//! (edited tune wins base keys; sparse Assignment overrides
//! still win per-key). Exercised end-to-end over HTTP against a
//! real `SchedulerBackend` (fake adapter) + memory store.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::{Assignment, MemoryBudget, Route, Tune, TuneLaunch, TuneOverrides, TuneResolver};
use strixd_gateway::{GatewayState, SchedulerBackend};
use strixd_store::{Store, TuneRecord};

use common::{fake_recipe, sleep_factory, spawn_gateway};

fn shipped_tune() -> Tune {
    Tune {
        schema: strixd_core::TUNE_SCHEMA.to_string(),
        id: "test-tune".to_string(),
        name: "Test Tune".to_string(),
        engine: None,
        context_length: 32_768,
        launch: TuneLaunch::default(),
        vision: false,
        speculation: false,
        speculation_mode: None,
        kv_cache_quant: None,
        enable_thinking: false,
    }
}

fn new_default_tune() -> Tune {
    // A "newer shipped default" for the drift test: same id,
    // different tuple (and therefore a different stamp).
    let mut tune = shipped_tune();
    tune.context_length = 65_536;
    tune
}

fn test_assignment(name: &str, tune_ref: &str, overrides: TuneOverrides) -> Assignment {
    Assignment {
        name: name.to_string(),
        recipe_id: "recipes/test".to_string(),
        tune_ref: Some(tune_ref.to_string()),
        execution_mode: None,
        pinned: false,
        priority: None,
        overrides,
        max_inflight: None,
    }
}

/// Builds a store-backed state whose backend carries `shipped`
/// as the catalog default, with `tune_load` reconciled rows
/// applied exactly as boot does (W2-07 load + W2-08 install).
/// The single assignment carries `overrides` (sparse per-key
/// wins over the edited tune — precedence test).
async fn tuned_state_with(
    shipped: Tune,
    records: Vec<TuneRecord>,
    overrides: TuneOverrides,
) -> (Store, GatewayState) {
    let store = Store::connect_memory().await.expect("memory store");
    let catalog = vec![(shipped.id.clone(), shipped.clone())];
    let mut resolver = TuneResolver::from_tunes(vec![shipped.clone()]);
    let outcome =
        strixd_gateway::load_tunes_from_store(records, &catalog, &mut resolver, Some(&store)).await;
    let recipe = fake_recipe();
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    let assignments = HashMap::from([(
        "test-assign".to_string(),
        test_assignment("test-assign", "test-tune", overrides),
    )]);
    let backend = SchedulerBackend::with_tune_resolver(
        MemoryBudget {
            max_bytes: 8 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        sleep_factory(),
        vec![Route {
            alias: "test-model".to_string(),
            assignment_name: "test-assign".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        }],
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        Some(store.clone()),
        None,
        strixd_gateway::DEFAULT_WATCHDOG_INTERVAL,
        strixd_core::budget::HEALTH_TIMEOUT,
        strixd_core::budget::HEALTH_INTERVAL,
        assignments,
        resolver,
        std::time::Duration::ZERO,
        PathBuf::from("/nonexistent-strixd-test-sysfs"),
        Vec::new(),
        vec![shipped],
        strixd_core::host_guard::HostGuardPolicy::default(),
        None,
    );
    backend
        .set_tune_state(vec![catalog[0].1.clone()], outcome)
        .await
        .expect("install tune state");
    let state = GatewayState::with_store(
        vec![Route {
            alias: "test-model".to_string(),
            assignment_name: "test-assign".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        }],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(backend),
        Some(store.clone()),
    )
    .expect("valid state");
    (store, state)
}

/// Default-overrides convenience wrapper over `tuned_state_with`.
async fn tuned_state(shipped: Tune, records: Vec<TuneRecord>) -> (Store, GatewayState) {
    tuned_state_with(shipped, records, TuneOverrides::default()).await
}

fn edited_record(tune: &Tune, stamp: &str) -> TuneRecord {
    TuneRecord {
        id: tune.id.clone(),
        tune_json: serde_json::to_string(tune).expect("tune serializes"),
        seed_stamp: stamp.to_string(),
        edited: true,
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_000,
    }
}

#[tokio::test]
async fn tune_edit_marks_edited_and_restore_returns_to_shipped() {
    let shipped = shipped_tune();
    let (_store, state) = tuned_state(shipped.clone(), Vec::new()).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Baseline: unedited snapshot mirrors the shipped default.
    let response = client
        .get(format!("{base}/api/v1/tunes/test-tune"))
        .send()
        .await
        .expect("get tune");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("tune json");
    assert_eq!(body["edited"], json!(false));
    assert_eq!(body["active"]["context_length"], json!(32_768));

    // Edit in place: context 32768 -> 8192.
    let mut edited = shipped.clone();
    edited.context_length = 8_192;
    let response = client
        .put(format!("{base}/api/v1/tunes/test-tune"))
        .header("content-type", "application/json")
        .body(serde_json::to_string(&edited).expect("edited json"))
        .send()
        .await
        .expect("put tune");
    assert_eq!(response.status().as_u16(), 200, "edit accepted");
    let body: Value = response.json().await.expect("edited tune json");
    assert_eq!(body["edited"], json!(true));
    assert_eq!(body["active"]["context_length"], json!(8_192));
    assert_eq!(body["default"]["context_length"], json!(32_768));
    assert_eq!(body["seed_stamp"], json!(shipped.seed_stamp()));

    // Restore: back to the shipped tuple.
    let response = client
        .post(format!("{base}/api/v1/tunes/test-tune/restore"))
        .send()
        .await
        .expect("restore tune");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("restored tune json");
    assert_eq!(body["edited"], json!(false));
    assert_eq!(body["active"], body["default"]);
    handle.abort();
}

#[tokio::test]
async fn tune_edit_back_drops_edit_and_clears_stamp() {
    let shipped = shipped_tune();
    let mut edited = shipped.clone();
    edited.context_length = 8_192;
    let record = edited_record(&edited, &shipped.seed_stamp());
    let (store, state) = tuned_state(shipped.clone(), vec![record]).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Boot applied the edit.
    let response = client
        .get(format!("{base}/api/v1/tunes/test-tune"))
        .send()
        .await
        .expect("get tune");
    let body: Value = response.json().await.expect("tune json");
    assert_eq!(body["edited"], json!(true));

    // PUT the shipped document back: the edit drops.
    let response = client
        .put(format!("{base}/api/v1/tunes/test-tune"))
        .header("content-type", "application/json")
        .body(serde_json::to_string(&shipped).expect("shipped json"))
        .send()
        .await
        .expect("put shipped tune");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("dropped tune json");
    assert_eq!(body["edited"], json!(false));
    assert_eq!(body["active"]["context_length"], json!(32_768));

    let row = store
        .get_tune("test-tune")
        .await
        .expect("get tune row")
        .expect("row kept");
    assert!(!row.edited, "edit-back persists as unedited");
    assert_eq!(row.seed_stamp, shipped.seed_stamp());
    handle.abort();
}

#[tokio::test]
async fn tune_default_updated_keeps_edit_intact() {
    // Stored edit was stamped against the OLD shipped tuple;
    // the catalog now ships a newer default (65336). The edit
    // must survive and the snapshot must flag default_updated.
    let old_shipped = shipped_tune();
    let new_shipped = new_default_tune();
    let mut edited = old_shipped.clone();
    edited.context_length = 8_192;
    let record = edited_record(&edited, &old_shipped.seed_stamp());
    let (_store, state) = tuned_state(new_shipped.clone(), vec![record]).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .get(format!("{base}/api/v1/tunes/test-tune"))
        .send()
        .await
        .expect("get tune");
    let body: Value = response.json().await.expect("tune json");
    assert_eq!(body["edited"], json!(true));
    assert_eq!(body["default_updated"], json!(true));
    assert_eq!(
        body["active"]["context_length"],
        json!(8_192),
        "edit intact"
    );
    assert_eq!(body["default"]["context_length"], json!(65_536));
    assert_eq!(body["seed_stamp"], json!(old_shipped.seed_stamp()));
    handle.abort();
}

#[tokio::test]
async fn tune_edit_screening_refuses_managed_flags() {
    let shipped = shipped_tune();
    let (_store, state) = tuned_state(shipped.clone(), Vec::new()).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let mut bad = shipped.clone();
    bad.launch.extra_args = vec!["--port".to_string(), "9999".to_string()];
    let response = client
        .put(format!("{base}/api/v1/tunes/test-tune"))
        .header("content-type", "application/json")
        .body(serde_json::to_string(&bad).expect("bad tune json"))
        .send()
        .await
        .expect("put bad tune");
    assert_eq!(
        response.status().as_u16(),
        400,
        "managed flag refused at save"
    );
    let body: Value = response.json().await.expect("error json");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("managed flag")),
        "screening message: {body}"
    );

    // Identity is immutable: a body id differing from the path
    // (a rename attempt) is refused too.
    let mut renamed = shipped.clone();
    renamed.id = "other-tune".to_string();
    let response = client
        .put(format!("{base}/api/v1/tunes/test-tune"))
        .header("content-type", "application/json")
        .body(serde_json::to_string(&renamed).expect("renamed json"))
        .send()
        .await
        .expect("put renamed tune");
    assert_eq!(response.status().as_u16(), 400, "rename refused");

    let response = client
        .get(format!("{base}/api/v1/tunes/nope"))
        .send()
        .await
        .expect("get unknown tune");
    assert_eq!(response.status().as_u16(), 404);
    handle.abort();
}

#[tokio::test]
async fn tune_edit_and_restore_write_audit_rows() {
    let shipped = shipped_tune();
    let (store, state) = tuned_state(shipped.clone(), Vec::new()).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let mut edited = shipped.clone();
    edited.context_length = 8_192;
    let response = client
        .put(format!("{base}/api/v1/tunes/test-tune"))
        .header("content-type", "application/json")
        .header("x-request-id", "tune-edit-req")
        .body(serde_json::to_string(&edited).expect("edited json"))
        .send()
        .await
        .expect("put tune");
    assert_eq!(response.status().as_u16(), 200);
    let response = client
        .post(format!("{base}/api/v1/tunes/test-tune/restore"))
        .send()
        .await
        .expect("restore tune");
    assert_eq!(response.status().as_u16(), 200);

    let rows = store
        .list_audit(None, None, None, 10)
        .await
        .expect("list audit");
    let tune_rows: Vec<_> = rows
        .iter()
        .filter(|row| row.action.starts_with("tune."))
        .collect();
    assert_eq!(tune_rows.len(), 2, "edit + restore audited: {rows:?}");
    assert_eq!(tune_rows[0].action, "tune.update");
    assert_eq!(tune_rows[0].target, "test-tune");
    assert_eq!(tune_rows[0].outcome, "ok");
    assert_eq!(tune_rows[0].request_id.as_deref(), Some("tune-edit-req"));
    assert_eq!(tune_rows[1].action, "tune.restore");
    handle.abort();
}

#[tokio::test]
async fn edited_tune_wins_base_keys_assignment_override_still_wins() {
    // Preview == launch precedence (ADR-0005 Q4/Q5 + ADR-0007):
    // keys from the edited tune report `seeded-edit`; a sparse
    // Assignment override still wins its own key.
    let shipped = shipped_tune();
    let mut edited = shipped.clone();
    edited.context_length = 8_192;
    let record = edited_record(&edited, &shipped.seed_stamp());
    let (_store, state) = tuned_state(shipped.clone(), vec![record]).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Assignment without overrides: edited value + seeded-edit.
    let response = client
        .get(format!(
            "{base}/api/v1/assignments/test-assign/effective-tune"
        ))
        .send()
        .await
        .expect("effective tune (edited)");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("effective json");
    assert_eq!(body["context_length"], json!(8_192));
    assert_eq!(body["sources"]["context_length"], json!("seeded-edit"));

    handle.abort();

    // Same edited tune, but the Assignment carries a sparse
    // override: the override wins its key.
    let overrides = TuneOverrides {
        context_length: Some(16_384),
        ..Default::default()
    };
    let record = edited_record(&edited, &shipped.seed_stamp());
    let (_store2, state2) = tuned_state_with(shipped, vec![record], overrides).await;
    let (base2, handle2) = spawn_gateway(state2).await;
    let response = client
        .get(format!(
            "{base2}/api/v1/assignments/test-assign/effective-tune"
        ))
        .send()
        .await
        .expect("effective tune (override)");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("effective json");
    assert_eq!(body["context_length"], json!(16_384));
    assert_eq!(body["sources"]["context_length"], json!("assignment"));
    handle2.abort();
}

#[tokio::test]
async fn tune_edit_redacts_secret_extra_args_before_persisting() {
    let shipped = shipped_tune();
    let (store, state) = tuned_state(shipped.clone(), Vec::new()).await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let mut edited = shipped.clone();
    edited.launch.extra_args = vec![
        "--api-key".to_string(),
        "TUNELEAK_SECRET_24680".to_string(),
        "--password=plain-secret".to_string(),
        "--flash-attn".to_string(),
    ];
    let response = client
        .put(format!("{base}/api/v1/tunes/test-tune"))
        .header("content-type", "application/json")
        .body(serde_json::to_string(&edited).expect("edited json"))
        .send()
        .await
        .expect("put tune");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("tune json");
    assert_eq!(body["active"]["launch"]["extra_args"][1], "***REDACTED***");
    assert_eq!(
        body["active"]["launch"]["extra_args"][2],
        "--password=***REDACTED***"
    );
    assert_eq!(body["active"]["launch"]["extra_args"][3], "--flash-attn");
    let row = store
        .get_tune("test-tune")
        .await
        .expect("get tune")
        .expect("row");
    assert!(
        !row.tune_json.contains("TUNELEAK_SECRET_24680") && !row.tune_json.contains("plain-secret"),
        "tune row persisted raw secret: {}",
        row.tune_json
    );
    assert!(
        row.tune_json.contains("***REDACTED***"),
        "{}",
        row.tune_json
    );
    assert!(row.tune_json.contains("--flash-attn"), "{}", row.tune_json);
    handle.abort();
}
