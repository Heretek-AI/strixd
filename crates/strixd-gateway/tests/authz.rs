//! S-08 acceptance tests: route-class table behavior end to end.
//!
//! A non-loopback *state* bind (`0.0.0.0`) makes the middleware
//! enforce credentials while the test listener stays ephemeral
//! loopback (the existing harness pattern in `gateway.rs` /
//! `api.rs`).

use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::{ApiKeyConfig, Route};
use strixd_gateway::{GatewayState, SlotBackend, UnavailableBackend, api_keys_from_plaintext};
use tokio::net::TcpListener;

// Local spawn harness (as in `serve_wiring.rs`): this suite
// needs no mock upstream, and including `tests/common` would
// drag its `MockBackend` surface in as dead code under
// `-D warnings` for this test binary.

fn test_route(alias: &str) -> Route {
    Route {
        alias: alias.to_string(),
        assignment_name: alias.to_string(),
        fallback_assignment_names: Vec::new(),
        owns_assignments: false,
        legacy_recipe_ids_json: None,
    }
}

fn loopback_state(
    routes: Vec<Route>,
    backend: Arc<dyn SlotBackend>,
    keys: Vec<ApiKeyConfig>,
) -> GatewayState {
    GatewayState::new(
        routes,
        keys,
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
    )
    .expect("valid state")
}

async fn spawn_gateway(state: GatewayState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gateway");
    let addr = listener.local_addr().expect("gateway addr");
    let app = state.app();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("gateway serve");
    });
    (format!("http://{addr}"), handle)
}

fn lan_state(ui_token: Option<String>) -> GatewayState {
    let keys = api_keys_from_plaintext(&["secret".to_string()]);
    GatewayState::new(
        vec![test_route("test-model")],
        keys,
        ui_token,
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid LAN state")
}

async fn get_status(client: &reqwest::Client, base: &str, bearer: Option<&str>) -> (u16, Value) {
    let mut request = client.get(format!("{base}/api/v1/auth/status"));
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.expect("auth status request");
    let status = response.status().as_u16();
    let body: Value = response.json().await.expect("auth status json");
    (status, body)
}

#[tokio::test]
async fn lan_public_routes_open_protected_routes_401_without_key() {
    let state = lan_state(Some("ui-secret".to_string()));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Public: health probe and the auth-status surface itself.
    let health = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("healthz request");
    assert_eq!(health.status().as_u16(), 200);

    // Public: SPA fallback at `/` — never a 401. (A checkout
    // without a built `web/dist` answers the explicit 503
    // `embedded_ui_missing` instead of 200, as in
    // `spa_fallback_matrix`.)
    let spa = client
        .get(format!("{base}/"))
        .send()
        .await
        .expect("spa request");
    let spa_status = spa.status().as_u16();
    assert_ne!(spa_status, 401, "SPA fallback must stay public on LAN");
    if spa_status == 503 {
        let body: Value = spa.json().await.expect("spa 503 json");
        assert_eq!(body["error"]["code"], "embedded_ui_missing");
    } else {
        assert_eq!(spa_status, 200);
    }

    // Inference + Management + ManagementWrite all gate on LAN.
    for path in ["/v1/models", "/api/v1/slots"] {
        let response = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("protected request");
        assert_eq!(response.status().as_u16(), 401, "GET {path} without key");
    }
    // A mutating management route is gated the same way today
    // (ManagementWrite is classification-only groundwork, S-40).
    let response = client
        .post(format!("{base}/api/v1/slots/slot-1/pin"))
        .json(&serde_json::json!({ "pinned": true }))
        .send()
        .await
        .expect("pin request");
    assert_eq!(response.status().as_u16(), 401);

    // Valid credentials pass on both gated surfaces.
    let response = client
        .get(format!("{base}/v1/models"))
        .bearer_auth("secret")
        .send()
        .await
        .expect("models request");
    assert_eq!(response.status().as_u16(), 200);
    let response = client
        .get(format!("{base}/api/v1/slots"))
        .bearer_auth("ui-secret")
        .send()
        .await
        .expect("slots request");
    assert_eq!(response.status().as_u16(), 200);
    handle.abort();
}

#[tokio::test]
async fn auth_status_matrix() {
    let client = reqwest::Client::new();

    // Loopback, no key: open, tier is the bypass itself.
    let state = loopback_state(
        vec![Route {
            alias: "test-model".to_string(),
            assignment_name: "test-model".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        }],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let (status, body) = get_status(&client, &base, None).await;
    assert_eq!(status, 200);
    assert_eq!(body["bind_loopback"], true);
    assert_eq!(body["auth_required"], false);
    assert_eq!(body["presented_tier"], "loopback");
    handle.abort();

    // LAN (non-loopback bind) with an API key and a UI token.
    let state = lan_state(Some("ui-secret".to_string()));
    let (base, handle) = spawn_gateway(state).await;

    // LAN, no key: status itself is public (200) but the tier
    // says unauthenticated and auth IS required from this bind.
    let (status, body) = get_status(&client, &base, None).await;
    assert_eq!(status, 200);
    assert_eq!(body["bind_loopback"], false);
    assert_eq!(body["auth_required"], true);
    assert_eq!(body["presented_tier"], "unauthenticated");
    assert!(
        body.as_object().expect("status object").len() == 3,
        "status payload must carry exactly the three public fields: {body}"
    );

    // LAN, valid API key.
    let (status, body) = get_status(&client, &base, Some("secret")).await;
    assert_eq!(status, 200);
    assert_eq!(body["presented_tier"], "api_key");
    assert_eq!(body["auth_required"], true);

    // LAN, valid UI token as bearer.
    let (status, body) = get_status(&client, &base, Some("ui-secret")).await;
    assert_eq!(status, 200);
    assert_eq!(body["presented_tier"], "ui_token");

    // LAN, invalid key: indistinguishable from missing (no
    // existence oracle), and never echoes the presented value.
    let (status, body) = get_status(&client, &base, Some("wrong-key")).await;
    assert_eq!(status, 200);
    assert_eq!(body["presented_tier"], "unauthenticated");
    assert!(
        !body.to_string().contains("wrong-key"),
        "status must never echo key material: {body}"
    );
    handle.abort();
}

#[tokio::test]
async fn loopback_behavior_unchanged() {
    // Loopback binds pass every class without a credential
    // (existing suites cover the happy paths; assert the
    // status surface agrees and protected routes stay open).
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    for path in [
        "/v1/models",
        "/api/v1/slots",
        "/api/v1/auth/status",
        "/healthz",
    ] {
        let response = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("loopback request");
        assert_eq!(response.status().as_u16(), 200, "GET {path} on loopback");
    }
    handle.abort();
}

async fn keys_api_setup() -> (String, tokio::task::JoinHandle<()>, strixd_store::Store) {
    let store = strixd_store::Store::connect_memory()
        .await
        .expect("memory store");
    let audit_store = store.clone();
    let state = GatewayState::with_store(
        vec![test_route("test-model")],
        api_keys_from_plaintext(&["env-secret".to_string()]),
        Some("ui-secret".to_string()),
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
        Some(store),
    )
    .expect("valid LAN state");
    let (base, handle) = spawn_gateway(state).await;
    (base, handle, audit_store)
}

async fn create_inference_key(client: &reqwest::Client, base: &str) -> (String, String) {
    let created = client
        .post(format!("{base}/api/v1/keys"))
        .bearer_auth("ui-secret")
        .json(&json!({"label": "ci", "scopes": "inference"}))
        .send()
        .await
        .expect("create key");
    assert_eq!(created.status().as_u16(), 201);
    let created: Value = created.json().await.expect("create json");
    (
        created["id"].as_str().expect("key id").to_string(),
        created["secret"].as_str().expect("secret once").to_string(),
    )
}

#[tokio::test]
async fn keys_api_scopes_admit_inference_only() {
    // S-40: inference-scoped keys (minted or env) admit /v1/*
    // but 403 on management; list never exposes secrets.
    let (base, handle, _audit_store) = keys_api_setup().await;
    let client = reqwest::Client::new();
    let (_key_id, secret) = create_inference_key(&client, &base).await;

    for token in [&secret, &"env-secret".to_string()] {
        let denied = client
            .get(format!("{base}/api/v1/slots"))
            .bearer_auth(token)
            .send()
            .await
            .expect("slots list");
        assert_eq!(denied.status().as_u16(), 403, "inference key on management");
        let body: Value = denied.json().await.expect("403 json");
        assert_eq!(body["error"]["code"], "insufficient_scope");
    }

    // Inference key admits chat (UnavailableBackend 503, not 401/403).
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&secret)
        .json(&json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .expect("chat request");
    assert_eq!(
        chat.status().as_u16(),
        503,
        "admitted past authz to backend"
    );

    let list = client
        .get(format!("{base}/api/v1/keys"))
        .bearer_auth("ui-secret")
        .send()
        .await
        .expect("list keys");
    assert_eq!(list.status().as_u16(), 200);
    let list: Value = list.json().await.expect("list json");
    assert_eq!(list.as_array().expect("array").len(), 1);
    assert!(
        list[0].get("secret").is_none(),
        "list must not carry secret"
    );
    handle.abort();
}

#[tokio::test]
async fn keys_api_rotate_kills_old_secret_and_strips_audit() {
    // S-40: rotate returns a new secret once; the old secret is
    // 401 immediately; env keys refuse rotation; audit rows
    // never carry either secret.
    let (base, handle, audit_store) = keys_api_setup().await;
    let client = reqwest::Client::new();
    let (key_id, secret) = create_inference_key(&client, &base).await;

    let rotated = client
        .post(format!("{base}/api/v1/keys/{key_id}/rotate"))
        .bearer_auth("ui-secret")
        .send()
        .await
        .expect("rotate key");
    assert_eq!(rotated.status().as_u16(), 200);
    let rotated: Value = rotated.json().await.expect("rotate json");
    let new_secret = rotated["secret"].as_str().expect("new secret").to_string();
    assert_ne!(new_secret, secret);

    let old_after = client
        .get(format!("{base}/api/v1/slots"))
        .bearer_auth(&secret)
        .send()
        .await
        .expect("old secret request");
    assert_eq!(
        old_after.status().as_u16(),
        401,
        "rotated-away secret is invalid"
    );

    let env_rotate = client
        .post(format!("{base}/api/v1/keys/env-1/rotate"))
        .bearer_auth("ui-secret")
        .send()
        .await
        .expect("rotate env key");
    assert_eq!(env_rotate.status().as_u16(), 400);

    let bad_scope = client
        .post(format!("{base}/api/v1/keys"))
        .bearer_auth("ui-secret")
        .json(&json!({"label": "x", "scopes": "root"}))
        .send()
        .await
        .expect("create bad scope");
    assert_eq!(bad_scope.status().as_u16(), 400);

    let bad_label = client
        .post(format!("{base}/api/v1/keys"))
        .bearer_auth("ui-secret")
        .json(&json!({"label": "bad\u{1}label"}))
        .send()
        .await
        .expect("create bad label");
    assert_eq!(bad_label.status().as_u16(), 400);

    let rows = audit_store
        .list_audit(None, None, None, 50)
        .await
        .expect("audit rows");
    let debug = format!("{rows:?}");
    assert!(
        !debug.contains(&secret),
        "audit must never carry the secret"
    );
    assert!(
        !debug.contains(&new_secret),
        "audit must never carry the new secret"
    );
    handle.abort();
}

#[tokio::test]
async fn telemetry_stream_receives_revoked_frame_on_rotate() {
    // S-40 acceptance: an open SSE stream authenticated with a
    // store key receives `event: revoked` promptly after the
    // key rotates, then the stream ends.
    use futures_util::StreamExt;
    let (base, handle, _audit_store) = keys_api_setup().await;
    let client = reqwest::Client::new();

    let created = client
        .post(format!("{base}/api/v1/keys"))
        .bearer_auth("ui-secret")
        .json(&json!({"label": "streamer", "scopes": "admin"}))
        .send()
        .await
        .expect("create admin key");
    assert_eq!(created.status().as_u16(), 201);
    let created: Value = created.json().await.expect("create json");
    let key_id = created["id"].as_str().expect("key id").to_string();
    let secret = created["secret"].as_str().expect("secret").to_string();

    let mut stream = client
        .get(format!("{base}/api/v1/telemetry/stream"))
        .bearer_auth(&secret)
        .send()
        .await
        .expect("telemetry stream request")
        .bytes_stream();
    // First telemetry frame proves the stream is live.
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
        .await
        .expect("first frame prompt")
        .expect("first frame present")
        .expect("first frame ok");
    assert!(
        String::from_utf8_lossy(&first).contains("data:"),
        "{first:?}"
    );

    let rotated = client
        .post(format!("{base}/api/v1/keys/{key_id}/rotate"))
        .bearer_auth("ui-secret")
        .send()
        .await
        .expect("rotate key");
    assert_eq!(rotated.status().as_u16(), 200);

    // Revoked frame arrives promptly (select wakes the tick).
    let revoked = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut saw_revoked = false;
        while let Some(item) = stream.next().await {
            let chunk = item.expect("stream chunk");
            if String::from_utf8_lossy(&chunk).contains("event: revoked") {
                saw_revoked = true;
                break;
            }
        }
        saw_revoked
    })
    .await
    .expect("revoked frame must arrive promptly after rotate");
    assert!(revoked, "stream must yield event: revoked after rotate");
    handle.abort();
}

#[tokio::test]
async fn events_stream_epoch_replay_and_live_delivery() {
    // S-41: epoch first, ?since= replays exactly id>since, live
    // publishes follow; mismatched epoch resets.
    use futures_util::StreamExt;
    let store = strixd_store::Store::connect_memory()
        .await
        .expect("memory store");
    let state = GatewayState::with_store(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
        Some(store),
    )
    .expect("valid state");
    let bus = state.event_bus();
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    macro_rules! read_until {
        ($stream:expr, $needle:expr) => {{
            let mut text = String::new();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                // Stop only after the matching frame's blank-line
                // terminator, so field assertions never race a
                // chunk boundary inside the frame.
                while !(text.contains($needle)
                    && text[text.find($needle).expect("needle")..].contains("\n\n"))
                {
                    let chunk = $stream.next().await.expect("sse chunk")?;
                    text.push_str(&String::from_utf8_lossy(&chunk));
                }
                Ok::<(), reqwest::Error>(())
            })
            .await
            .expect("sse needle within timeout")
            .expect("sse bytes");
            text
        }};
    }

    bus.publish("telemetry", "info", json!({"seq": 1}));
    let anchor = bus.publish("audit", "info", json!({"action": "x"}));
    bus.publish("telemetry", "info", json!({"seq": 3}));

    let mut stream = Box::pin(
        client
            .get(format!("{base}/api/v1/events?since={anchor}"))
            .send()
            .await
            .expect("events request")
            .bytes_stream(),
    );
    let head = read_until!(stream, "\"seq\":3");
    assert!(head.contains("event: epoch"), "epoch first: {head}");
    assert!(
        !head.contains("\"seq\":1"),
        "replay is exactly id>since: {head}"
    );

    bus.publish("telemetry", "info", json!({"seq": 4}));
    let live = read_until!(stream, "\"seq\":4");
    assert!(
        live.contains("\"type\":\"telemetry\""),
        "typed live frame: {live}"
    );
    drop(stream);

    let mut stream = Box::pin(
        client
            .get(format!(
                "{base}/api/v1/events?since=1&epoch=deadbeef-not-the-boot-epoch"
            ))
            .send()
            .await
            .expect("events mismatch request")
            .bytes_stream(),
    );
    let reset = read_until!(stream, "event: reset");
    assert!(reset.contains("epoch_mismatch"), "{reset}");
    handle.abort();
}

#[tokio::test]
async fn env_admin_scoped_key_admits_management_and_mints_keys() {
    let config = strixd_gateway::gateway_config_from_parts(
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Some("infer-only,admin:admin-only"),
        None,
        None,
    )
    .expect("valid env config");
    assert_eq!(config.api_keys.len(), 2);
    let store = strixd_store::Store::connect_memory()
        .await
        .expect("memory store");
    let state = GatewayState::with_store(
        vec![test_route("test-model")],
        config.api_keys,
        config.ui_token,
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
        Some(store),
    )
    .expect("state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Inference key still serves inference but not management.
    let response = client
        .get(format!("{base}/v1/models"))
        .bearer_auth("infer-only")
        .send()
        .await
        .expect("models");
    assert_eq!(response.status().as_u16(), 200);
    let response = client
        .get(format!("{base}/api/v1/slots"))
        .bearer_auth("infer-only")
        .send()
        .await
        .expect("infer management");
    assert_eq!(response.status().as_u16(), 403);
    let body: Value = response.json().await.expect("scope json");
    assert_eq!(body["error"]["code"], "insufficient_scope", "{body}");

    // Admin env key serves management and can mint a stored admin key.
    let response = client
        .get(format!("{base}/api/v1/slots"))
        .bearer_auth("admin-only")
        .send()
        .await
        .expect("admin management");
    assert_eq!(response.status().as_u16(), 200);
    let response = client
        .post(format!("{base}/api/v1/keys"))
        .bearer_auth("admin-only")
        .json(&json!({"label": "minted", "scopes": "admin"}))
        .send()
        .await
        .expect("mint key");
    assert_eq!(response.status().as_u16(), 201);
    let response = client
        .get(format!("{base}/api/v1/auth/status"))
        .bearer_auth("admin-only")
        .send()
        .await
        .expect("admin status");
    let body: Value = response.json().await.expect("status json");
    assert_eq!(body["presented_tier"], "api_key_admin", "{body}");
    handle.abort();
}
