//! Request-contract validation primitives: stop-sequence limits and the
//! bounded `response_format` / Responses `text.format` envelope contract.
//!
//! Adapted from `MBufo` `src/cli/serve/stop_sequences.hpp` and
//! `src/cli/serve/response_format.hpp` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026 gufo
//! contributors, MIT License). See `THIRD_PARTY_NOTICES.md`.
//!
//! This is a bounded envelope/keyword preflight validator only — it does
//! not compile JSON Schema into a token mask and does not port `MBufo`'s
//! C++ constraint engine. It is opt-in at the gateway; default request
//! pass-through is byte-exact.

use std::collections::HashSet;

use serde_json::Value;

/// Maximum stop sequences accepted on Anthropic `/v1/messages`.
pub const MAX_STOP_SEQUENCES_ANTHROPIC: usize = 64;
/// Maximum stop sequences accepted on `OpenAI` endpoints.
pub const MAX_STOP_SEQUENCES_OPENAI: usize = 4;
/// Maximum UTF-8 bytes per stop sequence.
pub const MAX_STOP_SEQUENCE_BYTES: usize = 4096;
/// Maximum total UTF-8 bytes of all stop sequences.
pub const MAX_STOP_TOTAL_BYTES: usize = 16_384;
/// Maximum serialized bytes of a `response_format` schema.
pub const MAX_RESPONSE_FORMAT_BYTES: usize = 64 * 1024;
/// Maximum schema container nesting depth.
pub const MAX_SCHEMA_DEPTH: usize = 32;

/// Wire dialect for stop-sequence parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopSequenceFormat {
    /// `OpenAI` Chat Completions `stop`: `null`, string, or array.
    OpenAi,
    /// Anthropic Messages `stop_sequences`: array of strings.
    Anthropic,
}

/// Validation failure with a client-safe message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ValidationError(pub String);

impl ValidationError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Validates and parses stop sequences mirroring `MBufo`'s limits.
pub fn parse_stop_sequences(
    value: Option<&Value>,
    format: StopSequenceFormat,
) -> Result<Vec<String>, ValidationError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let max_count = match format {
        StopSequenceFormat::OpenAi => MAX_STOP_SEQUENCES_OPENAI,
        StopSequenceFormat::Anthropic => MAX_STOP_SEQUENCES_ANTHROPIC,
    };
    let mut sequences = Vec::new();
    match value {
        Value::Null if format == StopSequenceFormat::OpenAi => return Ok(Vec::new()),
        Value::String(text) if format == StopSequenceFormat::OpenAi => {
            sequences.push(text.clone());
        }
        Value::Array(items) => {
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(ValidationError::new("stop sequences must be strings"));
                };
                sequences.push(text.to_string());
            }
        }
        _ => {
            return Err(ValidationError::new(match format {
                StopSequenceFormat::OpenAi => {
                    "'stop' must be null, a string, or an array of strings"
                }
                StopSequenceFormat::Anthropic => "'stop_sequences' must be an array of strings",
            }));
        }
    }
    validate_stop_sequences(&sequences, max_count)?;
    Ok(sequences)
}

/// Validates stop-sequence count and byte limits.
pub fn validate_stop_sequences(
    sequences: &[String],
    max_count: usize,
) -> Result<(), ValidationError> {
    if sequences.len() > max_count {
        return Err(ValidationError::new(format!(
            "too many stop sequences (maximum {max_count})"
        )));
    }
    let mut total = 0_usize;
    for sequence in sequences {
        let len = sequence.len();
        if len == 0 || len > MAX_STOP_SEQUENCE_BYTES {
            return Err(ValidationError::new(format!(
                "stop sequences must contain 1 to {MAX_STOP_SEQUENCE_BYTES} UTF-8 bytes"
            )));
        }
        total += len;
        if total > MAX_STOP_TOTAL_BYTES {
            return Err(ValidationError::new(
                "stop sequences exceed the total byte limit",
            ));
        }
    }
    Ok(())
}

fn schema_keyword_allowed(keyword: &str) -> bool {
    matches!(
        keyword,
        "type"
            | "properties"
            | "required"
            | "additionalProperties"
            | "items"
            | "enum"
            | "const"
            | "description"
            | "title"
            | "default"
            | "examples"
            | "example"
            | "minItems"
            | "maxItems"
            | "minLength"
            | "maxLength"
            | "minProperties"
            | "maxProperties"
            | "pattern"
            | "format"
            | "minimum"
            | "maximum"
            | "exclusiveMinimum"
            | "exclusiveMaximum"
            | "multipleOf"
            | "anyOf"
            | "allOf"
            | "uniqueItems"
            | "$ref"
            | "$defs"
            | "definitions"
            | "$schema"
            | "nullable"
    )
}

fn json_number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

#[allow(clippy::too_many_lines)]
fn validate_schema(schema: &Value, depth: usize) -> Result<(), ValidationError> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(ValidationError::new(
            "json_schema.schema exceeds maximum nesting depth",
        ));
    }
    let Some(object) = schema.as_object() else {
        if schema.is_boolean() {
            return Ok(());
        }
        return Err(ValidationError::new(
            "json_schema.schema must be an object or boolean",
        ));
    };
    for (key, value) in object {
        if !schema_keyword_allowed(key) {
            return Err(ValidationError::new(format!(
                "unsupported json_schema keyword: {key}"
            )));
        }
        match key.as_str() {
            "$ref" => {
                let Some(reference) = value.as_str() else {
                    return Err(ValidationError::new("'$ref' must be a string"));
                };
                if !reference.starts_with('#') {
                    return Err(ValidationError::new(
                        "external '$ref' is not supported; use local '#' references",
                    ));
                }
            }
            "type" => {
                let valid_string = |text: &str| {
                    matches!(
                        text,
                        "null" | "boolean" | "object" | "array" | "number" | "integer" | "string"
                    )
                };
                let valid = value.as_str().is_some_and(valid_string)
                    || value.as_array().is_some_and(|types| {
                        !types.is_empty()
                            && types
                                .iter()
                                .all(|entry| entry.as_str().is_some_and(valid_string))
                    });
                if !valid {
                    return Err(ValidationError::new("invalid json_schema type"));
                }
            }
            "properties" | "$defs" | "definitions" => {
                let Some(map) = value.as_object() else {
                    return Err(ValidationError::new(format!(
                        "json_schema.{key} must be an object"
                    )));
                };
                for child in map.values() {
                    validate_schema(child, depth + 1)?;
                }
            }
            "required" => {
                let Some(items) = value.as_array() else {
                    return Err(ValidationError::new(
                        "json_schema.required must be an array of strings",
                    ));
                };
                let mut seen = HashSet::new();
                for item in items {
                    let Some(name) = item.as_str() else {
                        return Err(ValidationError::new(
                            "json_schema.required must be an array of strings",
                        ));
                    };
                    if !seen.insert(name) {
                        return Err(ValidationError::new(
                            "json_schema.required must not repeat names",
                        ));
                    }
                }
            }
            "additionalProperties" | "items" => {
                validate_schema(value, depth + 1)?;
            }
            "anyOf" | "allOf" => {
                let Some(items) = value.as_array() else {
                    return Err(ValidationError::new(format!(
                        "json_schema.{key} must be an array"
                    )));
                };
                if items.is_empty() {
                    return Err(ValidationError::new(format!(
                        "json_schema.{key} must not be empty"
                    )));
                }
                for child in items {
                    validate_schema(child, depth + 1)?;
                }
            }
            "pattern" | "format" | "description" | "title" => {
                if !value.is_string() {
                    return Err(ValidationError::new(format!(
                        "json_schema.{key} must be a string"
                    )));
                }
            }
            "multipleOf" => {
                let Some(number) = json_number(value) else {
                    return Err(ValidationError::new(
                        "json_schema.multipleOf must be a number",
                    ));
                };
                if number <= 0.0 {
                    return Err(ValidationError::new(
                        "json_schema.multipleOf must be greater than 0",
                    ));
                }
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "minItems"
            | "maxItems" | "minLength" | "maxLength" | "minProperties" | "maxProperties" => {
                if json_number(value).is_none() {
                    return Err(ValidationError::new(format!(
                        "json_schema.{key} must be a finite number"
                    )));
                }
            }
            "uniqueItems" | "nullable" => {
                if !value.is_boolean() {
                    return Err(ValidationError::new(format!(
                        "json_schema.{key} must be a boolean"
                    )));
                }
            }
            "enum" if !value.is_array() => {
                return Err(ValidationError::new("json_schema.enum must be an array"));
            }
            _ => {}
        }
    }
    // Bounded empty-interval checks (no DFA compilation here).
    let minimum = object.get("minimum").and_then(json_number);
    let maximum = object.get("maximum").and_then(json_number);
    if let (Some(min), Some(max)) = (minimum, maximum)
        && min > max
    {
        return Err(ValidationError::new(
            "json_schema minimum exceeds maximum (empty interval)",
        ));
    }
    for (min_key, max_key) in [
        ("minLength", "maxLength"),
        ("minItems", "maxItems"),
        ("minProperties", "maxProperties"),
    ] {
        if let (Some(min), Some(max)) = (
            object.get(min_key).and_then(json_number),
            object.get(max_key).and_then(json_number),
        ) && min > max
        {
            return Err(ValidationError::new(format!(
                "json_schema {min_key} exceeds {max_key} (empty interval)"
            )));
        }
    }
    Ok(())
}

fn validate_chat_response_format(format: &Value) -> Result<(), ValidationError> {
    let Some(object) = format.as_object() else {
        return Err(ValidationError::new("'response_format' must be an object"));
    };
    let kind = object.get("type").and_then(Value::as_str);
    if matches!(kind, Some("text" | "json_object")) {
        if object.len() != 1 {
            return Err(ValidationError::new("unexpected response_format member"));
        }
        return Ok(());
    }
    if kind != Some("json_schema") || object.len() != 2 {
        return Err(ValidationError::new(
            "response_format type must be text, json_object or json_schema",
        ));
    }
    let Some(specification) = object.get("json_schema").and_then(Value::as_object) else {
        return Err(ValidationError::new("'json_schema' must be an object"));
    };
    for key in specification.keys() {
        if !matches!(key.as_str(), "name" | "description" | "schema" | "strict") {
            return Err(ValidationError::new("unexpected json_schema member"));
        }
    }
    let name = specification
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let valid_name = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if !valid_name {
        return Err(ValidationError::new(
            "json_schema.name must contain 1–64 letters, digits, '_' or '-'",
        ));
    }
    if let Some(description) = specification.get("description")
        && !(description.is_string() && description.as_str().is_some_and(|text| text.len() <= 8192))
    {
        return Err(ValidationError::new(
            "json_schema.description must be a string of at most 8192 bytes",
        ));
    }
    if let Some(strict) = specification.get("strict")
        && !(strict.is_null() || strict.is_boolean())
    {
        return Err(ValidationError::new(
            "json_schema.strict must be a boolean or null",
        ));
    }
    let Some(schema) = specification.get("schema") else {
        return Err(ValidationError::new("json_schema.schema is required"));
    };
    let bytes = serde_json::to_vec(format)
        .map_err(|_| ValidationError::new("json_schema is not serializable"))?
        .len();
    if bytes > MAX_RESPONSE_FORMAT_BYTES {
        return Err(ValidationError::new(format!(
            "response_format exceeds {MAX_RESPONSE_FORMAT_BYTES} bytes"
        )));
    }
    validate_schema(schema, 0)
}

/// Validates Chat Completions `response_format`; when `responses` is
/// true, also accepts the Responses `{type:"json_schema", name, ...}`
/// flattened shape (normalized then validated with the same rules).
pub fn validate_response_format(
    format: Option<&Value>,
    responses: bool,
) -> Result<(), ValidationError> {
    let Some(format) = format else {
        return Ok(());
    };
    if format.is_null() {
        return Ok(());
    }
    if responses
        && format.get("type").and_then(Value::as_str) == Some("json_schema")
        && format.get("json_schema").is_none()
    {
        let Some(object) = format.as_object() else {
            return Err(ValidationError::new("'response_format' must be an object"));
        };
        let mut specification = serde_json::Map::new();
        for (key, value) in object {
            if key != "type" {
                specification.insert(key.clone(), value.clone());
            }
        }
        let normalized = serde_json::json!({
            "type": "json_schema",
            "json_schema": Value::Object(specification),
        });
        return validate_chat_response_format(&normalized);
    }
    validate_chat_response_format(format)
}

/// Validates Responses API `text` member (`text.format` and the
/// ignored `text.verbosity`).
pub fn validate_responses_text(body: &Value) -> Result<(), ValidationError> {
    let Some(text) = body.get("text") else {
        return Ok(());
    };
    if text.is_null() {
        return Ok(());
    }
    let Some(object) = text.as_object() else {
        return Err(ValidationError::new("'text' must be an object"));
    };
    for (key, value) in object {
        match key.as_str() {
            "verbosity" => {}
            "format" => validate_response_format(Some(value), true)?,
            other => {
                return Err(ValidationError::new(format!(
                    "unsupported text member: {other}"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stop_sequence_limits_match_mbufo() {
        let limits = json!(["a", "b", "c", "d"]);
        assert!(parse_stop_sequences(Some(&limits), StopSequenceFormat::OpenAi).is_ok());
        let too_many = json!(["a", "b", "c", "d", "e"]);
        assert!(parse_stop_sequences(Some(&too_many), StopSequenceFormat::OpenAi).is_err());
        let anthropic = Value::Array((0..64).map(|i| json!(i.to_string())).collect());
        assert!(parse_stop_sequences(Some(&anthropic), StopSequenceFormat::Anthropic).is_ok());
        let too_many = Value::Array((0..65).map(|i| json!(i.to_string())).collect());
        assert!(parse_stop_sequences(Some(&too_many), StopSequenceFormat::Anthropic).is_err());
        assert!(
            parse_stop_sequences(Some(&json!("")), StopSequenceFormat::OpenAi).is_err(),
            "empty stop sequence rejected"
        );
        assert!(parse_stop_sequences(Some(&json!(null)), StopSequenceFormat::OpenAi).is_ok());
        assert!(parse_stop_sequences(Some(&json!(null)), StopSequenceFormat::Anthropic).is_err());
        let big = "x".repeat(MAX_STOP_SEQUENCE_BYTES + 1);
        assert!(parse_stop_sequences(Some(&json!(big)), StopSequenceFormat::OpenAi).is_err());
    }

    #[test]
    fn response_format_envelope_rules_match_mbufo() {
        assert!(validate_response_format(Some(&json!({"type": "text"})), false).is_ok());
        assert!(validate_response_format(Some(&json!({"type": "json_object"})), false).is_ok());
        assert!(
            validate_response_format(Some(&json!({"type": "text", "extra": 1})), false).is_err()
        );

        let valid = json!({
            "type": "json_schema",
            "json_schema": {
                "name": "answer_1",
                "description": "d",
                "strict": true,
                "schema": {"type": "object", "properties": {"a": {"type": "integer"}}, "required": ["a"], "additionalProperties": false}
            }
        });
        assert!(validate_response_format(Some(&valid), false).is_ok());
        assert!(validate_response_format(Some(&valid), true).is_ok());

        let bad_name = json!({
            "type": "json_schema",
            "json_schema": {"name": "bad name", "schema": {"type": "object"}}
        });
        assert!(validate_response_format(Some(&bad_name), false).is_err());

        let extra_member = json!({
            "type": "json_schema",
            "json_schema": {"name": "ok", "schema": {"type": "object"}, "extra": 1}
        });
        assert!(validate_response_format(Some(&extra_member), false).is_err());

        let responses_flat = json!({
            "type": "json_schema",
            "name": "answer_1",
            "strict": false,
            "schema": {"type": "object", "additionalProperties": {"type": "string"}}
        });
        assert!(validate_response_format(Some(&responses_flat), true).is_ok());
    }

    #[test]
    fn response_format_rejects_pathological_or_unsupported_schemas() {
        let unsupported = json!({
            "type": "json_schema",
            "json_schema": {"name": "x", "schema": {"type": "object", "patternProperties": {"^a": {"type": "string"}}}}
        });
        assert!(validate_response_format(Some(&unsupported), false).is_err());

        let empty_interval = json!({
            "type": "json_schema",
            "json_schema": {"name": "x", "schema": {"type": "number", "minimum": 2, "maximum": 1}}
        });
        assert!(validate_response_format(Some(&empty_interval), false).is_err());

        let multiple_of_zero = json!({
            "type": "json_schema",
            "json_schema": {"name": "x", "schema": {"type": "number", "multipleOf": 0}}
        });
        assert!(validate_response_format(Some(&multiple_of_zero), false).is_err());

        let external_ref = json!({
            "type": "json_schema",
            "json_schema": {"name": "x", "schema": {"$ref": "https://example.invalid/schema.json"}}
        });
        assert!(validate_response_format(Some(&external_ref), false).is_err());

        let deep = {
            let mut schema = json!({"type": "object"});
            for _ in 0..(MAX_SCHEMA_DEPTH + 2) {
                schema = json!({"type": "object", "properties": {"next": schema}});
            }
            json!({"type": "json_schema", "json_schema": {"name": "x", "schema": schema}})
        };
        assert!(validate_response_format(Some(&deep), false).is_err());
    }

    #[test]
    fn responses_text_format_rules() {
        assert!(validate_responses_text(&json!({"text": {"format": {"type": "text"}}})).is_ok());
        assert!(
            validate_responses_text(
                &json!({"text": {"verbosity": "low", "format": {"type": "json_object"}}})
            )
            .is_ok()
        );
        assert!(validate_responses_text(&json!({"text": {"bogus": true}})).is_err());
        assert!(validate_responses_text(&json!({"text": "bad"})).is_err());
    }
}
