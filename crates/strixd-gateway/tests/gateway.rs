//! Integration tests for the M7 gateway proxy and auth.
//!
//! The gateway runs on an ephemeral loopback listener and proxies
//! to a mock TCP upstream (shared harness in `tests/common/`); the
//! `SlotBackend` is mocked so no real `Engine` is spawned.

mod common;

use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::{Value, json};
use strixd_core::Engine;
use strixd_gateway::{GatewayState, UnavailableBackend, api_keys_from_plaintext, sha256_hex};

use common::{
    Captured, FnResponder, MockBackend, backend_for, backend_with_max_inflight, loopback_state,
    spawn_gateway, spawn_mock, test_route,
};

struct GatewayMockConfig {
    chat_status: u16,
    chat_content_type: &'static str,
    chat_body: Vec<u8>,
    stream_body: Vec<u8>,
    responses_body: Vec<u8>,
}

impl Default for GatewayMockConfig {
    fn default() -> Self {
        Self {
            chat_status: 200,
            chat_content_type: "application/json",
            chat_body: br#"{"id":"chatcmpl-1","object":"chat.completion","model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#
                .to_vec(),
            stream_body: b"data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\ndata: [DONE]\n\n".to_vec(),
            responses_body: br#"{"id":"resp_1","object":"response","status":"completed","output":[]}"#
                .to_vec(),
        }
    }
}

fn gateway_responder(
    config: GatewayMockConfig,
) -> FnResponder<impl Fn(&Captured, &Value) -> (u16, &'static str, Vec<u8>)> {
    FnResponder::new(move |request: &Captured, parsed: &Value| {
        if request.path.contains("chat/completions") {
            if parsed.get("stream").and_then(Value::as_bool) == Some(true) {
                (200_u16, "text/event-stream", config.stream_body.clone())
            } else {
                (
                    config.chat_status,
                    config.chat_content_type,
                    config.chat_body.clone(),
                )
            }
        } else if request.path.contains("/v1/responses") {
            (200_u16, "application/json", config.responses_body.clone())
        } else {
            (
                404_u16,
                "application/json",
                br#"{"error":"not found"}"#.to_vec(),
            )
        }
    })
}

#[test]
fn non_loopback_state_without_keys_is_rejected_at_construction() {
    // Single source of truth: state.bind + state keys are validated
    // together, so a keyless non-loopback state can never be built
    // (and therefore never served unauthenticated).
    let Err(err) = GatewayState::new(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "0.0.0.0:18080".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
    ) else {
        panic!("non-loopback keyless state must be rejected");
    };
    assert!(
        matches!(err, strixd_gateway::GatewayError::AuthNotConfigured { .. }),
        "got {err:?}"
    );
    // Same bind WITH a key constructs fine.
    let keys = strixd_gateway::api_keys_from_plaintext(&["secret".to_string()]);
    assert!(
        GatewayState::new(
            vec![test_route("test-model")],
            keys,
            None,
            "0.0.0.0:18080".parse().expect("wildcard bind"),
            Arc::new(UnavailableBackend),
        )
        .is_ok()
    );
    // Unspecified IPv6 likewise refused without credentials.
    assert!(
        GatewayState::new(
            Vec::new(),
            Vec::new(),
            None,
            "[::]:18080".parse().expect("v6 wildcard bind"),
            Arc::new(UnavailableBackend),
        )
        .is_err()
    );
}

#[tokio::test]
async fn lowercase_bearer_scheme_is_accepted() {
    let keys = strixd_gateway::api_keys_from_plaintext(&["secret".to_string()]);
    let state = GatewayState::new(
        vec![test_route("test-model")],
        keys,
        None,
        "192.0.2.10:18080".parse().expect("lan bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("keyed non-loopback state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/v1/models"))
        .header("Host", "192.0.2.10:18080")
        .header("Authorization", "bearer secret")
        .send()
        .await
        .expect("models request");
    assert_eq!(
        response.status().as_u16(),
        200,
        "lowercase bearer must pass"
    );
    handle.abort();
}

#[tokio::test]
async fn models_lists_route_aliases() {
    let state = loopback_state(
        vec![test_route("test-model"), test_route("other-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("models request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("models json");
    assert_eq!(body["object"], "list");
    let ids: Vec<&str> = body["data"]
        .as_array()
        .expect("data array")
        .iter()
        .map(|entry| entry["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["test-model", "other-model"]);
    assert_eq!(body["data"][0]["object"], "model");
    assert_eq!(body["data"][0]["owned_by"], "strixd");
    handle.abort();
}

#[tokio::test]
async fn chat_completion_proxies_non_streaming() {
    let mock = spawn_mock(gateway_responder(GatewayMockConfig::default())).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    // Non-canonical wire bytes (extra whitespace; keys already in
    // BTree order and the integer parses exactly as u64 in serde_json,
    // so whitespace stripping alone distinguishes a Value round-trip):
    // a re-serializing gateway would compact the bytes; verbatim must not.
    let raw_wire = b"{ \"messages\" : [ { \"content\" : \"hi\", \"role\" : \"user\" } ], \"model\" : \"test-model\", \"seed\" : 9007199254740993 }";
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(&raw_wire[..])
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("chat json");
    assert_eq!(body["id"], "chatcmpl-1");
    assert_eq!(body["choices"][0]["message"]["content"], "hello");
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, "POST");
    assert_eq!(captured[0].path, "/v1/chat/completions");
    let forwarded: Value = serde_json::from_slice(&captured[0].body).expect("forwarded json");
    let wire_value: Value = serde_json::from_slice(&raw_wire[..]).expect("wire json");
    assert_eq!(forwarded, wire_value);
    // Byte-verbatim (distinguishing): forwarded bytes are EXACTLY the
    // non-canonical wire bytes sent — whitespace stripping alone
    // proves no Value re-serialization happened in the gateway.
    assert_eq!(captured[0].body.as_slice(), &raw_wire[..]);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn proxy_forwards_content_type_accept_only_and_strips_gateway_auth() {
    let mock = spawn_mock(gateway_responder(GatewayMockConfig::default())).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("Authorization", "Bearer gateway-secret")
        .header("Cookie", "session=proxied-cookie")
        .header("Content-Type", "application/json; charset=utf-8")
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 200);
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    let forwarded = &captured[0].headers;
    assert!(
        !forwarded.contains_key("authorization"),
        "gateway bearer must never be forwarded to an Engine: {forwarded:?}"
    );
    assert!(
        !forwarded.contains_key("cookie"),
        "cookies must never be forwarded to an Engine: {forwarded:?}"
    );
    assert_eq!(
        forwarded.get("content-type").map(String::as_str),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        forwarded.get("accept").map(String::as_str),
        Some("application/json")
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn proxy_accepts_large_multimodal_sized_bodies() {
    let mock = spawn_mock(gateway_responder(GatewayMockConfig::default())).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let big = "x".repeat(2 * 1024 * 1024 + 512 * 1024);
    let payload = json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": big}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .json(&payload)
        .send()
        .await
        .expect("large chat request");
    assert_eq!(
        response.status().as_u16(),
        200,
        "2.5 MiB body must pass the ceiling"
    );
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert!(captured[0].body.len() > 2 * 1024 * 1024);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn chat_completion_streams_sse() {
    let mock = spawn_mock(gateway_responder(GatewayMockConfig::default())).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("stream request");
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.contains("text/event-stream"),
        "expected SSE content type, got {content_type}"
    );
    // Accumulate across chunk boundaries until a COMPLETE SSE frame
    // (`\n\n`-terminated) arrives. The mock holds its tail behind
    // `release_stream()`, so a complete frame here proves incremental
    // streaming regardless of transport chunk sizes/timing.
    let mut stream = response.bytes_stream();
    let mut text = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !text.contains("\n\n") {
            let chunk = stream.next().await.expect("stream chunk")?;
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
        Ok::<(), reqwest::Error>(())
    })
    .await
    .expect("first complete frame must arrive before release")
    .expect("first frame bytes");
    assert!(text.contains("\"hel\""), "first frame missing hel: {text}");
    assert!(
        !text.contains("[DONE]"),
        "first frame already complete (buffered?): {text}"
    );
    mock.release_stream();
    while let Some(item) = stream.next().await {
        let chunk = item.expect("stream chunk");
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(text.contains("\"lo\""), "second chunk missing: {text}");
    assert!(text.contains("[DONE]"), "terminator missing: {text}");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn chat_completion_admission_sheds_over_cap_while_stream_holds_permit() {
    // S-30 acceptance at the handler level: max_inflight=1, the
    // first streaming request holds the permit for its whole
    // stream lifetime; a concurrent request sheds with
    // 503 + Retry-After pre-engine; after the first stream ends
    // the cap frees and a third request succeeds.
    let mock = spawn_mock(gateway_responder(GatewayMockConfig::default())).await;
    let backend = backend_with_max_inflight(&mock, Engine::LlamaCpp, Some(1));
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new())
        .with_admission_timeout(std::time::Duration::from_millis(200));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });

    // First request: stream held open by the mock's release gate,
    // so its admission permit is held too.
    let first = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("first stream request");
    assert_eq!(first.status().as_u16(), 200);
    let mut first_stream = first.bytes_stream();
    let mut text = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !text.contains("\n\n") {
            let chunk = first_stream.next().await.expect("stream chunk")?;
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
        Ok::<(), reqwest::Error>(())
    })
    .await
    .expect("first frame arrives while permit held")
    .expect("first frame bytes");

    // Second concurrent request sheds on admission timeout.
    let shed = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("second request");
    assert_eq!(shed.status().as_u16(), 503, "over-cap request must shed");
    assert_eq!(
        shed.headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        Some("1"),
        "shed response carries Retry-After"
    );
    let shed_body = shed.text().await.expect("shed body");
    assert!(
        shed_body.contains("admission_timeout"),
        "shed body names admission_timeout: {shed_body}"
    );

    // End the first stream: permit frees, third request succeeds.
    mock.release_stream();
    while let Some(item) = first_stream.next().await {
        let _chunk = item.expect("first stream tail");
    }
    let third = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("third request");
    assert_eq!(third.status().as_u16(), 200, "cap freed after stream end");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn chat_completion_stream_stall_guard_terminates_idle_stream() {
    // S-33: with a short idle bound, a held stream tail (mock
    // never releases) terminates the body with an error instead
    // of hanging; the slot guard + admission permit drop with it.
    let mock = spawn_mock(gateway_responder(GatewayMockConfig::default())).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new())
        .with_stream_idle_timeout(std::time::Duration::from_millis(150));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("stream request");
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = response.bytes_stream();
    let mut text = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !text.contains("\n\n") {
            let chunk = stream.next().await.expect("stream chunk")?;
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
        Ok::<(), reqwest::Error>(())
    })
    .await
    .expect("first frame arrives before the stall")
    .expect("first frame bytes");
    assert!(text.contains("\"hel\""), "first frame missing hel: {text}");

    let stalled = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("stall termination must be prompt")
        .expect("stream must yield an item");
    assert!(
        stalled.is_err(),
        "idle stall must terminate with an error item: {stalled:?}"
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn unknown_model_returns_openai_404() {
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "nope",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 404);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "model_not_found");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("nope")),
        "message should name the model: {body}"
    );
    handle.abort();
}

#[tokio::test]
async fn backend_failure_returns_503() {
    let backend = Arc::new(MockBackend::failing(
        "memory budget exceeded: needed 10 bytes",
    ));
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 503);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "backend_unavailable");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("memory budget exceeded")),
        "message should carry backend error: {body}"
    );
    handle.abort();
}

#[tokio::test]
async fn crash_looping_returns_503_with_retry_after_header() {
    // S-03 acceptance: a crash-loop refusal maps to `503` with a
    // `Retry-After` header (seconds, > 0) and a slot-crash-looping
    // error body — generated before any upstream call, so upstream
    // error forwarding (429) is untouched.
    let backend = Arc::new(MockBackend::crash_looping("test-model", 42));
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 503);
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .expect("Retry-After header must be present")
        .to_string();
    let retry_after_secs: u64 = retry_after.parse().expect("Retry-After must be seconds");
    assert!(
        retry_after_secs > 0,
        "Retry-After must be > 0, got {retry_after}"
    );
    assert_eq!(retry_after_secs, 42);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "slot_crash_looping");
    assert_eq!(body["error"]["type"], "server_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("test-model")),
        "message should name the slot: {body}"
    );
    handle.abort();
}

#[tokio::test]
async fn slot_not_ready_returns_503_with_slot_not_ready_code() {
    // S-04 acceptance (gateway seam): a Warming slot refused by
    // the single dispatch predicate maps to a structured `503`
    // whose OpenAI code is `slot_not_ready`, naming the slot.
    let backend = Arc::new(MockBackend::not_ready("test-model"));
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 503);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "slot_not_ready");
    assert_eq!(body["error"]["type"], "server_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("test-model")),
        "message should name the slot: {body}"
    );
    handle.abort();
}

#[tokio::test]
async fn responses_proxies_passthrough() {
    let mock = spawn_mock(gateway_responder(GatewayMockConfig::default())).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "input": "hello"
    });
    let response = client
        .post(format!("{base}/v1/responses"))
        .json(&payload)
        .send()
        .await
        .expect("responses request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("responses json");
    assert_eq!(body["id"], "resp_1");
    assert_eq!(body["object"], "response");
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/responses");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn upstream_error_status_and_body_forwarded() {
    let config = GatewayMockConfig {
        chat_status: 429,
        chat_content_type: "application/json",
        chat_body: br#"{"error":{"code":"rate_limit","message":"slow down"}}"#.to_vec(),
        ..GatewayMockConfig::default()
    };
    let mock = spawn_mock(gateway_responder(config)).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 429);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "rate_limit");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn non_loopback_requires_bearer_key() {
    // Known vector: sha256("secret").
    let keys = api_keys_from_plaintext(&["secret".to_string()]);
    assert_eq!(
        keys[0].key_hash,
        "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
    );
    assert_eq!(sha256_hex("secret"), keys[0].key_hash);
    // State bind is non-loopback (middleware enforces auth); the
    // test listener itself is ephemeral loopback.
    let state = GatewayState::new(
        vec![test_route("test-model")],
        keys,
        None,
        "0.0.0.0:0".parse().expect("bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let no_header = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("models request");
    assert_eq!(no_header.status().as_u16(), 401);
    let body: Value = no_header.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "invalid_api_key");

    let wrong = client
        .get(format!("{base}/v1/models"))
        .bearer_auth("wrong-key")
        .send()
        .await
        .expect("models request");
    assert_eq!(wrong.status().as_u16(), 401);

    let right = client
        .get(format!("{base}/v1/models"))
        .bearer_auth("secret")
        .send()
        .await
        .expect("models request");
    assert_eq!(right.status().as_u16(), 200);

    let health = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status().as_u16(), 200);
    handle.abort();
}

#[tokio::test]
async fn loopback_allows_unauthenticated() {
    let state = loopback_state(
        vec![test_route("test-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("models request");
    assert_eq!(response.status().as_u16(), 200);
    handle.abort();
}
