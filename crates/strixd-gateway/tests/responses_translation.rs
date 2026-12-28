//! Issue #284: `/v1/responses` translation to Chat Completions for
//! engines without native Responses support, with native passthrough
//! preserved for capable engines (`gufo`).

mod common;

use serde_json::{Value, json};
use strixd_core::Engine;

use common::{
    Captured, FnResponder, backend_for, loopback_state, spawn_gateway, spawn_mock, test_route,
};

fn sse_events(text: &str) -> Vec<(Option<String>, Value)> {
    let mut events = Vec::new();
    let mut event_name: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event_name = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(payload) {
                events.push((event_name.take(), value));
            }
        } else if line.trim().is_empty() {
            event_name = None;
        }
    }
    events
}

fn chat_responder(
    status: u16,
    body: &'static [u8],
    stream: &'static [u8],
) -> FnResponder<impl Fn(&Captured, &Value) -> (u16, &'static str, Vec<u8>)> {
    FnResponder::new(move |request: &Captured, parsed: &Value| {
        if request.path == "/v1/responses" {
            return (
                404,
                "application/json",
                br#"{"error":{"message":"not found (POST /v1/chat/completions)"}}"#.to_vec(),
            );
        }
        if request.path == "/v1/chat/completions" {
            if parsed.get("stream").and_then(Value::as_bool) == Some(true) {
                return (200, "text/event-stream", stream.to_vec());
            }
            return (status, "application/json", body.to_vec());
        }
        (
            404,
            "application/json",
            br#"{"error":"unexpected path"}"#.to_vec(),
        )
    })
}

#[tokio::test]
async fn responses_nonstream_translates_request_and_response() {
    let mock = spawn_mock(chat_responder(
        200,
        br#"{"id":"chatcmpl-1","object":"chat.completion","created":123,"model":"translated-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello","reasoning_content":"brief thought"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13,"prompt_tokens_details":{"cached_tokens":2},"completion_tokens_details":{"reasoning_tokens":1}}}"#,
        b"",
    ))
    .await;
    let backend = backend_for(&mock, Engine::Libosmos);
    let state = loopback_state(vec![test_route("translated-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "translated-model",
        "instructions": "be terse",
        "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
        "max_output_tokens": 16,
        "temperature": 0.2,
        "reasoning": {"effort": "high"},
        "tools": [{
            "type": "function",
            "name": "get_weather",
            "description": "weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
        }],
        "tool_choice": {"type": "function", "name": "get_weather"}
    });
    let response = client
        .post(format!("{base}/v1/responses"))
        .json(&payload)
        .send()
        .await
        .expect("responses request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("responses json");
    handle.abort();

    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert!(
        body["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("resp_"))
    );
    assert_eq!(body["model"], "translated-model");
    let output = body["output"].as_array().expect("output array");
    let reasoning = output
        .iter()
        .find(|item| item["type"] == "reasoning")
        .expect("reasoning item");
    assert_eq!(reasoning["summary"][0]["text"], "brief thought", "{body}");
    let message = output
        .iter()
        .find(|item| item["type"] == "message")
        .expect("message item");
    assert_eq!(message["role"], "assistant");
    assert_eq!(message["content"][0]["type"], "output_text");
    assert_eq!(message["content"][0]["text"], "hello");
    assert_eq!(body["usage"]["input_tokens"], 10);
    assert_eq!(body["usage"]["output_tokens"], 3);
    assert_eq!(body["usage"]["total_tokens"], 13);
    assert_eq!(body["usage"]["input_tokens_details"]["cached_tokens"], 2);
    assert_eq!(
        body["usage"]["output_tokens_details"]["reasoning_tokens"],
        1
    );

    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/chat/completions");
    let forwarded: Value = serde_json::from_slice(&captured[0].body).expect("forwarded json");
    assert_eq!(
        forwarded["messages"][0],
        json!({"role": "system", "content": "be terse"})
    );
    assert_eq!(
        forwarded["messages"][1],
        json!({"role": "user", "content": "hi"})
    );
    assert_eq!(forwarded["max_tokens"], 16);
    assert_eq!(forwarded["temperature"], 0.2);
    assert_eq!(forwarded["reasoning_effort"], "high");
    assert_eq!(forwarded["tools"][0]["type"], "function");
    assert_eq!(forwarded["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(
        forwarded["tool_choice"],
        json!({"type": "function", "function": {"name": "get_weather"}})
    );
    assert!(forwarded.get("input").is_none());
    assert!(forwarded.get("max_output_tokens").is_none());
    mock.stop();
}

#[tokio::test]
async fn responses_nonstream_maps_tool_calls_and_tool_history() {
    let mock = spawn_mock(chat_responder(
        200,
        br#"{"id":"chatcmpl-tool","object":"chat.completion","created":5,"model":"tool-model","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":7,"completion_tokens":4,"total_tokens":11}}"#,
        b"",
    ))
    .await;
    let backend = backend_for(&mock, Engine::ProjectMaya);
    let state = loopback_state(vec![test_route("tool-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "model": "tool-model",
        "input": [
            {"role": "user", "content": "weather?"},
            {"type": "function_call", "call_id": "call_0", "name": "get_weather", "arguments": "{\"city\":\"Rome\"}"},
            {"type": "function_call_output", "call_id": "call_0", "output": "sunny"}
        ]
    });
    let response = client
        .post(format!("{base}/v1/responses"))
        .json(&payload)
        .send()
        .await
        .expect("responses tool request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("responses json");
    handle.abort();
    let output = body["output"].as_array().expect("output");
    let call = output
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("function_call output item");
    assert_eq!(call["call_id"], "call_1");
    assert_eq!(call["name"], "get_weather");
    assert_eq!(call["arguments"], r#"{"city":"Paris"}"#);

    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    let forwarded: Value = serde_json::from_slice(&captured[0].body).expect("forwarded json");
    let messages = forwarded["messages"].as_array().expect("messages");
    assert_eq!(messages[0], json!({"role": "user", "content": "weather?"}));
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["tool_calls"][0]["id"], "call_0");
    assert_eq!(
        messages[1]["tool_calls"][0]["function"]["name"],
        "get_weather"
    );
    assert_eq!(
        messages[1]["tool_calls"][0]["function"]["arguments"],
        "{\"city\":\"Rome\"}"
    );
    assert_eq!(
        messages[2],
        json!({"role": "tool", "tool_call_id": "call_0", "content": "sunny"})
    );
    mock.stop();
}

#[tokio::test]
async fn responses_stream_translates_text_tools_usage_and_reasoning_with_typed_events() {
    let chat_stream = b"data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":9,\"model\":\"stream-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"plan\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-s1\",\"model\":\"stream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-s1\",\"model\":\"stream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-s1\",\"model\":\"stream-model\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_9\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\"}}]},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-s1\",\"model\":\"stream-model\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"x\\\"}\"}}]},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-s1\",\"model\":\"stream-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: {\"id\":\"chatcmpl-s1\",\"model\":\"stream-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":6,\"total_tokens\":18}}\n\ndata: [DONE]\n\n";
    let mock = spawn_mock(chat_responder(200, b"", chat_stream)).await;
    let backend = backend_for(&mock, Engine::LlamaCpp);
    let state = loopback_state(vec![test_route("stream-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/v1/responses"))
        .json(&json!({"model": "stream-model", "input": "hi", "stream": true}))
        .send()
        .await
        .expect("responses stream request");
    assert_eq!(response.status().as_u16(), 200);
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("text/event-stream"))
    );
    mock.release_stream();
    let text = response.text().await.expect("stream body");
    handle.abort();

    let events = sse_events(&text);
    assert!(!events.is_empty(), "no SSE events: {text}");
    // Typed event line matches the payload type and sequence numbers
    // are strictly monotonic starting at 0.
    for (expected_seq, (event_name, value)) in events.iter().enumerate() {
        let event_type = value["type"].as_str().expect("event type");
        assert_eq!(event_name.as_deref(), Some(event_type), "{text}");
        assert_eq!(
            value["sequence_number"],
            u64::try_from(expected_seq).expect("sequence index"),
            "{text}"
        );
    }
    let created = events
        .iter()
        .find(|(_, value)| value["type"] == "response.created")
        .expect("response.created");
    assert_eq!(created.1["response"]["object"], "response");
    let deltas: Vec<&str> = events
        .iter()
        .filter(|(_, value)| value["type"] == "response.output_text.delta")
        .filter_map(|(_, value)| value["delta"].as_str())
        .collect();
    assert_eq!(deltas.concat(), "Hello", "{text}");
    let reasoning_deltas: String = events
        .iter()
        .filter(|(_, value)| value["type"] == "response.reasoning_summary_text.delta")
        .filter_map(|(_, value)| value["delta"].as_str())
        .collect();
    assert_eq!(reasoning_deltas, "plan", "{text}");
    let arg_deltas: String = events
        .iter()
        .filter(|(_, value)| value["type"] == "response.function_call_arguments.delta")
        .filter_map(|(_, value)| value["delta"].as_str())
        .collect();
    assert_eq!(arg_deltas, r#"{"q":"x"}"#, "{text}");
    let completed = events
        .iter()
        .find(|(_, value)| value["type"] == "response.completed")
        .expect("response.completed");
    let response_obj = &completed.1["response"];
    assert_eq!(response_obj["status"], "completed");
    assert_eq!(response_obj["usage"]["input_tokens"], 12);
    assert_eq!(response_obj["usage"]["output_tokens"], 6);
    assert_eq!(response_obj["usage"]["total_tokens"], 18);
    let output = response_obj["output"].as_array().expect("completed output");
    assert!(output.iter().any(|item| item["type"] == "reasoning"));
    assert!(output.iter().any(|item| item["type"] == "message"));
    let call = output
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("function_call output");
    assert_eq!(call["name"], "lookup");
    assert_eq!(call["arguments"], r#"{"q":"x"}"#);
    assert_eq!(call["call_id"], "call_9");

    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/chat/completions");
    let forwarded: Value = serde_json::from_slice(&captured[0].body).expect("forwarded json");
    assert_eq!(forwarded["stream"], true);
    assert_eq!(forwarded["stream_options"]["include_usage"], true);
    mock.stop();
}

#[tokio::test]
async fn responses_native_passthrough_preserved_for_gufo() {
    let mock = spawn_mock(FnResponder::new(|request: &Captured, _| {
        if request.path == "/v1/responses" {
            (
                200,
                "application/json",
                br#"{"id":"resp_native","object":"response","status":"completed","output":[]}"#
                    .to_vec(),
            )
        } else {
            (
                404,
                "application/json",
                br#"{"error":"unexpected path"}"#.to_vec(),
            )
        }
    }))
    .await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("native-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let raw = b"{ \"model\" : \"native-model\" , \"input\" : \"hi\" , \"vendor_ext\" : 1 }";
    let response = client
        .post(format!("{base}/v1/responses"))
        .header("content-type", "application/json")
        .body(&raw[..])
        .send()
        .await
        .expect("native responses request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["id"], "resp_native");
    handle.abort();
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/responses");
    assert_eq!(captured[0].body.as_slice(), &raw[..]);
    mock.stop();
}

#[tokio::test]
async fn responses_translated_upstream_error_forwards_verbatim() {
    let mock = spawn_mock(chat_responder(
        429,
        br#"{"error":{"code":"rate_limit","message":"slow down"}}"#,
        b"",
    ))
    .await;
    let backend = backend_for(&mock, Engine::Libosmos);
    let state = loopback_state(vec![test_route("error-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/v1/responses"))
        .json(&json!({"model": "error-model", "input": "hi"}))
        .send()
        .await
        .expect("responses error request");
    assert_eq!(response.status().as_u16(), 429);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "rate_limit");
    handle.abort();
    mock.stop();
}
