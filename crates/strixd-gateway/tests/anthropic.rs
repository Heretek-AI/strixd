//! Integration tests for the M8 `Anthropic` `/v1/messages`
//! gateway: native passthrough for `CrucibleStrixHalo` and
//! translated passthrough for `LlamaCpp`, against a mock TCP
//! upstream with a mocked `SlotBackend` (no real `Engine`).

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use strixd_core::{ApiKeyConfig, Engine, Route};
use strixd_gateway::{GatewayState, SlotBackend, UnavailableBackend, UpstreamTarget};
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
    handle: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
struct MockConfig {
    anthropic: Vec<u8>,
    anthropic_stream: Vec<u8>,
    openai: Vec<u8>,
    openai_stream: Vec<u8>,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            anthropic: br#"{"id":"msg_native_1","type":"message","role":"assistant","model":"native-model","content":[{"type":"text","text":"native hello"}],"stop_reason":"end_turn","usage":{"input_tokens":4,"output_tokens":2}}"#.to_vec(),
            anthropic_stream: b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"native-model\",\"content\":[],\"usage\":{\"input_tokens\":4,\"output_tokens\":0}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hel\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_vec(),
            openai: br#"{"id":"chatcmpl-1","object":"chat.completion","model":"llama-model","choices":[{"index":0,"message":{"role":"assistant","content":"translated hello","tool_calls":[{"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":9,"completion_tokens":6}}"#.to_vec(),
            openai_stream: b"data: {\"id\":\"chatcmpl-9\",\"object\":\"chat.completion.chunk\",\"model\":\"llama-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-9\",\"model\":\"llama-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-9\",\"model\":\"llama-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-9\",\"model\":\"llama-model\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-9\",\"model\":\"llama-model\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"city\\\":\"}}]},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-9\",\"model\":\"llama-model\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Paris\\\"}\"}}]},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-9\",\"model\":\"llama-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\ndata: [DONE]\n\n".to_vec(),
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
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let captured_conn = Arc::clone(&captured_loop);
            let config_conn = config.clone();
            tokio::spawn(async move {
                let Some(request) = read_request(&mut socket).await else {
                    return;
                };
                let parsed: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                let streaming = parsed.get("stream").and_then(Value::as_bool) == Some(true);
                let (status, content_type, body) = if request.path.contains("/v1/messages") {
                    if streaming {
                        (
                            200_u16,
                            "text/event-stream",
                            config_conn.anthropic_stream.clone(),
                        )
                    } else {
                        (200_u16, "application/json", config_conn.anthropic.clone())
                    }
                } else if request.path.contains("/v1/chat/completions") {
                    if streaming {
                        (
                            200_u16,
                            "text/event-stream",
                            config_conn.openai_stream.clone(),
                        )
                    } else {
                        (200_u16, "application/json", config_conn.openai.clone())
                    }
                } else {
                    (
                        404_u16,
                        "application/json",
                        br#"{"error":"not found"}"#.to_vec(),
                    )
                };
                captured_conn.lock().expect("captured lock").push(request);
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                if content_type.contains("text/event-stream") && body.len() > 16 {
                    let mid = body.len() / 2;
                    let _ = socket.write_all(&body[..mid]).await;
                    let _ = socket.flush().await;
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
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
        handle,
    }
}

impl MockUpstream {
    fn stop(self) {
        self.handle.abort();
    }

    fn captured(&self) -> Vec<Captured> {
        self.captured.lock().expect("captured lock").clone()
    }
}

struct MockBackend {
    target: Option<UpstreamTarget>,
}

type BackendFuture<T> = Pin<Box<dyn std::future::Future<Output = T> + Send>>;

impl SlotBackend for MockBackend {
    fn ensure_loaded(
        &self,
        _alias: &str,
    ) -> BackendFuture<Result<UpstreamTarget, strixd_gateway::GatewayError>> {
        let target = self.target.clone();
        Box::pin(async move {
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

fn backend_for(mock: &MockUpstream, engine: Engine) -> Arc<dyn SlotBackend> {
    Arc::new(MockBackend {
        target: Some(UpstreamTarget {
            base_url: format!("http://127.0.0.1:{}", mock.addr.port()),
            engine,
        }),
    })
}

fn parse_sse_events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect()
}

#[tokio::test]
async fn native_messages_passthrough_verbatim() {
    let mock = spawn_mock(MockConfig::default()).await;
    let backend = backend_for(&mock, Engine::CrucibleStrixHalo);
    let state = loopback_state(vec![test_route("native-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    // Non-canonical wire bytes: a reserializing gateway would
    // compact them; verbatim passthrough must not.
    let raw_wire = b"{ \"model\" : \"native-model\", \"max_tokens\" : 32, \"messages\" : [ { \"role\" : \"user\", \"content\" : \"hi\" } ] }";
    let response = client
        .post(format!("{base}/v1/messages"))
        .header("content-type", "application/json")
        .body(&raw_wire[..])
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("messages json");
    assert_eq!(body["id"], "msg_native_1");
    assert_eq!(body["type"], "message");
    assert_eq!(body["content"][0]["text"], "native hello");
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, "POST");
    assert_eq!(captured[0].path, "/v1/messages");
    assert_eq!(captured[0].body.as_slice(), &raw_wire[..]);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn native_messages_streaming_sse_passthrough() {
    let config = MockConfig::default();
    let expected = String::from_utf8_lossy(&config.anthropic_stream).into_owned();
    let mock = spawn_mock(config).await;
    let backend = backend_for(&mock, Engine::ProjectMaya);
    let state = loopback_state(vec![test_route("native-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "native-model",
        "max_tokens": 32,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&payload)
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.contains("text/event-stream"),
        "expected SSE passthrough, got {content_type}"
    );
    let text = response.text().await.expect("stream text");
    assert_eq!(text, expected, "native SSE must pass through verbatim");
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/messages");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn translated_messages_non_streaming() {
    let mock = spawn_mock(MockConfig::default()).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("llama-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "llama-model",
        "max_tokens": 128,
        "system": "be terse",
        "temperature": 0.5,
        "messages": [{"role": "user", "content": "weather?"}],
        "tools": [{"name": "get_weather", "description": "weather", "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}}],
        "tool_choice": {"type": "any"},
    });
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&payload)
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("messages json");
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["model"], "llama-model");
    assert_eq!(
        body["content"][0],
        json!({"type": "text", "text": "translated hello"})
    );
    assert_eq!(body["content"][1]["type"], "tool_use");
    assert_eq!(body["content"][1]["name"], "get_weather");
    assert_eq!(body["content"][1]["input"], json!({"city": "Paris"}));
    assert_eq!(body["stop_reason"], "tool_use");
    assert_eq!(
        body["usage"],
        json!({"input_tokens": 9, "output_tokens": 6})
    );
    // Upstream received the translated `OpenAI` request.
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/chat/completions");
    let forwarded: Value = serde_json::from_slice(&captured[0].body).expect("forwarded json");
    assert_eq!(forwarded["model"], "llama-model");
    assert_eq!(forwarded["max_tokens"], 128);
    assert_eq!(forwarded["temperature"], 0.5);
    assert_eq!(
        forwarded["messages"][0],
        json!({"role": "system", "content": "be terse"})
    );
    assert_eq!(
        forwarded["messages"][1],
        json!({"role": "user", "content": "weather?"})
    );
    assert_eq!(forwarded["tool_choice"], "required");
    assert_eq!(forwarded["tools"][0]["type"], "function");
    assert_eq!(forwarded["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(
        forwarded["tools"][0]["function"]["parameters"]["properties"]["city"]["type"],
        "string"
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn translated_messages_streaming() {
    let mock = spawn_mock(MockConfig::default()).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("llama-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "llama-model",
        "max_tokens": 128,
        "system": "be terse",
        "stream": true,
        "messages": [{"role": "user", "content": "weather?"}],
    });
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&payload)
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.contains("text/event-stream"),
        "expected translated SSE, got {content_type}"
    );
    let text = response.text().await.expect("stream text");
    let events = parse_sse_events(&text);
    assert!(!events.is_empty(), "expected translated events: {text}");
    let types: Vec<&str> = events
        .iter()
        .filter_map(|value| value["type"].as_str())
        .collect();
    assert_eq!(types.first(), Some(&"message_start"));
    assert_eq!(types.last(), Some(&"message_stop"));
    let position = |kind: &str| {
        types
            .iter()
            .position(|value| *value == kind)
            .unwrap_or_else(|| panic!("event {kind} missing from {types:?}"))
    };
    assert!(position("message_start") < position("content_block_start"));
    assert!(position("content_block_start") < position("message_delta"));
    assert!(position("message_delta") < position("message_stop"));
    assert_eq!(events[0]["message"]["id"], "chatcmpl-9");
    assert_eq!(events[0]["message"]["model"], "llama-model");
    let text_joined: String = events
        .iter()
        .filter(|value| value["delta"]["type"] == "text_delta")
        .filter_map(|value| value["delta"]["text"].as_str())
        .collect();
    assert_eq!(text_joined, "Hello");
    let tool_start = events
        .iter()
        .find(|value| value["content_block"]["type"] == "tool_use")
        .expect("tool_use block start");
    assert_eq!(tool_start["content_block"]["name"], "get_weather");
    let args_joined: String = events
        .iter()
        .filter(|value| value["delta"]["type"] == "input_json_delta")
        .filter_map(|value| value["delta"]["partial_json"].as_str())
        .collect();
    let args: Value = serde_json::from_str(&args_joined).expect("joined args json");
    assert_eq!(args, json!({"city": "Paris"}));
    let delta = events
        .iter()
        .find(|value| value["type"] == "message_delta")
        .expect("message_delta");
    assert_eq!(delta["delta"]["stop_reason"], "tool_use");
    assert_eq!(delta["usage"]["output_tokens"], 5);
    // Upstream received a streaming `OpenAI` request.
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/chat/completions");
    let forwarded: Value = serde_json::from_slice(&captured[0].body).expect("forwarded json");
    assert_eq!(forwarded["stream"], true);
    assert_eq!(forwarded["stream_options"]["include_usage"], true);
    assert_eq!(
        forwarded["messages"][0],
        json!({"role": "system", "content": "be terse"})
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn unknown_model_returns_anthropic_404() {
    let state = loopback_state(
        vec![test_route("llama-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "nope",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&payload)
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 404);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "not_found_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("nope")),
        "message should name the model: {body}"
    );
    assert!(
        body["error"].get("code").is_none(),
        "no OpenAI code: {body}"
    );
    handle.abort();
}

#[tokio::test]
async fn auth_applies_to_messages_on_non_loopback() {
    let keys = strixd_gateway::api_keys_from_plaintext(&["secret".to_string()]);
    let state = GatewayState::new(
        vec![test_route("llama-model")],
        keys,
        None,
        "0.0.0.0:0".parse().expect("bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "llama-model",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let unauthenticated = client
        .post(format!("{base}/v1/messages"))
        .json(&payload)
        .send()
        .await
        .expect("messages request");
    assert_eq!(unauthenticated.status().as_u16(), 401);
    let rejected: Value = unauthenticated.json().await.expect("error json");
    assert_eq!(rejected["type"], "error");
    assert_eq!(rejected["error"]["type"], "authentication_error");

    // With the key, auth passes and the `Anthropic` backend-error
    // envelope surfaces (no backend configured in this state).
    let authenticated = client
        .post(format!("{base}/v1/messages"))
        .bearer_auth("secret")
        .json(&payload)
        .send()
        .await
        .expect("messages request");
    assert_eq!(authenticated.status().as_u16(), 503);
    let body: Value = authenticated.json().await.expect("error json");
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
    handle.abort();
}

#[tokio::test]
async fn native_backend_down_uses_anthropic_503_envelope() {
    // Crucible target on a dead port: transport failure must use the
    // Anthropic envelope, not the shared OpenAI proxy envelope.
    let backend = Arc::new(MockBackend {
        target: Some(UpstreamTarget {
            base_url: "http://127.0.0.1:1".to_string(),
            engine: Engine::CrucibleStrixHalo,
        }),
    });
    let state = loopback_state(vec![test_route("native-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "native-model",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&payload)
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 503);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["type"], "error", "Anthropic envelope: {body}");
    assert_eq!(body["error"]["type"], "api_error");
    assert!(
        body["error"].get("code").is_none(),
        "no OpenAI code field: {body}"
    );
    handle.abort();
}
