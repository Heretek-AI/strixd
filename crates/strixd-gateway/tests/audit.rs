//! S-12 durable audit (issue #38): management mutations record
//! audit rows after their outcome is known — failed unload still
//! `404`s with an `error` row, successful pin captures
//! before/after, the LAN API-key actor is a tier label plus a
//! stored-hash fingerprint prefix (never key material), snapshots
//! are redacted and body-content-minimized, the query endpoint
//! filters, and rows survive a restart. Exercised end-to-end over
//! HTTP against a store-backed gateway (shared harness in
//! `tests/common/`).

mod common;

use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::{Engine, Slot, SlotState};
use strixd_gateway::{GatewayState, api_keys_from_plaintext, sha256_hex};
use strixd_store::{ApiKeyRecord, AuditRecord, Store};

use common::{MockBackend, spawn_gateway};

fn sample_slot(id: &str, pinned: bool) -> Slot {
    Slot {
        id: id.to_string(),
        recipe_id: "recipes/test".to_string(),
        engine: Engine::LlamaCpp,
        state: SlotState::Running,
        pinned,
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

fn loopback_store_state(store: Store, backend: MockBackend) -> GatewayState {
    GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(backend),
        Some(store),
    )
    .expect("valid state")
}

fn parse_snapshot(text: Option<&str>) -> Value {
    text.map_or(Value::Null, |stored| {
        serde_json::from_str(stored).expect("snapshot is JSON")
    })
}

fn seed_audit_row(ts_ms: i64, action: &str, outcome: &str) -> AuditRecord {
    AuditRecord {
        id: 0,
        ts_ms,
        actor: "loopback".to_string(),
        action: action.to_string(),
        target: "slot-1".to_string(),
        outcome: outcome.to_string(),
        message: None,
        before_json: Some(r#"{"pinned":false}"#.to_string()),
        after_json: Some(r#"{"pinned":true}"#.to_string()),
        error: None,
        duration_ms: 3,
        request_id: Some("seed-req".to_string()),
    }
}

#[tokio::test]
async fn failed_unload_writes_error_audit_row_and_still_404s() {
    let store = Store::connect_memory().await.expect("memory store");
    let audit_store = store.clone();
    let state = loopback_store_state(store, MockBackend::empty());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .delete(format!("{base}/api/v1/slots/missing"))
        .header("x-request-id", "audit-req-1")
        .send()
        .await
        .expect("unload request");
    assert_eq!(response.status().as_u16(), 404, "failed unload still 404s");

    let rows = audit_store
        .list_audit(None, Some("slot.unload"), Some("error"), 10)
        .await
        .expect("list audit");
    assert_eq!(rows.len(), 1, "one error audit row for the failed unload");
    let row = &rows[0];
    assert_eq!(row.actor, "loopback");
    assert_eq!(row.target, "missing");
    assert_eq!(row.request_id.as_deref(), Some("audit-req-1"));
    assert!(
        row.error
            .as_deref()
            .is_some_and(|error| error.contains("slot missing not found")),
        "error carries the failure: {:?}",
        row.error
    );
    assert_eq!(row.before_json, None);
    assert_eq!(row.after_json, None);
    handle.abort();
}

#[tokio::test]
async fn successful_pin_captures_before_and_after() {
    let store = Store::connect_memory().await.expect("memory store");
    let audit_store = store.clone();
    let backend = MockBackend::empty().with_slots(vec![sample_slot("slot-1", false)]);
    let state = loopback_store_state(store, backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/api/v1/slots/slot-1/pin"))
        .json(&json!({ "pinned": true }))
        .send()
        .await
        .expect("pin request");
    assert_eq!(response.status().as_u16(), 200);

    let rows = audit_store
        .list_audit(None, Some("slot.pin"), Some("ok"), 10)
        .await
        .expect("list audit");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.actor, "loopback");
    assert_eq!(row.target, "slot-1");
    assert_eq!(
        parse_snapshot(row.before_json.as_deref())["pinned"],
        Value::Bool(false),
        "before snapshot captures pinned=false"
    );
    assert_eq!(
        parse_snapshot(row.after_json.as_deref())["pinned"],
        Value::Bool(true),
        "after snapshot captures pinned=true"
    );
    handle.abort();
}

#[tokio::test]
async fn lan_api_key_actor_is_fingerprint_prefix_only() {
    let presented_key = "audit-test-key-material";
    let expected_fingerprint: String = sha256_hex(presented_key).chars().take(8).collect();
    let store = Store::connect_memory().await.expect("memory store");
    let audit_store = store.clone();
    let mut keys = api_keys_from_plaintext(&[presented_key.to_string()]);
    keys[0].scopes = strixd_core::KeyScope::Admin;
    let state = GatewayState::with_store(
        Vec::new(),
        keys,
        None,
        "0.0.0.0:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
        Some(store),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Wrong key: 401 and no audit row (auth runs before handlers).
    let rejected = client
        .delete(format!("{base}/api/v1/slots/missing"))
        .bearer_auth("wrong-key")
        .send()
        .await
        .expect("wrong-key unload");
    assert_eq!(rejected.status().as_u16(), 401);
    assert_eq!(audit_store.count_audit().await.expect("count"), 0);

    // Right key, unknown slot: 404 (handler outcome) + audit row
    // whose actor is the tier label + fingerprint prefix only.
    let response = client
        .delete(format!("{base}/api/v1/slots/missing"))
        .bearer_auth(presented_key)
        .send()
        .await
        .expect("unload request");
    assert_eq!(response.status().as_u16(), 404);

    let rows = audit_store
        .list_audit(None, Some("slot.unload"), None, 10)
        .await
        .expect("list audit");
    assert_eq!(rows.len(), 1);
    let actor = &rows[0].actor;
    assert_eq!(actor, &format!("api_key_admin:{expected_fingerprint}"));
    assert!(
        !actor.contains(presented_key),
        "actor must never carry the plaintext key: {actor}"
    );
    handle.abort();
}

#[tokio::test]
async fn audit_query_endpoint_filters_and_validates() {
    let store = Store::connect_memory().await.expect("memory store");
    let first = store
        .insert_audit(&seed_audit_row(1_700_000_001_000, "slot.pin", "ok"))
        .await
        .expect("seed pin");
    let second = store
        .insert_audit(&seed_audit_row(1_700_000_002_000, "slot.unload", "error"))
        .await
        .expect("seed unload");
    let third = store
        .insert_audit(&seed_audit_row(1_700_000_003_000, "chat.create", "ok"))
        .await
        .expect("seed chat");
    let state = loopback_store_state(store, MockBackend::empty());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let ids =
        |rows: &[Value]| -> Vec<i64> { rows.iter().filter_map(|row| row["id"].as_i64()).collect() };

    // since is an inclusive ts_ms cursor.
    let response = client
        .get(format!("{base}/api/v1/audit?since=1700000002000"))
        .send()
        .await
        .expect("audit since");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("since json");
    assert_eq!(
        ids(body.as_array().expect("array")),
        vec![second.id, third.id]
    );
    assert_eq!(body[0]["action"], "slot.unload");
    assert_eq!(body[0]["before_json"]["pinned"], false);

    // action / outcome filters.
    let response = client
        .get(format!("{base}/api/v1/audit?action=slot.pin"))
        .send()
        .await
        .expect("audit action");
    let body: Value = response.json().await.expect("action json");
    assert_eq!(ids(body.as_array().expect("array")), vec![first.id]);

    let response = client
        .get(format!("{base}/api/v1/audit?outcome=error"))
        .send()
        .await
        .expect("audit outcome");
    let body: Value = response.json().await.expect("outcome json");
    assert_eq!(ids(body.as_array().expect("array")), vec![second.id]);

    // limit caps the page; oversized limits clamp instead of erroring.
    let response = client
        .get(format!("{base}/api/v1/audit?limit=1"))
        .send()
        .await
        .expect("audit limit");
    let body: Value = response.json().await.expect("limit json");
    assert_eq!(body.as_array().expect("array").len(), 1);

    // Invalid since (non-numeric and negative) ⇒ structured 400.
    for query in ["since=abc", "since=-1"] {
        let response = client
            .get(format!("{base}/api/v1/audit?{query}"))
            .send()
            .await
            .expect("audit bad since");
        assert_eq!(response.status().as_u16(), 400, "{query} must 400");
        let body: Value = response.json().await.expect("bad since json");
        assert_eq!(body["error"]["code"], "invalid_request");
        assert_eq!(body["error"]["details"]["fields"][0]["loc"][0], "since");
    }
    handle.abort();
}

#[tokio::test]
async fn audit_snapshots_redact_secrets_and_skip_message_bodies() {
    let store = Store::connect_memory().await.expect("memory store");
    let audit_store = store.clone();
    let state = loopback_store_state(store, MockBackend::empty());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Prompt create: the response echo keeps the caller's title
    // verbatim; the AUDIT snapshot must mask the secret-shaped
    // title value and must not copy the prompt body at all.
    let secret_title = "api_key=sk-auditsecret98765";
    let prompt_response = client
        .post(format!("{base}/api/v1/prompts"))
        .json(&json!({
            "title": secret_title,
            "body": "prompt-secret-body-text",
        }))
        .send()
        .await
        .expect("create prompt");
    assert_eq!(prompt_response.status().as_u16(), 201);
    let prompt_body: Value = prompt_response.json().await.expect("prompt json");
    assert_eq!(
        prompt_body["title"], secret_title,
        "response echo fidelity is unchanged (redaction is audit-side)"
    );

    // Chat message: content is user content and must never be
    // snapshotted into the audit table.
    let chat_response = client
        .post(format!("{base}/api/v1/chats"))
        .json(&json!({}))
        .send()
        .await
        .expect("create chat");
    assert_eq!(chat_response.status().as_u16(), 201);
    let chat: Value = chat_response.json().await.expect("chat json");
    let chat_id = chat["id"].as_str().expect("chat id");
    let message_response = client
        .post(format!("{base}/api/v1/chats/{chat_id}/messages"))
        .json(&json!({ "role": "user", "content": "message-secret-body-text" }))
        .send()
        .await
        .expect("create message");
    assert_eq!(message_response.status().as_u16(), 201);

    let rows = audit_store
        .list_audit(None, None, None, 50)
        .await
        .expect("list audit");
    let by_action = |action: &str| -> Vec<&AuditRecord> {
        rows.iter().filter(|row| row.action == action).collect()
    };

    let prompt_rows = by_action("prompt.create");
    assert_eq!(prompt_rows.len(), 1);
    let prompt_after = prompt_rows[0].after_json.clone().unwrap_or_default();
    assert!(
        !prompt_after.contains("sk-auditsecret98765"),
        "audit snapshot must mask the secret in the title value: {prompt_after}"
    );
    assert!(
        prompt_after.contains("***REDACTED***"),
        "mask sentinel present: {prompt_after}"
    );
    assert!(
        !prompt_after.contains("prompt-secret-body-text"),
        "prompt body must not enter the audit snapshot: {prompt_after}"
    );

    let message_rows = by_action("chat_message.create");
    assert_eq!(message_rows.len(), 1);
    let message_row = message_rows[0];
    for cell in [
        &message_row.before_json,
        &message_row.after_json,
        &message_row.error,
    ] {
        assert!(
            !cell
                .as_ref()
                .is_some_and(|text| text.contains("message-secret-body-text")),
            "message content must never be snapshotted: {cell:?}"
        );
    }
    assert_eq!(by_action("chat.create").len(), 1);
    handle.abort();
}

#[tokio::test]
async fn audit_rows_survive_gateway_restart() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "strixd-audit-restart-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db_path = dir.join("strixd.db");
    {
        let store = Store::connect(&db_path).await.expect("file store");
        let state = loopback_store_state(store.clone(), MockBackend::empty());
        let (base, handle) = spawn_gateway(state).await;
        let client = reqwest::Client::new();
        let response = client
            .delete(format!("{base}/api/v1/slots/missing"))
            .send()
            .await
            .expect("unload request");
        assert_eq!(response.status().as_u16(), 404);
        handle.abort();
        store.pool().close().await;
    }
    // Simulated daemon restart: a fresh pool on the same file.
    let reopened = Store::connect(&db_path).await.expect("restarted store");
    let rows = reopened
        .list_audit(None, Some("slot.unload"), Some("error"), 10)
        .await
        .expect("list audit after restart");
    assert_eq!(rows.len(), 1, "audit row survives the restart");
    assert_eq!(rows[0].target, "missing");
    reopened.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn store_key_matching_ui_token_records_api_key_actor() {
    // Review hardening: when one presented string matches BOTH a
    // store-backed API key and the UI token, the audit actor
    // label follows the same api-key-over-ui-token precedence as
    // the auth-status surface (previously the store path
    // short-circuited to the ApiKey tier only when the UI token
    // did not also match — now the label is consistent).
    let shared_secret = "shared-store-and-ui-secret";
    let expected_fingerprint: String = sha256_hex(shared_secret).chars().take(8).collect();
    let store = Store::connect_memory().await.expect("memory store");
    let audit_store = store.clone();
    store
        .insert_api_key(&ApiKeyRecord {
            id: "key-1".to_string(),
            label: "test key".to_string(),
            key_hash: sha256_hex(shared_secret),
            created_at_unix_ms: Some(1_700_000_000_000),
            disabled: false,
            scopes: "admin".to_string(),
        })
        .await
        .expect("insert store key");
    let state = GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        Some(shared_secret.to_string()),
        "0.0.0.0:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
        Some(store),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .delete(format!("{base}/api/v1/slots/missing"))
        .bearer_auth(shared_secret)
        .send()
        .await
        .expect("unload request");
    assert_eq!(response.status().as_u16(), 404);
    // Auth-status must agree on the tier label.
    let status: Value = client
        .get(format!("{base}/api/v1/auth/status"))
        .bearer_auth(shared_secret)
        .send()
        .await
        .expect("status request")
        .json()
        .await
        .expect("status json");
    assert_eq!(status["presented_tier"], "api_key_admin");
    assert_eq!(status["auth_required"], true);
    let rows = audit_store
        .list_audit(None, Some("slot.unload"), None, 10)
        .await
        .expect("list audit");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].actor,
        format!("api_key_admin:{expected_fingerprint}"),
        "store-key + UI-token both-match must record the api_key_admin tier"
    );
    handle.abort();
}

#[tokio::test]
async fn oversized_create_response_forwards_verbatim_and_audits() {
    // Review hardening (HTTP level, within the 2 MiB request cap):
    // a prompt whose stored body + title still produce a large
    // echo must forward the FULL response while the audit
    // snapshot stays content-minimized. The >16 MiB capture-cap
    // tee behaviour itself is unit-pinned in api.rs
    // (`tee_capture_body` tests) because the mgmt request limit
    // (413) makes such responses unreachable over HTTP today.
    let store = Store::connect_memory().await.expect("memory store");
    let audit_store = store.clone();
    let state = loopback_store_state(store, MockBackend::empty());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let big_body = "y".repeat(1024 * 1024);
    let response = client
        .post(format!("{base}/api/v1/prompts"))
        .json(&json!({
            "title": "big prompt",
            "body": big_body,
            "system_prompt": "",
        }))
        .send()
        .await
        .expect("create prompt");
    assert_eq!(response.status().as_u16(), 201);
    let created: Value = response.json().await.expect("created json");
    assert_eq!(created["title"], "big prompt");
    assert!(
        created["id"].as_str().is_some_and(|id| !id.is_empty()),
        "full response forwarded (id present): {created}"
    );
    let rows = audit_store
        .list_audit(None, Some("prompt.create"), None, 10)
        .await
        .expect("list audit");
    assert_eq!(rows.len(), 1, "large create still audited");
    assert_eq!(rows[0].outcome, "ok");
    let snapshot = rows[0]
        .after_json
        .as_deref()
        .expect("after snapshot recorded (minimized metadata)");
    assert!(
        !snapshot.contains("yyyyyyyyyy"),
        "prompt body must never enter the audit snapshot"
    );
    handle.abort();
}
