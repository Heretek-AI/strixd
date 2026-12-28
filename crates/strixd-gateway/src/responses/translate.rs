//! Responses <-> Chat Completions translation (`#284`).
//!
//! Chunked out of `responses.rs` to keep each module under the
//! repository's 1500-line source-file guideline.

use std::collections::BTreeMap;
use std::error::Error;
use std::pin::Pin;

use axum::body::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use strixd_core::reasoning::{ReasoningApplied, ReasoningCapability, ThinkingSupport};

// --- Responses -> Chat Completions translation (#284) ---------------

/// Translates an `OpenAI` Responses request body into a Chat
/// Completions request body for Engines without native
/// `/v1/responses` support (see [`crate::responses`] module docs).
///
/// Supported mappings: `instructions` + `input` (string, message
/// items, and function-call history) → `messages`; `max_output_tokens`
/// → `max_tokens`; sampling scalars; `reasoning.effort` →
/// `reasoning_effort`; flat function `tools`/`tool_choice` → Chat
/// shape; `text.format` → `response_format`; and `stream` with
/// `stream_options.include_usage`. Known lossy edges: built-in
/// (non-function) tools, `previous_response_id`/conversation state,
/// and reasoning history items are dropped (Chat has no wire shape
/// for them).
#[must_use]
pub fn responses_request_to_chat(request: &Value) -> Value {
    let mut out = json!({});
    if let Some(model) = request.get("model") {
        out["model"] = model.clone();
    }
    out["messages"] = json!(translate_responses_messages(request));
    copy_responses_scalars(request, &mut out);
    copy_responses_stream_and_tools(request, &mut out);
    if let Some(response_format) = translate_responses_text_format(request) {
        out["response_format"] = response_format;
    }
    copy_responses_reasoning(request, &mut out);
    out
}

fn translate_responses_messages(request: &Value) -> Vec<Value> {
    let mut messages = Vec::new();
    if let Some(instructions) = request
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        messages.push(json!({"role": "system", "content": instructions}));
    }
    match request.get("input") {
        Some(Value::String(text)) => {
            messages.push(json!({"role": "user", "content": text}));
        }
        Some(Value::Array(items)) => {
            for item in items {
                append_response_item(&mut messages, item);
            }
        }
        Some(item @ Value::Object(_)) => append_response_item(&mut messages, item),
        _ => {}
    }
    messages
}

fn append_response_item(messages: &mut Vec<Value>, item: &Value) {
    match item {
        Value::String(text) => messages.push(json!({"role": "user", "content": text})),
        Value::Object(map) => {
            let item_type = map.get("type").and_then(Value::as_str);
            match item_type {
                Some("function_call") => append_function_call(messages, item),
                Some("function_call_output") => append_function_call_output(messages, item),
                Some("reasoning") => {}
                _ => {
                    if let Some(role) = map.get("role").and_then(Value::as_str) {
                        let content = translate_response_content(map.get("content"));
                        messages.push(json!({"role": role, "content": content}));
                    }
                }
            }
        }
        _ => {}
    }
}

fn append_function_call(messages: &mut Vec<Value>, item: &Value) {
    let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = match item.get("arguments") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => "{}".to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
    };
    let call = json!({
        "id": call_id,
        "type": "function",
        "function": {"name": name, "arguments": arguments},
    });
    let can_merge = messages.last_mut().is_some_and(|last| {
        last.get("role").and_then(Value::as_str) == Some("assistant")
            && last.get("tool_calls").is_some_and(Value::is_array)
            && last.get("content").is_none_or(Value::is_null)
    });
    if can_merge {
        if let Some(last) = messages.last_mut()
            && let Some(calls) = last.get_mut("tool_calls").and_then(Value::as_array_mut)
        {
            calls.push(call);
        }
        return;
    }
    messages.push(json!({
        "role": "assistant",
        "content": Value::Null,
        "tool_calls": [call],
    }));
}

fn append_function_call_output(messages: &mut Vec<Value>, item: &Value) {
    let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
    let content = match item.get("output") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    };
    messages.push(json!({
        "role": "tool",
        "tool_call_id": call_id,
        "content": content,
    }));
}

fn translate_response_content(content: Option<&Value>) -> Value {
    match content {
        Some(Value::String(text)) => json!(text),
        Some(Value::Array(parts)) => translate_response_parts(parts),
        _ => json!(""),
    }
}

fn translate_response_parts(parts: &[Value]) -> Value {
    let mut text_parts: Vec<String> = Vec::new();
    let mut chat_parts: Vec<Value> = Vec::new();
    let mut has_image = false;
    for part in parts {
        match part {
            Value::String(text) => {
                text_parts.push(text.clone());
                chat_parts.push(json!({"type": "text", "text": text}));
            }
            Value::Object(map) => {
                let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "input_image" | "image" | "image_url") {
                    if let Some(url) = response_image_url(part) {
                        has_image = true;
                        chat_parts.push(json!({
                            "type": "image_url",
                            "image_url": {"url": url},
                        }));
                    }
                } else if let Some(text) = map.get("text").and_then(Value::as_str) {
                    text_parts.push(text.to_string());
                    chat_parts.push(json!({"type": "text", "text": text}));
                }
            }
            _ => {}
        }
    }
    if has_image {
        json!(chat_parts)
    } else {
        json!(text_parts.join("\n"))
    }
}

fn response_image_url(part: &Value) -> Option<String> {
    match part.get("image_url") {
        Some(Value::String(url)) => Some(url.clone()),
        Some(Value::Object(object)) => object
            .get("url")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        _ => part
            .get("url")
            .and_then(Value::as_str)
            .map(ToString::to_string),
    }
}

fn copy_responses_scalars(request: &Value, out: &mut Value) {
    if let Some(max_output) = request.get("max_output_tokens")
        && !max_output.is_null()
    {
        out["max_tokens"] = max_output.clone();
    } else if let Some(max_tokens) = request.get("max_tokens")
        && !max_tokens.is_null()
    {
        out["max_tokens"] = max_tokens.clone();
    }
    for key in ["temperature", "top_p", "top_k", "user", "stop"] {
        if let Some(value) = request.get(key)
            && !value.is_null()
        {
            out[key] = value.clone();
        }
    }
    if let Some(parallel) = request.get("parallel_tool_calls")
        && !parallel.is_null()
    {
        out["parallel_tool_calls"] = parallel.clone();
    }
}

fn copy_responses_stream_and_tools(request: &Value, out: &mut Value) {
    if let Some(stream) = request.get("stream")
        && !stream.is_null()
    {
        out["stream"] = stream.clone();
        if stream.as_bool() == Some(true) {
            let mut options = request
                .get("stream_options")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            options
                .entry("include_usage".to_string())
                .or_insert_with(|| json!(true));
            out["stream_options"] = Value::Object(options);
        }
    }
    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        let translated: Vec<Value> = tools.iter().filter_map(translate_responses_tool).collect();
        if !translated.is_empty() {
            out["tools"] = json!(translated);
        }
    }
    if let Some(choice) = request.get("tool_choice")
        && let Some(translated) = translate_responses_tool_choice(choice)
    {
        out["tool_choice"] = translated;
    }
}

fn translate_responses_tool(tool: &Value) -> Option<Value> {
    if tool.get("type").and_then(Value::as_str) != Some("function") {
        return None;
    }
    if let Some(function) = tool.get("function").filter(|value| value.is_object()) {
        return Some(json!({"type": "function", "function": function}));
    }
    let name = tool.get("name").and_then(Value::as_str)?;
    let mut function = json!({"name": name});
    if let Some(description) = tool.get("description") {
        function["description"] = description.clone();
    }
    function["parameters"] = tool
        .get("parameters")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    if let Some(strict) = tool.get("strict")
        && !strict.is_null()
    {
        function["strict"] = strict.clone();
    }
    Some(json!({"type": "function", "function": function}))
}

fn translate_responses_tool_choice(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(text) if !text.is_empty() => Some(json!(text)),
        Value::Object(map) if map.get("type").and_then(Value::as_str) == Some("function") => {
            if let Some(function) = map.get("function").filter(|value| value.is_object()) {
                return Some(json!({"type": "function", "function": function}));
            }
            let name = map.get("name").and_then(Value::as_str)?;
            Some(json!({"type": "function", "function": {"name": name}}))
        }
        _ => None,
    }
}

fn translate_responses_text_format(request: &Value) -> Option<Value> {
    if let Some(existing) = request.get("response_format")
        && !existing.is_null()
    {
        return Some(existing.clone());
    }
    let format = request.get("text")?.get("format")?;
    let kind = format.get("type").and_then(Value::as_str)?;
    match kind {
        "json_object" => Some(json!({"type": "json_object"})),
        "json_schema" => {
            if let Some(nested) = format.get("json_schema").filter(|value| value.is_object()) {
                Some(json!({"type": "json_schema", "json_schema": nested}))
            } else {
                let mut schema = json!({});
                if let Some(name) = format.get("name") {
                    schema["name"] = name.clone();
                }
                if let Some(description) = format.get("description") {
                    schema["description"] = description.clone();
                }
                if let Some(inner) = format.get("schema") {
                    schema["schema"] = inner.clone();
                }
                if let Some(strict) = format.get("strict") {
                    schema["strict"] = strict.clone();
                }
                Some(json!({"type": "json_schema", "json_schema": schema}))
            }
        }
        _ => None,
    }
}

fn copy_responses_reasoning(request: &Value, out: &mut Value) {
    if let Some(effort) = request
        .get("reasoning")
        .and_then(|value| value.get("effort"))
        .filter(|value| !value.is_null())
    {
        out["reasoning_effort"] = effort.clone();
    }
    if let Some(effort) = request
        .get("reasoning_effort")
        .filter(|value| !value.is_null())
    {
        out["reasoning_effort"] = effort.clone();
    }
    for key in [
        "thinking",
        "chat_template_kwargs",
        "reasoning_budget_tokens",
    ] {
        if let Some(value) = request.get(key)
            && !value.is_null()
        {
            out[key] = value.clone();
        }
    }
}

/// Applies resolved reasoning controls (mapped model families) onto
/// a translated Chat Completions request; Unknown families keep the
/// direct wire translation.
pub(crate) fn apply_resolved_reasoning_to_chat_request(
    request: &Value,
    out: &mut Value,
    capability: &ReasoningCapability,
    applied: &ReasoningApplied,
) {
    if capability.support == ThinkingSupport::Unknown {
        return;
    }
    let has_explicit_effort = request
        .get("reasoning")
        .and_then(|value| value.get("effort"))
        .is_some_and(|value| !value.is_null())
        || request
            .get("reasoning_effort")
            .is_some_and(|value| !value.is_null());
    if !applied.enabled {
        if let Some(object) = out.as_object_mut() {
            object.remove("reasoning_effort");
            object.remove("reasoning_budget_tokens");
        }
        return;
    }
    if has_explicit_effort {
        out["reasoning_effort"] = json!(applied.effort.as_str());
    }
    if let Some(budget) = applied.budget_tokens {
        out["reasoning_budget_tokens"] = json!(budget);
    }
}

fn response_usage_value(usage: Option<&Value>) -> Value {
    let prompt = usage
        .and_then(|value| value.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion = usage
        .and_then(|value| value.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = usage
        .and_then(|value| value.get("total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| prompt.saturating_add(completion));
    let cached = usage
        .and_then(|value| value.get("prompt_tokens_details"))
        .and_then(|value| value.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = usage
        .and_then(|value| value.get("completion_tokens_details"))
        .and_then(|value| value.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "input_tokens": prompt,
        "input_tokens_details": {"cached_tokens": cached},
        "output_tokens": completion,
        "output_tokens_details": {"reasoning_tokens": reasoning},
        "total_tokens": total,
    })
}

fn chat_content_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts.iter().fold(String::new(), |mut out, part| {
            let text = match part {
                Value::String(text) => Some(text.as_str()),
                _ => part.get("text").and_then(Value::as_str),
            };
            if let Some(text) = text {
                out.push_str(text);
            }
            out
        }),
        _ => String::new(),
    }
}

fn chat_reasoning_text(message: &Value) -> Option<String> {
    message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            message
                .get("reasoning")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        })
        .map(ToString::to_string)
}

fn chat_tool_calls(message: &Value) -> Vec<Value> {
    message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |calls| {
            calls
                .iter()
                .map(|call| {
                    let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                    let function = call.get("function");
                    let name = function
                        .and_then(|value| value.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let arguments = function
                        .and_then(|value| value.get("arguments"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    json!({
                        "id": format!("fc_{}", sanitize_id(id)),
                        "type": "function_call",
                        "status": "completed",
                        "call_id": id,
                        "name": name,
                        "arguments": arguments,
                    })
                })
                .collect()
        })
}

fn sanitize_id(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn response_id_from_chat(chat_id: Option<&str>) -> String {
    let Some(id) = chat_id.filter(|id| !id.is_empty()) else {
        return "resp_unknown".to_string();
    };
    if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{}", sanitize_id(id))
    }
}

fn response_status_for_finish(reason: Option<&str>) -> (&'static str, Value) {
    match reason {
        Some("length") => ("incomplete", json!({"reason": "max_output_tokens"})),
        Some("content_filter") => ("incomplete", json!({"reason": "content_filter"})),
        _ => ("completed", Value::Null),
    }
}

/// Translates an `OpenAI` Chat Completions response body into a
/// Responses API `response` object.
#[must_use]
pub fn chat_response_to_responses(response: &Value, fallback_model: Option<&str>) -> Value {
    let choice = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let message = choice.get("message").cloned().unwrap_or_else(|| json!({}));
    let response_id = response_id_from_chat(response.get("id").and_then(Value::as_str));
    let finish_reason = choice.get("finish_reason").and_then(Value::as_str);
    let (status, incomplete_details) = response_status_for_finish(finish_reason);
    let model = response
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .or(fallback_model)
        .unwrap_or("unknown");
    let mut output = Vec::new();
    if let Some(reasoning) = chat_reasoning_text(&message) {
        output.push(json!({
            "id": format!("rs_{response_id}"),
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": reasoning}],
        }));
    }
    let text = chat_content_text(&message);
    let calls = chat_tool_calls(&message);
    if !text.is_empty() || calls.is_empty() {
        output.push(json!({
            "id": format!("msg_{response_id}"),
            "type": "message",
            "status": status,
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": text,
                "annotations": [],
            }],
        }));
    }
    output.extend(calls);
    json!({
        "id": response_id,
        "object": "response",
        "created_at": response.get("created").and_then(Value::as_u64).unwrap_or(0),
        "status": status,
        "error": Value::Null,
        "incomplete_details": incomplete_details,
        "model": model,
        "output": output,
        "usage": response_usage_value(response.get("usage")),
    })
}

// --- Streaming Chat Completions -> Responses translation ------------

#[derive(Debug, Default)]
struct StreamToolCall {
    output_index: usize,
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
}

/// Stateful Chat Completions SSE -> Responses SSE translator.
#[derive(Debug)]
pub struct ResponsesStreamTranslator {
    sequence: u64,
    response_id: String,
    model: String,
    created_at: u64,
    started: bool,
    finished: bool,
    reasoning_index: Option<usize>,
    reasoning_text: String,
    message_index: Option<usize>,
    text: String,
    tool_calls: BTreeMap<u64, StreamToolCall>,
    next_output_index: usize,
    finish_reason: Option<String>,
    usage: Option<Value>,
    original_usage: crate::usage::ExtractedUsage,
    saw_usage: bool,
}

impl Default for ResponsesStreamTranslator {
    fn default() -> Self {
        Self {
            sequence: 0,
            response_id: "resp_unknown".to_string(),
            model: "unknown".to_string(),
            created_at: 0,
            started: false,
            finished: false,
            reasoning_index: None,
            reasoning_text: String::new(),
            message_index: None,
            text: String::new(),
            tool_calls: BTreeMap::new(),
            next_output_index: 0,
            finish_reason: None,
            usage: None,
            original_usage: crate::usage::ExtractedUsage::default(),
            saw_usage: false,
        }
    }
}

impl ResponsesStreamTranslator {
    /// Creates a translator with an optional fallback model name.
    #[must_use]
    pub fn new(fallback_model: Option<&str>) -> Self {
        let mut translator = Self::default();
        if let Some(model) = fallback_model.filter(|model| !model.is_empty()) {
            translator.model = model.to_string();
        }
        translator
    }

    /// Upstream-reported usage presence observed so far (presence-only
    /// snapshot for the usage ledger; zero-fills never mark presence).
    #[must_use]
    pub(crate) fn usage_presence(&self) -> crate::usage::ExtractedUsage {
        if self.saw_usage {
            self.original_usage
        } else {
            crate::usage::ExtractedUsage::default()
        }
    }

    fn event_frame(&mut self, event_type: &str, mut data: Value) -> String {
        data["type"] = json!(event_type);
        data["sequence_number"] = json!(self.sequence);
        self.sequence = self.sequence.saturating_add(1);
        format!(
            "event: {event_type}\ndata: {}\n\n",
            serde_json::to_string(&data).unwrap_or_default()
        )
    }

    fn response_base(&self, status: &str, output: &Value, usage: &Value) -> Value {
        json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "error": Value::Null,
            "incomplete_details": Value::Null,
            "model": self.model,
            "output": output,
            "usage": usage,
        })
    }

    fn ensure_started(&mut self, out: &mut String) {
        if self.started {
            return;
        }
        self.started = true;
        let response = self.response_base("in_progress", &json!([]), &Value::Null);
        out.push_str(&self.event_frame("response.created", json!({"response": response})));
    }

    fn start_reasoning(&mut self, out: &mut String) -> usize {
        if let Some(index) = self.reasoning_index {
            return index;
        }
        let index = self.next_output_index;
        self.next_output_index += 1;
        self.reasoning_index = Some(index);
        let item_id = format!("rs_{}", self.response_id);
        let item = json!({"id": item_id, "type": "reasoning", "summary": []});
        out.push_str(&self.event_frame(
            "response.output_item.added",
            json!({"output_index": index, "item": item}),
        ));
        index
    }

    fn start_message(&mut self, out: &mut String) -> usize {
        if let Some(index) = self.message_index {
            return index;
        }
        let index = self.next_output_index;
        self.next_output_index += 1;
        self.message_index = Some(index);
        let item_id = format!("msg_{}", self.response_id);
        let item = json!({
            "id": item_id,
            "type": "message",
            "status": "in_progress",
            "role": "assistant",
            "content": [],
        });
        out.push_str(&self.event_frame(
            "response.output_item.added",
            json!({"output_index": index, "item": item}),
        ));
        out.push_str(&self.event_frame(
            "response.content_part.added",
            json!({
                "item_id": item_id,
                "output_index": index,
                "content_index": 0,
                "part": {"type": "output_text", "text": "", "annotations": []},
            }),
        ));
        index
    }

    fn push_reasoning(&mut self, delta: &str, out: &mut String) {
        let index = self.start_reasoning(out);
        self.reasoning_text.push_str(delta);
        let item_id = format!("rs_{}", self.response_id);
        out.push_str(&self.event_frame(
            "response.reasoning_summary_text.delta",
            json!({
                "item_id": item_id,
                "output_index": index,
                "summary_index": 0,
                "delta": delta,
            }),
        ));
    }

    fn push_text(&mut self, delta: &str, out: &mut String) {
        let index = self.start_message(out);
        self.text.push_str(delta);
        let item_id = format!("msg_{}", self.response_id);
        out.push_str(&self.event_frame(
            "response.output_text.delta",
            json!({
                "item_id": item_id,
                "output_index": index,
                "content_index": 0,
                "delta": delta,
                "logprobs": [],
            }),
        ));
    }

    fn push_tool_call_delta(&mut self, delta: &Value, out: &mut String) {
        let index = delta.get("index").and_then(Value::as_u64).unwrap_or(0);
        let function = delta.get("function");
        let name = function
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let arguments = function
            .and_then(|value| value.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let call_id = delta
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        if !self.tool_calls.contains_key(&index) {
            let output_index = self.next_output_index;
            self.next_output_index += 1;
            let resolved_id = call_id
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("call_{index}"));
            let item_id = format!("fc_{}", sanitize_id(&resolved_id));
            let item = json!({
                "id": item_id,
                "type": "function_call",
                "status": "in_progress",
                "call_id": resolved_id,
                "name": name,
                "arguments": "",
            });
            out.push_str(&self.event_frame(
                "response.output_item.added",
                json!({"output_index": output_index, "item": item}),
            ));
            self.tool_calls.insert(
                index,
                StreamToolCall {
                    output_index,
                    item_id,
                    call_id: resolved_id,
                    name: name.to_string(),
                    arguments: String::new(),
                },
            );
        }
        let Some(call) = self.tool_calls.get_mut(&index) else {
            return;
        };
        if call.name.is_empty() && !name.is_empty() {
            call.name = name.to_string();
        }
        if !arguments.is_empty() {
            call.arguments.push_str(arguments);
            let output_index = call.output_index;
            let item_id = call.item_id.clone();
            out.push_str(&self.event_frame(
                "response.function_call_arguments.delta",
                json!({
                    "item_id": item_id,
                    "output_index": output_index,
                    "delta": arguments,
                }),
            ));
        }
    }

    /// Feeds one decoded Chat Completions SSE JSON chunk and returns
    /// the translated Responses SSE bytes (possibly empty).
    #[must_use]
    pub fn push_chat_chunk(&mut self, chunk: &Value) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        if let Some(id) = chunk
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.response_id = response_id_from_chat(Some(id));
        }
        if let Some(model) = chunk
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
        {
            self.model = model.to_string();
        }
        if let Some(created) = chunk.get("created").and_then(Value::as_u64) {
            self.created_at = created;
        }
        let mut out = String::new();
        self.ensure_started(&mut out);
        if let Some(error) = chunk.get("error").filter(|value| value.is_object()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream stream error");
            let code = error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("upstream_error");
            out.push_str(&self.event_frame(
                "error",
                json!({"code": code, "message": message, "param": Value::Null}),
            ));
            self.finished = true;
            return out.into_bytes();
        }
        if let Some(usage) = chunk.get("usage").filter(|value| value.is_object()) {
            self.usage = Some(usage.clone());
            self.original_usage = crate::usage::extract_openai_usage(chunk);
            self.saw_usage = true;
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            return out.into_bytes();
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
        let Some(delta) = choice.get("delta") else {
            return out.into_bytes();
        };
        if let Some(reasoning) = delta
            .get("reasoning_content")
            .and_then(Value::as_str)
            .or_else(|| delta.get("reasoning").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
        {
            self.push_reasoning(reasoning, &mut out);
        }
        if let Some(text) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            self.push_text(text, &mut out);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                self.push_tool_call_delta(call, &mut out);
            }
        }
        out.into_bytes()
    }

    fn emit_reasoning_done(&mut self, out: &mut String) {
        let Some(index) = self.reasoning_index else {
            return;
        };
        let item_id = format!("rs_{}", self.response_id);
        let text = self.reasoning_text.clone();
        out.push_str(&self.event_frame(
            "response.reasoning_summary_text.done",
            json!({
                "item_id": item_id,
                "output_index": index,
                "summary_index": 0,
                "text": text,
            }),
        ));
        let item = json!({
            "id": item_id,
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": text}],
        });
        out.push_str(&self.event_frame(
            "response.output_item.done",
            json!({"output_index": index, "item": item}),
        ));
    }

    fn emit_message_done(&mut self, out: &mut String, status: &str) {
        let Some(index) = self.message_index else {
            return;
        };
        let item_id = format!("msg_{}", self.response_id);
        let text = self.text.clone();
        out.push_str(&self.event_frame(
            "response.output_text.done",
            json!({
                "item_id": item_id,
                "output_index": index,
                "content_index": 0,
                "text": text,
            }),
        ));
        out.push_str(&self.event_frame(
            "response.content_part.done",
            json!({
                "item_id": item_id,
                "output_index": index,
                "content_index": 0,
                "part": {"type": "output_text", "text": text, "annotations": []},
            }),
        ));
        let item = json!({
            "id": item_id,
            "type": "message",
            "status": status,
            "role": "assistant",
            "content": [{"type": "output_text", "text": text, "annotations": []}],
        });
        out.push_str(&self.event_frame(
            "response.output_item.done",
            json!({"output_index": index, "item": item}),
        ));
    }

    fn emit_tool_done(&mut self, out: &mut String) {
        let calls: Vec<StreamToolCall> =
            std::mem::take(&mut self.tool_calls).into_values().collect();
        for call in calls {
            out.push_str(&self.event_frame(
                "response.function_call_arguments.done",
                json!({
                    "item_id": call.item_id,
                    "output_index": call.output_index,
                    "arguments": call.arguments,
                }),
            ));
            let item = json!({
                "id": call.item_id,
                "type": "function_call",
                "status": "completed",
                "call_id": call.call_id,
                "name": call.name,
                "arguments": call.arguments,
            });
            out.push_str(&self.event_frame(
                "response.output_item.done",
                json!({"output_index": call.output_index, "item": item}),
            ));
        }
    }

    fn completed_output(&self) -> Vec<Value> {
        let mut items: Vec<(usize, Value)> = Vec::new();
        if let Some(index) = self.reasoning_index {
            items.push((
                index,
                json!({
                    "id": format!("rs_{}", self.response_id),
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": self.reasoning_text}],
                }),
            ));
        }
        if let Some(index) = self.message_index {
            items.push((
                index,
                json!({
                    "id": format!("msg_{}", self.response_id),
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": self.text,
                        "annotations": [],
                    }],
                }),
            ));
        }
        for call in self.tool_calls.values() {
            items.push((
                call.output_index,
                json!({
                    "id": call.item_id,
                    "type": "function_call",
                    "status": "completed",
                    "call_id": call.call_id,
                    "name": call.name,
                    "arguments": call.arguments,
                }),
            ));
        }
        items.sort_by_key(|(index, _)| *index);
        items.into_iter().map(|(_, item)| item).collect()
    }

    /// Finishes the stream: closes open output items and emits the
    /// terminal `response.completed` (or `response.incomplete`) event.
    #[must_use]
    pub fn finish(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let mut out = String::new();
        self.ensure_started(&mut out);
        let (status, incomplete_details) =
            response_status_for_finish(self.finish_reason.as_deref());
        self.emit_reasoning_done(&mut out);
        self.emit_message_done(&mut out, status);
        let output = self.completed_output();
        self.emit_tool_done(&mut out);
        let usage = response_usage_value(self.usage.as_ref());
        let mut response = self.response_base(status, &json!(output), &usage);
        response["incomplete_details"] = incomplete_details;
        let event_type = if status == "completed" {
            "response.completed"
        } else {
            "response.incomplete"
        };
        out.push_str(&self.event_frame(event_type, json!({"response": response})));
        self.finished = true;
        out.into_bytes()
    }
}

type BoxedByteStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, Box<dyn Error + Send + Sync>>> + Send>>;

const MAX_TRANSLATED_SSE_LINE_BYTES: usize = 1024 * 1024;

struct ChatStreamState<S> {
    upstream: Pin<Box<S>>,
    buffer: Vec<u8>,
    translator: ResponsesStreamTranslator,
    input_done: bool,
    done: bool,
    original_cell: std::sync::Arc<std::sync::Mutex<crate::usage::ExtractedUsage>>,
}

/// Adapts a raw Chat Completions SSE byte stream into a Responses API
/// typed-event SSE byte stream. Each upstream `data:` line is decoded
/// as a Chat chunk and translated through
/// [`ResponsesStreamTranslator`]; upstream-reported usage presence is
/// published into `original_cell` as soon as a chunk carries it.
pub(crate) fn translate_chat_stream_to_responses<S>(
    stream: S,
    fallback_model: Option<&str>,
    original_cell: std::sync::Arc<std::sync::Mutex<crate::usage::ExtractedUsage>>,
) -> BoxedByteStream
where
    S: Stream<Item = Result<Bytes, Box<dyn Error + Send + Sync>>> + Send + 'static,
{
    let state = ChatStreamState {
        upstream: Box::pin(stream),
        buffer: Vec::new(),
        translator: ResponsesStreamTranslator::new(fallback_model),
        input_done: false,
        done: false,
        original_cell,
    };
    Box::pin(futures_util::stream::unfold(
        state,
        |mut state| async move {
            loop {
                if state.done {
                    return None;
                }
                if let Some(pos) = state.buffer.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = state.buffer.drain(..=pos).collect();
                    let out = translate_chat_line(&mut state, &line);
                    if out.is_empty() {
                        continue;
                    }
                    return Some((Ok(Bytes::from(out)), state));
                }
                if state.buffer.len() >= MAX_TRANSLATED_SSE_LINE_BYTES {
                    state.done = true;
                    return Some((
                        Err(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "upstream SSE line too long",
                        )) as Box<dyn Error + Send + Sync>),
                        state,
                    ));
                }
                if state.input_done {
                    if !state.buffer.is_empty() {
                        let line = std::mem::take(&mut state.buffer);
                        let out = translate_chat_line(&mut state, &line);
                        if !out.is_empty() {
                            return Some((Ok(Bytes::from(out)), state));
                        }
                        continue;
                    }
                    state.done = true;
                    if let Ok(mut cell) = state.original_cell.lock() {
                        *cell = state.translator.usage_presence();
                    }
                    let out = state.translator.finish();
                    if out.is_empty() {
                        return None;
                    }
                    return Some((Ok(Bytes::from(out)), state));
                }
                match state.upstream.next().await {
                    Some(Ok(bytes)) => state.buffer.extend_from_slice(&bytes),
                    Some(Err(error)) => {
                        state.done = true;
                        return Some((Err(error), state));
                    }
                    None => state.input_done = true,
                }
            }
        },
    ))
}

fn translate_chat_line<S>(state: &mut ChatStreamState<S>, line: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(line);
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Vec::new();
    }
    let payload = trimmed.strip_prefix("data:").map_or("", str::trim);
    if payload.is_empty() {
        return Vec::new();
    }
    if payload == "[DONE]" {
        if let Ok(mut cell) = state.original_cell.lock() {
            *cell = state.translator.usage_presence();
        }
        let out = state.translator.finish();
        state.done = true;
        return out;
    }
    match serde_json::from_str::<Value>(payload) {
        Ok(value) => {
            let out = state.translator.push_chat_chunk(&value);
            if value.get("usage").is_some_and(Value::is_object)
                && let Ok(mut cell) = state.original_cell.lock()
            {
                *cell = state.translator.usage_presence();
            }
            if state.translator.finished {
                state.done = true;
            }
            out
        }
        Err(_) => Vec::new(),
    }
}
