//! `strixd.decision.v1` Decision modality contract for
//! `POST /v1/systemone` and `POST /v1/classify`.
//!
//! The request contract is validated at the gateway before dispatch;
//! the upstream JSON response is validated fail-closed against the
//! default contract and any declared `output_schema` /
//! `response_format` JSON Schema subset before success bytes are
//! returned. Upstream 4xx/5xx responses keep the normal verbatim error
//! passthrough. Engine routes documented to serve these paths are
//! gufo (`gufo serve decision` / `/v1/systemone`), Lemonade
//! (`/v1/systemone`, `/v1/classify`), and MBufo-style decision
//! backends.

use serde_json::{Map, Value};
use strixd_core::validation::validate_response_format;

use crate::preflight::{ErrorCode, PreflightFailure};

/// Decision endpoint identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecisionRoute {
    SystemOne,
    Classify,
}

/// Validated request contract retained for response validation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DecisionSpec {
    route: DecisionRoute,
    labels: Option<Vec<String>>,
    schemas: Vec<Value>,
}

/// Request validation errors use the stable gateway preflight taxonomy.
fn failure(
    code: ErrorCode,
    param: Option<&'static str>,
    message: impl Into<String>,
) -> PreflightFailure {
    PreflightFailure {
        code,
        param,
        message: message.into(),
    }
}

/// Validates a Decision request body and returns the response
/// expectations captured before dispatch.
pub(crate) fn validate_request(
    route: DecisionRoute,
    body: &Value,
) -> Result<DecisionSpec, PreflightFailure> {
    let Some(object) = body.as_object() else {
        return Err(failure(
            ErrorCode::InvalidRequest,
            None,
            "request body must be an object",
        ));
    };
    if object
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(|model| model.trim().is_empty())
    {
        return Err(failure(
            ErrorCode::InvalidRequest,
            Some("model"),
            "'model' must be a non-empty string",
        ));
    }
    validate_stream_flag(object)?;
    validate_input(object.get("input"))?;
    let labels = validate_labels(object.get("labels"), route == DecisionRoute::Classify)?;
    let mut schemas = Vec::new();
    if let Some(output_schema) = object.get("output_schema")
        && !output_schema.is_null()
    {
        validate_schema_value(output_schema, "output_schema")?;
        schemas.push(output_schema.clone());
    }
    if let Some(schema) = validate_decision_response_format(object)? {
        schemas.push(schema);
    }
    Ok(DecisionSpec {
        route,
        labels,
        schemas,
    })
}

fn validate_stream_flag(object: &Map<String, Value>) -> Result<(), PreflightFailure> {
    let Some(stream) = object.get("stream") else {
        return Ok(());
    };
    match stream {
        Value::Null | Value::Bool(false) => Ok(()),
        Value::Bool(true) => Err(failure(
            ErrorCode::UnsupportedParameter,
            Some("stream"),
            "'stream' must be false on decision endpoints",
        )),
        _ => Err(failure(
            ErrorCode::InvalidRequest,
            Some("stream"),
            "'stream' must be a boolean",
        )),
    }
}

fn validate_input(input: Option<&Value>) -> Result<(), PreflightFailure> {
    let Some(input) = input else {
        return Err(failure(
            ErrorCode::InvalidRequest,
            Some("input"),
            "'input' is required",
        ));
    };
    match input {
        Value::String(text) if !text.trim().is_empty() => Ok(()),
        Value::String(_) => Err(failure(
            ErrorCode::InvalidRequest,
            Some("input"),
            "'input' must be a non-empty string",
        )),
        Value::Array(items) if !items.is_empty() => {
            for item in items {
                validate_input_item(item)?;
            }
            Ok(())
        }
        _ => Err(failure(
            ErrorCode::InvalidRequest,
            Some("input"),
            "'input' must be a non-empty string, array of strings, or array of messages",
        )),
    }
}

fn validate_input_item(item: &Value) -> Result<(), PreflightFailure> {
    match item {
        Value::String(text) if !text.trim().is_empty() => Ok(()),
        Value::Object(message) => {
            let role = message.get("role").and_then(Value::as_str);
            if !matches!(
                role,
                Some("system" | "user" | "assistant" | "developer" | "tool")
            ) {
                return Err(failure(
                    ErrorCode::InvalidRequest,
                    Some("input"),
                    "message role must be system, user, assistant, developer, or tool",
                ));
            }
            let content_ok = message
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty());
            if !content_ok {
                return Err(failure(
                    ErrorCode::InvalidRequest,
                    Some("input"),
                    "message content must be a non-empty string",
                ));
            }
            Ok(())
        }
        _ => Err(failure(
            ErrorCode::InvalidRequest,
            Some("input"),
            "input array entries must be non-empty strings or messages with role/content",
        )),
    }
}

fn validate_labels(
    labels: Option<&Value>,
    required: bool,
) -> Result<Option<Vec<String>>, PreflightFailure> {
    let Some(labels) = labels else {
        if required {
            return Err(failure(
                ErrorCode::InvalidRequest,
                Some("labels"),
                "'labels' is required for /v1/classify and must be a non-empty array of strings",
            ));
        }
        return Ok(None);
    };
    if labels.is_null() && !required {
        return Ok(None);
    }
    let Some(items) = labels.as_array() else {
        return Err(failure(
            ErrorCode::InvalidRequest,
            Some("labels"),
            "'labels' must be a non-empty array of strings",
        ));
    };
    if items.is_empty() || items.len() > 256 {
        return Err(failure(
            ErrorCode::InvalidRequest,
            Some("labels"),
            "'labels' must contain 1 to 256 entries",
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(label) = item.as_str() else {
            return Err(failure(
                ErrorCode::InvalidRequest,
                Some("labels"),
                "each label must be a string",
            ));
        };
        if label.trim().is_empty() || label.len() > 256 || label.chars().any(char::is_control) {
            return Err(failure(
                ErrorCode::InvalidRequest,
                Some("labels"),
                "each label must be a non-empty string without control characters (at most 256 bytes)",
            ));
        }
        if out.iter().any(|existing| existing == label) {
            return Err(failure(
                ErrorCode::InvalidRequest,
                Some("labels"),
                "'labels' must not contain duplicates",
            ));
        }
        out.push(label.to_string());
    }
    Ok(Some(out))
}

fn validate_schema_value(schema: &Value, param: &'static str) -> Result<(), PreflightFailure> {
    if !schema.is_object() {
        return Err(failure(
            ErrorCode::InvalidResponseFormat,
            Some(param),
            format!("{param} must be a JSON Schema object"),
        ));
    }
    let wrapped = serde_json::json!({
        "type": "json_schema",
        "json_schema": {"name": "decision_output", "schema": schema}
    });
    validate_response_format(Some(&wrapped), false)
        .map_err(|error| failure(ErrorCode::InvalidResponseFormat, Some(param), error.0))?;
    validate_supported_schema_keywords(schema, param)
}

fn validate_supported_schema_keywords(
    schema: &Value,
    param: &'static str,
) -> Result<(), PreflightFailure> {
    match schema {
        Value::Bool(_) => Ok(()),
        Value::Object(map) => {
            for (key, value) in map {
                match key.as_str() {
                    "properties" => {
                        let Some(properties) = value.as_object() else {
                            return Err(failure(
                                ErrorCode::InvalidResponseFormat,
                                Some(param),
                                format!("{param}.properties must be an object"),
                            ));
                        };
                        for child in properties.values() {
                            validate_supported_schema_keywords(child, param)?;
                        }
                    }
                    "additionalProperties" | "items" => {
                        validate_supported_schema_keywords(value, param)?;
                    }
                    "anyOf" | "allOf" => {
                        let Some(items) = value.as_array() else {
                            return Err(failure(
                                ErrorCode::InvalidResponseFormat,
                                Some(param),
                                format!("{param}.{key} must be an array"),
                            ));
                        };
                        for child in items {
                            validate_supported_schema_keywords(child, param)?;
                        }
                    }
                    "type" | "required" | "enum" | "const" | "description" | "title"
                    | "default" | "examples" | "example" | "minItems" | "maxItems"
                    | "minLength" | "maxLength" | "minProperties" | "maxProperties" | "minimum"
                    | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf"
                    | "uniqueItems" | "nullable" => {}
                    other => {
                        return Err(failure(
                            ErrorCode::InvalidResponseFormat,
                            Some(param),
                            format!("{param} uses unsupported json_schema keyword: {other}"),
                        ));
                    }
                }
            }
            Ok(())
        }
        _ => Err(failure(
            ErrorCode::InvalidResponseFormat,
            Some(param),
            format!("{param} must be a JSON Schema object or boolean"),
        )),
    }
}

fn validate_decision_response_format(
    object: &Map<String, Value>,
) -> Result<Option<Value>, PreflightFailure> {
    let Some(format) = object.get("response_format") else {
        return Ok(None);
    };
    if format.is_null() {
        return Ok(None);
    }
    validate_response_format(Some(format), false).map_err(|error| {
        failure(
            ErrorCode::InvalidResponseFormat,
            Some("response_format"),
            error.0,
        )
    })?;
    match format.get("type").and_then(Value::as_str) {
        Some("json_object") => Ok(None),
        Some("json_schema") => {
            let schema = format
                .pointer("/json_schema/schema")
                .cloned()
                .ok_or_else(|| {
                    failure(
                        ErrorCode::InvalidResponseFormat,
                        Some("response_format"),
                        "json_schema.schema is required",
                    )
                })?;
            validate_supported_schema_keywords(&schema, "response_format")?;
            Ok(Some(schema))
        }
        _ => Err(failure(
            ErrorCode::InvalidResponseFormat,
            Some("response_format"),
            "response_format type must be json_object or json_schema on decision endpoints",
        )),
    }
}

/// Validates one upstream success response body against the captured
/// request contract and any declared output schemas.
pub(crate) fn validate_response_bytes(spec: &DecisionSpec, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("empty response body".to_string());
    }
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| "response body is not valid JSON".to_string())?;
    validate_response(spec, &value)
}

/// Validates one parsed Decision response value.
pub(crate) fn validate_response(spec: &DecisionSpec, value: &Value) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err("response must be a JSON object".to_string());
    };
    for schema in &spec.schemas {
        validate_instance(value, schema, "$")?;
    }
    if spec.schemas.is_empty() {
        match spec.route {
            DecisionRoute::Classify => validate_classify_base(object, spec.labels.as_deref())?,
            DecisionRoute::SystemOne => validate_systemone_base(object, spec.labels.as_deref())?,
        }
    } else {
        validate_label_references(object, spec.labels.as_deref())?;
    }
    Ok(())
}

fn ensure_label_member(
    labels: Option<&[String]>,
    candidate: &str,
    field: &str,
) -> Result<(), String> {
    if let Some(labels) = labels
        && !labels.iter().any(|label| label == candidate)
    {
        return Err(format!(
            "{field} is not one of the labels declared in the request"
        ));
    }
    Ok(())
}

fn validate_label_references(
    object: &Map<String, Value>,
    labels: Option<&[String]>,
) -> Result<(), String> {
    for field in ["label", "choice", "decision"] {
        if let Some(value) = object.get(field).and_then(Value::as_str) {
            ensure_label_member(labels, value, field)?;
        }
    }
    if let Some(scores) = object.get("scores").and_then(Value::as_object) {
        for key in scores.keys() {
            ensure_label_member(labels, key, "scores")?;
        }
    }
    Ok(())
}

fn validate_probability(value: &Value, field: &str) -> Result<(), String> {
    let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
        return Err(format!("{field} must be a finite number"));
    };
    if !(0.0..=1.0).contains(&number) {
        return Err(format!("{field} must be between 0 and 1"));
    }
    Ok(())
}

fn validate_finite_number(value: &Value, field: &str) -> Result<(), String> {
    if value.as_f64().is_some_and(f64::is_finite) {
        Ok(())
    } else {
        Err(format!("{field} must be a finite number"))
    }
}

fn validate_scores_map(
    scores: &Value,
    labels: Option<&[String]>,
    probability: bool,
) -> Result<(), String> {
    let Some(map) = scores.as_object().filter(|map| !map.is_empty()) else {
        return Err("scores must be a non-empty object".to_string());
    };
    for (label, value) in map {
        if label.trim().is_empty() {
            return Err("scores keys must be non-empty label strings".to_string());
        }
        ensure_label_member(labels, label, "scores")?;
        if probability {
            validate_probability(value, "scores value")?;
        } else {
            validate_finite_number(value, "scores value")?;
        }
    }
    Ok(())
}

fn validate_classify_base(
    object: &Map<String, Value>,
    labels: Option<&[String]>,
) -> Result<(), String> {
    let mut matched = false;
    if let Some(label_value) = object.get("label") {
        matched = true;
        let Some(label) = label_value
            .as_str()
            .filter(|label| !label.trim().is_empty())
        else {
            return Err("label must be a non-empty string".to_string());
        };
        ensure_label_member(labels, label, "label")?;
        if let Some(score) = object.get("score") {
            validate_probability(score, "score")?;
        }
    }
    if let Some(scores) = object.get("scores") {
        matched = true;
        validate_scores_map(scores, labels, true)?;
    }
    if matched {
        return Ok(());
    }
    if object.is_empty() {
        return Err("classify response must contain a classification result".to_string());
    }
    for (label, value) in object {
        if !value.is_number() {
            return Err(
                "classify response must contain label, scores, or a label-to-score map".to_string(),
            );
        }
        if label.trim().is_empty() {
            return Err("label keys must be non-empty strings".to_string());
        }
        ensure_label_member(labels, label, "classify map")?;
        validate_probability(value, "score map value")?;
    }
    Ok(())
}

fn validate_systemone_base(
    object: &Map<String, Value>,
    labels: Option<&[String]>,
) -> Result<(), String> {
    let mut found = false;
    for field in [
        "decision", "answer", "choice", "label", "score", "scores", "result", "output", "text",
    ] {
        let Some(value) = object.get(field) else {
            continue;
        };
        found = true;
        match field {
            "label" | "text" => {
                let Some(text) = value.as_str().filter(|text| !text.trim().is_empty()) else {
                    return Err(format!("{field} must be a non-empty string"));
                };
                if field == "label" {
                    ensure_label_member(labels, text, field)?;
                }
            }
            "score" => validate_finite_number(value, field)?,
            "scores" => validate_scores_map(value, labels, false)?,
            "decision" | "choice" => match value {
                Value::Null => return Err(format!("{field} must not be null")),
                Value::String(text) if !text.trim().is_empty() => {
                    ensure_label_member(labels, text, field)?;
                }
                Value::String(_) => return Err(format!("{field} must not be empty")),
                _ => {}
            },
            _ => {
                if value.is_null() {
                    return Err(format!("{field} must not be null"));
                }
            }
        }
    }
    if found {
        Ok(())
    } else {
        Err(
            "systemone response must contain decision, answer, choice, label, score, scores, result, output, or text"
                .to_string(),
        )
    }
}

fn validate_instance(instance: &Value, schema: &Value, path: &str) -> Result<(), String> {
    match schema {
        Value::Bool(true) => Ok(()),
        Value::Bool(false) => Err(format!("{path} is not allowed")),
        Value::Object(map) => validate_object_instance(instance, map, path),
        _ => Err(format!("{path}: invalid schema")),
    }
}

fn validate_object_instance(
    instance: &Value,
    schema: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    if let Some(expected) = schema.get("const")
        && instance != expected
    {
        return Err(format!("{path} does not match const"));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(instance)
    {
        return Err(format!("{path} is not an allowed enum value"));
    }
    if let Some(branches) = schema.get("allOf").and_then(Value::as_array) {
        for (index, branch) in branches.iter().enumerate() {
            validate_instance(instance, branch, &format!("{path}.allOf[{index}]"))?;
        }
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        let matched = branches
            .iter()
            .any(|branch| validate_instance(instance, branch, path).is_ok());
        if !matched {
            return Err(format!("{path} does not match any anyOf branch"));
        }
    }
    validate_type(instance, schema, path)?;
    validate_number_constraints(instance, schema, path)?;
    validate_string_constraints(instance, schema, path)?;
    validate_array_constraints(instance, schema, path)?;
    validate_object_constraints(instance, schema, path)?;
    Ok(())
}

fn validate_type(instance: &Value, schema: &Map<String, Value>, path: &str) -> Result<(), String> {
    let Some(expected) = schema.get("type") else {
        return Ok(());
    };
    let nullable = schema
        .get("nullable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if instance.is_null() && nullable {
        return Ok(());
    }
    let matches = match expected {
        Value::String(kind) => type_matches(instance, kind),
        Value::Array(kinds) => kinds.iter().any(|kind| {
            kind.as_str()
                .is_some_and(|kind| type_matches(instance, kind))
        }),
        _ => false,
    };
    if matches {
        Ok(())
    } else {
        Err(format!("{path} does not match the declared type"))
    }
}

fn type_matches(instance: &Value, kind: &str) -> bool {
    match kind {
        "null" => instance.is_null(),
        "boolean" => instance.is_boolean(),
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "number" => instance.is_number(),
        "integer" => instance
            .as_f64()
            .is_some_and(|value| value.is_finite() && value.fract() == 0.0),
        _ => false,
    }
}

fn number_bound(schema: &Map<String, Value>, key: &str) -> Option<f64> {
    schema
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn validate_number_constraints(
    instance: &Value,
    schema: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    let Some(number) = instance.as_f64() else {
        return Ok(());
    };
    if let Some(min) = number_bound(schema, "minimum")
        && number < min
    {
        return Err(format!("{path} is below minimum"));
    }
    if let Some(max) = number_bound(schema, "maximum")
        && number > max
    {
        return Err(format!("{path} exceeds maximum"));
    }
    if let Some(min) = number_bound(schema, "exclusiveMinimum")
        && number <= min
    {
        return Err(format!("{path} must exceed exclusiveMinimum"));
    }
    if let Some(max) = number_bound(schema, "exclusiveMaximum")
        && number >= max
    {
        return Err(format!("{path} must be below exclusiveMaximum"));
    }
    if let Some(step) = number_bound(schema, "multipleOf") {
        let quotient = number / step;
        if !quotient.is_finite() || (quotient - quotient.round()).abs() > 1e-9 {
            return Err(format!("{path} is not a multipleOf value"));
        }
    }
    Ok(())
}

fn count_as_f64(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}

fn validate_string_constraints(
    instance: &Value,
    schema: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    let Some(text) = instance.as_str() else {
        return Ok(());
    };
    let length = count_as_f64(text.chars().count());
    if let Some(min) = number_bound(schema, "minLength")
        && length < min
    {
        return Err(format!("{path} is shorter than minLength"));
    }
    if let Some(max) = number_bound(schema, "maxLength")
        && length > max
    {
        return Err(format!("{path} is longer than maxLength"));
    }
    Ok(())
}

fn validate_array_constraints(
    instance: &Value,
    schema: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    let Some(array) = instance.as_array() else {
        return Ok(());
    };
    let count = count_as_f64(array.len());
    if let Some(min) = number_bound(schema, "minItems")
        && count < min
    {
        return Err(format!("{path} has fewer items than minItems"));
    }
    if let Some(max) = number_bound(schema, "maxItems")
        && count > max
    {
        return Err(format!("{path} has more items than maxItems"));
    }
    if schema.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
        for left in 0..array.len() {
            for right in (left + 1)..array.len() {
                if array[left] == array[right] {
                    return Err(format!("{path} items must be unique"));
                }
            }
        }
    }
    if let Some(items) = schema.get("items") {
        for (index, item) in array.iter().enumerate() {
            validate_instance(item, items, &format!("{path}[{index}]"))?;
        }
    }
    Ok(())
}

fn validate_object_constraints(
    instance: &Value,
    schema: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    let Some(object) = instance.as_object() else {
        return Ok(());
    };
    let count = count_as_f64(object.len());
    if let Some(min) = number_bound(schema, "minProperties")
        && count < min
    {
        return Err(format!("{path} has fewer properties than minProperties"));
    }
    if let Some(max) = number_bound(schema, "maxProperties")
        && count > max
    {
        return Err(format!("{path} has more properties than maxProperties"));
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                return Err(format!("{path} is missing required property"));
            }
        }
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    if let Some(properties) = properties {
        for (key, subschema) in properties {
            if let Some(value) = object.get(key) {
                validate_instance(value, subschema, &format!("{path}.{key}"))?;
            }
        }
    }
    if let Some(additional) = schema.get("additionalProperties") {
        for (key, value) in object {
            if properties.is_some_and(|properties| properties.contains_key(key)) {
                continue;
            }
            match additional {
                Value::Bool(true) => {}
                Value::Bool(false) => {
                    return Err(format!("{path} has an unexpected property"));
                }
                schema => {
                    validate_instance(value, schema, &format!("{path}.*"))?;
                }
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
    fn classify_request_requires_labels_and_valid_input() {
        let valid = json!({
            "model": "decision-model",
            "input": "pay my bill",
            "labels": ["billing", "support"]
        });
        let spec = validate_request(DecisionRoute::Classify, &valid).expect("valid classify");
        assert_eq!(
            spec.labels,
            Some(vec!["billing".to_string(), "support".to_string()])
        );
        assert_eq!(spec.schemas.len(), 0);

        for (body, param) in [
            (json!({"model": "m", "input": "hi"}), "labels"),
            (json!({"model": "m", "input": "hi", "labels": []}), "labels"),
            (
                json!({"model": "m", "input": "hi", "labels": ["a", "a"]}),
                "labels",
            ),
            (json!({"model": "m", "input": ""}), "input"),
            (
                json!({"model": "m", "input": "hi", "labels": ["a"], "stream": true}),
                "stream",
            ),
        ] {
            let error = validate_request(DecisionRoute::Classify, &body).expect_err("invalid");
            assert_eq!(error.param, Some(param), "{body}");
        }
    }

    #[test]
    fn classifier_response_is_label_checked_and_schema_enforced() {
        let spec = validate_request(
            DecisionRoute::Classify,
            &json!({"model": "m", "input": "x", "labels": ["a", "b"]}),
        )
        .expect("spec");
        assert!(validate_response(&spec, &json!({"label": "a", "score": 0.8})).is_ok());
        assert!(validate_response(&spec, &json!({"scores": {"a": 0.8, "b": 0.2}})).is_ok());
        assert!(validate_response(&spec, &json!({"a": 0.8, "b": 0.2})).is_ok());
        assert!(validate_response(&spec, &json!({"label": "c", "score": 0.8})).is_err());
        assert!(validate_response(&spec, &json!({"scores": {"c": 0.8}})).is_err());
        assert!(validate_response(&spec, &json!({"label": "a", "score": 2.0})).is_err());
        assert!(validate_response(&spec, &json!({"unexpected": true})).is_err());

        let schema_spec = validate_request(
            DecisionRoute::SystemOne,
            &json!({
                "model": "m",
                "input": "x",
                "output_schema": {
                    "type": "object",
                    "properties": {"verdict": {"type": "string", "enum": ["safe", "unsafe"]}},
                    "required": ["verdict"],
                    "additionalProperties": false
                }
            }),
        )
        .expect("schema spec");
        assert!(validate_response(&schema_spec, &json!({"verdict": "safe"})).is_ok());
        assert!(validate_response(&schema_spec, &json!({"verdict": "maybe"})).is_err());
        assert!(validate_response(&schema_spec, &json!({"verdict": "safe", "x": 1})).is_err());
        assert!(validate_response(&schema_spec, &json!({"other": "safe"})).is_err());
    }

    #[test]
    fn unsupported_schema_keywords_fail_closed() {
        for schema in [
            json!({"type": "object", "patternProperties": {"^a": {"type": "string"}}}),
            json!({"$ref": "#/$defs/x"}),
            json!({"type": "string", "pattern": "^a+$"}),
            json!({"type": "string", "format": "email"}),
        ] {
            let body = json!({"model": "m", "input": "x", "output_schema": schema});
            let error = validate_request(DecisionRoute::SystemOne, &body).expect_err("invalid");
            assert_eq!(error.param, Some("output_schema"), "{schema}");
        }
        let error = validate_request(
            DecisionRoute::SystemOne,
            &json!({"model": "m", "input": "x", "response_format": {"type": "text"}}),
        )
        .expect_err("text response_format rejected");
        assert_eq!(error.param, Some("response_format"));
    }

    #[test]
    fn decision_schema_file_is_valid_strixd_decision_v1_contract() {
        let raw = include_str!("../../strixd-core/schemas/decision.schema.json");
        let schema: Value = serde_json::from_str(raw).expect("decision schema JSON");
        assert_eq!(schema["$id"], "strixd.decision.v1");
        let defs = schema["$defs"].as_object().expect("$defs");
        for name in [
            "DecisionRequest",
            "ClassifyRequest",
            "SystemOneRequest",
            "ClassifyResponse",
            "SystemOneResponse",
            "DecisionMessage",
        ] {
            assert!(defs.contains_key(name), "missing $defs.{name}");
        }
    }

    #[test]
    fn response_bytes_rejects_non_json_and_empty_bodies() {
        let spec = validate_request(
            DecisionRoute::SystemOne,
            &json!({"model": "m", "input": "x"}),
        )
        .expect("spec");
        assert!(validate_response_bytes(&spec, b"").is_err());
        assert!(validate_response_bytes(&spec, b"not json").is_err());
        assert!(validate_response_bytes(&spec, b"[]").is_err());
        assert!(validate_response_bytes(&spec, br#"{"decision":"ok"}"#).is_ok());
        assert!(validate_response_bytes(&spec, br"{}").is_err());
    }
}
