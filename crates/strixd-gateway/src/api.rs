//! Management REST API under `/api/v1` plus the embedded-`WebUI`
//! SPA fallback (M9).
//!
//! Auth reuses the bind-aware middleware from the crate root:
//! loopback binds are open, non-loopback binds require a bearer
//! API key, a store-backed key, or the UI token presented as a
//! bearer credential (M9 simplification, see the crate docs).
//!
//! Store-backed endpoints answer `503` when no [`Store`] is
//! configured on the state. Runtime `Route`s created via
//! `POST /api/v1/routes` are persisted to the `routes` table
//! (migration `0002`) when a store is configured — persist
//! before registering in memory — and loaded back at boot, so
//! they survive a restart; without a store they are memory-only.
//! The `Slot` pin/unload endpoints act on the live scheduler
//! directly (and mirror into `slots` rows best-effort).
//!
//! Since S-12 every management mutation is recorded in the
//! durable `audit` table after its outcome is known (see
//! [`with_audit`]: redacted before/after snapshots, tier-labelled
//! `actor`, best-effort sink) and readable at
//! `GET /api/v1/audit`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};
use strixd_core::config_store::{ConfigStore, ConfigWriteError, compute_changeset};
use strixd_core::lineup::{
    LineupBundle, LineupPlan, build_lineup_bundle, compute_lineup_plan_with_protected_pins,
};
use strixd_core::redaction::{MASK, redact_config, redact_log_line, redact_text_tree};
use strixd_core::{
    ArtifactTier, Assignment, Channel, CoreError, Engine, RecipeArtifact, Route, Slot, SlotState,
    Tune, now_rfc3339_utc,
};
use strixd_runtime::{
    Downloader, RunnerRegistryClient, RuntimeError, TierStoreManager, ensure_disk_space,
    hf_resolve_url, part_path, required_download_bytes, resumable_prefix_len,
};
use strixd_store::{
    ApiKeyRecord, AssignmentRecord, AuditRecord, BenchmarkRecord, ChatMessageRecord, ChatRecord,
    DownloadRecord, PromptRecord, RouteRecord, SlotRecord, Store, StoreError, TuneRecord,
    new_record_id,
};

use super::{GatewayError, GatewayState, SlotBackend, TuneSnapshot, WebAssets, is_loopback_bind};
use crate::tune_record_json;

/// Default `SSE` telemetry tick interval (tests override to `50ms`).
pub const DEFAULT_TELEMETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Injectable filesystem roots for `GET /api/v1/doctor` and the
/// telemetry stream. Defaults are the real host paths; tests
/// point every field at temp fixtures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfsRoots {
    /// `sysfs` root (normally `/sys`).
    pub sys: PathBuf,
    /// `dev` root (normally `/dev`).
    pub dev: PathBuf,
    /// `opt` root (normally `/opt`).
    pub opt: PathBuf,
    /// `/proc/self/status` path used for group resolution.
    pub proc_status: PathBuf,
    /// `/etc/group` path used for group resolution.
    pub group: PathBuf,
}

impl Default for SysfsRoots {
    fn default() -> Self {
        Self {
            sys: PathBuf::from("/sys"),
            dev: PathBuf::from("/dev"),
            opt: PathBuf::from("/opt"),
            proc_status: PathBuf::from("/proc/self/status"),
            group: PathBuf::from("/etc/group"),
        }
    }
}

/// Builds the management router for `state`, with the same
/// bind-aware auth middleware and `2 MiB` body ceiling as `/v1/*`.
pub(crate) fn router(state: &GatewayState) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/doctor", get(doctor))
        .route("/api/v1/telemetry/stream", get(telemetry_stream))
        .route("/api/v1/slots", get(list_slots))
        .route("/api/v1/slots/{id}/pin", post(pin_slot))
        .route("/api/v1/slots/{id}", delete(unload_slot))
        .route("/api/v1/slots/{id}/logs", get(slot_logs))
        .route("/api/v1/recipes", get(list_recipes))
        .route("/api/v1/recipes/{id}/fit", get(get_recipe_fit))
        .route("/api/v1/memory", get(memory_status))
        .route("/api/v1/connect", get(connect_info))
        .route("/api/v1/settings/status", get(settings_status))
        .route(
            "/api/v1/startup-models",
            get(list_startup_models).put(update_startup_models),
        )
        .route("/api/v1/models/scan", get(scan_local_models))
        .route("/api/v1/runners", get(list_runners))
        .route("/api/v1/routes", get(list_routes).post(create_route))
        .route(
            "/api/v1/routes/{alias}",
            get(get_route)
                .put(update_route)
                .patch(patch_route)
                .delete(delete_route),
        )
        .route("/api/v1/assignments", get(list_assignments))
        .route(
            "/api/v1/assignments/{name}/effective-tune",
            get(get_effective_tune),
        )
        .route(
            "/api/v1/downloads",
            get(list_downloads).post(create_download),
        )
        .route("/api/v1/chats", get(list_chats).post(create_chat))
        .route(
            "/api/v1/chats/{id}",
            get(get_chat).put(update_chat).delete(delete_chat),
        )
        .route(
            "/api/v1/chats/{id}/messages",
            get(list_messages).post(create_message),
        )
        .route("/api/v1/prompts", get(list_prompts).post(create_prompt))
        .route(
            "/api/v1/prompts/{id}",
            get(get_prompt).put(update_prompt).delete(delete_prompt),
        )
        .route("/api/v1/benchmarks/gate-report", post(create_gate_report))
        .route(
            "/api/v1/benchmarks",
            get(list_benchmarks).post(create_benchmark),
        )
        .route(
            "/api/v1/benchmarks/{id}",
            get(get_benchmark).delete(delete_benchmark),
        )
        .route("/api/v1/audit", get(list_audit))
        .route("/api/v1/usage", get(get_usage))
        .route("/api/v1/tunes", get(list_tunes))
        .route("/api/v1/tunes/{id}", get(get_tune).put(update_tune))
        .route("/api/v1/tunes/{id}/restore", post(restore_tune))
        .route("/api/v1/events", get(events_stream))
        .route("/api/v1/keys", get(list_keys).post(create_key))
        .route("/api/v1/keys/{id}", delete(delete_key))
        .route("/api/v1/keys/{id}/rotate", post(rotate_key))
        .route(
            "/api/v1/tool-defaults",
            get(get_tool_defaults)
                .post(upsert_tool_defaults)
                .put(upsert_tool_defaults)
                .delete(reset_tool_defaults),
        )
        .route("/api/v1/config/preview", post(config_preview))
        .route("/api/v1/config", put(update_config))
        .route("/api/v1/lineups/export", get(export_lineup))
        .route("/api/v1/lineups/plan", post(plan_lineup))
        .route("/api/v1/lineups/converge", post(converge_lineup))
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            super::require_auth,
        ))
        .with_state(state.clone())
}

/// JSON error envelope for the management API:
/// `{error:{message,type,code}}`.
pub(crate) fn api_error(status: StatusCode, message: &str, kind: &str, code: &str) -> Response {
    let body = json!({
        "error": {
            "message": message,
            "type": kind,
            "code": code,
        }
    });
    (status, Json(body)).into_response()
}

/// One `details.fields[]` entry of the management error envelope
/// (S-10): where the failure lives (`loc`, empty for
/// body-level failures), a human-readable `msg`, and a stable
/// machine `type`. Deliberately carries NO submitted value:
/// field names and fixed category strings only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FieldError {
    loc: Vec<String>,
    msg: String,
    #[serde(rename = "type")]
    field_type: String,
}

impl FieldError {
    fn new(loc: Vec<String>, msg: impl Into<String>, field_type: &str) -> Self {
        Self {
            loc,
            msg: msg.into(),
            field_type: field_type.to_string(),
        }
    }

    /// Single-field validation failure (`loc == [field]`).
    fn for_field(field: &str, msg: impl Into<String>) -> Self {
        Self::new(vec![field.to_string()], msg, "validation_error")
    }

    /// Body-level validation failure (`loc == []`).
    fn body_level(msg: impl Into<String>) -> Self {
        Self::new(Vec::new(), msg, "validation_error")
    }
}

/// Management `400` with structured `details.fields` (S-10).
/// The envelope is `{error:{message,type,code,details}}`;
/// `details` is present ONLY on these validation responses —
/// every other management error keeps its historical shape.
fn bad_request_detailed(message: &str, fields: Vec<FieldError>) -> Response {
    let fields = serde_json::to_value(fields).unwrap_or(Value::Array(Vec::new()));
    let body = json!({
        "error": {
            "message": message,
            "type": "invalid_request_error",
            "code": "invalid_request",
            "details": { "fields": fields },
        }
    });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// Single-field validation `400` (`loc == [field]`, top-level
/// message mirrored into `fields[0].msg`).
fn bad_request_field(field: &str, message: &str) -> Response {
    bad_request_detailed(message, vec![FieldError::for_field(field, message)])
}

/// Body-level validation `400` (`loc == []`).
fn bad_request_body(message: &str) -> Response {
    bad_request_detailed(message, vec![FieldError::body_level(message)])
}

/// Extracts the field name from a narrow set of `serde_json`
/// messages ("missing field `X`", "unknown field `X`", and
/// "duplicate field `X`"). The returned name is a struct field
/// name (or, for unknown fields, the submitted KEY name the
/// caller sent — never a submitted VALUE). Returns `None` for
/// anything else; the raw error text is never emitted.
fn serde_field_name(message: &str, prefix: &str) -> Option<String> {
    // Take the text between the opening backtick and the closing
    // one that precedes ", expected ..." / " at line ...": a
    // crafted unknown-field key containing a backtick therefore
    // truncates at its last segment boundary rather than
    // leaking into the expected-fields list — and never panics.
    let rest = message.strip_prefix(prefix)?;
    let rest = rest.split(" at line ").next()?;
    let rest = rest.split(", expected ").next()?;
    let name = rest.strip_prefix('`')?.strip_suffix('`')?;
    (!name.is_empty()).then(|| name.to_string())
}

/// Classifies a `serde_json` request-body parse failure into a
/// [`FieldError`] WITHOUT interpolating the raw error: raw
/// `serde_json` messages can embed submitted values (type
/// mismatches render the offending value), so only the
/// category (`io`/`eof`/`syntax`/`data` via the typed `is_*`
/// predicates), the line/column position, and — for the three
/// field-shaped messages — the field name are surfaced.
fn serde_body_field_error(error: &serde_json::Error) -> FieldError {
    let text = error.to_string();
    for (prefix, field_type, label) in [
        ("missing field ", "missing_field", "missing field"),
        ("unknown field ", "unknown_field", "unknown field"),
        ("duplicate field ", "duplicate_field", "duplicate field"),
    ] {
        if let Some(name) = serde_field_name(&text, prefix) {
            return FieldError::new(vec![name.clone()], format!("{label} `{name}`"), field_type);
        }
    }
    if error.is_eof() {
        return FieldError::new(Vec::new(), "request body is empty or truncated", "eof");
    }
    if error.is_io() {
        return FieldError::new(Vec::new(), "request body could not be read", "io_error");
    }
    if error.is_syntax() {
        return FieldError::new(
            Vec::new(),
            format!(
                "invalid JSON syntax at line {} column {}",
                error.line(),
                error.column()
            ),
            "syntax_error",
        );
    }
    // Data/shape mismatches (wrong types, out-of-shape values):
    // the raw message would embed the submitted value, so only
    // the fixed category string and position are surfaced.
    FieldError::new(
        Vec::new(),
        format!(
            "request body does not match the expected shape at line {} column {}",
            error.line(),
            error.column()
        ),
        "invalid_type",
    )
}

/// Upper bound for management JSON request bodies (`2 MiB`),
/// shared with the router's `DefaultBodyLimit`. Checked before
/// deserializing so no oversized body reaches `serde_json`
/// (`CodeQL` `rust/unsafe-deserialization`).
const MAX_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Deserializes a management JSON body with the same semantics as
/// `serde_json::from_slice` (including trailing-data rejection via
/// `Deserializer::end`). Uses the streaming `Deserializer` entry
/// point because the `CodeQL` `rust/unsafe-deserialization` query
/// has no barrier model for the explicit size guard below and
/// flags the convenience wrapper for every new handler that takes
/// a request body.
pub(crate) fn deserialize_json<T: serde::de::DeserializeOwned>(
    body: &[u8],
) -> Result<T, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    let value = T::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

/// Parses a management JSON request body from raw bytes (S-10).
/// Handlers take `Bytes` instead of axum's `Json<T>` extractor
/// so parse failures land HERE, where they become structured
/// `details.fields` (axum's extractor rejection carries no such
/// shape and echoes the raw `serde_json` error). The body size is
/// validated before deserialization (same cap as the router's
/// `DefaultBodyLimit` layer below).
fn parse_json_body<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, Response> {
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(bad_request_detailed(
            "invalid request body",
            vec![FieldError::new(
                Vec::new(),
                "request body exceeds the size limit",
                "too_large",
            )],
        ));
    }
    deserialize_json(body).map_err(|error| {
        bad_request_detailed("invalid request body", vec![serde_body_field_error(&error)])
    })
}

fn not_found(message: &str) -> Response {
    api_error(
        StatusCode::NOT_FOUND,
        message,
        "not_found_error",
        "not_found",
    )
}

fn slot_in_use_response(id: &str, in_use: u32) -> Response {
    let body = json!({
        "error": {
            "message": format!("slot {id} has {in_use} in-flight request(s); drain before unloading"),
            "type": "invalid_request_error",
            "code": "slot_in_use",
            "details": { "in_use": in_use },
        }
    });
    (StatusCode::CONFLICT, Json(body)).into_response()
}

fn insufficient_storage_response(required_bytes: u64, available_bytes: u64) -> Response {
    let body = json!({
        "error": {
            "message": format!(
                "insufficient disk space for download: required {required_bytes} bytes, available {available_bytes} bytes"
            ),
            "type": "server_error",
            "code": "insufficient_storage",
            "details": {
                "required_bytes": required_bytes,
                "available_bytes": available_bytes,
            },
        }
    });
    (StatusCode::INSUFFICIENT_STORAGE, Json(body)).into_response()
}

fn backend_error(error: &GatewayError) -> Response {
    if let GatewayError::SlotNotFound(slot_id) = error {
        return not_found(&format!("slot {slot_id} not found"));
    }
    if let GatewayError::SlotInUse { slot_id, in_use } = error {
        return slot_in_use_response(slot_id, *in_use);
    }
    if let GatewayError::AssignmentQuarantined { name, reason } = error {
        // S-63: naming a quarantined persisted Assignment is a
        // structured refusal carrying its quarantine reason.
        let message = redact_log_line(&format!("assignment {name} is quarantined: {reason}"));
        return api_error(
            StatusCode::CONFLICT,
            &message,
            "invalid_request_error",
            "assignment_quarantined",
        );
    }
    // S-11: the message we synthesize from backend error text is
    // scanned; management envelope shape unchanged.
    let message = redact_log_line(&format!("backend unavailable: {error}"));
    api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        &message,
        "server_error",
        "backend_unavailable",
    )
}

fn require_store(state: &GatewayState) -> Result<Store, Response> {
    state.store.clone().ok_or_else(|| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "store not configured",
            "server_error",
            "store_not_configured",
        )
    })
}

fn store_failure(error: &StoreError) -> Response {
    match error {
        StoreError::InvalidBenchmarkMeasurement(field) => api_error(
            StatusCode::BAD_REQUEST,
            &format!("invalid benchmark measurement: {field} must not be NaN"),
            "invalid_request_error",
            "invalid_benchmark_measurement",
        ),
        StoreError::LineupPinnedConflict { name } => api_error(
            StatusCode::CONFLICT,
            &format!(
                "assignment {} is pinned; lineup converge aborted without applying changes",
                redact_log_line(name)
            ),
            "invalid_request_error",
            "lineup_conflict",
        ),
        StoreError::Sqlite(inner) if inner.to_string().contains("FOREIGN KEY") => {
            let message = redact_log_line(&format!("foreign key violation: {error}"));
            api_error(
                StatusCode::BAD_REQUEST,
                &message,
                "invalid_request_error",
                "foreign_key_violation",
            )
        }
        _ => {
            let message = redact_log_line(&format!("store error: {error}"));
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &message,
                "server_error",
                "store_error",
            )
        }
    }
}

/// Response-body bytes captured for the audit `after` snapshot
/// (S-12): mutation responses are small JSON echoes, so the cap
/// is generous headroom, never a truncation path in practice.
const AUDIT_BODY_CAPTURE_LIMIT: usize = 16 * 1024 * 1024;

/// Drains `body` fully, returning `(all_bytes, captured_prefix)`
/// where the prefix is capped at `cap`. The full bytes are what
/// the client receives (verbatim forwarding); the prefix feeds
/// only the audit snapshot parse, which fails closed to `None`
/// when the body exceeded the cap. Errors mid-body surface as
/// the bytes gathered so far (the stream is already consumed;
/// callers here always produce complete in-memory bodies).
async fn tee_capture_body(body: Body, cap: usize) -> (Bytes, Bytes) {
    use futures_util::StreamExt as _;
    let mut all = Vec::new();
    let mut captured: Vec<u8> = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else { break };
        if captured.len() < cap {
            let room = cap - captured.len();
            let take = room.min(chunk.len());
            captured.extend_from_slice(&chunk[..take]);
        }
        all.extend_from_slice(&chunk);
    }
    (Bytes::from(all), Bytes::from(captured))
}

/// Default page size for `GET /api/v1/audit` (S-12).
const DEFAULT_AUDIT_LIMIT: i64 = 200;

/// Maximum page size for `GET /api/v1/audit` (S-12): larger
/// `limit` values clamp to this instead of erroring.
const MAX_AUDIT_LIMIT: i64 = 1_000;

/// What one audited mutation records (S-12): the `actor` label
/// and `request_id` come from the `require_auth`/`RequestId`
/// extensions; `before` is the handler-supplied pre-mutation
/// resource snapshot (`None` for creates and unknown targets).
struct AuditSpec {
    actor: String,
    request_id: Option<String>,
    action: &'static str,
    target: String,
    before: Option<Value>,
}

impl AuditSpec {
    fn new(
        state: &GatewayState,
        actor: Option<&crate::authz::ActorInfo>,
        request_id: Option<&str>,
        action: &'static str,
        target: &str,
        before: Option<Value>,
    ) -> Self {
        // Extension missing (handler reached outside the layered
        // router): fall back to the bind posture, mirroring the
        // tier the middleware would have planted.
        let actor = actor.map_or_else(
            || {
                if is_loopback_bind(&state.bind) {
                    "loopback".to_string()
                } else {
                    "unauthenticated".to_string()
                }
            },
            crate::authz::ActorInfo::actor_string,
        );
        Self {
            actor,
            request_id: request_id.map(str::to_string),
            action,
            target: target.to_string(),
            before,
        }
    }
}

impl AuditSpec {
    /// Builds a spec directly from the handler extensions
    /// (the shared one-liner all 14 mutating handlers use;
    /// `target` is copied, so callers may move their own
    /// binding into the inner future afterwards).
    fn from_extensions(
        state: &GatewayState,
        actor: Option<&Extension<crate::authz::ActorInfo>>,
        request_id: Option<&Extension<crate::RequestId>>,
        action: &'static str,
        target: &str,
        before: Option<Value>,
    ) -> Self {
        Self::new(
            state,
            actor.map(|Extension(info)| info),
            request_id.map(|Extension(id)| id.as_str()),
            action,
            target,
            before,
        )
    }
}

/// The two audit extensions every mutating handler extracts,
/// packed so [`audited`] stays within argument limits.
struct AuditCtx(
    Option<Extension<crate::authz::ActorInfo>>,
    Option<Extension<crate::RequestId>>,
);

/// Builds the [`AuditSpec`] from `ctx` and runs [`with_audit`]
/// (the shared shape of all 14 mutating handlers).
async fn audited<Fut>(
    state: GatewayState,
    ctx: AuditCtx,
    action: &'static str,
    target: String,
    before: Option<Value>,
    map_after: impl FnOnce(&mut Value),
    fut: Fut,
) -> Response
where
    Fut: std::future::Future<Output = Response>,
{
    let AuditCtx(actor, request_id) = ctx;
    let spec = AuditSpec::from_extensions(
        &state,
        actor.as_ref(),
        request_id.as_ref(),
        action,
        &target,
        before,
    );
    with_audit(&state, spec, map_after, fut).await
}

/// Runs one management mutation and records its durable audit row
/// afterwards (S-12; the Hal0 `record_action` precedent: outcome
/// recorded AFTER the body runs, ok and error alike, then the
/// original response propagates unchanged — a failed unload of an
/// unknown `Slot` still answers `404`).
///
/// `after` derivation: on a success status the snapshot is the
/// response payload JSON (the resource's existing echo), first
/// passed through `map_after` (the data-minimization seam:
/// chat-message and prompt snapshots strip body content), then
/// redacted — text-tree scan, then key-name projection (the
/// `list_slots` order). On an error status the row records the
/// envelope's `error.message` (or a fixed status string) through
/// `redact_log_line`, with no `after`. `before` gets the same
/// redaction. An empty `target` is filled from the `after`
/// snapshot's `id`/`alias` (generated-id creates); the stored
/// `target` also passes `redact_log_line`.
///
/// The response body is drained through a tee capture: chunk
/// bytes are forwarded to the client verbatim and in full,
/// while a copy bounded by [`AUDIT_BODY_CAPTURE_LIMIT`] is kept
/// solely to derive the snapshot. If the body exceeds the cap,
/// the copy fills to the cap and the snapshot parse simply
/// fails closed to `None` (the row still records the outcome) —
/// the forwarded response is never truncated or emptied.
///
/// Best-effort sink: with no store configured the record is
/// skipped (debug log — the tests/dev posture every other
/// store-backed endpoint already treats as `503`-only); a failed
/// insert warns and NEVER fails the mutation (the S-01 sink
/// posture).
async fn with_audit<Fut>(
    state: &GatewayState,
    spec: AuditSpec,
    map_after: impl FnOnce(&mut Value),
    fut: Fut,
) -> Response
where
    Fut: std::future::Future<Output = Response>,
{
    let started = Instant::now();
    let response = fut.await;
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let (parts, body) = response.into_parts();
    let success = parts.status.is_success();
    // Tee capture (review hardening): forward every byte
    // verbatim; keep only the first AUDIT_BODY_CAPTURE_LIMIT
    // bytes for the snapshot. Overflow never truncates the
    // forwarded response.
    let (bytes, captured) = tee_capture_body(body, AUDIT_BODY_CAPTURE_LIMIT).await;
    let parsed: Option<Value> = serde_json::from_slice(&captured).ok();
    let (mut after, error_text) = if success {
        (parsed, None)
    } else {
        let message = parsed
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .map_or_else(
                || format!("request failed with status {}", parts.status),
                str::to_string,
            );
        (None, Some(message))
    };
    if let Some(after) = after.as_mut() {
        map_after(after);
        redact_text_tree(after);
        redact_config(after);
    }
    let mut before = spec.before;
    if let Some(before) = before.as_mut() {
        redact_text_tree(before);
        redact_config(before);
    }
    let target = if spec.target.is_empty() {
        after
            .as_ref()
            .and_then(|value| value.get("id").or_else(|| value.get("alias")))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else {
        spec.target.clone()
    };
    let record = AuditRecord {
        id: 0,
        ts_ms: now_ms(),
        actor: spec.actor,
        action: spec.action.to_string(),
        target: redact_log_line(&target),
        outcome: if success { "ok" } else { "error" }.to_string(),
        message: None,
        before_json: before.map(|value| value.to_string()),
        after_json: after.map(|value| value.to_string()),
        error: error_text.map(|text| redact_log_line(&text)),
        duration_ms,
        request_id: spec.request_id,
    };
    match &state.store {
        Some(store) => {
            if let Err(error) = store.insert_audit(&record).await {
                tracing::warn!(
                    action = record.action,
                    target = record.target,
                    error = %error,
                    "failed to write audit row (mutation already applied)"
                );
            }
        }
        None => {
            tracing::debug!(
                action = record.action,
                "skipping audit record: no store configured"
            );
        }
    }
    // S-41 bus: every audited mutation also rides the event bus
    // (payload is the already-redacted record shape).
    state.event_bus.publish(
        "audit",
        if success { "info" } else { "error" },
        json!({
            "ts_ms": record.ts_ms,
            "actor": record.actor,
            "action": record.action,
            "target": record.target,
            "outcome": record.outcome,
            "error": record.error,
            "duration_ms": record.duration_ms,
            "request_id": record.request_id,
        }),
    );
    Response::from_parts(parts, Body::from(bytes))
}

/// Pre-mutation `Slot` snapshot for pin/unload audit rows: the
/// live `Slot` JSON (pinned flag, state, …) when the backend
/// knows the id, else `None` (unknown `Slot` — the failure
/// itself is still audited by the caller).
async fn slot_snapshot_value(state: &GatewayState, slot_id: &str) -> Option<Value> {
    state
        .backend
        .list_slots()
        .await
        .into_iter()
        .find(|slot| slot.id == slot_id)
        .map(|slot| serde_json::to_value(slot).unwrap_or(Value::Null))
}

/// Prompt audit snapshot (S-12 data minimization): identity and
/// timestamps ONLY — the prompt `body`/`system_prompt` are user
/// content and are never copied into the audit table (the same
/// rule as chat-message content).
fn prompt_metadata_json(record: &PromptRecord) -> Value {
    json!({
        "id": record.id,
        "title": record.title,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

async fn existing_prompt_metadata(state: &GatewayState, id: &str) -> Option<Value> {
    let store = state.store.as_ref()?;
    store
        .get_prompt(id)
        .await
        .ok()
        .flatten()
        .map(|record| prompt_metadata_json(&record))
}

async fn existing_chat_value(state: &GatewayState, id: &str) -> Option<Value> {
    let store = state.store.as_ref()?;
    store
        .get_chat(id)
        .await
        .ok()
        .flatten()
        .map(|record| chat_json(&record))
}

async fn existing_benchmark_value(state: &GatewayState, id: &str) -> Option<Value> {
    let store = state.store.as_ref()?;
    store
        .get_benchmark(id)
        .await
        .ok()
        .flatten()
        .map(|record| benchmark_json(&record))
}

/// Removes top-level keys from a response-derived snapshot
/// (the audit data-minimization seam: chat-message `content`
/// and prompt `body`/`system_prompt` never enter the audit
/// table).
fn strip_snapshot_keys(value: &mut Value, keys: &[&str]) {
    if let Value::Object(map) = value {
        for key in keys {
            map.remove(*key);
        }
    }
}

/// Best-effort peek at one string field of a JSON request body
/// (audit target for body-identified creates); empty when
/// absent or unparsable, so target derivation falls back to the
/// response `id`.
fn peek_body_string(body: &Bytes, key: &str) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get(key).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

fn created_json(value: Value) -> Response {
    (StatusCode::CREATED, Json(value)).into_response()
}

fn now_ms() -> i64 {
    super::now_unix_ms()
}

async fn health() -> Json<Value> {
    let has_ui = WebAssets::get("index.html").is_some();
    Json(json!({
        "status": "ok",
        "service": "strixd",
        "version": env!("CARGO_PKG_VERSION"),
        "embedded_ui": has_ui,
    }))
}

/// Request body of the S-28 config endpoints:
/// `{ "patch": { ...dotted settings leaves... } }`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigPatchRequest {
    patch: Value,
}

/// Maps a typed core settings error to the S-10 details shape:
/// `loc` is the dotted leaf path split into segments, and the
/// message is fixed text per case — the core validator's own
/// wording can embed submitted values and never reaches the
/// wire. Owned-elsewhere leaves name the owning route.
fn settings_invalid_response(error: &CoreError) -> Response {
    let CoreError::SettingsInvalid { path, hint, .. } = error else {
        return bad_request_body("invalid settings patch");
    };
    let loc: Vec<String> = if path.is_empty() {
        Vec::new()
    } else {
        path.split('.').map(str::to_string).collect()
    };
    let msg = match hint {
        Some(hint) => format!("field `{path}` is owned elsewhere; use {hint}"),
        None if path.is_empty() => "invalid settings patch".to_string(),
        None => format!("invalid value for `{path}`"),
    };
    bad_request_detailed(
        "invalid settings patch",
        vec![FieldError::new(loc, msg, "validation_error")],
    )
}

/// Maps a config-write failure to its envelope: conflict
/// (`409`, diverging leaf paths in `details`), lock busy
/// (`503 config.lock_busy` + `Retry-After`), anything else a
/// fixed-text `500` (error text can embed file contents).
fn config_write_error_response(error: &ConfigWriteError) -> Response {
    match error {
        ConfigWriteError::Conflict { paths } => {
            let body = json!({
                "error": {
                    "message": "config changed on disk since preview",
                    "type": "invalid_request_error",
                    "code": "config_conflict",
                    "details": { "paths": paths },
                }
            });
            (StatusCode::CONFLICT, Json(body)).into_response()
        }
        ConfigWriteError::LockBusy { .. } => {
            let mut response = api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "config lock busy",
                "server_error",
                "config.lock_busy",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            response
        }
        ConfigWriteError::Io { .. } | ConfigWriteError::Invalid { .. } => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config file could not be read or written",
            "server_error",
            "config_error",
        ),
    }
}

/// `POST /api/v1/config/preview` (S-28): computes the changeset
/// for `patch` WITHOUT applying it. Compute-only — no state
/// change, deliberately NOT audited (only the audited PUT
/// records a mutation). Classified `Management` in S-08's
/// table despite POST.
async fn config_preview(State(state): State<GatewayState>, body: Bytes) -> Response {
    let request: ConfigPatchRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    // Changeset base (S-28): the boot-loaded in-memory config,
    // shared with PUT. PUT passes it to the writer as the
    // expected-before config, so an external edit diverging
    // disk from this base conflicts there (see
    // `update_config_inner`).
    let base = state.config_snapshot();
    match compute_changeset(&base, &request.patch) {
        Ok(changeset) => {
            Json(serde_json::to_value(&changeset).unwrap_or_else(|_| json!({ "changes": [] })))
                .into_response()
        }
        Err(error) => settings_invalid_response(&error),
    }
}

/// `PUT /api/v1/config` (S-28): applies `patch` through the
/// atomic locked writer, so the applied changeset is the same
/// computation preview ran. Audited (`config.update`) like
/// every management mutation. The persisted config becomes
/// the in-memory snapshot used as the next changeset base;
/// restart-required runtime switches stay on their boot
/// values until restart (`requires_restart` says so), while
/// the `mcp.tool_defaults` immediate leaf is also applied to
/// the MCP runtime overlay on the next tool call.
async fn update_config(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    let target = state.config_path.as_ref().map_or_else(
        || "config.toml".to_string(),
        |path| path.display().to_string(),
    );
    let before = serde_json::to_value(state.config_snapshot()).ok();
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "config.update",
        target,
        before,
        |after| {
            // Audit `after` is the applied config, not the
            // whole response envelope.
            if let Some(config) = after.get("config").cloned() {
                *after = config;
            }
        },
        // Sync file IO in a block_on-shaped future: the config
        // file is tiny and the audited tee-capture awaits the
        // future inline (the doctor handler's sync sysfs reads
        // are the same posture).
        async move { update_config_inner(&state, &body) },
    )
    .await
}

fn update_config_inner(state: &GatewayState, body: &Bytes) -> Response {
    let request: ConfigPatchRequest = match parse_json_body(body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let Some(path) = state.config_path.clone() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config file path not configured",
            "server_error",
            "config_not_configured",
        );
    };
    let store = ConfigStore::new(&path);
    // Changeset base = boot-loaded config (the same base
    // preview used). The writer re-reads disk inside its locks
    // and conflicts if an external edit diverged the file
    // from this expected-before base.
    let current = state.config_snapshot();
    let changeset = match compute_changeset(&current, &request.patch) {
        Ok(changeset) => changeset,
        Err(error) => return settings_invalid_response(&error),
    };
    let requires_restart = changeset.requires_restart();
    match store.write_if_unchanged(&current, changeset.merged()) {
        Ok(applied) => {
            let tool_defaults_changed = applied.mcp.tool_defaults != current.mcp.tool_defaults;
            state.set_config_snapshot(applied.clone());
            if tool_defaults_changed {
                state
                    .mcp_runtime()
                    .set_tool_defaults(applied.mcp.tool_defaults.clone());
            }
            Json(json!({
                "config": serde_json::to_value(&applied).unwrap_or(Value::Null),
                "changeset": serde_json::to_value(&changeset).unwrap_or(Value::Null),
                "requires_restart": requires_restart,
            }))
            .into_response()
        }
        Err(error) => config_write_error_response(&error),
    }
}

fn tool_param_bad_request(key: Option<&str>, message: &str) -> Response {
    let loc = key.map_or_else(Vec::new, |key| vec!["params".to_string(), key.to_string()]);
    bad_request_detailed(
        message,
        vec![FieldError::new(loc, message, "validation_error")],
    )
}

fn tool_defaults_entry_json(
    entry: &strixd_core::ToolDefaultsEntry,
    entries: &[strixd_core::ToolDefaultsEntry],
) -> Value {
    let (effective, using_defaults) =
        strixd_core::resolve_tool_params(entry.capability, &entry.model_id, entries);
    json!({
        "capability": entry.capability,
        "model_id": entry.model_id,
        "params": entry.params,
        "effective": effective,
        "using_defaults": using_defaults,
    })
}

/// `GET /api/v1/tool-defaults`: single-source schema for operator
/// UIs plus current per-model defaults and effective resolution.
async fn get_tool_defaults(State(state): State<GatewayState>) -> Response {
    let entries = state.tool_defaults();
    let schema = strixd_core::tool_defaults_schema();
    let defaults: Vec<Value> = entries
        .iter()
        .map(|entry| tool_defaults_entry_json(entry, &entries))
        .collect();
    Json(json!({
        "schema_version": strixd_core::tool_defaults::TOOL_DEFAULTS_SCHEMA,
        "operator_only": true,
        "capabilities": schema.get("capabilities").cloned().unwrap_or(Value::Null),
        "defaults": defaults,
        "note": "Operator-owned per-model tool tuning defaults. MCP/LLM callers cannot supply these params; updates apply to the next tool call without restart.",
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolDefaultsRequest {
    capability: String,
    model_id: String,
    params: Value,
}

fn capability_choices() -> String {
    strixd_core::ToolCapability::ALL
        .iter()
        .map(|capability| capability.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_tool_defaults_request(
    request: ToolDefaultsRequest,
) -> Result<strixd_core::ToolDefaultsEntry, Response> {
    let Some(capability) = strixd_core::ToolCapability::parse(&request.capability) else {
        let message = format!("capability must be one of {}", capability_choices());
        return Err(bad_request_field("capability", &message));
    };
    if request.model_id.is_empty()
        || request.model_id.len() > 128
        || request
            .model_id
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(bad_request_field(
            "model_id",
            "model_id must be a non-empty string without whitespace or control characters, at most 128 bytes",
        ));
    }
    let Some(raw_params) = request.params.as_object() else {
        return Err(tool_param_bad_request(None, "params must be a JSON object"));
    };
    let mut params = std::collections::BTreeMap::new();
    for (key, raw_value) in raw_params {
        let Some(def) = strixd_core::tool_defaults::params_for(capability)
            .iter()
            .find(|def| def.key == key)
        else {
            let allowed = strixd_core::tool_defaults::operator_param_keys(capability);
            let allowed_text = if allowed.is_empty() {
                "(none)".to_string()
            } else {
                allowed.join(", ")
            };
            return Err(tool_param_bad_request(
                Some(key),
                &format!(
                    "unknown param '{key}' for {}; allowed: {allowed_text}",
                    capability.as_str()
                ),
            ));
        };
        let parsed: strixd_core::tool_defaults::ParamValue =
            serde_json::from_value(raw_value.clone()).map_err(|_| {
                tool_param_bad_request(
                    Some(key),
                    &format!("param '{key}' does not match the expected type"),
                )
            })?;
        let coerced = strixd_core::tool_defaults::coerce_param(def, &parsed)
            .map_err(|error| tool_param_bad_request(Some(key), &error.to_string()))?;
        params.insert(key.clone(), coerced);
    }
    let entry = strixd_core::ToolDefaultsEntry {
        capability,
        model_id: request.model_id,
        params,
    };
    entry
        .validate()
        .map_err(|error| tool_param_bad_request(None, &error.to_string()))?;
    Ok(entry)
}

fn sorted_tool_defaults(
    entries: &[strixd_core::ToolDefaultsEntry],
) -> Vec<strixd_core::ToolDefaultsEntry> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|left, right| {
        left.capability
            .as_str()
            .cmp(right.capability.as_str())
            .then_with(|| left.model_id.cmp(&right.model_id))
    });
    sorted
}

/// `POST`/`PUT /api/v1/tool-defaults`: validate one per-model
/// operator defaults entry against the single schema and persist it
/// through the atomic config writer; applies to the next tool call
/// immediately.
async fn upsert_tool_defaults(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    let before = serde_json::to_value(state.tool_defaults()).ok();
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "tool_defaults.update",
        "tool_defaults".to_string(),
        before,
        |_| {},
        async move { upsert_tool_defaults_inner(&state, &body) },
    )
    .await
}

fn upsert_tool_defaults_inner(state: &GatewayState, body: &Bytes) -> Response {
    let request: ToolDefaultsRequest = match parse_json_body(body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let entry = match parse_tool_defaults_request(request) {
        Ok(entry) => entry,
        Err(response) => return response,
    };
    let Some(path) = state.config_path.clone() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config file path not configured",
            "server_error",
            "config_not_configured",
        );
    };
    let current = state.config_snapshot();
    let mut entries = state.tool_defaults();
    entries.retain(|existing| {
        !(existing.capability == entry.capability && existing.model_id == entry.model_id)
    });
    entries.push(entry.clone());
    let entries = sorted_tool_defaults(&entries);
    let entries_value = serde_json::to_value(&entries).unwrap_or(Value::Null);
    let changeset =
        match compute_changeset(&current, &json!({"mcp": {"tool_defaults": entries_value}})) {
            Ok(changeset) => changeset,
            Err(error) => return settings_invalid_response(&error),
        };
    let store = ConfigStore::new(&path);
    match store.write_if_unchanged(&current, changeset.merged()) {
        Ok(_) => {
            state.apply_tool_defaults(&entries);
            Json(json!({
                "entry": tool_defaults_entry_json(&entry, &entries),
                "changeset": serde_json::to_value(&changeset).unwrap_or(Value::Null),
                "requires_restart": changeset.requires_restart(),
            }))
            .into_response()
        }
        Err(error) => config_write_error_response(&error),
    }
}

#[derive(Debug, Deserialize)]
struct ResetToolDefaultsQuery {
    capability: String,
    model_id: String,
}

/// `DELETE /api/v1/tool-defaults?capability=...&model_id=...`:
/// reset one model card back to the schema defaults.
async fn reset_tool_defaults(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Query(query): Query<ResetToolDefaultsQuery>,
) -> Response {
    let before = serde_json::to_value(state.tool_defaults()).ok();
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "tool_defaults.reset",
        "tool_defaults".to_string(),
        before,
        |_| {},
        async move { reset_tool_defaults_inner(&state, &query) },
    )
    .await
}

fn reset_tool_defaults_inner(state: &GatewayState, query: &ResetToolDefaultsQuery) -> Response {
    let Some(capability) = strixd_core::ToolCapability::parse(&query.capability) else {
        let message = format!("capability must be one of {}", capability_choices());
        return bad_request_field("capability", &message);
    };
    let pseudo = strixd_core::ToolDefaultsEntry {
        capability,
        model_id: query.model_id.clone(),
        params: std::collections::BTreeMap::new(),
    };
    if let Err(error) = pseudo.validate() {
        return bad_request_field("model_id", &error.to_string());
    }
    let mut entries = state.tool_defaults();
    let before_len = entries.len();
    entries.retain(|existing| {
        !(existing.capability == capability && existing.model_id == query.model_id)
    });
    let removed = entries.len() != before_len;
    let (effective, using_defaults) =
        strixd_core::resolve_tool_params(capability, &query.model_id, &entries);
    if !removed {
        return Json(json!({
            "removed": false,
            "entry": {
                "capability": capability,
                "model_id": query.model_id,
                "effective": effective,
                "using_defaults": using_defaults,
            },
        }))
        .into_response();
    }
    let Some(path) = state.config_path.clone() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config file path not configured",
            "server_error",
            "config_not_configured",
        );
    };
    let current = state.config_snapshot();
    let entries = sorted_tool_defaults(&entries);
    let entries_value = serde_json::to_value(&entries).unwrap_or(Value::Null);
    let changeset =
        match compute_changeset(&current, &json!({"mcp": {"tool_defaults": entries_value}})) {
            Ok(changeset) => changeset,
            Err(error) => return settings_invalid_response(&error),
        };
    let store = ConfigStore::new(&path);
    match store.write_if_unchanged(&current, changeset.merged()) {
        Ok(_) => {
            state.apply_tool_defaults(&entries);
            Json(json!({
                "removed": true,
                "entry": {
                    "capability": capability,
                    "model_id": query.model_id,
                    "effective": effective,
                    "using_defaults": using_defaults,
                },
                "changeset": serde_json::to_value(&changeset).unwrap_or(Value::Null),
                "requires_restart": changeset.requires_restart(),
            }))
            .into_response()
        }
        Err(error) => config_write_error_response(&error),
    }
}

fn lineup_invalid_response(message: &str) -> Response {
    api_error(
        StatusCode::BAD_REQUEST,
        &redact_log_line(message),
        "invalid_request_error",
        "lineup_invalid",
    )
}

fn binding_error_message(error: &GatewayError) -> String {
    match error {
        GatewayError::Backend(message) => message.clone(),
        other => other.to_string(),
    }
}

/// `GET /api/v1/lineups/export` (S-59): builds the checksummed
/// portable lineup envelope from the active Assignments + Routes.
/// Host-path-bearing overrides refuse to export; the envelope
/// carries no host path fields.
async fn export_lineup(State(state): State<GatewayState>) -> Response {
    let _guard = state.lineup_lock.lock().await;
    let assignments = match state.backend.list_assignments().await {
        Ok(assignments) => assignments,
        Err(error) => return backend_error(&error),
    };
    match build_lineup_bundle(assignments, state.routes_snapshot()) {
        Ok(bundle) => Json(bundle).into_response(),
        Err(error) => lineup_invalid_response(&error.to_string()),
    }
}

/// `POST /api/v1/lineups/plan` (S-59): dry-run plan — parses and
/// verifies the envelope, validates every row, computes the shared
/// plan, and returns the per-row diff WITHOUT touching store,
/// backend or routes. Compute-only, not audited (classified
/// `Management` despite POST, like `config/preview`).
async fn plan_lineup(State(state): State<GatewayState>, body: Bytes) -> Response {
    lineup_request(state, body, false).await
}

/// `POST /api/v1/lineups/converge` (S-59): same plan as dry-run,
/// then persists atomically and converges store/backend/routes.
/// Audited (`lineup.converge`) like every management mutation.
async fn converge_lineup(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "lineup.converge",
        "lineup".to_string(),
        None,
        |_| {},
        lineup_request(state, body, true),
    )
    .await
}

async fn lineup_request(state: GatewayState, body: Bytes, apply: bool) -> Response {
    let Ok(raw) = std::str::from_utf8(&body) else {
        return lineup_invalid_response("envelope body must be UTF-8 JSON");
    };
    let bundle = match LineupBundle::from_json(raw) {
        Ok(bundle) => bundle,
        Err(error) => return lineup_invalid_response(&error.to_string()),
    };
    let _guard = if apply {
        Some(state.lineup_lock.lock().await)
    } else {
        None
    };
    let current_assignments = match state.backend.list_assignments().await {
        Ok(assignments) => assignments,
        Err(error) => return backend_error(&error),
    };
    let current_assignments: BTreeMap<String, Assignment> = current_assignments
        .into_iter()
        .map(|assignment| (assignment.name.clone(), assignment))
        .collect();
    // Stored pinned assignments (including quarantined rows absent
    // from the active map) are planning-protected; reportable only,
    // never added to the active target.
    let mut stored_pinned: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    if let Some(store) = &state.store {
        let records = match store.list_assignments().await {
            Ok(records) => records,
            Err(error) => return store_failure(&error),
        };
        for record in records {
            if !record.pinned {
                continue;
            }
            let before = crate::assignment_from_record(&record)
                .ok()
                .and_then(|assignment| serde_json::to_value(assignment).ok())
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "name": record.name,
                        "recipe_id": record.recipe_id,
                        "pinned": true,
                    })
                });
            stored_pinned.insert(record.name, before);
        }
    }
    let current_routes: BTreeMap<String, Route> = state
        .routes_snapshot()
        .into_iter()
        .map(|route| (route.alias.clone(), route))
        .collect();
    let mut row_validation = Vec::with_capacity(bundle.assignments.len());
    for assignment in &bundle.assignments {
        let result = match assignment.validate() {
            Err(error) => Err(error.to_string()),
            Ok(()) => match state.backend.validate_assignment(assignment.clone()).await {
                Ok(validated) => Ok(validated),
                Err(error) => Err(binding_error_message(&error)),
            },
        };
        row_validation.push(result);
    }
    let plan = compute_lineup_plan_with_protected_pins(
        &current_assignments,
        &current_routes,
        &bundle,
        &row_validation,
        &stored_pinned,
    );
    if apply
        && plan.has_changes()
        && let Err(response) = apply_lineup_plan(&state, &plan).await
    {
        return response;
    }
    let Ok(mut value) = serde_json::to_value(&plan) else {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "lineup plan could not be serialized",
            "server_error",
            "lineup_serialize",
        );
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("dry_run".to_string(), json!(!apply));
    }
    redact_config(&mut value);
    redact_text_tree(&mut value);
    redact_secret_argv(&mut value);
    Json(value).into_response()
}

async fn apply_lineup_plan(state: &GatewayState, plan: &LineupPlan) -> Result<(), Response> {
    let now = now_ms();
    let assignments_upsert: Vec<_> = plan
        .upsert_assignments
        .iter()
        .map(|assignment| crate::assignment_record_from_core(assignment, now))
        .collect();
    let recipe_by_name: HashMap<&str, &str> = plan
        .target_assignments
        .iter()
        .map(|assignment| (assignment.name.as_str(), assignment.recipe_id.as_str()))
        .collect();
    let mut routes_upsert = Vec::with_capacity(plan.upsert_routes.len());
    for route in &plan.upsert_routes {
        let Some(recipe_id) = recipe_by_name.get(route.assignment_name.as_str()) else {
            return Err(backend_error(&GatewayError::Backend(format!(
                "lineup target is missing the assignment for route {}",
                route.alias
            ))));
        };
        let Ok(recipe_ids_json) = serde_json::to_string(&vec![*recipe_id]) else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lineup route could not be serialized",
                "server_error",
                "lineup_serialize",
            ));
        };
        routes_upsert.push(RouteRecord {
            alias: route.alias.clone(),
            recipe_ids_json,
            assignment_name: Some(route.assignment_name.clone()),
            fallback_assignment_names_json: None,
            owns_assignments: false,
            legacy_recipe_ids_json: None,
            created_at: now,
            updated_at: now,
        });
    }
    if let Some(store) = &state.store
        && let Err(error) = store
            .apply_lineup(
                &assignments_upsert,
                &plan.delete_assignments,
                &routes_upsert,
                &plan.delete_routes,
            )
            .await
    {
        return Err(store_failure(&error));
    }
    if let Err(error) = state
        .backend
        .replace_lineup(plan.target_assignments.clone(), plan.target_routes.clone())
        .await
    {
        return Err(backend_error(&error));
    }
    state.set_routes(plan.target_routes.clone());
    Ok(())
}

/// `GET /api/v1/auth/status` (S-08): bind/auth posture for the
/// `WebUI` (which otherwise renders a LAN `401` as a dead page).
///
/// Public by design (classified `Public` in
/// [`crate::authz::ROUTE_CLASSES`] and wired outside the auth
/// layer in `lib.rs`): the payload carries no secrets — only
/// `bind_loopback`, `auth_required` (whether a credential is
/// required from this bind: `false` on loopback, `true` on
/// non-loopback binds, which refuse to start without a
/// credential), and `presented_tier` (see [`crate::authz`] for
/// the tier semantics: a missing or invalid presented key is
/// `unauthenticated`, never a distinct error, and key material
/// is never echoed).
pub(crate) async fn auth_status(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Json<Value> {
    let bind_loopback = is_loopback_bind(&state.bind);
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(super::bearer_token)
        .filter(|token| !token.is_empty())
        .map(ToString::to_string);
    let presented_tier = super::presented_tier_for_state(&state, presented.as_deref()).await;
    Json(json!({
        "bind_loopback": bind_loopback,
        "auth_required": !bind_loopback,
        "presented_tier": presented_tier.as_str(),
    }))
}

// S-11 inventory: the doctor report is sysfs-derived (devices,
// memory, paths) and carries no secret-shaped values today — no
// redaction applied here; revisit if a field ever echoes
// user-supplied text.
pub(crate) async fn doctor(State(state): State<GatewayState>) -> Response {
    // Short synchronous filesystem reads (the same reads the CLI
    // `doctor` command performs); acceptable on a management
    // endpoint and kept off `spawn_blocking` for M9 simplicity.
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    let roots = &state.sysfs_roots;
    let report = strixd_sysfs::doctor(
        &roots.sys,
        &roots.dev,
        &roots.opt,
        &roots.proc_status,
        &roots.group,
        &path_dirs,
        state.config_snapshot().tier_store.nvme_tier_dir.as_deref(),
    );
    Json(report).into_response()
}

async fn telemetry_stream(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
) -> Response {
    let interval = state.telemetry_interval;
    let sys_root = state.sysfs_roots.sys.clone();
    // S-40: streams authenticated with a store API key register
    // for immediate revocation on rotate/delete; the 30s ticker
    // revalidates the key row (2-error forgiveness).
    let (fingerprint, key_id) = match &actor {
        Some(Extension(info))
            if matches!(
                info.tier,
                crate::authz::PresentedTier::ApiKey | crate::authz::PresentedTier::ApiKeyAdmin
            ) =>
        {
            (info.fingerprint.clone(), info.key_id.clone())
        }
        _ => (None, None),
    };
    let revoke_rx = fingerprint
        .as_deref()
        .map(|fp| state.stream_registry.register(fp));
    let initial = TelemetryStreamState {
        sys_root,
        interval,
        revoke_rx,
        finished: false,
        store: state.store.clone(),
        key_id,
        fingerprint,
        error_count: 0,
        last_check: Instant::now(),
    };
    // `read_telemetry` is a short synchronous `sysfs` read per
    // tick; on a host without an AMD card it yields an all-`None`
    // snapshot, never a panic, so the stream simply ticks on.
    let stream =
        futures_util::stream::unfold(initial, |st| async move { pull_telemetry(st).await });
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Some(headers) = builder.headers_mut() {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build telemetry stream",
            "server_error",
            "stream_error",
        )
    })
}

struct TelemetryStreamState {
    sys_root: PathBuf,
    interval: Duration,
    revoke_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    finished: bool,
    store: Option<Store>,
    key_id: Option<String>,
    fingerprint: Option<String>,
    error_count: u32,
    last_check: Instant,
}

/// SSE revocation frame (S-40), yielded once before the stream ends.
fn revoked_frame() -> Bytes {
    Bytes::from("event: revoked\ndata: {\"reason\":\"key_revoked\"}\n\n")
}

async fn pull_telemetry(
    mut st: TelemetryStreamState,
) -> Option<(
    Result<Bytes, Box<dyn std::error::Error + Send + Sync>>,
    TelemetryStreamState,
)> {
    if st.finished {
        return None;
    }
    if let Some(rx) = st.revoke_rx.as_mut()
        && rx.try_recv().is_ok()
    {
        st.finished = true;
        return Some((Ok(revoked_frame()), st));
    }
    if st.last_check.elapsed() >= STREAM_REVALIDATE_INTERVAL
        && stream_key_revoked(
            st.store.as_ref(),
            st.key_id.as_ref(),
            st.fingerprint.as_ref(),
            &mut st.error_count,
        )
        .await
    {
        st.finished = true;
        return Some((Ok(revoked_frame()), st));
    }
    if st.last_check.elapsed() >= STREAM_REVALIDATE_INTERVAL {
        st.last_check = Instant::now();
    }
    // Sleep on the tick, but wake immediately on revocation
    // (S-40: revoked frame ≤1s after rotate).
    match &mut st.revoke_rx {
        Some(rx) => {
            tokio::select! {
                biased;
                revoked = rx => {
                    if revoked.is_ok() {
                        st.finished = true;
                        return Some((Ok(revoked_frame()), st));
                    }
                }
                () = tokio::time::sleep(st.interval) => {}
            }
        }
        None => tokio::time::sleep(st.interval).await,
    }
    let snapshot = strixd_sysfs::read_telemetry(&st.sys_root);
    let payload = serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_string());
    let chunk = Bytes::from(format!("data: {payload}\n\n"));
    Some((Ok(chunk), st))
}

/// Revalidate a stream's store key (S-40): `true` when the key
/// is gone, disabled, or its hash rotated away from the
/// connected fingerprint. Lookup errors forgive once (revoke
/// at the second consecutive error).
async fn stream_key_revoked(
    store: Option<&Store>,
    key_id: Option<&String>,
    fingerprint: Option<&String>,
    error_count: &mut u32,
) -> bool {
    let (Some(store), Some(key_id), Some(fingerprint)) = (store, key_id, fingerprint) else {
        return false;
    };
    match store.get_api_key(key_id).await {
        Ok(Some(record)) => {
            *error_count = 0;
            record.disabled || crate::key_fingerprint(&record.key_hash) != *fingerprint
        }
        Ok(None) => true,
        Err(error) => {
            *error_count += 1;
            if *error_count >= 2 {
                tracing::warn!(
                    key_id = %key_id,
                    error = %error,
                    "stream key revalidation failed twice; revoking stream"
                );
                true
            } else {
                false
            }
        }
    }
}

const STREAM_REVALIDATE_INTERVAL: Duration = Duration::from_secs(30);

/// Query parameters for `GET /api/v1/events` (S-41).
#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    epoch: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    severity: Option<String>,
}

/// `GET /api/v1/events` (S-41): the single-bus SSE surface.
/// First frame is `event: epoch`; then replay (`?since=` —
/// exactly the retained events with `id > since`, or
/// `event: reset` when the cursor is stale or the `epoch`
/// mismatches) followed by live delivery. `?type=`/`?severity=`
/// take comma lists. Store-key streams are revocable like the
/// legacy streams (immediate + 30s revalidation).
async fn events_stream(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let bus = state.event_bus.clone();
    let filters = crate::sse_bus::parse_filters(query.kind.as_deref(), query.severity.as_deref());
    let sub = bus.subscribe(filters.clone());
    let epoch = bus.epoch().to_string();
    let (fingerprint, key_id) = match &actor {
        Some(Extension(info))
            if matches!(
                info.tier,
                crate::authz::PresentedTier::ApiKey | crate::authz::PresentedTier::ApiKeyAdmin
            ) =>
        {
            (info.fingerprint.clone(), info.key_id.clone())
        }
        _ => (None, None),
    };
    let revoke_rx = fingerprint
        .as_deref()
        .map(|fp| state.stream_registry.register(fp));

    let since: Option<u64> = match query.since.as_deref() {
        None => None,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(value) => Some(value),
            Err(_) => {
                return bad_request_field("since", "since must be a non-negative integer event id");
            }
        },
    };
    let epoch_mismatch = query.epoch.as_deref().is_some_and(|given| given != epoch);
    let replay = match since {
        Some(cursor) if !epoch_mismatch => bus.replay_since(cursor, &filters),
        _ => Some(Vec::new()),
    };
    let reset_reason = if epoch_mismatch {
        Some("epoch_mismatch")
    } else if since.is_some() && replay.is_none() {
        Some("stale_since")
    } else {
        None
    };

    let mut pending: std::collections::VecDeque<Bytes> = std::collections::VecDeque::new();
    // Epoch frames first, always, before any replay/live data.
    pending.push_back(crate::sse_bus::epoch_frame(&epoch));
    let replay_events = replay.unwrap_or_default();
    let replay_cursor = replay_events.iter().map(|e| e.id).max().unwrap_or(0);
    pending.extend(replay_events.iter().map(crate::sse_bus::format_event));
    let initial = EventsStreamState {
        sub,
        pending,
        reset_reason: reset_reason.map(str::to_string),
        epoch,
        finished: false,
        revoke_rx,
        store: state.store.clone(),
        key_id,
        fingerprint,
        error_count: 0,
        last_check: Instant::now(),
        delivered_cursor: since.unwrap_or(0).max(replay_cursor),
        keepalive_at: Instant::now() + crate::sse_bus::BUS_KEEPALIVE,
    };
    let stream = futures_util::stream::unfold(initial, |st| async move { pull_events(st).await });
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Some(headers) = builder.headers_mut() {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        headers.insert(
            header::HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
    }
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build events stream",
            "server_error",
            "stream_error",
        )
    })
}

struct EventsStreamState {
    sub: crate::sse_bus::Subscription,
    pending: std::collections::VecDeque<Bytes>,
    reset_reason: Option<String>,
    epoch: String,
    finished: bool,
    revoke_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    store: Option<Store>,
    key_id: Option<String>,
    fingerprint: Option<String>,
    error_count: u32,
    last_check: Instant,
    /// Highest event id already delivered to this client
    /// (S-41 review): replay and live queues both skip events
    /// at/below the cursor, so subscribe-then-replay overlap
    /// and ahead-of-bus cursors cannot duplicate or regress.
    delivered_cursor: u64,
    /// Separate 15s keep-alive deadline (S-41 review): never
    /// inherits the legacy telemetry poll cadence.
    keepalive_at: Instant,
}

enum EventsWaitOutcome {
    Published,
    Revoked,
    KeepAlive,
}

/// Next live event past the delivery cursor (S-41 review
/// dedup): gap frames always pass; data events at/below the
/// cursor were already delivered via replay or live.
fn next_live_event(st: &mut EventsStreamState) -> Option<Bytes> {
    while let Some(event) = st.sub.poll_next() {
        if event.kind == "events.gap" || event.id > st.delivered_cursor {
            if event.kind != "events.gap" {
                st.delivered_cursor = event.id;
            }
            return Some(crate::sse_bus::format_event(&event));
        }
    }
    None
}

async fn pull_events(
    mut st: EventsStreamState,
) -> Option<(
    Result<Bytes, Box<dyn std::error::Error + Send + Sync>>,
    EventsStreamState,
)> {
    if st.finished {
        return None;
    }
    if let Some(frame) = st.pending.pop_front() {
        return Some((Ok(frame), st));
    }
    if let Some(reason) = st.reset_reason.take() {
        st.finished = true;
        return Some((Ok(crate::sse_bus::reset_frame(&reason, &st.epoch)), st));
    }
    if let Some(rx) = st.revoke_rx.as_mut()
        && rx.try_recv().is_ok()
    {
        st.finished = true;
        return Some((Ok(revoked_frame()), st));
    }
    if st.last_check.elapsed() >= STREAM_REVALIDATE_INTERVAL {
        st.last_check = Instant::now();
        if stream_key_revoked(
            st.store.as_ref(),
            st.key_id.as_ref(),
            st.fingerprint.as_ref(),
            &mut st.error_count,
        )
        .await
        {
            st.finished = true;
            return Some((Ok(revoked_frame()), st));
        }
    }
    if let Some(frame) = next_live_event(&mut st) {
        return Some((Ok(frame), st));
    }
    // Idle until publish, the separate 15s keep-alive deadline,
    // or revocation — whichever fires first; revocation is
    // re-checked before any post-wait delivery (S-41 review).
    let wake = st.sub.wake.clone();
    let keepalive_wait = st.keepalive_at.saturating_duration_since(Instant::now());
    let outcome = if let Some(rx) = st.revoke_rx.as_mut() {
        tokio::select! {
            biased;
            revoked = rx => {
                if revoked.is_ok() {
                    EventsWaitOutcome::Revoked
                } else {
                    EventsWaitOutcome::Published
                }
            }
            () = async {
                loop {
                    if wake.take() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => EventsWaitOutcome::Published,
            () = tokio::time::sleep(keepalive_wait) => EventsWaitOutcome::KeepAlive,
        }
    } else {
        tokio::select! {
            biased;
            () = async {
                loop {
                    if wake.take() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => EventsWaitOutcome::Published,
            () = tokio::time::sleep(keepalive_wait) => EventsWaitOutcome::KeepAlive,
        }
    };
    match outcome {
        EventsWaitOutcome::Revoked => {
            st.finished = true;
            Some((Ok(revoked_frame()), st))
        }
        EventsWaitOutcome::Published => {
            // Revocation may have landed during the wait (e.g.
            // the rotate audit publish woke us): check before
            // delivering anything queued behind it.
            if let Some(rx) = st.revoke_rx.as_mut()
                && rx.try_recv().is_ok()
            {
                st.finished = true;
                return Some((Ok(revoked_frame()), st));
            }
            if let Some(frame) = next_live_event(&mut st) {
                return Some((Ok(frame), st));
            }
            // Spurious wake (filtered publish): keep-alive now.
            st.keepalive_at = Instant::now() + crate::sse_bus::BUS_KEEPALIVE;
            Some((Ok(Bytes::from(": keep-alive\n\n")), st))
        }
        EventsWaitOutcome::KeepAlive => {
            st.keepalive_at = Instant::now() + crate::sse_bus::BUS_KEEPALIVE;
            Some((Ok(Bytes::from(": keep-alive\n\n")), st))
        }
    }
}

/// Converts one persisted `failed` slot row into the core `Slot`
/// shape merged into `GET /api/v1/slots` (S-77): the additive
/// `failure_reason` rides the core field, the state is `Failed`,
/// and live-process fields (pid, counters) stay empty. Rows whose
/// persisted engine name is not a known `Engine` are skipped
/// (warn-logged by the caller) — the gateway only ever writes the
/// five canonical names, so an unknown name means a foreign or
/// corrupt row, never a displayable `Slot`.
fn failed_slot_from_record(record: &SlotRecord) -> Option<Slot> {
    let engine = match record.engine.as_str() {
        "libosmos" => Engine::Libosmos,
        "project-maya" => Engine::ProjectMaya,
        "gufo" => Engine::Gufo,
        "crucible-strix-halo" => Engine::CrucibleStrixHalo,
        "llama-cpp" => Engine::LlamaCpp,
        _ => return None,
    };
    Some(Slot {
        id: record.id.clone(),
        recipe_id: record.recipe_id.clone(),
        engine,
        state: SlotState::Failed,
        pinned: record.pinned,
        estimated_ram_bytes: u64::try_from(record.estimated_ram_bytes).unwrap_or(0),
        pid: None,
        last_used_at_unix_ms: record.last_used_at_unix_ms,
        stalled: false,
        requests_served: 0,
        requests_failed: 0,
        last_ttft_ms: None,
        failure_reason: record.failure_reason.clone(),
    })
}

/// Persisted `failed` slots for the slots DTO (S-77): rows in
/// state `failed` whose id is not currently live, in store order
/// (`created_at`, `id`). Without a store (or on a store read
/// failure) this degrades to no merged rows — the live list is
/// still served — but never fabricates failed slots.
async fn persisted_failed_slots(state: &GatewayState, live_ids: &[String]) -> Vec<Slot> {
    let Some(store) = &state.store else {
        return Vec::new();
    };
    match store.list_slots().await {
        Ok(records) => records
            .iter()
            .filter(|record| {
                record.state == "failed" && !live_ids.iter().any(|id| id == &record.id)
            })
            .filter_map(|record| {
                let slot = failed_slot_from_record(record);
                if slot.is_none() {
                    tracing::warn!(
                        slot_id = %record.id,
                        engine = %record.engine,
                        "skipping persisted failed slot with unknown engine",
                    );
                }
                slot
            })
            .collect(),
        Err(error) => {
            tracing::warn!(error = %error, "failed to list persisted slots for failed merge");
            Vec::new()
        }
    }
}

pub(crate) async fn list_slots(State(state): State<GatewayState>) -> Response {
    // S-05 additive envelope: live `Slot`s under `slots`
    // (each carrying the additive `stalled` flag when hung) plus
    // retained dead-`Slot` tombstones under `tombstones`.
    // S-37 DTO enrichment: each live slot also carries `users`
    // (in-flight count; `null` = degraded/unknown, never a
    // fabricated zero) — counters ride the `Slot` itself.
    // S-77: persisted `failed` Slots (e.g. boot-reconciled
    // `daemon_restart` rows) merge after the live ones, carrying
    // `failure_reason`; every entry also carries `breaker`
    // (crash-loop state for its id, `null` = no recorded load
    // failures — unknown, never rendered as a healthy claim).
    let mut slots = state.backend.list_slots().await;
    let live_ids: Vec<String> = slots.iter().map(|slot| slot.id.clone()).collect();
    slots.extend(persisted_failed_slots(&state, &live_ids).await);
    let breakers: HashMap<String, Value> = state
        .backend
        .crash_loop_states()
        .await
        .into_iter()
        .map(|breaker| {
            let id = breaker.slot_id.clone();
            (id, serde_json::to_value(breaker).unwrap_or(Value::Null))
        })
        .collect();
    let tombstones = state.backend.tombstones().await;
    let mut slots_value = serde_json::to_value(&slots).unwrap_or(Value::Array(Vec::new()));
    if let Some(array) = slots_value.as_array_mut() {
        for (index, slot) in slots.iter().enumerate() {
            let users = state.backend.in_use_count(&slot.id).await;
            if let Some(entry) = array.get_mut(index).and_then(Value::as_object_mut) {
                entry.insert("users".to_string(), json!(users));
                let breaker = breakers.get(&slot.id).cloned().unwrap_or(Value::Null);
                entry.insert("breaker".to_string(), breaker);
                let liveness = state.liveness.slot_view(&slot.id);
                if liveness.device_lost {
                    entry.insert("device_lost".to_string(), json!(true));
                }
                if liveness.wedged {
                    entry.insert("wedged".to_string(), json!(true));
                }
            }
        }
    }
    let tombstones_value = serde_json::to_value(&tombstones).unwrap_or(Value::Array(Vec::new()));
    // S-11: tombstone `last_error` is free text from a dead `Slot` —
    // text-scan string values first (secret under an innocent key),
    // then key-name projection.
    let mut value = json!({
        "slots": slots_value,
        "tombstones": tombstones_value,
    });
    redact_text_tree(&mut value);
    redact_config(&mut value);
    Json(value).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinRequest {
    pinned: bool,
}

async fn pin_slot(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let before = slot_snapshot_value(&state, &id).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "slot.pin",
        id.clone(),
        before,
        |_| {},
        pin_slot_inner(state, id, body),
    )
    .await
}

async fn pin_slot_inner(state: GatewayState, id: String, body: Bytes) -> Response {
    let request: PinRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    // Serialize with lineup converge (shared lineup-mutation boundary):
    // a pin writes both the Slot and its Assignment's persistent intent.
    let _guard = state.lineup_lock.lock().await;
    match state.backend.pin_slot(&id, request.pinned).await {
        Ok(true) => Json(json!({ "id": id, "pinned": request.pinned })).into_response(),
        Ok(false) => not_found(&format!("slot {id} not found")),
        Err(error) => backend_error(&error),
    }
}

async fn unload_slot(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
) -> Response {
    let before = slot_snapshot_value(&state, &id).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "slot.unload",
        id.clone(),
        before,
        |_| {},
        unload_slot_inner(state, id),
    )
    .await
}

async fn unload_slot_inner(state: GatewayState, id: String) -> Response {
    // In-use drain guard (PB-09/MB-06): never tear down a Slot with
    // in-flight requests. Refuse with 409 `slot_in_use` and the live
    // count; the operator retries once the drain completes (or the
    // request count is unknown/degraded -> backend decides).
    if let Some(in_use) = state.backend.in_use_count(&id).await
        && in_use > 0
    {
        return slot_in_use_response(&id, in_use);
    }
    match state.backend.unload_slot(&id).await {
        Ok(true) => {
            state.liveness.clear_slot(&id);
            Json(json!({ "id": id, "unloaded": true })).into_response()
        }
        Ok(false) => not_found(&format!("slot {id} not found")),
        Err(error) => backend_error(&error),
    }
}

/// Query selector for the two explicit slot-log representations
/// (issue #251): omitted/`sse` keeps the open-ended SSE stream;
/// `json` answers one finite `{slot_id, lines}` snapshot.
#[derive(Debug, Deserialize)]
struct SlotLogsQuery {
    format: Option<String>,
}

/// Per-`Slot` log lines. Default (or `?format=sse`): SSE stream that
/// emits the current snapshot, then polls the backend (adapter-funded
/// interval) for new lines until the client disconnects (stream drop
/// cancels the unfold future). `?format=json`: finite one-shot
/// snapshot `{slot_id, lines}` for pollers such as the `WebUI`.
/// Unknown slots 404 BEFORE either response starts; log lines are
/// redacted on read in both modes.
async fn slot_logs(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    Path(id): Path<String>,
    Query(query): Query<SlotLogsQuery>,
) -> Response {
    let snapshot = match query.format.as_deref() {
        None | Some("sse") => false,
        Some("json") => true,
        Some(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "unsupported logs format; use format=json for a snapshot or omit for SSE",
                "invalid_request_error",
                "invalid_format",
            );
        }
    };
    let first = match state.backend.slot_logs(&id).await {
        Ok(lines) => lines,
        Err(error) => return backend_error(&error),
    };
    if snapshot {
        return Json(log_snapshot_payload(&id, &first)).into_response();
    }
    // S-40: same revocation registration as the telemetry stream.
    let (fingerprint, key_id) = match &actor {
        Some(Extension(info))
            if matches!(
                info.tier,
                crate::authz::PresentedTier::ApiKey | crate::authz::PresentedTier::ApiKeyAdmin
            ) =>
        {
            (info.fingerprint.clone(), info.key_id.clone())
        }
        _ => (None, None),
    };
    let revoke_rx = fingerprint
        .as_deref()
        .map(|fp| state.stream_registry.register(fp));
    let initial = LogStreamState {
        backend: std::sync::Arc::clone(&state.backend),
        slot_id: id,
        seen: first.len(),
        pending: std::collections::VecDeque::from(first),
        poll_interval: state.telemetry_interval,
        done: false,
        revoke_rx,
        store: state.store.clone(),
        key_id,
        fingerprint,
        error_count: 0,
        last_check: Instant::now(),
    };
    let stream =
        futures_util::stream::unfold(initial, |state| async move { pull_log_lines(state).await });
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        )
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    let _ = builder.headers_mut();
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        backend_error(&GatewayError::InvalidConfig("invalid log stream".into()))
    })
}

struct LogStreamState {
    backend: std::sync::Arc<dyn crate::SlotBackend>,
    slot_id: String,
    seen: usize,
    pending: std::collections::VecDeque<String>,
    poll_interval: Duration,
    done: bool,
    revoke_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    store: Option<Store>,
    key_id: Option<String>,
    fingerprint: Option<String>,
    error_count: u32,
    last_check: Instant,
}

/// One finite log snapshot (`?format=json`): `{slot_id, lines}`.
/// S-11: redacts every line through the same read choke point as the
/// SSE frames so secrets never reach the wire in either mode.
fn log_snapshot_payload(slot_id: &str, lines: &[String]) -> Value {
    let redacted: Vec<String> = lines.iter().map(|line| redact_log_line(line)).collect();
    json!({"slot_id": slot_id, "lines": redacted})
}

/// One SSE log frame: `data: {"slot_id":...,"line":...}`.
/// S-11: `Slot` log lines are `Engine` stdout and may carry
/// environment values or keys — redact on READ here (and in
/// [`log_snapshot_payload`]), the single choke point covering both
/// the initial snapshot and polled lines.
fn log_line_payload(slot_id: &str, line: &str) -> String {
    format!(
        "data: {}\n\n",
        serde_json::json!({"slot_id": slot_id, "line": redact_log_line(line)})
    )
}

async fn pull_log_lines(
    mut state: LogStreamState,
) -> Option<(
    Result<Bytes, Box<dyn std::error::Error + Send + Sync>>,
    LogStreamState,
)> {
    if state.done {
        return None;
    }
    // S-40: revocation preempts queued lines; the ticker
    // revalidates the store key every 30s (2-error forgiveness).
    if let Some(rx) = state.revoke_rx.as_mut()
        && rx.try_recv().is_ok()
    {
        state.done = true;
        return Some((Ok(revoked_frame()), state));
    }
    if state.last_check.elapsed() >= STREAM_REVALIDATE_INTERVAL {
        state.last_check = Instant::now();
        if stream_key_revoked(
            state.store.as_ref(),
            state.key_id.as_ref(),
            state.fingerprint.as_ref(),
            &mut state.error_count,
        )
        .await
        {
            state.done = true;
            return Some((Ok(revoked_frame()), state));
        }
    }
    if let Some(line) = state.pending.pop_front() {
        return Some((
            Ok(Bytes::from(log_line_payload(&state.slot_id, &line))),
            state,
        ));
    }
    if let Ok(lines) = state.backend.slot_logs(&state.slot_id).await {
        if lines.len() > state.seen {
            state.pending.extend(lines[state.seen..].iter().cloned());
            state.seen = lines.len();
            let line = state.pending.pop_front().expect("just extended");
            return Some((
                Ok(Bytes::from(log_line_payload(&state.slot_id, &line))),
                state,
            ));
        }
        // No new lines (or ring trimmed): emit heartbeat comment,
        // waking immediately if the stream key was revoked.
        match &mut state.revoke_rx {
            Some(rx) => {
                tokio::select! {
                    biased;
                    revoked = rx => {
                        if revoked.is_ok() {
                            state.done = true;
                            return Some((Ok(revoked_frame()), state));
                        }
                    }
                    () = tokio::time::sleep(state.poll_interval) => {}
                }
            }
            None => tokio::time::sleep(state.poll_interval).await,
        }
        return Some((Ok(Bytes::from(": keep-alive\n\n")), state));
    }
    state.done = true;
    None
}

pub(crate) async fn list_recipes(State(state): State<GatewayState>) -> Response {
    // S-11 (LOW5): recipe echoes carry free-text arrays
    // (`launch.extra_args` can hold `--api-key …`, artifact `source`
    // a URL with userinfo) under innocent key names — text-scan
    // string values in addition to key-name projection.
    let kits = state.backend.kits().await;
    let recipes_value =
        serde_json::to_value(state.backend.recipes().await).unwrap_or(Value::Array(Vec::new()));
    // S-60: build the envelope BEFORE redaction so kit id
    // strings pass the same text scan as recipe rows; wrap
    // only when kits exist so pre-kits consumers keep the
    // bare-array shape untouched.
    let mut value = if kits.is_empty() {
        recipes_value
    } else {
        json!({
            "recipes": recipes_value,
            "kits": serde_json::to_value(&kits).unwrap_or(Value::Array(Vec::new())),
        })
    };
    redact_text_tree(&mut value);
    redact_config(&mut value);
    redact_secret_argv(&mut value);
    Json(value).into_response()
}

/// S-11 (LOW5): argv arrays split a flag and its value into separate
/// string elements (`["--api-key", "SECRET"]`), which per-string
/// text scanning cannot see together. Mask the element following a
/// secret-flag element (no `=` in the flag element; `--flag=value`
/// single elements are already handled by the text scan).
pub(crate) fn redact_secret_argv(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                if key == "extra_args"
                    && let Value::Array(args) = entry
                {
                    let mut index = 0;
                    while index < args.len() {
                        let flag = match &args[index] {
                            Value::String(flag) if is_secret_argv_flag(flag) => flag.clone(),
                            _ => {
                                index += 1;
                                continue;
                            }
                        };
                        if let Some((name, _)) = flag.split_once('=') {
                            // Inline `--flag=value` masks everything
                            // after `=` (including spaces/punctuation);
                            // the per-string text scan alone stops at
                            // whitespace.
                            args[index] = Value::String(format!("{name}={MASK}"));
                            index += 1;
                        } else if index + 1 < args.len() {
                            args[index + 1] = Value::String(MASK.to_string());
                            index += 2;
                        } else {
                            index += 1;
                        }
                    }
                } else {
                    redact_secret_argv(entry);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_secret_argv(item);
            }
        }
        _ => {}
    }
}

/// Whether a `--flag` (or `--flag=value`) argv token names a
/// sensitive option; `_` and `-` spellings normalize together.
fn is_secret_argv_flag(flag: &str) -> bool {
    let name = flag.split('=').next().unwrap_or(flag);
    name.starts_with("--")
        && [
            "secret",
            "token",
            "password",
            "pass",
            "api-key",
            "apikey",
            "private-key",
        ]
        .iter()
        .any(|word| name.to_ascii_lowercase().replace('_', "-").contains(word))
}

#[derive(Debug, Deserialize)]
struct RunnersQuery {
    channel: Option<String>,
    engine: Option<String>,
}

async fn list_runners(
    State(state): State<GatewayState>,
    Query(query): Query<RunnersQuery>,
) -> Response {
    if let Some(channel) = &query.channel
        && !matches!(channel.as_str(), "nightly" | "verified")
    {
        return bad_request_field("channel", "channel must be nightly or verified");
    }
    if let Some(engine) = &query.engine {
        let known = [
            Engine::Libosmos,
            Engine::ProjectMaya,
            Engine::Gufo,
            Engine::CrucibleStrixHalo,
            Engine::LlamaCpp,
        ];
        if !known.iter().any(|candidate| candidate.as_str() == engine) {
            // S-10: the submitted engine value is not echoed.
            return bad_request_field("engine", "unknown engine");
        }
    }
    let Some(url) = state.runners_url.clone() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "runners registry not configured",
            "server_error",
            "runners_not_configured",
        );
    };
    let client = if let Some(client) = state.runner_registry_client.clone() {
        client
    } else {
        match RunnerRegistryClient::with_default_client() {
            Ok(client) => client,
            Err(error) => {
                return api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &redact_log_line(&format!("runners client unavailable: {error}")),
                    "server_error",
                    "runners_unavailable",
                );
            }
        }
    };
    let mut manifest = match client.fetch_manifest(&url).await {
        Ok(manifest) => manifest,
        Err(error) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &redact_log_line(&format!("failed to fetch runners manifest: {error}")),
                "server_error",
                "runners_unavailable",
            );
        }
    };
    if let Some(engine) = &query.engine {
        manifest
            .runners
            .retain(|entry| entry.engine.as_str() == engine);
    }
    // Channel filter: explicit `?channel` wins; absent it, the
    // configured default_channel applies (S-01 fix round: the
    // config value was previously stored but never consumed).
    let effective_channel =
        query
            .channel
            .as_deref()
            .unwrap_or(match state.config_snapshot().default_channel {
                Channel::Nightly => "nightly",
                Channel::Verified => "verified",
            });
    manifest.runners.retain(|entry| match effective_channel {
        "verified" => entry.channels.verified.is_some(),
        _ => entry.channels.nightly.is_some(),
    });
    let mut value = serde_json::to_value(&manifest).unwrap_or(Value::Null);
    // S-11 (LOW5): runner URLs are free-text values under innocent
    // keys — text-scan in addition to key-name projection.
    redact_text_tree(&mut value);
    redact_config(&mut value);
    Json(value).into_response()
}

/// Read-time `Route` response shape (S-25 + issue #281): `{alias,
/// assignment_name, recipe_id?, recipe_ids?, legacy_recipe_ids_json?}`
/// where `recipe_id`/`recipe_ids` are joined in chain order from the
/// persisted `Assignment` (omitted when no store/assignment is
/// known). `recipe_ids` (ordered array) is emitted only when the
/// chain has more than one Recipe, preserving the single-Recipe wire
/// shape. The legacy tail field stays present only when set
/// (one-release compatibility mirror).
fn route_response_json(route: &Route, recipe_ids: &[String]) -> Value {
    let mut value = json!({
        "alias": route.alias,
        "assignment_name": route.assignment_name,
    });
    if let Some(recipe_id) = recipe_ids.first() {
        value["recipe_id"] = json!(recipe_id);
    }
    if recipe_ids.len() > 1 {
        value["recipe_ids"] = json!(recipe_ids);
    }
    if let Some(legacy) = &route.legacy_recipe_ids_json {
        value["legacy_recipe_ids_json"] = json!(legacy);
    }
    value
}

/// Ordered recipe ids for one Route's assignment chain, joined from
/// the assignment-name -> recipe-id snapshot (best-effort: missing
/// assignments are skipped).
fn route_recipe_ids(
    route: &Route,
    recipes: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    route
        .assignment_names()
        .into_iter()
        .filter_map(|name| recipes.get(name).cloned())
        .collect()
}

/// Store-only assignment recipe lookup for management read/audit
/// responses (never touches the inference backend worker, which may
/// be blocked on a lineup/gate seam in tests or its own lock).
async fn stored_assignment_recipe_map(
    state: &GatewayState,
) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    if let Some(store) = &state.store
        && let Ok(rows) = store.list_assignments().await
    {
        for row in rows {
            map.insert(row.name, row.recipe_id);
        }
    }
    map
}

/// Redacted route snapshot for audit before/after capture.
async fn route_audit_value(state: &GatewayState, alias: &str) -> Option<Value> {
    let route = state.find_route(alias)?;
    let recipes = stored_assignment_recipe_map(state).await;
    let recipe_ids = route_recipe_ids(&route, &recipes);
    let mut value = route_response_json(&route, &recipe_ids);
    redact_config(&mut value);
    Some(value)
}

pub(crate) async fn list_routes(State(state): State<GatewayState>) -> Response {
    let routes = state.routes_snapshot();
    let recipes = stored_assignment_recipe_map(&state).await;
    let values: Vec<Value> = routes
        .iter()
        .map(|route| {
            let recipe_ids = route_recipe_ids(route, &recipes);
            let mut value = route_response_json(route, &recipe_ids);
            redact_config(&mut value);
            value
        })
        .collect();
    Json(Value::Array(values)).into_response()
}

async fn get_route(State(state): State<GatewayState>, Path(alias): Path<String>) -> Response {
    match state.find_route(&alias) {
        Some(route) => {
            let recipes = stored_assignment_recipe_map(&state).await;
            let recipe_ids = route_recipe_ids(&route, &recipes);
            let mut value = route_response_json(&route, &recipe_ids);
            redact_config(&mut value);
            Json(value).into_response()
        }
        None => not_found(&format!("route {alias} not found")),
    }
}

/// `GET /api/v1/assignments` (S-63 read contract): the active
/// loaded `Assignment`s plus the entries quarantined at load with
/// their reasons — `{assignments: [...], quarantined: [{name,
/// reason}]}`. Both lists are redacted like effective-tune.
async fn list_assignments(State(state): State<GatewayState>) -> Response {
    let active = match state.backend.list_assignments().await {
        Ok(assignments) => assignments,
        Err(error) => return backend_error(&error),
    };
    let quarantined = match state.backend.quarantined_assignments().await {
        Ok(entries) => entries,
        Err(error) => return backend_error(&error),
    };
    let assignments: Vec<Value> = active
        .iter()
        .map(|assignment| serde_json::to_value(assignment).unwrap_or(Value::Null))
        .collect();
    let quarantined: Vec<Value> = quarantined
        .iter()
        .map(|entry| json!({"name": entry.name, "reason": entry.reason}))
        .collect();
    let mut body = json!({
        "assignments": assignments,
        "quarantined": quarantined,
    });
    redact_text_tree(&mut body);
    redact_config(&mut body);
    redact_secret_argv(&mut body);
    Json(body).into_response()
}

/// `GET /api/v1/assignments/{name}/effective-tune` (S-27 read
/// contract): the resolved effective tune for one `Assignment` —
/// flat `Tune` fields plus per-key `sources` provenance and the
/// `restart_required` / `restart_required_keys` marker. `404` when
/// the assignment is unknown; `409` `assignment_quarantined` when
/// it was quarantined at load (S-63).
async fn get_effective_tune(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
) -> Response {
    match state.backend.effective_tune(&name).await {
        Ok(Some(effective)) => {
            let mut value = serde_json::to_value(&effective).unwrap_or(Value::Null);
            redact_text_tree(&mut value);
            redact_config(&mut value);
            redact_secret_argv(&mut value);
            Json(value).into_response()
        }
        Ok(None) => not_found(&format!("assignment {name} not found")),
        Err(error) => backend_error(&error),
    }
}

/// Public JSON shape of one `Tune` snapshot (W2-08/ADR-0007):
/// the active values, the shipped `default` (when the id is in
/// the catalog), and the edit stamps. Redacted like every
/// other management echo (argv secrets included).
fn tune_json(snapshot: &TuneSnapshot) -> Value {
    let mut value = json!({
        "id": snapshot.id,
        "active": serde_json::to_value(&snapshot.active).unwrap_or(Value::Null),
        "default": snapshot.default.as_ref().map(|default| serde_json::to_value(default).unwrap_or(Value::Null)),
        "edited": snapshot.edited,
        "default_updated": snapshot.default_updated,
        "seed_stamp": snapshot.seed_stamp,
        "quarantined": snapshot.quarantined,
    });
    redact_text_tree(&mut value);
    redact_config(&mut value);
    redact_secret_argv(&mut value);
    value
}

/// `GET /api/v1/tunes` (W2-08): every catalog `Tune` with its
/// edit state, sorted by id. Read-only; classified
/// `Management` in [`crate::authz::ROUTE_CLASSES`].
async fn list_tunes(State(state): State<GatewayState>) -> Response {
    let snapshots = state.backend.tunes().await;
    let values: Vec<Value> = snapshots.iter().map(tune_json).collect();
    Json(Value::Array(values)).into_response()
}

/// `GET /api/v1/tunes/{id}` (W2-08): one `Tune` snapshot;
/// `404` when the id is unknown to both catalog and store.
async fn get_tune(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    match state.backend.tunes().await.iter().find(|s| s.id == id) {
        Some(snapshot) => Json(tune_json(snapshot)).into_response(),
        None => not_found(&format!("tune {id} not found")),
    }
}

/// `PUT /api/v1/tunes/{id}` (W2-08): edit a built-in `Tune` in
/// place. The body is the full replacement `Tune` document;
/// identity is immutable (`id`/`schema` must match the shipped
/// Tune), screening (S-07) runs at save. Persist-then-apply
/// under the lineup lock (S-28 write seam): the store row is
/// written first, then the worker applies the edit — a failed
/// apply rolls the row back best-effort. Edit-back to the
/// shipped tuple drops the edit (row returns to unedited,
/// stamp refreshed). Audited (`tune.update`).
async fn update_tune(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let before = state
        .backend
        .tunes()
        .await
        .iter()
        .find(|s| s.id == id)
        .map(tune_json);
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "tune.update",
        id.clone(),
        before,
        |_| {},
        update_tune_inner(state, id, body),
    )
    .await
}

async fn update_tune_inner(state: GatewayState, id: String, body: Bytes) -> Response {
    let submitted: Tune = match parse_json_body(&body) {
        Ok(tune) => tune,
        Err(response) => return response,
    };
    if submitted.id != id {
        return bad_request_field(
            "id",
            "tune id in body must match the path id (renames are refused)",
        );
    }
    if let Err(error) = submitted.validate() {
        return bad_request_body(&redact_log_line(&error.to_string()));
    }
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let _guard = state.lineup_lock.lock().await;
    let snapshots = state.backend.tunes().await;
    let Some(snapshot) = snapshots.iter().find(|s| s.id == id) else {
        return not_found(&format!("tune {id} not found"));
    };
    let Some(default) = snapshot.default.clone() else {
        return not_found(&format!("tune {id} not found in catalog"));
    };
    if submitted.schema != default.schema {
        return bad_request_field("schema", "tune schema must match the shipped Tune");
    }
    let shipped_stamp = default.seed_stamp();
    let now = now_ms();
    let (row, edited) = if submitted == default {
        (
            TuneRecord {
                id: id.clone(),
                tune_json: tune_record_json(&default),
                seed_stamp: shipped_stamp.clone(),
                edited: false,
                created_at: now,
                updated_at: now,
            },
            false,
        )
    } else {
        (
            TuneRecord {
                id: id.clone(),
                tune_json: tune_record_json(&submitted),
                seed_stamp: shipped_stamp.clone(),
                edited: true,
                created_at: now,
                updated_at: now,
            },
            true,
        )
    };
    // Preserve the original created_at on upsert (store
    // precedent): read first, inside the lock.
    let preserved_created_at = match store.get_tune(&id).await {
        Ok(Some(existing)) => existing.created_at,
        Ok(None) => row.created_at,
        Err(error) => return store_failure(&error),
    };
    let mut row = row;
    row.created_at = preserved_created_at;
    if let Err(error) = store.upsert_tune(&row).await {
        return store_failure(&error);
    }
    let applied = if edited {
        state.backend.apply_tune_edit(submitted).await
    } else {
        state.backend.restore_tune(&id).await
    };
    match applied {
        Ok(snapshot) => Json(tune_json(&snapshot)).into_response(),
        Err(error) => {
            // Roll the persisted row back best-effort so disk and
            // memory never disagree about which values are live.
            if let Err(rollback) = store
                .upsert_tune(&TuneRecord {
                    id: id.clone(),
                    tune_json: tune_record_json(&default),
                    seed_stamp: shipped_stamp,
                    edited: false,
                    created_at: preserved_created_at,
                    updated_at: now_ms(),
                })
                .await
            {
                tracing::warn!(
                    error = %rollback,
                    tune = %id,
                    "failed to roll back tune row after apply failure"
                );
            }
            backend_error(&error)
        }
    }
}

/// `POST /api/v1/tunes/{id}/restore` (W2-08): removes the edit
/// and re-stamps to the shipped tuple. Persist-then-apply under
/// the lineup lock; audited (`tune.restore`).
async fn restore_tune(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
) -> Response {
    let before = state
        .backend
        .tunes()
        .await
        .iter()
        .find(|s| s.id == id)
        .map(tune_json);
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "tune.restore",
        id.clone(),
        before,
        |_| {},
        restore_tune_inner(state, id),
    )
    .await
}

async fn restore_tune_inner(state: GatewayState, id: String) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let _guard = state.lineup_lock.lock().await;
    let snapshots = state.backend.tunes().await;
    let Some(snapshot) = snapshots.iter().find(|s| s.id == id) else {
        return not_found(&format!("tune {id} not found"));
    };
    let Some(default) = snapshot.default.clone() else {
        return not_found(&format!("tune {id} not found in catalog"));
    };
    let now = now_ms();
    let preserved_created_at = match store.get_tune(&id).await {
        Ok(Some(existing)) => existing.created_at,
        Ok(None) => now,
        Err(error) => return store_failure(&error),
    };
    let row = TuneRecord {
        id: id.clone(),
        tune_json: tune_record_json(&default),
        seed_stamp: default.seed_stamp(),
        edited: false,
        created_at: preserved_created_at,
        updated_at: now,
    };
    if let Err(error) = store.upsert_tune(&row).await {
        return store_failure(&error);
    }
    match state.backend.restore_tune(&id).await {
        Ok(snapshot) => Json(tune_json(&snapshot)).into_response(),
        Err(error) => backend_error(&error),
    }
}

/// Optional `GET /api/v1/recipes/{id}/fit` query for demand-mapped
/// session accounting (MB-08): `?sessions=N` returns `session_fit`
/// computed by `strixd_core::accounting::fit_sessions`.
#[derive(Debug, Default, Deserialize)]
struct RecipeFitQuery {
    sessions: Option<u64>,
}

/// `GET /api/v1/recipes/{id}/fit` (S-32): advisory fit assessment
/// for one catalog `Recipe` — read-only, never loads or evicts.
/// `verdict` is `fits`/`tight`/`exceeds`/`unknown` (unknown when
/// live counters are unavailable; never `fits` on estimates
/// alone). `404`-shaped backend error when the recipe is not in
/// the catalog the worker loaded. Optional `?sessions=N` adds
/// MB-08 demand-mapped session accounting (`session_fit`).
async fn get_recipe_fit(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    Query(query): Query<RecipeFitQuery>,
) -> Response {
    match state.backend.assess_fit(&id).await {
        Ok(assessment) => {
            let mut body = json!({
                "recipe_id": assessment.recipe_id,
                "verdict": assessment.verdict.as_str(),
                "reason": assessment.reason,
                "need_bytes": assessment.need_bytes,
                "free_bytes": assessment.free_bytes,
                "allocatable_bytes": assessment.allocatable_bytes,
                "demand_bytes": assessment.demand_bytes,
                "memory_source": assessment.memory_source.as_str(),
                "measured_on": assessment.measured_on,
                "context_assumption": assessment.context_assumption,
                "kv_mib_per_1k_tokens": assessment.kv_mib_per_1k_tokens,
                // S-36 advisory (additive): context-envelope verdict
                // + reason when the recipe declares an assumption.
                "context_advisory": assessment.context_advisory.as_ref().map(|advisory| json!({
                    "reason": advisory.reason(),
                    "over_envelope": matches!(advisory, strixd_core::ContextEnvelope::OverEnvelope { .. }),
                })),
            });
            if let Some(sessions) = query.sessions {
                let demand_bytes = assessment.demand_bytes.unwrap_or(0);
                let fit = strixd_core::accounting::fit_sessions(
                    sessions,
                    assessment.need_bytes,
                    demand_bytes,
                    assessment.allocatable_bytes,
                );
                body["session_fit"] = json!({
                    "sessions": sessions,
                    "session_bytes": assessment.need_bytes,
                    "demand_bytes": demand_bytes,
                    "capacity_bytes": assessment.allocatable_bytes,
                    "kind": fit.kind.as_str(),
                    "full_sessions": fit.full_sessions,
                    "cap_bytes": fit.cap_bytes,
                });
            }
            Json(body).into_response()
        }
        Err(error) => backend_error(&error),
    }
}

/// `GET /api/v1/memory` (PB-02): configured/effective memory
/// ceiling, estimated and live-used bytes. Read-only; classified
/// `Management` in [`crate::authz::ROUTE_CLASSES`].
pub(crate) async fn memory_status(State(state): State<GatewayState>) -> Response {
    match state.backend.memory_status().await {
        Ok(status) => Json(status).into_response(),
        Err(error) => backend_error(&error),
    }
}

/// Query parameters for `GET /api/v1/connect`: an optional externally
/// reachable base URL (e.g. the browser's `window.location.origin`
/// behind a reverse proxy). Invalid values are ignored in favour of
/// the bind-derived loopback default.
#[derive(Debug, Deserialize)]
struct ConnectQuery {
    origin: Option<String>,
}

/// `GET /api/v1/connect` (PB-10, MB-06): canonical endpoint discovery
/// and per-model OpenAI/Anthropic/curl snippets derived from the live
/// `Route`/`Assignment`/`Recipe` catalog. Read-only and classified
/// `Management`; secrets never appear (snippets use `$STRIXD_API_KEY`).
async fn connect_info(
    State(state): State<GatewayState>,
    Query(query): Query<ConnectQuery>,
) -> Response {
    let assignments = state.backend.list_assignments().await.unwrap_or_default();
    let recipes = state.backend.recipes().await;
    let routes = state.routes_snapshot();
    let response = crate::connect::build_connect(
        state.bind,
        query.origin.as_deref(),
        &routes,
        &assignments,
        &recipes,
    );
    Json(response).into_response()
}

/// `GET /api/v1/settings/status` (PB-05/PB-06, MB-06): the operator
/// settings status contract without ever returning secret material.
///
/// Reports the live `running_port` versus the on-disk
/// `configured_port`, whether restarting is required for the disk
/// configuration to take effect (`restart_required`), and boolean
/// secret-presence state (never hashes, tokens, or cleartext auth
/// headers). The on-disk config is re-read on each call so an edit
/// made outside the API is visible as `restart_required`.
async fn settings_status(State(state): State<GatewayState>) -> Response {
    let running_bind = state.bind;
    let running_port = running_bind.port();
    let boot_config = state.config_snapshot();
    let (disk_config, config_readable) = match &state.config_path {
        Some(path) => match ConfigStore::new(path).load() {
            Ok(config) => (Some(config), true),
            Err(_) => (None, false),
        },
        None => (None, false),
    };
    let disk_unreadable = state.config_path.is_some() && disk_config.is_none();
    let configured_bind_addr = if disk_unreadable {
        None
    } else {
        Some(
            disk_config
                .as_ref()
                .unwrap_or(&boot_config)
                .bind_addr
                .clone(),
        )
    };
    let configured_port = configured_bind_addr
        .as_deref()
        .and_then(configured_bound_port);
    let disk_differs = disk_config
        .as_ref()
        .is_some_and(|config| config != &boot_config);
    let port_differs = configured_port.is_some_and(|port| port != running_port);
    let restart_required = disk_differs || port_differs || disk_unreadable;
    let store_key_set = match &state.store {
        Some(store) => store
            .list_api_keys()
            .await
            .is_ok_and(|records| records.iter().any(|record| !record.disabled)),
        None => false,
    };
    let bind_loopback = is_loopback_bind(&running_bind);
    Json(json!({
        "config_path": state.config_path.as_ref().map(|path| path.display().to_string()),
        "config_readable": config_readable,
        "running_port": running_port,
        "configured_port": configured_port,
        "restart_required": restart_required,
        "secrets": {
            "ui_token_set": state.ui_token_hash.is_some(),
            "api_key_set": !state.api_keys.is_empty() || store_key_set,
        },
        "auth": {
            "bind_loopback": bind_loopback,
            "auth_required": !bind_loopback,
        },
    }))
    .into_response()
}

/// Best-effort port parse from a `bind_addr` string; `None` when the
/// value is invalid or has no explicit port (an invalid configured
/// bind will refuse to load at next boot).
fn configured_bound_port(bind_addr: &str) -> Option<u16> {
    bind_addr
        .parse::<std::net::SocketAddr>()
        .ok()
        .map(|addr| addr.port())
}

/// `GET /api/v1/models/scan` (PB-08/MB-06): bounded scan of the configured
/// Tier Store roots for local GGUF files, with split-shard grouping,
/// companion pairing (`mmproj`/draft) and honest incomplete-shard notes.
/// Read-only; only configured Tier Store roots are scanned (no arbitrary
/// path query, no symlink following).
async fn scan_local_models(State(state): State<GatewayState>) -> Response {
    let mut roots = vec![state.effective_tier_store.model_dir.clone()];
    if let Some(nvme) = &state.effective_tier_store.nvme_tier_dir {
        roots.push(nvme.clone());
    }
    let scan = strixd_core::scan_roots(&roots);
    Json(serde_json::to_value(scan).unwrap_or(Value::Null)).into_response()
}

/// `GET /api/v1/startup-models` (PB-09/MB-06): the normalized persistent
/// startup auto-load set plus the last boot restore outcomes (primary
/// first; per-entry failures are non-fatal and reported here).
async fn list_startup_models(State(state): State<GatewayState>) -> Response {
    // Prefer the on-disk config when readable so a just-written
    // startup_models list is visible before the restart it requires;
    // fall back to the boot config when no path is configured/readable.
    let disk_config = state
        .config_path
        .as_ref()
        .and_then(|path| ConfigStore::new(path).load().ok());
    let boot_config = state.config_snapshot();
    let source = disk_config.as_ref().unwrap_or(&boot_config);
    let models = crate::startup::ordered_startup_models(&source.startup_models);
    Json(json!({
        "models": models,
        "outcomes": state.startup_outcomes(),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartupModelsRequest {
    models: Vec<strixd_core::StartupModel>,
}

/// `PUT /api/v1/startup-models` (PB-09/MB-06): replaces the persistent
/// startup auto-load set. Normalizes primary/dedup first, validates
/// through the single S-28 changeset seam, then writes atomically via
/// [`ConfigStore`] (restart required; runtime `state.config` unchanged).
async fn update_startup_models(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    let target = state.config_path.as_ref().map_or_else(
        || "startup_models".to_string(),
        |path| path.display().to_string(),
    );
    let before = serde_json::to_value(state.config_snapshot().startup_models).ok();
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "startup_models.update",
        target,
        before,
        |_| {},
        async move { update_startup_models_inner(&state, &body) },
    )
    .await
}

fn update_startup_models_inner(state: &GatewayState, body: &Bytes) -> Response {
    let request: StartupModelsRequest = match parse_json_body(body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let Some(path) = state.config_path.clone() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config file path not configured",
            "server_error",
            "config_not_configured",
        );
    };
    let normalized = strixd_core::normalize_startup_models(&request.models);
    let ordered = crate::startup::ordered_startup_models(&normalized);
    let store = ConfigStore::new(&path);
    // Edit base is the current persisted config, not the boot snapshot:
    // after a successful write the boot snapshot is stale and would make
    // the next add/remove conflict (409). `write_if_unchanged` still
    // performs the atomic compare-under-lock against this base.
    let current = match store.load() {
        Ok(config) => config,
        Err(error) => return config_write_error_response(&error),
    };
    let startup_patch = json!({ "startup_models": normalized });
    let changeset = match compute_changeset(&current, &startup_patch) {
        Ok(changeset) => changeset,
        Err(error) => return settings_invalid_response(&error),
    };
    let requires_restart = changeset.requires_restart();
    match store.write_if_unchanged(&current, changeset.merged()) {
        Ok(applied) => Json(json!({
            "models": ordered,
            "config": serde_json::to_value(&applied).unwrap_or(Value::Null),
            "changeset": serde_json::to_value(&changeset).unwrap_or(Value::Null),
            "requires_restart": requires_restart,
        }))
        .into_response(),
        Err(error) => config_write_error_response(&error),
    }
}

/// Public JSON shape of one API key record (S-40): never the
/// hash; `secret` appears only in create/rotate responses.
fn key_json(record: &ApiKeyRecord, secret: Option<&str>) -> Value {
    let mut value = json!({
        "id": record.id,
        "label": record.label,
        "scopes": record.scopes,
        "fingerprint": crate::key_fingerprint(&record.key_hash),
        "disabled": record.disabled,
        "created_at_unix_ms": record.created_at_unix_ms,
    });
    if let Some(secret) = secret {
        value["secret"] = json!(secret);
    }
    value
}

/// Audit snapshot minimization for key mutations: the secret
/// (and any hash) must never reach the audit table.
fn strip_key_secret(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        object.remove("secret");
        object.remove("key_hash");
    }
}

fn generate_key_secret() -> String {
    format!(
        "{}{}",
        new_record_id().replace('-', ""),
        new_record_id().replace('-', "")
    )
}

fn env_managed_key_refusal(state: &GatewayState, id: &str) -> Option<Response> {
    if state.api_keys.iter().any(|key| key.id == id) {
        Some(bad_request_field(
            "id",
            "env-managed keys cannot be modified via the API; change the environment and restart",
        ))
    } else {
        None
    }
}

/// `GET /api/v1/keys` (S-40): store-backed key inventory —
/// labels/scopes/fingerprints only, never hashes or secrets.
async fn list_keys(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_api_keys().await {
        Ok(records) => {
            let mut value = Value::Array(
                records
                    .iter()
                    .map(|record| key_json(record, None))
                    .collect(),
            );
            redact_text_tree(&mut value);
            redact_config(&mut value);
            Json(value).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

/// `POST /api/v1/keys` body (S-40).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateKeyRequest {
    label: String,
    #[serde(default)]
    scopes: Option<String>,
}

/// `POST /api/v1/keys` (S-40): mint a store-backed key. The
/// plaintext secret is returned exactly once (201); only its
/// SHA-256 hash is persisted, and the audit snapshot strips
/// the secret via `strip_key_secret`.
async fn create_key(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "key.create",
        String::new(),
        None,
        strip_key_secret,
        create_key_inner(state, body),
    )
    .await
}

async fn create_key_inner(state: GatewayState, body: Bytes) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let request: CreateKeyRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let label = request.label.trim().to_string();
    if label.is_empty() {
        return bad_request_field("label", "label must be a non-empty string");
    }
    let scopes = match request.scopes.as_deref() {
        None => strixd_core::KeyScope::Inference,
        Some(raw) => match strixd_core::KeyScope::parse(raw) {
            Some(scope) => scope,
            None => {
                return bad_request_field("scopes", "scopes must be 'inference' or 'admin'");
            }
        },
    };
    let secret = generate_key_secret();
    let record = ApiKeyRecord {
        id: new_record_id(),
        label,
        key_hash: crate::sha256_hex(&secret),
        created_at_unix_ms: Some(now_ms()),
        disabled: false,
        scopes: scopes.as_str().to_string(),
    };
    let config = strixd_core::ApiKeyConfig {
        id: record.id.clone(),
        label: record.label.clone(),
        key_hash: record.key_hash.clone(),
        created_at_unix_ms: record.created_at_unix_ms,
        disabled: false,
        scopes,
    };
    if let Err(error) = config.validate() {
        let message = redact_log_line(&error.to_string());
        return bad_request_field("label", &message);
    }
    match store.insert_api_key(&record).await {
        Ok(_) => (StatusCode::CREATED, Json(key_json(&record, Some(&secret)))).into_response(),
        Err(error) => store_failure(&error),
    }
}

/// `POST /api/v1/keys/{id}/rotate` (S-40): regenerate the
/// secret in place. The old hash stops authenticating
/// immediately (next request `401`) and every live stream
/// authenticated with it is revoked (≤1s). Env-managed keys
/// cannot rotate (`400`); unknown ids `404`.
async fn rotate_key(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
) -> Response {
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "key.rotate",
        id.clone(),
        None,
        strip_key_secret,
        rotate_key_inner(state, id),
    )
    .await
}

async fn rotate_key_inner(state: GatewayState, id: String) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let mut record = match store.get_api_key(&id).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            if let Some(response) = env_managed_key_refusal(&state, &id) {
                return response;
            }
            return not_found(&format!("api key {id} not found"));
        }
        Err(error) => return store_failure(&error),
    };
    let old_fingerprint = crate::key_fingerprint(&record.key_hash);
    let secret = generate_key_secret();
    record.key_hash = crate::sha256_hex(&secret);
    match store.update_api_key(&record).await {
        Ok(true) => {
            state.stream_registry.revoke(&old_fingerprint);
            Json(key_json(&record, Some(&secret))).into_response()
        }
        Ok(false) => not_found(&format!("api key {id} not found")),
        Err(error) => store_failure(&error),
    }
}

/// `DELETE /api/v1/keys/{id}` (S-40): delete a store-backed
/// key and revoke its live streams. Env-managed keys refuse
/// (`400`); unknown ids `404`.
async fn delete_key(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
) -> Response {
    let before = match &state.store {
        Some(store) => match store.get_api_key(&id).await {
            Ok(Some(record)) => Some(key_json(&record, None)),
            _ => None,
        },
        None => None,
    };
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "key.delete",
        id.clone(),
        before,
        strip_key_secret,
        delete_key_inner(state, id),
    )
    .await
}

async fn delete_key_inner(state: GatewayState, id: String) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let record = match store.get_api_key(&id).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            if let Some(response) = env_managed_key_refusal(&state, &id) {
                return response;
            }
            return not_found(&format!("api key {id} not found"));
        }
        Err(error) => return store_failure(&error),
    };
    match store.delete_api_key(&id).await {
        Ok(true) => {
            state
                .stream_registry
                .revoke(&crate::key_fingerprint(&record.key_hash));
            Json(json!({ "id": id, "deleted": true })).into_response()
        }
        Ok(false) => not_found(&format!("api key {id} not found")),
        Err(error) => store_failure(&error),
    }
}

/// `POST /api/v1/routes` body (S-25): either
/// `{alias, assignment_name}` (the assignment must already exist
/// in the store) or the one-release legacy `{alias, recipe_ids}`
/// (an implicit assignment `name := alias, recipe :=
/// recipe_ids[0]` is created; `recipe_ids[1..]` is preserved as
/// the deprecated legacy tail). When both are present,
/// `assignment_name` wins and `recipe_ids` is ignored.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteRequest {
    alias: String,
    #[serde(default)]
    assignment_name: Option<String>,
    #[serde(default)]
    recipe_ids: Option<Vec<String>>,
    /// Optional `Tune` binding for the implicit Assignment created
    /// from `recipe_ids` (S-26/S-27). When omitted, the backend may
    /// default it to the recipe's derived tune id; a slim Recipe
    /// with no resolvable binding is refused before registration.
    #[serde(default)]
    tune_ref: Option<String>,
    /// Optional per-Slot admission cap for the implicit
    /// Assignment (S-30): max concurrent in-flight requests,
    /// absent = unlimited. Ignored when `assignment_name` names
    /// an existing Assignment (its stored cap applies). `0` is
    /// rejected.
    #[serde(default)]
    max_inflight: Option<u32>,
    /// Optional eviction priority tier for the implicit
    /// Assignment (S-31): valid range 0..=255, clamped at this
    /// API edge (core validation stays strict). Lower evicts
    /// first; absent = default tier 50. Ignored when
    /// `assignment_name` names an existing Assignment.
    #[serde(default)]
    priority: Option<i64>,
}

/// Cancellation-safe rollback for the PRE-REGISTRATION phase of
/// `create_route` (claim + persistence, findings 3/9/14/19): if
/// the handler future is cancelled (client disconnect) while
/// that phase is in flight, this guard's `Drop` spawns the
/// detached cleanup that deletes any row this operation may
/// have landed (scoped by the INTENDED `created_at`, recorded
/// before the write so a cancel mid-write still deletes it;
/// a conflicting older row preserved by upsert keeps its
/// earlier `created_at` and is left alone) and only THEN
/// releases the alias claim — a retry therefore 409s until
/// cleanup finishes and can never lose its row to a stale
/// alias-only delete. Once registration starts, the lifecycle
/// task ([`settle_route_registration`]) owns settlement and
/// this guard is disarmed, so cleanup can never run twice.
struct RouteClaimGuard {
    state: GatewayState,
    alias: String,
    store: Option<Store>,
    /// INTENDED `created_at` of this operation's row (set BEFORE
    /// the upsert await, finding 19; `None` until then /
    /// store-less states).
    own_created_at: Option<i64>,
    armed: bool,
    /// Shared lineup-mutation boundary held from claim through
    /// registration/rollback (moved into the detached cleanup on
    /// cancellation so a converge can never interleave).
    mutation_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl RouteClaimGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn take_mutation_guard(&mut self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.mutation_guard.take()
    }
}

impl Drop for RouteClaimGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // NOTE: intentionally NOT removing the in-memory claim
        // here. The detached cleanup below owns claim release
        // AFTER its delete settles (finding 14: hold the claim
        // until cleanup finishes so no retry can slip in and be
        // deleted by alias).
        let state = self.state.clone();
        let alias = self.alias.clone();
        let own_created_at = self.own_created_at;
        let store = self.store.clone();
        let mutation_guard = self.mutation_guard.take();
        tokio::spawn(async move {
            let _mutation_guard = mutation_guard;
            if let Some(store) = store {
                let delete_result = match own_created_at {
                    Some(created_at) => match store.get_route(&alias).await {
                        Ok(Some(stored)) if stored.created_at == created_at => {
                            store.delete_route(&alias).await
                        }
                        Ok(_) => Ok(false),
                        Err(error) => Err(error),
                    },
                    None => Ok(true),
                };
                if let Err(error) = delete_result {
                    tracing::warn!(
                        alias = %alias,
                        error = %error,
                        "failed to roll back persisted route after cancelled create"
                    );
                }
            }
            state.remove_route(&alias);
        });
    }
}

async fn create_route(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    let target = peek_body_string(&body, "alias");
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "route.create",
        target.clone(),
        None,
        |_| {},
        create_route_inner(state, body),
    )
    .await
}

fn fallback_names_json(route: &Route) -> Option<String> {
    if route.fallback_assignment_names.is_empty() {
        None
    } else {
        serde_json::to_string(&route.fallback_assignment_names).ok()
    }
}

/// Persists a newly claimed route (and its implicit assignment
/// chain) before backend registration; records the intended
/// `created_at` on the guard BEFORE the write (finding 19) so a
/// cancel mid-write still scoped-deletes a landed row. No store
/// = memory-only no-op.
#[allow(clippy::too_many_arguments)]
async fn persist_new_route(
    state: &GatewayState,
    route: &Route,
    implicit_assignments: &[Assignment],
    explicit_recipe_id: Option<&str>,
    legacy_full_ids: Option<&Vec<String>>,
    guard: &mut RouteClaimGuard,
) -> Result<(), Response> {
    let Some(store) = &state.store else {
        return Ok(());
    };
    let now = now_ms();
    // S-25/issue #281: persist every implicit chain assignment
    // BEFORE the route (persist-before-register, S-01 pattern);
    // a failure is a 500 `store_failure` and the armed claim
    // guard rolls the in-memory claim back exactly like a
    // route-write failure.
    for assignment in implicit_assignments {
        let record = crate::assignment_record_from_core(assignment, now);
        if let Err(error) = store.upsert_assignment(&record).await {
            tracing::warn!(
                alias = %route.alias,
                error = %error,
                "failed to persist implicit assignment (rolling back registration)"
            );
            return Err(store_failure(&error));
        }
    }
    // Legacy-compatible `recipe_ids_json` column: the full legacy
    // list for implicit creates, `[assignment.recipe]` for
    // explicit ones. Deprecated with the column itself (dropped
    // next release); resolution reads the assignment.
    let full_ids: Vec<String> = match legacy_full_ids {
        Some(ids) => ids.clone(),
        None => explicit_recipe_id
            .map(|id| vec![id.to_string()])
            .unwrap_or_default(),
    };
    // S-10: never interpolate the raw `serde_json` error (it can
    // embed the values being encoded).
    let Ok(recipe_ids_json) = serde_json::to_string(&full_ids) else {
        return Err(bad_request_field("recipe_ids", "invalid recipe_ids"));
    };
    guard.own_created_at = Some(now);
    let record = RouteRecord {
        alias: route.alias.clone(),
        recipe_ids_json,
        assignment_name: Some(route.assignment_name.clone()),
        fallback_assignment_names_json: fallback_names_json(route),
        owns_assignments: route.owns_assignments,
        legacy_recipe_ids_json: route.legacy_recipe_ids_json.clone(),
        created_at: now,
        updated_at: now,
    };
    match store.upsert_route(&record).await {
        Ok(_persisted) => Ok(()),
        Err(error) => {
            tracing::warn!(
                alias = %route.alias,
                error = %error,
                "failed to persist route (rolling back registration)"
            );
            Err(store_failure(&error))
        }
    }
}

/// Normalized route inputs: the `Route` to register, its implicit
/// ordered `Assignment` chain (empty for explicit bindings), and the
/// ordered recipe ids used in responses.
struct NormalizedRoute {
    route: Route,
    implicit_assignments: Vec<Assignment>,
    explicit_recipe_id: Option<String>,
    legacy_full_ids: Option<Vec<String>>,
    recipe_ids: Vec<String>,
}

/// Shared normalization for Route create/update: an explicit
/// `assignment_name` must already exist in the store (400
/// `loc: ["assignment_name"]` otherwise; store-less states cannot
/// check and accept); the `recipe_ids` form derives an ordered
/// implicit Assignment chain (primary name := alias, fallbacks
/// `alias#N`), bounded by `MAX_ROUTE_CHAIN_LEN` with duplicate /
/// cycle rejection. Runs BEFORE any claim/write so a 400 never
/// registers anything.
async fn normalize_explicit_route(
    state: &GatewayState,
    alias: String,
    name: String,
) -> Result<NormalizedRoute, Response> {
    // S-63: referencing a quarantined Assignment is a structured
    // refusal carrying the quarantine reason.
    match state.backend.quarantined_assignments().await {
        Ok(entries) => {
            if let Some(entry) = entries.into_iter().find(|entry| entry.name == name) {
                let message = redact_log_line(&format!(
                    "assignment {} is quarantined: {}",
                    entry.name, entry.reason
                ));
                return Err(api_error(
                    StatusCode::CONFLICT,
                    &message,
                    "invalid_request_error",
                    "assignment_quarantined",
                ));
            }
        }
        Err(error) => return Err(backend_error(&error)),
    }
    let mut explicit_recipe_id = None;
    if let Some(store) = &state.store {
        match store.get_assignment(&name).await {
            Ok(Some(record)) => explicit_recipe_id = Some(record.recipe_id),
            Ok(None) => {
                return Err(bad_request_field(
                    "assignment_name",
                    "assignment_name does not match an existing assignment",
                ));
            }
            Err(error) => return Err(store_failure(&error)),
        }
    }
    let recipe_ids = explicit_recipe_id.iter().cloned().collect();
    Ok(NormalizedRoute {
        route: Route {
            alias,
            assignment_name: name,
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        },
        implicit_assignments: Vec::new(),
        explicit_recipe_id,
        legacy_full_ids: None,
        recipe_ids,
    })
}

async fn normalize_recipe_chain(
    state: &GatewayState,
    alias: String,
    ids: Vec<String>,
    requested_tune_ref: Option<String>,
    max_inflight: Option<u32>,
    priority: Option<i64>,
) -> Result<NormalizedRoute, Response> {
    if ids.len() > strixd_core::MAX_ROUTE_CHAIN_LEN {
        return Err(bad_request_field(
            "recipe_ids",
            &format!(
                "recipe_ids must contain at most {} entries",
                strixd_core::MAX_ROUTE_CHAIN_LEN
            ),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for recipe_id in &ids {
        if !seen.insert(recipe_id) {
            return Err(bad_request_field(
                "recipe_ids",
                "recipe_ids must not repeat a recipe (duplicate/cycle refused)",
            ));
        }
    }
    if max_inflight == Some(0) {
        return Err(bad_request_field(
            "max_inflight",
            "max_inflight must be positive when set (absent = unlimited)",
        ));
    }
    let mut implicit_assignments = Vec::with_capacity(ids.len());
    for (index, recipe_id) in ids.iter().enumerate() {
        let name = if index == 0 {
            alias.clone()
        } else {
            strixd_core::fallback_assignment_name(&alias, index + 1)
        };
        let candidate = Assignment {
            name,
            recipe_id: recipe_id.clone(),
            tune_ref: if index == 0 {
                requested_tune_ref.clone()
            } else {
                None
            },
            execution_mode: None,
            pinned: false,
            priority: priority.map(|priority| priority.clamp(0, 255)),
            overrides: strixd_core::TuneOverrides::default(),
            max_inflight,
        };
        // The primary Assignment inherits Route-level validation
        // (body-level details preserved); derived fallback names are
        // validated here.
        if index > 0
            && let Err(error) = candidate.validate()
        {
            return Err(bad_request_field(
                "recipe_ids",
                &redact_log_line(&error.to_string()),
            ));
        }
        // S-26/S-27: validate the Tune binding against the backend's
        // catalog before accepting the route (400 on unresolvable).
        let validated = match state.backend.validate_assignment(candidate).await {
            Ok(validated) => validated,
            Err(error) => {
                let message = redact_log_line(&error.to_string());
                let field = if index == 0 { "tune_ref" } else { "recipe_ids" };
                return Err(bad_request_field(field, &message));
            }
        };
        implicit_assignments.push(validated);
    }
    let fallback_assignment_names: Vec<String> = implicit_assignments
        .iter()
        .skip(1)
        .map(|assignment| assignment.name.clone())
        .collect();
    let legacy_recipe_ids_json = if ids.len() > 1 {
        serde_json::to_string(&ids[1..]).ok()
    } else {
        None
    };
    Ok(NormalizedRoute {
        route: Route {
            alias: alias.clone(),
            assignment_name: alias,
            fallback_assignment_names,
            owns_assignments: true,
            legacy_recipe_ids_json,
        },
        implicit_assignments,
        explicit_recipe_id: None,
        legacy_full_ids: Some(ids.clone()),
        recipe_ids: ids,
    })
}

async fn normalize_route_binding(
    state: &GatewayState,
    alias: String,
    assignment_name: Option<String>,
    recipe_ids: Option<Vec<String>>,
    requested_tune_ref: Option<String>,
    max_inflight: Option<u32>,
    priority: Option<i64>,
) -> Result<NormalizedRoute, Response> {
    match assignment_name {
        Some(name) => normalize_explicit_route(state, alias, name).await,
        None => match recipe_ids {
            Some(ids) if !ids.is_empty() => {
                normalize_recipe_chain(
                    state,
                    alias,
                    ids,
                    requested_tune_ref,
                    max_inflight,
                    priority,
                )
                .await
            }
            _ => Err(bad_request_field(
                "assignment_name",
                "assignment_name or recipe_ids is required",
            )),
        },
    }
}

async fn normalize_route_request(
    state: &GatewayState,
    request: RouteRequest,
) -> Result<NormalizedRoute, Response> {
    normalize_route_binding(
        state,
        request.alias,
        request.assignment_name,
        request.recipe_ids,
        request.tune_ref,
        request.max_inflight,
        request.priority,
    )
    .await
}

async fn create_route_inner(state: GatewayState, body: Bytes) -> Response {
    let request: RouteRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    // Hold the shared lineup-mutation boundary from validation/claim
    // through backend registration or rollback settlement, so lineup
    // converge snapshots/applies a coherent state.
    let mutation_guard = state.lineup_lock.clone().lock_owned().await;
    let normalized = match normalize_route_request(&state, request).await {
        Ok(normalized) => normalized,
        Err(response) => return response,
    };
    let NormalizedRoute {
        route,
        implicit_assignments,
        explicit_recipe_id,
        legacy_full_ids,
        recipe_ids,
    } = normalized;
    // S-10: core validation failures map to `details` with a
    // body-level loc. The message is the core validator's own
    // text: it names the submitted `Route` alias (the caller's
    // own identifier echoed in its own error — accepted) but
    // never a request body or value dump.
    if let Err(error) = route.validate() {
        let message = error.to_string();
        return bad_request_detailed(&message, vec![FieldError::body_level(message.clone())]);
    }
    // Claim the alias in memory first (409 guard), then persist
    // before broadcasting to the backend: with a store configured,
    // a failed write rolls the in-memory claim back, answers 500,
    // and the route never reaches the scheduler backend. Without
    // a store the route stays memory-only (tests/dev states).
    if !state.insert_route(route.clone()) {
        return api_error(
            StatusCode::CONFLICT,
            &format!("route alias already exists: {}", route.alias),
            "invalid_request_error",
            "route_exists",
        );
    }
    // The guard owns rollback from here on: explicit error paths
    // below still return immediately, and a cancelled future
    // drops the guard mid-await with the same effect.
    let mut guard = RouteClaimGuard {
        state: state.clone(),
        alias: route.alias.clone(),
        store: state.store.clone(),
        own_created_at: None,
        armed: true,
        mutation_guard: Some(mutation_guard),
    };
    if let Err(response) = persist_new_route(
        &state,
        &route,
        &implicit_assignments,
        explicit_recipe_id.as_deref(),
        legacy_full_ids.as_ref(),
        &mut guard,
    )
    .await
    {
        return response;
    }
    // S-25/issue #281: register every implicit chain assignment with
    // the backend BEFORE the route registration below, so the worker
    // resolves the new route immediately. A failure returns while
    // the claim guard is still armed (its rollback releases the
    // claim and deletes the persisted route row).
    for assignment in &implicit_assignments {
        if let Err(error) = state.backend.add_assignment(assignment.clone()).await {
            return backend_error(&error);
        }
    }
    // REGISTRATION phase (findings 9+15+16+20): from here the
    // lifecycle task owns settlement. Spawn it detached, then
    // DISARM the guard (no double cleanup: the guard owns only
    // the pre-registration phase above). The task:
    // - enqueues via `add_route` on the bounded channel
    //   (suspends harmlessly when full — independent of this
    //   handler's cancellation),
    // - confirms enqueue to the handler via oneshot (the handler
    //   answers 201 only then, finding 15; a failed enqueue
    //   confirms `Err` and the handler answers 503, finding 16),
    // - and, when settlement is rollback, first settles the
    //   pending registration, then removes the backend entry
    //   CONDITIONALLY (only if it still equals this operation's
    //   route), deletes this operation's own row, and only then
    //   releases the alias claim.
    // Whoever loses the race (handler cancel vs task settle) is
    // coordinated by `settled` (+ the oneshot): the handler
    // cancels by dropping its receiver; the task then rolls back
    // instead of confirming. If the handler already received
    // `Ok` (201 path), settlement owns nothing further.
    let expected = route.clone();
    let (confirm_tx, confirm_rx) = tokio::sync::oneshot::channel::<Result<(), GatewayError>>();
    let lifecycle_guard = guard.take_mutation_guard();
    // Registration phase started: the lifecycle task owns any
    // rollback from here; the guard must not also clean up.
    guard.disarm();
    let lifecycle = RouteLifecycle {
        state: state.clone(),
        backend: std::sync::Arc::clone(&state.backend),
        expected,
        own_created_at: guard.own_created_at,
        store: state.store.clone(),
        mutation_guard: lifecycle_guard,
    };
    tokio::spawn(run_route_lifecycle(lifecycle, confirm_tx));
    match confirm_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            // Lifecycle task rolls back claim + row; we only
            // answer. (Awaiting its completion here would delay
            // the 503 behind a full channel — the rollback is
            // already owned and detached.)
            return backend_error(&error);
        }
        Err(_) => {
            // Lifecycle task died without confirming.
            return backend_error(&GatewayError::Backend(
                "route registration task terminated without confirmation".to_string(),
            ));
        }
    }
    let mut value = route_response_json(&route, &recipe_ids);
    redact_config(&mut value);
    created_json(value)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRouteRequest {
    /// Optional alias echo; must match the path alias (renames are
    /// refused, mirroring the Tune PUT contract).
    #[serde(default)]
    alias: Option<String>,
    #[serde(default)]
    assignment_name: Option<String>,
    #[serde(default)]
    recipe_ids: Option<Vec<String>>,
    #[serde(default)]
    tune_ref: Option<String>,
    #[serde(default)]
    max_inflight: Option<u32>,
    #[serde(default)]
    priority: Option<i64>,
}

/// Whether an Assignment needs its Slot unloaded/reloaded on a
/// Route update (binding fields only; a pin-only change is applied
/// to the live Slot without a restart, matching lineup converge).
fn assignment_binding_changed(old: &AssignmentRecord, new: &AssignmentRecord) -> bool {
    old.recipe_id != new.recipe_id
        || old.tune_ref != new.tune_ref
        || old.execution_mode != new.execution_mode
        || old.priority != new.priority
        || old.max_inflight != new.max_inflight
        || old.overrides_json != new.overrides_json
}

async fn update_route(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(alias): Path<String>,
    body: Bytes,
) -> Response {
    let before = route_audit_value(&state, &alias).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "route.update",
        alias.clone(),
        before,
        |_| {},
        update_route_inner(state, alias, body, true),
    )
    .await
}

async fn patch_route(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(alias): Path<String>,
    body: Bytes,
) -> Response {
    let before = route_audit_value(&state, &alias).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "route.update",
        alias.clone(),
        before,
        |_| {},
        update_route_inner(state, alias, body, false),
    )
    .await
}

struct UpdateBindingInput {
    assignment_name: Option<String>,
    recipe_ids: Option<Vec<String>>,
    tune_ref: Option<String>,
    max_inflight: Option<u32>,
    priority: Option<i64>,
}

fn parse_update_binding(
    alias: &str,
    body: &Bytes,
    full_replace: bool,
) -> Result<UpdateBindingInput, Response> {
    let request: UpdateRouteRequest = parse_json_body(body)?;
    if let Some(body_alias) = &request.alias
        && body_alias != alias
    {
        return Err(bad_request_field(
            "alias",
            "route alias in body must match the path alias (renames are refused)",
        ));
    }
    let (assignment_name, recipe_ids) = match (request.assignment_name, request.recipe_ids) {
        (Some(_name), Some(_)) if !full_replace => {
            return Err(bad_request_field(
                "assignment_name",
                "provide either assignment_name or recipe_ids, not both",
            ));
        }
        (Some(name), _) => (Some(name), None),
        (None, Some(ids)) => (None, Some(ids)),
        (None, None) => {
            return Err(bad_request_field(
                "assignment_name",
                "assignment_name or recipe_ids is required",
            ));
        }
    };
    Ok(UpdateBindingInput {
        assignment_name,
        recipe_ids,
        tune_ref: request.tune_ref,
        max_inflight: request.max_inflight,
        priority: request.priority,
    })
}

struct PreparedRouteUpdate {
    route_record: RouteRecord,
    assignment_records: Vec<AssignmentRecord>,
    delete_names: Vec<String>,
    changed_or_removed: Vec<String>,
}

fn ensure_owned_unreferenced(
    state: &GatewayState,
    alias: &str,
    old_owned: &[String],
) -> Result<(), Response> {
    for other in state.routes_snapshot() {
        if other.alias == alias {
            continue;
        }
        if let Some(conflict) = other
            .assignment_names()
            .into_iter()
            .find(|name| old_owned.iter().any(|owned| owned == name))
        {
            return Err(api_error(
                StatusCode::CONFLICT,
                &format!(
                    "route {} cannot change owned assignment {}: still referenced by route {}",
                    redact_log_line(alias),
                    redact_log_line(conflict),
                    redact_log_line(&other.alias)
                ),
                "invalid_request_error",
                "route_in_use",
            ));
        }
    }
    Ok(())
}

async fn reconcile_update_assignments(
    state: &GatewayState,
    alias: &str,
    existing: &Route,
    old_owned: &[String],
    new_owned: &[String],
    assignment_records: &mut [AssignmentRecord],
    changed_or_removed: &mut Vec<String>,
) -> Result<(), Response> {
    let Some(store) = &state.store else {
        return Ok(());
    };
    let mut existing_records: std::collections::HashMap<String, AssignmentRecord> =
        std::collections::HashMap::new();
    for name in old_owned.iter().chain(new_owned.iter()) {
        match store.get_assignment(name).await {
            Ok(Some(record)) => {
                existing_records.insert(name.clone(), record);
            }
            Ok(None) => {}
            Err(error) => return Err(store_failure(&error)),
        }
    }
    for record in assignment_records.iter_mut() {
        if old_owned.contains(&record.name)
            && let Some(old) = existing_records.get(&record.name)
        {
            record.pinned = old.pinned;
        }
    }
    for name in new_owned {
        let Some(old) = existing_records.get(name) else {
            continue;
        };
        if !old_owned.contains(name) && !existing.assignment_names().contains(&name.as_str()) {
            return Err(api_error(
                StatusCode::CONFLICT,
                &format!(
                    "assignment {} already exists and is not owned by route {}",
                    redact_log_line(name),
                    redact_log_line(alias)
                ),
                "invalid_request_error",
                "assignment_exists",
            ));
        }
        if let Some(new) = assignment_records
            .iter()
            .find(|record| &record.name == name)
            && assignment_binding_changed(old, new)
            && !changed_or_removed.contains(name)
        {
            changed_or_removed.push(name.clone());
        }
    }
    Ok(())
}

async fn prepare_route_update(
    state: &GatewayState,
    alias: &str,
    existing: &Route,
    normalized: &NormalizedRoute,
    store_record: Option<&RouteRecord>,
    now: i64,
) -> Result<PreparedRouteUpdate, Response> {
    let old_owned: Vec<String> = if existing.owns_assignments {
        existing
            .assignment_names()
            .into_iter()
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    let new_owned: Vec<String> = if normalized.route.owns_assignments {
        normalized
            .route
            .assignment_names()
            .into_iter()
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    let new_chain: Vec<String> = normalized
        .route
        .assignment_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    ensure_owned_unreferenced(state, alias, &old_owned)?;
    let mut assignment_records: Vec<AssignmentRecord> = normalized
        .implicit_assignments
        .iter()
        .map(|assignment| crate::assignment_record_from_core(assignment, now))
        .collect();
    let mut changed_or_removed: Vec<String> = Vec::new();
    let delete_names: Vec<String> = old_owned
        .iter()
        .filter(|name| !new_chain.contains(name))
        .cloned()
        .collect();
    reconcile_update_assignments(
        state,
        alias,
        existing,
        &old_owned,
        &new_owned,
        &mut assignment_records,
        &mut changed_or_removed,
    )
    .await?;
    for name in &delete_names {
        if !changed_or_removed.contains(name) {
            changed_or_removed.push(name.clone());
        }
    }
    let full_ids: Vec<String> = match &normalized.legacy_full_ids {
        Some(ids) => ids.clone(),
        None => normalized
            .explicit_recipe_id
            .iter()
            .cloned()
            .collect::<Vec<String>>(),
    };
    let Ok(recipe_ids_json) = serde_json::to_string(&full_ids) else {
        return Err(bad_request_field("recipe_ids", "invalid recipe_ids"));
    };
    let route_record = RouteRecord {
        alias: alias.to_string(),
        recipe_ids_json,
        assignment_name: Some(normalized.route.assignment_name.clone()),
        fallback_assignment_names_json: fallback_names_json(&normalized.route),
        owns_assignments: normalized.route.owns_assignments,
        legacy_recipe_ids_json: normalized.route.legacy_recipe_ids_json.clone(),
        created_at: store_record.map_or(now, |stored| stored.created_at),
        updated_at: now,
    };
    Ok(PreparedRouteUpdate {
        route_record,
        assignment_records,
        delete_names,
        changed_or_removed,
    })
}

async fn apply_route_update_backend(
    state: &GatewayState,
    alias: &str,
    route: &Route,
    implicit_assignments: &[Assignment],
    changed_or_removed: &[String],
) -> Result<(), Response> {
    for name in changed_or_removed {
        if let Err(error) = state.backend.remove_assignment(name).await {
            tracing::warn!(
                alias = %alias,
                assignment = %name,
                error = %error,
                "failed to unload changed/removed assignment from backend during route update"
            );
        }
    }
    for assignment in implicit_assignments {
        if let Err(error) = state.backend.add_assignment(assignment.clone()).await {
            return Err(backend_error(&error));
        }
    }
    if let Err(error) = state.backend.add_route(route.clone()).await {
        return Err(backend_error(&error));
    }
    Ok(())
}

async fn update_route_inner(
    state: GatewayState,
    alias: String,
    body: Bytes,
    full_replace: bool,
) -> Response {
    let input = match parse_update_binding(&alias, &body, full_replace) {
        Ok(input) => input,
        Err(response) => return response,
    };
    let _mutation_guard = state.lineup_lock.clone().lock_owned().await;
    let Some(existing) = state.find_route(&alias) else {
        return not_found(&format!("route {alias} not found"));
    };
    let store_record = match &state.store {
        Some(store) => match store.get_route(&alias).await {
            Ok(Some(record)) => Some(record),
            Ok(None) => return not_found(&format!("route {alias} not found")),
            Err(error) => return store_failure(&error),
        },
        None => None,
    };
    let normalized = match normalize_route_binding(
        &state,
        alias.clone(),
        input.assignment_name,
        input.recipe_ids,
        input.tune_ref,
        input.max_inflight,
        input.priority,
    )
    .await
    {
        Ok(normalized) => normalized,
        Err(response) => return response,
    };
    if let Err(error) = normalized.route.validate() {
        let message = error.to_string();
        return bad_request_detailed(&message, vec![FieldError::body_level(message.clone())]);
    }
    let now = now_ms();
    let prepared = match prepare_route_update(
        &state,
        &alias,
        &existing,
        &normalized,
        store_record.as_ref(),
        now,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    if let Some(store) = &state.store
        && let Err(error) = store
            .apply_route_update(
                &prepared.route_record,
                &prepared.assignment_records,
                &prepared.delete_names,
            )
            .await
    {
        return store_failure(&error);
    }
    if let Err(response) = apply_route_update_backend(
        &state,
        &alias,
        &normalized.route,
        &normalized.implicit_assignments,
        &prepared.changed_or_removed,
    )
    .await
    {
        return response;
    }
    if !state.replace_route(normalized.route.clone()) {
        return not_found(&format!("route {alias} not found"));
    }
    let mut value = route_response_json(&normalized.route, &normalized.recipe_ids);
    redact_config(&mut value);
    Json(value).into_response()
}

async fn delete_route(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(alias): Path<String>,
) -> Response {
    let before = route_audit_value(&state, &alias).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "route.delete",
        alias.clone(),
        before,
        |_| {},
        delete_route_inner(state, alias),
    )
    .await
}

async fn delete_route_inner(state: GatewayState, alias: String) -> Response {
    let _mutation_guard = state.lineup_lock.clone().lock_owned().await;
    let Some(existing) = state.find_route(&alias) else {
        return not_found(&format!("route {alias} not found"));
    };
    let owned: Vec<String> = if existing.owns_assignments {
        existing
            .assignment_names()
            .into_iter()
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    for other in state.routes_snapshot() {
        if other.alias == alias {
            continue;
        }
        if let Some(conflict) = other
            .assignment_names()
            .into_iter()
            .find(|name| owned.iter().any(|owned_name| owned_name == name))
        {
            return api_error(
                StatusCode::CONFLICT,
                &format!(
                    "route {} cannot be deleted: owned assignment {} is referenced by route {}",
                    redact_log_line(&alias),
                    redact_log_line(conflict),
                    redact_log_line(&other.alias)
                ),
                "invalid_request_error",
                "route_in_use",
            );
        }
    }
    if let Some(store) = &state.store {
        match store.delete_route_and_assignments(&alias, &owned).await {
            Ok(true) => {}
            Ok(false) => return not_found(&format!("route {alias} not found")),
            Err(error) => return store_failure(&error),
        }
    }
    state.remove_route(&alias);
    if let Err(error) = state.backend.remove_route(existing.clone()).await {
        tracing::warn!(
            alias = %alias,
            error = %error,
            "failed to remove route from backend during route delete"
        );
    }
    for name in &owned {
        if let Err(error) = state.backend.remove_assignment(name).await {
            tracing::warn!(
                alias = %alias,
                assignment = %name,
                error = %error,
                "failed to remove owned assignment from backend during route delete"
            );
        }
    }
    Json(json!({
        "alias": alias,
        "deleted": true,
        "deleted_assignments": owned,
    }))
    .into_response()
}

/// Settlement context for one `create_route` registration
/// (finding 20): everything the lifecycle task needs to roll
/// back exactly this operation, exactly once.
struct RouteLifecycle {
    state: GatewayState,
    backend: std::sync::Arc<dyn SlotBackend>,
    /// The route THIS operation registered (conditional-removal
    /// expected value).
    expected: Route,
    /// Intended `created_at` of this operation's row.
    own_created_at: Option<i64>,
    store: Option<Store>,
    /// Shared lineup-mutation boundary held through confirmation or
    /// rollback settlement.
    mutation_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// Lifecycle task (finding 20): the SINGLE cancellation-safe
/// owner of registration settlement. It enqueues the route,
/// confirms to the handler, and — if the handler went away
/// (receiver dropped = cancelled) or the enqueue failed —
/// settles the pending registration before rolling back:
/// conditional backend removal (only when the stored entry
/// still equals `expected`), own-row delete, and finally alias
/// claim release. A successor can therefore never be
/// overwritten by a stale delayed registration, and a cancelled
/// create leaves no backend entry, no DB row (of its own), and
/// no claim.
async fn run_route_lifecycle(
    lifecycle: RouteLifecycle,
    confirm: tokio::sync::oneshot::Sender<Result<(), GatewayError>>,
) {
    let RouteLifecycle {
        state,
        backend,
        expected,
        own_created_at,
        store,
        mutation_guard: _mutation_guard,
    } = lifecycle;
    let enqueue = backend.add_route(expected.clone()).await;
    // Handler still waiting? `send` failing means the handler
    // dropped its receiver (cancelled mid-confirm). Confirm the
    // enqueue result either way; settlement below decides.
    // (`GatewayError` is not `Clone`: map to a bool verdict for
    // the match and confirm via a reconstructed error string.)
    let enqueue_ok = enqueue.is_ok();
    let confirm_payload = match &enqueue {
        Ok(()) => Ok(()),
        Err(error) => Err(GatewayError::Backend(error.to_string())),
    };
    let handler_waiting = confirm.send(confirm_payload).is_ok();
    match (handler_waiting, enqueue_ok) {
        // Confirmed success to a waiting handler: registration
        // stands (handler answers 201); nothing to roll back.
        (true, true) => {}
        // Rollback owned here in both remaining cases: failed
        // enqueue (closed worker — nothing landed; handler
        // answers 503, finding 16) and handler-cancelled after a
        // successful enqueue (settle pending registration
        // conditionally, then own row + claim, finding 20).
        _ => {
            settle_route_rollback(state, backend, expected, own_created_at, store).await;
        }
    }
}

/// Rollback settlement for a route registration that did NOT
/// confirm to a waiting handler (finding 20): settle any
/// enqueued entry conditionally, delete this operation's own
/// row, then release the alias claim — in that order, once.
async fn settle_route_rollback(
    state: GatewayState,
    backend: std::sync::Arc<dyn SlotBackend>,
    expected: Route,
    own_created_at: Option<i64>,
    store: Option<Store>,
) {
    // 1. Settle the pending registration: remove the backend
    //    entry ONLY if it still equals this operation's route.
    //    A successor's entry (different recipe_ids) never
    //    matches and survives.
    if let Err(error) = backend.remove_route(expected.clone()).await {
        tracing::warn!(
            alias = %expected.alias,
            error = %error,
            "conditional backend route removal failed during rollback"
        );
    }
    // 2. Delete this operation's own persisted row (scoped by
    //    intended created_at; a successor's row is untouched).
    if let Some(store) = store {
        let delete_result = match own_created_at {
            Some(created_at) => match store.get_route(&expected.alias).await {
                Ok(Some(stored)) if stored.created_at == created_at => {
                    store.delete_route(&expected.alias).await
                }
                Ok(_) => Ok(false),
                Err(error) => Err(error),
            },
            None => Ok(true),
        };
        if let Err(error) = delete_result {
            tracing::warn!(
                alias = %expected.alias,
                error = %error,
                "failed to roll back persisted route after cancelled create"
            );
        }
    }
    // 3. Release the alias claim LAST.
    state.remove_route(&expected.alias);
}

/// Download echo with text redaction (S-11): the caller-supplied
/// `source` URL can carry userinfo credentials
/// (`https://user:pass@host/…`) — innocent key name, secret-shaped
/// value, so the text tree scan (not key-name projection) applies.
fn redacted_download_json(record: &DownloadRecord) -> Value {
    let mut value = download_json(record);
    redact_text_tree(&mut value);
    value
}

fn download_json(record: &DownloadRecord) -> Value {
    json!({
        "id": record.id,
        "recipe_id": record.recipe_id,
        "source": record.source,
        "dest_path": record.dest_path,
        "total_bytes": record.total_bytes,
        "downloaded_bytes": record.downloaded_bytes,
        "sha256": record.sha256,
        "state": record.state,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

async fn list_downloads(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_downloads().await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(redacted_download_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadRequest {
    source: String,
    dest_path: Option<String>,
    sha256: Option<String>,
    tier: Option<String>,
    recipe_id: Option<String>,
}

/// Resolves the download `tier` field (S-10: the submitted
/// tier value is not echoed in the error).
fn download_tier(tier: Option<&str>) -> Result<ArtifactTier, Response> {
    match tier {
        None | Some("model_dir") => Ok(ArtifactTier::ModelDir),
        Some("nvme_tier_dir") => Ok(ArtifactTier::NvmeTierDir),
        Some(_) => Err(bad_request_field(
            "tier",
            "tier must be model_dir or nvme_tier_dir",
        )),
    }
}

/// A download `dest_path` must be a plain file name inside the
/// Tier Store root (no separators, not `.`/`..`).
fn validate_download_dest(dest_path: &str) -> Result<(), Response> {
    let plain_name = !dest_path.trim().is_empty()
        && !dest_path.contains('/')
        && !dest_path.contains('\\')
        && dest_path != "."
        && dest_path != "..";
    if plain_name {
        Ok(())
    } else {
        Err(bad_request_field(
            "dest_path",
            "dest_path must be a plain file name inside the Tier Store root",
        ))
    }
}

async fn create_download(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "download.create",
        String::new(),
        None,
        |_| {},
        create_download_inner(state, body),
    )
    .await
}

#[allow(clippy::too_many_lines)] // download path validation + scoped resolution
async fn create_download_inner(state: GatewayState, body: Bytes) -> Response {
    let request: DownloadRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if request.source.trim().is_empty() {
        return bad_request_field("source", "source must not be empty");
    }
    let tier = match download_tier(request.tier.as_deref()) {
        Ok(tier) => tier,
        Err(response) => return response,
    };
    if let Some(dest_path) = &request.dest_path
        && let Err(response) = validate_download_dest(dest_path)
    {
        return response;
    }
    let download_url = if request.source.starts_with("hf://") {
        match hf_resolve_url(&request.source) {
            Ok(url) => url,
            // S-10: the resolver error can embed the submitted
            // source; surface only the fixed message.
            Err(_) => {
                return bad_request_field("source", "invalid hf source");
            }
        }
    } else {
        request.source.clone()
    };
    let Ok(downloader) = downloader_for(&state) else {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build downloader client",
            "server_error",
            "downloader_client_failed",
        );
    };
    if downloader.validate_url(&download_url).is_err() {
        return bad_request_field("source", "source must be an https URL with a public host");
    }
    let manager = TierStoreManager::new(state.effective_tier_store.clone());
    // Explicit dest_path resolves LITERALLY (`model.gguf@v2` stays
    // `model.gguf@v2`); source-name parsing (incl. `@revision`
    // stripping) applies only when dest_path is absent. When the
    // request names a recipe_id, downloads land in that recipe's
    // sanitized subdir inside the Tier Store (F-M6-07); the legacy
    // flat layout remains for anonymous downloads.
    let recipe_id = request
        .recipe_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let dest_result = if let Some(file_name) = &request.dest_path {
        if let Some(recipe_id) = recipe_id {
            manager.resolve_recipe_literal(recipe_id, tier, file_name)
        } else {
            manager.resolve_literal(tier, file_name)
        }
    } else {
        let artifact = RecipeArtifact {
            kind: "weights".to_string(),
            tier,
            source: request.source.clone(),
            revision: None,
            sha256: request.sha256.clone(),
        };
        if let Some(recipe_id) = recipe_id {
            manager.resolve_recipe_download(recipe_id, &artifact)
        } else {
            manager.resolve(&artifact)
        }
    };
    let dest = match dest_result {
        Ok(dest) => dest,
        Err(strixd_runtime::RuntimeError::TierNotConfigured) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "nvme_tier_dir is not configured in the Tier Store",
                "server_error",
                "tier_not_configured",
            );
        }
        // S-10: the runtime error can embed the submitted source
        // or destination path; surface only the fixed message.
        Err(_) => {
            return bad_request_body("invalid download destination");
        }
    };
    if let Err(response) =
        preflight_download_space(&downloader, &dest, &download_url, request.sha256.as_deref()).await
    {
        return response;
    }
    let stamp = now_ms();
    let draft = DownloadRecord {
        id: new_record_id(),
        recipe_id: request.recipe_id.clone(),
        // #262: never persist raw download credentials (userinfo,
        // signed-URL query tokens); the live download uses
        // `download_url` below and the API echo is already redacted.
        source: redact_log_line(&request.source),
        dest_path: dest.display().to_string(),
        total_bytes: None,
        downloaded_bytes: 0,
        sha256: request.sha256.clone(),
        state: "pending".to_string(),
        created_at: stamp,
        updated_at: stamp,
    };
    if let Err(error) = store.insert_download(&draft).await {
        return store_failure(&error);
    }
    // Fire-and-forget kick-off: the `downloads` row is the source
    // of truth (pending -> downloading -> complete/failed, written
    // by the downloader with the draft). The handler returns the
    // pending row immediately.
    let sha256 = request.sha256.clone();
    let response_record = draft.clone();
    tokio::spawn(async move {
        if let Err(message) = download_to_tier(
            &store,
            draft.clone(),
            downloader,
            download_url,
            dest,
            sha256,
        )
        .await
        {
            // Settle preflight failures (e.g. DestinationBusy) on the
            // draft row — EXCEPT PublishPersistFailed, where bytes
            // were already published and the row must not be failed.
            if !message.starts_with("published bytes but completion persistence failed")
                && let Ok(Some(mut record)) = store.get_download(&draft.id).await
                && record.state == "pending"
            {
                record.state = "failed".to_string();
                record.updated_at = now_ms();
                let _ = store.update_download(&record).await;
            }
        }
    });
    created_json(redacted_download_json(&response_record))
}

/// Resolves the downloader for the management download route: the
/// injected test downloader when present, otherwise the production
/// default client (public-HTTPS + public-only DNS + per-hop redirect
/// validation).
fn downloader_for(state: &GatewayState) -> Result<Downloader, RuntimeError> {
    match state.downloader.clone() {
        Some(downloader) => Ok(downloader),
        None => Downloader::with_default_client(),
    }
}

/// Disk-space preflight for `POST /api/v1/downloads`: probe the
/// upstream size without streaming the body, subtract any resumable
/// `.part` prefix (under the same validator/SHA resume rules as the
/// downloader), and reject with `507 insufficient_storage` before
/// a pending row is inserted or any byte is written when free space on
/// the destination `Tier Store` filesystem cannot cover the remaining
/// bytes. When the upstream reports no size (or cannot be probed) the
/// runtime downloader enforces the same check as soon as the response
/// headers arrive (and per chunk for unknown-length streams).
async fn preflight_download_space(
    downloader: &Downloader,
    dest: &std::path::Path,
    url: &str,
    expected_sha256: Option<&str>,
) -> Result<(), Response> {
    // Probe failures are surfaced by the spawned downloader on the
    // row, matching prior behavior.
    let Ok(Some(total_bytes)) = downloader.probe_total_bytes(url).await else {
        return Ok(());
    };
    let part = part_path(dest);
    let resume_from = resumable_prefix_len(&part, url, expected_sha256);
    let required_bytes = required_download_bytes(total_bytes, resume_from);
    if required_bytes == 0 {
        return Ok(());
    }
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let available_bytes = downloader
        .available_space(parent)
        .map_err(|_| storage_check_failed())?;
    ensure_disk_space(available_bytes, required_bytes).map_err(|error| match error {
        RuntimeError::InsufficientDisk {
            required_bytes,
            available_bytes,
        } => insufficient_storage_response(required_bytes, available_bytes),
        _ => storage_check_failed(),
    })
}

fn storage_check_failed() -> Response {
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "failed to determine free disk space for download",
        "server_error",
        "disk_space_check_failed",
    )
}

async fn download_to_tier(
    store: &Store,
    draft: DownloadRecord,
    downloader: Downloader,
    url: String,
    dest: PathBuf,
    sha256: Option<String>,
) -> Result<(), String> {
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    downloader
        .download(&url, &dest, sha256, progress_tx, Some((store, draft)))
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn chat_json(record: &ChatRecord) -> Value {
    json!({
        "id": record.id,
        "title": record.title,
        "route_alias": record.route_alias,
        "recipe_id": record.recipe_id,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

fn message_json(record: &ChatMessageRecord) -> Value {
    json!({
        "id": record.id,
        "chat_id": record.chat_id,
        "role": record.role,
        "content": record.content,
        "created_at": record.created_at,
    })
}

fn prompt_json(record: &PromptRecord) -> Value {
    json!({
        "id": record.id,
        "title": record.title,
        "body": record.body,
        "system_prompt": record.system_prompt,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

fn benchmark_json(record: &BenchmarkRecord) -> Value {
    // S-11 (LOW4): `report_json` is a stored JSON string re-echoed
    // here; text-scan the whole echo (idempotent — rows stored by
    // `create_gate_report` are already redacted at write time).
    let mut value = json!({
        "id": record.id,
        "recipe_id": record.recipe_id,
        "route": record.route,
        "engine": record.engine,
        "ttft_ms": record.ttft_ms,
        "prefill_tok_s": record.prefill_tok_s,
        "decode_tok_s": record.decode_tok_s,
        "peak_gtt_bytes": record.peak_gtt_bytes,
        "peak_vram_bytes": record.peak_vram_bytes,
        "created_at": record.created_at,
        "notes": record.notes,
        "report_json": record.report_json,
        "outcome": record.outcome,
        "heuristic": record.heuristic,
        "workload_json": record.workload_json,
        "host_json": record.host_json,
        "engine_digest": record.engine_digest,
        "engine_build": record.engine_build,
        "lane": record.lane,
        "device": record.device,
        "argv_hash": record.argv_hash,
        "cell_key": record.cell_key,
    });
    redact_text_tree(&mut value);
    value
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateChatRequest {
    title: Option<String>,
    route_alias: Option<String>,
    recipe_id: Option<String>,
}

async fn list_chats(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_chats().await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(chat_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

async fn create_chat(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "chat.create",
        String::new(),
        None,
        |_| {},
        create_chat_inner(state, body),
    )
    .await
}

async fn create_chat_inner(state: GatewayState, body: Bytes) -> Response {
    let request: CreateChatRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let stamp = now_ms();
    let title = request
        .title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Untitled chat".to_string());
    let record = ChatRecord {
        id: new_record_id(),
        title,
        route_alias: request.route_alias,
        recipe_id: request.recipe_id,
        created_at: stamp,
        updated_at: stamp,
    };
    match store.insert_chat(&record).await {
        Ok(inserted) => created_json(chat_json(&inserted)),
        Err(error) => store_failure(&error),
    }
}

async fn get_chat(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_chat(&id).await {
        Ok(Some(record)) => Json(chat_json(&record)).into_response(),
        Ok(None) => not_found(&format!("chat {id} not found")),
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateChatRequest {
    title: Option<String>,
    route_alias: Option<String>,
    recipe_id: Option<String>,
}

/// Partial update of a chat (`PUT`): only present fields change,
/// in one atomic merge UPDATE (no read-modify-write window where
/// concurrent field edits could revert each other). Used by the
/// `WebUI` to persist Route picker changes for existing chats.
async fn update_chat(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let before = existing_chat_value(&state, &id).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "chat.update",
        id.clone(),
        before,
        |_| {},
        update_chat_inner(state, id, body),
    )
    .await
}

async fn update_chat_inner(state: GatewayState, id: String, body: Bytes) -> Response {
    let request: UpdateChatRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store
        .merge_chat_fields(
            &id,
            request.title.as_deref(),
            request.route_alias.as_deref(),
            request.recipe_id.as_deref(),
            now_ms(),
        )
        .await
    {
        Ok(true) => match store.get_chat(&id).await {
            Ok(Some(record)) => Json(chat_json(&record)).into_response(),
            Ok(None) => not_found(&format!("chat {id} not found")),
            Err(error) => store_failure(&error),
        },
        Ok(false) => not_found(&format!("chat {id} not found")),
        Err(error) => store_failure(&error),
    }
}

async fn delete_chat(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
) -> Response {
    let before = existing_chat_value(&state, &id).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "chat.delete",
        id.clone(),
        before,
        |_| {},
        delete_chat_inner(state, id),
    )
    .await
}

async fn delete_chat_inner(state: GatewayState, id: String) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.delete_chat(&id).await {
        Ok(true) => Json(json!({ "id": id, "deleted": true })).into_response(),
        Ok(false) => not_found(&format!("chat {id} not found")),
        Err(error) => store_failure(&error),
    }
}

async fn list_messages(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_chat(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(&format!("chat {id} not found")),
        Err(error) => return store_failure(&error),
    }
    match store.list_chat_messages(&id).await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(message_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMessageRequest {
    role: String,
    content: String,
}

async fn create_message(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    // Data minimization (S-12): the message `content` is user
    // content — the audit snapshot keeps metadata only.
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "chat_message.create",
        id.clone(),
        None,
        |value| strip_snapshot_keys(value, &["content"]),
        create_message_inner(state, id, body),
    )
    .await
}

async fn create_message_inner(state: GatewayState, id: String, body: Bytes) -> Response {
    let request: CreateMessageRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if request.role.trim().is_empty() || request.content.trim().is_empty() {
        return bad_request_body("role and content must not be empty");
    }
    let record = ChatMessageRecord {
        id: new_record_id(),
        chat_id: id,
        role: request.role,
        content: request.content,
        created_at: now_ms(),
    };
    // No existence pre-check: the store foreign key rejects a
    // message for a missing chat, mapped to `400` by
    // `store_failure` (documented M9 behavior).
    match store.insert_chat_message(&record).await {
        Ok(inserted) => created_json(message_json(&inserted)),
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreatePromptRequest {
    title: String,
    body: String,
    system_prompt: Option<String>,
}

async fn list_prompts(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_prompts().await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(prompt_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

async fn create_prompt(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    // Data minimization (S-12): prompt `body`/`system_prompt` are
    // user content — the audit snapshot keeps metadata only.
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "prompt.create",
        String::new(),
        None,
        |value| strip_snapshot_keys(value, &["body", "system_prompt"]),
        create_prompt_inner(state, body),
    )
    .await
}

async fn create_prompt_inner(state: GatewayState, body: Bytes) -> Response {
    let request: CreatePromptRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if request.title.trim().is_empty() || request.body.trim().is_empty() {
        return bad_request_body("title and body must not be empty");
    }
    let stamp = now_ms();
    let record = PromptRecord {
        id: new_record_id(),
        title: request.title,
        body: request.body,
        system_prompt: request.system_prompt,
        created_at: stamp,
        updated_at: stamp,
    };
    match store.insert_prompt(&record).await {
        Ok(inserted) => created_json(prompt_json(&inserted)),
        Err(error) => store_failure(&error),
    }
}

async fn get_prompt(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_prompt(&id).await {
        Ok(Some(record)) => Json(prompt_json(&record)).into_response(),
        Ok(None) => not_found(&format!("prompt {id} not found")),
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdatePromptRequest {
    title: Option<String>,
    body: Option<String>,
    system_prompt: Option<String>,
}

async fn update_prompt(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let before = existing_prompt_metadata(&state, &id).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "prompt.update",
        id.clone(),
        before,
        |value| strip_snapshot_keys(value, &["body", "system_prompt"]),
        update_prompt_inner(state, id, body),
    )
    .await
}

async fn update_prompt_inner(state: GatewayState, id: String, body: Bytes) -> Response {
    let request: UpdatePromptRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    // Single atomic merge UPDATE: only present fields change, in
    // SQL — overlapping edits to different fields cannot revert
    // each other (no read-modify-write of the whole row).
    if let Some(title) = &request.title
        && title.trim().is_empty()
    {
        return bad_request_field("title", "title must not be empty");
    }
    if let Some(prompt_body) = &request.body
        && prompt_body.trim().is_empty()
    {
        return bad_request_field("body", "body must not be empty");
    }
    match store
        .merge_prompt_fields(
            &id,
            request.title.as_deref(),
            request.body.as_deref(),
            request.system_prompt.as_deref(),
            now_ms(),
        )
        .await
    {
        Ok(true) => match store.get_prompt(&id).await {
            Ok(Some(record)) => Json(prompt_json(&record)).into_response(),
            Ok(None) => not_found(&format!("prompt {id} not found")),
            Err(error) => store_failure(&error),
        },
        Ok(false) => not_found(&format!("prompt {id} not found")),
        Err(error) => store_failure(&error),
    }
}

async fn delete_prompt(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
) -> Response {
    let before = existing_prompt_metadata(&state, &id).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "prompt.delete",
        id.clone(),
        before,
        |_| {},
        delete_prompt_inner(state, id),
    )
    .await
}

async fn delete_prompt_inner(state: GatewayState, id: String) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.delete_prompt(&id).await {
        Ok(true) => Json(json!({ "id": id, "deleted": true })).into_response(),
        Ok(false) => not_found(&format!("prompt {id} not found")),
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBenchmarkRequest {
    recipe_id: Option<String>,
    route: Option<String>,
    engine: String,
    ttft_ms: Option<f64>,
    prefill_tok_s: Option<f64>,
    decode_tok_s: Option<f64>,
    peak_gtt_bytes: Option<i64>,
    peak_vram_bytes: Option<i64>,
    notes: Option<String>,
    report_json: Option<Value>,
    /// Classified outcome (S-37); absent = `unknown`.
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    heuristic: bool,
    #[serde(default)]
    workload: Option<Value>,
    #[serde(default)]
    host: Option<Value>,
    #[serde(default)]
    engine_digest: Option<String>,
    #[serde(default)]
    engine_build: Option<String>,
    #[serde(default)]
    lane: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    argv_hash: Option<String>,
}

async fn list_benchmarks(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_benchmarks().await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(benchmark_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

async fn create_benchmark(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "benchmark.create",
        String::new(),
        None,
        |_| {},
        create_benchmark_inner(state, body),
    )
    .await
}

/// Identity-only bench cell key (S-37, Hal0 `cell_key`
/// precedent): engine + digest + lane + workload identity —
/// host data deliberately excluded so identical workloads on
/// different hosts share a cell. sha256 of the joined identity.
pub(crate) fn bench_cell_key(
    engine: &str,
    engine_digest: Option<&str>,
    lane: Option<&str>,
    workload_json: Option<&str>,
) -> String {
    crate::sha256_hex(&format!(
        "{engine}|{}|{}|{}",
        engine_digest.unwrap_or(""),
        lane.unwrap_or(""),
        workload_json.unwrap_or("")
    ))
}

async fn create_benchmark_inner(state: GatewayState, body: Bytes) -> Response {
    let request: CreateBenchmarkRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if request.engine.trim().is_empty() {
        return bad_request_field("engine", "engine must not be empty");
    }
    // Non-finite measurements never reach the store (a raw `NaN`
    // literal is invalid JSON and fails body parsing with `400`
    // before this point); the store re-checks `NaN` as a backstop
    // and its error maps to `400` in `store_failure`.
    for (field, value) in [
        ("ttft_ms", request.ttft_ms),
        ("prefill_tok_s", request.prefill_tok_s),
        ("decode_tok_s", request.decode_tok_s),
    ] {
        if value.is_some_and(|measurement| !measurement.is_finite()) {
            return bad_request_detailed(
                &format!("{field} must be finite"),
                vec![FieldError::for_field(
                    field,
                    format!("{field} must be finite"),
                )],
            );
        }
    }
    if request.peak_gtt_bytes.is_some_and(|bytes| bytes < 0)
        || request.peak_vram_bytes.is_some_and(|bytes| bytes < 0)
    {
        return bad_request_body("peak byte counts must not be negative");
    }
    let outcome = request
        .outcome
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    if !strixd_store::BENCHMARK_OUTCOMES.contains(&outcome.as_str()) {
        return bad_request_field(
            "outcome",
            "outcome must be one of ok|failed|oom|hang|skipped-contended|unknown",
        );
    }
    let workload_json = request
        .workload
        .as_ref()
        .map(std::string::ToString::to_string)
        .filter(|text| !text.is_empty() && text != "null");
    let host_json = request
        .host
        .as_ref()
        .map(std::string::ToString::to_string)
        .filter(|text| !text.is_empty() && text != "null");
    let cell_key = bench_cell_key(
        request.engine.as_str(),
        request.engine_digest.as_deref(),
        request.lane.as_deref(),
        workload_json.as_deref(),
    );
    let report_json = request.report_json.as_ref().map(|value| match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    });
    let report_json = report_json.filter(|text| !text.is_empty());
    let record = BenchmarkRecord {
        id: new_record_id(),
        recipe_id: request.recipe_id,
        route: request.route,
        engine: request.engine,
        ttft_ms: request.ttft_ms,
        prefill_tok_s: request.prefill_tok_s,
        decode_tok_s: request.decode_tok_s,
        peak_gtt_bytes: request.peak_gtt_bytes,
        peak_vram_bytes: request.peak_vram_bytes,
        created_at: now_ms(),
        notes: request.notes,
        report_json,
        outcome,
        heuristic: request.heuristic,
        workload_json,
        host_json,
        engine_digest: request.engine_digest,
        engine_build: request.engine_build,
        lane: request.lane,
        device: request.device,
        argv_hash: request.argv_hash,
        cell_key: Some(cell_key),
    };
    match store.insert_benchmark(&record).await {
        Ok(inserted) => created_json(benchmark_json(&inserted)),
        Err(error) => store_failure(&error),
    }
}

async fn get_benchmark(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_benchmark(&id).await {
        Ok(Some(record)) => Json(benchmark_json(&record)).into_response(),
        Ok(None) => not_found(&format!("benchmark {id} not found")),
        Err(error) => store_failure(&error),
    }
}

async fn delete_benchmark(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    Path(id): Path<String>,
) -> Response {
    let before = existing_benchmark_value(&state, &id).await;
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "benchmark.delete",
        id.clone(),
        before,
        |_| {},
        delete_benchmark_inner(state, id),
    )
    .await
}

async fn delete_benchmark_inner(state: GatewayState, id: String) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.delete_benchmark(&id).await {
        Ok(true) => Json(json!({ "id": id, "deleted": true })).into_response(),
        Ok(false) => not_found(&format!("benchmark {id} not found")),
        Err(error) => store_failure(&error),
    }
}

/// Request for `POST /api/v1/benchmarks/gate-report` (M11): builds
/// the canonical `strixd.verified-gate.v1` export document consumed
/// by `Heretek-AI/strixd-runners` (`scripts/validate-gate-report.py`).
/// `engine` is not part of the gate document; it only decides
/// whether a benchmark row is also persisted (see the handler).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GateReportRequest {
    runner_id: String,
    version: String,
    sha256: String,
    url: Option<String>,
    result: String,
    hardware: Option<Value>,
    metrics: Option<Value>,
    engine: Option<String>,
    /// S-38 evidence block (additive on v1): classified bench
    /// outcome, lane/device, workload echo, correctness probe.
    /// `result: "pass"` without it validates shape-only here;
    /// the promoter's validator enforces evidence before any
    /// promotion.
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    lane: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    workload: Option<Value>,
    #[serde(default)]
    correctness: Option<Value>,
    #[serde(default)]
    runner_image_digest: Option<String>,
}

fn is_valid_https_url(value: &str) -> bool {
    // Mirrors `is_valid_https_url` in the sibling validator: no
    // whitespace, `https://` prefix, non-empty host (authority up
    // to the first `/`, `?`, or `#`, minus any `:port` suffix or
    // `[ipv6]` brackets).
    if value.chars().any(char::is_whitespace) {
        return false;
    }
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    !host.is_empty()
}

fn gate_report_engine(request: &GateReportRequest) -> Option<String> {
    if let Some(engine) = &request.engine
        && !engine.trim().is_empty()
    {
        return Some(engine.clone());
    }
    request.metrics.as_ref().and_then(|metrics| {
        metrics
            .get("engine")
            .and_then(Value::as_str)
            .filter(|engine| !engine.trim().is_empty())
            .map(str::to_string)
    })
}

fn metric_f64(metrics: Option<&Value>, key: &str) -> Option<f64> {
    metrics
        .and_then(|value| value.get(key))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn metric_bytes(metrics: Option<&Value>, key: &str) -> Option<i64> {
    metrics
        .and_then(|value| value.get(key))
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)
}

/// Builds the `strixd.verified-gate.v1` document for a `Runner`
/// `Channel` promotion. Validation mirrors the sibling validator
/// (`validate-gate-report.py`): the `sha256` digest must be 64
/// lowercase hex (uppercase is rejected, not normalized),
/// `result` must be `pass` or `fail`, `url` when present must be
/// a valid `https` URL with a non-empty host, and `runner_id` /
/// `version` must be non-empty without whitespace. The document
/// is an export artifact: when a store is configured and an
/// `engine` is supplied (request field, else `metrics.engine`),
/// a benchmark row is also persisted with the serialized
/// document as `report_json`; without a store or an engine the
/// row is skipped and the document is still returned.
async fn create_gate_report(
    State(state): State<GatewayState>,
    actor: Option<Extension<crate::authz::ActorInfo>>,
    request_id: Option<Extension<crate::RequestId>>,
    body: Bytes,
) -> Response {
    let target = peek_body_string(&body, "runner_id");
    audited(
        state.clone(),
        AuditCtx(actor, request_id),
        "gate_report.create",
        target.clone(),
        None,
        |_| {},
        create_gate_report_inner(state, body),
    )
    .await
}

fn gate_report_record(
    request: &GateReportRequest,
    engine: String,
    document_json: String,
) -> BenchmarkRecord {
    let workload_json = request
        .workload
        .as_ref()
        .map(std::string::ToString::to_string)
        .or_else(|| {
            request
                .metrics
                .as_ref()
                .map(std::string::ToString::to_string)
        });
    let cell_key = bench_cell_key(
        &engine,
        Some(
            request
                .runner_image_digest
                .as_deref()
                .unwrap_or(&request.sha256),
        ),
        request.lane.as_deref(),
        workload_json.as_deref(),
    );
    BenchmarkRecord {
        id: new_record_id(),
        recipe_id: None,
        route: request
            .metrics
            .as_ref()
            .and_then(|metrics| metrics.get("route"))
            .and_then(Value::as_str)
            .map(str::to_string),
        engine,
        ttft_ms: metric_f64(request.metrics.as_ref(), "ttft_ms"),
        prefill_tok_s: metric_f64(request.metrics.as_ref(), "prefill_tok_s"),
        decode_tok_s: metric_f64(request.metrics.as_ref(), "decode_tok_s"),
        peak_gtt_bytes: metric_bytes(request.metrics.as_ref(), "peak_gtt_bytes"),
        peak_vram_bytes: metric_bytes(request.metrics.as_ref(), "peak_vram_bytes"),
        outcome: request.outcome.clone().unwrap_or_else(|| {
            if request.result == "pass" {
                "ok".to_string()
            } else {
                "failed".to_string()
            }
        }),
        heuristic: false,
        workload_json,
        host_json: request
            .hardware
            .as_ref()
            .map(std::string::ToString::to_string),
        engine_digest: Some(
            request
                .runner_image_digest
                .clone()
                .unwrap_or_else(|| request.sha256.clone()),
        ),
        engine_build: Some(request.version.clone()),
        lane: request.lane.clone(),
        device: request.device.clone(),
        argv_hash: None,
        cell_key: Some(cell_key),
        created_at: now_ms(),
        notes: Some(format!(
            "gate report ({}) for {}",
            request.result, request.runner_id
        )),
        report_json: Some(document_json),
    }
}

/// S-38 evidence shape validation for gate reports: shapes
/// validate when present; the promoter enforces presence for
/// `pass` before any promotion.
fn validate_gate_evidence(request: &GateReportRequest) -> Result<(), Response> {
    // S-38: evidence shapes validate when present (the promoter
    // enforces presence for `pass` before any promotion).
    if let Some(outcome) = &request.outcome
        && !strixd_store::BENCHMARK_OUTCOMES.contains(&outcome.as_str())
    {
        return Err(bad_request_field(
            "outcome",
            "outcome must be one of ok|failed|oom|hang|skipped-contended|unknown",
        ));
    }
    if let Some(lane) = &request.lane
        && lane.trim().is_empty()
    {
        return Err(bad_request_field(
            "lane",
            "lane must be non-empty when present",
        ));
    }
    if let Some(device) = &request.device
        && device.trim().is_empty()
    {
        return Err(bad_request_field(
            "device",
            "device must be non-empty when present",
        ));
    }
    if let Some(workload) = &request.workload
        && !workload.is_object()
    {
        return Err(bad_request_field(
            "workload",
            "workload must be an object when present",
        ));
    }
    if let Some(correctness) = &request.correctness
        && !correctness.is_object()
    {
        return Err(bad_request_field(
            "correctness",
            "correctness must be an object when present",
        ));
    }
    if let Some(digest) = &request.runner_image_digest
        && !(digest.len() == 64
            && digest
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()))
    {
        return Err(bad_request_field(
            "runner_image_digest",
            "runner_image_digest must be 64 lowercase hex characters",
        ));
    }
    Ok(())
}

async fn create_gate_report_inner(state: GatewayState, body: Bytes) -> Response {
    let request: GateReportRequest = match parse_json_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.runner_id.is_empty() || request.runner_id.chars().any(char::is_whitespace) {
        return bad_request_field(
            "runner_id",
            "runner_id must be non-empty without whitespace",
        );
    }
    if request.version.is_empty() || request.version.chars().any(char::is_whitespace) {
        return bad_request_field("version", "version must be non-empty without whitespace");
    }
    let sha256_valid = request.sha256.len() == 64
        && request
            .sha256
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase());
    if !sha256_valid {
        return bad_request_field("sha256", "sha256 must be 64 lowercase hex characters");
    }
    if !matches!(request.result.as_str(), "pass" | "fail") {
        return bad_request_field("result", "result must be pass or fail");
    }
    if let Some(url) = &request.url
        && !is_valid_https_url(url)
    {
        return bad_request_field("url", "url must be a valid https URL with a non-empty host");
    }
    if let Some(hardware) = &request.hardware
        && !hardware.is_object()
    {
        return bad_request_field("hardware", "hardware must be an object when present");
    }
    if let Some(metrics) = &request.metrics
        && !metrics.is_object()
    {
        return bad_request_field("metrics", "metrics must be an object when present");
    }
    if let Err(response) = validate_gate_evidence(&request) {
        return response;
    }

    let mut document = json!({
        "schema": "strixd.verified-gate.v1",
        "runner_id": request.runner_id,
        "result": request.result,
        "sha256": request.sha256,
        "version": request.version,
        "evaluated_at": now_rfc3339_utc(),
    });
    if let Some(url) = &request.url {
        document["url"] = Value::String(url.clone());
    }
    if let Some(hardware) = &request.hardware {
        document["hardware"] = hardware.clone();
    }
    if let Some(metrics) = &request.metrics {
        document["metrics"] = metrics.clone();
    }
    // S-38 additive evidence fields (unknown keys stay ignored
    // by older validators; the promoter requires them for pass).
    if let Some(outcome) = &request.outcome {
        document["outcome"] = Value::String(outcome.clone());
    }
    if let Some(lane) = &request.lane {
        document["lane"] = Value::String(lane.clone());
    }
    if let Some(device) = &request.device {
        document["device"] = Value::String(device.clone());
    }
    if let Some(workload) = &request.workload {
        document["workload"] = workload.clone();
    }
    if let Some(correctness) = &request.correctness {
        document["correctness"] = correctness.clone();
    }
    if let Some(digest) = &request.runner_image_digest {
        document["runner_image_digest"] = Value::String(digest.clone());
    }
    // S-11 (LOW4): the document echoes caller-supplied `url` (may
    // carry userinfo — text scan), `hardware` and `metrics`
    // (arbitrary objects may hold bare secrets under secret-named
    // keys — key projection — or secret-shaped strings). Redact
    // BEFORE both the stored `report_json` string and the response.
    redact_text_tree(&mut document);
    redact_config(&mut document);

    if let Some(store) = state.store.clone()
        && let Some(engine) = gate_report_engine(&request)
    {
        let record = gate_report_record(&request, engine, document.to_string());
        if let Err(error) = store.insert_benchmark(&record).await {
            return store_failure(&error);
        }
    }

    Json(document).into_response()
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    since: Option<String>,
    action: Option<String>,
    outcome: Option<String>,
    limit: Option<String>,
}

/// Parses the `since` cursor (epoch milliseconds, `ts_ms >= since`
/// inclusive): non-numeric or negative values are a structured
/// `400` (S-10 details), never echoed back.
fn parse_audit_since(raw: Option<&str>) -> Result<Option<i64>, Response> {
    match raw {
        None => Ok(None),
        Some(text) => match text.trim().parse::<i64>() {
            Ok(since) if since >= 0 => Ok(Some(since)),
            _ => Err(bad_request_field(
                "since",
                "since must be a non-negative integer (epoch milliseconds)",
            )),
        },
    }
}

/// Parses `limit`: absent ⇒ [`DEFAULT_AUDIT_LIMIT`]; above
/// [`MAX_AUDIT_LIMIT`] ⇒ clamped; non-numeric or non-positive ⇒
/// structured `400`.
fn parse_audit_limit(raw: Option<&str>) -> Result<i64, Response> {
    match raw {
        None => Ok(DEFAULT_AUDIT_LIMIT),
        Some(text) => match text.trim().parse::<i64>() {
            Ok(limit) if limit >= 1 => Ok(limit.min(MAX_AUDIT_LIMIT)),
            _ => Err(bad_request_field(
                "limit",
                "limit must be a positive integer",
            )),
        },
    }
}

/// One stored snapshot cell re-read for the wire: parsed back to
/// JSON (rows written before a redaction-helper change cannot
/// smuggle secret-shaped text past the read path).
fn audit_snapshot_value(stored: Option<&str>) -> Value {
    stored
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

/// One audit row on the wire (S-12): `before_json`/`after_json`
/// are re-parsed JSON values (null when absent). Defense in
/// depth (the Hal0 double-pass lesson): snapshots are redacted
/// AGAIN on read (text-tree scan + key-name projection) and
/// `message`/`error` pass `redact_log_line`, on top of the
/// write-time redaction in [`with_audit`].
fn audit_row_json(record: &AuditRecord) -> Value {
    let mut before = audit_snapshot_value(record.before_json.as_deref());
    let mut after = audit_snapshot_value(record.after_json.as_deref());
    redact_text_tree(&mut before);
    redact_config(&mut before);
    redact_text_tree(&mut after);
    redact_config(&mut after);
    json!({
        "id": record.id,
        "ts_ms": record.ts_ms,
        "actor": record.actor,
        "action": record.action,
        "target": record.target,
        "outcome": record.outcome,
        "message": record.message.as_ref().map(|text| redact_log_line(text)),
        "before_json": before,
        "after_json": after,
        "error": record.error.as_ref().map(|text| redact_log_line(text)),
        "duration_ms": record.duration_ms,
        "request_id": record.request_id,
    })
}

/// `GET /api/v1/audit` (S-12): durable audit rows oldest-first,
/// filterable by `since` (epoch-millis cursor, inclusive),
/// `action`, and `outcome`; `limit` defaults to
/// [`DEFAULT_AUDIT_LIMIT`] and clamps to [`MAX_AUDIT_LIMIT`].
/// Classified `Management` (read-only) in
/// [`crate::authz::ROUTE_CLASSES`].
async fn list_audit(
    State(state): State<GatewayState>,
    Query(query): Query<AuditQuery>,
) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let since = match parse_audit_since(query.since.as_deref()) {
        Ok(since) => since,
        Err(response) => return response,
    };
    let limit = match parse_audit_limit(query.limit.as_deref()) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    match store
        .list_audit(
            since,
            query.action.as_deref(),
            query.outcome.as_deref(),
            limit,
        )
        .await
    {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(audit_row_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

/// Query parameters for `GET /api/v1/usage` (W2-05).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UsageQuery {
    since: Option<String>,
    until: Option<String>,
    route: Option<String>,
    assignment: Option<String>,
    engine: Option<String>,
    outcome: Option<String>,
    bucket: Option<String>,
}

/// Parses one epoch-millis bound (`since` inclusive / `until`
/// exclusive); absent ⇒ unbounded.
fn parse_usage_bound(raw: Option<&str>, field: &'static str) -> Result<Option<i64>, Response> {
    match raw {
        None => Ok(None),
        Some(text) => match text.trim().parse::<i64>() {
            Ok(value) if value >= 0 => Ok(Some(value)),
            _ => Err(bad_request_field(
                field,
                &format!("{field} must be a non-negative integer (epoch milliseconds)"),
            )),
        },
    }
}

/// `GET /api/v1/usage` (W2-05): aggregate rollup over the usage
/// ledger plus optional epoch-aligned time buckets. Token sums
/// cover upstream-reported rows only; every aggregate carries
/// `sample_count` and the upstream/unknown split so measured
/// and unknown rows are never mixed silently (S-71 guard).
/// Classified `Management` (read-only) in
/// [`crate::authz::ROUTE_CLASSES`].
async fn get_usage(State(state): State<GatewayState>, Query(query): Query<UsageQuery>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let since_ms = match parse_usage_bound(query.since.as_deref(), "since") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let until_ms = match parse_usage_bound(query.until.as_deref(), "until") {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let (Some(since), Some(until)) = (since_ms, until_ms)
        && until <= since
    {
        return bad_request_field("until", "until must be after since");
    }
    if let Some(outcome) = query.outcome.as_deref()
        && !matches!(outcome, "ok" | "error" | "cancelled")
    {
        return bad_request_field("outcome", "outcome must be one of ok|error|cancelled");
    }
    let bucket_ms = match query.bucket.as_deref() {
        None => None,
        Some("hour") => Some(3_600_000_i64),
        Some("day") => Some(86_400_000_i64),
        Some(_) => {
            return bad_request_field("bucket", "bucket must be one of hour|day");
        }
    };
    let filter = strixd_store::UsageFilter {
        since_ms,
        until_ms,
        route_alias: query.route.clone(),
        assignment_name: query.assignment.clone(),
        engine: query.engine.clone(),
        outcome: query.outcome.clone(),
    };
    let rollup = match store.usage_rollup(&filter).await {
        Ok(rollup) => rollup,
        Err(error) => return store_failure(&error),
    };
    let mut body = json!({
        "sample_count": rollup.sample_count,
        "ok_count": rollup.ok_count,
        "error_count": rollup.error_count,
        "cancelled_count": rollup.cancelled_count,
        "prompt_tokens": rollup.prompt_tokens,
        "completion_tokens": rollup.completion_tokens,
        "total_tokens": rollup.total_tokens,
        "upstream_count": rollup.upstream_count,
        "unknown_count": rollup.unknown_count,
        "avg_ttft_ms": rollup.avg_ttft_ms,
        "avg_duration_ms": rollup.avg_duration_ms,
        "tokens_source": "upstream",
    });
    if let Some(bucket_ms) = bucket_ms {
        let buckets = match store.usage_buckets(&filter, bucket_ms).await {
            Ok(buckets) => buckets,
            Err(error) => return store_failure(&error),
        };
        let values: Vec<Value> = buckets
            .iter()
            .map(|bucket| {
                json!({
                    "bucket_start_ms": bucket.bucket_start_ms,
                    "sample_count": bucket.sample_count,
                    "prompt_tokens": bucket.prompt_tokens,
                    "completion_tokens": bucket.completion_tokens,
                    "total_tokens": bucket.total_tokens,
                    "upstream_count": bucket.upstream_count,
                    "unknown_count": bucket.unknown_count,
                    "avg_duration_ms": bucket.avg_duration_ms,
                })
            })
            .collect();
        body["buckets"] = Value::Array(values);
        body["bucket_ms"] = json!(bucket_ms);
    }
    Json(body).into_response()
}

/// SPA fallback for unmatched routes: embedded assets under
/// `/assets/` serve their file (missing assets are a JSON `404`,
/// never the index), `/api/*` and `/v1/*` unknowns are a JSON
/// `404`, and every other `GET` serves `index.html`.
pub(crate) async fn spa_fallback(method: Method, uri: Uri) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") || path == "/v1" || path.starts_with("/v1/") {
        return not_found(&format!("no such route: {path}"));
    }
    if method != Method::GET {
        return not_found(&format!("no such route: {path}"));
    }
    if let Some(asset_path) = path.strip_prefix("/assets/") {
        return serve_asset(asset_path);
    }
    serve_index()
}

fn serve_index() -> Response {
    match WebAssets::get("index.html") {
        Some(file) => {
            let mut builder = Response::builder().status(StatusCode::OK);
            if let Some(headers) = builder.headers_mut() {
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                );
            }
            builder
                .body(Body::from(file.data.into_owned()))
                .unwrap_or_else(|_| {
                    api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "failed to build index response",
                        "server_error",
                        "spa_error",
                    )
                })
        }
        None => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "embedded WebUI assets are not available (web/dist was not built)",
            "server_error",
            "embedded_ui_missing",
        ),
    }
}

fn serve_asset(asset_path: &str) -> Response {
    let key = format!("assets/{asset_path}");
    match WebAssets::get(&key) {
        Some(file) => {
            let mut builder = Response::builder().status(StatusCode::OK);
            if let Some(headers) = builder.headers_mut() {
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static(mime_type_for(asset_path)),
                );
            }
            builder
                .body(Body::from(file.data.into_owned()))
                .unwrap_or_else(|_| {
                    api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "failed to build asset response",
                        "server_error",
                        "spa_error",
                    )
                })
        }
        None => not_found(&format!("asset not found: {key}")),
    }
}

fn mime_type_for(path: &str) -> &'static str {
    let extension = path
        .rsplit('.')
        .next()
        .filter(|extension| !extension.contains('/'));
    match extension {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{RouteClaimGuard, Store, is_valid_https_url, tee_capture_body};
    use crate::{GatewayState, UnavailableBackend};
    use axum::body::{Body, Bytes};
    use std::sync::Arc;
    use strixd_core::Route;
    use strixd_core::format_rfc3339_utc;
    use strixd_store::RouteRecord;

    /// Review hardening (S-12): the audit tee-capture forwards
    /// every byte verbatim and never truncates/empties the
    /// response when the body exceeds the capture cap; only the
    /// snapshot prefix is capped.
    #[tokio::test]
    async fn tee_capture_forwards_all_bytes_and_caps_snapshot() {
        let payload = "a".repeat(10_000);
        let body = Body::from(payload.clone());
        let (all, captured) = tee_capture_body(body, 1024).await;
        assert_eq!(all.len(), payload.len(), "full body forwarded verbatim");
        assert_eq!(&all[..], payload.as_bytes());
        assert_eq!(captured.len(), 1024, "snapshot prefix capped at cap");
        assert_eq!(&captured[..], &payload.as_bytes()[..1024]);

        // Under-cap bodies capture fully (snapshot parse succeeds).
        let small = Body::from("{\"ok\":true}");
        let (all, captured) = tee_capture_body(small, 1024).await;
        assert_eq!(all, captured);
        assert_eq!(captured, Bytes::from_static(b"{\"ok\":true}"));
    }

    /// `CodeQL` `rust/unsafe-deserialization`: the body size is
    /// validated before deserialization; an oversized body is
    /// refused without being parsed.
    #[test]
    fn parse_json_body_rejects_oversized_body_before_deserializing() {
        let oversized = Bytes::from(vec![b' '; super::MAX_JSON_BODY_BYTES + 1]);
        let response = super::parse_json_body::<serde_json::Value>(&oversized)
            .expect_err("oversized body must be refused");
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        let small = Bytes::from_static(b"{\"ok\":true}");
        let parsed: serde_json::Value = super::parse_json_body(&small).expect("small body parses");
        assert_eq!(parsed["ok"], true);
        // Same trailing-data rejection as `serde_json::from_slice`.
        let trailing = Bytes::from_static(b"{\"ok\":true} trailing");
        assert!(super::parse_json_body::<serde_json::Value>(&trailing).is_err());
    }

    fn guard_state() -> GatewayState {
        GatewayState::new(
            Vec::new(),
            Vec::new(),
            None,
            "127.0.0.1:8080".parse().expect("bind"),
            Arc::new(UnavailableBackend),
        )
        .expect("valid state")
    }

    /// Regression (`CodeRabbit` #93 finding 3+14): dropping an
    /// armed guard (future cancelled mid-persistence) removes the
    /// claim via the detached cleanup; a disarmed guard (success
    /// path) keeps it. The claim is held until cleanup settles,
    /// so the release is observed asynchronously after drop.
    #[tokio::test]
    async fn route_claim_guard_rolls_back_on_drop_unless_disarmed() {
        let state = guard_state();
        let route = Route {
            alias: "guard-model".to_string(),
            assignment_name: "guard-model".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        };
        assert!(state.insert_route(route.clone()));
        {
            // Cancellation mid-await drops the armed guard here.
            let _guard = RouteClaimGuard {
                state: state.clone(),
                alias: route.alias.clone(),
                store: None,
                own_created_at: None,
                armed: true,
                mutation_guard: None,
            };
        }
        // Detached cleanup releases the claim shortly after drop.
        for _ in 0..50 {
            if state.find_route(&route.alias).is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            state.find_route(&route.alias).is_none(),
            "cancelled create must not leak the alias claim"
        );

        assert!(state.insert_route(route.clone()));
        {
            let mut guard = RouteClaimGuard {
                state: state.clone(),
                alias: route.alias.clone(),
                store: None,
                own_created_at: None,
                armed: true,
                mutation_guard: None,
            };
            guard.disarm();
        }
        assert!(
            state.find_route(&route.alias).is_some(),
            "successful create must keep the alias claim"
        );
    }

    /// Regression (finding 9): dropping an armed guard whose
    /// persistence write LANDED deletes the persisted row too
    /// (detached cleanup task), so a cancelled create leaves
    /// neither the alias claim nor a DB row behind.
    #[tokio::test]
    async fn route_claim_guard_deletes_persisted_row_on_cancel() {
        let store = Store::connect_memory().await.expect("memory store");
        let state = GatewayState::with_store(
            Vec::new(),
            Vec::new(),
            None,
            "127.0.0.1:8080".parse().expect("bind"),
            Arc::new(UnavailableBackend),
            Some(store.clone()),
        )
        .expect("valid state");
        let route = Route {
            alias: "cancelled-model".to_string(),
            assignment_name: "cancelled-model".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        };
        assert!(state.insert_route(route.clone()));
        let persisted = store
            .upsert_route(&RouteRecord {
                alias: route.alias.clone(),
                recipe_ids_json: r#"["recipes/test"]"#.to_string(),
                assignment_name: Some(route.assignment_name.clone()),
                fallback_assignment_names_json: None,
                owns_assignments: false,
                legacy_recipe_ids_json: None,
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_000_000,
            })
            .await
            .expect("persisted row landed before cancel");
        {
            let _guard = RouteClaimGuard {
                state: state.clone(),
                alias: route.alias.clone(),
                store: Some(store.clone()),
                own_created_at: Some(persisted.created_at),
                armed: true,
                mutation_guard: None,
            };
        }
        // Claim held until detached cleanup settles (finding 14).
        for _ in 0..50 {
            if state.find_route(&route.alias).is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(state.find_route(&route.alias).is_none());
        // The delete runs detached: poll briefly for it to land.
        for _ in 0..50 {
            if store
                .get_route(&route.alias)
                .await
                .expect("get route")
                .is_none()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!(
            "cancelled create must delete its persisted row, alias {} still stored",
            route.alias
        );
    }

    /// Regression (finding 14): a cancelled create's detached
    /// cleanup must never delete a SUCCESSOR route's row. The
    /// successor carries a different `created_at`; the cleanup
    /// (scoped to its own operation's row) leaves it intact, and
    /// the alias claim is held until cleanup finishes so a retry
    /// 409s rather than racing the delete.
    #[tokio::test]
    async fn route_claim_cleanup_never_deletes_successor_row() {
        let store = Store::connect_memory().await.expect("memory store");
        let state = GatewayState::with_store(
            Vec::new(),
            Vec::new(),
            None,
            "127.0.0.1:8080".parse().expect("bind"),
            Arc::new(UnavailableBackend),
            Some(store.clone()),
        )
        .expect("valid state");
        let route = Route {
            alias: "raced-model".to_string(),
            assignment_name: "raced-model".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        };
        assert!(state.insert_route(route.clone()));
        // Own (cancelled) create wrote created_at=1000...
        store
            .upsert_route(&RouteRecord {
                alias: route.alias.clone(),
                recipe_ids_json: r#"["recipes/test"]"#.to_string(),
                assignment_name: Some(route.assignment_name.clone()),
                fallback_assignment_names_json: None,
                owns_assignments: false,
                legacy_recipe_ids_json: None,
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_000_000,
            })
            .await
            .expect("own row");
        // ...then a successor REPLACED the row (different
        // created_at) before cleanup ran.
        store
            .delete_route(&route.alias)
            .await
            .expect("delete own row");
        store
            .upsert_route(&RouteRecord {
                alias: route.alias.clone(),
                recipe_ids_json: r#"["recipes/other"]"#.to_string(),
                assignment_name: Some(route.assignment_name.clone()),
                fallback_assignment_names_json: None,
                owns_assignments: false,
                legacy_recipe_ids_json: None,
                created_at: 1_700_000_500_000,
                updated_at: 1_700_000_500_000,
            })
            .await
            .expect("successor row");
        {
            let _guard = RouteClaimGuard {
                state: state.clone(),
                alias: route.alias.clone(),
                store: Some(store.clone()),
                own_created_at: Some(1_700_000_000_000),
                armed: true,
                mutation_guard: None,
            };
        }
        // Let the detached cleanup settle.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let survivor = store
            .get_route(&route.alias)
            .await
            .expect("get successor")
            .expect("successor row must survive cancelled cleanup");
        assert_eq!(survivor.created_at, 1_700_000_500_000);
        assert_eq!(survivor.recipe_ids_json, r#"["recipes/other"]"#);
    }

    #[test]
    fn rfc3339_utc_formats_known_epochs() {
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(format_rfc3339_utc(946_684_800), "2000-01-01T00:00:00+00:00");
        assert_eq!(
            format_rfc3339_utc(1_700_000_000),
            "2023-11-14T22:13:20+00:00"
        );
        assert_eq!(
            format_rfc3339_utc(1_709_208_000),
            "2024-02-29T12:00:00+00:00"
        );
        assert_eq!(
            format_rfc3339_utc(1_797_843_600),
            "2026-12-21T09:00:00+00:00"
        );
    }

    #[test]
    fn https_url_validation_mirrors_sibling_validator() {
        assert!(is_valid_https_url("https://example.com/a.deb"));
        assert!(is_valid_https_url("https://example.com:8443/a.deb"));
        assert!(is_valid_https_url("https://[2001:db8::1]/a.deb"));
        assert!(!is_valid_https_url("https:///a.deb"));
        assert!(!is_valid_https_url("https://"));
        assert!(!is_valid_https_url("http://example.com/a.deb"));
        assert!(!is_valid_https_url("https://exa mple.com/a.deb"));
        assert!(!is_valid_https_url(""));
    }
}
