//! W2-04 usage ledger (issue #162): every dispatched inference
//! request appends one metadata-only row — upstream-reported
//! token counts when present, `unknown` (NULL counts) when the
//! engine omits them, never fabricated. Exercised end-to-end over
//! HTTP against a store-backed gateway with the shared mock
//! upstream harness (`tests/common/`).

mod common;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use strixd_core::Engine;
use strixd_gateway::GatewayState;
use strixd_store::Store;

use common::{FnResponder, MockBackend, spawn_gateway, spawn_mock, test_route};

fn loopback_store_state(
    store: Store,
    routes: Vec<strixd_core::Route>,
    backend: MockBackend,
) -> GatewayState {
    GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(backend),
        Some(store),
    )
    .expect("valid state")
}

async fn poll_usage_rows(store: &Store, expected: usize) -> Vec<strixd_store::UsageRecord> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rows = store
            .list_usage_events(None, None, 50)
            .await
            .expect("list usage rows");
        if rows.len() >= expected || tokio::time::Instant::now() >= deadline {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

const CHAT_BODY: &str = r#"{"model":"test-model","messages":[{"role":"user","content":"hi"}]}"#;

#[tokio::test]
async fn nonstream_ok_records_upstream_tokens() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            200_u16,
            "application/json",
            br#"{"id":"x","choices":[{"message":{"role":"assistant","content":"ok"}}],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}}"#
                .to_vec(),
        )
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .header("x-request-id", "usage-req-1")
        .body(CHAT_BODY)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 200);

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1, "one usage row for the dispatch");
    let row = &rows[0];
    assert_eq!(row.endpoint, "chat-completions");
    assert!(!row.stream);
    assert_eq!(row.outcome, "ok");
    assert_eq!(row.http_status, Some(200));
    assert_eq!(row.tokens_source, "upstream");
    assert_eq!(row.prompt_tokens, Some(11));
    assert_eq!(row.completion_tokens, Some(3));
    assert_eq!(row.total_tokens, Some(14));
    assert_eq!(row.request_id.as_deref(), Some("usage-req-1"));
    assert_eq!(row.route_alias.as_deref(), Some("test-model"));
    assert_eq!(row.assignment_name.as_deref(), Some("test-model"));
    assert_eq!(row.engine, "llama-cpp");
    assert!(row.duration_ms.is_some_and(|d| d >= 0.0));
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn companion_endpoints_record_their_own_labels() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            200_u16,
            "application/json",
            br#"{"data":[{"embedding":[0.1,0.2]}],"results":[{"index":0,"relevance_score":0.9}]}"#
                .to_vec(),
        )
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::Gufo);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    for (path, body) in [
        (
            "/v1/embeddings",
            r#"{"model":"test-model","input":"hello"}"#,
        ),
        (
            "/v1/rerank",
            r#"{"model":"test-model","query":"q","documents":["a"]}"#,
        ),
        (
            "/v2/rerank",
            r#"{"model":"test-model","query":"q","documents":["a"]}"#,
        ),
    ] {
        let response = client
            .post(format!("{base}{path}"))
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .expect("companion request");
        assert_eq!(response.status().as_u16(), 200, "{path}");
        let _ = response.text().await.expect("companion response body");
    }

    let rows = poll_usage_rows(&usage_store, 3).await;
    assert_eq!(rows.len(), 3, "one usage row per companion dispatch");
    let mut endpoints: Vec<&str> = rows.iter().map(|row| row.endpoint.as_str()).collect();
    endpoints.sort_unstable();
    assert_eq!(endpoints, vec!["embeddings", "rerank", "rerank"]);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn nonstream_without_usage_records_unknown_never_zero() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            200_u16,
            "application/json",
            br#"{"id":"x","choices":[{"message":{"role":"assistant","content":"ok"}}]}"#.to_vec(),
        )
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(CHAT_BODY)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 200);

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.tokens_source, "unknown");
    assert_eq!(row.prompt_tokens, None, "omitted usage never becomes 0");
    assert_eq!(row.completion_tokens, None);
    assert_eq!(row.total_tokens, None);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn upstream_error_records_error_row_with_status() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            503_u16,
            "application/json",
            br#"{"error":"engine exploded"}"#.to_vec(),
        )
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(CHAT_BODY)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 503, "error forwards verbatim");

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.outcome, "error");
    assert_eq!(row.http_status, Some(503));
    assert_eq!(row.error_kind.as_deref(), Some("upstream_error"));
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn streamed_sse_records_terminal_usage() {
    let sse = "data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n\
               data: {\"id\":\"x\",\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2,\"total_tokens\":9}}\n\n\
               data: [DONE]\n\n";
    let mock = spawn_mock(FnResponder::new(move |_, _| {
        (200_u16, "text/event-stream", sse.as_bytes().to_vec())
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"test-model","stream":true,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("stream request");
    assert_eq!(response.status().as_u16(), 200);
    mock.release_stream();
    let _body = response.text().await.expect("stream body");

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1, "one usage row for the streamed dispatch");
    let row = &rows[0];
    assert!(row.stream);
    assert_eq!(row.outcome, "ok");
    assert_eq!(row.tokens_source, "upstream");
    assert_eq!(row.prompt_tokens, Some(7));
    assert_eq!(row.completion_tokens, Some(2));
    assert_eq!(row.total_tokens, Some(9));
    assert!(row.ttft_ms.is_some_and(|t| t >= 0.0));
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn anthropic_translated_records_usage() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            200_u16,
            "application/json",
            br#"{"id":"x","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":21,"completion_tokens":4,"total_tokens":25}}"#
                .to_vec(),
        )
    }))
    .await;
    // LlamaCpp has no native Anthropic support → translated path.
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(
            r#"{"model":"test-model","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
        )
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 200);
    let body = response.text().await.expect("messages body");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("anthropic json");
    assert_eq!(parsed["usage"]["input_tokens"], json!(21));

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.endpoint, "messages");
    assert_eq!(row.prompt_tokens, Some(21));
    assert_eq!(row.completion_tokens, Some(4));
    assert_eq!(row.total_tokens, Some(25));
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn anthropic_translated_without_usage_records_unknown_not_zeros() {
    // Review fix (PR #174 thread): the translator zero-fills
    // absent OpenAI counts on the client wire; the ledger must
    // record `unknown` (NULLs), never the zero-fills.
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            200_u16,
            "application/json",
            br#"{"id":"x","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#
                .to_vec(),
        )
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(
            r#"{"model":"test-model","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
        )
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 200);
    // Client wire still zero-fills (translation contract unchanged).
    let body = response.text().await.expect("messages body");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("anthropic json");
    assert_eq!(parsed["usage"]["input_tokens"], json!(0));
    assert_eq!(parsed["usage"]["output_tokens"], json!(0));

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.tokens_source, "unknown");
    assert_eq!(
        row.prompt_tokens, None,
        "zero-fill never recorded as reported"
    );
    assert_eq!(row.completion_tokens, None);
    assert_eq!(row.total_tokens, None);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn responses_nonstream_records_input_output_names() {
    // Review fix: /v1/responses usage uses input/output naming;
    // the non-stream extractor must select it (not OpenAI names).
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            200_u16,
            "application/json",
            br#"{"id":"resp_x","output":[],"usage":{"input_tokens":11,"output_tokens":3,"total_tokens":14}}"#
                .to_vec(),
        )
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::Gufo);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/responses"))
        .header("content-type", "application/json")
        .body(r#"{"model":"test-model","input":"hi"}"#)
        .send()
        .await
        .expect("responses request");
    assert_eq!(response.status().as_u16(), 200);

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.endpoint, "responses");
    assert_eq!(row.prompt_tokens, Some(11));
    assert_eq!(row.completion_tokens, Some(3));
    assert_eq!(row.total_tokens, Some(14));
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn anthropic_sse_error_event_records_error_outcome() {
    // Review fix: a translated upstream-error SSE chunk arrives
    // as an `error` event with HTTP 200 — the ledger outcome must
    // be `error`, not `ok`.
    let sse = "data: {\"error\":{\"message\":\"boom\",\"type\":\"api_error\"}}\n\n";
    let mock = spawn_mock(FnResponder::new(move |_, _| {
        (200_u16, "text/event-stream", sse.as_bytes().to_vec())
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(
            r#"{"model":"test-model","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        )
        .send()
        .await
        .expect("stream request");
    assert_eq!(response.status().as_u16(), 200);
    mock.release_stream();
    let _body = response.text().await.expect("stream body");

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, "error");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn undispatched_unknown_model_writes_no_row() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (200_u16, "application/json", b"{}".to_vec())
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"nope","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("unknown model request");
    assert_eq!(response.status().as_u16(), 404);

    tokio::time::sleep(Duration::from_millis(150)).await;
    let rows = usage_store
        .list_usage_events(None, None, 50)
        .await
        .expect("list usage rows");
    assert_eq!(rows.len(), 0, "pre-dispatch rejections are not usage");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn responses_translated_nonstream_records_upstream_usage() {
    let mock = spawn_mock(FnResponder::new(|request, _| {
        if request.path == "/v1/chat/completions" {
            (
                200_u16,
                "application/json",
                br#"{"id":"chatcmpl-t","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":13,"completion_tokens":4,"total_tokens":17}}"#
                    .to_vec(),
            )
        } else {
            (
                404_u16,
                "application/json",
                br#"{"error":{"message":"not found"}}"#.to_vec(),
            )
        }
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/v1/responses"))
        .header("content-type", "application/json")
        .body(r#"{"model":"test-model","input":"hi"}"#)
        .send()
        .await
        .expect("responses request");
    assert_eq!(response.status().as_u16(), 200);
    let body: serde_json::Value = response.json().await.expect("responses json");
    assert_eq!(body["object"], "response");
    assert_eq!(body["usage"]["input_tokens"], 13);
    assert_eq!(body["usage"]["output_tokens"], 4);

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.endpoint, "responses");
    assert_eq!(row.tokens_source, "upstream");
    assert_eq!(row.prompt_tokens, Some(13));
    assert_eq!(row.completion_tokens, Some(4));
    assert_eq!(row.total_tokens, Some(17));
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn responses_translated_stream_without_usage_records_unknown_not_zeros() {
    let sse = "data: {\"id\":\"chatcmpl-s\",\"object\":\"chat.completion.chunk\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-s\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let mock = spawn_mock(FnResponder::new(move |request, _| {
        if request.path == "/v1/chat/completions" {
            (200_u16, "text/event-stream", sse.as_bytes().to_vec())
        } else {
            (
                404_u16,
                "application/json",
                br#"{"error":{"message":"not found"}}"#.to_vec(),
            )
        }
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::Libosmos);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/v1/responses"))
        .header("content-type", "application/json")
        .body(r#"{"model":"test-model","input":"hi","stream":true}"#)
        .send()
        .await
        .expect("responses stream request");
    assert_eq!(response.status().as_u16(), 200);
    mock.release_stream();
    let text = response.text().await.expect("stream text");
    assert!(text.contains("response.completed"), "{text}");

    let rows = poll_usage_rows(&usage_store, 1).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.endpoint, "responses");
    assert!(row.stream);
    assert_eq!(row.tokens_source, "unknown");
    assert_eq!(row.prompt_tokens, None);
    assert_eq!(row.completion_tokens, None);
    handle.abort();
    mock.stop();
}
