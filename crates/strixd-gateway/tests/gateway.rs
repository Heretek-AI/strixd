//! Integration tests for the M7 gateway proxy and auth.
//!
//! The gateway runs on an ephemeral loopback listener and proxies
//! to a mock TCP upstream; the `SlotBackend` is mocked so no real
//! `Engine` is spawned.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use futures_util::StreamExt;
use serde_json::{Value, json};
use strixd_core::{ApiKeyConfig, Engine, Route};
use strixd_gateway::{
    GatewayState, SlotBackend, UnavailableBackend, UpstreamTarget, api_keys_from_plaintext,
    sha256_hex,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct Captured {
    method: String,
    path: String,
    body: Vec<u8>,
}

struct MockUpstream {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<Captured>>>,
    release: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    handle: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
struct MockConfig {
    chat_status: u16,
    chat_content_type: &'static str,
    chat_body: Vec<u8>,
    stream_body: Vec<u8>,
    responses_body: Vec<u8>,
}

impl Default for MockConfig {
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

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Captured> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if buf.len() > 64 * 1024 {
                    return None;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let content_length: usize = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    body.truncate(content_length);
    Some(Captured { method, path, body })
}

async fn spawn_mock(config: MockConfig) -> MockUpstream {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("mock addr");
    let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_loop = Arc::clone(&captured);
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let release: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>> =
        Arc::new(Mutex::new(Some(release_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let captured_conn = Arc::clone(&captured_loop);
            let release_conn = Arc::clone(&release_rx);
            let config_conn = config.clone();
            tokio::spawn(async move {
                let Some(request) = read_request(&mut socket).await else {
                    return;
                };
                let (status, content_type, body) = if request.path.contains("chat/completions") {
                    let parsed: Value =
                        serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                    if parsed.get("stream").and_then(Value::as_bool) == Some(true) {
                        (
                            200_u16,
                            "text/event-stream",
                            config_conn.stream_body.clone(),
                        )
                    } else {
                        (
                            config_conn.chat_status,
                            config_conn.chat_content_type,
                            config_conn.chat_body.clone(),
                        )
                    }
                } else if request.path.contains("/v1/responses") {
                    (
                        200_u16,
                        "application/json",
                        config_conn.responses_body.clone(),
                    )
                } else {
                    (
                        404_u16,
                        "application/json",
                        br#"{"error":"not found"}"#.to_vec(),
                    )
                };
                captured_conn.lock().expect("captured lock").push(request);
                let status_text = match status {
                    200 => "OK",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let head = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                if content_type.contains("text/event-stream") && body.len() > 16 {
                    // Hold the tail behind an explicit release signal:
                    // the client must observe a complete first frame
                    // BEFORE the mock sends the rest (no timing races,
                    // no chunk-boundary assumptions).
                    let mid = body.len() / 2;
                    let _ = socket.write_all(&body[..mid]).await;
                    let _ = socket.flush().await;
                    let receiver = release_conn.lock().expect("release lock").take();
                    if let Some(receiver) = receiver {
                        let _ = receiver.await;
                    }
                    let _ = socket.write_all(&body[mid..]).await;
                } else {
                    let _ = socket.write_all(&body).await;
                }
                let _ = socket.flush().await;
            });
        }
    });
    MockUpstream {
        addr,
        captured,
        release,
        handle,
    }
}

impl MockUpstream {
    /// Releases a held SSE tail (one-shot; later calls are no-ops).
    fn release_stream(&self) {
        if let Some(sender) = self.release.lock().expect("release lock").take() {
            let _ = sender.send(());
        }
    }

    fn stop(self) {
        self.handle.abort();
    }

    fn captured(&self) -> Vec<Captured> {
        self.captured.lock().expect("captured lock").clone()
    }
}

struct MockBackend {
    target: Option<UpstreamTarget>,
    error: Option<String>,
}

type BackendFuture<T> = Pin<Box<dyn std::future::Future<Output = T> + Send>>;

impl SlotBackend for MockBackend {
    fn ensure_loaded(
        &self,
        _alias: &str,
    ) -> BackendFuture<Result<UpstreamTarget, strixd_gateway::GatewayError>> {
        let target = self.target.clone();
        let error = self.error.clone();
        Box::pin(async move {
            if let Some(error) = error {
                return Err(strixd_gateway::GatewayError::Backend(error));
            }
            target.ok_or_else(|| strixd_gateway::GatewayError::Backend("no target".to_string()))
        })
    }

    fn touch(&self, _alias: &str) -> BackendFuture<()> {
        Box::pin(async {})
    }
}

fn test_route(alias: &str) -> Route {
    Route {
        alias: alias.to_string(),
        recipe_ids: vec!["recipes/test".to_string()],
    }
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
    let mock = spawn_mock(MockConfig::default()).await;
    let backend = Arc::new(MockBackend {
        target: Some(UpstreamTarget {
            base_url: format!("http://127.0.0.1:{}", mock.addr.port()),
            engine: Engine::LlamaCpp,
        }),
        error: None,
    });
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
async fn chat_completion_streams_sse() {
    let mock = spawn_mock(MockConfig::default()).await;
    let backend = Arc::new(MockBackend {
        target: Some(UpstreamTarget {
            base_url: format!("http://127.0.0.1:{}", mock.addr.port()),
            engine: Engine::LlamaCpp,
        }),
        error: None,
    });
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
    let backend = Arc::new(MockBackend {
        target: None,
        error: Some("memory budget exceeded: needed 10 bytes".to_string()),
    });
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
async fn responses_proxies_passthrough() {
    let mock = spawn_mock(MockConfig::default()).await;
    let backend = Arc::new(MockBackend {
        target: Some(UpstreamTarget {
            base_url: format!("http://127.0.0.1:{}", mock.addr.port()),
            engine: Engine::LlamaCpp,
        }),
        error: None,
    });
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
    let config = MockConfig {
        chat_status: 429,
        chat_content_type: "application/json",
        chat_body: br#"{"error":{"code":"rate_limit","message":"slow down"}}"#.to_vec(),
        ..MockConfig::default()
    };
    let mock = spawn_mock(config).await;
    let backend = Arc::new(MockBackend {
        target: Some(UpstreamTarget {
            base_url: format!("http://127.0.0.1:{}", mock.addr.port()),
            engine: Engine::LlamaCpp,
        }),
        error: None,
    });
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
    let _ = Body::empty();
    handle.abort();
}
