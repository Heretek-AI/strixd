//! S-08 acceptance tests: route-class table behavior end to end.
//!
//! A non-loopback *state* bind (`0.0.0.0`) makes the middleware
//! enforce credentials while the test listener stays ephemeral
//! loopback (the existing harness pattern in `gateway.rs` /
//! `api.rs`).

use std::sync::Arc;

use serde_json::Value;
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
