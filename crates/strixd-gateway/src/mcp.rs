//! `strixd-admin` `MCP` tool surface contract (PB-17 / MB-07).
//!
//! A small, deny-by-default `REST` projection over the existing
//! gateway state and management handlers. It speaks `MCP`
//! `Streamable HTTP` JSON-RPC 2.0 on `POST /mcp/admin` and exposes
//! `notifications/tools/list_changed` on `GET /mcp/admin` (`SSE`).
//!
//! Contract highlights (Adapted from `MBufo` `dardeaw/MBufo`,
//! commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT,
//! Copyright (c) 2026 gufo contributors; `tools/mbufo-mcp` — see
//! `THIRD_PARTY_NOTICES.md`):
//!
//! * `strixd_status` is always listed and is the cheap
//!   self-awareness call (what exists, what is loaded, why not).
//! * Read-only gateway probes are always listed while `MCP` is
//!   enabled; inference capability ("organ") tools are
//!   double-gated behind `mcp.enabled` and
//!   `mcp.expose_organ_tools` and are listed even when their model
//!   is unloaded (calls return an actionable `isError` hint).
//! * `tools/list` depends only on policy visibility, never on
//!   loaded models or backend health; `notifications/tools/list_changed`
//!   is emitted at most once per actual visibility change, seeded
//!   on the first listing.
//! * Expected domain failures are `isError: true` tool results with
//!   a typed `structuredContent.error.code` and an actionable hint
//!   (the `MBufo` `parse_error_hint` table is wired here, not dead
//!   code). Protocol errors are reserved for malformed JSON-RPC.
//! * Every tool argument object is validated against its declared
//!   JSON schema with `additionalProperties: false`. Operator-owned
//!   tuning arguments are rejected before any backend call.
//! * No secrets, config files, raw logs or arbitrary local paths
//!   are ever exposed or accepted.

// Adapted from MBufo (dardeaw/MBufo commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b, MIT).
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::{Mutex, RwLock};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use strixd_core::redact_log_line;
use strixd_core::tool_defaults::operator_param_keys;
use strixd_core::{
    Assignment, McpConfig, Recipe, RecipeTask, Slot, SlotState, ToolCapability, ToolDefaultsEntry,
    resolve_tool_params,
};

use crate::{GatewayState, api};

/// Maximum accepted JSON-RPC request body (`256 KiB`), shared with
/// the `/mcp/admin` router's body-limit layer and checked before
/// deserialization.
pub const MAX_MCP_BODY_BYTES: usize = 256 * 1024;

/// Upper bound for one buffered tool/projection response.
const MAX_TOOL_RESPONSE_BYTES: usize = 1024 * 1024;

/// Maximum length of backend error text surfaced to an agent.
const MAX_ERROR_TEXT_CHARS: usize = 300;

/// Maximum routes listed in `strixd_status`.
const MAX_STATUS_ROUTES: usize = 50;

/// Maximum inline image content block size (`2 MiB`).
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;

/// `MCP` protocol version answered to `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Runtime visibility policy for the `MCP` surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpPolicy {
    /// Master switch (`mcp.enabled`).
    pub enabled: bool,
    /// Double gate for inference capability tools
    /// (`mcp.expose_organ_tools`).
    pub expose_organ_tools: bool,
}

impl McpPolicy {
    /// Builds the policy from the validated config block.
    #[must_use]
    pub fn from_config(config: &McpConfig) -> Self {
        Self {
            enabled: config.enabled,
            expose_organ_tools: config.expose_organ_tools,
        }
    }
}

/// Shared runtime state for the `MCP` surface: visibility policy,
/// operator tool defaults overlay (applied immediately, no bridge
/// restart) and the `tools/list_changed` announcement snapshot.
pub struct McpRuntime {
    policy: RwLock<McpPolicy>,
    tool_defaults: RwLock<Vec<ToolDefaultsEntry>>,
    announced: Mutex<Option<BTreeSet<String>>>,
    notify_tx: tokio::sync::broadcast::Sender<Value>,
}

impl McpRuntime {
    /// Builds runtime state from validated config.
    #[must_use]
    pub fn new(config: &McpConfig) -> Self {
        let (notify_tx, _) = tokio::sync::broadcast::channel(16);
        Self {
            policy: RwLock::new(McpPolicy::from_config(config)),
            tool_defaults: RwLock::new(config.tool_defaults.clone()),
            announced: Mutex::new(None),
            notify_tx,
        }
    }

    /// Current visibility policy.
    #[must_use]
    pub fn policy(&self) -> McpPolicy {
        *self
            .policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Replaces the runtime visibility policy (no restart) and
    /// announces the change immediately when a previously seeded
    /// visible set differs.
    pub fn set_policy(&self, policy: McpPolicy) {
        *self
            .policy
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
        self.refresh_announced(visible_names(policy));
    }

    /// Current operator tool defaults overlay.
    #[must_use]
    pub fn tool_defaults(&self) -> Vec<ToolDefaultsEntry> {
        self.tool_defaults
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Replaces the runtime operator tool defaults overlay.
    pub fn set_tool_defaults(&self, entries: Vec<ToolDefaultsEntry>) {
        *self
            .tool_defaults
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = entries;
    }

    /// Subscribes to server-initiated `MCP` notifications.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Value> {
        self.notify_tx.subscribe()
    }

    /// Seeds/compares the visible tool-name snapshot. Emits
    /// `notifications/tools/list_changed` only when a previously
    /// seeded snapshot actually changed.
    fn refresh_announced(&self, names: BTreeSet<String>) {
        let mut guard = self
            .announced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seeded = guard.is_none();
        let changed = guard.as_ref().is_some_and(|previous| *previous != names);
        *guard = Some(names);
        drop(guard);
        if !seeded && changed {
            let _ = self.notify_tx.send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
            }));
        }
    }
}

impl Default for McpRuntime {
    fn default() -> Self {
        Self::new(&McpConfig::default())
    }
}

/// Typed `MCP` tool error (`code` is stable and machine-readable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorCode {
    /// Strict argument/schema validation failed before any work.
    InvalidArgs,
    /// The requested tool name is not in the catalog.
    UnknownTool,
    /// No route/assignment/slot can serve the capability right now.
    CapabilityUnavailable,
    /// Policy/gate denies the tool (double-gated or disabled).
    PolicyDenied,
    /// Gateway or upstream backend failure.
    BackendError,
    /// Request timed out.
    Timeout,
}

/// Expected, user-correctable tool failure rendered as an
/// `isError: true` result (never a JSON-RPC protocol error).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolError {
    /// Stable error code.
    pub code: ToolErrorCode,
    /// Human-readable message (never echoes unbounded upstream bodies).
    pub message: String,
    /// Actionable next step.
    pub hint: Option<String>,
    /// Whether retrying later may succeed.
    pub retryable: bool,
    /// HTTP status when translated from a REST projection.
    pub http_status: Option<u16>,
}

/// Status-to-hint table (the wired equivalent of `MBufo`'s dead
/// `parse_error_hint` helper).
#[must_use]
pub fn hint_for_status(status: u16) -> &'static str {
    match status {
        400 => "check the tool inputSchema and arguments, then retry",
        401 => "missing or invalid credential; configure an admin key or UI token",
        403 => "credential scope does not admit this route; use an admin-scoped key or UI token",
        404 => "target not found; call strixd_status or list the resource to refresh ids",
        409 => "state conflict; re-read state with strixd_status before retrying",
        429 => "rate limited; retry later",
        503 => {
            "backend or slot unavailable; check strixd_status and GET /api/v1/health, then retry"
        }
        _ => "check strixd_status and gateway health",
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut bounded: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        bounded.push_str("...");
    }
    redact_log_line(&bounded)
}

impl ToolError {
    /// Argument/schema validation failure.
    #[must_use]
    pub fn invalid_args(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code: ToolErrorCode::InvalidArgs,
            message: message.into(),
            hint: Some(hint.into()),
            retryable: false,
            http_status: None,
        }
    }

    /// Unknown tool name.
    #[must_use]
    pub fn unknown_tool(name: &str) -> Self {
        Self {
            code: ToolErrorCode::UnknownTool,
            message: format!("unknown tool '{}'", truncate_chars(name, 128)),
            hint: Some("call tools/list or strixd_status to see available tools".to_string()),
            retryable: false,
            http_status: None,
        }
    }

    /// Capability has no usable route/assignment/slot.
    #[must_use]
    pub fn capability_unavailable(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code: ToolErrorCode::CapabilityUnavailable,
            message: message.into(),
            hint: Some(hint.into()),
            retryable: true,
            http_status: None,
        }
    }

    /// Policy gate denied the tool.
    #[must_use]
    pub fn policy_denied(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code: ToolErrorCode::PolicyDenied,
            message: message.into(),
            hint: Some(hint.into()),
            retryable: false,
            http_status: None,
        }
    }

    /// Backend/transport failure.
    #[must_use]
    pub fn backend(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code: ToolErrorCode::BackendError,
            message: message.into(),
            hint: Some(hint.into()),
            retryable: true,
            http_status: None,
        }
    }

    /// Translates a non-success REST projection/upstream response
    /// into a typed tool error with a bounded, redacted message and
    /// the status→hint mapping actually applied.
    #[must_use]
    pub fn from_http(route: &str, status: u16, body: &Value) -> Self {
        let raw = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| body.get("error").and_then(Value::as_str))
            .map_or_else(
                || format!("HTTP {status} from {route}"),
                |message| format!("{route}: {}", truncate_chars(message, MAX_ERROR_TEXT_CHARS)),
            );
        let retryable = matches!(status, 408 | 429 | 502 | 503 | 504);
        Self {
            code: if status == 408 || status == 504 {
                ToolErrorCode::Timeout
            } else {
                ToolErrorCode::BackendError
            },
            message: raw,
            hint: Some(hint_for_status(status).to_string()),
            retryable,
            http_status: Some(status),
        }
    }

    /// Renders the text content (`message (hint)`).
    #[must_use]
    pub fn render(&self) -> String {
        match &self.hint {
            Some(hint) => format!("{} ({hint})", self.message),
            None => self.message.clone(),
        }
    }

    /// Renders as an `isError` tool result with typed
    /// `structuredContent.error`.
    #[must_use]
    pub fn to_result(&self) -> ToolResult {
        let structured = json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "hint": self.hint,
                "retryable": self.retryable,
                "http_status": self.http_status,
            }
        });
        ToolResult {
            content: vec![ContentBlock::Text {
                text: self.render(),
            }],
            structured_content: Some(structured),
            is_error: true,
        }
    }
}

/// One `MCP` content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ContentBlock {
    /// Plain text block.
    Text {
        /// Text content.
        text: String,
    },
    /// Inline base64 image block (never a local path).
    Image {
        /// Base64-encoded bytes.
        data: String,
        /// MIME type.
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Result shape of `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolResult {
    /// Text and optionally image blocks.
    pub content: Vec<ContentBlock>,
    /// Structured payload mirroring the text summary.
    #[serde(rename = "structuredContent", skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    /// Expected failures set this and still return a normal result.
    #[serde(rename = "isError", skip_serializing_if = "is_false")]
    pub is_error: bool,
}

impl ToolResult {
    /// Text-only success result.
    #[must_use]
    pub fn text(summary: impl Into<String>, structured: Value) -> Self {
        Self {
            content: vec![ContentBlock::Text {
                text: summary.into(),
            }],
            structured_content: Some(structured),
            is_error: false,
        }
    }
}

/// Standard base64 encoder (no extra dependency).
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Builds an inline image content block from bounded bytes (the
/// media result contract; strixd has no image organ endpoint until
/// #198 lands, so this remains the tested shape for future
/// capabilities rather than a fabricated tool).
pub fn image_block(bytes: &[u8], mime: &str) -> Result<ContentBlock, ToolError> {
    if !matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        return Err(ToolError::invalid_args(
            format!("unsupported image mime type '{mime}'"),
            "use one of image/png, image/jpeg, image/webp, image/gif",
        ));
    }
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err(ToolError::invalid_args(
            format!("image must be 1..={MAX_IMAGE_BYTES} bytes"),
            "return a bounded inline image instead of a local path",
        ));
    }
    Ok(ContentBlock::Image {
        data: base64_encode(bytes),
        mime_type: mime.to_string(),
    })
}

/// Builds a media result: text summary plus inline `ImageContent`
/// blocks (`structuredContent` keeps machine-readable metadata).
pub fn media_result(
    summary: impl Into<String>,
    structured: Value,
    images: &[(&[u8], &str)],
) -> Result<ToolResult, ToolError> {
    let mut content = vec![ContentBlock::Text {
        text: summary.into(),
    }];
    for (bytes, mime) in images {
        content.push(image_block(bytes, mime)?);
    }
    Ok(ToolResult {
        content,
        structured_content: Some(structured),
        is_error: false,
    })
}

/// Visibility of a tool for a policy (backend state, loaded models
/// and route health never affect this set).
fn spec_visible(spec: &ToolSpec, policy: McpPolicy) -> bool {
    policy.enabled && (!spec.requires_organ_tools || policy.expose_organ_tools)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolHandler {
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
struct ToolSpec {
    name: &'static str,
    description: &'static str,
    route_method: &'static str,
    route_pattern: &'static str,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
    requires_organ_tools: bool,
    input_schema: Value,
    handler: ToolHandler,
}

fn empty_object_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false,
    })
}

#[allow(clippy::too_many_lines)]
fn tool_specs() -> Vec<ToolSpec> {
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

fn visible_tools(policy: McpPolicy) -> Vec<ToolSpec> {
    tool_specs()
        .into_iter()
        .filter(|spec| spec_visible(spec, policy))
        .collect()
}

fn visible_names(policy: McpPolicy) -> BTreeSet<String> {
    visible_tools(policy)
        .iter()
        .map(|spec| spec.name.to_string())
        .collect()
}

fn schema_type_name(value: &Value) -> &'static str {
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

fn type_matches(expected: &str, value: &Value) -> bool {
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
fn validate_schema(schema: &Value, value: &Value, path: &str, tool: &str) -> Result<(), ToolError> {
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

fn check_operator_args(spec: &ToolSpec, args: &Value) -> Result<(), ToolError> {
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

/// JSON-RPC error envelope.
fn jsonrpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
}

fn jsonrpc_result(id: &Value, result: Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    object.insert("id".to_string(), id.clone());
    object.insert("result".to_string(), result);
    Value::Object(object)
}

fn disabled_response() -> Response {
    api::api_error(
        StatusCode::NOT_FOUND,
        "MCP is disabled",
        "not_found_error",
        "mcp_disabled",
    )
}

/// `POST /mcp/admin` JSON-RPC endpoint.
#[allow(clippy::too_many_lines)]
pub(crate) async fn rpc_handler(State(state): State<GatewayState>, body: Bytes) -> Response {
    if !state.mcp_policy().enabled {
        return disabled_response();
    }
    if body.len() > MAX_MCP_BODY_BYTES {
        return api::api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "MCP request body exceeds the size limit",
            "invalid_request_error",
            "request_too_large",
        );
    }
    let request: Value = match api::deserialize_json(&body) {
        Ok(value) => value,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(jsonrpc_error(&Value::Null, -32700, "parse error")),
            )
                .into_response();
        }
    };
    let Some(object) = request.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(jsonrpc_error(&Value::Null, -32600, "invalid request")),
        )
            .into_response();
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return (
            StatusCode::BAD_REQUEST,
            Json(jsonrpc_error(&Value::Null, -32600, "invalid request")),
        )
            .into_response();
    }
    let id = object.get("id").cloned();
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        let error_id = id.unwrap_or(Value::Null);
        return (
            StatusCode::BAD_REQUEST,
            Json(jsonrpc_error(&error_id, -32600, "invalid request")),
        )
            .into_response();
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    if id.is_none() {
        // Notifications get no JSON-RPC response; only counterpart
        // methods are accepted silently.
        return StatusCode::ACCEPTED.into_response();
    }
    let id = id.unwrap_or(Value::Null);
    match method {
        "initialize" => {
            let protocol_version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|version| matches!(*version, "2024-11-05" | "2025-03-26"))
                .unwrap_or(MCP_PROTOCOL_VERSION);
            let result = json!({
                "protocolVersion": protocol_version,
                "capabilities": {
                    "tools": {
                        "listChanged": true,
                    },
                },
                "serverInfo": {
                    "name": "strixd-admin",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": "You are an operator control surface for strixd. Call strixd_status first to see what exists and why something is unavailable. Chat models are state-only and are not tools. Organ tools accept only task inputs; operator-owned tuning arguments are rejected and injected from configured tool defaults. Use strixd_status / tools/list before mutating anything.",
            });
            Json(jsonrpc_result(&id, result)).into_response()
        }
        "ping" | "notifications/initialized" => {
            Json(jsonrpc_result(&id, json!({}))).into_response()
        }
        "tools/list" => {
            let policy = state.mcp_policy();
            let visible = visible_tools(policy);
            state.mcp_runtime().refresh_announced(visible_names(policy));
            let tools: Vec<Value> = visible
                .iter()
                .map(|spec| {
                    json!({
                        "name": spec.name,
                        "description": spec.description,
                        "inputSchema": spec.input_schema,
                        "annotations": {
                            "readOnlyHint": spec.read_only,
                            "destructiveHint": spec.destructive,
                            "idempotentHint": spec.idempotent,
                            "openWorldHint": spec.open_world,
                        },
                    })
                })
                .collect();
            Json(jsonrpc_result(&id, json!({ "tools": tools }))).into_response()
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return (
                    StatusCode::OK,
                    Json(jsonrpc_error(
                        &id,
                        -32602,
                        "invalid params: name is required",
                    )),
                )
                    .into_response();
            };
            let arguments = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(value) if value.is_object() => value.clone(),
                Some(_) => {
                    return (
                        StatusCode::OK,
                        Json(jsonrpc_error(
                            &id,
                            -32602,
                            "invalid params: arguments must be an object",
                        )),
                    )
                        .into_response();
                }
            };
            let policy = state.mcp_policy();
            state.mcp_runtime().refresh_announced(visible_names(policy));
            let result = match call_tool(&state, name, &arguments).await {
                Ok(tool_result) => tool_result,
                Err(error) => error.to_result(),
            };
            Json(jsonrpc_result(
                &id,
                serde_json::to_value(result).unwrap_or(Value::Null),
            ))
            .into_response()
        }
        _ => (
            StatusCode::OK,
            Json(jsonrpc_error(&id, -32601, "method not found")),
        )
            .into_response(),
    }
}

/// `GET /mcp/admin`: `SSE` stream of server-initiated notifications
/// (`notifications/tools/list_changed`).
pub(crate) async fn sse_stream(State(state): State<GatewayState>) -> Response {
    if !state.mcp_policy().enabled {
        return disabled_response();
    }
    let receiver = state.mcp_runtime().subscribe();
    let connected = futures_util::stream::once(async {
        Ok::<String, Infallible>(": connected\n\n".to_string())
    });
    let events = futures_util::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(value) => {
                    return Some((
                        Ok::<String, Infallible>(format!("event: message\ndata: {value}\n\n")),
                        receiver,
                    ));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    let stream = connected.chain(events);
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Some(headers) = builder.headers_mut() {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        api::api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build MCP notification stream",
            "server_error",
            "stream_error",
        )
    })
}

#[allow(clippy::too_many_lines)]
async fn call_tool(
    state: &GatewayState,
    name: &str,
    arguments: &Value,
) -> Result<ToolResult, ToolError> {
    let policy = state.mcp_policy();
    if !policy.enabled {
        return Err(ToolError::policy_denied(
            "MCP is disabled",
            "set mcp.enabled = true in config.toml and restart",
        ));
    }
    let Some(spec) = tool_specs().into_iter().find(|spec| spec.name == name) else {
        return Err(ToolError::unknown_tool(name));
    };
    if !spec_visible(&spec, policy) {
        return Err(ToolError::policy_denied(
            format!("tool '{name}' is disabled by policy"),
            "enable both mcp.enabled and mcp.expose_organ_tools in config.toml, then restart",
        ));
    }
    check_operator_args(&spec, arguments)?;
    validate_schema(&spec.input_schema, arguments, "", name)?;
    dispatch_tool(state, spec.handler, arguments).await
}

async fn dispatch_tool(
    state: &GatewayState,
    handler: ToolHandler,
    arguments: &Value,
) -> Result<ToolResult, ToolError> {
    match handler {
        ToolHandler::Status => status_tool(state).await,
        ToolHandler::SlotsList => {
            let response = api::list_slots(State(state.clone())).await;
            rest_projection("strixd_slots_list", "/api/v1/slots", response).await
        }
        ToolHandler::MemoryStatus => {
            let response = api::memory_status(State(state.clone())).await;
            rest_projection("strixd_memory_status", "/api/v1/memory", response).await
        }
        ToolHandler::RoutesList => {
            let response = api::list_routes(State(state.clone())).await;
            rest_projection("strixd_routes_list", "/api/v1/routes", response).await
        }
        ToolHandler::RecipesList => {
            let response = api::list_recipes(State(state.clone())).await;
            rest_projection("strixd_recipes_list", "/api/v1/recipes", response).await
        }
        ToolHandler::Doctor => {
            let response = api::doctor(State(state.clone())).await;
            rest_projection("strixd_doctor", "/api/v1/doctor", response).await
        }
        ToolHandler::Embed => {
            organ_call(
                state,
                ToolCapability::Embedding,
                "/v1/embeddings",
                arguments,
            )
            .await
        }
        ToolHandler::Rerank => {
            organ_call(state, ToolCapability::Rerank, "/v1/rerank", arguments).await
        }
    }
}

async fn rest_projection(
    tool_name: &str,
    route: &str,
    response: Response,
) -> Result<ToolResult, ToolError> {
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_TOOL_RESPONSE_BYTES)
        .await
        .map_err(|_| {
            ToolError::backend(
                format!("{tool_name}: response exceeded the {MAX_TOOL_RESPONSE_BYTES}-byte limit"),
                "call the smaller status/probe tools or inspect the REST endpoint directly",
            )
        })?;
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if parts.status.is_success() {
        let summary = match tool_name {
            "strixd_slots_list" => {
                let live = parsed
                    .get("slots")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let tombstones = parsed
                    .get("tombstones")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                format!("slots: {live} live, {tombstones} tombstone(s)")
            }
            "strixd_memory_status" => parsed
                .get("headroom_bytes")
                .and_then(Value::as_u64)
                .map_or_else(
                    || "memory status available".to_string(),
                    |headroom| format!("memory status: {headroom} bytes headroom"),
                ),
            "strixd_routes_list" => {
                let count = parsed.as_array().map_or(0, Vec::len);
                format!("routes: {count} route(s)")
            }
            "strixd_recipes_list" => {
                let count = parsed.as_array().map_or_else(
                    || {
                        parsed
                            .get("recipes")
                            .and_then(Value::as_array)
                            .map_or(0, Vec::len)
                    },
                    Vec::len,
                );
                format!("recipes: {count} recipe(s)")
            }
            "strixd_doctor" => "doctor report available (structuredContent)".to_string(),
            _ => format!("{tool_name}: ok"),
        };
        Ok(ToolResult::text(summary, parsed))
    } else {
        Err(ToolError::from_http(route, parts.status.as_u16(), &parsed))
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    alias: String,
    assignment_name: String,
    recipe_id: String,
    task: RecipeTask,
}

fn build_candidates(
    routes: &[strixd_core::Route],
    assignments: &[Assignment],
    recipes: &[Recipe],
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for route in routes {
        let Some(assignment) = assignments
            .iter()
            .find(|assignment| assignment.name == route.assignment_name)
        else {
            continue;
        };
        let Some(recipe) = recipes
            .iter()
            .find(|recipe| recipe.id == assignment.recipe_id)
        else {
            continue;
        };
        out.push(Candidate {
            alias: route.alias.clone(),
            assignment_name: assignment.name.clone(),
            recipe_id: recipe.id.clone(),
            task: recipe.task,
        });
    }
    out.sort_by(|left, right| left.assignment_name.cmp(&right.assignment_name));
    out
}

fn task_for_capability(capability: ToolCapability) -> RecipeTask {
    match capability {
        ToolCapability::Llm => RecipeTask::Llm,
        ToolCapability::Embedding => RecipeTask::Embedding,
        ToolCapability::Rerank => RecipeTask::Rerank,
    }
}

fn slot_ready(slots: &[Slot], recipe_id: &str) -> bool {
    slots
        .iter()
        .any(|slot| slot.recipe_id == recipe_id && slot.state == SlotState::Running)
}

#[allow(clippy::too_many_lines)]
async fn organ_call(
    state: &GatewayState,
    capability: ToolCapability,
    route_path: &str,
    arguments: &Value,
) -> Result<ToolResult, ToolError> {
    let task = task_for_capability(capability);
    let routes = state.routes_snapshot();
    let assignments = state.backend.list_assignments().await.map_err(|error| {
        ToolError::backend(
            format!(
                "failed to read assignments: {}",
                truncate_chars(&error.to_string(), 200)
            ),
            "check strixd_status and GET /api/v1/assignments, then retry",
        )
    })?;
    let recipes = state.backend.recipes().await;
    let slots = state.backend.list_slots().await;
    let candidates = build_candidates(&routes, &assignments, &recipes);
    let matching: Vec<Candidate> = candidates
        .into_iter()
        .filter(|candidate| candidate.task == task)
        .collect();
    let Some(first) = matching.first().cloned() else {
        return Err(ToolError::capability_unavailable(
            format!(
                "no route/assignment serves capability '{}'",
                capability.as_str()
            ),
            "create an Assignment bound to a matching Recipe and Route via the management API, then check strixd_status",
        ));
    };
    let selected = matching
        .iter()
        .find(|candidate| slot_ready(&slots, &candidate.recipe_id))
        .cloned()
        .unwrap_or(first);
    if !slot_ready(&slots, &selected.recipe_id) {
        return Err(ToolError::capability_unavailable(
            format!(
                "model '{}' for capability '{}' is not loaded",
                selected.assignment_name,
                capability.as_str()
            ),
            format!(
                "strixd loads models on demand: send a request to {route_path} with model '{}' or check strixd_status",
                selected.alias
            ),
        ));
    }
    let (effective, using_defaults) = resolve_tool_params(
        capability,
        &selected.assignment_name,
        &state.tool_defaults(),
    );
    let mut body = serde_json::Map::new();
    body.insert("model".to_string(), json!(selected.alias));
    match capability {
        ToolCapability::Embedding => {
            body.insert(
                "input".to_string(),
                arguments.get("input").cloned().unwrap_or(Value::Null),
            );
            if let Some(object) = arguments.as_object() {
                let Some(input) = object.get("input") else {
                    return Err(ToolError::invalid_args(
                        "missing required argument 'input'",
                        "call tools/list and inspect inputSchema for 'strixd_embed'",
                    ));
                };
                let total_bytes = match input {
                    Value::String(text) => text.len(),
                    Value::Array(items) => {
                        items.iter().filter_map(Value::as_str).map(str::len).sum()
                    }
                    _ => 0,
                };
                if total_bytes > 16 * 1024 {
                    return Err(ToolError::invalid_args(
                        "argument 'input' exceeds the 16 KiB bound",
                        "split the request into smaller batches",
                    ));
                }
            }
        }
        ToolCapability::Rerank => {
            for key in ["query", "documents"] {
                body.insert(
                    key.to_string(),
                    arguments.get(key).cloned().unwrap_or(Value::Null),
                );
            }
            if let Some(object) = arguments.as_object() {
                let total_bytes = object
                    .get("query")
                    .and_then(Value::as_str)
                    .map_or(0, str::len)
                    + object
                        .get("documents")
                        .and_then(Value::as_array)
                        .map_or(0, |items| {
                            items.iter().filter_map(Value::as_str).map(str::len).sum()
                        });
                if total_bytes > 32 * 1024 {
                    return Err(ToolError::invalid_args(
                        "rerank inputs exceed the 32 KiB bound",
                        "send fewer or shorter documents",
                    ));
                }
            }
        }
        ToolCapability::Llm => {}
    }
    for (key, value) in &effective {
        body.insert(
            key.clone(),
            serde_json::to_value(value).unwrap_or(Value::Null),
        );
    }
    let encoded = serde_json::to_vec(&Value::Object(body)).map_err(|error| {
        ToolError::backend(
            format!("failed to encode tool request: {error}"),
            "retry with simpler string arguments",
        )
    })?;
    let response =
        crate::proxy_with_model(state, &HeaderMap::new(), Bytes::from(encoded), route_path).await;
    let (parts, response_body) = response.into_parts();
    let bytes = axum::body::to_bytes(response_body, MAX_TOOL_RESPONSE_BYTES)
        .await
        .map_err(|_| {
            ToolError::backend(
                format!("response exceeded the {MAX_TOOL_RESPONSE_BYTES}-byte limit"),
                "check strixd_status and reduce the request size",
            )
        })?;
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !parts.status.is_success() {
        return Err(ToolError::from_http(
            route_path,
            parts.status.as_u16(),
            &parsed,
        ));
    }
    if parsed.is_null() {
        return Err(ToolError::backend(
            "model returned a non-JSON response",
            "check strixd_status and slot logs",
        ));
    }
    let count = match capability {
        ToolCapability::Embedding => parsed
            .get("data")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        ToolCapability::Rerank => parsed
            .get("results")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        ToolCapability::Llm => 0,
    };
    let summary = match capability {
        ToolCapability::Embedding => {
            format!("embedding: {count} vector(s) from model {}", selected.alias)
        }
        ToolCapability::Rerank => {
            format!("rerank: {count} result(s) from model {}", selected.alias)
        }
        ToolCapability::Llm => format!("llm: response from model {}", selected.alias),
    };
    let structured = json!({
        "model": selected.alias,
        "assignment": selected.assignment_name,
        "using_default_params": using_defaults,
        "response": parsed,
    });
    Ok(ToolResult::text(summary, structured))
}

fn capability_status_json(
    capability: ToolCapability,
    policy: McpPolicy,
    routes: &[strixd_core::Route],
    assignments: &[Assignment],
    recipes: &[Recipe],
    slots: &[Slot],
    entries: &[ToolDefaultsEntry],
) -> Value {
    let candidates = build_candidates(routes, assignments, recipes);
    let task = task_for_capability(capability);
    let matching: Vec<Candidate> = candidates
        .into_iter()
        .filter(|candidate| candidate.task == task)
        .collect();
    let loaded: Vec<&Candidate> = matching
        .iter()
        .filter(|candidate| slot_ready(slots, &candidate.recipe_id))
        .collect();
    let selected = loaded.first().copied().or_else(|| matching.first());
    let loaded_count = loaded.len();
    let ready = loaded_count > 0;
    let (effective, using_defaults) = selected.map_or_else(
        || (BTreeMap::new(), true),
        |candidate| resolve_tool_params(capability, &candidate.assignment_name, entries),
    );
    let exposed_as_tool = capability != ToolCapability::Llm && policy.expose_organ_tools;
    let reason = if capability == ToolCapability::Llm {
        Some("chat models are state-only and not exposed as MCP tools; use /v1/*".to_string())
    } else if matching.is_empty() {
        Some(format!(
            "no route/assignment serves capability '{}'; bind a matching Recipe and Route",
            capability.as_str()
        ))
    } else if !ready {
        Some(
            "model is not loaded; send a request to the capability route or load it, then retry"
                .to_string(),
        )
    } else if !exposed_as_tool {
        Some("mcp.expose_organ_tools is false; organ tools are hidden and callable only after enabling the gate".to_string())
    } else {
        None
    };
    json!({
        "capability": capability.as_str(),
        "exposed_as_tool": exposed_as_tool,
        "available": !matching.is_empty(),
        "ready": ready,
        "loaded_count": loaded_count,
        "selected": selected.map(|candidate| candidate.alias.clone()),
        "selected_assignment": selected.map(|candidate| candidate.assignment_name.clone()),
        "selected_unloaded": selected.is_some() && !ready,
        "using_default_params": using_defaults,
        "using_defaults": using_defaults,
        "effective_params": effective,
        "reason": reason,
    })
}

#[allow(clippy::too_many_lines)]
async fn status_tool(state: &GatewayState) -> Result<ToolResult, ToolError> {
    let policy = state.mcp_policy();
    let routes = state.routes_snapshot();
    let entries = state.tool_defaults();
    let mut degraded: Vec<String> = Vec::new();
    let assignments = match state.backend.list_assignments().await {
        Ok(value) => value,
        Err(error) => {
            degraded.push(format!(
                "assignments: {}",
                truncate_chars(&error.to_string(), 120)
            ));
            Vec::new()
        }
    };
    let recipes = state.backend.recipes().await;
    let slots = state.backend.list_slots().await;
    let mut capabilities = serde_json::Map::new();
    let mut ready_capabilities: Vec<&'static str> = Vec::new();
    for capability in ToolCapability::ALL {
        let status = capability_status_json(
            capability,
            policy,
            &routes,
            &assignments,
            &recipes,
            &slots,
            &entries,
        );
        if status["ready"].as_bool() == Some(true) && capability != ToolCapability::Llm {
            ready_capabilities.push(capability.as_str());
        }
        capabilities.insert(capability.as_str().to_string(), status);
    }
    let truncated = routes.len() > MAX_STATUS_ROUTES;
    let route_rows: Vec<Value> = routes
        .iter()
        .take(MAX_STATUS_ROUTES)
        .map(|route| {
            json!({
                "alias": route.alias,
                "assignment": route.assignment_name,
            })
        })
        .collect();
    let live_slots = slots.len();
    let running_slots = slots
        .iter()
        .filter(|slot| slot.state == SlotState::Running)
        .count();
    let tools: Vec<&str> = visible_tools(policy).iter().map(|spec| spec.name).collect();
    let next_step = if !policy.expose_organ_tools {
        "organ tools are hidden (mcp.expose_organ_tools=false); enable both MCP gates in config.toml for strixd_embed / strixd_rerank"
    } else if ready_capabilities.is_empty() {
        "no inference capability is loaded; send a request through the matching route or inspect GET /api/v1/slots"
    } else {
        "call a listed tool; use strixd_slots_list / strixd_memory_status for details"
    };
    let structured = json!({
        "mcp": {
            "enabled": policy.enabled,
            "expose_organ_tools": policy.expose_organ_tools,
        },
        "gateway": {
            "version": env!("CARGO_PKG_VERSION"),
            "bind_loopback": crate::is_loopback_bind(&state.bind),
        },
        "capabilities": capabilities,
        "routes": route_rows,
        "routes_truncated": truncated,
        "slot_counts": {
            "live": live_slots,
            "running": running_slots,
        },
        "tools": tools,
        "degraded": degraded,
        "next_step": next_step,
    });
    let ready_text = if ready_capabilities.is_empty() {
        "none".to_string()
    } else {
        ready_capabilities.join(", ")
    };
    let summary = format!(
        "MCP enabled; ready inference capabilities: {ready_text}; routes: {}{}; tools: {}",
        route_rows.len(),
        if truncated { "+" } else { "" },
        tools.join(", ")
    );
    Ok(ToolResult::text(summary, structured))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encode_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn image_blocks_are_inline_and_bounded() {
        let block = image_block(b"hello", "image/png").expect("image block");
        match block {
            ContentBlock::Image { data, mime_type } => {
                assert_eq!(data, "aGVsbG8=");
                assert_eq!(mime_type, "image/png");
            }
            ContentBlock::Text { .. } => panic!("expected image block"),
        }
        assert!(image_block(b"hello", "text/html").is_err());
        assert!(image_block(&[], "image/png").is_err());
        assert!(image_block(&vec![0_u8; MAX_IMAGE_BYTES + 1], "image/png").is_err());
        let result = media_result(
            "one image",
            json!({"files": ["image-1.png"]}),
            &[(b"hello", "image/png")],
        )
        .expect("media result");
        let value = serde_json::to_value(result).expect("serialize result");
        assert_eq!(value["content"][0]["type"], "text");
        assert_eq!(value["content"][1]["type"], "image");
        assert_eq!(value["content"][1]["data"], "aGVsbG8=");
        assert_eq!(value["content"][1]["mimeType"], "image/png");
        assert_eq!(value["structuredContent"]["files"][0], "image-1.png");
    }

    #[test]
    fn strict_schema_validators_reject_bad_args() {
        let schema = json!({
            "type": "object",
            "properties": {
                "steps": {"type": "integer", "minimum": 2, "maximum": 100},
                "label": {"type": "string", "minLength": 1, "maxLength": 8},
                "items": {"type": "array", "minItems": 1, "maxItems": 2, "items": {"type": "string"}},
                "flag": {"type": "boolean"},
            },
            "required": ["steps"],
            "additionalProperties": false,
        });
        assert!(validate_schema(&schema, &json!({"steps": 4, "flag": true}), "", "t").is_ok());
        // bool is not an integer
        let error =
            validate_schema(&schema, &json!({"steps": true}), "", "t").expect_err("bool as int");
        assert_eq!(error.code, ToolErrorCode::InvalidArgs);
        assert!(error.render().contains("must be integer"));
        // range
        assert!(validate_schema(&schema, &json!({"steps": 1}), "", "t").is_err());
        assert!(validate_schema(&schema, &json!({"steps": 101}), "", "t").is_err());
        // missing required / unknown key / str / array / enum
        assert!(validate_schema(&schema, &json!({}), "", "t").is_err());
        let unknown = validate_schema(
            &schema,
            &json!({"steps": 4, "path": "/etc/passwd"}),
            "",
            "t",
        )
        .expect_err("unknown arg");
        assert!(unknown.render().contains("unsupported argument(s): path"));
        assert!(validate_schema(&schema, &json!({"steps": 4, "label": ""}), "", "t").is_err());
        assert!(validate_schema(&schema, &json!({"steps": 4, "items": []}), "", "t").is_err());
        assert!(validate_schema(&schema, &json!({"steps": 4, "items": [1]}), "", "t").is_err());
        // Empty array/string bounds and anyOf.
        let any = json!({"anyOf": [{"type": "string", "minLength": 1}, {"type": "array", "minItems": 1}]});
        assert!(validate_schema(&any, &json!("x"), "", "t").is_ok());
        assert!(validate_schema(&any, &json!(["x"]), "", "t").is_ok());
        assert!(validate_schema(&any, &json!([]), "", "t").is_err());
    }

    #[test]
    fn tool_catalog_is_unique_annotated_and_schema_closed() {
        let specs = tool_specs();
        let mut names = BTreeSet::new();
        for spec in &specs {
            assert!(names.insert(spec.name), "duplicate tool {}", spec.name);
            assert!(spec.read_only, "{} must be read-only", spec.name);
            assert!(!spec.destructive);
            let schema = &spec.input_schema;
            assert_eq!(schema["type"], "object", "{}", spec.name);
            assert_eq!(schema["additionalProperties"], false, "{}", spec.name);
            let properties = schema["properties"].as_object().expect("properties");
            if let Some(required) = schema["required"].as_array() {
                for key in required.iter().filter_map(Value::as_str) {
                    assert!(
                        properties.contains_key(key),
                        "{} requires unknown property {key}",
                        spec.name
                    );
                }
            }
            let annotations = json!({
                "readOnlyHint": spec.read_only,
                "destructiveHint": spec.destructive,
                "idempotentHint": spec.idempotent,
                "openWorldHint": spec.open_world,
            });
            assert_eq!(annotations["readOnlyHint"], true);
        }
        assert!(names.contains("strixd_status"));
        assert!(names.contains("strixd_embed"));
        assert!(names.contains("strixd_rerank"));
    }

    #[test]
    fn status_hint_path_is_wired() {
        // The MBufo parse_error_hint helper was dead code; here the
        // mapping is exercised through actual ToolError construction.
        for (status, expected) in [
            (400, "inputSchema"),
            (401, "credential"),
            (403, "admin-scoped"),
            (404, "target not found"),
            (409, "state conflict"),
            (429, "rate limited"),
            (503, "backend or slot unavailable"),
        ] {
            let error = ToolError::from_http(
                "/api/v1/slots",
                status,
                &json!({"error": {"message": "x".repeat(400)}}),
            );
            let hint = error.hint.as_deref().expect("hint");
            assert_ne!(hint, hint_for_status(0));
            assert!(hint.contains(expected), "status {status}: {hint}");
            assert!(error.render().len() < 400 + 200);
            assert_eq!(error.http_status, Some(status));
        }
        assert!(
            ToolError::from_http("/x", 404, &json!({}))
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("strixd_status"))
        );
        let timeout = ToolError::from_http("/x", 408, &json!({}));
        assert_eq!(timeout.code, ToolErrorCode::Timeout);
        assert!(timeout.retryable, "408 timeout must be retryable");
    }

    #[test]
    fn untrusted_names_are_bounded_in_error_text() {
        let long = "x".repeat(10_000);
        let unknown = ToolError::unknown_tool(&long);
        assert!(unknown.render().chars().count() < 300);
        let closed = json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        });
        let extra =
            validate_schema(&closed, &json!({long.clone(): 1}), "", "t").expect_err("unknown arg");
        assert!(extra.render().chars().count() < 400);
        let typed = json!({
            "type": "object",
            "properties": {long.clone(): {"type": "string"}},
        });
        let mismatch =
            validate_schema(&typed, &json!({long: 1}), "", "t").expect_err("type mismatch");
        assert!(mismatch.render().chars().count() < 500);
    }

    #[test]
    fn error_result_has_typed_structured_content() {
        let error = ToolError::invalid_args("bad", "fix it");
        let result = error.to_result();
        assert!(result.is_error);
        let value = serde_json::to_value(result).expect("serialize");
        assert_eq!(value["isError"], true);
        assert_eq!(value["structuredContent"]["error"]["code"], "invalid_args");
        assert_eq!(value["structuredContent"]["error"]["hint"], "fix it");
        assert_eq!(value["content"][0]["type"], "text");
        assert_eq!(value["content"][0]["text"], "bad (fix it)");
    }

    #[test]
    fn visibility_policy_controls_list_and_notifications() {
        let runtime = McpRuntime::new(&McpConfig::default());
        let names = visible_names(McpPolicy {
            enabled: true,
            expose_organ_tools: false,
        });
        assert!(names.contains("strixd_status"));
        assert!(!names.contains("strixd_embed"));
        assert!(!names.contains("strixd_rerank"));
        runtime.refresh_announced(names.clone());
        assert!(runtime.subscribe().try_recv().is_err());
        // Same snapshot: no notification.
        runtime.refresh_announced(names.clone());
        assert!(runtime.subscribe().try_recv().is_err());

        runtime.set_policy(McpPolicy {
            enabled: true,
            expose_organ_tools: true,
        });
        let organ_names = visible_names(runtime.policy());
        assert!(organ_names.contains("strixd_embed"));
        runtime.refresh_announced(organ_names.clone());
        let mut rx = runtime.subscribe();
        // Subscription after send misses the broadcast; use a fresh
        // runtime to assert delivery deterministically.
        let runtime2 = McpRuntime::new(&McpConfig {
            enabled: true,
            expose_organ_tools: false,
            tool_defaults: Vec::new(),
        });
        let mut rx2 = runtime2.subscribe();
        runtime2.refresh_announced(names.clone());
        assert!(rx2.try_recv().is_err(), "seed emits no notification");
        runtime2.refresh_announced(organ_names.clone());
        let event = rx2.try_recv().expect("visibility change notification");
        assert_eq!(event["method"], "notifications/tools/list_changed");
        assert!(rx2.try_recv().is_err(), "no repeat notification");
        runtime2.refresh_announced(organ_names);
        assert!(rx2.try_recv().is_err());
        runtime2.refresh_announced(names);
        let event = rx2.try_recv().expect("toggle-off notification");
        assert_eq!(event["method"], "notifications/tools/list_changed");
        let _ = rx.try_recv();
    }
}
