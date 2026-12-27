//! Machine-readable reasoning capability contract and fail-fast
//! effective-reasoning resolution.
//!
//! Ported/adapted from `MBufo` `src/core/reasoning.hpp` and the request
//! parsers in `src/cli/serve/chat_request.cpp` and
//! `src/cli/serve/http_server.cpp` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026
//! gufo contributors, MIT License). See `THIRD_PARTY_NOTICES.md`.
//!
//! The capability table is the single source of truth for `/v1/models`
//! metadata, request validation, and applied-reasoning feedback. An
//! unmapped/unknown family preserves pass-through behavior: options are
//! never rejected or silently rewritten for `ThinkingSupport::Unknown`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Provider-neutral reasoning levels accepted by the HTTP surfaces.
///
/// Model formatters map these onto their native, smaller effort sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Smallest effort step.
    Minimal,
    /// Low effort.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// Extra-high effort.
    XHigh,
    /// Largest effort step.
    Max,
}

impl ReasoningEffort {
    /// Parses the canonical wire spelling (`minimal`, `low`, `medium`,
    /// `high`, `xhigh`, `max`).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    /// Canonical wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-request reasoning controls parsed from a wire dialect.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReasoningOptions {
    /// Enable/disable thinking; `None` leaves the default in charge.
    pub enabled: Option<bool>,
    /// Requested effort level.
    pub effort: Option<ReasoningEffort>,
    /// Whether to preserve thinking content across turns.
    pub preserve_thinking: Option<bool>,
    /// Reasoning token budget.
    pub budget_tokens: Option<usize>,
}

/// How well the server can introspect a model family's thinking.
///
/// Unknown families fail safe to [`ThinkingSupport::Unknown`]
/// (pass-through, never fail-fast).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingSupport {
    /// Cannot introspect the family: options pass through unchanged.
    #[default]
    Unknown,
    /// The family template honors the contract (possibly with limits).
    Native,
    /// The family cannot think at all; explicit `enabled=true` is a 400.
    None,
}

impl ThinkingSupport {
    /// Canonical lowercase wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Native => "native",
            Self::None => "none",
        }
    }
}

/// Machine-readable thinking contract of one model family.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningCapability {
    /// Introspection support level.
    pub support: ThinkingSupport,
    /// `false` for reasoning-only families: an explicit `enabled=false`
    /// is rejected instead of silently ignored.
    pub can_disable: bool,
    /// Off/none/zero-budget requests run at the lowest native effort
    /// instead of being refused.
    pub off_means_lowest_effort: bool,
    /// `false` when the family has no effort steps.
    pub can_select_effort: bool,
    /// Whether a token budget is enforced for this family.
    pub supports_budget: bool,
    /// Effort steps the family distinguishes, ascending.
    pub native_efforts: Vec<ReasoningEffort>,
    /// Effort applied when the request leaves effort unset.
    pub default_effort: ReasoningEffort,
    /// On/off applied when the request leaves enabled unset.
    pub default_enabled: bool,
    /// Hard ceiling applied to token budgets; `None` = unbounded.
    pub max_budget_tokens: Option<usize>,
}

impl Default for ReasoningCapability {
    fn default() -> Self {
        Self {
            support: ThinkingSupport::Unknown,
            can_disable: true,
            off_means_lowest_effort: false,
            can_select_effort: false,
            supports_budget: false,
            native_efforts: Vec::new(),
            default_effort: ReasoningEffort::XHigh,
            default_enabled: true,
            max_budget_tokens: None,
        }
    }
}

impl ReasoningCapability {
    /// The pass-through capability for unmapped families.
    #[must_use]
    pub fn unknown() -> Self {
        Self::default()
    }

    /// models.dev-shaped `reasoning` object advertised on `/v1/models`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "support": self.support.as_str(),
            "can_disable": self.can_disable,
            "can_select_effort": self.can_select_effort,
            "supports_budget": self.supports_budget,
            "efforts": self
                .native_efforts
                .iter()
                .map(|effort| effort.as_str())
                .collect::<Vec<_>>(),
            "default_effort": self.default_effort.as_str(),
            "default_enabled": self.default_enabled,
            "max_budget_tokens": self.max_budget_tokens,
        })
    }

    /// models.dev-shaped `reasoning_options` array derived from the
    /// same capability.
    #[must_use]
    pub fn options_json(&self) -> Value {
        let mut out = Vec::new();
        if self.support == ThinkingSupport::Native
            && self.can_select_effort
            && !self.native_efforts.is_empty()
        {
            let mut values: Vec<&str> = Vec::new();
            if self.can_disable {
                values.push("none");
            }
            values.extend(self.native_efforts.iter().map(|effort| effort.as_str()));
            out.push(json!({"type": "effort", "values": values}));
        } else if self.support == ThinkingSupport::Native && !self.can_select_effort {
            out.push(json!({"type": "toggle"}));
        }
        if self.supports_budget {
            out.push(json!({
                "type": "budget_tokens",
                "min": 1,
                "max": self.max_budget_tokens,
            }));
        }
        Value::Array(out)
    }
}

/// Model families with known reasoning contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReasoningFamily {
    /// Unmapped / pass-through.
    #[default]
    Unknown,
    /// Qwen 3.x family.
    Qwen,
    /// `DeepSeek` family.
    DeepSeek,
    /// Qwen Flash-Next family.
    FlashNext,
    /// Qwen 4 (always thinks).
    Qwen4,
    /// GPT-OSS (Harmony) family.
    GptOss,
    /// Inkling family.
    Inkling,
    /// Laguna family.
    Laguna,
    /// Llama family (unknown capability).
    Llama,
    /// Muse Glimmer family.
    Glimmer,
    /// Gemma 4 family.
    Gemma4,
    /// Liquid AI LFM3 family.
    Lfm3,
    /// Hy4 Flash family.
    Hy4Flash,
    /// `NemoChonk` family.
    NemoChonk,
}

/// Single source of truth mapping each family to its capability.
#[must_use]
pub fn capability_for_family(family: ReasoningFamily) -> ReasoningCapability {
    match family {
        ReasoningFamily::Qwen | ReasoningFamily::FlashNext => ReasoningCapability {
            support: ThinkingSupport::Native,
            can_disable: true,
            off_means_lowest_effort: false,
            can_select_effort: true,
            supports_budget: true,
            native_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::XHigh,
            ],
            default_effort: ReasoningEffort::XHigh,
            default_enabled: true,
            max_budget_tokens: None,
        },
        ReasoningFamily::Qwen4 => {
            let mut cap = capability_for_family(ReasoningFamily::FlashNext);
            cap.can_disable = false;
            cap.off_means_lowest_effort = true;
            cap
        }
        ReasoningFamily::DeepSeek => ReasoningCapability {
            support: ThinkingSupport::Native,
            can_select_effort: true,
            supports_budget: true,
            native_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::High,
                ReasoningEffort::Max,
            ],
            default_effort: ReasoningEffort::High,
            ..ReasoningCapability::default()
        },
        ReasoningFamily::GptOss => ReasoningCapability {
            support: ThinkingSupport::Native,
            can_disable: false,
            can_select_effort: true,
            supports_budget: false,
            native_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
            default_effort: ReasoningEffort::Medium,
            ..ReasoningCapability::default()
        },
        ReasoningFamily::Inkling => ReasoningCapability {
            support: ThinkingSupport::Native,
            can_disable: false,
            can_select_effort: true,
            supports_budget: true,
            native_efforts: vec![
                ReasoningEffort::Minimal,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
            ],
            default_effort: ReasoningEffort::High,
            ..ReasoningCapability::default()
        },
        ReasoningFamily::Laguna => ReasoningCapability {
            supports_budget: true,
            ..ReasoningCapability::default()
        },
        ReasoningFamily::Glimmer
        | ReasoningFamily::Gemma4
        | ReasoningFamily::Llama
        | ReasoningFamily::Unknown => ReasoningCapability::default(),
        ReasoningFamily::Lfm3 => ReasoningCapability {
            support: ThinkingSupport::Native,
            supports_budget: true,
            ..ReasoningCapability::default()
        },
        ReasoningFamily::Hy4Flash => ReasoningCapability {
            support: ThinkingSupport::Native,
            can_disable: true,
            can_select_effort: true,
            supports_budget: true,
            native_efforts: vec![ReasoningEffort::High],
            default_effort: ReasoningEffort::High,
            ..ReasoningCapability::default()
        },
        ReasoningFamily::NemoChonk => ReasoningCapability {
            support: ThinkingSupport::Native,
            can_disable: false,
            can_select_effort: true,
            supports_budget: false,
            native_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::High,
                ReasoningEffort::Max,
            ],
            default_effort: ReasoningEffort::High,
            ..ReasoningCapability::default()
        },
    }
}

/// Conservative family inference from a model/recipe/assignment
/// identifier (case-insensitive substring match). Unknown inputs stay
/// [`ReasoningFamily::Unknown`] so pass-through behavior is preserved.
#[must_use]
pub fn infer_family(identifier: &str) -> ReasoningFamily {
    let lowered = identifier.to_ascii_lowercase().replace('_', "-");
    let has = |needle: &str| lowered.contains(needle);
    if has("qwen4") || has("qwen-4") {
        return ReasoningFamily::Qwen4;
    }
    if has("flash-next") || has("flashnext") {
        return ReasoningFamily::FlashNext;
    }
    if has("qwen") {
        return ReasoningFamily::Qwen;
    }
    if has("deepseek") || has("deep-seek") {
        return ReasoningFamily::DeepSeek;
    }
    if has("gpt-oss") || has("gptoss") {
        return ReasoningFamily::GptOss;
    }
    if has("inkling") {
        return ReasoningFamily::Inkling;
    }
    if has("laguna") {
        return ReasoningFamily::Laguna;
    }
    if has("gemma4") || has("gemma-4") {
        return ReasoningFamily::Gemma4;
    }
    if has("lfm3") || has("lfm-3") {
        return ReasoningFamily::Lfm3;
    }
    if has("glimmer") {
        return ReasoningFamily::Glimmer;
    }
    if has("hy4") || has("hy-4") || has("hy-v4") {
        return ReasoningFamily::Hy4Flash;
    }
    if has("nemochonk") || has("nemo-chonk") {
        return ReasoningFamily::NemoChonk;
    }
    if has("llama") {
        return ReasoningFamily::Llama;
    }
    ReasoningFamily::Unknown
}

/// Capability for an arbitrary model/recipe/assignment identifier.
#[must_use]
pub fn capability_for_identifier(identifier: &str) -> ReasoningCapability {
    capability_for_family(infer_family(identifier))
}

/// Capability from ordered candidate identifiers (first mapped family
/// wins; all unknown yields [`ReasoningCapability::unknown`]).
#[must_use]
pub fn capability_for_identifiers<'a>(
    identifiers: impl IntoIterator<Item = &'a str>,
) -> ReasoningCapability {
    for identifier in identifiers {
        let family = infer_family(identifier);
        if family != ReasoningFamily::Unknown {
            return capability_for_family(family);
        }
    }
    ReasoningCapability::unknown()
}

/// What the resolver actually applied, echoed back on responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasoningApplied {
    /// Whether thinking is enabled after resolution.
    pub enabled: bool,
    /// Effective effort after collapsing to native steps.
    pub effort: ReasoningEffort,
    /// Whether the requested effort was mapped/clamped/disabled.
    pub effort_mapped: bool,
    /// Whether the token budget was clamped to the family ceiling.
    pub budget_clamped: bool,
    /// Effective budget, `None` when unsupported or unbounded/absent.
    pub budget_tokens: Option<usize>,
}

impl ReasoningApplied {
    /// JSON shape echoed in response metadata.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "effort": self.effort.as_str(),
            "effort_mapped": self.effort_mapped,
            "budget_clamped": self.budget_clamped,
            "budget_tokens": self.budget_tokens,
        })
    }

    /// Header value (`on effort=...` / `off`, plus mapping flags).
    #[must_use]
    pub fn header_value(&self) -> String {
        if !self.enabled {
            return "off".to_string();
        }
        let mut out = format!("on effort={}", self.effort.as_str());
        if self.effort_mapped {
            out.push_str(" effort_mapped");
        }
        if self.budget_clamped {
            out.push_str(" budget_clamped");
        }
        out
    }
}

/// Errors returned while parsing or resolving reasoning controls.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReasoningError {
    /// Malformed wire value.
    #[error("{0}")]
    Invalid(String),
    /// Explicit control the model family cannot honor.
    #[error("{0}")]
    Unsupported(String),
}

impl ReasoningError {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }
}

/// Merges request options over defaults and enforces the family
/// capability. Fills unset fields from defaults, collapses effort to
/// the nearest native level at or below the request, and clamps
/// budgets. Returns an error for explicit requests the family cannot
/// honor. Never fails for [`ThinkingSupport::Unknown`].
#[allow(clippy::too_many_lines)]
pub fn resolve_effective_reasoning(
    cap: &ReasoningCapability,
    options: &mut ReasoningOptions,
    defaults: &ReasoningOptions,
) -> Result<ReasoningApplied, ReasoningError> {
    let explicit_off = options.enabled == Some(false);
    if options.enabled.is_none() {
        options.enabled = defaults.enabled;
    }
    if options.effort.is_none() {
        options.effort = defaults.effort;
    }
    if options.preserve_thinking.is_none() {
        options.preserve_thinking = defaults.preserve_thinking;
    }
    if options.budget_tokens.is_none() {
        options.budget_tokens = defaults.budget_tokens;
    }

    let mut raised = false;
    if cap.off_means_lowest_effort
        && !cap.native_efforts.is_empty()
        && (!options.enabled.unwrap_or(cap.default_enabled) || options.budget_tokens == Some(0))
    {
        options.enabled = Some(true);
        options.effort = cap.native_efforts.first().copied();
        if options.budget_tokens == Some(0) {
            options.budget_tokens = None;
        }
        raised = true;
    }

    let enabled = options.enabled.unwrap_or(cap.default_enabled);
    let reported_effort = options.effort.unwrap_or(cap.default_effort);

    if !enabled {
        if explicit_off
            && ((cap.support == ThinkingSupport::Native && !cap.can_disable)
                || cap.support == ThinkingSupport::None)
        {
            return Err(ReasoningError::unsupported(
                "model does not support disabling thinking (thinking is always on for this model family)",
            ));
        }
        if !explicit_off && cap.support == ThinkingSupport::Native && !cap.can_disable {
            // Soft server default off yields to an always-on family.
            options.enabled = None;
            return Ok(ReasoningApplied {
                enabled: true,
                effort: reported_effort,
                effort_mapped: false,
                budget_clamped: false,
                budget_tokens: options.budget_tokens,
            });
        }
        options.enabled = Some(false);
        return Ok(ReasoningApplied {
            enabled: false,
            effort: reported_effort,
            effort_mapped: false,
            budget_clamped: false,
            budget_tokens: None,
        });
    }
    if options.enabled.is_some() {
        options.enabled = Some(true);
    }

    let mut effort = reported_effort;
    let mut mapped = raised;
    // An effort below the family's smallest native step means no
    // measurable thinking: disable where the family allows it.
    if options.effort.is_some()
        && cap.can_select_effort
        && cap.can_disable
        && let Some(smallest) = cap.native_efforts.first()
        && effort < *smallest
    {
        options.enabled = Some(false);
        return Ok(ReasoningApplied {
            enabled: false,
            effort,
            effort_mapped: true,
            budget_clamped: false,
            budget_tokens: None,
        });
    }
    if options.effort.is_some() && cap.can_select_effort && !cap.native_efforts.is_empty() {
        let mut best = cap.native_efforts[0];
        for native in &cap.native_efforts {
            if *native <= effort {
                best = *native;
            } else {
                break;
            }
        }
        mapped = mapped || best != effort;
        effort = best;
        options.effort = Some(effort);
    }

    let mut budget = options.budget_tokens;
    let mut clamped = false;
    if let (Some(current), Some(max)) = (budget, cap.max_budget_tokens)
        && current > max
    {
        budget = Some(max);
        options.budget_tokens = budget;
        clamped = true;
    }
    if !cap.supports_budget {
        budget = None;
    }
    Ok(ReasoningApplied {
        enabled: true,
        effort,
        effort_mapped: mapped,
        budget_clamped: clamped,
        budget_tokens: budget,
    })
}

fn assign_enabled(options: &mut ReasoningOptions, enabled: bool) -> Result<(), ReasoningError> {
    if let Some(existing) = options.enabled
        && existing != enabled
    {
        return Err(ReasoningError::invalid(
            "reasoning controls disagree about whether thinking is enabled",
        ));
    }
    options.enabled = Some(enabled);
    Ok(())
}

fn assign_effort(
    options: &mut ReasoningOptions,
    value: &str,
    enable_thinking: bool,
) -> Result<(), ReasoningError> {
    if value == "off" || value == "none" {
        return assign_enabled(options, false);
    }
    let Some(effort) = ReasoningEffort::parse(value) else {
        return Err(ReasoningError::invalid(
            "reasoning_effort must be none, minimal, low, medium, high, xhigh, or max",
        ));
    };
    if let Some(existing) = options.effort
        && existing != effort
    {
        return Err(ReasoningError::invalid(
            "top-level and chat_template_kwargs reasoning_effort disagree",
        ));
    }
    options.effort = Some(effort);
    if enable_thinking {
        assign_enabled(options, true)?;
    }
    Ok(())
}

/// Parses `OpenAI` Chat/Responses-style reasoning controls:
/// `thinking`, `reasoning_effort`, `chat_template_kwargs`
/// (`enable_thinking`, `thinking_mode`, `reasoning_effort`,
/// `preserve_thinking`), and canonical/legacy budget fields
/// (`reasoning_budget_tokens`, `thinking_budget_tokens`).
pub fn parse_chat_reasoning(body: &Value) -> Result<ReasoningOptions, ReasoningError> {
    let mut options = ReasoningOptions::default();
    if let Some(thinking) = body.get("thinking") {
        let Some(object) = thinking.as_object() else {
            return Err(ReasoningError::invalid("'thinking' must be an object"));
        };
        let Some(kind) = object.get("type").and_then(Value::as_str) else {
            return Err(ReasoningError::invalid(
                "'thinking.type' must be enabled or disabled",
            ));
        };
        match kind {
            "enabled" => assign_enabled(&mut options, true)?,
            "disabled" => assign_enabled(&mut options, false)?,
            _ => {
                return Err(ReasoningError::invalid(
                    "'thinking.type' must be enabled or disabled",
                ));
            }
        }
    }
    if let Some(effort) = body.get("reasoning_effort")
        && !effort.is_null()
    {
        let Some(text) = effort.as_str() else {
            return Err(ReasoningError::invalid(
                "'reasoning_effort' must be a string",
            ));
        };
        assign_effort(&mut options, text, false)?;
    }
    if let Some(kwargs) = body.get("chat_template_kwargs") {
        let Some(object) = kwargs.as_object() else {
            return Err(ReasoningError::invalid(
                "'chat_template_kwargs' must be an object",
            ));
        };
        if let Some(enabled) = object.get("enable_thinking") {
            let Some(enabled) = enabled.as_bool() else {
                return Err(ReasoningError::invalid(
                    "'chat_template_kwargs.enable_thinking' must be a boolean",
                ));
            };
            assign_enabled(&mut options, enabled)?;
        }
        if let Some(mode) = object.get("thinking_mode") {
            let Some(mode) = mode.as_str() else {
                return Err(ReasoningError::invalid(
                    "'chat_template_kwargs.thinking_mode' must be a string",
                ));
            };
            if mode != "auto" {
                let enabled = matches!(mode, "thinking" | "on");
                if !enabled && !matches!(mode, "chat" | "off" | "none") {
                    return Err(ReasoningError::invalid(
                        "'chat_template_kwargs.thinking_mode' must be auto, thinking, or chat",
                    ));
                }
                assign_enabled(&mut options, enabled)?;
            }
        }
        if let Some(effort) = object.get("reasoning_effort") {
            let Some(text) = effort.as_str() else {
                return Err(ReasoningError::invalid(
                    "'chat_template_kwargs.reasoning_effort' must be a string",
                ));
            };
            let enable_thinking = options.enabled.unwrap_or(true);
            assign_effort(&mut options, text, enable_thinking)?;
        }
        if let Some(preserve) = object.get("preserve_thinking") {
            let Some(value) = preserve.as_bool() else {
                return Err(ReasoningError::invalid(
                    "'chat_template_kwargs.preserve_thinking' must be a boolean",
                ));
            };
            options.preserve_thinking = Some(value);
        }
    }
    parse_budget(&mut options, body)?;
    Ok(options)
}

fn parse_budget(options: &mut ReasoningOptions, body: &Value) -> Result<(), ReasoningError> {
    let mut field = "reasoning_budget_tokens";
    let mut value = body.get(field).filter(|value| !value.is_null());
    if value.is_none() {
        field = "thinking_budget_tokens";
        value = body.get(field).filter(|value| !value.is_null());
    }
    let Some(value) = value else {
        return Ok(());
    };
    let Some(number) = value.as_f64() else {
        return Err(ReasoningError::invalid(format!(
            "'{field}' must be an integer between -1 and 2147483647"
        )));
    };
    if !number.is_finite() || number.fract() != 0.0 || number < -1.0 || number > f64::from(i32::MAX)
    {
        return Err(ReasoningError::invalid(format!(
            "'{field}' must be an integer between -1 and 2147483647"
        )));
    }
    if number >= 0.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            options.budget_tokens = Some(number as usize);
        }
    }
    Ok(())
}

/// Parses Responses API `reasoning` object and `text.format` (no
/// side effects; `reasoning.summary` and `text.verbosity` are accepted
/// and ignored as in `MBufo`).
pub fn parse_responses_reasoning(body: &Value) -> Result<ReasoningOptions, ReasoningError> {
    let mut options = parse_chat_reasoning(body)?;
    if let Some(reasoning) = body.get("reasoning")
        && !reasoning.is_null()
    {
        let Some(object) = reasoning.as_object() else {
            return Err(ReasoningError::invalid("'reasoning' must be an object"));
        };
        for (key, value) in object {
            match key.as_str() {
                "summary" => {}
                "effort" => {
                    if value.is_null() {
                        continue;
                    }
                    let Some(text) = value.as_str() else {
                        return Err(ReasoningError::invalid(
                            "'reasoning.effort' must be a string",
                        ));
                    };
                    let mut parsed = ReasoningOptions::default();
                    assign_effort(&mut parsed, text, false)?;
                    if let Some(enabled) = parsed.enabled {
                        options.enabled = Some(enabled);
                    }
                    if let Some(effort) = parsed.effort {
                        options.effort = Some(effort);
                    }
                }
                other => {
                    return Err(ReasoningError::invalid(format!(
                        "unsupported reasoning member: {other}"
                    )));
                }
            }
        }
    }
    Ok(options)
}

/// Parses Anthropic Messages `thinking` and `output_config.effort`.
///
/// `thinking.type` is `enabled`, `adaptive`, or `disabled`; an enabled
/// thinking block may carry `budget_tokens`; `output_config.effort`
/// accepts `low`, `medium`, `high`, `xhigh`, `max` (Anthropic has no
/// `minimal`).
pub fn parse_anthropic_reasoning(body: &Value) -> Result<ReasoningOptions, ReasoningError> {
    let mut options = ReasoningOptions::default();
    if let Some(thinking) = body.get("thinking") {
        let Some(object) = thinking.as_object() else {
            return Err(ReasoningError::invalid("'thinking' must be an object"));
        };
        let Some(kind) = object.get("type").and_then(Value::as_str) else {
            return Err(ReasoningError::invalid(
                "'thinking.type' must be enabled, adaptive, or disabled",
            ));
        };
        if !matches!(kind, "enabled" | "adaptive" | "disabled") {
            return Err(ReasoningError::invalid(
                "'thinking.type' must be enabled, adaptive, or disabled",
            ));
        }
        if let Some(budget) = object.get("budget_tokens") {
            let valid = budget.as_f64().is_some_and(|value| {
                value.is_finite()
                    && value.fract() == 0.0
                    && value >= 1.0
                    && value <= f64::from(i32::MAX)
            });
            if !valid {
                return Err(ReasoningError::invalid(
                    "'thinking.budget_tokens' must be a positive integer at most 2147483647",
                ));
            }
            if kind == "enabled" {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    options.budget_tokens = budget.as_f64().map(|value| value as usize);
                }
            }
        }
        if let Some(display) = object.get("display")
            && !matches!(display.as_str(), Some("summarized" | "omitted" | "updates"))
        {
            return Err(ReasoningError::invalid(
                "'thinking.display' must be summarized, omitted, or updates",
            ));
        }
        if kind != "adaptive" {
            options.enabled = Some(kind == "enabled");
        }
    }
    if let Some(config) = body.get("output_config")
        && !config.is_null()
    {
        let Some(object) = config.as_object() else {
            return Err(ReasoningError::invalid("'output_config' must be an object"));
        };
        for (key, value) in object {
            if key != "effort" {
                return Err(ReasoningError::invalid(format!(
                    "unsupported output_config member: {key}"
                )));
            }
            if value.is_null() {
                continue;
            }
            let Some(effort) = value
                .as_str()
                .filter(|name| *name != "minimal")
                .and_then(ReasoningEffort::parse)
            else {
                return Err(ReasoningError::invalid(
                    "'output_config.effort' must be low, medium, high, xhigh, or max",
                ));
            };
            options.effort = Some(effort);
        }
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_table_matches_family_contracts() {
        let qwen = capability_for_family(ReasoningFamily::Qwen);
        assert_eq!(qwen.support, ThinkingSupport::Native);
        assert!(qwen.can_disable);
        assert_eq!(
            qwen.native_efforts,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::XHigh
            ]
        );
        assert_eq!(qwen.default_effort, ReasoningEffort::XHigh);
        assert!(qwen.supports_budget);

        let qwen4 = capability_for_family(ReasoningFamily::Qwen4);
        assert!(!qwen4.can_disable);
        assert!(qwen4.off_means_lowest_effort);

        let deepseek = capability_for_family(ReasoningFamily::DeepSeek);
        assert_eq!(
            deepseek.native_efforts,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::High,
                ReasoningEffort::Max
            ]
        );
        assert_eq!(deepseek.default_effort, ReasoningEffort::High);

        let gpt_oss = capability_for_family(ReasoningFamily::GptOss);
        assert!(!gpt_oss.can_disable);
        assert!(!gpt_oss.supports_budget);
        assert_eq!(gpt_oss.default_effort, ReasoningEffort::Medium);

        let unknown = capability_for_family(ReasoningFamily::Unknown);
        assert_eq!(unknown.support, ThinkingSupport::Unknown);
        assert!(unknown.options_json().as_array().is_some_and(Vec::is_empty));
    }

    #[test]
    fn unknown_family_passes_options_through_unchanged() {
        let cap = ReasoningCapability::unknown();
        let mut options = ReasoningOptions {
            enabled: Some(false),
            effort: Some(ReasoningEffort::Max),
            preserve_thinking: None,
            budget_tokens: Some(77),
        };
        let applied = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect("unknown never fails");
        assert!(!applied.enabled);
        assert_eq!(applied.effort, ReasoningEffort::Max);
        assert_eq!(applied.budget_tokens, None);
        assert!(!applied.effort_mapped);
    }

    #[test]
    fn explicit_off_on_always_on_family_fails_fast() {
        let cap = capability_for_family(ReasoningFamily::GptOss);
        let mut options = ReasoningOptions {
            enabled: Some(false),
            ..ReasoningOptions::default()
        };
        let error = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect_err("always-on family must reject explicit off");
        assert!(matches!(error, ReasoningError::Unsupported(_)));
        assert!(
            error
                .to_string()
                .contains("model does not support disabling thinking")
        );
        let mut options = ReasoningOptions {
            enabled: Some(false),
            ..ReasoningOptions::default()
        };
        let applied = resolve_effective_reasoning(
            &capability_for_family(ReasoningFamily::Qwen4),
            &mut options,
            &ReasoningOptions::default(),
        )
        .expect("qwen4 off means lowest effort");
        assert!(applied.enabled);
        assert_eq!(applied.effort, ReasoningEffort::Low);
        assert!(applied.effort_mapped);
    }

    #[test]
    fn none_on_qwen_disables_and_qwen_respects_explicit_effort() {
        let cap = capability_for_family(ReasoningFamily::Qwen);
        let mut options =
            parse_chat_reasoning(&json!({"reasoning_effort": "none"})).expect("parse");
        let applied = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect("qwen can disable");
        assert!(!applied.enabled);
        assert_eq!(options.enabled, Some(false));
        let mut options = ReasoningOptions {
            effort: Some(ReasoningEffort::Medium),
            ..ReasoningOptions::default()
        };
        let applied = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect("qwen effort");
        assert!(applied.enabled);
        assert_eq!(applied.effort, ReasoningEffort::Medium);
        assert!(!applied.effort_mapped);
    }

    #[test]
    fn soft_default_off_yields_to_always_on_family() {
        let cap = capability_for_family(ReasoningFamily::GptOss);
        let mut options = ReasoningOptions::default();
        let defaults = ReasoningOptions {
            enabled: Some(false),
            ..ReasoningOptions::default()
        };
        let applied = resolve_effective_reasoning(&cap, &mut options, &defaults)
            .expect("server default yields");
        assert!(applied.enabled);
        assert_eq!(options.enabled, None);
    }

    #[test]
    fn qwen_effort_collapses_and_reports_mapping() {
        let cap = capability_for_family(ReasoningFamily::Qwen);
        let mut options = ReasoningOptions {
            effort: Some(ReasoningEffort::Max),
            ..ReasoningOptions::default()
        };
        let applied = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect("collapse");
        assert_eq!(applied.effort, ReasoningEffort::XHigh);
        assert!(applied.effort_mapped);
        assert_eq!(options.effort, Some(ReasoningEffort::XHigh));
    }

    #[test]
    fn effort_below_smallest_native_disables_when_allowed() {
        let cap = capability_for_family(ReasoningFamily::Qwen);
        let mut options = ReasoningOptions {
            effort: Some(ReasoningEffort::Minimal),
            ..ReasoningOptions::default()
        };
        let applied = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect("below smallest");
        assert!(!applied.enabled);
        assert!(applied.effort_mapped);
        assert_eq!(options.enabled, Some(false));
    }

    #[test]
    fn qwen4_zero_budget_maps_to_lowest_effort() {
        let cap = capability_for_family(ReasoningFamily::Qwen4);
        let mut options = ReasoningOptions {
            budget_tokens: Some(0),
            ..ReasoningOptions::default()
        };
        let applied = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect("raise to lowest");
        assert!(applied.enabled);
        assert_eq!(applied.effort, ReasoningEffort::Low);
        assert!(applied.effort_mapped);
        assert_eq!(applied.budget_tokens, None);
        assert_eq!(options.budget_tokens, None);
    }

    #[test]
    fn budget_clamps_and_unsupported_budget_is_reported_absent() {
        let mut cap = capability_for_family(ReasoningFamily::Qwen);
        cap.max_budget_tokens = Some(16);
        let mut options = ReasoningOptions {
            budget_tokens: Some(100),
            ..ReasoningOptions::default()
        };
        let applied = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect("clamp");
        assert!(applied.budget_clamped);
        assert_eq!(applied.budget_tokens, Some(16));
        assert_eq!(options.budget_tokens, Some(16));

        let cap = capability_for_family(ReasoningFamily::GptOss);
        let mut options = ReasoningOptions {
            budget_tokens: Some(32),
            ..ReasoningOptions::default()
        };
        let applied = resolve_effective_reasoning(&cap, &mut options, &ReasoningOptions::default())
            .expect("unsupported budget");
        assert_eq!(applied.budget_tokens, None);
        assert!(!applied.budget_clamped);
    }

    #[test]
    fn json_shapes_and_header_match_contract() {
        let cap = capability_for_family(ReasoningFamily::Qwen);
        let json = cap.to_json();
        assert_eq!(json["support"], "native");
        assert_eq!(json["efforts"], json!(["low", "medium", "xhigh"]));
        assert_eq!(json["default_effort"], "xhigh");
        assert_eq!(json["max_budget_tokens"], Value::Null);
        assert_eq!(
            cap.options_json(),
            json!([
                {"type": "effort", "values": ["none", "low", "medium", "xhigh"]},
                {"type": "budget_tokens", "min": 1, "max": null}
            ])
        );
        let applied = ReasoningApplied {
            enabled: true,
            effort: ReasoningEffort::XHigh,
            effort_mapped: true,
            budget_clamped: true,
            budget_tokens: Some(8),
        };
        assert_eq!(
            applied.header_value(),
            "on effort=xhigh effort_mapped budget_clamped"
        );
        assert_eq!(
            ReasoningApplied {
                enabled: false,
                ..applied
            }
            .header_value(),
            "off"
        );
        assert_eq!(applied.to_json()["budget_tokens"], 8);
    }

    #[test]
    fn chat_reasoning_parser_handles_dialects_and_conflicts() {
        let body = json!({
            "reasoning_effort": "high",
            "chat_template_kwargs": {"preserve_thinking": true},
            "reasoning_budget_tokens": 32
        });
        let parsed = parse_chat_reasoning(&body).expect("parse");
        assert_eq!(parsed.effort, Some(ReasoningEffort::High));
        assert_eq!(parsed.preserve_thinking, Some(true));
        assert_eq!(parsed.budget_tokens, Some(32));

        let legacy = json!({"thinking_budget_tokens": 7});
        assert_eq!(
            parse_chat_reasoning(&legacy).expect("legacy").budget_tokens,
            Some(7)
        );
        let negative = json!({"reasoning_budget_tokens": -1});
        assert_eq!(
            parse_chat_reasoning(&negative)
                .expect("default")
                .budget_tokens,
            None
        );
        let none = json!({"reasoning_effort": "none"});
        assert_eq!(
            parse_chat_reasoning(&none).expect("none").enabled,
            Some(false)
        );
        let conflict = json!({
            "thinking": {"type": "enabled"},
            "chat_template_kwargs": {"enable_thinking": false}
        });
        assert!(parse_chat_reasoning(&conflict).is_err());
        let bad_budget = json!({"reasoning_budget_tokens": 1.5});
        assert!(parse_chat_reasoning(&bad_budget).is_err());
    }

    #[test]
    fn responses_reasoning_parser_handles_effort_and_rejects_extras() {
        let parsed = parse_responses_reasoning(&json!({
            "reasoning": {"effort": "max", "summary": "auto"}
        }))
        .expect("parse responses");
        assert_eq!(parsed.effort, Some(ReasoningEffort::Max));
        assert!(
            parse_responses_reasoning(&json!({
                "reasoning": {"effort": "none", "bogus": 1}
            }))
            .is_err()
        );
    }

    #[test]
    fn anthropic_reasoning_parser_handles_thinking_and_output_config() {
        let parsed = parse_anthropic_reasoning(&json!({
            "thinking": {"type": "enabled", "budget_tokens": 1024, "display": "summarized"},
            "output_config": {"effort": "high"}
        }))
        .expect("parse anthropic");
        assert_eq!(parsed.enabled, Some(true));
        assert_eq!(parsed.budget_tokens, Some(1024));
        assert_eq!(parsed.effort, Some(ReasoningEffort::High));

        let adaptive = parse_anthropic_reasoning(&json!({
            "thinking": {"type": "adaptive"}
        }))
        .expect("adaptive");
        assert_eq!(adaptive.enabled, None);

        let disabled = parse_anthropic_reasoning(&json!({
            "thinking": {"type": "disabled"}
        }))
        .expect("disabled");
        assert_eq!(disabled.enabled, Some(false));

        assert!(
            parse_anthropic_reasoning(&json!({"output_config": {"effort": "minimal"}})).is_err()
        );
        assert!(parse_anthropic_reasoning(&json!({"output_config": {"other": true}})).is_err());
        assert!(
            parse_anthropic_reasoning(
                &json!({"thinking": {"type": "enabled", "budget_tokens": 0}})
            )
            .is_err()
        );
    }

    #[test]
    fn infer_family_is_conservative() {
        assert_eq!(infer_family("gufo-qwen3.8-27b"), ReasoningFamily::Qwen);
        assert_eq!(
            infer_family("crucible-strix-halo/qwen4-exl3"),
            ReasoningFamily::Qwen4
        );
        assert_eq!(
            infer_family("crucible-strix-halo/deepseek-v4.1-flash-exl3"),
            ReasoningFamily::DeepSeek
        );
        assert_eq!(infer_family("gpt_oss-120b"), ReasoningFamily::GptOss);
        assert_eq!(infer_family("llama-3.3-70b"), ReasoningFamily::Llama);
        assert_eq!(infer_family("some-random-model"), ReasoningFamily::Unknown);
        assert_eq!(
            capability_for_identifier("some-random-model").support,
            ThinkingSupport::Unknown
        );
    }
}
