// Tool catalog and strict argument-schema validation.
//
// Adapted from MBufo (dardeaw/MBufo commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b, MIT).
// Split from `mcp.rs` so each source file stays under the ratchet line guideline;
// see `THIRD_PARTY_NOTICES.md` for provenance and license terms.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use strixd_core::ToolCapability;
use strixd_core::tool_defaults::operator_param_keys;

use super::{McpPolicy, ToolError, truncate_chars};

/// Visibility of a tool for a policy (backend state, loaded models
/// and route health never affect this set).
pub(super) fn spec_visible(spec: &ToolSpec, policy: McpPolicy) -> bool {
    policy.enabled && (!spec.requires_organ_tools || policy.expose_organ_tools)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolHandler {
    Status,
    SlotsList,
    MemoryStatus,
    RoutesList,
    RecipesList,
    Doctor,
    Embed,
    Rerank,
}

impl ToolHandler {
    fn capability(self) -> Option<ToolCapability> {
        match self {
            Self::Embed => Some(ToolCapability::Embedding),
            Self::Rerank => Some(ToolCapability::Rerank),
            _ => None,
        }
    }
}

/// One catalog entry: stable name, description, REST projection
/// route (for the PB-17 drift guard), annotations and strict JSON
/// schema.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub(super) struct ToolSpec {
    pub(super) name: &'static str,
    pub(super) description: &'static str,
    route_method: &'static str,
    route_pattern: &'static str,
    pub(super) read_only: bool,
    pub(super) destructive: bool,
    pub(super) idempotent: bool,
    pub(super) open_world: bool,
    requires_organ_tools: bool,
    pub(super) input_schema: Value,
    pub(super) handler: ToolHandler,
}

pub(super) fn empty_object_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false,
    })
}

#[allow(clippy::too_many_lines)]
pub(super) fn tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "strixd_status",
            description: "Always-listed read-only self-awareness tool. Call first before any other tool: reports gateway state, slots/route counts, per-capability readiness and why a capability is unavailable, operator-default usage, and currently listed tools.",
            route_method: "GET",
            route_pattern: "/api/v1/slots",
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            requires_organ_tools: false,
            input_schema: empty_object_schema(),
            handler: ToolHandler::Status,
        },
        ToolSpec {
            name: "strixd_slots_list",
            description: "Read-only projection of GET /api/v1/slots: live slots, tombstones, in-flight users and crash-loop breaker state (redacted).",
            route_method: "GET",
            route_pattern: "/api/v1/slots",
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            requires_organ_tools: false,
            input_schema: empty_object_schema(),
            handler: ToolHandler::SlotsList,
        },
        ToolSpec {
            name: "strixd_memory_status",
            description: "Read-only projection of GET /api/v1/memory: configured and effective Memory Budget, estimated/live usage and headroom.",
            route_method: "GET",
            route_pattern: "/api/v1/memory",
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            requires_organ_tools: false,
            input_schema: empty_object_schema(),
            handler: ToolHandler::MemoryStatus,
        },
        ToolSpec {
            name: "strixd_routes_list",
            description: "Read-only projection of GET /api/v1/routes: Route aliases and their Assignments.",
            route_method: "GET",
            route_pattern: "/api/v1/routes",
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            requires_organ_tools: false,
            input_schema: empty_object_schema(),
            handler: ToolHandler::RoutesList,
        },
        ToolSpec {
            name: "strixd_recipes_list",
            description: "Read-only projection of GET /api/v1/recipes: loaded recipe catalog (and kits when present), redacted.",
            route_method: "GET",
            route_pattern: "/api/v1/recipes",
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            requires_organ_tools: false,
            input_schema: empty_object_schema(),
            handler: ToolHandler::RecipesList,
        },
        ToolSpec {
            name: "strixd_doctor",
            description: "Read-only projection of GET /api/v1/doctor: host readiness report (sysfs/ROCm/Podman paths).",
            route_method: "GET",
            route_pattern: "/api/v1/doctor",
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            requires_organ_tools: false,
            input_schema: empty_object_schema(),
            handler: ToolHandler::Doctor,
        },
        ToolSpec {
            name: "strixd_embed",
            description: "Run an embedding request on the server-selected embedding model (POST /v1/embeddings). Only task input 'input' is accepted; operator-owned tuning arguments are rejected and injected from the model's tool defaults. Lists even when the model is unloaded; calls return an actionable isError hint.",
            route_method: "POST",
            route_pattern: "/v1/embeddings",
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            requires_organ_tools: true,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "input": {
                        "description": "Text or list of texts to embed (bounded).",
                        "anyOf": [
                            {
                                "type": "string",
                                "minLength": 1,
                                "maxLength": 16384
                            },
                            {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 32,
                                "items": {
                                    "type": "string",
                                    "minLength": 1,
                                    "maxLength": 4096
                                }
                            }
                        ]
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            }),
            handler: ToolHandler::Embed,
        },
        ToolSpec {
            name: "strixd_rerank",
            description: "Run a rerank request on the server-selected rerank model (POST /v1/rerank). Only task inputs 'query' and 'documents' are accepted; operator-owned tuning arguments are rejected and injected from the model's tool defaults. Lists even when the model is unloaded; calls return an actionable isError hint.",
            route_method: "POST",
            route_pattern: "/v1/rerank",
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            requires_organ_tools: true,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 8192
                    },
                    "documents": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 128,
                        "items": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 8192
                        }
                    }
                },
                "required": ["query", "documents"],
                "additionalProperties": false
            }),
            handler: ToolHandler::Rerank,
        },
    ]
}

/// Route projection metadata for every catalog tool: `(tool name,
/// HTTP method, route pattern)`. The PB-17 drift guard checks each
/// row against [`crate::authz::ROUTE_CLASSES`].
#[must_use]
pub fn tool_route_bindings() -> Vec<(&'static str, &'static str, &'static str)> {
    tool_specs()
        .into_iter()
        .map(|spec| (spec.name, spec.route_method, spec.route_pattern))
        .collect()
}

pub(super) fn visible_tools(policy: McpPolicy) -> Vec<ToolSpec> {
    tool_specs()
        .into_iter()
        .filter(|spec| spec_visible(spec, policy))
        .collect()
}

pub(super) fn visible_names(policy: McpPolicy) -> BTreeSet<String> {
    visible_tools(policy)
        .iter()
        .map(|spec| spec.name.to_string())
        .collect()
}

pub(super) fn schema_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub(super) fn type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "object" => value.is_object(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "number" => value.is_number(),
        "integer" => value.is_number() && !value.is_f64(),
        _ => false,
    }
}

/// Strict JSON-schema subset validator used for every tool call
/// (`type`, `properties`, `required`, `additionalProperties: false`,
/// `enum`, numeric `minimum`/`maximum`, string
/// `minLength`/`maxLength`, array `items`/`minItems`/`maxItems`,
/// `anyOf`).
#[allow(clippy::too_many_lines)]
pub(super) fn validate_schema(
    schema: &Value,
    value: &Value,
    path: &str,
    tool: &str,
) -> Result<(), ToolError> {
    let shown_path = truncate_chars(path, 160);
    let shown_tool = truncate_chars(tool, 128);
    let hint = format!("call tools/list and inspect inputSchema for '{shown_tool}'");
    if let Some(any_of) = schema.get("anyOf").and_then(Value::as_array) {
        let mut last_error = None;
        for candidate in any_of {
            match validate_schema(candidate, value, path, tool) {
                Ok(()) => return Ok(()),
                Err(error) => last_error = Some(error),
            }
        }
        return Err(ToolError::invalid_args(
            format!(
                "argument '{shown_path}' does not match any allowed shape ({})",
                last_error.map_or_else(|| "schema mismatch".to_string(), |error| error.message)
            ),
            hint,
        ));
    }
    if let Some(expected) = schema.get("type") {
        let matches = match expected {
            Value::String(kind) => type_matches(kind, value),
            Value::Array(kinds) => kinds
                .iter()
                .filter_map(Value::as_str)
                .any(|kind| type_matches(kind, value)),
            _ => true,
        };
        if !matches {
            let expected_name = expected
                .as_str()
                .map_or_else(|| "allowed type".to_string(), str::to_string);
            return Err(ToolError::invalid_args(
                format!(
                    "argument '{shown_path}' must be {expected_name}, got {}",
                    schema_type_name(value)
                ),
                hint,
            ));
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.iter().any(|candidate| candidate == value)
    {
        return Err(ToolError::invalid_args(
            format!("argument '{shown_path}' must be one of the allowed enum values"),
            hint,
        ));
    }
    if let Some(minimum) = schema.get("minimum")
        && let Some(number) = value.as_f64()
        && number < minimum.as_f64().unwrap_or(f64::MIN)
    {
        return Err(ToolError::invalid_args(
            format!("argument '{shown_path}' is below the minimum"),
            hint,
        ));
    }
    if let Some(maximum) = schema.get("maximum")
        && let Some(number) = value.as_f64()
        && number > maximum.as_f64().unwrap_or(f64::MAX)
    {
        return Err(ToolError::invalid_args(
            format!("argument '{shown_path}' exceeds the maximum"),
            hint,
        ));
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count();
        if let Some(min_length) = schema.get("minLength").and_then(Value::as_u64)
            && length < usize::try_from(min_length).unwrap_or(usize::MAX)
        {
            return Err(ToolError::invalid_args(
                format!("argument '{shown_path}' is shorter than the minimum length"),
                hint,
            ));
        }
        if let Some(max_length) = schema.get("maxLength").and_then(Value::as_u64)
            && length > usize::try_from(max_length).unwrap_or(usize::MAX)
        {
            return Err(ToolError::invalid_args(
                format!("argument '{shown_path}' exceeds the maximum length"),
                hint,
            ));
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(min_items) = schema.get("minItems").and_then(Value::as_u64)
            && (items.len() as u64) < min_items
        {
            return Err(ToolError::invalid_args(
                format!("argument '{shown_path}' must contain at least {min_items} item(s)"),
                hint,
            ));
        }
        if let Some(max_items) = schema.get("maxItems").and_then(Value::as_u64)
            && (items.len() as u64) > max_items
        {
            return Err(ToolError::invalid_args(
                format!("argument '{shown_path}' must contain at most {max_items} item(s)"),
                hint,
            ));
        }
        if let Some(item_schema) = schema.get("items") {
            for (index, item) in items.iter().enumerate() {
                validate_schema(item_schema, item, &format!("{path}[{index}]"), tool)?;
            }
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    return Err(ToolError::invalid_args(
                        format!("missing required argument '{key}'"),
                        hint,
                    ));
                }
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
            let mut extra: Vec<String> = object
                .keys()
                .filter(|key| properties.is_none_or(|map| !map.contains_key(key.as_str())))
                .map(|key| truncate_chars(key, 64))
                .collect();
            extra.sort_unstable();
            let total_extra = extra.len();
            if total_extra > 8 {
                extra.truncate(8);
                extra.push(format!("+{} more", total_extra - 8));
            }
            if !extra.is_empty() {
                return Err(ToolError::invalid_args(
                    format!("unsupported argument(s): {}", extra.join(", ")),
                    hint,
                ));
            }
        }
        if let Some(properties) = properties {
            for (key, child) in object {
                if let Some(child_schema) = properties.get(key) {
                    let child_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    validate_schema(child_schema, child, &child_path, tool)?;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn check_operator_args(spec: &ToolSpec, args: &Value) -> Result<(), ToolError> {
    let Some(capability) = spec.handler.capability() else {
        return Ok(());
    };
    let Some(object) = args.as_object() else {
        return Ok(());
    };
    let operator_keys = operator_param_keys(capability);
    for key in object.keys() {
        if operator_keys.contains(&key.as_str()) {
            return Err(ToolError::invalid_args(
                format!("operator-owned argument '{key}' cannot be set by the LLM"),
                format!(
                    "configure defaults with PUT /api/v1/tool-defaults for capability '{}' and the model assignment name (LLM calls only pass task inputs)",
                    capability.as_str()
                ),
            ));
        }
    }
    Ok(())
}
