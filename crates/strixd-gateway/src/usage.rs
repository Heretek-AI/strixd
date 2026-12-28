//! Per-request usage ledger recording (W2-04, unlocks S-71).
//!
//! Every inference request that reaches dispatch (`ensure_loaded`
//! succeeded) appends exactly one metadata-only row to
//! `usage_events` when its response body finishes, errors, or is
//! cancelled — the same drop point the S-37 `OutcomeRecorder`
//! already uses. Token figures come only from upstream-reported
//! `usage` blocks (non-stream JSON, the streaming terminal chunk,
//! or the translated-`Anthropic` `message_delta`); when the
//! upstream omits them the row records `tokens_source = "unknown"`
//! with NULL counts — never `0`, never a chars/4 estimate
//! presented as fact (Hal0's mock-at-full-authority usage figures
//! are the anti-pattern S-71 exists to avoid).
//!
//! Prompt/completion text never enters this module: extraction
//! reads only the closed `usage` shape, and attribution strings
//! pass through the S-11 redaction helpers at the write edge.

use std::time::Instant;

use serde_json::Value;
use strixd_store::UsageRecord;

use crate::{GatewayState, slot_id_for_assignment};

/// Closed `endpoint` labels stored in the ledger (migration 0008
/// CHECK, extended by migrations 0010 and 0011 for companion and
/// 7-modality endpoints). Native-`Anthropic` passthrough shares the
/// `messages` label with the translated path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endpoint {
    ChatCompletions,
    Messages,
    Responses,
    Embeddings,
    Rerank,
    AudioSpeech,
    AudioTranscriptions,
    AudioTranslations,
    ImageGenerations,
    ImageEdits,
    SystemOne,
    Classify,
}

impl Endpoint {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::Messages => "messages",
            Self::Responses => "responses",
            Self::Embeddings => "embeddings",
            Self::Rerank => "rerank",
            Self::AudioSpeech => "audio-speech",
            Self::AudioTranscriptions => "audio-transcriptions",
            Self::AudioTranslations => "audio-translations",
            Self::ImageGenerations => "images-generations",
            Self::ImageEdits => "images-edits",
            Self::SystemOne => "systemone",
            Self::Classify => "classify",
        }
    }
}

pub(crate) const TOKENS_UPSTREAM: &str = "upstream";
pub(crate) const TOKENS_UNKNOWN: &str = "unknown";

/// Immutable per-dispatch attribution captured before the upstream
/// call, so recording never re-derives identity after the fact
/// (a Route rewrite mid-request cannot re-attribute the row).
#[derive(Debug, Clone)]
pub(crate) struct UsageContext {
    pub endpoint: Endpoint,
    pub stream: bool,
    /// Client-facing model string from the request body (alias or
    /// Assignment name, as sent).
    pub model: String,
    /// Resolved `Route` alias: the alias row when the model named
    /// an alias, else the (unique) alias pointing at the named
    /// Assignment.
    pub route_alias: Option<String>,
    /// Resolved `Assignment` name (`Route.assignment_name` for an
    /// alias-named request; the model itself when it named an
    /// Assignment directly).
    pub assignment_name: Option<String>,
    /// `Recipe` id from the live `Slot` behind the alias — filled
    /// best-effort at dispatch (`None` when no live slot row names
    /// it, e.g. mock backends).
    pub recipe_id: Option<String>,
    /// `Engine` kebab-case name from the `UpstreamTarget`.
    pub engine: String,
    /// Live `Slot` id from the `UpstreamTarget`.
    pub slot_id: Option<String>,
}

impl UsageContext {
    /// Resolves route/assignment attribution for one dispatch.
    /// `model` is the client-sent model string; resolution mirrors
    /// the scheduler's authoritative two-map dispatch
    /// (Assignment-name first, then Route alias). `recipe_id` is
    /// resolved from the backend slot snapshot via the injective
    /// `slot_id_for_assignment` encoding.
    pub(crate) async fn resolve(
        state: &GatewayState,
        target: &crate::UpstreamTarget,
        model: &str,
        resolved_assignment: Option<&str>,
        endpoint: Endpoint,
        stream: bool,
    ) -> Self {
        let routes = state.routes_snapshot();
        // Assignment-first collision rule, mirroring the scheduler:
        // a model naming an Assignment referenced elsewhere resolves
        // to that Assignment; otherwise a Route alias uses the
        // concrete chain Assignment selected for this dispatch.
        let route_alias = routes
            .iter()
            .find(|r| r.alias == model)
            .map(|r| r.alias.clone())
            .or_else(|| {
                resolved_assignment.and_then(|assignment| {
                    routes
                        .iter()
                        .find(|r| r.assignment_names().contains(&assignment))
                        .map(|r| r.alias.clone())
                })
            })
            .or_else(|| {
                routes
                    .iter()
                    .find(|r| r.assignment_name == model)
                    .map(|r| r.alias.clone())
            });
        let assignment_name = resolved_assignment.map(str::to_string).or_else(|| {
            if routes.iter().any(|r| r.assignment_name == model) {
                Some(model.to_string())
            } else {
                routes
                    .iter()
                    .find(|r| r.alias == model)
                    .map(|r| r.assignment_name.clone())
            }
        });
        let recipe_id = {
            let slot_id = if target.slot_id.is_empty() {
                None
            } else {
                Some(target.slot_id.clone())
            };
            let from_target = match (&slot_id, &assignment_name) {
                (Some(id), _) if !id.is_empty() => Some(id.clone()),
                _ => assignment_name.as_deref().map(slot_id_for_assignment),
            };
            match from_target {
                Some(wanted) => state
                    .backend
                    .list_slots()
                    .await
                    .into_iter()
                    .find(|slot| slot.id == wanted)
                    .map(|slot| slot.recipe_id),
                None => None,
            }
        };
        Self {
            endpoint,
            stream,
            model: model.to_string(),
            route_alias,
            assignment_name,
            recipe_id,
            engine: target.engine.as_str().to_string(),
            slot_id: if target.slot_id.is_empty() {
                None
            } else {
                Some(target.slot_id.clone())
            },
        }
    }
}

/// Token counts extracted from an upstream `usage` object.
/// Field names mirror the wire keys (`prompt_tokens` etc.) —
/// the `tokens` postfix is the API shape, not incidental naming.
#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ExtractedUsage {
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

fn usage_i64(usage: &Value, key: &str) -> Option<i64> {
    usage.get(key).and_then(Value::as_i64).filter(|v| *v >= 0)
}

/// Extracts counts from an `OpenAI`-shaped `usage` object
/// (`prompt_tokens` / `completion_tokens` / `total_tokens`).
/// `total_tokens` is derived as prompt+completion only when both
/// were reported and the field itself is absent — a derivation
/// from reported figures, labelled `upstream` like its inputs.
pub(crate) fn extract_openai_usage(value: &Value) -> ExtractedUsage {
    let Some(usage) = value.get("usage") else {
        return ExtractedUsage::default();
    };
    let prompt = usage_i64(usage, "prompt_tokens");
    let completion = usage_i64(usage, "completion_tokens");
    let total = usage_i64(usage, "total_tokens").or(match (prompt, completion) {
        (Some(p), Some(c)) => p.checked_add(c),
        _ => None,
    });
    ExtractedUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
    }
}

/// Extracts counts from an `Anthropic`-shaped `usage` object
/// (`input_tokens` / `output_tokens` — also the `/v1/responses`
/// naming). An explicit `total_tokens` wins when present
/// (Responses API reports one); otherwise the total is derived
/// from the two reported counts.
pub(crate) fn extract_anthropic_usage(value: &Value) -> ExtractedUsage {
    let Some(usage) = value.get("usage") else {
        return ExtractedUsage::default();
    };
    let prompt = usage_i64(usage, "input_tokens");
    let completion = usage_i64(usage, "output_tokens");
    ExtractedUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: usage_i64(usage, "total_tokens").or(match (prompt, completion) {
            (Some(p), Some(c)) => p.checked_add(c),
            _ => None,
        }),
    }
}

impl ExtractedUsage {
    pub(crate) fn has_any(&self) -> bool {
        self.prompt_tokens.is_some()
            || self.completion_tokens.is_some()
            || self.total_tokens.is_some()
    }
}

/// Streaming usage tap: observes response chunks in the guarded
/// stream map and captures the terminal `usage` block.
///
/// Two wire shapes reach this tap:
/// - `OpenAI` SSE (also `/v1/responses` passthrough): data lines
///   are JSON chunks; a chunk whose `usage` object carries counts
///   is terminal usage. Chunks are inspected line-wise so a chunk
///   boundary inside a JSON document never loses the block.
/// - Translated `Anthropic`: the translator emits its own SSE
///   framing (`message_delta` with `usage.output_tokens`); input
///   tokens ride the `message_start` snapshot the translator
///   already parsed — the caller folds `input_tokens` into the
///   extracted usage via [`Extraction::merge_anthropic_input`].
///
/// Buffering is bounded: an unterminated line beyond
/// [`MAX_LINE_BYTES`] is dropped (usage capture degrades to
/// `unknown`, never to fabricated numbers).
const MAX_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
#[allow(clippy::struct_excessive_bools)] // presence mask + tap state; see fields
pub(crate) struct UsageTap {
    buffer: Vec<u8>,
    dropped_oversize: bool,
    pub extracted: ExtractedUsage,
    /// Original upstream counts captured before translation
    /// (review fix): translation zero-fills absent fields on the
    /// client wire; only these pre-translation figures (and
    /// genuine non-translated wire figures) may mark a field
    /// present in the ledger.
    pub original: ExtractedUsage,
    pub present_prompt: bool,
    pub present_completion: bool,
    pub present_total: bool,
    /// True only on the translated Anthropic path: wire merges
    /// there are translation output (zero-filled), so they never
    /// mark presence — only pre-translation originals do.
    pub translated: bool,
    /// Anthropic-shaped extraction seen (for input-token merge).
    pub anthropic: bool,
    /// An application-level SSE `error` event was observed
    /// (translated upstream errors arrive as `Ok` bytes with
    /// `type: "error"` — the HTTP status stays 200, so the tap
    /// is the only place the failure is visible).
    pub saw_error_event: bool,
}

impl UsageTap {
    /// Tap for the translated Anthropic path (W2-04 review):
    /// wire merges never mark presence (translation zero-fills).
    pub(crate) fn translated_tap() -> Self {
        Self {
            translated: true,
            ..Self::default()
        }
    }

    pub(crate) fn note_chunk(&mut self, chunk: &[u8]) {
        if self.dropped_oversize {
            return;
        }
        self.buffer.extend_from_slice(chunk);
        while let Some(pos) = self.buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=pos).collect();
            self.observe_line(&line);
        }
        if self.buffer.len() > MAX_LINE_BYTES {
            self.buffer.clear();
            self.dropped_oversize = true;
        }
    }

    fn observe_line(&mut self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let Some(rest) = text.trim().strip_prefix("data:") else {
            return;
        };
        let payload = rest.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type == "error" || value.get("error").is_some_and(Value::is_object) {
            self.saw_error_event = true;
            return;
        }
        if value.get("usage").is_some_and(Value::is_object) {
            if event_type == "message_delta" || value.get("delta").is_some() {
                self.merge(extract_anthropic_usage(&value));
                self.anthropic = true;
            } else {
                self.merge(extract_openai_usage(&value));
            }
            return;
        }
        // Anthropic `message_start` nests usage under `message`
        // and carries input tokens only.
        if event_type == "message_start" {
            if let Some(message) = value.get("message") {
                let extracted = extract_anthropic_usage(message);
                if extracted.prompt_tokens.is_some() {
                    self.merge_input_only(extracted);
                    self.anthropic = true;
                }
            }
            return;
        }
        // Responses API terminal event nests usage under `response`.
        if event_type == "response.completed"
            && let Some(response) = value.get("response")
        {
            let extracted = extract_anthropic_usage(response);
            if extracted.has_any() {
                self.merge(extracted);
            }
        }
    }

    /// Folds an `Anthropic`-shaped extraction (non-stream terminal
    /// JSON on the translated path) into the tap.
    pub(crate) fn merge_anthropic(&mut self, other: ExtractedUsage) {
        self.merge(other);
        self.anthropic = true;
    }

    /// Folds an `OpenAI`-shaped extraction (non-stream terminal
    /// JSON) into the tap, without marking the tap Anthropic.
    /// Genuine wire figures: fields present here count as
    /// reported (presence-marked by `merge` on non-translated
    /// taps).
    pub(crate) fn merge_openai(&mut self, other: ExtractedUsage) {
        self.merge(other);
    }

    /// Folds the *original upstream* `OpenAI` counts captured before
    /// translation (W2-04 review): recorded in the dedicated
    /// original slot and presence-marked, so translation
    /// zero-fills can never masquerade as reported usage (the
    /// translated wire merges via `merge_anthropic` deliberately
    /// do not mark presence). First original wins per field.
    pub(crate) fn merge_original(&mut self, other: ExtractedUsage) {
        if self.original.prompt_tokens.is_none() {
            self.original.prompt_tokens = other.prompt_tokens;
        }
        if self.original.completion_tokens.is_none() {
            self.original.completion_tokens = other.completion_tokens;
        }
        if self.original.total_tokens.is_none() {
            self.original.total_tokens = other.total_tokens;
        }
        self.mark_present(&other);
    }

    fn mark_present(&mut self, other: &ExtractedUsage) {
        if other.prompt_tokens.is_some() {
            self.present_prompt = true;
        }
        if other.completion_tokens.is_some() {
            self.present_completion = true;
        }
        if other.total_tokens.is_some() {
            self.present_total = true;
        }
    }

    /// Ledger-facing counts: originals win per field; otherwise
    /// wire figures count only where presence was marked (never
    /// from translated zero-fills). Total derives from the two
    /// effective halves when still absent.
    pub(crate) fn effective(&self) -> ExtractedUsage {
        let prompt = self.original.prompt_tokens.or_else(|| {
            self.present_prompt
                .then_some(self.extracted.prompt_tokens)
                .flatten()
        });
        let completion = self.original.completion_tokens.or_else(|| {
            self.present_completion
                .then_some(self.extracted.completion_tokens)
                .flatten()
        });
        let total = self
            .original
            .total_tokens
            .or_else(|| {
                self.present_total
                    .then_some(self.extracted.total_tokens)
                    .flatten()
            })
            .or(match (prompt, completion) {
                (Some(p), Some(c)) => p.checked_add(c),
                _ => None,
            });
        ExtractedUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
        }
    }

    fn merge(&mut self, other: ExtractedUsage) {
        if other.prompt_tokens.is_some() {
            self.extracted.prompt_tokens = other.prompt_tokens;
        }
        if other.completion_tokens.is_some() {
            self.extracted.completion_tokens = other.completion_tokens;
        }
        if other.total_tokens.is_some() {
            self.extracted.total_tokens = other.total_tokens;
        }
        // Presence: genuine wire figures mark their fields;
        // translated zero-fills (tap.translated) never do.
        if !self.translated {
            self.mark_present(&other);
        }
        if other.total_tokens.is_none()
            && let (Some(p), Some(c)) = (
                self.extracted.prompt_tokens,
                self.extracted.completion_tokens,
            )
        {
            // Both halves now known (e.g. Anthropic input from
            // `message_start` + output from `message_delta`):
            // re-derive the total from the reported figures.
            self.extracted.total_tokens = p.checked_add(c);
        }
    }

    fn merge_input_only(&mut self, other: ExtractedUsage) {
        if self.extracted.prompt_tokens.is_none() {
            self.extracted.prompt_tokens = other.prompt_tokens;
        }
        // Native `message_start` input is genuine wire presence
        // (review fix): without this mark `effective()` discards
        // the count. Translated taps never mark (zero-fills).
        if !self.translated && other.prompt_tokens.is_some() {
            self.present_prompt = true;
        }
    }
}

/// Outcome classification for one dispatched request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsageOutcome {
    Ok,
    Error(&'static str),
    Cancelled,
}

impl UsageOutcome {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error(_) => "error",
            Self::Cancelled => "cancelled",
        }
    }

    /// Maps a final HTTP status onto an outcome when token
    /// extraction already ran (non-stream terminal JSON): 5xx and
    /// transport failures are errors, everything else completed.
    pub(crate) fn from_http_status(status: i64) -> Self {
        if status >= 500 {
            Self::Error("upstream_error")
        } else {
            Self::Ok
        }
    }

    pub(crate) fn error_kind(self) -> Option<&'static str> {
        match self {
            Self::Error(kind) => Some(kind),
            _ => None,
        }
    }
}

/// One finished dispatch awaiting ledger persistence (grouped so
/// `record_usage` stays under the argument-count lint).
pub(crate) struct UsageFinish {
    pub request_id: Option<String>,
    pub http_status: Option<i64>,
    pub outcome: UsageOutcome,
    pub extracted: ExtractedUsage,
    pub started: Instant,
    pub ttft_ms: Option<f64>,
}

/// Builds the ledger row for one finished dispatch (token
/// honesty rules + write-edge redaction of attribution strings).
fn build_usage_row(ctx: &UsageContext, finish: &UsageFinish) -> UsageRecord {
    let duration_ms = f64::from_finite_or_zero(finish.started.elapsed().as_secs_f64() * 1000.0);
    let tokens_source = if finish.extracted.has_any() {
        TOKENS_UPSTREAM
    } else {
        TOKENS_UNKNOWN
    };
    let (prompt, completion, total) = if tokens_source == TOKENS_UPSTREAM {
        (
            finish.extracted.prompt_tokens,
            finish.extracted.completion_tokens,
            finish.extracted.total_tokens,
        )
    } else {
        (None, None, None)
    };
    let mut route_alias = ctx.route_alias.clone();
    let mut assignment_name = ctx.assignment_name.clone();
    let mut recipe_id = ctx.recipe_id.clone();
    let mut slot_id = ctx.slot_id.clone();
    for value in [
        &mut route_alias,
        &mut assignment_name,
        &mut recipe_id,
        &mut slot_id,
    ] {
        redact_attribution(value);
    }
    UsageRecord {
        id: 0,
        ts_ms: crate::now_unix_ms(),
        request_id: finish.request_id.clone(),
        route_alias,
        assignment_name,
        recipe_id,
        engine: ctx.engine.clone(),
        slot_id,
        endpoint: ctx.endpoint.as_str().to_string(),
        stream: ctx.stream,
        outcome: finish.outcome.label().to_string(),
        http_status: finish.http_status,
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        tokens_source: tokens_source.to_string(),
        ttft_ms: finish.ttft_ms.filter(|v| v.is_finite()),
        duration_ms: Some(duration_ms),
        error_kind: finish.outcome.error_kind().map(str::to_string),
    }
}

/// Persists the ledger row best-effort (recording must never fail
/// a completed response — the audit write pattern) and publishes
/// the persisted row on the S-41 bus as kind `usage` (W2-05),
/// beside `telemetry`/`audit`/`slot`. No store configured
/// (stateless/test states) is a no-op.
pub(crate) async fn record_usage(state: &GatewayState, ctx: &UsageContext, finish: UsageFinish) {
    let Some(store) = state.store.clone() else {
        return;
    };
    let row = build_usage_row(ctx, &finish);
    match store.insert_usage_event(&row).await {
        Ok(persisted) => {
            state.event_bus.publish(
                "usage",
                if persisted.outcome == "ok" {
                    "info"
                } else {
                    "error"
                },
                serde_json::json!({
                    "id": persisted.id,
                    "ts_ms": persisted.ts_ms,
                    "request_id": persisted.request_id,
                    "route_alias": persisted.route_alias,
                    "assignment_name": persisted.assignment_name,
                    "recipe_id": persisted.recipe_id,
                    "engine": persisted.engine,
                    "slot_id": persisted.slot_id,
                    "endpoint": persisted.endpoint,
                    "stream": persisted.stream,
                    "outcome": persisted.outcome,
                    "http_status": persisted.http_status,
                    "prompt_tokens": persisted.prompt_tokens,
                    "completion_tokens": persisted.completion_tokens,
                    "total_tokens": persisted.total_tokens,
                    "tokens_source": persisted.tokens_source,
                    "ttft_ms": persisted.ttft_ms,
                    "duration_ms": persisted.duration_ms,
                    "error_kind": persisted.error_kind,
                }),
            );
        }
        Err(error) => {
            tracing::warn!(
                error = %error,
                endpoint = ctx.endpoint.as_str(),
                model = %strixd_core::redaction::redact_log_line(&ctx.model),
                "failed to persist usage row (continuing without persistence)"
            );
        }
    }
}

trait FiniteOrZero {
    fn from_finite_or_zero(value: f64) -> f64;
}

impl FiniteOrZero for f64 {
    fn from_finite_or_zero(value: f64) -> f64 {
        if value.is_finite() { value } else { 0.0 }
    }
}

/// S-11 write-edge redaction for the attribution strings that
/// land in the ledger: route/assignment/recipe/slot ids are
/// operator-chosen names, but the choke-point helpers still run
/// so a secret-shaped name can never persist verbatim.
pub(crate) fn redact_attribution(value: &mut Option<String>) {
    if let Some(text) = value.as_deref() {
        *value = Some(strixd_core::redaction::redact_log_line(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_usage_extraction_and_total_derivation() {
        let value = serde_json::json!({
            "usage": {"prompt_tokens": 11, "completion_tokens": 3}
        });
        let extracted = extract_openai_usage(&value);
        assert_eq!(extracted.prompt_tokens, Some(11));
        assert_eq!(extracted.completion_tokens, Some(3));
        assert_eq!(extracted.total_tokens, Some(14));
    }

    #[test]
    fn openai_usage_missing_is_unknown() {
        let value = serde_json::json!({"choices": []});
        assert!(!extract_openai_usage(&value).has_any());
        let negative = serde_json::json!({"usage": {"prompt_tokens": -1}});
        assert!(!extract_openai_usage(&negative).has_any());
    }

    #[test]
    fn anthropic_usage_extraction() {
        let value = serde_json::json!({
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let extracted = extract_anthropic_usage(&value);
        assert_eq!(extracted.prompt_tokens, Some(10));
        assert_eq!(extracted.completion_tokens, Some(5));
        assert_eq!(extracted.total_tokens, Some(15));
    }

    #[test]
    fn tap_captures_terminal_openai_chunk_across_boundaries() {
        let mut tap = UsageTap::default();
        tap.note_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
        tap.note_chunk(b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,");
        tap.note_chunk(b"\"completion_tokens\":2,\"total_tokens\":9}}\n\n");
        tap.note_chunk(b"data: [DONE]\n\n");
        assert_eq!(tap.extracted.prompt_tokens, Some(7));
        assert_eq!(tap.extracted.completion_tokens, Some(2));
        assert_eq!(tap.extracted.total_tokens, Some(9));
    }

    #[test]
    fn effective_retains_native_message_start_input() {
        // Review fix (PR #174 round 2): native message_start
        // input must survive presence filtering in effective() —
        // (42, 6, 48), not (NULL, 6, NULL).
        let mut tap = UsageTap::default();
        tap.note_chunk(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":42,\"output_tokens\":0}}}\n\n",
        );
        tap.note_chunk(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":6}}\n\n",
        );
        let effective = tap.effective();
        assert_eq!(effective.prompt_tokens, Some(42));
        assert_eq!(effective.completion_tokens, Some(6));
        assert_eq!(effective.total_tokens, Some(48));
    }

    #[test]
    fn effective_excludes_translated_zero_fills() {
        // Translated wire merges never mark presence: zero-filled
        // fields stay unknown in effective() until originals land.
        let mut tap = UsageTap::translated_tap();
        tap.note_chunk(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}}\n\n",
        );
        tap.note_chunk(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{},\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}\n\n",
        );
        let effective = tap.effective();
        assert_eq!(effective.prompt_tokens, None);
        assert_eq!(effective.completion_tokens, None);
    }

    #[test]
    fn tap_captures_anthropic_delta_and_start_input() {
        let mut tap = UsageTap::default();
        tap.note_chunk(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":42,\"output_tokens\":0}}}\n\n",
        );
        tap.note_chunk(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":6}}\n\n",
        );
        assert_eq!(tap.extracted.prompt_tokens, Some(42));
        assert_eq!(tap.extracted.completion_tokens, Some(6));
        assert_eq!(tap.extracted.total_tokens, Some(48));
        assert!(tap.anthropic);
    }
}
