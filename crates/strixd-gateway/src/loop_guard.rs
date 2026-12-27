//! Opt-in consecutive repeated-history loop guard.
//!
//! Adapted from `MBufo` `src/cli/serve/chat_request.cpp`
//! (`CollapseConsecutiveRepeatedHistory` and signature helpers) at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026 gufo
//! contributors, MIT License). See `THIRD_PARTY_NOTICES.md`.
//!
//! When enabled (`STRIXD_LOOP_GUARD=1` or the state builder), consecutive
//! repeated assistant tool-call + tool-result units are collapsed before
//! dispatch. The default gateway path never parses or rewrites request
//! bodies: pass-through stays byte-exact. Client history is untouched;
//! only the upstream prompt receives the washed copy.

use serde_json::Value;

/// Environment switch enabling the loop guard.
pub const LOOP_GUARD_ENV: &str = "STRIXD_LOOP_GUARD";

/// Whether the loop guard is enabled in the process environment.
#[must_use]
pub fn loop_guard_enabled_from_env() -> bool {
    std::env::var(LOOP_GUARD_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    })
}

/// Result of one wash pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WashReport {
    /// Number of collapsed units removed.
    pub removed_units: usize,
    /// Number of raw messages removed.
    pub removed_messages: usize,
    /// Whether the body changed.
    pub changed: bool,
}

fn trim_end_ws(text: &str) -> &str {
    text.trim_end_matches([' ', '\t', '\r', '\n'])
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            let mut out = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&map[*key]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn field(signature: &mut String, value: &str) {
    signature.push_str(&value.len().to_string());
    signature.push(':');
    signature.push_str(value);
    signature.push('\u{1f}');
}

fn message_role(message: &Value) -> &str {
    message.get("role").and_then(Value::as_str).unwrap_or("")
}

fn message_content(message: &Value) -> (String, bool, bool) {
    // (text, collapsible, has_image)
    match message.get("content") {
        Some(Value::String(text)) => (text.clone(), true, false),
        Some(Value::Array(parts)) => {
            let mut text_parts = Vec::new();
            let mut has_image = false;
            let mut collapsible = true;
            for part in parts {
                if let Some(text) = part.as_str() {
                    text_parts.push(text.to_string());
                    continue;
                }
                let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                if kind.contains("image") || part.get("image_url").is_some() {
                    has_image = true;
                    collapsible = false;
                } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                    text_parts.push(text.to_string());
                } else {
                    collapsible = false;
                }
            }
            (text_parts.join("\n"), collapsible, has_image)
        }
        Some(Value::Null) | None => (String::new(), true, false),
        Some(_) => (String::new(), false, false),
    }
}

fn tool_call_signature(call: &Value) -> String {
    let function = call.get("function");
    let name = function
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .or_else(|| call.get("name").and_then(Value::as_str))
        .unwrap_or("");
    let arguments = function
        .and_then(|value| value.get("arguments"))
        .or_else(|| call.get("arguments"));
    let mut out = String::new();
    field(&mut out, name);
    match arguments {
        Some(Value::String(text)) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                let canonical = sort_arguments(&parsed);
                field(&mut out, &canonical);
            } else {
                field(&mut out, trim_end_ws(text));
            }
            field(&mut out, "s");
        }
        Some(value) => {
            let canonical = sort_arguments(value);
            field(&mut out, &canonical);
            field(&mut out, "r");
        }
        None => {
            field(&mut out, "");
            field(&mut out, "r");
        }
    }
    out
}

/// Canonicalizes an argument object: sorted keys and `description`
/// omitted (a harness label, not semantics).
fn sort_arguments(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map
                .keys()
                .filter(|key| key.as_str() != "description")
                .collect();
            keys.sort_unstable();
            let mut out = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&map[*key]));
            }
            out.push('}');
            out
        }
        other => canonical_json(other),
    }
}

fn message_signature(message: &Value, signature: &mut String) -> (bool, bool) {
    let role = message_role(message);
    let (content, content_ok, has_image) = message_content(message);
    field(signature, role);
    field(
        signature,
        message.get("name").and_then(Value::as_str).unwrap_or(""),
    );
    field(signature, trim_end_ws(&content));
    let thought = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .or_else(|| message.get("reasoning").and_then(Value::as_str))
        .unwrap_or("");
    field(signature, trim_end_ws(thought));
    let tool_calls: Vec<&Value> = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| calls.iter().collect())
        .unwrap_or_default();
    let mut sorted_calls: Vec<(String, String)> = tool_calls
        .iter()
        .map(|call| {
            let function = call.get("function");
            let name = function
                .and_then(|value| value.get("name"))
                .and_then(Value::as_str)
                .or_else(|| call.get("name").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            (name, tool_call_signature(call))
        })
        .collect();
    sorted_calls.sort_unstable_by(|left, right| left.1.cmp(&right.1));
    field(signature, &sorted_calls.len().to_string());
    for (_, call_signature) in &sorted_calls {
        signature.push_str(call_signature);
    }
    (content_ok, has_image)
}

struct Unit {
    begin: usize,
    end: usize,
    signature: String,
    collapsible: bool,
}

fn append_note(messages: &mut [Value], index: usize, removed: usize) {
    let note = format!(
        "\n[Repeated consecutively {removed} more time(s) in the original history; the duplicates were omitted by the server to break a repetition loop.]"
    );
    let Some(Value::Object(message)) = messages.get_mut(index) else {
        return;
    };
    match message.get_mut("content") {
        Some(Value::String(text)) => text.push_str(&note),
        Some(value @ Value::Null) => *value = Value::String(note),
        Some(_) => {}
        None => {
            message.insert("content".to_string(), Value::String(note));
        }
    }
}

fn appendable_last_message(messages: &[Value], unit: &Unit) -> bool {
    let Some(last) = messages.get(unit.end.saturating_sub(1)) else {
        return false;
    };
    matches!(
        last.get("content"),
        Some(Value::String(_) | Value::Null) | None
    )
}

/// Collapses consecutive repeated units in `messages` (the array value
/// of a Chat Completions body). Only consecutive exact repeats
/// including verbatim A-B-A-B cycles collapse; system/developer turns
/// and image-bearing units are never collapsed; a run reaching the end
/// of history keeps its last unit.
#[allow(clippy::too_many_lines)]
pub fn collapse_consecutive_repeated_history(messages: &mut Vec<Value>) -> WashReport {
    if messages.len() < 2 {
        return WashReport::default();
    }
    let mut units: Vec<Unit> = Vec::new();
    let mut begin = 0;
    while begin < messages.len() {
        let mut end = begin + 1;
        let role = message_role(&messages[begin]);
        let has_calls = messages[begin]
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty());
        if role == "assistant" && has_calls {
            while end < messages.len() && message_role(&messages[end]) == "tool" {
                end += 1;
            }
        }
        let mut collapsible = role != "system" && role != "developer";
        let mut signature = String::new();
        for message in &messages[begin..end] {
            let (content_ok, has_image) = message_signature(message, &mut signature);
            if !content_ok || has_image {
                collapsible = false;
            }
        }
        if collapsible {
            let unit = Unit {
                begin,
                end,
                signature,
                collapsible,
            };
            collapsible = appendable_last_message(messages, &unit);
            units.push(Unit {
                begin,
                end,
                signature: unit.signature,
                collapsible,
            });
        } else {
            units.push(Unit {
                begin,
                end,
                signature,
                collapsible,
            });
        }
        begin = end;
    }
    let mut keep = vec![true; units.len()];
    let mut removed_units = 0_usize;
    let mut removed_messages = 0_usize;
    let mut begin = 0_usize;
    while begin < units.len() {
        if !units[begin].collapsible {
            begin += 1;
            continue;
        }
        // Period 1: the same unit back to back.
        let mut end = begin + 1;
        while end < units.len()
            && units[end].collapsible
            && units[end].signature == units[begin].signature
        {
            end += 1;
        }
        if end - begin >= 2 {
            let at_end = end == units.len();
            let removed = if at_end {
                end - begin - 2
            } else {
                end - begin - 1
            };
            if removed > 0 {
                for unit_index in (begin + 1)..end {
                    if at_end && unit_index == end - 1 {
                        continue;
                    }
                    if keep[unit_index] {
                        keep[unit_index] = false;
                        removed_units += 1;
                        removed_messages += units[unit_index].end - units[unit_index].begin;
                    }
                }
                let last_message = units[begin].end.saturating_sub(1);
                append_note(messages, last_message, removed);
            }
            begin = end;
            continue;
        }
        // Period 2: two distinct units alternating verbatim (A B A B ...).
        if begin + 3 < units.len()
            && units[begin + 1].collapsible
            && units[begin + 2].collapsible
            && units[begin + 3].collapsible
            && units[begin].signature != units[begin + 1].signature
            && units[begin + 2].signature == units[begin].signature
            && units[begin + 3].signature == units[begin + 1].signature
        {
            let mut cycle_end = begin + 4;
            while cycle_end + 1 < units.len()
                && units[cycle_end].collapsible
                && units[cycle_end + 1].collapsible
                && units[cycle_end].signature == units[begin].signature
                && units[cycle_end + 1].signature == units[begin + 1].signature
            {
                cycle_end += 2;
            }
            let partial = cycle_end < units.len()
                && units[cycle_end].collapsible
                && units[cycle_end].signature == units[begin].signature;
            let segment_end = cycle_end + usize::from(partial);
            let at_end = segment_end == units.len();
            let cycles = (segment_end - begin) / 2;
            let keep_from = if at_end && cycles >= 2 {
                segment_end - if partial { 1 } else { 2 }
            } else if partial {
                segment_end - 1
            } else {
                segment_end
            };
            let removed_cycles = cycles - 1 - usize::from(at_end && cycles >= 2);
            if removed_cycles > 0 {
                for unit_index in (begin + 2)..keep_from {
                    if keep[unit_index] {
                        keep[unit_index] = false;
                        removed_units += 1;
                        removed_messages += units[unit_index].end - units[unit_index].begin;
                    }
                }
                let last_message = units[begin + 1].end.saturating_sub(1);
                append_note(messages, last_message, removed_cycles);
            }
            begin = segment_end;
            continue;
        }
        begin += 1;
    }
    if removed_units == 0 {
        return WashReport::default();
    }
    let mut kept = Vec::with_capacity(messages.len().saturating_sub(removed_messages));
    for (unit_index, unit) in units.iter().enumerate() {
        if !keep[unit_index] {
            continue;
        }
        for message in &messages[unit.begin..unit.end] {
            kept.push(message.clone());
        }
    }
    *messages = kept;
    WashReport {
        removed_units,
        removed_messages,
        changed: true,
    }
}

/// Applies the loop guard to a parsed Chat Completions body.
pub fn wash_chat_body(body: &mut Value) -> WashReport {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return WashReport::default();
    };
    collapse_consecutive_repeated_history(messages)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn assistant_call(name: &str, args: &str, id: &str) -> Value {
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": args}
            }]
        })
    }

    fn tool_result(content: &str) -> Value {
        json!({"role": "tool", "tool_call_id": "ignored", "content": content})
    }

    #[test]
    fn repeated_back_to_back_units_collapse_with_note() {
        let mut body = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "go"},
                assistant_call("bash", r#"{"command":"ls"}"#, "call_1"),
                tool_result("a"),
                assistant_call("bash", r#"{"command":"ls"}"#, "call_2"),
                tool_result("a"),
                assistant_call("bash", r#"{"command":"ls"}"#, "call_3"),
                tool_result("a"),
            ]
        });
        let report = wash_chat_body(&mut body);
        assert!(report.changed);
        assert_eq!(report.removed_units, 1);
        let messages = body["messages"].as_array().expect("messages");
        // A run reaching the end keeps its first and last unit (first
        // carries the omission note); MBufo semantics.
        assert_eq!(messages.len(), 5, "messages: {messages:?}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[2]["role"], "tool");
        assert!(
            messages[2]["content"]
                .as_str()
                .expect("note content")
                .contains("Repeated consecutively 1 more time(s)")
        );
        assert_eq!(messages[3]["role"], "assistant");
        assert_eq!(messages[4]["role"], "tool");
    }

    #[test]
    fn signature_ignores_call_ids_argument_key_order_and_description() {
        let mut body = json!({
            "messages": [
                assistant_call(
                    "bash",
                    r#"{"command":"ls","description":"one"}"#,
                    "call_a"
                ),
                tool_result("out"),
                assistant_call(
                    "bash",
                    r#"{"description":"two","command":"ls"}"#,
                    "call_b"
                ),
                tool_result("out"),
                {"role": "user", "content": "tail"},
            ]
        });
        let report = wash_chat_body(&mut body);
        assert_eq!(report.removed_units, 1);
        assert_eq!(body["messages"].as_array().expect("messages").len(), 3);
    }

    #[test]
    fn alternating_two_cycle_collapses_and_keeps_tail() {
        let mut body = json!({
            "messages": [
                {"role": "user", "content": "start"},
                assistant_call("a", "{}", "1"), tool_result("A"),
                assistant_call("b", "{}", "2"), tool_result("B"),
                assistant_call("a", "{}", "3"), tool_result("A"),
                assistant_call("b", "{}", "4"), tool_result("B"),
                assistant_call("a", "{}", "5"), tool_result("A"),
                assistant_call("b", "{}", "6"), tool_result("B"),
                assistant_call("a", "{}", "7"), tool_result("A"),
            ]
        });
        let report = wash_chat_body(&mut body);
        assert!(report.changed);
        let messages = body["messages"].as_array().expect("messages");
        assert!(
            messages.len() < 15,
            "alternating cycles must collapse: {messages:?}"
        );
        assert!(
            messages.iter().any(|message| message["content"]
                .as_str()
                .is_some_and(|text| text.contains("Repeated consecutively"))),
            "omission note appended: {messages:?}"
        );
    }

    #[test]
    fn system_developer_and_image_units_never_collapse() {
        let mut body = json!({
            "messages": [
                {"role": "system", "content": "same"},
                {"role": "system", "content": "same"},
                {"role": "developer", "content": "same"},
                {"role": "developer", "content": "same"},
                {"role": "user", "content": [{"type":"text","text":"look"},{"type":"image_url","image_url":{"url":"data:x"}}]},
                {"role": "user", "content": [{"type":"text","text":"look"},{"type":"image_url","image_url":{"url":"data:x"}}]},
            ]
        });
        let report = wash_chat_body(&mut body);
        assert!(!report.changed);
        assert_eq!(body["messages"].as_array().expect("messages").len(), 6);
    }

    #[test]
    fn non_consecutive_repeats_are_preserved() {
        let mut body = json!({
            "messages": [
                assistant_call("a", "{}", "1"), tool_result("A"),
                {"role": "user", "content": "break"},
                assistant_call("a", "{}", "2"), tool_result("A"),
            ]
        });
        let report = wash_chat_body(&mut body);
        assert!(!report.changed);
        assert_eq!(body["messages"].as_array().expect("messages").len(), 5);
    }

    #[test]
    fn trailing_whitespace_is_ignored_but_content_changes_are_not() {
        let mut body = json!({
            "messages": [
                assistant_call("a", "{}", "1"), {"role":"tool","content":"same   "},
                assistant_call("a", "{}", "2"), {"role":"tool","content":"same"},
                assistant_call("a", "{}", "3"), {"role":"tool","content":"different"},
                assistant_call("a", "{}", "4"), {"role":"tool","content":"different"},
            ]
        });
        let report = wash_chat_body(&mut body);
        assert!(report.changed);
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(
            messages.len(),
            6,
            "only the trailing-whitespace pair collapses: {messages:?}"
        );
    }

    #[test]
    fn no_messages_is_noop() {
        let mut body = json!({"model": "m"});
        assert!(!wash_chat_body(&mut body).changed);
    }
}
