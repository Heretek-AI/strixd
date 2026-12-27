//! Per-model sampling presets with value-independent override presence
//! semantics, deterministic filter order, and resolved-defaults metadata.
//!
//! Ported/adapted from `MBufo` `src/core/text_sampling_defaults.hpp` and
//! `src/core/sampling.hpp` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (Copyright (c) 2026
//! gufo contributors, MIT License). See `THIRD_PARTY_NOTICES.md`.
//!
//! This module is metadata/resolution only: the gateway default path
//! never mutates raw pass-through request bodies. Opt-in injection must
//! use [`SamplingOverrides`] presence tracking so an explicit `0`/`0.0`
//! always overrides a preset, and must keep the caller's grammar
//! constraint untouched.

use serde_json::{Value, json};

/// Serializes an `f32` preset value without binary-float noise
/// (`0.95f32` -> JSON `0.95`).
fn float_json(value: f32) -> Value {
    let rounded = (f64::from(value) * 1_000_000.0).round() / 1_000_000.0;
    json!(rounded)
}

/// Deterministic sampler filter order documented for client/agent
/// guidance (`MBufo` `sampling.hpp`: penalties, temperature, top-k,
/// top-p, min-p).
pub const SAMPLING_FILTER_ORDER: [&str; 5] =
    ["penalties", "temperature", "top_k", "top_p", "min_p"];

/// Known per-model sampling presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TextModelPreset {
    /// No preset; the configured sampling is used unchanged.
    #[default]
    Unspecified,
    /// Qwen 3.8 / Qwen Flash-Next official sampling.
    Qwen38,
    /// Qwen 3.5 family (same values as Qwen 3.8, distinct trigger).
    Qwen35,
    /// Liquid AI LFM3.
    Lfm3,
    /// `DeepSeek` V4 Flash agentic sampling.
    DeepSeekV4Flash,
    /// Gemma 4.
    Gemma4,
    /// GPT-OSS.
    GptOss,
    /// Muse Glimmer.
    Glimmer,
    /// Inkling.
    Inkling,
    /// Mistral 5 Nano.
    MistralNano,
}

impl TextModelPreset {
    /// Canonical name for metadata.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Qwen38 => "qwen38",
            Self::Qwen35 => "qwen35",
            Self::Lfm3 => "lfm3",
            Self::DeepSeekV4Flash => "deepseek-v4-flash",
            Self::Gemma4 => "gemma4",
            Self::GptOss => "gpt-oss",
            Self::Glimmer => "glimmer",
            Self::Inkling => "inkling",
            Self::MistralNano => "mistral-nano",
        }
    }

    /// Maps a GGUF architecture string exactly as `MBufo`'s
    /// `TextPreset` does (the `qwen4exp` / Flash-Next fingerprint is
    /// represented by `qwen4exp` here).
    #[must_use]
    pub fn from_architecture(architecture: &str) -> Self {
        match architecture {
            "deepseek4" => Self::DeepSeekV4Flash,
            "qwen4exp" => Self::Qwen38,
            "qwen35" | "qwen35moe" => Self::Qwen35,
            "lfm3" => Self::Lfm3,
            "gemma4" => Self::Gemma4,
            "gpt-oss" | "gptoss" => Self::GptOss,
            _ => Self::Unspecified,
        }
    }

    /// Conservative inference from a model/recipe identifier for
    /// metadata and opt-in defaults. Unknown identifiers stay
    /// [`Self::Unspecified`].
    #[must_use]
    pub fn infer_from_identifier(identifier: &str) -> Self {
        let lowered = identifier.to_ascii_lowercase().replace('_', "-");
        let has = |needle: &str| lowered.contains(needle);
        if has("qwen4exp") || has("flash-next") || has("qwen38") || has("qwen3.8") {
            return Self::Qwen38;
        }
        if has("qwen35") || has("qwen3.5") || has("qwen") {
            return Self::Qwen35;
        }
        if has("deepseek4") || has("deepseek-v4") || has("deepseek4.1") {
            return Self::DeepSeekV4Flash;
        }
        if has("lfm3") || has("lfm-3") {
            return Self::Lfm3;
        }
        if has("gemma4") || has("gemma-4") {
            return Self::Gemma4;
        }
        if has("gpt-oss") || has("gptoss") {
            return Self::GptOss;
        }
        if has("glimmer") {
            return Self::Glimmer;
        }
        if has("inkling") {
            return Self::Inkling;
        }
        if has("mistral-nano") || has("mistralnano") {
            return Self::MistralNano;
        }
        Self::Unspecified
    }
}

/// Model-independent sampling controls. Defaults match `MBufo`'s greedy
/// decoding defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingConfig {
    /// Temperature (0 = greedy).
    pub temperature: f32,
    /// Top-k (0 = disabled).
    pub top_k: i32,
    /// Top-p.
    pub top_p: f32,
    /// Min-p.
    pub min_p: f32,
    /// Min-keep.
    pub min_keep: usize,
    /// Seed (-1 = unseeded).
    pub seed: i64,
    /// Repetition penalty.
    pub repeat_penalty: f32,
    /// Repetition window.
    pub repeat_last_n: usize,
    /// Frequency penalty.
    pub frequency_penalty: f32,
    /// Presence penalty.
    pub presence_penalty: f32,
}

impl Default for SamplingConfig {
    fn default() -> Self {
        Self {
            temperature: 0.0,
            top_k: 0,
            top_p: 1.0,
            min_p: 0.0,
            min_keep: 0,
            seed: -1,
            repeat_penalty: 1.0,
            repeat_last_n: 64,
            frequency_penalty: 0.0,
            presence_penalty: 0.0,
        }
    }
}

impl SamplingConfig {
    /// JSON shape for resolved-defaults metadata (`/props` and
    /// `/v1/models` additive metadata).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "temperature": float_json(self.temperature),
            "top_k": self.top_k,
            "top_p": float_json(self.top_p),
            "min_p": float_json(self.min_p),
            "min_keep": self.min_keep,
            "seed": self.seed,
            "repeat_penalty": float_json(self.repeat_penalty),
            "repeat_last_n": self.repeat_last_n,
            "frequency_penalty": float_json(self.frequency_penalty),
            "presence_penalty": float_json(self.presence_penalty),
        })
    }
}

/// Presence of each sampling field in a request. Presence is
/// independent of value: an explicit zero must override a preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct SamplingOverrides {
    /// `temperature` was explicitly supplied.
    pub temperature: bool,
    /// `top_k` was explicitly supplied.
    pub top_k: bool,
    /// `top_p` was explicitly supplied.
    pub top_p: bool,
    /// `min_p` was explicitly supplied.
    pub min_p: bool,
    /// `min_keep` was explicitly supplied.
    pub min_keep: bool,
    /// `seed` was explicitly supplied.
    pub seed: bool,
    /// `repeat_penalty` was explicitly supplied.
    pub repeat_penalty: bool,
    /// `repeat_last_n` was explicitly supplied.
    pub repeat_last_n: bool,
    /// `frequency_penalty` was explicitly supplied.
    pub frequency_penalty: bool,
    /// `presence_penalty` was explicitly supplied.
    pub presence_penalty: bool,
}

impl SamplingOverrides {
    /// All fields present (used when merging a complete config).
    #[must_use]
    pub const fn all() -> Self {
        Self {
            temperature: true,
            top_k: true,
            top_p: true,
            min_p: true,
            min_keep: true,
            seed: true,
            repeat_penalty: true,
            repeat_last_n: true,
            frequency_penalty: true,
            presence_penalty: true,
        }
    }

    /// Records presence from a JSON request body. `null` counts as
    /// absent (inherit), matching `MBufo`'s nullable Chat defaults.
    #[must_use]
    pub fn from_request_json(body: &Value) -> Self {
        let present = |key: &str| body.get(key).is_some_and(|value| !value.is_null());
        Self {
            temperature: present("temperature"),
            top_k: present("top_k"),
            top_p: present("top_p"),
            min_p: present("min_p"),
            min_keep: present("min_keep"),
            seed: present("seed"),
            repeat_penalty: present("repeat_penalty"),
            repeat_last_n: present("repeat_last_n"),
            frequency_penalty: present("frequency_penalty"),
            presence_penalty: present("presence_penalty"),
        }
    }
}

/// Resolves a preset for `model` and `thinking` mode, then overlays
/// every explicitly supplied request field (including explicit zeros).
///
/// Preset values never alter caller grammar/constraints; this module
/// intentionally has no constraint field to preserve, and callers must
/// keep `response_format` outside sampling resolution.
#[must_use]
pub fn resolve_text_sampling(
    model: TextModelPreset,
    thinking: Option<bool>,
    configured: &SamplingConfig,
    supplied: &SamplingOverrides,
) -> SamplingConfig {
    if model == TextModelPreset::Unspecified {
        return configured.clone();
    }
    let mut result = SamplingConfig::default();
    match model {
        TextModelPreset::Gemma4 => {
            result.temperature = 1.0;
            result.top_p = 0.95;
            result.top_k = 64;
            result.min_p = 0.0;
            result.repeat_penalty = 1.0;
        }
        TextModelPreset::Glimmer => {
            result.temperature = 1.0;
            result.top_p = 0.95;
            result.top_k = 64;
            result.min_p = 0.0;
        }
        TextModelPreset::Inkling => {
            result.temperature = 1.0;
            result.top_p = 1.0;
            result.top_k = 0;
            result.min_p = 0.0;
        }
        TextModelPreset::MistralNano => {
            result.temperature = 1.0;
            result.top_p = 1.0;
            result.top_k = 0;
            result.min_p = 0.005;
        }
        TextModelPreset::GptOss => {
            result.temperature = 1.0;
            result.top_p = 1.0;
            result.top_k = 0;
            result.min_p = 0.0;
            result.repeat_penalty = 1.0;
        }
        TextModelPreset::Lfm3 => {
            result.temperature = 0.1;
            result.top_p = 1.0;
            result.top_k = 50;
            result.min_p = 0.0;
            result.repeat_penalty = 1.1;
        }
        TextModelPreset::Qwen38
        | TextModelPreset::Qwen35
        | TextModelPreset::DeepSeekV4Flash
        | TextModelPreset::Unspecified => {
            result.temperature = 1.0;
            result.top_p = 0.95;
            if matches!(model, TextModelPreset::Qwen38 | TextModelPreset::Qwen35) {
                result.top_k = 20;
                result.min_p = 0.0;
                if !thinking.unwrap_or(true) {
                    result.temperature = 0.7;
                    result.top_p = 0.95;
                    result.top_k = 40;
                    result.min_p = 0.05;
                    result.presence_penalty = 1.5;
                }
            }
        }
    }
    if supplied.temperature {
        result.temperature = configured.temperature;
    }
    if supplied.top_k {
        result.top_k = configured.top_k;
    }
    if supplied.top_p {
        result.top_p = configured.top_p;
    }
    if supplied.min_p {
        result.min_p = configured.min_p;
    }
    if supplied.min_keep {
        result.min_keep = configured.min_keep;
    }
    if supplied.seed {
        result.seed = configured.seed;
    }
    if supplied.repeat_penalty {
        result.repeat_penalty = configured.repeat_penalty;
    }
    if supplied.repeat_last_n {
        result.repeat_last_n = configured.repeat_last_n;
    }
    if supplied.frequency_penalty {
        result.frequency_penalty = configured.frequency_penalty;
    }
    if supplied.presence_penalty {
        result.presence_penalty = configured.presence_penalty;
    }
    result
}

/// First non-unspecified preset from ordered candidate identifiers.
#[must_use]
pub fn preset_for_identifiers<'a>(
    identifiers: impl IntoIterator<Item = &'a str>,
) -> TextModelPreset {
    for identifier in identifiers {
        let preset = TextModelPreset::infer_from_identifier(identifier);
        if preset != TextModelPreset::Unspecified {
            return preset;
        }
    }
    TextModelPreset::Unspecified
}

/// Injects resolved preset fields that are absent (or null) in `body`
/// without overwriting any explicitly supplied value, including
/// explicit zeros. Returns whether the body changed. Opt-in gateway
/// path only; callers must not invoke this on default pass-through.
pub fn inject_resolved_sampling(body: &mut serde_json::Value, resolved: &SamplingConfig) -> bool {
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let default = SamplingConfig::default();
    let differs = |left: f32, right: f32| left.to_bits() != right.to_bits();
    let entries: [(&str, bool, serde_json::Value); 10] = [
        (
            "temperature",
            differs(resolved.temperature, default.temperature),
            float_json(resolved.temperature),
        ),
        (
            "top_k",
            resolved.top_k != default.top_k,
            json!(resolved.top_k),
        ),
        (
            "top_p",
            differs(resolved.top_p, default.top_p),
            float_json(resolved.top_p),
        ),
        (
            "min_p",
            differs(resolved.min_p, default.min_p),
            float_json(resolved.min_p),
        ),
        (
            "min_keep",
            resolved.min_keep != default.min_keep,
            json!(resolved.min_keep),
        ),
        ("seed", resolved.seed != default.seed, json!(resolved.seed)),
        (
            "repeat_penalty",
            differs(resolved.repeat_penalty, default.repeat_penalty),
            float_json(resolved.repeat_penalty),
        ),
        (
            "repeat_last_n",
            resolved.repeat_last_n != default.repeat_last_n,
            json!(resolved.repeat_last_n),
        ),
        (
            "frequency_penalty",
            differs(resolved.frequency_penalty, default.frequency_penalty),
            float_json(resolved.frequency_penalty),
        ),
        (
            "presence_penalty",
            differs(resolved.presence_penalty, default.presence_penalty),
            float_json(resolved.presence_penalty),
        ),
    ];
    let mut changed = false;
    for (key, differs, value) in entries {
        if differs && object.get(key).is_none_or(serde_json::Value::is_null) {
            object.insert(key.to_string(), value);
            changed = true;
        }
    }
    changed
}

/// Resolved defaults metadata for ordered model/recipe identifiers and
/// thinking mode: the configuration a request that omits every sampling
/// field would get.
#[must_use]
pub fn resolved_sampling_metadata_for_identifiers<'a>(
    identifiers: impl IntoIterator<Item = &'a str>,
    thinking: Option<bool>,
) -> Value {
    let preset = preset_for_identifiers(identifiers);
    let resolved = resolve_text_sampling(
        preset,
        thinking,
        &SamplingConfig::default(),
        &SamplingOverrides::default(),
    );
    json!({
        "preset": preset.as_str(),
        "thinking": thinking,
        "filter_order": SAMPLING_FILTER_ORDER,
        "defaults": resolved.to_json(),
    })
}

/// Resolved defaults metadata for an identifier/thinking mode: the
/// configuration a request that omits every sampling field would get.
#[must_use]
pub fn resolved_sampling_metadata(identifier: &str, thinking: Option<bool>) -> Value {
    resolved_sampling_metadata_for_identifiers([identifier], thinking)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_applies_only_when_fields_absent() {
        let preset = TextModelPreset::Qwen35;
        let baseline = resolve_text_sampling(
            preset,
            Some(true),
            &SamplingConfig::default(),
            &SamplingOverrides::default(),
        );
        assert_eq!(baseline.temperature, 1.0);
        assert_eq!(baseline.top_p, 0.95);
        assert_eq!(baseline.top_k, 20);
        assert_eq!(baseline.presence_penalty, 0.0);

        let configured = SamplingConfig {
            temperature: 0.0,
            top_p: 0.8,
            ..SamplingConfig::default()
        };
        let supplied = SamplingOverrides {
            temperature: true,
            top_p: true,
            ..SamplingOverrides::default()
        };
        let merged = resolve_text_sampling(preset, Some(true), &configured, &supplied);
        assert_eq!(merged.temperature, 0.0, "explicit zero preserved");
        assert_eq!(merged.top_p, 0.8);
        assert_eq!(merged.top_k, 20, "absent fields take preset");
    }

    #[test]
    fn thinking_off_selects_anti_repetition_preset() {
        let resolved = resolve_text_sampling(
            TextModelPreset::Qwen38,
            Some(false),
            &SamplingConfig::default(),
            &SamplingOverrides::default(),
        );
        assert_eq!(resolved.temperature, 0.7);
        assert_eq!(resolved.top_p, 0.95);
        assert_eq!(resolved.top_k, 40);
        assert_eq!(resolved.min_p, 0.05);
        assert_eq!(resolved.presence_penalty, 1.5);

        let present = SamplingOverrides {
            presence_penalty: true,
            ..SamplingOverrides::default()
        };
        let configured = SamplingConfig::default();
        let resolved =
            resolve_text_sampling(TextModelPreset::Qwen38, Some(false), &configured, &present);
        assert_eq!(
            resolved.presence_penalty, 0.0,
            "explicit 0 overrides preset"
        );
    }

    #[test]
    fn unspecified_preset_returns_configured_unchanged() {
        let configured = SamplingConfig {
            temperature: 0.3,
            top_k: 7,
            seed: 42,
            ..SamplingConfig::default()
        };
        let resolved = resolve_text_sampling(
            TextModelPreset::Unspecified,
            Some(true),
            &configured,
            &SamplingOverrides::default(),
        );
        assert_eq!(resolved, configured);
    }

    #[test]
    fn architecture_mapping_matches_mbufo_table() {
        assert_eq!(
            TextModelPreset::from_architecture("deepseek4"),
            TextModelPreset::DeepSeekV4Flash
        );
        assert_eq!(
            TextModelPreset::from_architecture("qwen4exp"),
            TextModelPreset::Qwen38
        );
        assert_eq!(
            TextModelPreset::from_architecture("qwen35moe"),
            TextModelPreset::Qwen35
        );
        assert_eq!(
            TextModelPreset::from_architecture("gemma4"),
            TextModelPreset::Gemma4
        );
        assert_eq!(
            TextModelPreset::from_architecture("gpt-oss"),
            TextModelPreset::GptOss
        );
        assert_eq!(
            TextModelPreset::from_architecture("unknown"),
            TextModelPreset::Unspecified
        );
    }

    #[test]
    fn presence_marks_null_as_absent_and_zero_as_present() {
        let body = json!({
            "temperature": 0.0,
            "top_p": null,
            "presence_penalty": 0
        });
        let overrides = SamplingOverrides::from_request_json(&body);
        assert!(overrides.temperature);
        assert!(!overrides.top_p);
        assert!(overrides.presence_penalty);
        assert!(!overrides.seed);
    }

    #[test]
    fn resolved_metadata_exposes_preset_filter_order_and_defaults() {
        let metadata = resolved_sampling_metadata("model/gufo-qwen3.8-27b", Some(false));
        assert_eq!(metadata["preset"], "qwen38");
        assert_eq!(metadata["filter_order"], json!(SAMPLING_FILTER_ORDER));
        assert_eq!(metadata["defaults"]["presence_penalty"], 1.5);
        let unknown = resolved_sampling_metadata("llama-3", None);
        assert_eq!(unknown["preset"], "unspecified");
        assert_eq!(unknown["defaults"]["temperature"], 0.0);
    }

    #[test]
    fn preset_values_cover_every_table_row() {
        let rows = [
            (TextModelPreset::Gemma4, 1.0, 0.95, 64, 0.0, 1.0),
            (TextModelPreset::Glimmer, 1.0, 0.95, 64, 0.0, 1.0),
            (TextModelPreset::Inkling, 1.0, 1.0, 0, 0.0, 1.0),
            (TextModelPreset::MistralNano, 1.0, 1.0, 0, 0.005, 1.0),
            (TextModelPreset::GptOss, 1.0, 1.0, 0, 0.0, 1.0),
            (TextModelPreset::Lfm3, 0.1, 1.0, 50, 0.0, 1.1),
        ];
        for (preset, temp, top_p, top_k, min_p, repeat_penalty) in rows {
            let resolved = resolve_text_sampling(
                preset,
                None,
                &SamplingConfig::default(),
                &SamplingOverrides::default(),
            );
            assert_eq!(resolved.temperature, temp, "{preset:?}");
            assert_eq!(resolved.top_p, top_p, "{preset:?}");
            assert_eq!(resolved.top_k, top_k, "{preset:?}");
            assert_eq!(resolved.min_p, min_p, "{preset:?}");
            assert_eq!(resolved.repeat_penalty, repeat_penalty, "{preset:?}");
        }
    }

    #[test]
    fn opt_in_injection_fills_only_absent_fields_and_preserves_zero() {
        let mut body = serde_json::json!({
            "model": "qwen-model",
            "temperature": 0.0,
            "presence_penalty": 0.0,
            "messages": []
        });
        let resolved = resolve_text_sampling(
            TextModelPreset::Qwen38,
            Some(false),
            &SamplingConfig {
                temperature: 0.0,
                presence_penalty: 0.0,
                ..SamplingConfig::default()
            },
            &SamplingOverrides {
                temperature: true,
                presence_penalty: true,
                ..SamplingOverrides::default()
            },
        );
        assert!(inject_resolved_sampling(&mut body, &resolved));
        assert_eq!(body["temperature"], 0.0);
        assert_eq!(body["presence_penalty"], 0.0);
        assert_eq!(body["top_p"], 0.95);
        assert_eq!(body["top_k"], 40);
        assert_eq!(body["min_p"], 0.05);
        // Second call is a no-op.
        assert!(!inject_resolved_sampling(&mut body, &resolved));
    }

    #[test]
    fn identifier_preset_matches_first_known_candidate() {
        assert_eq!(
            preset_for_identifiers(["unknown-model", "gufo-qwen3.8-27b"]),
            TextModelPreset::Qwen38
        );
        assert_eq!(
            preset_for_identifiers(["llama-3", "other"]),
            TextModelPreset::Unspecified
        );
    }
}
