//! Responses API support: typed SSE normalization for native
//! `/v1/responses` engines plus a Responses -> Chat Completions
//! request/response/SSE translator for engines without native support
//! (`#284`).
//!
//! Adapted from `MBufo`'s typed Responses stream contract
//! `src/cli/serve/chat_responses.hpp` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026 gufo
//! contributors, MIT License). See `THIRD_PARTY_NOTICES.md`.
//!
//! Native passthrough (`gufo`) keeps upstream frames byte-for-byte
//! except missing typed envelopes/sequence numbers, which are
//! normalized. Non-native engines translate the request to
//! `/v1/chat/completions`, translate the non-stream response, and
//! translate the Chat SSE stream into typed Responses events with
//! monotonic `sequence_number`, preserving text, tool calls, reasoning
//! content, and upstream-reported usage. Known lossy edges are
//! recorded on [`responses_request_to_chat`].

use std::error::Error;

use axum::body::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::Value;

/// Stateful SSE normalizer for `/v1/responses` streams.
#[derive(Debug, Default)]
pub struct ResponsesSseNormalizer {
    next_sequence: u64,
    line_buffer: Vec<u8>,
    frame_lines: Vec<Vec<u8>>,
}

impl ResponsesSseNormalizer {
    /// Creates a normalizer whose first emitted event has
    /// `sequence_number: 0`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds raw transport bytes and returns normalized SSE bytes ready
    /// to forward.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.line_buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(position) = self.line_buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.line_buffer.drain(..=position).collect();
            self.process_line(line, &mut out);
        }
        out
    }

    /// Flushes any buffered partial line/frame at EOF.
    pub fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.line_buffer.is_empty() {
            let line = std::mem::take(&mut self.line_buffer);
            self.process_line(line, &mut out);
        }
        self.flush_frame(&mut out);
        out
    }

    fn process_line(&mut self, line: Vec<u8>, out: &mut Vec<u8>) {
        let trimmed = line
            .iter()
            .copied()
            .filter(|byte| !matches!(*byte, b'\r' | b'\n'))
            .collect::<Vec<u8>>();
        if trimmed.is_empty() {
            if self.frame_lines.is_empty() {
                out.extend_from_slice(&line);
            } else {
                self.flush_frame(out);
            }
            return;
        }
        self.frame_lines.push(line);
    }

    fn flush_frame(&mut self, out: &mut Vec<u8>) {
        if self.frame_lines.is_empty() {
            return;
        }
        let lines = std::mem::take(&mut self.frame_lines);
        let mut event_name: Option<String> = None;
        let mut data_parts: Vec<String> = Vec::new();
        for line in &lines {
            let text = String::from_utf8_lossy(line);
            let content = text.trim_end_matches(['\r', '\n']);
            if let Some(rest) = content.strip_prefix("event:") {
                event_name = Some(rest.trim().to_string());
            } else if let Some(rest) = content.strip_prefix("data:") {
                data_parts.push(rest.trim_start().to_string());
            }
        }
        if data_parts.is_empty() {
            for line in &lines {
                out.extend_from_slice(line);
            }
            out.push(b'\n');
            return;
        }
        let payload = data_parts.join("\n");
        let Ok(Value::Object(mut object)) = serde_json::from_str::<Value>(&payload) else {
            for line in &lines {
                out.extend_from_slice(line);
            }
            out.push(b'\n');
            return;
        };
        let Some(event_type) = object
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            for line in &lines {
                out.extend_from_slice(line);
            }
            out.push(b'\n');
            return;
        };
        let expected = self.next_sequence;
        let existing_sequence = object.get("sequence_number").and_then(Value::as_u64);
        let event_matches = event_name.as_deref() == Some(event_type.as_str());
        if event_matches && existing_sequence == Some(expected) {
            for line in &lines {
                out.extend_from_slice(line);
            }
            out.push(b'\n');
            self.next_sequence = self.next_sequence.saturating_add(1);
            return;
        }
        // Rewrite only the typed envelope/sequence fields.
        object.insert("sequence_number".to_string(), Value::from(expected));
        let value = Value::Object(object);
        let serialized = serde_json::to_string(&value).unwrap_or_default();
        out.extend_from_slice(b"event: ");
        out.extend_from_slice(event_type.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(b"data: ");
        out.extend_from_slice(serialized.as_bytes());
        out.extend_from_slice(b"\n\n");
        self.next_sequence = self.next_sequence.saturating_add(1);
    }
}

/// Wraps a raw `/v1/responses` byte stream with [`ResponsesSseNormalizer`].
pub(crate) fn normalize_responses_stream<S>(
    stream: S,
) -> impl Stream<Item = Result<Bytes, Box<dyn Error + Send + Sync>>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, Box<dyn Error + Send + Sync>>> + Send + 'static,
{
    struct State<S> {
        inner: std::pin::Pin<Box<S>>,
        normalizer: ResponsesSseNormalizer,
        done: bool,
    }
    let state = State {
        inner: Box::pin(stream),
        normalizer: ResponsesSseNormalizer::new(),
        done: false,
    };
    futures_util::stream::unfold(state, |mut state| async move {
        if state.done {
            return None;
        }
        loop {
            match state.inner.next().await {
                Some(Ok(bytes)) => {
                    let out = state.normalizer.push(&bytes);
                    if out.is_empty() {
                        continue;
                    }
                    return Some((Ok(Bytes::from(out)), state));
                }
                Some(Err(error)) => {
                    state.done = true;
                    return Some((Err(error), state));
                }
                None => {
                    state.done = true;
                    let out = state.normalizer.finish();
                    if out.is_empty() {
                        return None;
                    }
                    return Some((Ok(Bytes::from(out)), state));
                }
            }
        }
    })
}

mod translate;

pub use translate::{
    ResponsesStreamTranslator, chat_response_to_responses, responses_request_to_chat,
};
pub(crate) use translate::{
    apply_resolved_reasoning_to_chat_request, translate_chat_stream_to_responses,
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn valid_frames() -> String {
        [
            "event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_1\"}}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"sequence_number\":1,\"delta\":\"hi\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"sequence_number\":2,\"response\":{\"id\":\"resp_1\"}}\n\n",
        ]
        .concat()
    }

    #[test]
    fn valid_typed_frames_are_byte_exact() {
        let raw = valid_frames();
        let mut normalizer = ResponsesSseNormalizer::new();
        let mut out = normalizer.push(raw.as_bytes());
        out.extend(normalizer.finish());
        assert_eq!(String::from_utf8(out).expect("utf8"), raw);
    }

    #[test]
    fn missing_sequence_and_event_line_are_repaired() {
        let raw = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\"}}\n\n",
        );
        let mut normalizer = ResponsesSseNormalizer::new();
        let mut out = normalizer.push(raw.as_bytes());
        out.extend(normalizer.finish());
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("event: response.created\n"), "got {text}");
        assert!(text.contains("\"sequence_number\":0"), "got {text}");
        assert!(text.contains("event: response.completed\n"), "got {text}");
        assert!(text.contains("\"sequence_number\":1"), "got {text}");
    }

    #[test]
    fn duplicate_or_out_of_order_sequence_is_renumbered() {
        let raw = concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":5}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"sequence_number\":5}\n\n",
        );
        let mut normalizer = ResponsesSseNormalizer::new();
        let mut out = normalizer.push(raw.as_bytes());
        out.extend(normalizer.finish());
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("\"sequence_number\":0"), "got {text}");
        assert!(text.contains("\"sequence_number\":1"), "got {text}");
    }

    #[test]
    fn chunk_boundaries_and_non_json_frames_pass_through() {
        let raw = concat!(
            ": keepalive\n\n",
            "event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0}\n\n",
            "data: not-json\n\n",
        );
        let mut normalizer = ResponsesSseNormalizer::new();
        let mut out = Vec::new();
        for chunk in raw.as_bytes().chunks(7) {
            out.extend(normalizer.push(chunk));
        }
        out.extend(normalizer.finish());
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains(": keepalive\n\n"), "got {text}");
        assert!(text.contains("data: not-json\n\n"), "got {text}");
        assert!(
            text.contains(
                "event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0}\n\n"
            ),
            "got {text}"
        );
    }

    #[test]
    fn request_translation_maps_multimodal_schema_tools_and_lossy_fields() {
        let request = json!({
            "model": "m",
            "instructions": "sys",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "look"},
                    {"type": "input_image", "image_url": "https://example.invalid/a.png"}
                ]
            }],
            "max_output_tokens": 128,
            "temperature": 0.1,
            "top_p": 0.9,
            "parallel_tool_calls": false,
            "text": {"format": {
                "type": "json_schema",
                "name": "answer",
                "strict": true,
                "schema": {"type": "object"}
            }},
            "tools": [
                {"type": "function", "name": "f", "description": "d", "parameters": {"type": "object"}},
                {"type": "web_search"}
            ],
            "tool_choice": "required",
            "stream": true,
            "previous_response_id": "resp_old"
        });
        let chat = responses_request_to_chat(&request);
        assert_eq!(
            chat["messages"][0],
            json!({"role": "system", "content": "sys"})
        );
        assert_eq!(chat["messages"][1]["role"], "user");
        assert_eq!(chat["messages"][1]["content"][0]["type"], "text");
        assert_eq!(chat["messages"][1]["content"][1]["type"], "image_url");
        assert_eq!(
            chat["messages"][1]["content"][1]["image_url"]["url"],
            "https://example.invalid/a.png"
        );
        assert_eq!(chat["max_tokens"], 128);
        assert_eq!(chat["temperature"], 0.1);
        assert_eq!(chat["top_p"], 0.9);
        assert_eq!(chat["parallel_tool_calls"], false);
        assert_eq!(
            chat["response_format"],
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "answer",
                    "strict": true,
                    "schema": {"type": "object"}
                }
            })
        );
        assert_eq!(chat["tools"].as_array().expect("tools").len(), 1);
        assert_eq!(chat["tools"][0]["function"]["name"], "f");
        assert_eq!(chat["tool_choice"], "required");
        assert_eq!(chat["stream_options"]["include_usage"], true);
        assert!(chat.get("previous_response_id").is_none());
        assert!(chat.get("input").is_none());
    }

    #[test]
    fn stream_translator_reports_upstream_error_and_stops() {
        let mut translator = ResponsesStreamTranslator::new(Some("m"));
        let out = translator.push_chat_chunk(&json!({
            "id": "chatcmpl-e",
            "error": {"code": "rate_limit", "message": "slow down"}
        }));
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("event: response.created\n"), "{text}");
        assert!(text.contains("event: error\n"), "{text}");
        assert!(text.contains("\"sequence_number\":1"), "{text}");
        assert_eq!(
            translator.push_chat_chunk(&json!({"choices": []})),
            Vec::<u8>::new()
        );
        assert_eq!(translator.finish(), Vec::<u8>::new());
    }

    #[test]
    fn chat_response_translation_marks_length_incomplete_and_usage() {
        let chat = json!({
            "id": "chatcmpl-len",
            "created": 7,
            "model": "m",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "partial"},
                "finish_reason": "length"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 8, "total_tokens": 13}
        });
        let response = chat_response_to_responses(&chat, Some("fallback"));
        assert_eq!(response["id"], "resp_chatcmpl-len");
        assert_eq!(response["status"], "incomplete");
        assert_eq!(
            response["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert_eq!(response["usage"]["input_tokens"], 5);
        assert_eq!(response["usage"]["output_tokens"], 8);
        assert_eq!(response["usage"]["total_tokens"], 13);
        assert_eq!(response["output"][0]["content"][0]["text"], "partial");
    }
}
