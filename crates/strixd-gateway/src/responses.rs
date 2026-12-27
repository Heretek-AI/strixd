//! Responses API typed SSE normalization: ensures every JSON event that
//! carries a `type` is emitted as a typed `event:` frame with a
//! monotonic `sequence_number` starting at 0.
//!
//! Adapted from the typed Responses stream contract in `MBufo`
//! `src/cli/serve/chat_responses.hpp` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026 gufo
//! contributors, MIT License). See `THIRD_PARTY_NOTICES.md`.
//!
//! Valid upstream frames are passed through byte-for-byte; only frames
//! missing a typed event line or carrying a missing/non-monotonic
//! `sequence_number` are rewritten. Non-JSON SSE frames and comments
//! pass through unchanged.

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

#[cfg(test)]
mod tests {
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
}
