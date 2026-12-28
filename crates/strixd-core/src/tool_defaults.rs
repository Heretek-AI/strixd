//! Operator-owned per-model tool defaults (`strixd.tool_defaults.v1`).
//!
//! This is the single source of truth shared by the API validation
//! (`PUT /api/v1/tool-defaults`), the schema endpoint consumed by
//! operator UIs (`GET /api/v1/tool-defaults`), and the runtime
//! resolution used by MCP tool handlers. Adapted from `MBufo`
//! (`dardeaw/MBufo`, commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT, Copyright (c) 2026
//! gufo contributors): the schema shape and the "LLM cannot
//! override layer-2 tuning args" contract are adapted from
//! `tools/mbufo-mcp/mbufo_mcp/organs/params.py` and
//! `tools/mbufo-mcp/params.schema.json`, narrowed to capabilities
//! strixd actually serves. See `THIRD_PARTY_NOTICES.md`.
//!
//! Every capability whose gateway route strixd serves is listed:
//! `llm`, `embedding`, `rerank`, `tts`, `asr`, `decision`, and `image`
//! (matching `RecipeTask`). `embedding` and `rerank` own the current
//! MCP organ tools and their operator-tunable parameters; the other
//! capabilities keep honest empty tables because their request
//! options are engine/request-owned and they have no MCP organ tool.

// Adapted from MBufo (dardeaw/MBufo commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b, MIT).
use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::CoreError;

/// Schema identifier stamped on the exported tool-defaults schema.
pub const TOOL_DEFAULTS_SCHEMA: &str = "strixd.tool_defaults.v1";

/// Inference capability that owns operator-tunable tool defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolCapability {
    /// Chat / completion models (state-only; never exposed as a tool).
    Llm,
    /// Embedding models (`POST /v1/embeddings`).
    Embedding,
    /// Rerank models (`POST /v1/rerank`, `POST /v2/rerank`).
    Rerank,
    /// Speech synthesis models (`POST /v1/audio/speech`).
    Tts,
    /// Speech recognition models (`POST /v1/audio/transcriptions`,
    /// `POST /v1/audio/translations`).
    Asr,
    /// Decision / classification models (`POST /v1/systemone`,
    /// `POST /v1/classify`).
    Decision,
    /// Image generation/editing models (`POST /v1/images/generations`,
    /// `POST /v1/images/edits`).
    Image,
}

impl ToolCapability {
    /// Every capability in canonical schema order.
    pub const ALL: [Self; 7] = [
        Self::Llm,
        Self::Embedding,
        Self::Rerank,
        Self::Tts,
        Self::Asr,
        Self::Decision,
        Self::Image,
    ];

    /// Wire/schema name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Embedding => "embedding",
            Self::Rerank => "rerank",
            Self::Tts => "tts",
            Self::Asr => "asr",
            Self::Decision => "decision",
            Self::Image => "image",
        }
    }

    /// Parses a wire/schema name.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "llm" => Some(Self::Llm),
            "embedding" => Some(Self::Embedding),
            "rerank" => Some(Self::Rerank),
            "tts" => Some(Self::Tts),
            "asr" => Some(Self::Asr),
            "decision" => Some(Self::Decision),
            "image" => Some(Self::Image),
            _ => None,
        }
    }
}

/// One operator-supplied parameter value. Integers and floats stay
/// distinct so validation can reject a float where an integer is
/// required and reject booleans everywhere numeric values are
/// expected (JSON booleans are not integers).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParamValue {
    /// Boolean parameter.
    Bool(bool),
    /// Integer parameter.
    Int(i64),
    /// Floating-point parameter (must be finite after validation).
    Float(f64),
    /// String or enum parameter.
    Str(String),
}

// Validated values are always finite; the marker `Eq` keeps
// `StrixdConfig`'s `Eq` derive while preserving exact comparison.
impl Eq for ParamValue {}

/// Static parameter default declaration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamDefault {
    /// No default: omit unless the operator supplies a value.
    None,
    /// Boolean default.
    Bool(bool),
    /// Integer default.
    Int(i64),
    /// Float default.
    Float(f64),
    /// String default.
    Str(&'static str),
}

impl ParamDefault {
    fn to_value(self) -> Option<ParamValue> {
        match self {
            Self::None => None,
            Self::Bool(value) => Some(ParamValue::Bool(value)),
            Self::Int(value) => Some(ParamValue::Int(value)),
            Self::Float(value) => Some(ParamValue::Float(value)),
            Self::Str(value) => Some(ParamValue::Str(value.to_string())),
        }
    }
}

/// Parameter kind and bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamKind {
    /// Boolean.
    Bool,
    /// Integer in an inclusive range.
    Int {
        /// Inclusive minimum.
        min: i64,
        /// Inclusive maximum.
        max: i64,
    },
    /// Finite float in an inclusive range.
    Float {
        /// Inclusive minimum.
        min: f64,
        /// Inclusive maximum.
        max: f64,
    },
    /// String with a maximum byte length.
    Str {
        /// Maximum UTF-8 byte length.
        max_len: usize,
    },
    /// Closed enum of allowed strings.
    Enum(&'static [&'static str]),
}

/// One operator-owned parameter definition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamDef {
    /// Backend/request field name.
    pub key: &'static str,
    /// Operator-facing label.
    pub label: &'static str,
    /// Type and bounds.
    pub kind: ParamKind,
    /// Default applied when the operator has no override.
    pub default: ParamDefault,
    /// Help text.
    pub help: &'static str,
}

const EMBEDDING_PARAMS: &[ParamDef] = &[
    ParamDef {
        key: "encoding_format",
        label: "Encoding Format",
        kind: ParamKind::Enum(&["float", "base64"]),
        default: ParamDefault::Str("float"),
        help: "Default encoding_format for tool-driven embedding requests",
    },
    ParamDef {
        key: "dimensions",
        label: "Dimensions",
        kind: ParamKind::Int {
            min: 1,
            max: 65_536,
        },
        default: ParamDefault::None,
        help: "Optional output dimensionality; omitted when unset so the engine default applies",
    },
];

const RERANK_PARAMS: &[ParamDef] = &[
    ParamDef {
        key: "top_n",
        label: "Top N",
        kind: ParamKind::Int { min: 1, max: 1_000 },
        default: ParamDefault::None,
        help: "Optional maximum number of reranked results; omitted when unset",
    },
    ParamDef {
        key: "return_documents",
        label: "Return Documents",
        kind: ParamKind::Bool,
        default: ParamDefault::Bool(false),
        help: "Whether rerank results include the source document text",
    },
];

/// Honest empty table for chat: chat models are state-only and not
/// exposed as MCP tools, so there are no LLM tool tuning defaults.
const LLM_PARAMS: &[ParamDef] = &[];

/// Honest empty table for TTS: requests carry their own synthesis
/// options and no MCP organ tool exposes operator defaults yet.
const TTS_PARAMS: &[ParamDef] = &[];

/// Honest empty table for ASR: requests carry their own transcription
/// options and no MCP organ tool exposes operator defaults yet.
const ASR_PARAMS: &[ParamDef] = &[];

/// Honest empty table for Decision: requests carry their own decision
/// contract options and no MCP organ tool exposes operator defaults yet.
const DECISION_PARAMS: &[ParamDef] = &[];

/// Honest empty table for Image generation: requests carry their own
/// generation/edit options and no MCP organ tool exposes operator
/// defaults yet.
const IMAGE_PARAMS: &[ParamDef] = &[];

/// Parameter definitions for `capability`.
#[must_use]
pub fn params_for(capability: ToolCapability) -> &'static [ParamDef] {
    match capability {
        ToolCapability::Llm => LLM_PARAMS,
        ToolCapability::Embedding => EMBEDDING_PARAMS,
        ToolCapability::Rerank => RERANK_PARAMS,
        ToolCapability::Tts => TTS_PARAMS,
        ToolCapability::Asr => ASR_PARAMS,
        ToolCapability::Decision => DECISION_PARAMS,
        ToolCapability::Image => IMAGE_PARAMS,
    }
}

/// Keys that are operator-owned for `capability` (LLM/tool callers
/// must not supply them).
#[must_use]
pub fn operator_param_keys(capability: ToolCapability) -> Vec<&'static str> {
    params_for(capability).iter().map(|def| def.key).collect()
}

fn param_def(capability: ToolCapability, key: &str) -> Option<&'static ParamDef> {
    params_for(capability).iter().find(|def| def.key == key)
}

/// Validates and normalizes one operator-supplied value against
/// `def`. Error text names the key and allowed bounds, never the
/// submitted value.
pub fn coerce_param(def: &ParamDef, value: &ParamValue) -> Result<ParamValue, CoreError> {
    let invalid = |message: String| CoreError::Validation(message);
    match &def.kind {
        ParamKind::Bool => match value {
            ParamValue::Bool(flag) => Ok(ParamValue::Bool(*flag)),
            _ => Err(invalid(format!("param '{}' must be a boolean", def.key))),
        },
        ParamKind::Int { min, max } => match value {
            ParamValue::Int(number) if *min <= *number && *number <= *max => {
                Ok(ParamValue::Int(*number))
            }
            _ => Err(invalid(format!(
                "param '{}' must be an integer in [{min}, {max}]",
                def.key
            ))),
        },
        ParamKind::Float { min, max } => {
            let number = match value {
                ParamValue::Float(number) => *number,
                ParamValue::Int(number) => {
                    #[allow(clippy::cast_precision_loss)]
                    let as_float = *number as f64;
                    as_float
                }
                _ => {
                    return Err(invalid(format!(
                        "param '{}' must be a finite number in [{min}, {max}]",
                        def.key
                    )));
                }
            };
            if number.is_finite() && *min <= number && number <= *max {
                Ok(ParamValue::Float(number))
            } else {
                Err(invalid(format!(
                    "param '{}' must be a finite number in [{min}, {max}]",
                    def.key
                )))
            }
        }
        ParamKind::Str { max_len } => match value {
            ParamValue::Str(text) if !text.is_empty() && text.len() <= *max_len => {
                Ok(ParamValue::Str(text.clone()))
            }
            _ => Err(invalid(format!(
                "param '{}' must be a non-empty string of at most {max_len} bytes",
                def.key
            ))),
        },
        ParamKind::Enum(allowed) => match value {
            ParamValue::Str(text) if allowed.contains(&text.as_str()) => {
                Ok(ParamValue::Str(text.clone()))
            }
            _ => Err(invalid(format!(
                "param '{}' must be one of {}",
                def.key,
                allowed.join(", ")
            ))),
        },
    }
}

/// Validates one operator override map for `capability`.
pub fn validate_params(
    capability: ToolCapability,
    params: &BTreeMap<String, ParamValue>,
) -> Result<BTreeMap<String, ParamValue>, CoreError> {
    let mut out = BTreeMap::new();
    for (key, value) in params {
        let Some(def) = param_def(capability, key) else {
            let allowed = operator_param_keys(capability);
            let allowed_text = if allowed.is_empty() {
                "(none)".to_string()
            } else {
                allowed.join(", ")
            };
            return Err(CoreError::Validation(format!(
                "unknown param '{key}' for {}; allowed: {allowed_text}",
                capability.as_str()
            )));
        };
        out.insert(key.clone(), coerce_param(def, value)?);
    }
    Ok(out)
}

/// One per-model operator defaults entry stored under `mcp.tool_defaults`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDefaultsEntry {
    /// Capability the defaults apply to.
    pub capability: ToolCapability,
    /// Model id (the stable `Assignment` name exposed by `/v1/models`).
    pub model_id: String,
    /// Operator-owned parameter overrides.
    #[serde(default)]
    pub params: BTreeMap<String, ParamValue>,
}

impl ToolDefaultsEntry {
    /// Validates capability, model id and every parameter.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.model_id.is_empty()
            || self.model_id.len() > 128
            || self
                .model_id
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(CoreError::Validation(
                "tool_defaults model_id must be a non-empty string without whitespace or control characters, at most 128 bytes"
                    .to_string(),
            ));
        }
        validate_params(self.capability, &self.params)?;
        Ok(())
    }
}

/// Validates the full list: per-entry validation plus duplicate
/// `(capability, model_id)` rejection.
pub fn validate_tool_defaults(entries: &[ToolDefaultsEntry]) -> Result<(), CoreError> {
    let mut seen: HashSet<(ToolCapability, &str)> = HashSet::new();
    for entry in entries {
        entry.validate()?;
        if !seen.insert((entry.capability, entry.model_id.as_str())) {
            return Err(CoreError::Validation(format!(
                "duplicate tool_defaults entry for {} model '{}'",
                entry.capability.as_str(),
                entry.model_id
            )));
        }
    }
    Ok(())
}

/// Resolves effective operator defaults for `(capability, model_id)`.
///
/// Returns `(effective_params, using_defaults)`: defaults come from
/// the schema, configured values override them, and keys whose
/// schema default is `None` are omitted unless configured.
#[must_use]
pub fn resolve_tool_params(
    capability: ToolCapability,
    model_id: &str,
    entries: &[ToolDefaultsEntry],
) -> (BTreeMap<String, ParamValue>, bool) {
    let configured = entries
        .iter()
        .find(|entry| entry.capability == capability && entry.model_id == model_id);
    let using_defaults = configured.is_none();
    let mut effective: BTreeMap<String, ParamValue> = BTreeMap::new();
    for def in params_for(capability) {
        let value = configured
            .and_then(|entry| entry.params.get(def.key))
            .and_then(|value| coerce_param(def, value).ok())
            .or_else(|| def.default.to_value());
        if let Some(value) = value {
            effective.insert(def.key.to_string(), value);
        }
    }
    (effective, using_defaults)
}

fn param_def_json(def: &ParamDef) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert(
        "key".to_string(),
        serde_json::Value::String(def.key.to_string()),
    );
    object.insert(
        "label".to_string(),
        serde_json::Value::String(def.label.to_string()),
    );
    object.insert(
        "help".to_string(),
        serde_json::Value::String(def.help.to_string()),
    );
    let (kind, extra) = match &def.kind {
        ParamKind::Bool => ("bool", serde_json::Map::new()),
        ParamKind::Int { min, max } => {
            let mut extra = serde_json::Map::new();
            extra.insert("min".to_string(), serde_json::json!(min));
            extra.insert("max".to_string(), serde_json::json!(max));
            ("int", extra)
        }
        ParamKind::Float { min, max } => {
            let mut extra = serde_json::Map::new();
            extra.insert("min".to_string(), serde_json::json!(min));
            extra.insert("max".to_string(), serde_json::json!(max));
            ("float", extra)
        }
        ParamKind::Str { max_len } => {
            let mut extra = serde_json::Map::new();
            extra.insert("max_len".to_string(), serde_json::json!(max_len));
            ("str", extra)
        }
        ParamKind::Enum(allowed) => {
            let mut extra = serde_json::Map::new();
            extra.insert("enum".to_string(), serde_json::json!(allowed));
            ("enum", extra)
        }
    };
    object.insert(
        "kind".to_string(),
        serde_json::Value::String(kind.to_string()),
    );
    object.insert(
        "default".to_string(),
        def.default
            .to_value()
            .map_or(serde_json::Value::Null, |value| {
                serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
            }),
    );
    object.extend(extra);
    serde_json::Value::Object(object)
}

/// Machine-readable schema for operator UIs and API validation
/// (mirrors `MBufo`'s `params.schema.json` shape, narrowed to the
/// capabilities strixd actually serves).
#[must_use]
pub fn tool_defaults_schema() -> serde_json::Value {
    let mut capabilities = serde_json::Map::new();
    for capability in ToolCapability::ALL {
        let rows: Vec<serde_json::Value> =
            params_for(capability).iter().map(param_def_json).collect();
        capabilities.insert(
            capability.as_str().to_string(),
            serde_json::Value::Array(rows),
        );
    }
    serde_json::json!({
        "schema": TOOL_DEFAULTS_SCHEMA,
        "operator_only": true,
        "capabilities": capabilities,
    })
}

/// Runtime MCP configuration (`[mcp]` in `config.toml`). Disabled by
/// default (fail closed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// Master switch for the `/mcp/admin` surface. Default `false`.
    #[serde(default)]
    pub enabled: bool,
    /// Double gate for inference capability ("organ") tools. Default
    /// `false`; an unfinished capability is never listed or callable
    /// unless both this and [`Self::enabled`] are true.
    #[serde(default)]
    pub expose_organ_tools: bool,
    /// Per-model operator tool defaults (single schema above).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_defaults: Vec<ToolDefaultsEntry>,
}

impl McpConfig {
    /// Validates tool defaults (fail closed at config load).
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_tool_defaults(&self.tool_defaults)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coerced(
        capability: ToolCapability,
        key: &str,
        value: &ParamValue,
    ) -> Result<ParamValue, CoreError> {
        let def = param_def(capability, key).expect("def");
        coerce_param(def, value)
    }

    #[test]
    fn schema_export_lists_all_seven_capabilities() {
        let schema = tool_defaults_schema();
        assert_eq!(schema["schema"], TOOL_DEFAULTS_SCHEMA);
        assert_eq!(schema["operator_only"], true);
        let caps = schema["capabilities"].as_object().expect("caps");
        assert_eq!(
            caps.keys().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "asr",
                "decision",
                "embedding",
                "image",
                "llm",
                "rerank",
                "tts"
            ]
        );
        assert_eq!(caps["llm"].as_array().expect("llm").len(), 0);
        for empty in ["asr", "decision", "image", "tts"] {
            assert_eq!(
                caps[empty].as_array().expect(empty).len(),
                0,
                "{empty} has an honest empty parameter table"
            );
        }
        let embedding = caps["embedding"].as_array().expect("embedding");
        let encoding = embedding
            .iter()
            .find(|row| row["key"] == "encoding_format")
            .expect("encoding_format");
        assert_eq!(encoding["kind"], "enum");
        assert_eq!(encoding["enum"], serde_json::json!(["float", "base64"]));
        assert_eq!(encoding["default"], "float");
        let dimensions = embedding
            .iter()
            .find(|row| row["key"] == "dimensions")
            .expect("dimensions");
        assert_eq!(dimensions["kind"], "int");
        assert_eq!(dimensions["min"], 1);
        assert_eq!(dimensions["max"], 65_536);
        assert!(dimensions["default"].is_null());
    }

    #[test]
    fn capability_wire_names_round_trip_all_seven_modalities() {
        let expected = [
            (ToolCapability::Llm, "llm"),
            (ToolCapability::Embedding, "embedding"),
            (ToolCapability::Rerank, "rerank"),
            (ToolCapability::Tts, "tts"),
            (ToolCapability::Asr, "asr"),
            (ToolCapability::Decision, "decision"),
            (ToolCapability::Image, "image"),
        ];
        assert_eq!(ToolCapability::ALL, expected.map(|(cap, _)| cap));
        for (capability, wire) in expected {
            assert_eq!(capability.as_str(), wire);
            assert_eq!(ToolCapability::parse(wire), Some(capability));
            let serialized = serde_json::to_string(&capability).expect("serialize");
            assert_eq!(serialized, format!("\"{wire}\""));
            let parsed: ToolCapability = serde_json::from_str(&serialized).expect("deserialize");
            assert_eq!(parsed, capability);
        }
        assert_eq!(ToolCapability::parse("image_generation"), None);
    }

    #[test]
    fn coerce_rejects_bool_as_int_and_out_of_range() {
        assert!(matches!(
            coerced(
                ToolCapability::Embedding,
                "dimensions",
                &ParamValue::Bool(true)
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            coerced(ToolCapability::Embedding, "dimensions", &ParamValue::Int(0)),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            coerced(
                ToolCapability::Embedding,
                "dimensions",
                &ParamValue::Int(65_537)
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            coerced(
                ToolCapability::Embedding,
                "encoding_format",
                &ParamValue::Str("xml".to_string())
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            coerced(
                ToolCapability::Embedding,
                "encoding_format",
                &ParamValue::Int(1)
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            coerced(
                ToolCapability::Rerank,
                "return_documents",
                &ParamValue::Str("yes".to_string())
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(
            coerced(
                ToolCapability::Embedding,
                "dimensions",
                &ParamValue::Int(512)
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_rejects_unknown_keys_duplicates_and_bad_model_ids() {
        let mut params = BTreeMap::new();
        params.insert("steps".to_string(), ParamValue::Int(4));
        let unknown = ToolDefaultsEntry {
            capability: ToolCapability::Embedding,
            model_id: "embed".to_string(),
            params,
        };
        let error = unknown.validate().expect_err("unknown key");
        assert!(error.to_string().contains("steps"));
        assert!(
            error
                .to_string()
                .contains("allowed: encoding_format, dimensions")
        );

        let empty_key = ToolDefaultsEntry {
            capability: ToolCapability::Rerank,
            model_id: "rerank".to_string(),
            params: BTreeMap::new(),
        };
        assert!(empty_key.validate().is_ok());
        assert!(
            ToolDefaultsEntry {
                capability: ToolCapability::Rerank,
                model_id: "has space".to_string(),
                params: BTreeMap::new(),
            }
            .validate()
            .is_err()
        );

        let duplicate = vec![empty_key.clone(), empty_key];
        assert!(validate_tool_defaults(&duplicate).is_err());
    }

    #[test]
    fn resolve_applies_defaults_overrides_and_using_defaults_flag() {
        let (effective, using_defaults) =
            resolve_tool_params(ToolCapability::Embedding, "embed", &[]);
        assert!(using_defaults);
        assert_eq!(
            effective.get("encoding_format"),
            Some(&ParamValue::Str("float".to_string()))
        );
        assert!(!effective.contains_key("dimensions"));

        let mut params = BTreeMap::new();
        params.insert("dimensions".to_string(), ParamValue::Int(768));
        params.insert(
            "encoding_format".to_string(),
            ParamValue::Str("base64".to_string()),
        );
        let entries = vec![ToolDefaultsEntry {
            capability: ToolCapability::Embedding,
            model_id: "embed".to_string(),
            params,
        }];
        let (effective, using_defaults) =
            resolve_tool_params(ToolCapability::Embedding, "embed", &entries);
        assert!(!using_defaults);
        assert_eq!(effective.get("dimensions"), Some(&ParamValue::Int(768)));
        assert_eq!(
            effective.get("encoding_format"),
            Some(&ParamValue::Str("base64".to_string()))
        );
        // Unknown model ids resolve defaults without error.
        let (_, other_using) = resolve_tool_params(ToolCapability::Embedding, "other", &entries);
        assert!(other_using);
    }

    #[test]
    fn mcp_config_defaults_disabled_and_validates_entries() {
        let config = McpConfig::default();
        assert!(!config.enabled);
        assert!(!config.expose_organ_tools);
        assert!(config.validate().is_ok());

        let t = crate::StrixdConfig::from_toml(
            r#"
[mcp]
enabled = true

[[mcp.tool_defaults]]
capability = "embedding"
model_id = "embed"
[mcp.tool_defaults.params]
dimensions = 512
encoding_format = "base64"
"#,
        )
        .expect("valid mcp config");
        assert!(t.mcp.enabled);
        let (effective, using) =
            resolve_tool_params(ToolCapability::Embedding, "embed", &t.mcp.tool_defaults);
        assert!(!using);
        assert_eq!(
            effective.get("encoding_format"),
            Some(&ParamValue::Str("base64".to_string()))
        );
        assert_eq!(effective.get("dimensions"), Some(&ParamValue::Int(512)));

        let bad = crate::StrixdConfig::from_toml(
            r#"
[[mcp.tool_defaults]]
capability = "embedding"
model_id = "embed"
[mcp.tool_defaults.params]
dimensions = 0
"#,
        );
        assert!(bad.is_err(), "out-of-range config must fail closed");

        let unknown = crate::StrixdConfig::from_toml(
            r#"
[[mcp.tool_defaults]]
capability = "image_generation"
model_id = "x"
"#,
        );
        assert!(unknown.is_err(), "unknown capability must fail closed");

        let unknown_field = crate::StrixdConfig::from_toml(
            r"
[mcp]
enabled = true
bogus = 1
",
        );
        assert!(unknown_field.is_err(), "unknown mcp field must fail closed");
    }
}
