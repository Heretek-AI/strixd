//! S-10 acceptance tests: `X-Request-Id` mint/echo/replace,
//! header presence on auth/origin/fallback/SSE responses,
//! access-log query scrub (captured `tracing` output contains
//! no query secret), and management error `details.fields`
//! without submitted-value echo. The `/v1` envelopes are pinned
//! unchanged (here: no `details` key leaks into the `OpenAI`
//! 401 shape; the dedicated `gateway.rs`/`anthropic.rs` suites
//! pin the full client envelopes).
//!
//! Harness pattern as in `origin.rs`: the state bind decides
//! the auth posture; the test listener stays ephemeral
//! loopback.

use std::sync::{Arc, Mutex, Once, OnceLock};

use serde_json::{Value, json};
use strixd_core::Route;
use strixd_gateway::{GatewayState, UnavailableBackend, api_keys_from_plaintext};
use tokio::net::TcpListener;
use tracing_subscriber::prelude::*;

fn test_route(alias: &str) -> Route {
    Route {
        alias: alias.to_string(),
        assignment_name: alias.to_string(),
        fallback_assignment_names: Vec::new(),
        owns_assignments: false,
        legacy_recipe_ids_json: None,
    }
}

fn loopback_state() -> GatewayState {
    GatewayState::new(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("loopback bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid loopback state")
}

fn lan_state() -> GatewayState {
    GatewayState::new(
        vec![test_route("test-model")],
        api_keys_from_plaintext(&["secret".to_string()]),
        None,
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid LAN state")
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

fn header_str(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn valid_request_id_echoed_absent_minted_invalid_replaced() {
    let (base, handle) = spawn_gateway(loopback_state()).await;
    let client = reqwest::Client::new();

    // Valid client id: echoed verbatim.
    let response = client
        .get(format!("{base}/healthz"))
        .header("X-Request-Id", "client-req-42_ab")
        .send()
        .await
        .expect("healthz request");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(header_str(&response, "x-request-id"), "client-req-42_ab");

    // Absent: minted (UUIDv4-shaped, nonempty, valid token).
    let response = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("healthz request");
    let minted = header_str(&response, "x-request-id");
    assert_eq!(minted.len(), 36, "minted id is a UUID: {minted}");
    assert_eq!(minted.as_bytes()[14], b'4', "uuid v4: {minted}");
    assert!(
        strixd_gateway::is_valid_request_id(&minted),
        "minted id must satisfy the validity rule: {minted}"
    );

    // Invalid (space / separator / oversized): replaced, never
    // echoed. (CRLF/control bytes cannot be sent through a
    // standards-mode client; those are pinned at the unit level
    // in `request_id.rs`.)
    for invalid in ["has space", "slash/not-token", &"y".repeat(200)] {
        let response = client
            .get(format!("{base}/healthz"))
            .header("X-Request-Id", invalid)
            .send()
            .await
            .expect("healthz request");
        let resolved = header_str(&response, "x-request-id");
        assert_ne!(resolved, invalid, "invalid id must not echo: {invalid}");
        assert_eq!(resolved.len(), 36, "replacement is minted: {resolved}");
    }
    handle.abort();
}

#[tokio::test]
async fn request_id_header_present_on_401_403_and_404() {
    let client = reqwest::Client::new();

    // 401: LAN bind, no credential.
    let (base, handle) = spawn_gateway(lan_state()).await;
    let response = client
        .get(format!("{base}/v1/models"))
        .header("X-Request-Id", "req-on-401")
        .send()
        .await
        .expect("models request");
    assert_eq!(response.status().as_u16(), 401);
    assert_eq!(header_str(&response, "x-request-id"), "req-on-401");
    let body: Value = response.json().await.expect("401 json");
    assert_eq!(body["error"]["code"], "invalid_api_key");
    assert!(
        body["error"].get("details").is_none(),
        "OpenAI envelope gains no details key: {body}"
    );

    // 403: LAN bind, cross-origin state-changing POST with a
    // valid key (Origin defence fires before credentials).
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .header("Origin", "https://attacker.example")
        .header("X-Request-Id", "req-on-403")
        .bearer_auth("secret")
        .json(&json!({ "alias": "origin-probe", "recipe_ids": ["recipes/test"] }))
        .send()
        .await
        .expect("create route request");
    assert_eq!(response.status().as_u16(), 403);
    assert_eq!(header_str(&response, "x-request-id"), "req-on-403");
    handle.abort();

    // 404: unknown API path falls to the JSON fallback.
    let (base, handle) = spawn_gateway(loopback_state()).await;
    let response = client
        .get(format!("{base}/api/v1/no-such-thing"))
        .header("X-Request-Id", "req-on-404")
        .send()
        .await
        .expect("unknown api request");
    assert_eq!(response.status().as_u16(), 404);
    assert_eq!(header_str(&response, "x-request-id"), "req-on-404");
    handle.abort();
}

#[tokio::test]
async fn request_id_header_present_on_sse_connect() {
    let (base, handle) = spawn_gateway(loopback_state()).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/api/v1/telemetry/stream"))
        .header("X-Request-Id", "req-on-sse")
        .send()
        .await
        .expect("telemetry stream request");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(header_str(&response, "x-request-id"), "req-on-sse");
    // Drop the response (disconnect) without draining the
    // stream: the header contract is connect-time only.
    drop(response);
    handle.abort();
}

/// Shared capture buffer for the scrub test's `fmt` writer.
static CAPTURE: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
static INSTALL: Once = Once::new();

#[derive(Clone)]
struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("capture lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_buffer() -> Arc<Mutex<Vec<u8>>> {
    Arc::clone(CAPTURE.get_or_init(|| Arc::new(Mutex::new(Vec::new()))))
}

/// Installs the global `fmt` subscriber writing into
/// [`capture_buffer`] (once per test process — the
/// `serve_wiring.rs` round-3 pattern). Only the scrub test
/// asserts on the buffer; other tests in this binary never
/// send the scrub sentinel, so parallel lines cannot
/// false-positive it.
fn install_capture() {
    INSTALL.call_once(|| {
        let buffer = capture_buffer();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(move || CaptureWriter(Arc::clone(&buffer)));
        let subscriber = tracing_subscriber::registry().with(layer);
        let _installed = tracing::subscriber::set_global_default(subscriber);
    });
}

#[tokio::test]
async fn access_log_scrubs_query_string_and_binds_request_id() {
    install_capture();
    let (base, handle) = spawn_gateway(loopback_state()).await;
    let client = reqwest::Client::new();
    let secret = "S10SCRUBSENTINEL";
    let response = client
        .get(format!("{base}/healthz?api_key={secret}&x=1"))
        .header("X-Request-Id", "req-scrub-check")
        .send()
        .await
        .expect("healthz request with query");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(header_str(&response, "x-request-id"), "req-scrub-check");

    // Poll until the finished-processing access-log line lands.
    let mut captured = String::new();
    for _ in 0..100 {
        captured =
            String::from_utf8_lossy(&capture_buffer().lock().expect("capture lock")).to_string();
        if captured.contains("/healthz") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        captured.contains("/healthz"),
        "access log must still be emitted with the path:\n{captured}"
    );
    assert!(
        captured.contains("request_id=req-scrub-check"),
        "request span must carry the request_id field:\n{captured}"
    );
    assert!(
        !captured.contains(secret),
        "captured log output must never contain the query secret:\n{captured}"
    );
    handle.abort();
}

async fn post_raw(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    raw_body: &str,
) -> (u16, Value, String) {
    let response = client
        .post(format!("{base}{path}"))
        .header("Content-Type", "application/json")
        .body(raw_body.to_string())
        .send()
        .await
        .expect("raw post request");
    let status = response.status().as_u16();
    let text = response.text().await.expect("response text");
    let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, body, text)
}

#[tokio::test]
async fn mgmt_missing_required_field_details_without_value_echo() {
    // Acceptance field: `CreateBenchmarkRequest.engine` is the real
    // required field (`POST /api/v1/benchmarks` in `api.rs`).
    let (base, handle) = spawn_gateway(loopback_state()).await;
    let client = reqwest::Client::new();
    let sentinel = "S10SENTINELVALUE";
    let (status, body, raw) = post_raw(
        &client,
        &base,
        "/api/v1/benchmarks",
        &format!(r#"{{"notes":"{sentinel}"}}"#),
    )
    .await;
    assert_eq!(status, 400, "missing engine: {body}");
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(
        body["error"]["details"]["fields"][0]["loc"],
        json!(["engine"])
    );
    assert_eq!(
        body["error"]["details"]["fields"][0]["type"],
        "missing_field"
    );
    assert!(
        !raw.contains(sentinel),
        "submitted value must be absent from the whole body: {raw}"
    );

    // Unknown field (deny_unknown_fields): loc names the key.
    let (status, body, _raw) = post_raw(
        &client,
        &base,
        "/api/v1/benchmarks",
        r#"{"engine":"gufo","bogus_field":"x"}"#,
    )
    .await;
    assert_eq!(status, 400, "unknown field: {body}");
    assert_eq!(
        body["error"]["details"]["fields"][0]["loc"],
        json!(["bogus_field"])
    );
    assert_eq!(
        body["error"]["details"]["fields"][0]["type"],
        "unknown_field"
    );

    // Duplicate field: loc names the duplicated key.
    let (status, body, _raw) = post_raw(
        &client,
        &base,
        "/api/v1/benchmarks",
        r#"{"engine":"a","engine":"b"}"#,
    )
    .await;
    assert_eq!(status, 400, "duplicate field: {body}");
    assert_eq!(
        body["error"]["details"]["fields"][0]["loc"],
        json!(["engine"])
    );
    assert_eq!(
        body["error"]["details"]["fields"][0]["type"],
        "duplicate_field"
    );

    handle.abort();
}

#[tokio::test]
async fn mgmt_broken_typed_and_validate_bodies_have_details_without_echo() {
    let (base, handle) = spawn_gateway(loopback_state()).await;
    let client = reqwest::Client::new();
    // Syntactically broken JSON: body-level syntax error.
    let broken_sentinel = "S10BROKENJSON";
    let (status, body, raw) = post_raw(
        &client,
        &base,
        "/api/v1/benchmarks",
        &format!("{{not json {broken_sentinel}"),
    )
    .await;
    assert_eq!(status, 400, "broken json: {body}");
    assert_eq!(body["error"]["details"]["fields"][0]["loc"], json!([]));
    let field_type = body["error"]["details"]["fields"][0]["type"]
        .as_str()
        .expect("field type");
    assert!(
        ["syntax_error", "eof"].contains(&field_type),
        "broken json type: {field_type} ({body})"
    );
    assert!(!raw.contains(broken_sentinel), "raw echo leaked: {raw}");

    // Wrong-typed value: raw serde messages embed the offending
    // value ("invalid type: string \"SENTINEL\"...") — the
    // details must not.
    let typed_sentinel = "S10TYPEDSENTINEL";
    let (status, body, raw) = post_raw(
        &client,
        &base,
        "/api/v1/benchmarks",
        &format!(r#"{{"engine":"gufo","ttft_ms":"{typed_sentinel}"}}"#),
    )
    .await;
    assert_eq!(status, 400, "wrong type: {body}");
    assert_eq!(
        body["error"]["details"]["fields"][0]["type"],
        "invalid_type"
    );
    assert!(
        !raw.contains(typed_sentinel),
        "typed value must not echo: {raw}"
    );

    // Core validation (`Route::validate`): body-level
    // validation_error details, message preserved.
    let (status, body, _raw) = post_raw(
        &client,
        &base,
        "/api/v1/routes",
        r#"{"alias":"","recipe_ids":["recipes/test"]}"#,
    )
    .await;
    assert_eq!(status, 400, "route validate: {body}");
    assert_eq!(body["error"]["details"]["fields"][0]["loc"], json!([]));
    assert_eq!(
        body["error"]["details"]["fields"][0]["type"],
        "validation_error"
    );
    handle.abort();
}
