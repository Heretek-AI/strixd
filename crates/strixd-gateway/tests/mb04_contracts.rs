//! Integration/e2e coverage for MB-04 API contracts: `/v1/models`
//! reasoning metadata, Anthropic thinking/effort/stop/tool fidelity,
//! zero-side-effect `/v1/messages/count_tokens`, Responses typed SSE,
//! opt-in loop guard/sampling presets/preflight, and default
//! byte-exact pass-through.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use strixd_core::Engine;
use strixd_gateway::{GatewayError, GatewayState, SlotBackend, UnavailableBackend, UpstreamTarget};

use common::{
    Captured, FnResponder, MockBackend, backend_for, loopback_state, spawn_gateway, spawn_mock,
    test_route,
};

type BackendFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

struct TrackingBackend {
    inner: Arc<dyn SlotBackend>,
    ensure_calls: AtomicUsize,
    touch_calls: AtomicUsize,
}

impl SlotBackend for TrackingBackend {
    fn ensure_loaded(&self, alias: &str) -> BackendFuture<Result<UpstreamTarget, GatewayError>> {
        self.ensure_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.ensure_loaded(alias)
    }

    fn touch(&self, alias: &str) -> BackendFuture<()> {
        self.touch_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.touch(alias)
    }

    fn loaded_target(
        &self,
        alias: &str,
    ) -> BackendFuture<Result<Option<UpstreamTarget>, GatewayError>> {
        self.inner.loaded_target(alias)
    }
}

fn openai_responder() -> FnResponder<impl Fn(&Captured, &Value) -> (u16, &'static str, Vec<u8>)> {
    FnResponder::new(|request: &Captured, parsed: &Value| {
        if request.path == "/v1/messages/count_tokens" {
            return (200, "application/json", br#"{"input_tokens":42}"#.to_vec());
        }
        if request.path == "/v1/responses" {
            if parsed.get("stream").and_then(Value::as_bool) == Some(true) {
                let body = concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                );
                return (200, "text/event-stream", body.as_bytes().to_vec());
            }
            return (
                200,
                "application/json",
                br#"{"id":"resp_1","object":"response","status":"completed","output":[]}"#.to_vec(),
            );
        }
        (
            200,
            "application/json",
            br#"{"id":"chatcmpl-1","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#
                .to_vec(),
        )
    })
}

#[tokio::test]
async fn models_exposes_reasoning_capability_and_sampling_metadata() {
    let state = loopback_state(
        vec![test_route("qwen4-35b"), test_route("plain-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let body: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("models")
        .json()
        .await
        .expect("json");
    let data = body["data"].as_array().expect("data");
    let qwen = data
        .iter()
        .find(|entry| entry["id"] == "qwen4-35b")
        .expect("qwen");
    assert_eq!(qwen["reasoning"]["support"], "native");
    assert_eq!(qwen["reasoning"]["can_disable"], false);
    assert_eq!(
        qwen["reasoning"]["efforts"],
        json!(["low", "medium", "xhigh"])
    );
    assert_eq!(qwen["reasoning"]["default_effort"], "xhigh");
    assert_eq!(qwen["reasoning_options"][0]["type"], "effort");
    assert_eq!(
        qwen["reasoning_options"][0]["values"],
        json!(["low", "medium", "xhigh"])
    );
    assert_eq!(qwen["sampling_defaults"]["filter_order"][0], "penalties");
    let plain = data
        .iter()
        .find(|entry| entry["id"] == "plain-model")
        .expect("plain");
    assert_eq!(plain["reasoning"]["support"], "unknown");
    assert_eq!(plain["reasoning_options"], json!([]));
    handle.abort();
}

#[tokio::test]
async fn translated_messages_preserve_thinking_effort_stops_tools_and_echo_applied() {
    let mock = spawn_mock(openai_responder()).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("qwen-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "qwen-model",
        "max_tokens": 64,
        "thinking": {"type": "enabled", "budget_tokens": 2048},
        "output_config": {"effort": "max"},
        "stop_sequences": ["END"],
        "tools": [{"name": "f", "description": "d", "input_schema": {"type": "object"}}],
        "tool_choice": {"type": "any"},
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&payload)
        .send()
        .await
        .expect("messages");
    assert_eq!(response.status().as_u16(), 200);
    let applied = response
        .headers()
        .get("x-strixd-reasoning-applied")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        applied.contains("on effort=xhigh") && applied.contains("effort_mapped"),
        "applied header: {applied}"
    );
    let captured = mock.captured();
    assert_eq!(captured[0].path, "/v1/chat/completions");
    let forwarded: Value = serde_json::from_slice(&captured[0].body).expect("forwarded json");
    assert_eq!(forwarded["chat_template_kwargs"]["enable_thinking"], true);
    assert_eq!(forwarded["reasoning_budget_tokens"], 2048);
    assert_eq!(forwarded["reasoning_effort"], "xhigh");
    assert_eq!(forwarded["stop"], json!(["END"]));
    assert_eq!(forwarded["tool_choice"], "required");
    assert_eq!(forwarded["tools"][0]["function"]["name"], "f");
    assert_eq!(forwarded["parallel_tool_calls"], Value::Null);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn translated_messages_refuses_explicit_off_on_always_on_family_and_bad_stops() {
    let mock = spawn_mock(openai_responder()).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("gpt-oss-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "gpt-oss-model",
        "max_tokens": 64,
        "thinking": {"type": "disabled"},
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&payload)
        .send()
        .await
        .expect("messages");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("does not support disabling thinking"))
    );
    assert!(
        mock.captured().is_empty(),
        "invalid reasoning must not reach upstream"
    );

    let stops: Vec<String> = (0..65).map(|index| format!("s{index}")).collect();
    let bad_stops = json!({
        "model": "gpt-oss-model",
        "max_tokens": 64,
        "stop_sequences": stops,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&bad_stops)
        .send()
        .await
        .expect("messages");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["type"], "error");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn count_tokens_is_zero_side_effect_and_501_when_unsupported_or_unloaded() {
    let mock = spawn_mock(openai_responder()).await;
    let inner: Arc<dyn SlotBackend> = Arc::new(MockBackend::new(&mock, Engine::CrucibleStrixHalo));
    let tracking = Arc::new(TrackingBackend {
        inner,
        ensure_calls: AtomicUsize::new(0),
        touch_calls: AtomicUsize::new(0),
    });
    let state = loopback_state(
        vec![test_route("native-model")],
        Arc::clone(&tracking) as Arc<dyn SlotBackend>,
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "native-model",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/messages/count_tokens"))
        .json(&payload)
        .send()
        .await
        .expect("count tokens");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["input_tokens"], 42);
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/messages/count_tokens");
    assert_eq!(
        tracking.ensure_calls.load(Ordering::SeqCst),
        0,
        "count_tokens must not load or touch a slot"
    );
    assert_eq!(tracking.touch_calls.load(Ordering::SeqCst), 0);

    let streaming = json!({
        "model": "native-model",
        "max_tokens": 32,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base}/v1/messages/count_tokens"))
        .json(&streaming)
        .send()
        .await
        .expect("stream rejected");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["type"], "error");

    // Unsupported engine: 501 Anthropic envelope, no load.
    let mock2 = spawn_mock(openai_responder()).await;
    let inner2: Arc<dyn SlotBackend> = Arc::new(MockBackend::new(&mock2, Engine::LlamaCpp));
    let tracking2 = Arc::new(TrackingBackend {
        inner: inner2,
        ensure_calls: AtomicUsize::new(0),
        touch_calls: AtomicUsize::new(0),
    });
    let state2 = loopback_state(
        vec![test_route("llama-model")],
        Arc::clone(&tracking2) as Arc<dyn SlotBackend>,
        Vec::new(),
    );
    let (base2, handle2) = spawn_gateway(state2).await;
    let payload2 = json!({
        "model": "llama-model",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = client
        .post(format!("{base2}/v1/messages/count_tokens"))
        .json(&payload2)
        .send()
        .await
        .expect("unsupported count tokens");
    assert_eq!(response.status().as_u16(), 501);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["type"], "error");
    assert_eq!(tracking2.ensure_calls.load(Ordering::SeqCst), 0);
    assert!(mock2.captured().is_empty());
    handle.abort();
    handle2.abort();
    mock.stop();
    mock2.stop();
}

#[tokio::test]
async fn count_tokens_resolves_assignment_ids_and_unloaded_native_is_501() {
    let mock = spawn_mock(openai_responder()).await;
    let client = reqwest::Client::new();

    // Assignment-name model ids (the ids /v1/models advertises) resolve
    // even when the route alias differs.
    let alias_state = loopback_state(
        vec![strixd_core::Route {
            alias: "legacy-alias".to_string(),
            assignment_name: "canonical-id".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        }],
        Arc::new(MockBackend::new(&mock, Engine::CrucibleStrixHalo)),
        Vec::new(),
    );
    let (alias_base, alias_handle) = spawn_gateway(alias_state).await;
    let response = client
        .post(format!("{alias_base}/v1/messages/count_tokens"))
        .json(&json!({
            "model": "canonical-id",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .expect("assignment id count tokens");
    assert_eq!(response.status().as_u16(), 200);

    // Unloaded native slot: 501 Anthropic envelope, no load attempted.
    let unloaded_state = loopback_state(
        vec![test_route("unloaded-native-model")],
        Arc::new(UnavailableBackend),
        Vec::new(),
    );
    let (unloaded_base, unloaded_handle) = spawn_gateway(unloaded_state).await;
    let response = client
        .post(format!("{unloaded_base}/v1/messages/count_tokens"))
        .json(&json!({
            "model": "unloaded-native-model",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .expect("unloaded count tokens");
    assert_eq!(response.status().as_u16(), 501);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["type"], "error");
    alias_handle.abort();
    unloaded_handle.abort();
    mock.stop();
}

#[tokio::test]
async fn responses_stream_emits_typed_events_with_monotonic_sequence_numbers() {
    let mock = spawn_mock(openai_responder()).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/v1/responses"))
        .json(&json!({"model": "test-model", "input": "hi", "stream": true}))
        .send()
        .await
        .expect("responses stream");
    assert_eq!(response.status().as_u16(), 200);
    mock.release_stream();
    let text = response.text().await.expect("stream text");
    assert!(text.contains("event: response.created\n"), "got {text}");
    assert!(text.contains("\"sequence_number\":0"), "got {text}");
    assert!(text.contains("\"sequence_number\":1"), "got {text}");
    assert!(text.contains("\"sequence_number\":2"), "got {text}");
    assert!(text.contains("event: response.completed\n"), "got {text}");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn default_chat_pass_through_is_byte_exact_and_capability_fail_fast_does_not_mutate() {
    let mock = spawn_mock(openai_responder()).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("qwen-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let raw =
        b"{ \"model\" : \"qwen-model\", \"messages\" : [ { \"role\" : \"user\", \"content\" : \"hi\" } ], \"reasoning_effort\" : \"medium\", \"temperature\" : 0.0 }";
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(&raw[..])
        .send()
        .await
        .expect("chat");
    assert_eq!(response.status().as_u16(), 200);
    assert!(
        response
            .headers()
            .get("x-strixd-reasoning-applied")
            .is_some(),
        "mapped capability echoes applied reasoning"
    );
    let captured = mock.captured();
    assert_eq!(captured[0].body.as_slice(), &raw[..]);

    let invalid = json!({
        "model": "gpt-oss-model",
        "messages": [{"role":"user","content":"hi"}],
        "thinking": {"type":"disabled"}
    });
    let state2 = loopback_state(
        vec![test_route("gpt-oss-model")],
        backend_for(&mock, Engine::LlamaCpp),
        Vec::new(),
    );
    let (base2, handle2) = spawn_gateway(state2).await;
    let response = client
        .post(format!("{base2}/v1/chat/completions"))
        .json(&invalid)
        .send()
        .await
        .expect("invalid");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "invalid_reasoning");
    handle.abort();
    handle2.abort();
    mock.stop();
}

#[tokio::test]
async fn loop_guard_and_sampling_presets_are_opt_in_and_default_stays_untouched() {
    let mock = spawn_mock(openai_responder()).await;
    let default_state = loopback_state(
        vec![test_route("qwen3.8-model")],
        backend_for(&mock, Engine::LlamaCpp),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(default_state).await;
    let client = reqwest::Client::new();
    let repeated = json!({
        "model": "qwen3.8-model",
        "messages": [
            {"role":"assistant","content":null,"tool_calls":[{"id":"1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]},
            {"role":"tool","tool_call_id":"1","content":"out"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"2","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]},
            {"role":"tool","tool_call_id":"2","content":"out"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"3","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]},
            {"role":"tool","tool_call_id":"3","content":"out"}
        ]
    });
    let raw = serde_json::to_vec(&repeated).expect("json");
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(raw.clone())
        .send()
        .await
        .expect("default chat");
    assert_eq!(response.status().as_u16(), 200);
    let captured = mock.captured();
    assert_eq!(captured[0].body, raw, "default pass-through is byte-exact");

    let opt_in_state = loopback_state(
        vec![test_route("qwen3.8-model")],
        backend_for(&mock, Engine::LlamaCpp),
        Vec::new(),
    )
    .with_loop_guard_enabled(true)
    .with_sampling_presets_enabled(true);
    let (base2, handle2) = spawn_gateway(opt_in_state).await;
    let response = client
        .post(format!("{base2}/v1/chat/completions"))
        .json(&repeated)
        .send()
        .await
        .expect("opt-in chat");
    assert_eq!(response.status().as_u16(), 200);
    let captured = mock.captured();
    let forwarded: Value = serde_json::from_slice(&captured[1].body).expect("forwarded");
    let messages = forwarded["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 4, "repeated history washed: {messages:?}");
    assert!(
        messages[1]["content"]
            .as_str()
            .is_some_and(|text| text.contains("Repeated consecutively")),
        "note appended: {messages:?}"
    );
    assert_eq!(forwarded["temperature"], 1.0);
    assert_eq!(forwarded["top_p"], 0.95);
    assert_eq!(forwarded["top_k"], 20);

    // Explicit zero sampling survives opt-in injection.
    let zero_state = loopback_state(
        vec![test_route("qwen3.8-model")],
        backend_for(&mock, Engine::LlamaCpp),
        Vec::new(),
    )
    .with_sampling_presets_enabled(true);
    let (base3, handle3) = spawn_gateway(zero_state).await;
    let response = client
        .post(format!("{base3}/v1/chat/completions"))
        .json(&json!({"model":"qwen3.8-model","messages":[{"role":"user","content":"hi"}],"temperature":0.0}))
        .send()
        .await
        .expect("zero chat");
    assert_eq!(response.status().as_u16(), 200);
    let forwarded: Value =
        serde_json::from_slice(&mock.captured()[2].body).expect("forwarded zero");
    assert_eq!(forwarded["temperature"], 0.0);
    assert_eq!(forwarded["top_p"], 0.95);
    handle.abort();
    handle2.abort();
    handle3.abort();
    mock.stop();
}

#[tokio::test]
async fn sampling_presets_use_resolved_thinking_state() {
    let mock = spawn_mock(openai_responder()).await;
    let client = reqwest::Client::new();
    // Qwen4 always thinks: explicit disabled resolves to lowest-effort thinking,
    // so the thinking-on preset (temperature 1.0 / top_k 20) applies.
    let state = loopback_state(
        vec![test_route("qwen4-model")],
        backend_for(&mock, Engine::LlamaCpp),
        Vec::new(),
    )
    .with_sampling_presets_enabled(true);
    let (base, handle) = spawn_gateway(state).await;
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "qwen4-model",
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": "disabled"}
        }))
        .send()
        .await
        .expect("qwen4 chat");
    assert_eq!(response.status().as_u16(), 200);
    let forwarded: Value = serde_json::from_slice(&mock.captured()[0].body).expect("forwarded");
    assert_eq!(forwarded["temperature"], 1.0);
    assert_eq!(forwarded["top_k"], 20);
    assert!(forwarded.get("presence_penalty").is_none());

    // Qwen minimal effort resolves to thinking off: non-thinking preset applies.
    let state = loopback_state(
        vec![test_route("qwen-model")],
        backend_for(&mock, Engine::LlamaCpp),
        Vec::new(),
    )
    .with_sampling_presets_enabled(true);
    let (base, handle2) = spawn_gateway(state).await;
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "qwen-model",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "minimal"
        }))
        .send()
        .await
        .expect("qwen minimal chat");
    assert_eq!(response.status().as_u16(), 200);
    let forwarded: Value = serde_json::from_slice(&mock.captured()[1].body).expect("forwarded");
    assert_eq!(forwarded["temperature"], 0.7);
    assert_eq!(forwarded["top_k"], 40);
    assert_eq!(forwarded["presence_penalty"], 1.5);
    handle.abort();
    handle2.abort();
    mock.stop();
}

#[tokio::test]
async fn strict_preflight_is_opt_in_and_reports_stable_codes() {
    let mock = spawn_mock(openai_responder()).await;
    let default_state = loopback_state(
        vec![test_route("test-model")],
        backend_for(&mock, Engine::LlamaCpp),
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(default_state).await;
    let client = reqwest::Client::new();
    let wrong_token = json!({
        "model": "test-model",
        "max_output_tokens": 8,
        "messages": [{"role":"user","content":"hi"}]
    });
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&wrong_token)
        .send()
        .await
        .expect("default");
    assert_eq!(response.status().as_u16(), 200, "default pass-through");

    let strict_state = loopback_state(
        vec![test_route("test-model")],
        backend_for(&mock, Engine::LlamaCpp),
        Vec::new(),
    )
    .with_preflight_enabled(true);
    let (base2, handle2) = spawn_gateway(strict_state).await;
    let response = client
        .post(format!("{base2}/v1/chat/completions"))
        .json(&wrong_token)
        .send()
        .await
        .expect("strict");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "unsupported_parameter");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("max_tokens"))
    );

    let bad_format = json!({
        "model": "test-model",
        "messages": [{"role":"user","content":"hi"}],
        "response_format": {"type":"json_schema","json_schema":{"name":"x","schema":{"type":"object","patternProperties":{}}}}
    });
    let response = client
        .post(format!("{base2}/v1/chat/completions"))
        .json(&bad_format)
        .send()
        .await
        .expect("strict schema");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "invalid_response_format");
    handle.abort();
    handle2.abort();
    mock.stop();
}

#[tokio::test]
async fn gateway_state_default_local_models_metadata_present() {
    let state = GatewayState::default_local();
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let body: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("models")
        .json()
        .await
        .expect("json");
    assert_eq!(body["object"], "list");
    assert_eq!(body["data"], json!([]));
    handle.abort();
}
