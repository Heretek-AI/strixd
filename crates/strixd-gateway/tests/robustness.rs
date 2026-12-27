//! MB-05 gateway conformance tests: bounded fair admission, stream
//! lifecycle (heartbeats/backpressure/deferred headers/disconnect),
//! liveness gating, and observability surfaces. Uses raw loopback
//! mock upstreams and a test `SlotBackend`; no real Engine/GPU.

mod common;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};
use strixd_core::{Engine, Slot, SlotState};
use strixd_gateway::{
    AdmissionPolicy, GatewayError, GatewayState, SlotBackend, UpstreamTarget,
    api_keys_from_plaintext,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use common::test_route;

type BackendFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

struct TestBackend {
    target: UpstreamTarget,
    slots: Arc<Mutex<Vec<Slot>>>,
}

impl TestBackend {
    fn new(port: u16, max_inflight: Option<u32>, slots: Vec<Slot>) -> Self {
        Self::new_engine(port, max_inflight, slots, Engine::LlamaCpp)
    }

    fn new_engine(port: u16, max_inflight: Option<u32>, slots: Vec<Slot>, engine: Engine) -> Self {
        Self {
            target: UpstreamTarget {
                base_url: format!("http://127.0.0.1:{port}"),
                engine,
                slot_id: "mock-slot".to_string(),
                max_inflight,
            },
            slots: Arc::new(Mutex::new(slots)),
        }
    }
}

impl SlotBackend for TestBackend {
    fn ensure_loaded(&self, _alias: &str) -> BackendFuture<Result<UpstreamTarget, GatewayError>> {
        let target = self.target.clone();
        Box::pin(async move { Ok(target) })
    }

    fn touch(&self, _alias: &str) -> BackendFuture<()> {
        Box::pin(async {})
    }

    fn list_slots(&self) -> BackendFuture<Vec<Slot>> {
        let slots = Arc::clone(&self.slots);
        Box::pin(async move { slots.lock().expect("slots").clone() })
    }

    fn in_use_count(&self, _slot_id: &str) -> BackendFuture<Option<u32>> {
        Box::pin(async { Some(0) })
    }

    fn unload_slot(&self, slot_id: &str) -> BackendFuture<Result<bool, GatewayError>> {
        let slots = Arc::clone(&self.slots);
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let mut slots = slots.lock().expect("slots");
            let before = slots.len();
            slots.retain(|slot| slot.id != slot_id);
            Ok(slots.len() != before)
        })
    }
}

fn slot_fixture(id: &str) -> Slot {
    Slot {
        id: id.to_string(),
        recipe_id: "recipes/test".to_string(),
        engine: Engine::LlamaCpp,
        state: SlotState::Running,
        pinned: false,
        estimated_ram_bytes: 1024,
        pid: Some(4242),
        last_used_at_unix_ms: 1_700_000_000_000,
        stalled: false,
        requests_served: 0,
        requests_failed: 0,
        last_ttft_ms: None,
        failure_reason: None,
    }
}

struct Request {
    _path: String,
    _body: Vec<u8>,
}

async fn read_request(socket: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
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
    let _method = parts.next()?;
    let path = parts.next()?.to_string();
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| {
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    body.truncate(content_length);
    Some(Request {
        _path: path,
        _body: body,
    })
}

type Handler =
    Arc<dyn Fn(TcpStream, Request) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

async fn spawn_raw_upstream<F, Fut>(handler: F) -> (u16, tokio::task::JoinHandle<()>)
where
    F: Fn(TcpStream, Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let handler: Handler = Arc::new(move |socket, request| Box::pin(handler(socket, request)));
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                if let Some(request) = read_request(&mut socket).await {
                    handler(socket, request).await;
                }
            });
        }
    });
    (port, handle)
}

async fn spawn_gateway(state: GatewayState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind gw");
    let addr = listener.local_addr().expect("gw addr");
    let app = state.app();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{addr}"), handle)
}

fn loopback_state(backend: Arc<TestBackend>) -> GatewayState {
    GatewayState::new(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
    )
    .expect("state")
}

fn lan_state(backend: Arc<TestBackend>) -> GatewayState {
    GatewayState::new(
        vec![test_route("test-model")],
        api_keys_from_plaintext(&["infer-key".to_string()]),
        Some("admin-token".to_string()),
        "192.0.2.10:18080".parse().expect("bind"),
        backend,
    )
    .expect("state")
}

async fn wait_for_metrics_with_token(base: &str, token: Option<&str>, needle: &str) {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut request = client.get(format!("{base}/metrics"));
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let body = request
            .send()
            .await
            .expect("metrics request")
            .text()
            .await
            .expect("metrics body");
        if body.contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "metrics never contained {needle}:\n{body}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_metrics(base: &str, needle: &str) {
    wait_for_metrics_with_token(base, None, needle).await;
}

const OPENAI_OK: &[u8] = br#"{"id":"chatcmpl-1","object":"chat.completion","model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;

fn json_response(status: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn sse_head() -> Vec<u8> {
    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec()
}

async fn hold_stream_upstream() -> (u16, tokio::task::JoinHandle<()>) {
    spawn_raw_upstream(|mut socket, _request| async move {
        let _ = socket.write_all(&sse_head()).await;
        let _ = socket
            .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n")
            .await;
        let _ = socket.flush().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let _ = socket.write_all(b"data: [DONE]\n\n").await;
        let _ = socket.flush().await;
    })
    .await
}

#[tokio::test]
async fn admission_queue_caps_and_deadline_taxonomy() {
    let (port, upstream) = hold_stream_upstream().await;
    let backend = Arc::new(TestBackend::new(port, Some(1), Vec::new()));
    let state = lan_state(backend)
        .with_admission_policy(AdmissionPolicy {
            max_pending: 2,
            max_pending_per_client: 1,
        })
        .with_admission_timeout(Duration::from_secs(2));
    let (base, gateway) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let first = client
        .post(format!("{base}/v1/chat/completions"))
        .header("Authorization", "Bearer infer-key")
        .json(&payload)
        .send()
        .await
        .expect("first");
    assert_eq!(first.status().as_u16(), 200);
    let mut first_stream = first.bytes_stream();
    let _first_chunk = first_stream.next().await.expect("chunk").expect("bytes");

    let queued_a2 = tokio::spawn({
        let client = client.clone();
        let base = base.clone();
        let payload = payload.clone();
        async move {
            client
                .post(format!("{base}/v1/chat/completions"))
                .header("Authorization", "Bearer infer-key")
                .json(&payload)
                .send()
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let client_full = client
        .post(format!("{base}/v1/chat/completions"))
        .header("Authorization", "Bearer infer-key")
        .json(&payload)
        .send()
        .await
        .expect("client full");
    assert_eq!(client_full.status().as_u16(), 429);
    assert_eq!(
        client_full
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let client_full_body = client_full.text().await.expect("body");
    assert!(
        client_full_body.contains("client_queue_full"),
        "{client_full_body}"
    );

    queued_a2.abort();

    let metrics = client
        .get(format!("{base}/metrics"))
        .header("Authorization", "Bearer admin-token")
        .send()
        .await
        .expect("metrics")
        .text()
        .await
        .expect("metrics text");
    assert!(
        metrics.contains("strixd_admission_shed_total{reason=\"client_queue_full\"} 1"),
        "{metrics}"
    );
    drop(first_stream);
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn admission_request_deadline_returns_408_without_retry_after() {
    let (port, upstream) = hold_stream_upstream().await;
    let backend = Arc::new(TestBackend::new(port, Some(1), Vec::new()));
    let state = loopback_state(backend).with_admission_timeout(Duration::from_secs(2));
    let (base, gateway) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let first = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("first");
    assert_eq!(first.status().as_u16(), 200);
    let mut first_stream = first.bytes_stream();
    let _ = first_stream.next().await.expect("chunk").expect("bytes");
    let deadline_response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("x-strixd-request-timeout-ms", "50")
        .json(&payload)
        .send()
        .await
        .expect("deadline request");
    assert_eq!(deadline_response.status().as_u16(), 408);
    assert!(deadline_response.headers().get("retry-after").is_none());
    let deadline_body = deadline_response.text().await.expect("deadline body");
    assert!(
        deadline_body.contains("deadline_exceeded"),
        "{deadline_body}"
    );
    drop(first_stream);
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn admission_global_queue_full_taxonomy() {
    let (port, upstream) = hold_stream_upstream().await;
    let backend = Arc::new(TestBackend::new(port, Some(1), Vec::new()));
    let keys = api_keys_from_plaintext(&[
        "key-a".to_string(),
        "key-b".to_string(),
        "key-c".to_string(),
    ]);
    let state = GatewayState::new(
        vec![test_route("test-model")],
        keys,
        None,
        "192.0.2.10:18080".parse().expect("bind"),
        backend,
    )
    .expect("state")
    .with_admission_policy(AdmissionPolicy {
        max_pending: 1,
        max_pending_per_client: 1,
    })
    .with_admission_timeout(Duration::from_secs(2));
    let (base, gateway) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let first = client
        .post(format!("{base}/v1/chat/completions"))
        .header("Authorization", "Bearer key-a")
        .json(&payload)
        .send()
        .await
        .expect("first");
    assert_eq!(first.status().as_u16(), 200);
    let mut first_stream = first.bytes_stream();
    let _ = first_stream.next().await.expect("chunk").expect("bytes");
    let queued = tokio::spawn({
        let client = client.clone();
        let base = base.clone();
        let payload = payload.clone();
        async move {
            client
                .post(format!("{base}/v1/chat/completions"))
                .header("Authorization", "Bearer key-a")
                .json(&payload)
                .send()
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let full = client
        .post(format!("{base}/v1/chat/completions"))
        .header("Authorization", "Bearer key-b")
        .json(&payload)
        .send()
        .await
        .expect("full");
    assert_eq!(full.status().as_u16(), 429);
    assert_eq!(
        full.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let body = full.text().await.expect("body");
    assert!(body.contains("queue_full"), "{body}");
    queued.abort();
    drop(first_stream);
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn sse_heartbeat_and_output_budget() {
    let (port, upstream) = spawn_raw_upstream(|mut socket, _request| async move {
        let _ = socket.write_all(&sse_head()).await;
        let _ = socket.write_all(b"data: hello\n\n").await;
        let _ = socket.flush().await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = socket.write_all(b"data: [DONE]\n\n").await;
        let _ = socket.flush().await;
    })
    .await;
    let backend = Arc::new(TestBackend::new(port, None, Vec::new()));
    let state = loopback_state(backend).with_sse_heartbeat_interval(Duration::from_millis(25));
    let (base, gateway) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let text = tokio::time::timeout(Duration::from_secs(3), async {
        let response = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&payload)
            .send()
            .await
            .expect("send");
        response.text().await.expect("body")
    })
    .await
    .expect("heartbeat stream completes");
    assert!(text.contains(": ping\n\n"), "missing heartbeat: {text}");
    assert!(text.contains("data: hello"), "{text}");
    assert!(text.contains("data: [DONE]"), "{text}");
    wait_for_metrics(&base, "strixd_stream_heartbeats_total ").await;
    gateway.abort();
    upstream.abort();

    // Output budget: one oversized chunk aborts the stream and
    // releases the admission permit.
    let (port, upstream) = spawn_raw_upstream(|mut socket, _request| async move {
        let _ = socket.write_all(&sse_head()).await;
        let _ = socket.write_all(b"data: 1234\n\n").await;
        let _ = socket.flush().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = socket
            .write_all(b"data: 0123456789abcdef0123456789abcdef\n\n")
            .await;
        let _ = socket.flush().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    })
    .await;
    let backend = Arc::new(TestBackend::new(port, Some(1), Vec::new()));
    let state = loopback_state(backend)
        .with_stream_max_output_bytes(16)
        .with_sse_heartbeat_interval(Duration::from_secs(10));
    let (base, gateway) = spawn_gateway(state).await;
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("send");
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = response.bytes_stream();
    let mut saw_error = false;
    while let Some(item) = stream.next().await {
        if item.is_err() {
            saw_error = true;
            break;
        }
    }
    assert!(saw_error, "oversized stream must terminate with error");
    drop(stream);
    wait_for_metrics(&base, "strixd_stream_backpressure_events_total 1").await;
    wait_for_metrics(&base, "strixd_admission_running 0").await;
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn client_disconnect_records_cancelled_outcome() {
    let (port, upstream) = hold_stream_upstream().await;
    let backend = Arc::new(TestBackend::new(port, Some(1), Vec::new()));
    let state = loopback_state(backend).with_sse_heartbeat_interval(Duration::from_secs(10));
    let (base, gateway) = spawn_gateway(state).await;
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
        .expect("send");
    let mut stream = response.bytes_stream();
    let _ = stream.next().await.expect("chunk").expect("bytes");
    drop(stream);
    wait_for_metrics(&base, "strixd_requests_cancelled_total 1").await;
    wait_for_metrics(&base, "strixd_admission_running 0").await;
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn deferred_headers_commit_early_and_error_after_headers_is_sse_frame() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    let (port, upstream) = spawn_raw_upstream(move |mut socket, _request| {
        let count = Arc::clone(&count);
        async move {
            let index = count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(150)).await;
            if index == 0 {
                let _ = socket.write_all(&sse_head()).await;
                let _ = socket.write_all(b"data: done\n\n").await;
            } else {
                let _ = socket
                    .write_all(&json_response(
                        "503 Service Unavailable",
                        br#"{"error":{"message":"warming","code":"backend_unavailable"}}"#,
                    ))
                    .await;
            }
            let _ = socket.flush().await;
        }
    })
    .await;
    let backend = Arc::new(TestBackend::new(port, None, Vec::new()));
    let state = loopback_state(backend)
        .with_stream_headers_timeout(Duration::from_millis(25))
        .with_sse_heartbeat_interval(Duration::from_millis(15));
    let (base, gateway) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let started = Instant::now();
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("first");
    assert!(
        started.elapsed() < Duration::from_millis(120),
        "headers should be committed before upstream responds"
    );
    assert_eq!(response.status().as_u16(), 200);
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/event-stream"))
    );
    let text = response.text().await.expect("body");
    assert!(text.contains(": ping\n\n"), "{text}");
    assert!(text.contains("data: done"), "{text}");
    wait_for_metrics(&base, "strixd_stream_deferred_headers_total 1").await;

    let second = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("second");
    assert_eq!(second.status().as_u16(), 200);
    let second_text = second.text().await.expect("second body");
    assert!(second_text.contains("upstream_error"), "{second_text}");
    assert!(second_text.contains("server_error"), "{second_text}");
    assert!(!second_text.contains("[DONE]"), "{second_text}");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn device_lost_is_sticky_gated_and_shown_in_slots() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    let (port, upstream) = spawn_raw_upstream(move |mut socket, _request| {
        let count = Arc::clone(&count);
        async move {
            let index = count.fetch_add(1, Ordering::SeqCst);
            let bytes = if index == 0 {
                json_response(
                    "503 Service Unavailable",
                    br#"{"error":{"code":"device_lost","message":"GPU context lost; restart required"}}"#,
                )
            } else {
                json_response("200 OK", OPENAI_OK)
            };
            let _ = socket.write_all(&bytes).await;
            let _ = socket.flush().await;
        }
    })
    .await;
    let backend = Arc::new(TestBackend::new(
        port,
        None,
        vec![slot_fixture("mock-slot")],
    ));
    let state = loopback_state(backend);
    let (base, gateway) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let first = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("first");
    assert_eq!(first.status().as_u16(), 503);
    assert!(
        first
            .text()
            .await
            .expect("first body")
            .contains("device_lost")
    );

    let slots: Value = client
        .get(format!("{base}/api/v1/slots"))
        .send()
        .await
        .expect("slots")
        .json()
        .await
        .expect("slots json");
    assert_eq!(slots["slots"][0]["device_lost"], true, "{slots}");
    wait_for_metrics(&base, "strixd_slot_device_lost_total 1").await;

    let second = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("second");
    assert_eq!(second.status().as_u16(), 503);
    assert!(second.headers().get("retry-after").is_none());
    let second_body = second.text().await.expect("second body");
    assert!(second_body.contains("device_lost"), "{second_body}");
    assert_eq!(requests.load(Ordering::SeqCst), 1, "gated pre-engine");

    let unload = client
        .delete(format!("{base}/api/v1/slots/mock-slot"))
        .send()
        .await
        .expect("unload");
    assert_eq!(unload.status().as_u16(), 200);
    let third = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("third");
    assert_eq!(third.status().as_u16(), 200, "unload clears device_lost");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn stall_watchdog_marks_wedged_and_gates_dispatch() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    let (port, upstream) = spawn_raw_upstream(move |mut socket, _request| {
        let count = Arc::clone(&count);
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            let _ = socket.write_all(&sse_head()).await;
            let _ = socket
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n")
                .await;
            let _ = socket.flush().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await;
    let backend = Arc::new(TestBackend::new(
        port,
        None,
        vec![slot_fixture("mock-slot")],
    ));
    let state = loopback_state(backend)
        .with_stall_timeout(Duration::from_millis(40))
        .with_sse_heartbeat_interval(Duration::from_secs(10));
    let (base, gateway) = spawn_gateway(state).await;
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
        .expect("active stream");
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = response.bytes_stream();
    let _ = stream.next().await.expect("chunk").expect("bytes");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let gated = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("gated");
    assert_eq!(gated.status().as_u16(), 503);
    assert_eq!(
        gated
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let body = gated.text().await.expect("body");
    assert!(body.contains("slot_unresponsive"), "{body}");
    assert_eq!(requests.load(Ordering::SeqCst), 1, "gated pre-engine");
    let slots: Value = client
        .get(format!("{base}/v1/slots"))
        .send()
        .await
        .expect("slots")
        .json()
        .await
        .expect("slots json");
    assert_eq!(slots[0]["wedged"], true, "{slots}");
    wait_for_metrics(&base, "strixd_slot_stall_events_total 1").await;
    drop(stream);
    gateway.abort();
    upstream.abort();
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn props_redacts_model_path_and_metrics_requires_admin() {
    let (port, upstream) = spawn_raw_upstream(|mut socket, _request| async move {
        let _ = socket.write_all(&json_response("200 OK", OPENAI_OK)).await;
        let _ = socket.flush().await;
    })
    .await;
    let backend = Arc::new(TestBackend::new(
        port,
        None,
        vec![slot_fixture("mock-slot")],
    ));
    let state = lan_state(backend).with_model_paths(HashMap::from([(
        "test-model".to_string(),
        std::path::PathBuf::from("/srv/models/secret.gguf"),
    )]));
    let (base, gateway) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let props = client
        .get(format!("{base}/props?model=test-model"))
        .header("Authorization", "Bearer infer-key")
        .send()
        .await
        .expect("props");
    assert_eq!(props.status().as_u16(), 200);
    let props_text = props.text().await.expect("props text");
    assert!(
        !props_text.contains("/srv/models/secret.gguf"),
        "{props_text}"
    );
    let props_json: Value = serde_json::from_str(&props_text).expect("json");
    assert_eq!(props_json["model_path"], Value::Null);
    assert_eq!(props_json["model_path_redacted"], true);
    assert_eq!(props_json["total_slots"], 1);
    assert_eq!(props_json["model_alias"], "test-model");

    let admin_props: Value = client
        .get(format!("{base}/props?model=test-model"))
        .header("Authorization", "Bearer admin-token")
        .send()
        .await
        .expect("admin props")
        .json()
        .await
        .expect("admin props json");
    assert_eq!(admin_props["model_path"], "/srv/models/secret.gguf");
    assert_eq!(admin_props["model_path_redacted"], false);

    let denied = client
        .get(format!("{base}/metrics"))
        .header("Authorization", "Bearer infer-key")
        .send()
        .await
        .expect("metrics denied");
    assert_eq!(denied.status().as_u16(), 403);
    let metrics = client
        .get(format!("{base}/metrics"))
        .header("Authorization", "Bearer admin-token")
        .send()
        .await
        .expect("metrics");
    assert_eq!(metrics.status().as_u16(), 200);
    assert!(
        metrics
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/plain"))
    );
    let metrics_text = metrics.text().await.expect("metrics text");
    assert!(metrics_text.contains("strixd_up 1"), "{metrics_text}");
    assert!(
        metrics_text.contains("strixd_admission_queued_total"),
        "{metrics_text}"
    );

    for path in ["/slots", "/v1/slots"] {
        let slots: Value = client
            .get(format!("{base}{path}"))
            .header("Authorization", "Bearer infer-key")
            .send()
            .await
            .expect("slots")
            .json()
            .await
            .expect("slots json");
        assert_eq!(slots.as_array().expect("array").len(), 1, "{path}: {slots}");
        assert_eq!(slots[0]["id"], "mock-slot");
        assert_eq!(slots[0]["is_processing"], false);
    }

    let completion = client
        .post(format!("{base}/v1/chat/completions"))
        .header("Authorization", "Bearer infer-key")
        .json(&json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .expect("completion");
    assert_eq!(completion.status().as_u16(), 200);
    let timing = completion
        .headers()
        .get("server-timing")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(timing.contains("admission;dur="), "{timing}");
    assert!(timing.contains("upstream;dur="), "{timing}");
    assert_eq!(
        completion.json::<Value>().await.expect("json")["id"],
        "chatcmpl-1"
    );
    wait_for_metrics_with_token(&base, Some("admin-token"), "strixd_requests_total 1").await;
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn oversized_request_timeout_header_does_not_overflow() {
    let (port, upstream) = spawn_raw_upstream(|mut socket, _request| async move {
        let _ = socket.write_all(&json_response("200 OK", OPENAI_OK)).await;
        let _ = socket.flush().await;
    })
    .await;
    let backend = Arc::new(TestBackend::new(port, None, Vec::new()));
    let state = loopback_state(backend);
    let (base, gateway) = spawn_gateway(state).await;
    let response = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .header("x-strixd-request-timeout-ms", format!("{}", u64::MAX))
        .json(&json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .expect("oversized header must not crash the request");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response.json::<Value>().await.expect("json")["id"],
        "chatcmpl-1"
    );
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn non_stream_anthropic_response_ignores_stream_output_budget() {
    let body = serde_json::to_vec(&json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "x".repeat(256)},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
    }))
    .expect("body");
    let (port, upstream) = spawn_raw_upstream(move |mut socket, _request| {
        let body = body.clone();
        async move {
            let _ = socket.write_all(&json_response("200 OK", &body)).await;
            let _ = socket.flush().await;
        }
    })
    .await;
    let backend = Arc::new(TestBackend::new(port, None, Vec::new()));
    let state = loopback_state(backend).with_stream_max_output_bytes(64);
    let (base, gateway) = spawn_gateway(state).await;
    let response = reqwest::Client::new()
        .post(format!("{base}/v1/messages"))
        .json(&json!({
            "model": "test-model",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status().as_u16(), 200);
    let text = tokio::time::timeout(Duration::from_secs(2), response.text())
        .await
        .expect("body timeout")
        .expect("non-stream anthropic body must not be budget-limited");
    assert!(text.contains(&"x".repeat(256)), "{text}");
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn native_anthropic_deferred_stream_heartbeats_do_not_count_against_budget() {
    let (port, upstream) = spawn_raw_upstream(|mut socket, _request| async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = socket.write_all(&sse_head()).await;
        let _ = socket.write_all(b"data: ok\n\n").await;
        let _ = socket.flush().await;
    })
    .await;
    let backend = Arc::new(TestBackend::new_engine(
        port,
        None,
        Vec::new(),
        Engine::ProjectMaya,
    ));
    let state = loopback_state(backend)
        .with_stream_headers_timeout(Duration::from_millis(25))
        .with_sse_heartbeat_interval(Duration::from_millis(10))
        .with_stream_max_output_bytes(12);
    let (base, gateway) = spawn_gateway(state).await;
    let payload = json!({
        "model": "test-model",
        "max_tokens": 16,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let text = tokio::time::timeout(Duration::from_secs(3), async {
        let response = reqwest::Client::new()
            .post(format!("{base}/v1/messages"))
            .json(&payload)
            .send()
            .await
            .expect("send");
        assert_eq!(response.status().as_u16(), 200);
        response.text().await.expect("deferred native stream body")
    })
    .await
    .expect("deferred native stream completes");
    assert!(text.contains(": ping\n\n"), "{text}");
    assert!(text.contains("data: ok"), "{text}");
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn anthropic_device_lost_is_sticky_for_native_and_translated() {
    for (engine, success_body) in [
        (
            Engine::ProjectMaya,
            br#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"model":"test-model","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#.to_vec(),
        ),
        (Engine::LlamaCpp, OPENAI_OK.to_vec()),
    ] {
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let (port, upstream) = spawn_raw_upstream(move |mut socket, _request| {
            let count = Arc::clone(&count);
            let success_body = success_body.clone();
            async move {
                let index = count.fetch_add(1, Ordering::SeqCst);
                let bytes = if index == 0 {
                    json_response(
                        "503 Service Unavailable",
                        br#"{"error":{"code":"device_lost","message":"GPU context lost; restart required"}}"#,
                    )
                } else {
                    json_response("200 OK", &success_body)
                };
                let _ = socket.write_all(&bytes).await;
                let _ = socket.flush().await;
            }
        })
        .await;
        let backend = Arc::new(TestBackend::new_engine(
            port,
            None,
            vec![slot_fixture("mock-slot")],
            engine,
        ));
        let state = loopback_state(backend);
        let (base, gateway) = spawn_gateway(state).await;
        let client = reqwest::Client::new();
        let payload = json!({
            "model": "test-model",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let first = client
            .post(format!("{base}/v1/messages"))
            .json(&payload)
            .send()
            .await
            .expect("first");
        assert_eq!(first.status().as_u16(), 503, "{engine:?}");
        assert!(first.text().await.expect("first body").contains("device_lost"));
        let second = client
            .post(format!("{base}/v1/messages"))
            .json(&payload)
            .send()
            .await
            .expect("second");
        assert_eq!(second.status().as_u16(), 503, "{engine:?}");
        assert!(second.headers().get("retry-after").is_none(), "{engine:?}");
        let second_body = second.text().await.expect("second body");
        assert!(second_body.contains("device_lost"), "{engine:?}: {second_body}");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "{engine:?}: sticky gate must stop dispatch pre-engine"
        );
        let slots: Value = client
            .get(format!("{base}/api/v1/slots"))
            .send()
            .await
            .expect("slots")
            .json()
            .await
            .expect("slots json");
        assert_eq!(slots["slots"][0]["device_lost"], true, "{engine:?}: {slots}");
        gateway.abort();
        upstream.abort();
    }
}

#[tokio::test]
async fn deferred_stream_503_device_lost_marks_slot_sticky() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    let (port, upstream) = spawn_raw_upstream(move |mut socket, _request| {
        let count = Arc::clone(&count);
        async move {
            let index = count.fetch_add(1, Ordering::SeqCst);
            if index == 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = socket
                    .write_all(&json_response(
                        "503 Service Unavailable",
                        br#"{"error":{"code":"device_lost","message":"GPU context lost; restart required"}}"#,
                    ))
                    .await;
            } else {
                let _ = socket.write_all(&json_response("200 OK", OPENAI_OK)).await;
            }
            let _ = socket.flush().await;
        }
    })
    .await;
    let backend = Arc::new(TestBackend::new(
        port,
        None,
        vec![slot_fixture("mock-slot")],
    ));
    let state = loopback_state(backend)
        .with_stream_headers_timeout(Duration::from_millis(25))
        .with_sse_heartbeat_interval(Duration::from_secs(10));
    let (base, gateway) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let first = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("first");
    assert_eq!(first.status().as_u16(), 200);
    let first_text = first.text().await.expect("first body");
    assert!(
        first_text.contains("after stream headers were committed"),
        "{first_text}"
    );
    wait_for_metrics(&base, "strixd_slot_device_lost_total 1").await;
    let second = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .expect("second");
    assert_eq!(second.status().as_u16(), 503);
    assert!(second.headers().get("retry-after").is_none());
    let second_body = second.text().await.expect("second body");
    assert!(second_body.contains("device_lost"), "{second_body}");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    gateway.abort();
    upstream.abort();
}

#[tokio::test]
async fn deferred_stream_client_disconnect_cancels_upstream_request() {
    let closed = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&closed);
    let (port, upstream) = spawn_raw_upstream(move |mut socket, _request| {
        let flag = Arc::clone(&flag);
        async move {
            let mut buf = [0_u8; 64];
            let result = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut buf)).await;
            if matches!(result, Ok(Ok(0) | Err(_))) {
                flag.store(1, Ordering::SeqCst);
            }
        }
    })
    .await;
    let backend = Arc::new(TestBackend::new(port, None, Vec::new()));
    let state = loopback_state(backend)
        .with_stream_headers_timeout(Duration::from_millis(25))
        .with_sse_heartbeat_interval(Duration::from_millis(15));
    let (base, gateway) = spawn_gateway(state).await;
    let response = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "test-model",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .expect("deferred headers");
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = response.bytes_stream();
    let _ = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("heartbeat")
        .expect("chunk");
    drop(stream);
    let deadline = Instant::now() + Duration::from_secs(1);
    while closed.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        closed.load(Ordering::SeqCst),
        1,
        "upstream request must be cancelled on client disconnect before headers"
    );
    gateway.abort();
    upstream.abort();
}
