//! Operations / observability surfaces added for MB-05:
//! llama-compatible `GET /props` and `GET /slots` / `GET /v1/slots`,
//! Prometheus `GET /metrics`, and `Server-Timing` response headers.
//!
//! Adapted from `MBufo` `http_server.cpp` `/props`, `/slots`,
//! `/metrics` handlers and `Server-Timing` emission (pinned
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT, Copyright (c)
//! 2026 gufo contributors). Security delta: `model_path` is only
//! exposed to admin-tier callers (loopback/UI token/admin key) and
//! is `null` for inference-scoped keys.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use axum::Json;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::GatewayState;
use crate::authz::{ActorInfo, PresentedTier};

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PropsQuery {
    model: Option<String>,
}

fn actor_is_admin(actor: Option<&ActorInfo>) -> bool {
    actor.is_some_and(|actor| {
        matches!(
            actor.tier,
            PresentedTier::Loopback | PresentedTier::UiToken | PresentedTier::ApiKeyAdmin
        )
    })
}

async fn resolve_model_path(state: &GatewayState, model: &str) -> Option<String> {
    let assignments = state.backend.list_assignments().await.unwrap_or_default();
    let recipe_id = assignments
        .iter()
        .find(|assignment| assignment.name == model)
        .map(|assignment| assignment.recipe_id.clone());
    let path = recipe_id
        .as_deref()
        .and_then(|recipe| state.model_paths.get(recipe))
        .or_else(|| state.model_paths.get(model))?;
    Some(path.to_string_lossy().into_owned())
}

pub(crate) async fn props(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    Query(query): Query<PropsQuery>,
) -> Response {
    let routes = state.routes_snapshot();
    let requested = query.model.filter(|model| !model.trim().is_empty());
    let alias = requested
        .clone()
        .or_else(|| routes.first().map(|route| route.alias.clone()));
    let lookup_name = requested
        .as_deref()
        .or_else(|| routes.first().map(|route| route.assignment_name.as_str()))
        .unwrap_or_default();
    let admin = actor_is_admin(actor.as_ref().map(|Extension(actor)| actor));
    let model_path = if admin {
        resolve_model_path(&state, lookup_name)
            .await
            .map_or(Value::Null, Value::String)
    } else {
        Value::Null
    };
    let slots = state.backend.list_slots().await;
    let aliases: Vec<String> = routes.iter().map(|route| route.alias.clone()).collect();
    let body = json!({
        "model_alias": alias,
        "model_path": model_path,
        "model_path_redacted": !admin,
        "build_info": concat!("strixd ", env!("CARGO_PKG_VERSION")),
        "total_slots": slots.len(),
        "default_generation_settings": { "params": {} },
        "modalities": {
            "vision": { "enabled": false },
            "audio": { "enabled": false }
        },
        "model_aliases": aliases,
    });
    Json(body).into_response()
}

pub(crate) async fn slots(State(state): State<GatewayState>) -> Response {
    let slots = state.backend.list_slots().await;
    let mut out = Vec::with_capacity(slots.len());
    for slot in slots {
        let users = state.backend.in_use_count(&slot.id).await;
        let liveness = state.liveness.slot_view(&slot.id);
        let (admission_running, admission_queued) = state.admission.slot_snapshot(&slot.id);
        out.push(json!({
            "id": slot.id,
            "recipe_id": slot.recipe_id,
            "engine": slot.engine.as_str(),
            "state": slot.state.as_str(),
            "is_processing": users.is_some_and(|users| users > 0),
            "users": users,
            "stalled": slot.stalled,
            "wedged": liveness.wedged,
            "device_lost": liveness.device_lost,
            "active_requests": liveness.active_requests,
            "admission_running": admission_running,
            "admission_queued": admission_queued,
            "n_prompt_tokens": 0,
            "n_prompt_tokens_processed": 0,
            "n_decoded": 0,
            "n_ctx": null,
        }));
    }
    Json(Value::Array(out)).into_response()
}

fn escape_prometheus_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn push_metric(
    out: &mut String,
    name: &str,
    help: &str,
    kind: &str,
    value: impl std::fmt::Display,
) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
    let _ = writeln!(out, "{name} {value}");
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn metrics(State(state): State<GatewayState>) -> Response {
    let metrics = state.metrics.snapshot();
    let admission = state.admission.metrics_snapshot();
    let slots = state.backend.list_slots().await;
    let mut out = String::new();
    push_metric(&mut out, "strixd_up", "Gateway process up", "gauge", 1);
    push_metric(
        &mut out,
        "strixd_slots",
        "Live slot count",
        "gauge",
        slots.len(),
    );
    let mut states: BTreeMap<&str, usize> = BTreeMap::new();
    for slot in &slots {
        *states.entry(slot.state.as_str()).or_default() += 1;
    }
    out.push_str("# HELP strixd_slot_state Live slots by state\n# TYPE strixd_slot_state gauge\n");
    for (slot_state, count) in states {
        let _ = writeln!(
            out,
            "strixd_slot_state{{state=\"{}\"}} {count}",
            escape_prometheus_label(slot_state)
        );
    }
    for slot in &slots {
        let liveness = state.liveness.slot_view(&slot.id);
        let id = escape_prometheus_label(&slot.id);
        let _ = writeln!(
            out,
            "strixd_slot_active_requests{{slot=\"{id}\"}} {}",
            liveness.active_requests
        );
        let _ = writeln!(
            out,
            "strixd_slot_wedged{{slot=\"{id}\"}} {}",
            u8::from(liveness.wedged)
        );
        let _ = writeln!(
            out,
            "strixd_slot_device_lost{{slot=\"{id}\"}} {}",
            u8::from(liveness.device_lost)
        );
    }
    push_metric(
        &mut out,
        "strixd_admission_queued_total",
        "Total requests enqueued for admission",
        "counter",
        admission.queued_total,
    );
    push_metric(
        &mut out,
        "strixd_admission_admitted_total",
        "Total requests admitted",
        "counter",
        admission.admitted_total,
    );
    push_metric(
        &mut out,
        "strixd_admission_queue_depth",
        "Current queued admission waiters",
        "gauge",
        admission.queue_depth,
    );
    push_metric(
        &mut out,
        "strixd_admission_running",
        "Current admitted permits held",
        "gauge",
        admission.running,
    );
    let _ = writeln!(
        out,
        "# HELP strixd_admission_shed_total Requests rejected by admission reason"
    );
    let _ = writeln!(out, "# TYPE strixd_admission_shed_total counter");
    let _ = writeln!(
        out,
        "strixd_admission_shed_total{{reason=\"queue_full\"}} {}",
        admission.shed_queue_full
    );
    let _ = writeln!(
        out,
        "strixd_admission_shed_total{{reason=\"client_queue_full\"}} {}",
        admission.shed_client_queue_full
    );
    let _ = writeln!(
        out,
        "strixd_admission_shed_total{{reason=\"admission_timeout\"}} {}",
        admission.shed_admission_timeout
    );
    let _ = writeln!(
        out,
        "strixd_admission_shed_total{{reason=\"deadline_exceeded\"}} {}",
        admission.shed_deadline_exceeded
    );
    push_metric(
        &mut out,
        "strixd_requests_total",
        "Completed inference requests recorded",
        "counter",
        metrics.requests_total,
    );
    push_metric(
        &mut out,
        "strixd_requests_ok_total",
        "Completed inference requests with ok outcome",
        "counter",
        metrics.requests_ok,
    );
    push_metric(
        &mut out,
        "strixd_requests_failed_total",
        "Completed inference requests with error outcome",
        "counter",
        metrics.requests_failed,
    );
    push_metric(
        &mut out,
        "strixd_requests_cancelled_total",
        "Completed inference requests cancelled by client disconnect",
        "counter",
        metrics.requests_cancelled,
    );
    push_metric(
        &mut out,
        "strixd_stream_heartbeats_total",
        "SSE heartbeat comments emitted",
        "counter",
        metrics.stream_heartbeats_total,
    );
    push_metric(
        &mut out,
        "strixd_stream_backpressure_events_total",
        "Streams terminated by output budget",
        "counter",
        metrics.stream_backpressure_events_total,
    );
    push_metric(
        &mut out,
        "strixd_stream_deferred_headers_total",
        "Stream responses committed early with deferred upstream headers",
        "counter",
        metrics.stream_deferred_headers_total,
    );
    push_metric(
        &mut out,
        "strixd_slot_stall_events_total",
        "No-progress stall watchdog events",
        "counter",
        metrics.slot_stall_events_total,
    );
    push_metric(
        &mut out,
        "strixd_slot_device_lost_total",
        "Sticky device_lost transitions",
        "counter",
        metrics.slot_device_lost_total,
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        out,
    )
        .into_response()
}

/// Sets a `Server-Timing` response header from `(name, millis)`
/// entries. No-op when `entries` is empty.
pub(crate) fn set_server_timing(response: &mut Response, entries: &[(&str, f64)]) {
    if entries.is_empty() {
        return;
    }
    let rendered = entries
        .iter()
        .map(|(name, millis)| format!("{name};dur={millis:.1}"))
        .collect::<Vec<_>>()
        .join(", ");
    if let Ok(value) = HeaderValue::from_str(&rendered) {
        response.headers_mut().insert("server-timing", value);
    }
}
