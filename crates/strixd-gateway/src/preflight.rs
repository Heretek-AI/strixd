//! Opt-in gateway request preflight layer and stable per-endpoint
//! error-code/status taxonomy.
//!
//! Adapted from `MBufo`'s one shared compatibility validator
//! (`src/cli/serve/http_server.cpp`, `chat_request.cpp`,
//! `response_format.hpp`, `sampling_request.hpp`) at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026 gufo
//! contributors, MIT License). See `THIRD_PARTY_NOTICES.md`.
//!
//! Default gateway behavior is byte-exact pass-through: this layer only
//! runs when enabled via `STRIXD_PREFLIGHT=1` (or a state builder), so
//! existing clients and upstream-specific fields keep working unchanged.
//! Reasoning resolution itself is always applied on the translated
//! Anthropic path and on mapped model families (see `reasoning` docs).

use axum::http::StatusCode;
use serde_json::Value;
use strixd_core::reasoning::{
    ReasoningApplied, ReasoningCapability, ReasoningError, ReasoningOptions, ThinkingSupport,
    parse_anthropic_reasoning, parse_chat_reasoning, parse_responses_reasoning,
    resolve_effective_reasoning,
};
use strixd_core::sampling::{SamplingConfig, SamplingOverrides};
use strixd_core::validation::{
    StopSequenceFormat, parse_stop_sequences, validate_response_format, validate_responses_text,
};

/// Environment switch enabling strict preflight validation.
pub const PREFLIGHT_ENV: &str = "STRIXD_PREFLIGHT";

/// Response header echoing what effective reasoning was applied.
pub const REASONING_APPLIED_HEADER: &str = "x-strixd-reasoning-applied";

/// Inserts the applied-reasoning echo header into a response.
pub fn attach_reasoning_header(
    response: &mut axum::response::Response,
    applied: &ReasoningApplied,
) {
    if let Ok(value) = axum::http::HeaderValue::from_str(&applied.header_value()) {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static(REASONING_APPLIED_HEADER),
            value,
        );
    }
}

/// Whether strict preflight validation is enabled in the process
/// environment (`1`/`true`/`on`/`strict`).
#[must_use]
pub fn preflight_enabled_from_env() -> bool {
    std::env::var(PREFLIGHT_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "strict"
        )
    })
}

/// Stable gateway error taxonomy (code, HTTP status, retryability).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// Generic malformed request (`400`).
    InvalidRequest,
    /// Invalid reasoning controls (`400`).
    InvalidReasoning,
    /// Invalid `response_format`/schema (`400`).
    InvalidResponseFormat,
    /// Invalid `stop`/`stop_sequences` (`400`).
    InvalidStop,
    /// Invalid sampling range/type (`400`).
    InvalidSampling,
    /// Active unsupported sampler field (`400`).
    UnsupportedSampling,
    /// Unsupported/unknown request field (`400`).
    UnsupportedParameter,
    /// Unknown model (`404`).
    ModelNotFound,
    /// Admission queue full (`429`, retryable).
    QueueFull,
    /// Per-client admission queue full (`429`, retryable).
    ClientQueueFull,
    /// Request deadline exceeded (`408`, retryable).
    DeadlineExceeded,
    /// Admission wait timeout (`503`, retryable).
    AdmissionTimeout,
    /// Backend/engine unavailable (`503`, retryable only when
    /// caller decides; base admission crash-loop uses its own header).
    BackendUnavailable,
    /// Slot still warming/not ready (`503`).
    SlotNotReady,
    /// Crash-loop breaker refusal (`503`, retryable after header).
    SlotCrashLooping,
    /// Assignment quarantined (`409`).
    AssignmentQuarantined,
    /// Constrained decoding/`tool_choice` unsatisfied (`502`).
    ToolChoiceUnsatisfied,
    /// Upstream Decision response violated `strixd.decision.v1` (`502`).
    InvalidDecisionResponse,
    /// Device context lost (`503`, non-retryable).
    DeviceLost,
    /// Endpoint unsupported by engine (`501`).
    NotImplemented,
    /// Stream lifecycle error (`502`).
    StreamError,
    /// Internal failure (`500`).
    InternalError,
}

impl ErrorCode {
    /// Stable wire `code` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidReasoning => "invalid_reasoning",
            Self::InvalidResponseFormat => "invalid_response_format",
            Self::InvalidStop => "invalid_stop",
            Self::InvalidSampling => "invalid_sampling",
            Self::UnsupportedSampling => "unsupported_sampling",
            Self::UnsupportedParameter => "unsupported_parameter",
            Self::ModelNotFound => "model_not_found",
            Self::QueueFull => "queue_full",
            Self::ClientQueueFull => "client_queue_full",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::AdmissionTimeout => "admission_timeout",
            Self::BackendUnavailable => "backend_unavailable",
            Self::SlotNotReady => "slot_not_ready",
            Self::SlotCrashLooping => "slot_crash_looping",
            Self::AssignmentQuarantined => "assignment_quarantined",
            Self::ToolChoiceUnsatisfied => "tool_choice_unsatisfied",
            Self::InvalidDecisionResponse => "invalid_decision_response",
            Self::DeviceLost => "device_lost",
            Self::NotImplemented => "not_implemented",
            Self::StreamError => "stream_error",
            Self::InternalError => "internal_error",
        }
    }

    /// HTTP status for the code.
    #[must_use]
    pub const fn status(self) -> StatusCode {
        match self {
            Self::InvalidRequest
            | Self::InvalidReasoning
            | Self::InvalidResponseFormat
            | Self::InvalidStop
            | Self::InvalidSampling
            | Self::UnsupportedSampling
            | Self::UnsupportedParameter => StatusCode::BAD_REQUEST,
            Self::ModelNotFound => StatusCode::NOT_FOUND,
            Self::AssignmentQuarantined => StatusCode::CONFLICT,
            Self::QueueFull | Self::ClientQueueFull => StatusCode::TOO_MANY_REQUESTS,
            Self::DeadlineExceeded => StatusCode::REQUEST_TIMEOUT,
            Self::AdmissionTimeout
            | Self::BackendUnavailable
            | Self::SlotNotReady
            | Self::SlotCrashLooping
            | Self::DeviceLost => StatusCode::SERVICE_UNAVAILABLE,
            Self::ToolChoiceUnsatisfied | Self::InvalidDecisionResponse | Self::StreamError => {
                StatusCode::BAD_GATEWAY
            }
            Self::NotImplemented => StatusCode::NOT_IMPLEMENTED,
            Self::InternalError => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Whether the gateway emits `Retry-After: 1` for this code.
    #[must_use]
    pub const fn retry_after(self) -> bool {
        matches!(
            self,
            Self::QueueFull
                | Self::ClientQueueFull
                | Self::DeadlineExceeded
                | Self::AdmissionTimeout
                | Self::SlotNotReady
                | Self::SlotCrashLooping
        )
    }

    /// Anthropic `error.type` mapping for the same taxonomy.
    #[must_use]
    pub const fn anthropic_type(self) -> &'static str {
        match self {
            Self::InvalidRequest
            | Self::InvalidReasoning
            | Self::InvalidResponseFormat
            | Self::InvalidStop
            | Self::InvalidSampling
            | Self::UnsupportedSampling
            | Self::UnsupportedParameter
            | Self::AssignmentQuarantined => "invalid_request_error",
            Self::ModelNotFound => "not_found_error",
            Self::QueueFull | Self::ClientQueueFull => "rate_limit_error",
            Self::AdmissionTimeout | Self::BackendUnavailable | Self::SlotNotReady => {
                "overloaded_error"
            }
            _ => "api_error",
        }
    }
}

/// One preflight rejection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightFailure {
    /// Stable error code.
    pub code: ErrorCode,
    /// Optional offending parameter name.
    pub param: Option<&'static str>,
    /// Human-readable message.
    pub message: String,
}

impl PreflightFailure {
    fn new(code: ErrorCode, param: Option<&'static str>, message: impl Into<String>) -> Self {
        Self {
            code,
            param,
            message: message.into(),
        }
    }

    fn request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, None, message)
    }
}

fn reasoning_failure(error: &ReasoningError) -> PreflightFailure {
    PreflightFailure::new(ErrorCode::InvalidReasoning, None, error.to_string())
}

fn check_object(body: &Value) -> Result<(), PreflightFailure> {
    if body.is_object() {
        Ok(())
    } else {
        Err(PreflightFailure::request("request body must be an object"))
    }
}

fn check_model(body: &Value, required: bool) -> Result<(), PreflightFailure> {
    match body.get("model") {
        None if !required => Ok(()),
        Some(Value::String(model)) if !model.trim().is_empty() => Ok(()),
        Some(Value::String(_)) | None => Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("model"),
            "'model' must be a non-empty string",
        )),
        Some(_) => Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("model"),
            "'model' must be a string",
        )),
    }
}

fn check_bool_fields(body: &Value, fields: &[&'static str]) -> Result<(), PreflightFailure> {
    for field in fields {
        let Some(value) = body.get(*field) else {
            continue;
        };
        match value {
            Value::Null | Value::Bool(false) => {}
            Value::Bool(true) if matches!(*field, "stream") => {}
            Value::Bool(_) => {
                return Err(PreflightFailure::new(
                    ErrorCode::UnsupportedParameter,
                    Some(field),
                    format!("'{field}' must be false"),
                ));
            }
            _ if *field == "stream" => {
                return Err(PreflightFailure::new(
                    ErrorCode::InvalidRequest,
                    Some("stream"),
                    "'stream' must be a boolean",
                ));
            }
            _ => {
                return Err(PreflightFailure::new(
                    ErrorCode::InvalidRequest,
                    Some(field),
                    format!("'{field}' must be a boolean"),
                ));
            }
        }
    }
    Ok(())
}

fn check_choice_fields(body: &Value) -> Result<(), PreflightFailure> {
    for field in ["n", "best_of"] {
        let Some(value) = body.get(field) else {
            continue;
        };
        if !value.is_null() && value.as_f64() != Some(1.0) {
            return Err(PreflightFailure::new(
                ErrorCode::UnsupportedParameter,
                Some(field),
                format!("only '{field}=1' is supported"),
            ));
        }
    }
    Ok(())
}

fn check_single_token_field(
    body: &Value,
    allowed: &[&'static str],
    canonical: &'static str,
) -> Result<(), PreflightFailure> {
    for field in [
        "max_tokens",
        "max_completion_tokens",
        "max_output_tokens",
        "n_predict",
    ] {
        if body.get(field).is_some() && !allowed.contains(&field) {
            return Err(PreflightFailure::new(
                ErrorCode::UnsupportedParameter,
                Some(field),
                format!("use '{canonical}' on this endpoint"),
            ));
        }
    }
    for field in allowed {
        let Some(value) = body.get(*field) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let valid = value.as_f64().is_some_and(|number| {
            number.is_finite()
                && number.fract() == 0.0
                && number >= 1.0
                && number <= f64::from(u32::MAX)
        });
        if !valid {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidRequest,
                Some(field),
                format!("'{field}' must be a positive integer"),
            ));
        }
    }
    Ok(())
}

fn validate_sampling(body: &Value) -> Result<(), PreflightFailure> {
    for (field, min, max, integer) in [
        ("temperature", 0.0, 2.0, false),
        ("top_p", 0.0, 1.0, false),
        ("min_p", 0.0, 1.0, false),
        ("top_k", 0.0, f64::from(i32::MAX), true),
        ("min_keep", 0.0, f64::from(u32::MAX), true),
        ("repeat_penalty", 0.0, 1_000.0, false),
        ("repeat_last_n", 0.0, f64::from(u32::MAX), true),
        ("frequency_penalty", -2.0, 2.0, false),
        ("presence_penalty", -2.0, 2.0, false),
        ("seed", -1.0, 9_007_199_254_740_991.0, true),
    ] {
        let Some(value) = body.get(field) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidSampling,
                Some(field),
                format!("'{field}' must be a number"),
            ));
        };
        if number < min
            || number > max
            || (integer && number.fract() != 0.0)
            || (field == "repeat_penalty" && number <= 0.0)
        {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidSampling,
                Some(field),
                format!("'{field}' is out of range"),
            ));
        }
    }
    for field in ["mirostat", "typical_p"] {
        let Some(value) = body.get(field) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidSampling,
                Some(field),
                format!("'{field}' must be a finite number"),
            ));
        };
        if field == "mirostat" && number > 0.0 {
            return Err(PreflightFailure::new(
                ErrorCode::UnsupportedSampling,
                Some("mirostat"),
                "'mirostat' must be 0 (unsupported sampler enabled)",
            ));
        }
        if field == "typical_p" && number < 1.0 {
            return Err(PreflightFailure::new(
                ErrorCode::UnsupportedSampling,
                Some("typical_p"),
                "'typical_p' must be 1.0 (unsupported sampler enabled)",
            ));
        }
    }
    Ok(())
}

fn resolve_reasoning(
    capability: &ReasoningCapability,
    options: &mut strixd_core::reasoning::ReasoningOptions,
) -> Result<ReasoningApplied, PreflightFailure> {
    resolve_effective_reasoning(capability, options, &ReasoningOptions::default())
        .map_err(|error| reasoning_failure(&error))
}

fn valid_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|byte| {
            (0x21..=0x7e).contains(&byte) && !matches!(byte, b'<' | b'>' | b'"' | b'\\')
        })
}

fn validate_tools_openai(body: &Value, responses: bool) -> Result<(), PreflightFailure> {
    let Some(tools) = body.get("tools") else {
        return Ok(());
    };
    if tools.is_null() {
        return Ok(());
    }
    let Some(items) = tools.as_array() else {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("tools"),
            "'tools' must be an array",
        ));
    };
    for tool in items {
        let Some(object) = tool.as_object() else {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidRequest,
                Some("tools"),
                "each tool must be an object",
            ));
        };
        let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "function" {
            // Chat Completions nests the function under "function";
            // Responses uses the flat tool object (and some clients send
            // parametersJsonSchema instead of parameters).
            let function = if responses {
                match object.get("function") {
                    Some(Value::Object(function)) => function,
                    Some(_) => {
                        return Err(PreflightFailure::new(
                            ErrorCode::InvalidRequest,
                            Some("tools"),
                            "'function' must be an object",
                        ));
                    }
                    None => object,
                }
            } else {
                object
                    .get("function")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        PreflightFailure::new(
                            ErrorCode::InvalidRequest,
                            Some("tools"),
                            "function tool requires a 'function' object",
                        )
                    })?
            };
            let name = function.get("name").and_then(Value::as_str).unwrap_or("");
            if !valid_tool_name(name) {
                return Err(PreflightFailure::new(
                    ErrorCode::InvalidRequest,
                    Some("tools"),
                    "function names require 1-64 printable ASCII characters excluding space, angle brackets, double quote and backslash",
                ));
            }
            let parameters = function
                .get("parameters")
                .or_else(|| function.get("parametersJsonSchema"));
            if let Some(parameters) = parameters
                && !parameters.is_null()
                && !parameters.is_object()
                && !parameters.is_boolean()
            {
                return Err(PreflightFailure::new(
                    ErrorCode::InvalidRequest,
                    Some("tools"),
                    "function parameters must be an object or boolean schema",
                ));
            }
            if let Some(strict) = function.get("strict")
                && !strict.is_null()
                && !strict.is_boolean()
            {
                return Err(PreflightFailure::new(
                    ErrorCode::InvalidRequest,
                    Some("tools"),
                    "function strict must be a boolean or null",
                ));
            }
        } else if !responses {
            return Err(PreflightFailure::new(
                ErrorCode::UnsupportedParameter,
                Some("tools"),
                format!("unsupported tool type: {kind}"),
            ));
        }
    }
    if let Some(choice) = body.get("tool_choice")
        && !choice.is_null()
        && !choice.is_string()
        && !choice.is_object()
    {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("tool_choice"),
            "'tool_choice' must be a string or object",
        ));
    }
    Ok(())
}

fn validate_chat_family(
    body: &Value,
    capability: &ReasoningCapability,
) -> Result<Option<ReasoningApplied>, PreflightFailure> {
    check_object(body)?;
    check_model(body, true)?;
    check_bool_fields(body, &["stream", "echo", "store", "background"])?;
    check_choice_fields(body)?;
    check_single_token_field(body, &["max_tokens", "max_completion_tokens"], "max_tokens")?;
    validate_sampling(body)?;

    if let Some(stop) = body.get("stop") {
        parse_stop_sequences(Some(stop), StopSequenceFormat::OpenAi).map_err(|error| {
            PreflightFailure::new(ErrorCode::InvalidStop, Some("stop"), error.0)
        })?;
    }
    if body.get("stop_sequences").is_some() {
        return Err(PreflightFailure::new(
            ErrorCode::UnsupportedParameter,
            Some("stop_sequences"),
            "request field 'stop_sequences' is not supported on this endpoint",
        ));
    }
    validate_response_format(body.get("response_format"), false).map_err(|error| {
        PreflightFailure::new(
            ErrorCode::InvalidResponseFormat,
            Some("response_format"),
            error.0,
        )
    })?;
    validate_tools_openai(body, false)?;

    let reasoning_fields_present = ["reasoning_effort", "thinking", "chat_template_kwargs"]
        .iter()
        .any(|field| body.get(*field).is_some())
        || body.get("reasoning_budget_tokens").is_some()
        || body.get("thinking_budget_tokens").is_some();
    let mut options = parse_chat_reasoning(body).map_err(|error| reasoning_failure(&error))?;
    let applied = resolve_reasoning(capability, &mut options)?;
    Ok(reasoning_fields_present.then_some(applied))
}

/// Validates an `OpenAI` Chat Completions request in strict preflight
/// mode and resolves reasoning against the model capability.
pub fn validate_chat_request(
    body: &Value,
    capability: &ReasoningCapability,
) -> Result<Option<ReasoningApplied>, PreflightFailure> {
    validate_chat_family(body, capability)
}

/// Validates an `OpenAI` Responses request in strict preflight mode.
pub fn validate_responses_request(
    body: &Value,
    capability: &ReasoningCapability,
) -> Result<Option<ReasoningApplied>, PreflightFailure> {
    check_object(body)?;
    check_model(body, true)?;
    check_bool_fields(body, &["stream", "echo", "store", "background"])?;
    check_choice_fields(body)?;
    check_single_token_field(body, &["max_output_tokens"], "max_output_tokens")?;
    validate_sampling(body)?;
    if body.get("stop").is_some() || body.get("stop_sequences").is_some() {
        return Err(PreflightFailure::new(
            ErrorCode::UnsupportedParameter,
            None,
            "stop sequences are not supported on /v1/responses",
        ));
    }
    validate_response_format(body.get("response_format"), true).map_err(|error| {
        PreflightFailure::new(
            ErrorCode::InvalidResponseFormat,
            Some("response_format"),
            error.0,
        )
    })?;
    validate_responses_text(body).map_err(|error| {
        PreflightFailure::new(ErrorCode::InvalidResponseFormat, Some("text"), error.0)
    })?;
    validate_tools_openai(body, true)?;

    let reasoning_fields_present = body.get("reasoning").is_some()
        || ["reasoning_effort", "thinking", "chat_template_kwargs"]
            .iter()
            .any(|field| body.get(*field).is_some())
        || body.get("reasoning_budget_tokens").is_some()
        || body.get("thinking_budget_tokens").is_some();
    let mut options = parse_responses_reasoning(body).map_err(|error| reasoning_failure(&error))?;
    let applied = resolve_reasoning(capability, &mut options)?;
    Ok(reasoning_fields_present.then_some(applied))
}

/// Validates the common Anthropic Messages request controls and
/// resolves reasoning against `capability`. Shared by `/v1/messages`
/// and `/v1/messages/count_tokens` so both fail identically.
pub fn validate_messages_controls(
    body: &Value,
    capability: &ReasoningCapability,
    count_tokens: bool,
) -> Result<ReasoningApplied, PreflightFailure> {
    check_object(body)?;
    check_model(body, true)?;
    check_single_token_field(body, &["max_tokens"], "max_tokens")?;
    if count_tokens {
        if let Some(stream) = body.get("stream")
            && !stream.is_null()
            && stream.as_bool() != Some(false)
        {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidRequest,
                Some("stream"),
                "'stream' must be false",
            ));
        }
    } else if let Some(stream) = body.get("stream")
        && !stream.is_null()
        && !stream.is_boolean()
    {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("stream"),
            "'stream' must be a boolean",
        ));
    }
    if let Some(stops) = body.get("stop_sequences") {
        parse_stop_sequences(Some(stops), StopSequenceFormat::Anthropic).map_err(|error| {
            PreflightFailure::new(ErrorCode::InvalidStop, Some("stop_sequences"), error.0)
        })?;
    }
    let mut options = parse_anthropic_reasoning(body).map_err(|error| reasoning_failure(&error))?;
    resolve_reasoning(capability, &mut options)
}

/// Validates `/v1/embeddings` shape in strict preflight mode.
pub fn validate_embeddings_request(body: &Value) -> Result<(), PreflightFailure> {
    check_object(body)?;
    check_model(body, true)?;
    check_bool_fields(body, &["stream", "echo", "store", "background"])?;
    let Some(input) = body.get("input") else {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("input"),
            "'input' is required",
        ));
    };
    match input {
        Value::String(text) if !text.is_empty() => Ok(()),
        Value::Array(items) if !items.is_empty() => {
            for item in items {
                let string_ok = item.as_str().is_some_and(|text| !text.is_empty());
                let tokens_ok = item
                    .as_array()
                    .is_some_and(|tokens| tokens.iter().all(Value::is_number));
                if !string_ok && !tokens_ok {
                    return Err(PreflightFailure::new(
                        ErrorCode::InvalidRequest,
                        Some("input"),
                        "'input' entries must be non-empty strings or token arrays",
                    ));
                }
            }
            Ok(())
        }
        _ => Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("input"),
            "'input' must be a non-empty string or array",
        )),
    }
}

/// Validates `/v1/rerank` and `/v2/rerank` shape in strict preflight
/// mode (pooling/score normalization remains engine-owned; see docs).
pub fn validate_rerank_request(body: &Value) -> Result<(), PreflightFailure> {
    check_object(body)?;
    check_model(body, true)?;
    let query = body.get("query").and_then(Value::as_str).unwrap_or("");
    if query.is_empty() {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("query"),
            "'query' must be a non-empty string",
        ));
    }
    let Some(documents) = body.get("documents").and_then(Value::as_array) else {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("documents"),
            "'documents' must be an array of strings",
        ));
    };
    if documents.is_empty()
        || !documents
            .iter()
            .all(|doc| doc.as_str().is_some_and(|text| !text.is_empty()))
    {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("documents"),
            "'documents' must contain non-empty strings",
        ));
    }
    if let Some(top_n) = body.get("top_n")
        && !top_n.is_null()
    {
        let valid = top_n
            .as_f64()
            .is_some_and(|value| value.is_finite() && value.fract() == 0.0 && value >= 1.0);
        if !valid {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidRequest,
                Some("top_n"),
                "'top_n' must be a positive integer",
            ));
        }
    }
    Ok(())
}

/// Validates `/v1/audio/speech` JSON shape in strict preflight mode.
pub fn validate_tts_request(body: &Value) -> Result<(), PreflightFailure> {
    check_object(body)?;
    check_model(body, true)?;
    let Some(input) = body.get("input") else {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("input"),
            "'input' is required",
        ));
    };
    match input {
        Value::String(text) if !text.is_empty() && text.len() <= 16_384 => {}
        Value::String(_) => {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidRequest,
                Some("input"),
                "'input' must be a non-empty string of at most 16384 UTF-8 bytes",
            ));
        }
        _ => {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidRequest,
                Some("input"),
                "'input' must be a string",
            ));
        }
    }
    if let Some(voice) = body.get("voice")
        && !voice.is_null()
        && voice.as_str().is_none_or(|value| value.trim().is_empty())
    {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("voice"),
            "'voice' must be a non-empty string",
        ));
    }
    if let Some(format) = body.get("response_format")
        && !format.is_null()
        && !matches!(
            format.as_str(),
            Some("mp3" | "opus" | "aac" | "flac" | "wav" | "pcm")
        )
    {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("response_format"),
            "'response_format' must be one of mp3, opus, aac, flac, wav, pcm",
        ));
    }
    if let Some(speed) = body.get("speed")
        && !speed.is_null()
        && !speed
            .as_f64()
            .is_some_and(|value| value.is_finite() && (0.25..=4.0).contains(&value))
    {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("speed"),
            "'speed' must be a finite number in [0.25, 4.0]",
        ));
    }
    Ok(())
}

/// Validates `/v1/images/generations` (and JSON `/v1/images/edits`)
/// shape in strict preflight mode.
pub fn validate_image_generation_request(body: &Value) -> Result<(), PreflightFailure> {
    check_object(body)?;
    check_model(body, true)?;
    let Some(prompt) = body.get("prompt") else {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("prompt"),
            "'prompt' is required",
        ));
    };
    match prompt {
        Value::String(text) if !text.trim().is_empty() => {}
        _ => {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidRequest,
                Some("prompt"),
                "'prompt' must be a non-empty string",
            ));
        }
    }
    if let Some(n) = body.get("n")
        && !n.is_null()
    {
        let valid = n.as_f64().is_some_and(|value| {
            value.is_finite() && value.fract() == 0.0 && (1.0..=10.0).contains(&value)
        });
        if !valid {
            return Err(PreflightFailure::new(
                ErrorCode::InvalidRequest,
                Some("n"),
                "'n' must be an integer in [1, 10]",
            ));
        }
    }
    if let Some(format) = body.get("response_format")
        && !format.is_null()
        && !matches!(format.as_str(), Some("url" | "b64_json"))
    {
        return Err(PreflightFailure::new(
            ErrorCode::InvalidRequest,
            Some("response_format"),
            "'response_format' must be one of url, b64_json",
        ));
    }
    Ok(())
}

/// Whether a processor should resolve reasoning for a mapped family
/// even when strict preflight is off (the `Unknown` capability never
/// fails or changes behavior).
#[must_use]
pub const fn mapped_capability(capability: &ReasoningCapability) -> bool {
    !matches!(capability.support, ThinkingSupport::Unknown)
}

/// Extracts the existing sampling config and presence bitmask from a
/// request body (for optional preset injection; never used on the
/// default pass-through path).
#[must_use]
pub fn extract_request_sampling(body: &Value) -> (SamplingConfig, SamplingOverrides) {
    let mut config = SamplingConfig::default();
    if let Some(value) = body.get("temperature").and_then(Value::as_f64) {
        #[allow(clippy::cast_possible_truncation)]
        {
            config.temperature = value as f32;
        }
    }
    if let Some(value) = body.get("top_k").and_then(Value::as_i64) {
        #[allow(clippy::cast_possible_truncation)]
        {
            config.top_k = value as i32;
        }
    }
    if let Some(value) = body.get("top_p").and_then(Value::as_f64) {
        #[allow(clippy::cast_possible_truncation)]
        {
            config.top_p = value as f32;
        }
    }
    if let Some(value) = body.get("min_p").and_then(Value::as_f64) {
        #[allow(clippy::cast_possible_truncation)]
        {
            config.min_p = value as f32;
        }
    }
    if let Some(value) = body.get("min_keep").and_then(Value::as_u64)
        && let Ok(value) = usize::try_from(value)
    {
        config.min_keep = value;
    }
    if let Some(value) = body.get("seed").and_then(Value::as_i64) {
        config.seed = value;
    }
    if let Some(value) = body.get("repeat_penalty").and_then(Value::as_f64) {
        #[allow(clippy::cast_possible_truncation)]
        {
            config.repeat_penalty = value as f32;
        }
    }
    if let Some(value) = body.get("repeat_last_n").and_then(Value::as_u64)
        && let Ok(value) = usize::try_from(value)
    {
        config.repeat_last_n = value;
    }
    if let Some(value) = body.get("frequency_penalty").and_then(Value::as_f64) {
        #[allow(clippy::cast_possible_truncation)]
        {
            config.frequency_penalty = value as f32;
        }
    }
    if let Some(value) = body.get("presence_penalty").and_then(Value::as_f64) {
        #[allow(clippy::cast_possible_truncation)]
        {
            config.presence_penalty = value as f32;
        }
    }
    (config, SamplingOverrides::from_request_json(body))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use strixd_core::reasoning::ReasoningFamily;
    use strixd_core::reasoning::capability_for_family;

    use super::*;

    #[test]
    fn error_taxonomy_status_codes_and_retry_headers_are_stable() {
        assert_eq!(
            ErrorCode::InvalidReasoning.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(ErrorCode::QueueFull.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            ErrorCode::DeadlineExceeded.status(),
            StatusCode::REQUEST_TIMEOUT
        );
        assert_eq!(
            ErrorCode::DeviceLost.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!ErrorCode::DeviceLost.retry_after());
        assert!(ErrorCode::QueueFull.retry_after());
        assert!(ErrorCode::AdmissionTimeout.retry_after());
        assert_eq!(
            ErrorCode::ToolChoiceUnsatisfied.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(ErrorCode::ModelNotFound.as_str(), "model_not_found");
        assert_eq!(
            ErrorCode::AssignmentQuarantined.status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            ErrorCode::NotImplemented.status(),
            StatusCode::NOT_IMPLEMENTED
        );
        assert_eq!(
            ErrorCode::InvalidDecisionResponse.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            ErrorCode::InvalidDecisionResponse.as_str(),
            "invalid_decision_response"
        );
    }

    #[test]
    fn chat_preflight_validates_tokens_stops_sampling_and_reasoning() {
        let cap = capability_for_family(ReasoningFamily::Qwen);
        let valid = json!({
            "model": "qwen-model",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 64,
            "temperature": 0.7,
            "top_k": 20,
            "stop": ["END"],
            "reasoning_effort": "max"
        });
        let applied = validate_chat_request(&valid, &cap)
            .expect("valid chat")
            .expect("applied reasoning");
        assert_eq!(
            applied.effort,
            strixd_core::reasoning::ReasoningEffort::XHigh,
            "max collapses to xhigh on Qwen"
        );
        assert!(applied.effort_mapped);

        let wrong_token = json!({
            "model": "qwen-model",
            "messages": [],
            "max_output_tokens": 64
        });
        let failure = validate_chat_request(&wrong_token, &cap).expect_err("wrong token field");
        assert_eq!(failure.code, ErrorCode::UnsupportedParameter);
        assert!(failure.message.contains("max_tokens"));

        for invalid_token in [
            json!({"model": "qwen-model", "messages": [], "max_completion_tokens": -1}),
            json!({"model": "qwen-model", "messages": [], "max_completion_tokens": 1.5}),
        ] {
            let failure =
                validate_chat_request(&invalid_token, &cap).expect_err("bad completion tokens");
            assert_eq!(failure.code, ErrorCode::InvalidRequest);
            assert_eq!(failure.param, Some("max_completion_tokens"));
        }

        let bad_stop = json!({
            "model": "qwen-model",
            "messages": [],
            "stop": ["a", "b", "c", "d", "e"]
        });
        assert_eq!(
            validate_chat_request(&bad_stop, &cap)
                .expect_err("stop limit")
                .code,
            ErrorCode::InvalidStop
        );

        let bad_sampler = json!({
            "model": "qwen-model",
            "messages": [],
            "mirostat": 1
        });
        assert_eq!(
            validate_chat_request(&bad_sampler, &cap)
                .expect_err("active sampler")
                .code,
            ErrorCode::UnsupportedSampling
        );
        let always_on = capability_for_family(ReasoningFamily::GptOss);
        let disable = json!({
            "model": "gpt-oss",
            "messages": [],
            "thinking": {"type": "disabled"}
        });
        assert_eq!(
            validate_chat_request(&disable, &always_on)
                .expect_err("always on")
                .code,
            ErrorCode::InvalidReasoning
        );
    }

    #[test]
    fn preflight_neutral_samplers_and_tool_names() {
        let cap = capability_for_family(ReasoningFamily::Qwen);
        let neutral = json!({
            "model": "qwen-model",
            "messages": [],
            "mirostat": 0.0,
            "typical_p": 1.0
        });
        assert!(validate_chat_request(&neutral, &cap).is_ok());
        let bad_type = json!({
            "model": "qwen-model",
            "messages": [],
            "mirostat": "zero"
        });
        assert_eq!(
            validate_chat_request(&bad_type, &cap)
                .expect_err("non-numeric mirostat")
                .code,
            ErrorCode::InvalidSampling
        );
        let active_typical = json!({
            "model": "qwen-model",
            "messages": [],
            "typical_p": 0.9
        });
        assert_eq!(
            validate_chat_request(&active_typical, &cap)
                .expect_err("active typical_p")
                .code,
            ErrorCode::UnsupportedSampling
        );
        let bad_tool_name = json!({
            "model": "qwen-model",
            "messages": [],
            "tools": [{"type": "function", "function": {"name": "bad name"}}]
        });
        assert_eq!(
            validate_chat_request(&bad_tool_name, &cap)
                .expect_err("spaces in tool name")
                .code,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn responses_preflight_normalizes_text_format_and_rejects_stop() {
        let cap = capability_for_family(ReasoningFamily::Qwen);
        let valid = json!({
            "model": "qwen-model",
            "input": "hi",
            "max_output_tokens": 32,
            "reasoning": {"effort": "low"},
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "answer",
                    "strict": true,
                    "schema": {"type": "object", "properties": {"a": {"type": "string"}}}
                }
            }
        });
        assert!(validate_responses_request(&valid, &cap).is_ok());

        let bad_token = json!({"model": "qwen-model", "input": "hi", "max_tokens": 8});
        assert_eq!(
            validate_responses_request(&bad_token, &cap)
                .expect_err("wrong token field")
                .code,
            ErrorCode::UnsupportedParameter
        );
        let bad_stop = json!({"model": "qwen-model", "input": "hi", "stop": ["x"]});
        assert_eq!(
            validate_responses_request(&bad_stop, &cap)
                .expect_err("no stop")
                .code,
            ErrorCode::UnsupportedParameter
        );
        let flat_tools = json!({
            "model": "qwen-model",
            "input": "hi",
            "tools": [
                {"type": "function", "name": "run", "parametersJsonSchema": {"type": "object"}},
                {"type": "web_search"}
            ]
        });
        assert!(validate_responses_request(&flat_tools, &cap).is_ok());
        let nested = json!({
            "model": "qwen-model",
            "messages": [],
            "tools": [
                {"type": "function", "function": {"name": "run", "parameters": {"type": "object"}}}
            ]
        });
        assert!(validate_chat_request(&nested, &cap).is_ok());

        let bad_schema = json!({
            "model": "qwen-model",
            "input": "hi",
            "text": {"format": {"type": "json_schema", "name": "x", "schema": {"type": "object", "patternProperties": {}}}}
        });
        assert_eq!(
            validate_responses_request(&bad_schema, &cap)
                .expect_err("unsupported schema")
                .code,
            ErrorCode::InvalidResponseFormat
        );
    }

    #[test]
    fn messages_controls_validate_thinking_and_stop_limits() {
        let cap = capability_for_family(ReasoningFamily::Qwen4);
        let wrong_token = json!({
            "model": "qwen4-model",
            "max_output_tokens": 32,
            "messages": []
        });
        assert_eq!(
            validate_messages_controls(&wrong_token, &cap, false)
                .expect_err("wrong token spelling")
                .code,
            ErrorCode::UnsupportedParameter
        );
        let invalid_token = json!({
            "model": "qwen4-model",
            "max_tokens": 0,
            "messages": []
        });
        assert_eq!(
            validate_messages_controls(&invalid_token, &cap, false)
                .expect_err("invalid max_tokens")
                .code,
            ErrorCode::InvalidRequest
        );
        let body = json!({
            "model": "qwen4-model",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "output_config": {"effort": "max"},
            "stop_sequences": ["STOP"]
        });
        let applied = validate_messages_controls(&body, &cap, false).expect("valid messages");
        assert!(applied.enabled);
        assert_eq!(
            applied.effort,
            strixd_core::reasoning::ReasoningEffort::XHigh
        );

        let stream_count = json!({
            "model": "qwen4-model",
            "messages": [],
            "stream": true
        });
        assert_eq!(
            validate_messages_controls(&stream_count, &cap, true)
                .expect_err("stream true rejected")
                .code,
            ErrorCode::InvalidRequest
        );
        let bad_thinking = json!({
            "model": "qwen4-model",
            "messages": [],
            "thinking": {"type": "disabled"}
        });
        let cap_oss = capability_for_family(ReasoningFamily::GptOss);
        assert_eq!(
            validate_messages_controls(&bad_thinking, &cap_oss, false)
                .expect_err("always on")
                .code,
            ErrorCode::InvalidReasoning
        );
    }

    #[test]
    fn embeddings_and_rerank_shape_validation() {
        assert!(validate_embeddings_request(&json!({"model": "e", "input": "hi"})).is_ok());
        assert!(
            validate_embeddings_request(&json!({"model": "e", "input": [["a"]]})).is_err(),
            "string arrays are not token arrays"
        );
        assert!(validate_embeddings_request(&json!({"model": "e", "input": ["a", "b"]})).is_ok());
        assert!(
            validate_rerank_request(&json!({
                "model": "r", "query": "q", "documents": ["a", "b"], "top_n": 1
            }))
            .is_ok()
        );
        assert!(
            validate_rerank_request(&json!({
                "model": "r", "query": "q", "documents": ["a"], "top_n": 0
            }))
            .is_err()
        );
        assert!(
            validate_rerank_request(&json!({"model": "r", "query": "q", "documents": []})).is_err()
        );
    }

    #[test]
    fn extract_sampling_preserves_presence_of_zero() {
        let body = json!({"temperature": 0.0, "presence_penalty": 0, "top_p": null});
        let (config, overrides) = extract_request_sampling(&body);
        assert!(overrides.temperature);
        assert_eq!(config.temperature, 0.0);
        assert!(overrides.presence_penalty);
        assert_eq!(config.presence_penalty, 0.0);
        assert!(!overrides.top_p);
    }
}
