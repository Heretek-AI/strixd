use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod accounting;
pub mod budget;
pub mod cache_contracts;
pub mod config_store;
pub mod fs_perms;
pub mod host_guard;
pub mod lineup;
pub mod local_scan;
pub mod pooling;
pub mod reasoning;
pub mod redaction;
pub mod sampling;
pub mod tool_defaults;
pub mod validation;

pub use local_scan::{LocalScan, ScanEntry, ScanRoot, scan_roots};
pub use redaction::{MASK, redact_config, redact_log_line, redact_text_tree, redact_value};
pub use tool_defaults::{
    McpConfig, ToolCapability, ToolDefaultsEntry, resolve_tool_params, tool_defaults_schema,
};

/// Schema identifier stamped on every `runners.json` manifest.
pub const RUNNERS_SCHEMA: &str = "strixd.runners.v1";

/// Schema identifier stamped on every current (`strixd.recipe.v2`)
/// slim `Recipe` (`TOML`) file: file facts only, no tune fields.
pub const RECIPE_SCHEMA: &str = "strixd.recipe.v2";

/// Legacy schema identifier for pre-slim `strixd.recipe.v1`
/// recipes (dual-publish catalogs still carrying
/// `context_length`/`launch`/`tune_ref`). Accepted by the catalog
/// reader during the transition and normalized into a slim
/// [`Recipe`] plus an in-memory legacy tune; never emitted.
pub const RECIPE_SCHEMA_V1: &str = "strixd.recipe.v1";

/// Schema identifier stamped on a compiled recipe catalog
/// (`dist/catalog.json` in the sibling `strixd-recipes` repo).
pub const CATALOG_SCHEMA: &str = "strixd.catalog.v1";

/// Schema identifier stamped on a compiled v2 recipe catalog
/// (`dist/catalog-v2.json` in the sibling `strixd-recipes` repo):
/// the v1 `Recipe`s plus the `Tune` forever-library.
pub const CATALOG_V2_SCHEMA: &str = "strixd.catalog.v2";

/// Schema identifier stamped on every `Tune` (`TOML`) file.
pub const TUNE_SCHEMA: &str = "strixd.tune.v1";

/// Formats an `RFC 3339` UTC timestamp (`+00:00` offset) from
/// seconds since the Unix epoch without a date/time dependency:
/// civil-from-days (`Howard Hinnant` algorithm) over `euclid`
/// division so pre-epoch values also format correctly.
#[must_use]
pub fn format_rfc3339_utc(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let (hour, minute, second) = (
        secs_of_day / 3_600,
        (secs_of_day % 3_600) / 60,
        secs_of_day % 60,
    );
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+00:00")
}

/// Current UTC time formatted as `RFC 3339` (see
/// [`format_rfc3339_utc`]).
#[must_use]
pub fn now_rfc3339_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        });
    format_rfc3339_utc(secs)
}

/// Canonical upstream inference runtime supervised by `strixd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Engine {
    Libosmos,
    ProjectMaya,
    Gufo,
    CrucibleStrixHalo,
    LlamaCpp,
}

impl Engine {
    /// Kebab-case name used in `runners.json` and `strixd.recipe.v1` files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Libosmos => "libosmos",
            Self::ProjectMaya => "project-maya",
            Self::Gufo => "gufo",
            Self::CrucibleStrixHalo => "crucible-strix-halo",
            Self::LlamaCpp => "llama-cpp",
        }
    }
}

/// Promotion tier in `runners.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    #[default]
    Nightly,
    Verified,
}

/// Execution mode for a supervised `Slot`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    #[default]
    Native,
    Container,
}

/// Split local storage layout for weights vs. `O_DIRECT` `NVMe` artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TierStore {
    #[serde(default = "default_model_dir")]
    pub model_dir: PathBuf,
    #[serde(default)]
    pub nvme_tier_dir: Option<PathBuf>,
}

/// Legacy compiled relative default written by older configs.
/// Recognized as "unset" alongside the resolved default so explicit
/// legacy configs are migrated to the anchored path (issue #265).
pub const LEGACY_DEFAULT_MODEL_DIR: &str = ".local/share/strixd/models";

fn first_absolute_env_path(value: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    value.and_then(|raw| {
        std::env::split_paths(raw)
            .find(|entry| !entry.as_os_str().is_empty() && entry.is_absolute())
    })
}

/// Resolves the default `Tier Store` weights directory from explicit
/// environment inputs: systemd `$STATE_DIRECTORY/models` first, then
/// absolute `$XDG_DATA_HOME/strixd/models`, then absolute
/// `$HOME/.local/share/strixd/models`. Empty/relative entries are
/// ignored so the result never resolves against the launch cwd.
#[must_use]
pub fn default_model_dir_from(
    state_directory: Option<&std::ffi::OsStr>,
    xdg_data_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = first_absolute_env_path(state_directory) {
        return Some(dir.join("models"));
    }
    if let Some(dir) = xdg_data_home
        .map(Path::new)
        .filter(|path| !path.as_os_str().is_empty() && path.is_absolute())
    {
        return Some(dir.join("strixd").join("models"));
    }
    home.map(Path::new)
        .filter(|path| !path.as_os_str().is_empty() && path.is_absolute())
        .map(|home| home.join(".local/share/strixd/models"))
}

/// Default `Tier Store` weights directory anchored under
/// `$STATE_DIRECTORY`, `$XDG_DATA_HOME`, or `$HOME` (never the
/// process cwd). Public so the CLI can recognize "unset" in configs
/// (serde fills this value when `tier_store.model_dir` is absent);
/// an explicitly configured different value always wins. Falls back
/// to the legacy relative constant only when no environment anchor
/// exists at all (serve refuses that environment for lack of a data
/// directory).
#[must_use]
pub fn default_model_dir() -> PathBuf {
    default_model_dir_from(
        std::env::var_os("STATE_DIRECTORY").as_deref(),
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .unwrap_or_else(|| PathBuf::from(LEGACY_DEFAULT_MODEL_DIR))
}

/// Unified-RAM ceiling governing concurrent `Slot` lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryBudget {
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    #[serde(default = "default_reserve_bytes")]
    pub reserve_bytes: u64,
}

const fn default_max_bytes() -> u64 {
    110 * 1024 * 1024 * 1024
}

const fn default_reserve_bytes() -> u64 {
    8 * 1024 * 1024 * 1024
}

const fn default_memory_budget() -> MemoryBudget {
    MemoryBudget {
        max_bytes: default_max_bytes(),
        reserve_bytes: default_reserve_bytes(),
    }
}

/// Fallback KV-cache cost estimate (S-36): MiB per 1K context
/// tokens. Deliberately labelled an estimate: real KV cost
/// varies by architecture, quantization, and layer count, so
/// this default sizes the *warning* envelope only. Recipes with
/// measured/documented `memory.kv_mib_per_1k_tokens` override it.
///
/// Reference point (`MBufo` `235c2736`, MIT, Flash-Next at 256K):
/// f16 6.44 GB / q8 3.42 GB / k8v4 2.62 GB / q4 1.81 GB per
/// 256K context => roughly 24–26 / 13–14 / 10–11 / 7 MiB per 1K
/// tokens. That table is Flash-Next-specific (12 full-attention
/// layers); Qwen4-35B-A3B keeps KV in only 10 of 40 layers, so it
/// is NOT a universal constant.
pub const KV_MIB_PER_1K_TOKENS: u64 = 8;

impl MemoryBudget {
    /// Available unified-RAM bytes for active `Slots` after system reserve.
    #[must_use]
    pub const fn allocatable_bytes(self) -> u64 {
        self.max_bytes.saturating_sub(self.reserve_bytes)
    }

    /// Effective ceiling: the configured allocatable bytes capped by
    /// the live host pool when known (S-02).
    ///
    /// `None` (the live pool is unknown — e.g. the host counters
    /// could not be read) leaves the operator's configured ceiling
    /// unchanged; unknown is never treated as zero. `Some(0)` is
    /// treated exactly like `None` (a zero pool is never a real
    /// measurement — this guards the latent API trap of passing
    /// a defaulted 0 for "unknown"). `Some(pool)` with
    /// `pool > 0` yields `min(allocatable_bytes(), pool)`, so a
    /// host smaller than the configuration (or a tighter
    /// `cgroup` limit) lowers the ceiling but a larger host
    /// never raises it above the configured [`MemoryBudget`].
    #[must_use]
    pub const fn allocatable_capped(self, live_pool_bytes: Option<u64>) -> u64 {
        match live_pool_bytes {
            None | Some(0) => self.allocatable_bytes(),
            Some(pool) => {
                let allocatable = self.allocatable_bytes();
                if pool < allocatable {
                    pool
                } else {
                    allocatable
                }
            }
        }
    }
}

/// Pure context/KV envelope arithmetic (S-36): how many context
/// tokens fit in `envelope_bytes` once `weights_bytes` are
/// reserved, at `kv_mib_per_1k` MiB per 1K tokens (see
/// [`KV_MIB_PER_1K_TOKENS`] — a coarse, labelled estimate).
/// Returns 0 when the weights alone meet or exceed the
/// envelope. Saturating throughout: absurd inputs degrade to
/// the smaller side, never wrap.
#[must_use]
#[allow(clippy::cast_possible_truncation)] // guarded by the > u64::MAX check above the cast
pub const fn affordable_context(
    envelope_bytes: u64,
    weights_bytes: u64,
    kv_mib_per_1k: u64,
) -> u64 {
    if kv_mib_per_1k == 0 || envelope_bytes <= weights_bytes {
        return 0;
    }
    let kv_bytes = envelope_bytes - weights_bytes;
    // tokens = bytes * 1000 / (MiB per 1K tokens), floored.
    // u128 intermediates: a saturating u64 divisor would shrink
    // absurd rates and overstate affordability.
    let per_1k = kv_mib_per_1k as u128 * 1024 * 1024;
    let tokens = kv_bytes as u128 * 1000 / per_1k;
    if tokens > u64::MAX as u128 {
        u64::MAX
    } else {
        tokens as u64
    }
}

/// Bytes the KV cache needs for `context_length` tokens at
/// `kv_mib_per_1k` MiB per 1K tokens (S-36), rounded up so a
/// partial 1K block still charges its proportional share.
#[must_use]
#[allow(clippy::cast_possible_truncation)] // guarded by the > u64::MAX check above the cast
pub const fn kv_bytes_for(context_length: u64, kv_mib_per_1k: u64) -> u64 {
    if kv_mib_per_1k == 0 {
        return 0;
    }
    // u128: saturating u64 products would understate the need
    // for absurd rates; saturate only at the final narrowing.
    let per_1k = kv_mib_per_1k as u128 * 1024 * 1024;
    let total = context_length as u128 * per_1k;
    let needed = total.div_ceil(1000);
    if needed > u64::MAX as u128 {
        u64::MAX
    } else {
        needed as u64
    }
}

/// Effective KV-cache rate (MiB per 1K tokens) for one recipe
/// memory declaration: an explicit non-zero caller override wins
/// (the S-36 caller-override contract), otherwise the recipe's
/// declared `kv_mib_per_1k_tokens`, otherwise the labelled
/// [`KV_MIB_PER_1K_TOKENS`] fallback.
#[must_use]
pub const fn effective_kv_mib_per_1k(memory: &RecipeMemory, kv_mib_per_1k_override: u64) -> u64 {
    if kv_mib_per_1k_override > 0 {
        return kv_mib_per_1k_override;
    }
    match memory.kv_mib_per_1k_tokens {
        Some(rate) if rate > 0 => rate,
        _ => KV_MIB_PER_1K_TOKENS,
    }
}

/// Advisory context-envelope verdict for one (Recipe, Tune)
/// pair (S-36): never a refusal — the caller warns. `assumption`
/// distinguishes "budgeted at N tokens" (the recipe declared
/// the context its footprint estimate assumed) from "no
/// assumption declared" (the warning asks for one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextEnvelope {
    /// `context_length` fits the affordable envelope (or no
    /// envelope applies).
    WithinEnvelope {
        /// Affordable tokens the verdict was computed against.
        affordable: u64,
    },
    /// `context_length` exceeds what the envelope affords; the
    /// footprint estimate no longer covers the KV growth.
    OverEnvelope {
        /// Declared `context_length` (tokens).
        context_length: u64,
        /// Affordable tokens under the envelope.
        affordable: u64,
        /// Bytes the KV cache needs at `context_length`.
        kv_bytes_needed: u64,
        /// Bytes available for KV after base weights (the
        /// footprint minus the assumption's KV share).
        kv_bytes_available: u64,
    },
    /// No `context_assumption` declared: the footprint was
    /// budgeted without a stated context, so fit is
    /// unverifiable (warn, still load).
    MissingAssumption {
        /// Declared `context_length` (tokens).
        context_length: u64,
    },
}

impl ContextEnvelope {
    /// Human-readable advisory naming the source values
    /// (S-36 acceptance: the warning names source + bytes).
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::WithinEnvelope { affordable } => {
                format!("context fits envelope (affordable {affordable} tokens)")
            }
            Self::OverEnvelope {
                context_length,
                affordable,
                kv_bytes_needed,
                kv_bytes_available,
            } => format!(
                "context_length {context_length} exceeds affordable {affordable} tokens \
                 in this envelope (KV needs {kv_bytes_needed} bytes, \
                 {kv_bytes_available} available after weights)"
            ),
            Self::MissingAssumption { context_length } => format!(
                "no context_assumption declared for context_length {context_length}; \
                 KV footprint unverifiable (advisory only, load proceeds)"
            ),
        }
    }
}

/// Worst context-envelope advisory across a catalog's
/// Recipe×Tune pairings (S-36 doctor join): pairs each recipe
/// with tunes whose `engine` is unset or matches the recipe's
/// engine, assesses at `envelope_bytes` with the recipe's
/// estimated weights, and returns the most severe finding
/// (`OverEnvelope` beats `MissingAssumption`; ties keep the first
/// recipe id). `None` when every pairing is within envelope
/// (or the catalog has no pairings).
#[must_use]
pub fn worst_context_advisory(
    recipes: &[Recipe],
    tunes: &[Tune],
    envelope_bytes: u64,
) -> Option<(String, ContextEnvelope)> {
    let severity = |advisory: &ContextEnvelope| match advisory {
        ContextEnvelope::OverEnvelope { .. } => 2,
        ContextEnvelope::MissingAssumption { .. } => 1,
        ContextEnvelope::WithinEnvelope { .. } => 0,
    };
    let mut worst: Option<(u8, String, ContextEnvelope)> = None;
    for recipe in recipes {
        // Same GiB->bytes ceiling conversion the scheduler
        // uses (non-finite/overflowing estimates saturate to
        // u64::MAX weights, which assess as over-envelope).
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let weights = if recipe.memory.estimated_ram_gib.is_finite()
            && recipe.memory.estimated_ram_gib > 0.0
        {
            let ceil_bytes = (recipe.memory.estimated_ram_gib * 1_073_741_824.0).ceil();
            if ceil_bytes >= 18_446_744_073_709_551_616.0 {
                u64::MAX
            } else {
                ceil_bytes as u64
            }
        } else {
            u64::MAX
        };
        for tune in tunes {
            if tune.engine.is_some_and(|engine| engine != recipe.engine) {
                continue;
            }
            let advisory = assess_context_envelope(
                &recipe.memory,
                tune.context_length,
                envelope_bytes,
                weights,
                0,
            );
            let score = severity(&advisory);
            if score == 0 {
                continue;
            }
            let replace = worst.as_ref().is_none_or(|(best, _, _)| score > *best);
            if replace {
                worst = Some((score, recipe.id.clone(), advisory));
            }
        }
    }
    worst.map(|(_, id, advisory)| (id, advisory))
}

/// Assess a (Recipe, Tune) pair against a byte envelope
/// (S-36): pure and advisory — callers warn, never refuse.
/// `weights_bytes` is the recipe's `estimated_ram_gib` footprint,
/// which per the `context_assumption` contract already includes
/// KV headroom for the declared assumption context. The KV cost
/// of that assumption is therefore subtracted before computing
/// affordable context, so a declared assumption actually changes
/// the verdict instead of being ignored. `kv_mib_per_1k == 0`
/// selects the recipe's `kv_mib_per_1k_tokens` when present,
/// else [`KV_MIB_PER_1K_TOKENS`]; a non-zero argument overrides.
#[must_use]
pub fn assess_context_envelope(
    memory: &RecipeMemory,
    context_length: u64,
    envelope_bytes: u64,
    weights_bytes: u64,
    kv_mib_per_1k: u64,
) -> ContextEnvelope {
    let Some(assumption) = memory.context_assumption else {
        return ContextEnvelope::MissingAssumption { context_length };
    };
    let kv_rate = effective_kv_mib_per_1k(memory, kv_mib_per_1k);
    // The declared footprint includes KV for `assumption` tokens;
    // derive the base weights so `context_assumption` is honored.
    let assumption_kv = kv_bytes_for(assumption, kv_rate);
    let base_weights = weights_bytes.saturating_sub(assumption_kv);
    let affordable = affordable_context(envelope_bytes, base_weights, kv_rate);
    if context_length <= affordable {
        return ContextEnvelope::WithinEnvelope { affordable };
    }
    let kv_bytes_needed = kv_bytes_for(context_length, kv_rate);
    ContextEnvelope::OverEnvelope {
        context_length,
        affordable,
        kv_bytes_needed,
        kv_bytes_available: envelope_bytes.saturating_sub(base_weights),
    }
}

fn default_bind_addr() -> String {
    "127.0.0.1:8080".to_string()
}

fn default_tier_store() -> TierStore {
    TierStore {
        model_dir: default_model_dir(),
        nvme_tier_dir: None,
    }
}

/// One entry of the persistent startup auto-load set (`startup_models`,
/// PB-09/MB-06): a `Route` alias or `Assignment` name loaded at boot.
/// Exactly one entry is `primary` after [`normalize_startup_models`];
/// the primary loads first, then the remaining entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupModel {
    pub model: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub primary: bool,
}

impl StartupModel {
    fn validate(&self) -> Result<(), CoreError> {
        if self.model.is_empty()
            || self.model.trim() != self.model
            || self.model.chars().count() > 128
            || self
                .model
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(validation(
                "startup_models[].model must be a non-empty name without whitespace, at most \
                 128 characters"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Normalizes a startup auto-load list (PB-09/MB-06): trims entries, drops
/// empty/duplicate model names preserving first-seen order, and guarantees
/// exactly one primary when the list is non-empty. The first entry marked
/// `primary` wins; with no explicit primary the first surviving entry
/// becomes primary. Empty input stays empty.
#[must_use]
pub fn normalize_startup_models(models: &[StartupModel]) -> Vec<StartupModel> {
    let mut seen = std::collections::BTreeSet::new();
    let mut normalized: Vec<StartupModel> = Vec::new();
    for entry in models {
        let model = entry.model.trim();
        if model.is_empty() || !seen.insert(model.to_string()) {
            continue;
        }
        normalized.push(StartupModel {
            model: model.to_string(),
            primary: false,
        });
    }
    let explicit_primary = models
        .iter()
        .filter(|entry| entry.primary)
        .map(|entry| entry.model.trim())
        .find(|name| !name.is_empty() && seen.contains(*name))
        .map(str::to_string);
    match explicit_primary {
        Some(primary) => {
            for entry in &mut normalized {
                entry.primary = entry.model == primary;
            }
        }
        None => {
            if let Some(first) = normalized.first_mut() {
                first.primary = true;
            }
        }
    }
    normalized
}

/// Declarative daemon configuration (`~/.config/strixd/config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrixdConfig {
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default)]
    pub default_channel: Channel,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    /// Path to a compiled recipe catalog (`strixd.catalog.v1`/`v2`
    /// JSON file, or a directory searched `catalog-v2.json` then
    /// `catalog.json`). `None`
    /// keeps the historical empty-catalog boot. A configured path
    /// that is missing or invalid is a boot error, never a silent
    /// fallback to an empty catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_path: Option<PathBuf>,
    /// Global fallback `OCI` image for `ExecutionMode::Container`
    /// `Slot` launches. The `runners.json` manifest carries no image
    /// field (`RunnerRelease` is version/url/sha256), so the operator
    /// names the image here. Ignored in native mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_image: Option<String>,
    /// Per-engine / per-runner-configuration `OCI` images for
    /// `ExecutionMode::Container` launches. Keys are either an
    /// engine name (`gufo`, `llama-cpp`, `libosmos`, `project-maya`,
    /// `crucible-strix-halo`) or `"<engine>/<runner_configuration>"`
    /// (e.g. `gufo/rocm-gfx1151-npu`). Resolution order in
    /// [`Self::resolve_container_image`]: engine+configuration key,
    /// engine key, then [`Self::container_image`] fallback. Empty in
    /// native mode.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub container_images: BTreeMap<String, String>,
    #[serde(default = "default_memory_budget")]
    pub memory_budget: MemoryBudget,
    /// Host memory guard thresholds for load admission and
    /// `strixd doctor` guidance (MB-08): `MemFree - CmaFree`
    /// reserve (default 4 GiB) and contiguous order-9 block
    /// margin (default 512 MiB). Consumed at scheduler build.
    #[serde(default)]
    pub host_guard: host_guard::HostGuardPolicy,
    #[serde(default = "default_tier_store")]
    pub tier_store: TierStore,
    /// Idle-slot TTL in seconds (S-31): unpinned, unused Slots
    /// idle longer than this are evicted on the watchdog tick.
    /// `0` (default) disables idle eviction.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub idle_ttl_secs: u64,
    /// Streaming idle timeout in seconds (S-33): max gap
    /// between chunks after the first chunk of a streamed
    /// response (Hal0 parity default 300s). `0` = no idle bound.
    #[serde(default = "default_stream_idle_timeout_secs")]
    pub stream_idle_timeout_secs: u64,
    /// Streaming total timeout in seconds (S-33): hard cap on
    /// one streamed response's lifetime. `0` (default) = off.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub stream_total_timeout_secs: u64,
    /// MCP control-plane configuration (`[mcp]`), disabled by
    /// default (fail closed).
    #[serde(default)]
    pub mcp: McpConfig,
    /// Startup auto-load set (PB-09/MB-06): Route aliases or
    /// Assignment names loaded at boot, primary first, with
    /// per-entry failures logged/surfaced non-fatally.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub startup_models: Vec<StartupModel>,
}

fn default_stream_idle_timeout_secs() -> u64 {
    // Hal0 parity idle bound; single-sourced from the lifecycle
    // budget module (S-06) so the numbers cannot drift.
    budget::HEALTH_TIMEOUT_S
}

// Serde `skip_serializing_if` predicate: signature must take
// `&u64`; the trivially-copy lint is inapplicable here (same
// pattern as `is_false` for `Slot.stalled`).
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl Default for StrixdConfig {
    fn default() -> Self {
        Self {
            bind_addr: default_bind_addr(),
            default_channel: Channel::Nightly,
            execution_mode: ExecutionMode::Native,
            catalog_path: None,
            container_image: None,
            container_images: BTreeMap::new(),
            memory_budget: default_memory_budget(),
            host_guard: host_guard::HostGuardPolicy::default(),
            tier_store: default_tier_store(),
            idle_ttl_secs: 0,
            stream_idle_timeout_secs: default_stream_idle_timeout_secs(),
            stream_total_timeout_secs: 0,
            mcp: McpConfig::default(),
            startup_models: Vec::new(),
        }
    }
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("failed to parse strixd config: {0}")]
    ConfigParse(#[from] toml::de::Error),
    #[error("failed to parse recipe: {0}")]
    RecipeParse(toml::de::Error),
    #[error("failed to parse tune: {0}")]
    TuneParse(toml::de::Error),
    #[error("failed to parse runners manifest: {0}")]
    RunnerParse(#[from] serde_json::Error),
    #[error("failed to read strixd config at {path}: {source}")]
    ConfigIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read recipe catalog at {path}: {source}")]
    CatalogIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse recipe catalog: {0}")]
    CatalogParse(String),
    #[error("invalid config path: {0}")]
    InvalidPath(PathBuf),
    #[error("validation failed: {0}")]
    Validation(String),
    /// A settings patch leaf failed classification/validation
    /// (S-28): `path` is the dotted leaf (empty for body-level),
    /// `hint` names the owning route when the leaf belongs
    /// elsewhere. Messages never embed submitted values.
    #[error("invalid settings change at {path}: {message}")]
    SettingsInvalid {
        path: String,
        message: String,
        hint: Option<String>,
    },
    /// A portable lineup bundle failed envelope validation (S-59):
    /// malformed JSON/schema, checksum mismatch, or host-path leak.
    #[error("invalid lineup bundle: {0}")]
    LineupInvalid(String),
}

fn validation(message: String) -> CoreError {
    CoreError::Validation(message)
}

fn is_blank_or_whitespace(value: &str) -> bool {
    value.is_empty() || value.chars().any(char::is_whitespace)
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_sha256_hex_ci(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Checks whether `value` is a valid Hub `revision` name.
///
/// Mirrors `$defs/revision` in `recipe.schema.json` and `_valid_revision` in
/// the sibling `validate-recipes.py`: `ASCII` grammar of one or more
/// slash-separated components, each starting with an alphanumeric and
/// continuing with alphanumerics, `.`, `_` or `-`; rejects empty values,
/// whitespace or control characters, `..`, a trailing `.`, and a trailing
/// `.lock`.
fn is_valid_revision(value: &str) -> bool {
    // Byte suffix, not a path extension: the schema bans exactly lowercase
    // `.lock` at the end (`x.LOCK` stays valid), unlike file extensions.
    if value.is_empty()
        || value.contains("..")
        || value.ends_with('.')
        || value.as_bytes().ends_with(b".lock")
    {
        return false;
    }
    if value.chars().any(|ch| {
        ch.is_whitespace() || u32::from(ch) < 32 || u32::from(ch) == 127 || !ch.is_ascii()
    }) {
        return false;
    }
    value.split('/').all(|component| {
        let mut bytes = component.bytes();
        matches!(bytes.next(), Some(byte) if byte.is_ascii_alphanumeric())
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

fn is_valid_https_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || value.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    !host.is_empty()
}

fn is_valid_upstream_repo(value: &str) -> bool {
    if is_blank_or_whitespace(value) {
        return false;
    }
    let mut parts = value.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(repo), None) if !owner.is_empty() && !repo.is_empty()
    )
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() && !path.as_os_str().is_empty() {
        normalized.push(Component::CurDir.as_os_str());
    }
    normalized
}

fn has_parent_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

fn validate_tier_dir(path: &Path, field: &str) -> Result<(), CoreError> {
    if path.as_os_str().is_empty() {
        return Err(validation(format!("{field} must not be empty")));
    }
    if has_parent_component(path) {
        return Err(validation(format!(
            "{field} must not contain a `..` component: {}",
            path.display()
        )));
    }
    Ok(())
}

impl StrixdConfig {
    /// Parses `TOML` config text and validates every field.
    pub fn from_toml(raw: &str) -> Result<Self, CoreError> {
        let config: Self = toml::from_str(raw)?;
        config.validate()?;
        Ok(config)
    }

    /// Loads config from `path`, falling back to defaults when the file does
    /// not exist. An existing but unreadable, unparseable, or invalid file is
    /// an error rather than a silent fallback to defaults.
    pub fn load_or_default(path: &Path) -> Result<Self, CoreError> {
        if path.as_os_str().is_empty() {
            return Err(CoreError::InvalidPath(path.to_path_buf()));
        }
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(source) => {
                return Err(CoreError::ConfigIo {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        if !metadata.is_file() {
            return Err(validation(format!(
                "config path is not a file: {}",
                path.display()
            )));
        }
        let raw = fs::read_to_string(path).map_err(|source| CoreError::ConfigIo {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml(&raw)
    }

    /// Checks the invariants a loaded config must satisfy before use.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.bind_addr.parse::<SocketAddr>().is_err() {
            return Err(validation(format!(
                "bind_addr is not a valid socket address: {}",
                self.bind_addr
            )));
        }
        if self.memory_budget.max_bytes == 0 {
            return Err(validation(
                "memory_budget.max_bytes must be greater than 0".to_string(),
            ));
        }
        if self.memory_budget.reserve_bytes >= self.memory_budget.max_bytes {
            return Err(validation(
                "memory_budget.reserve_bytes must be less than max_bytes".to_string(),
            ));
        }
        if let Some(catalog_path) = &self.catalog_path {
            validate_tier_dir(catalog_path, "catalog_path")?;
        }
        // Container image values/keys are validated whenever set so
        // a bad image fails loud instead of at first launch. Container
        // mode requires at least one image source (global fallback or
        // per-engine map): refuse the config at validation so boot
        // fails loud (finding: CodeRabbit #93, #240).
        let image_value_ok =
            |image: &str| !image.trim().is_empty() && !image.chars().any(char::is_whitespace);
        if let Some(image) = &self.container_image
            && !image_value_ok(image)
        {
            return Err(validation(
                "container_image must be a non-empty OCI image reference without whitespace"
                    .to_string(),
            ));
        }
        for (key, image) in &self.container_images {
            validate_container_image_key(key)?;
            if !image_value_ok(image) {
                return Err(validation(format!(
                    "container_images[{key:?}] must be a non-empty OCI image reference without whitespace"
                )));
            }
        }
        if self.execution_mode == ExecutionMode::Container
            && self.container_image.is_none()
            && self.container_images.is_empty()
        {
            return Err(validation(
                "execution_mode = \"container\" requires a non-empty container_image \
                 or container_images map (runners.json carries no image field; name the \
                 OCI image(s) in config)"
                    .to_string(),
            ));
        }
        validate_tier_dir(&self.tier_store.model_dir, "tier_store.model_dir")?;
        if let Some(nvme_tier_dir) = &self.tier_store.nvme_tier_dir {
            validate_tier_dir(nvme_tier_dir, "tier_store.nvme_tier_dir")?;
            if normalize_path(nvme_tier_dir) == normalize_path(&self.tier_store.model_dir) {
                return Err(validation(
                    "tier_store.nvme_tier_dir must differ from tier_store.model_dir".to_string(),
                ));
            }
        }
        self.mcp.validate()?;
        let mut seen_models = std::collections::BTreeSet::new();
        let mut primaries = 0_usize;
        for entry in &self.startup_models {
            entry.validate()?;
            if !seen_models.insert(entry.model.as_str()) {
                return Err(validation(format!(
                    "startup_models contains duplicate model {:?}",
                    entry.model
                )));
            }
            if entry.primary {
                primaries += 1;
            }
        }
        if primaries > 1 {
            return Err(validation(
                "startup_models may mark at most one entry primary".to_string(),
            ));
        }
        Ok(())
    }

    /// Resolves the container image for one launch (#240): most
    /// specific match first — `"<engine>/<runner_configuration>"`,
    /// then the engine-wide `"<engine>"` entry, then the global
    /// [`Self::container_image`] fallback.
    #[must_use]
    pub fn resolve_container_image(
        &self,
        engine: Engine,
        runner_configuration: Option<&str>,
    ) -> Option<&str> {
        resolve_container_image_from(
            self.container_image.as_deref(),
            &self.container_images,
            engine,
            runner_configuration,
        )
    }
}

/// Resolves one container image from the global fallback plus the
/// per-engine/per-configuration map (#240): `"<engine>/<config>"`
/// wins over `"<engine>"`, which wins over `global`.
#[must_use]
pub fn resolve_container_image_from<'a>(
    global: Option<&'a str>,
    images: &'a BTreeMap<String, String>,
    engine: Engine,
    runner_configuration: Option<&str>,
) -> Option<&'a str> {
    if let Some(configuration) = runner_configuration
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let specific = format!("{}/{configuration}", engine.as_str());
        if let Some(image) = images.get(&specific) {
            return Some(image.as_str());
        }
    }
    if let Some(image) = images.get(engine.as_str()) {
        return Some(image.as_str());
    }
    global
}

fn validate_container_image_key(key: &str) -> Result<(), CoreError> {
    let mut parts = key.split('/');
    let engine = parts.next().unwrap_or_default();
    let known_engine = matches!(
        engine,
        "libosmos" | "project-maya" | "gufo" | "crucible-strix-halo" | "llama-cpp"
    );
    if !known_engine {
        return Err(validation(format!(
            "container_images key {key:?} must start with a known engine name"
        )));
    }
    match (parts.next(), parts.next(), parts.next()) {
        (None, _, _) => Ok(()),
        (Some(configuration), None, _)
            if !configuration.is_empty() && !configuration.chars().any(char::is_whitespace) =>
        {
            Ok(())
        }
        _ => Err(validation(format!(
            "container_images key {key:?} must be \"<engine>\" or \"<engine>/<runner_configuration>\""
        ))),
    }
}

/// One populated `Channel` entry in `runners.json`. Entries are `null` in
/// the registry until a `Runner` build is published to that `Channel`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunnerRelease {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl RunnerRelease {
    fn validate(&self, context: &str) -> Result<(), CoreError> {
        if let Some(version) = &self.version
            && is_blank_or_whitespace(version)
        {
            return Err(validation(format!(
                "{context}.version must be a non-empty string without whitespace"
            )));
        }
        if let Some(url) = &self.url
            && !is_valid_https_url(url)
        {
            return Err(validation(format!(
                "{context}.url must be an `https://` URL: {url}"
            )));
        }
        if let Some(sha256) = &self.sha256
            && !is_sha256_hex(sha256)
        {
            return Err(validation(format!(
                "{context}.sha256 must be 64 lowercase hex characters"
            )));
        }
        Ok(())
    }
}

/// The `nightly` and `verified` promotion tiers of one registry entry.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunnerChannels {
    #[serde(default)]
    pub nightly: Option<RunnerRelease>,
    #[serde(default)]
    pub verified: Option<RunnerRelease>,
}

impl RunnerChannels {
    fn validate(&self, context: &str) -> Result<(), CoreError> {
        if let Some(release) = &self.nightly {
            release.validate(&format!("{context}.channels.nightly"))?;
        }
        if let Some(release) = &self.verified {
            release.validate(&format!("{context}.channels.verified"))?;
        }
        Ok(())
    }
}

/// Shared `ROCm` nightly base described at the top of `runners.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RocmBase {
    pub target: String,
    pub source_index: String,
    #[serde(default)]
    pub channels: RunnerChannels,
}

/// Optional per-`Runner` capability claims in `runners.json`
/// (`supports{}`, S-35): the `draft_kinds` the `Runner` build can
/// serve as a speculative drafter and the minimum acceptable
/// llama.cpp-style `b<N>` build number. Mirrors the sibling
/// `strixd-runners` publication-gate shape bit-compatibly (field
/// order `draft_kinds`, then `min_build`, then `accel`); the gate
/// itself stays publisher-side CI — core only parses, validates,
/// and (in the runtime registry) refuses a selected release whose
/// build is positively known to be below `min_build`. `accel` is
/// advisory-only (see [`RunnerSupports::accel`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunnerSupports {
    #[serde(default)]
    pub draft_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_build: Option<u64>,
    /// Accelerator floor this runner requires (W4-03, U-1 a2):
    /// `"accel0"` names the `/dev/accel/accel0` device class the
    /// runner needs (amdxdna NPU on Strix Halo). Advisory only:
    /// selection identity stays engine+configuration (the NPU
    /// Gufo configuration is `rocm-gfx1151-npu`), and `accel`
    /// never gates `select_release` — host readiness lives in
    /// the doctor/`npu_readiness` readout, and presence never
    /// validates. Skipped on the wire when `None`; validated as
    /// a non-empty token when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accel: Option<String>,
    /// Optional prompt-cache capability declaration (MB-08):
    /// modes (`ram`, `disk`), identity scope, component cache
    /// flags/descriptors. Absent on older runners; present claims
    /// are validated and become publication-gate acceptance
    /// criteria (see `docs/cache-contracts.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<cache_contracts::PromptCacheCapabilities>,
}

impl RunnerSupports {
    fn validate(&self, context: &str) -> Result<(), CoreError> {
        for (index, kind) in self.draft_kinds.iter().enumerate() {
            if is_blank_or_whitespace(kind) {
                return Err(validation(format!(
                    "{context}.supports.draft_kinds[{index}] must be a non-empty string without whitespace"
                )));
            }
        }
        if self.min_build == Some(0) {
            return Err(validation(format!(
                "{context}.supports.min_build must be greater than 0"
            )));
        }
        if let Some(accel) = &self.accel
            && is_blank_or_whitespace(accel)
        {
            return Err(validation(format!(
                "{context}.supports.accel must be a non-empty string without whitespace"
            )));
        }
        if let Some(prompt_cache) = &self.prompt_cache {
            prompt_cache.validate(&format!("{context}.supports.prompt_cache"))?;
        }
        Ok(())
    }
}

/// One `Runner` entry in `runners.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerEntry {
    pub id: String,
    pub engine: Engine,
    pub upstream_repo: String,
    pub configuration: String,
    pub recipe_dir: PathBuf,
    /// Optional `supports{}` claims (S-35), serialized between
    /// `recipe_dir` and `channels` to match the sibling
    /// `runners.json` field order. Absent on the wire ⇒ `None`
    /// (every entry published before S-35); present-but-empty
    /// (`{}`) ⇒ `Some(RunnerSupports::default())`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports: Option<RunnerSupports>,
    #[serde(default)]
    pub channels: RunnerChannels,
}

/// Parsed `strixd.runners.v1` registry manifest (`runners.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerManifest {
    pub schema: String,
    pub rocm_base: RocmBase,
    pub runners: Vec<RunnerEntry>,
}

impl RunnerManifest {
    /// Parses `runners.json` text and validates every entry.
    pub fn from_json(raw: &str) -> Result<Self, CoreError> {
        let manifest: Self = serde_json::from_str(raw)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Checks the invariants a runner manifest must satisfy before use.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema != RUNNERS_SCHEMA {
            return Err(validation(format!(
                "runners schema must be `{RUNNERS_SCHEMA}`: {}",
                self.schema
            )));
        }
        if is_blank_or_whitespace(&self.rocm_base.target) {
            return Err(validation(
                "rocm_base.target must be a non-empty string without whitespace".to_string(),
            ));
        }
        if !is_valid_https_url(&self.rocm_base.source_index) {
            return Err(validation(format!(
                "rocm_base.source_index must be an `https://` URL: {}",
                self.rocm_base.source_index
            )));
        }
        self.rocm_base.channels.validate("rocm_base")?;
        if self.runners.is_empty() {
            return Err(validation("runners must not be empty".to_string()));
        }
        let mut seen_ids: HashSet<&str> = HashSet::new();
        for entry in &self.runners {
            let context = format!("runners[{}]", entry.id);
            if is_blank_or_whitespace(&entry.id) {
                return Err(validation(
                    "runner id must be a non-empty string without whitespace".to_string(),
                ));
            }
            if !seen_ids.insert(entry.id.as_str()) {
                return Err(validation(format!("duplicate runner id: {}", entry.id)));
            }
            if !is_valid_upstream_repo(&entry.upstream_repo) {
                return Err(validation(format!(
                    "{context}.upstream_repo must have `owner/repo` shape: {}",
                    entry.upstream_repo
                )));
            }
            if is_blank_or_whitespace(&entry.configuration) {
                return Err(validation(format!(
                    "{context}.configuration must be a non-empty string without whitespace"
                )));
            }
            if entry.recipe_dir.as_os_str().is_empty()
                || entry.recipe_dir.is_absolute()
                || has_parent_component(&entry.recipe_dir)
            {
                return Err(validation(format!(
                    "{context}.recipe_dir must be a relative path without a `..` component: {}",
                    entry.recipe_dir.display()
                )));
            }
            entry.channels.validate(&context)?;
            if let Some(supports) = &entry.supports {
                supports.validate(&context)?;
            }
        }
        Ok(())
    }
}

/// Which half of the `Tier Store` a `Recipe` artifact lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactTier {
    ModelDir,
    NvmeTierDir,
}

/// One weights, overlay, drafter, encoder, or offload artifact of a `Recipe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecipeArtifact {
    pub kind: String,
    pub tier: ArtifactTier,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^[0-9a-fA-F]{64}$"))]
    pub sha256: Option<String>,
}

/// Optional overlay, drafter, or vision encoder component of a `Recipe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecipeComponent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ArtifactTier>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^[0-9a-fA-F]{64}$"))]
    pub sha256: Option<String>,
}

impl RecipeComponent {
    fn validate(&self, context: &str) -> Result<(), CoreError> {
        if is_blank_or_whitespace(&self.source) || self.source.contains("..") {
            return Err(validation(format!(
                "{context}.source must be a non-empty string without whitespace or `..`: {}",
                self.source
            )));
        }
        if let Some(sha256) = &self.sha256
            && !is_sha256_hex_ci(sha256)
        {
            return Err(validation(format!(
                "{context}.sha256 must be 64 hex characters"
            )));
        }
        if let Some(revision) = &self.revision
            && !is_valid_revision(revision)
        {
            return Err(validation(format!(
                "{context}.revision must be a valid Hub revision name"
            )));
        }
        Ok(())
    }
}

/// Provenance of a `Recipe`'s `estimated_ram_gib` footprint:
/// measured on hardware, vendor-declared, or estimated (the default
/// when absent).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FootprintSource {
    Measured,
    Vendor,
    #[default]
    Estimated,
}

impl FootprintSource {
    /// Snake-case name used in `strixd.recipe.v1` files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Vendor => "vendor",
            Self::Estimated => "estimated",
        }
    }
}

/// Strict `YYYY-MM-DD` calendar-date check mirroring the sibling
/// Python validator (`_valid_measured_on`): exactly ten characters
/// with `-` separators, year `0001..9999`, month `1..12`, and a day
/// valid for the month including the leap-year rule (divisible by 4,
/// except by 100 unless by 400) — matching `datetime.date.fromisoformat`.
fn is_valid_measured_on(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return false;
    }
    // All non-separator bytes are ASCII digits, so slicing is safe.
    let Ok(year) = value[0..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = value[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = value[8..10].parse::<u32>() else {
        return false;
    };
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return false;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=max_day).contains(&day)
}

/// Expected unified-RAM footprint of a `Recipe`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecipeMemory {
    pub estimated_ram_gib: f64,
    pub min_host_ram_gib: u64,
    /// Optional context length in tokens the `estimated_ram_gib`
    /// footprint was budgeted at (KV headroom included). Advisory
    /// only: never clamps `context_length`; used to derive base
    /// weights for context-envelope fit assessment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_assumption: Option<u64>,
    /// Optional per-recipe KV-cache cost in MiB per 1K context
    /// tokens (architecture/quantization-specific estimate). Absent
    /// falls back to [`KV_MIB_PER_1K_TOKENS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_mib_per_1k_tokens: Option<u64>,
    /// Provenance of `estimated_ram_gib`; `estimated` when absent.
    #[serde(default)]
    pub source: FootprintSource,
    /// ISO calendar date (`YYYY-MM-DD`) the footprint was measured
    /// at. Required when `source` is `measured`; validated whenever
    /// present. A valid date alongside a non-`measured` source is
    /// allowed (mirroring the sibling validator).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_on: Option<String>,
}

impl RecipeMemory {
    fn validate(&self) -> Result<(), CoreError> {
        if !self.estimated_ram_gib.is_finite() || self.estimated_ram_gib <= 0.0 {
            return Err(validation(
                "recipe memory.estimated_ram_gib must be a positive finite number".to_string(),
            ));
        }
        if self.min_host_ram_gib == 0 {
            return Err(validation(
                "recipe memory.min_host_ram_gib must be greater than 0".to_string(),
            ));
        }
        if self.context_assumption == Some(0) {
            return Err(validation(
                "recipe memory.context_assumption must be greater than 0".to_string(),
            ));
        }
        if self.kv_mib_per_1k_tokens == Some(0) {
            return Err(validation(
                "recipe memory.kv_mib_per_1k_tokens must be greater than 0".to_string(),
            ));
        }
        if let Some(measured_on) = &self.measured_on
            && !is_valid_measured_on(measured_on)
        {
            return Err(validation(format!(
                "recipe memory.measured_on must be a YYYY-MM-DD date: {measured_on}"
            )));
        }
        if self.source == FootprintSource::Measured && self.measured_on.is_none() {
            return Err(validation(
                "recipe memory.measured_on is required when memory.source is 'measured'"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Universal managed-flag set screened in `Recipe::validate`
/// (S-07): the union of the per-`Engine` owned-flag tables the
/// runtime adapters declare (see `docs/NOTES.md`, S-07 entry, for
/// the per-`Engine` provenance). Core has no adapter, so save-time
/// screening uses this engine-agnostic union; the launching
/// `Engine`'s adapter re-screens per-`Engine` at launch and is
/// authoritative. A runtime test pins this set to the union of the
/// adapter tables so the two cannot drift.
pub const UNIVERSAL_MANAGED_FLAGS: &[&str] = &[
    "--host",
    "--port",
    "--config",
    "--ctx",
    "--ctx-size",
    "--model",
    "--context",
    "-i",
    "-p",
    "-m",
    "-c",
    "--mmproj",
    "--speculative",
    "--dflash-model",
    "--dspark-model",
    "--mtp-model",
    "--model-draft",
    "--lora",
];

/// Returns the declared managed spelling that `token` sets, if any
/// (S-07 matching rules, shared by save-time and launch screening).
///
/// Matching is case-sensitive (no case folding: `--Port` never
/// matches `--port`). Long flags (`--name`) compare the name before
/// any `=` with `_` folded to `-` on BOTH the declared and the user
/// spelling (`--ctx_size` matches `--ctx-size`); the name must match
/// exactly (`--ports` is not `--port`). Short flags compare the
/// first letter after `-`: `-p`, `-p=8080`, and the attached-value
/// form `-p8080` all match a declared `-p`, and letters after the
/// first are never treated as separate bundled shorts (every owned
/// short here takes a value, so a parser consumes the rest of the
/// token as that value anyway). Malformed tokens (`=x`, bare `-`,
/// `--=x`) match nothing and pass through untouched.
#[must_use]
pub fn managed_flag_for_token<'a>(token: &str, managed_flags: &[&'a str]) -> Option<&'a str> {
    if let Some(long) = token.strip_prefix("--") {
        let name = long.split('=').next()?;
        if name.is_empty() {
            return None;
        }
        let folded = name.replace('_', "-");
        return managed_flags.iter().copied().find(|declared| {
            declared
                .strip_prefix("--")
                .is_some_and(|declared_name| declared_name.replace('_', "-") == folded)
        });
    }
    if token.len() > 1 && token.starts_with('-') {
        let first = token[1..].chars().next()?;
        return managed_flags.iter().copied().find(|declared| {
            declared.len() == 2 && declared.starts_with('-') && declared[1..].starts_with(first)
        });
    }
    None
}

/// Returns `(declared_flag, offending_token)` for the first token
/// in `extra_args` that sets a flag from `managed_flags` (S-07).
///
/// Screening is a per-token scan with no value consumption: a bare
/// `--port` matches even when the next token was meant as its
/// value, and a `--port`-looking token still matches when it
/// follows another flag. Screening stops at a bare `--`
/// terminator: tokens after it are positional in the `Engine`'s
/// own parsing too, so they pass through untouched.
#[must_use]
pub fn first_managed_flag_offense<'a, 'b>(
    extra_args: &'b [String],
    managed_flags: &[&'a str],
) -> Option<(&'a str, &'b str)> {
    for token in extra_args {
        if token == "--" {
            break;
        }
        if let Some(flag) = managed_flag_for_token(token, managed_flags) {
            return Some((flag, token.as_str()));
        }
    }
    None
}

/// Shared save-time launch screening for `Recipe` and `Tune`
/// (S-07): every `extra_args` entry must be non-empty, and no
/// token may set a flag in the universal managed set (tokens
/// after `--` pass per matcher semantics). `context` names the
/// owner (`recipe <id>` / `tune <id>`) in error messages.
fn validate_launch_extra_args(context: &str, extra_args: &[String]) -> Result<(), CoreError> {
    for arg in extra_args {
        if arg.is_empty() {
            return Err(validation(format!(
                "{context} launch.extra_args must not contain empty strings"
            )));
        }
    }
    if let Some((flag, token)) = first_managed_flag_offense(extra_args, UNIVERSAL_MANAGED_FLAGS) {
        return Err(validation(format!(
            "{context} launch.extra_args may not set managed flag {flag} (from {token:?}): {flag} is in the universal managed set owned by strixd Engine adapters (screened at save here and per-Engine at launch); remove it from launch.extra_args"
        )));
    }
    Ok(())
}

/// Launch flags handed to the `Engine` serving a launch under a
/// `Tune` (`strixd.tune.v1`): `extra_args`, a plain `bool`
/// `sentinel` on the wire (default `false`), plus an optional
/// `runner_configuration` selection identity (additive W4-04:
/// `"rocm-gfx1151-npu"` opts a container launch into NPU device
/// passthrough). `runner_configuration` is omitted from serialized
/// output when unset so existing Tune seed stamps stay unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuneLaunch {
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub sentinel: bool,
    /// Runner configuration identity (W4-04/#234): the explicit
    /// opt-in surface for a configured `Runner` variant such as
    /// `rocm-gfx1151-npu`. The scheduler forwards it to
    /// `LaunchRequest.runner_configuration`; container launches
    /// matching the NPU configuration pass `--device=/dev/accel/accel0`,
    /// every other value or `None` never passes accel. This Tune
    /// field is the operator selection surface (the runtime
    /// registry's `select_release` helper remains catalog-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_configuration: Option<String>,
}

/// Typed speculative-decoding mode for a `Tune` (F-M3-07).
///
/// `Auto` represents the legacy `speculation = true` boolean
/// (engine/recipe auto-discovery); named modes map to the engine's
/// `--speculative <mode>` value. `MBufo`'s `dspark` backend also
/// serves Eagle3 drafters, so there is no separate `eagle3` value.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SpeculationMode {
    #[default]
    Off,
    Auto,
    Dspark,
    Dflash2,
    Mtp,
}

impl SpeculationMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Dspark => "dspark",
            Self::Dflash2 => "dflash2",
            Self::Mtp => "mtp",
        }
    }

    /// Whether this is an explicit engine flag mode (as opposed to
    /// `Off` or the legacy auto-discovery marker).
    #[must_use]
    pub const fn is_named(self) -> bool {
        matches!(self, Self::Dspark | Self::Dflash2 | Self::Mtp)
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Typed KV-cache precision for a `Tune` (F-M3-01).
///
/// `k8v4` is the `MBufo` CLI default; `q8` is its reference-quality
/// setting. Current packaged engines may not implement the flag
/// (gufo 0.45.0 rejects `--kv-quant`), so adapters gate on verified
/// runner capability and fail closed instead of emitting an
/// unverified flag.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum KvCacheQuant {
    F16,
    Q8,
    #[default]
    K8V4,
    K4V8,
    Q4,
}

impl KvCacheQuant {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::F16 => "f16",
            Self::Q8 => "q8",
            Self::K8V4 => "k8v4",
            Self::K4V8 => "k4v8",
            Self::Q4 => "q4",
        }
    }
}

/// A named, reusable launch configuration (`context_length` plus
/// launch flags) bound to a `Recipe` by an `Assignment`
/// (`strixd.tune.v1`, ADR-0005).
///
/// `engine: None` means any `Engine`: in `TOML` the field is
/// omitted (TOML has no null); in `JSON` it may be `null` or
/// absent. `vision`/`speculation`/`speculation_mode`/`kv_cache_quant`
/// are launch controls; `enable_thinking` remains a reserved
/// no-restart toggle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tune {
    pub schema: String,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    pub context_length: u64,
    #[serde(default)]
    pub launch: TuneLaunch,
    #[serde(default)]
    pub vision: bool,
    #[serde(default)]
    pub speculation: bool,
    /// Typed speculative mode (additive, wire-compatible). When
    /// present it takes precedence over the legacy
    /// `speculation` boolean. Omitted serializes as absent, so
    /// existing Tune seed stamps stay stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculation_mode: Option<SpeculationMode>,
    /// Typed KV-cache precision request. Gated per runner/engine;
    /// unsupported engines fail launch closed rather than emitting
    /// an unverified flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_cache_quant: Option<KvCacheQuant>,
    #[serde(default)]
    pub enable_thinking: bool,
}

impl Tune {
    /// Parses `strixd.tune.v1` `JSON` text and validates every
    /// field (the persisted-store shape; `from_toml` covers the
    /// catalog-file shape).
    pub fn from_json(raw: &str) -> Result<Self, CoreError> {
        let tune: Self = serde_json::from_str(raw)
            .map_err(|error| validation(format!("tune JSON is invalid: {error}")))?;
        tune.validate()?;
        Ok(tune)
    }

    /// Seed stamp of these values (ADR-0007): SHA-256 over the
    /// canonical JSON of the serialized `Tune`. Two stamps match
    /// iff the shipped tuples are equal; the stamp never changes
    /// for equal values regardless of key order or whitespace.
    #[must_use]
    pub fn seed_stamp(&self) -> String {
        use sha2::{Digest, Sha256};

        use std::fmt::Write as _;

        let value = serde_json::to_value(self).expect("tune serializes to JSON value");
        let canonical = lineup::canonical_json_string(&value);
        let digest = Sha256::digest(canonical.as_bytes());
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    /// Parses `strixd.tune.v1` `TOML` text and validates every field.
    pub fn from_toml(raw: &str) -> Result<Self, CoreError> {
        let tune: Self = toml::from_str(raw).map_err(CoreError::TuneParse)?;
        tune.validate()?;
        Ok(tune)
    }

    /// Checks the invariants a `Tune` must satisfy before it can load.
    ///
    /// Mirrors the sibling `schemas/tune.schema.json` and its
    /// `validate-recipes.py` tune side exactly: `name` and each
    /// `launch.extra_args` entry reject only the empty string
    /// (`minLength 1`); a whitespace-only value passes, as in the
    /// sibling validator (`not value` checks), even though other
    /// core fields use the stricter blank-or-whitespace rule.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema != TUNE_SCHEMA {
            return Err(validation(format!(
                "tune schema must be `{TUNE_SCHEMA}`: {}",
                self.schema
            )));
        }
        if !is_valid_tune_id(&self.id) {
            return Err(validation(format!(
                "tune id must match ^[a-z0-9][a-z0-9._-]*$: {}",
                self.id
            )));
        }
        if self.name.is_empty() {
            return Err(validation("tune name must not be empty".to_string()));
        }
        if self.context_length == 0 {
            return Err(validation(
                "tune context_length must be greater than 0".to_string(),
            ));
        }
        // S-07 save-time screen (shared with Tune overrides): tokens
        // after `--` pass.
        validate_launch_extra_args(&format!("tune {}", self.id), &self.launch.extra_args)?;
        if let Some(configuration) = &self.launch.runner_configuration
            && is_blank_or_whitespace(configuration)
        {
            return Err(validation(format!(
                "tune {} launch.runner_configuration must be a non-empty string without whitespace",
                self.id
            )));
        }
        Ok(())
    }

    /// Effective speculation mode: an explicit `speculation_mode`
    /// wins over the legacy `speculation` boolean (`true` maps to
    /// [`SpeculationMode::Auto`]).
    #[must_use]
    pub fn effective_speculation_mode(&self) -> SpeculationMode {
        self.speculation_mode.unwrap_or(if self.speculation {
            SpeculationMode::Auto
        } else {
            SpeculationMode::Off
        })
    }

    /// Validates component requirements against the bound `Recipe`
    /// (F-M3-07): a named speculative mode or vision toggle needs
    /// the corresponding recipe component. Used by the resolver and
    /// re-checked at launch.
    ///
    /// # Errors
    ///
    /// Returns a validation error naming the missing
    /// `recipe.drafter`/`recipe.vision` component.
    pub fn validate_for_recipe(&self, recipe: &Recipe) -> Result<(), CoreError> {
        let mode = self.effective_speculation_mode();
        if mode.is_enabled() && mode.is_named() && recipe.drafter.is_none() {
            return Err(validation(format!(
                "tune {} requests speculation_mode `{}` but recipe {} declares no drafter component",
                self.id,
                mode.as_str(),
                recipe.id
            )));
        }
        if self.vision && recipe.vision.is_none() {
            return Err(validation(format!(
                "tune {} enables vision but recipe {} declares no vision component",
                self.id, recipe.id
            )));
        }
        Ok(())
    }

    /// Validates speculative mode against a selected runner's
    /// `supports.draft_kinds` (F-M3-07). `supports: None` means
    /// runner capability is unknown (pre-manifest entries) and is
    /// allowed; `Some` with a missing kind is refused fail-closed.
    ///
    /// # Errors
    ///
    /// Returns a validation error naming the recipe drafter or the
    /// runner's `draft_kinds`.
    pub fn validate_for_recipe_and_supports(
        &self,
        recipe: &Recipe,
        supports: Option<&RunnerSupports>,
    ) -> Result<(), CoreError> {
        self.validate_for_recipe(recipe)?;
        let mode = self.effective_speculation_mode();
        if mode.is_named()
            && let Some(supports) = supports
            && !supports
                .draft_kinds
                .iter()
                .any(|kind| kind.eq_ignore_ascii_case(mode.as_str()))
        {
            return Err(validation(format!(
                "tune {} requests speculation_mode `{}` but runner supports.draft_kinds does not include `{}`",
                self.id,
                mode.as_str(),
                mode.as_str()
            )));
        }
        Ok(())
    }

    /// Whether moving from `other` (what a live `Slot` was launched
    /// with) to `self` requires restarting that `Slot` (S-27,
    /// ADR-0005 Q4).
    ///
    /// Restart-required: `context_length`, `launch` (`extra_args`,
    /// `sentinel`), `vision`, `speculation`/`speculation_mode`,
    /// `kv_cache_quant`, and `engine`.
    /// `enable_thinking` is the sole non-restart key: a change
    /// limited to it reuses the running `Slot` (the reserved toggle
    /// is recorded on the slot, not yet consumed by engine argv).
    #[must_use]
    pub fn requires_restart_from(&self, other: &Tune) -> bool {
        self.engine != other.engine
            || self.context_length != other.context_length
            || self.launch != other.launch
            || self.vision != other.vision
            || self.speculation != other.speculation
            || self.speculation_mode != other.speculation_mode
            || self.kv_cache_quant != other.kv_cache_quant
    }
}

/// Top-level keys that belong to a `Tune` and are rejected on a
/// slim `strixd.recipe.v2` `Recipe` (naming the replacement).
/// `vision` is deliberately absent: a `Recipe` still owns the
/// optional vision-encoder component at top level (only a boolean
/// toggle belongs to a `Tune`).
const TUNE_ONLY_RECIPE_KEYS: &[&str] = &[
    "context_length",
    "launch",
    "tune_ref",
    "speculation",
    "speculation_mode",
    "kv_cache_quant",
    "enable_thinking",
];

fn reject_tune_keys_at_recipe_top_level(context: &str, keys: &[&str]) -> Result<(), CoreError> {
    for key in keys {
        if TUNE_ONLY_RECIPE_KEYS.contains(key) {
            return Err(validation(format!(
                "{context} carries tune key `{key}`: strixd.recipe.v2 Recipes carry file facts only; move context_length/launch/toggles to a strixd.tune.v1 Tune bound via Assignment.tune_ref"
            )));
        }
    }
    Ok(())
}

/// The generated `strixd.recipe.v2` JSON Schema (S-39):
/// schemars output for [`Recipe`] stamped with the canonical
/// `$id`/`title`. Single source of truth — the
/// `generate-recipe-schema` binary prints it, the committed
/// copy lives at `crates/strixd-core/schemas/recipe.schema.json`
/// (mirrored to `strixd-recipes`), and tests assert all three
/// agree byte-for-byte.
#[must_use]
pub fn recipe_json_schema() -> serde_json::Value {
    let schema = schemars::schema_for!(Recipe);
    let mut value = serde_json::to_value(&schema).expect("recipe schema serializes to JSON value");
    if let serde_json::Value::Object(map) = &mut value {
        map.insert(
            "$id".to_string(),
            serde_json::Value::String(RECIPE_SCHEMA.to_string()),
        );
        map.insert(
            "title".to_string(),
            serde_json::Value::String(format!("{RECIPE_SCHEMA} Recipe")),
        );
    }
    value
}

/// `#[schemars(schema_with)]` for `Recipe::schema`: the schema
/// id is a literal const in the generated JSON Schema (S-39).
fn recipe_schema_const(_gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "const": RECIPE_SCHEMA })
}

/// Inference modality / serving task for a `Recipe`.
///
/// The canonical wire names cover all seven required modalities:
/// `llm`, `embedding`, `rerank`, `tts`, `asr`, `decision`, and `image`.
/// Defaults to `Llm` when omitted in `strixd.recipe.v2` so all
/// existing text/chat recipes remain backward compatible.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum RecipeTask {
    #[default]
    Llm,
    Embedding,
    Rerank,
    Tts,
    Asr,
    Decision,
    Image,
}

impl RecipeTask {
    /// Every modality task in canonical schema order.
    pub const ALL: [Self; 7] = [
        Self::Llm,
        Self::Embedding,
        Self::Rerank,
        Self::Tts,
        Self::Asr,
        Self::Decision,
        Self::Image,
    ];

    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Llm)
    }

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
}

/// Declarative model definition binding weights to an `Engine`
/// (`strixd.recipe.v2`, S-26 slim break).
///
/// A slim `Recipe` carries file facts only: identity, `engine`,
/// which bytes (`revision`/`sha256`/`artifacts`/components), and
/// `memory` footprint provenance. How it runs (`context_length`,
/// launch flags, toggles) lives on a `Tune` bound by an
/// `Assignment` (ADR-0005 Q2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    #[schemars(schema_with = "recipe_schema_const")]
    pub schema: String,
    #[schemars(regex(pattern = "^[a-z0-9][a-z0-9._-]*/[a-z0-9][a-z0-9._-]*$"))]
    pub id: String,
    #[schemars(length(min = 1))]
    pub name: String,
    pub engine: Engine,
    #[serde(default, skip_serializing_if = "RecipeTask::is_default")]
    pub task: RecipeTask,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^[0-9a-fA-F]{64}$"))]
    pub sha256: Option<String>,
    pub memory: RecipeMemory,
    pub artifacts: Vec<RecipeArtifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlays: Vec<RecipeComponent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drafter: Option<RecipeComponent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<RecipeComponent>,
}

impl Recipe {
    /// Parses a slim `strixd.recipe.v2` `TOML` text and validates
    /// every field.
    ///
    /// Tune keys at the top level (`context_length`, `launch`,
    /// `tune_ref`, `speculation`, `enable_thinking`) are rejected
    /// with an error naming `strixd.tune.v1` as their owner.
    pub fn from_toml(raw: &str) -> Result<Self, CoreError> {
        let table: toml::Table = toml::from_str(raw).map_err(CoreError::RecipeParse)?;
        let keys: Vec<&str> = table.keys().map(String::as_str).collect();
        reject_tune_keys_at_recipe_top_level("recipe", &keys)?;
        let recipe: Self = toml::from_str(raw).map_err(CoreError::RecipeParse)?;
        recipe.validate()?;
        Ok(recipe)
    }

    /// Checks the invariants a slim `Recipe` must satisfy before it
    /// can load.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema != RECIPE_SCHEMA {
            return Err(validation(format!(
                "recipe schema must be `{RECIPE_SCHEMA}`: {}",
                self.schema
            )));
        }
        if is_blank_or_whitespace(&self.id) || self.id.starts_with('/') {
            return Err(validation(format!(
                "recipe id must be a non-empty string without whitespace: {}",
                self.id
            )));
        }
        if self.name.is_empty() {
            return Err(validation("recipe name must not be empty".to_string()));
        }
        self.memory.validate()?;
        if let Some(sha256) = &self.sha256
            && !is_sha256_hex_ci(sha256)
        {
            return Err(validation(format!(
                "recipe {} sha256 must be 64 hex characters",
                self.id
            )));
        }
        if let Some(revision) = &self.revision
            && !is_valid_revision(revision)
        {
            return Err(validation(
                "recipe revision must be a valid Hub revision name".to_string(),
            ));
        }
        if self.artifacts.is_empty() {
            return Err(validation("recipe artifacts must not be empty".to_string()));
        }
        for (index, artifact) in self.artifacts.iter().enumerate() {
            let context = format!("recipe artifacts[{index}]");
            if is_blank_or_whitespace(&artifact.kind) {
                return Err(validation(format!(
                    "{context}.kind must be a non-empty string without whitespace"
                )));
            }
            if is_blank_or_whitespace(&artifact.source) || artifact.source.contains("..") {
                return Err(validation(format!(
                    "{context}.source must be a non-empty string without whitespace or `..`: {}",
                    artifact.source
                )));
            }
            if let Some(sha256) = &artifact.sha256
                && !is_sha256_hex_ci(sha256)
            {
                return Err(validation(format!(
                    "{context}.sha256 must be 64 hex characters"
                )));
            }
            if let Some(revision) = &artifact.revision
                && !is_valid_revision(revision)
            {
                return Err(validation(format!(
                    "{context}.revision must be a valid Hub revision name"
                )));
            }
        }
        for (index, overlay) in self.overlays.iter().enumerate() {
            overlay.validate(&format!("recipe overlays[{index}]"))?;
        }
        if let Some(drafter) = &self.drafter {
            drafter.validate("recipe drafter")?;
        }
        if let Some(vision) = &self.vision {
            vision.validate("recipe vision")?;
        }
        Ok(())
    }
}

/// Provenance of one effective-tune key (ADR-0005 Q4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TuneSource {
    /// The bound catalog `Tune` (explicit `Assignment.tune_ref`),
    /// unedited.
    Tune,
    /// A persisted operator edit of the bound built-in `Tune`
    /// (ADR-0007 seeded-edit store).
    SeededEdit,
    /// A sparse per-`Assignment` override.
    Assignment,
    /// A normalized legacy `strixd.recipe.v1` field (dual-publish).
    LegacyRecipe,
    /// A schema default not supplied by a `Tune` or legacy field.
    Default,
}

/// Per-key provenance of an [`EffectiveTune`], one entry per
/// closed override key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuneSources {
    pub context_length: TuneSource,
    pub extra_args: TuneSource,
    pub sentinel: TuneSource,
    pub vision: TuneSource,
    pub speculation: TuneSource,
    pub enable_thinking: TuneSource,
}

impl TuneSources {
    #[must_use]
    pub const fn all(source: TuneSource) -> Self {
        Self {
            context_length: source,
            extra_args: source,
            sentinel: source,
            vision: source,
            speculation: source,
            enable_thinking: source,
        }
    }
}

/// Closed override key set for an `Assignment` (S-27, ADR-0005 Q4):
/// `Tune` fields only. Every field is optional (sparse); absent
/// means "inherit from the bound `Tune`". `launch.extra_args` is
/// replace-whole-vector, never token-merge. Unknown keys are
/// refused naming `strixd.tune.v1` as the owner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TuneOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<TuneLaunchOverrides>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculation: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_thinking: Option<bool>,
}

/// Sparse override of `Tune.launch` fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TuneLaunchOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentinel: Option<bool>,
}

impl TuneOverrides {
    /// Whether no override key is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.context_length.is_none()
            && self
                .launch
                .as_ref()
                .is_none_or(|launch| launch.extra_args.is_none() && launch.sentinel.is_none())
            && self.vision.is_none()
            && self.speculation.is_none()
            && self.enable_thinking.is_none()
    }

    /// Parses an `overrides_json` payload (or any JSON object) as
    /// the closed override set. Unknown keys (including non-Tune
    /// fields such as `schema`/`id`/`name`/`engine`) are refused
    /// naming `strixd.tune.v1` as the owner.
    pub fn from_json(raw: &str) -> Result<Self, CoreError> {
        let overrides: Self = serde_json::from_str(raw).map_err(|error| {
            validation(format!(
                "assignment tune overrides may only set strixd.tune.v1 Tune fields (context_length, launch.extra_args, launch.sentinel, vision, speculation, enable_thinking): {error}"
            ))
        })?;
        overrides.validate("assignment tune overrides")?;
        Ok(overrides)
    }

    /// Checks override values: a present `context_length` must be
    /// positive, and present `extra_args` pass the S-07 save-time
    /// screen.
    pub fn validate(&self, context: &str) -> Result<(), CoreError> {
        if self.context_length == Some(0) {
            return Err(validation(format!(
                "{context} context_length must be greater than 0"
            )));
        }
        if let Some(launch) = &self.launch
            && let Some(extra_args) = &launch.extra_args
        {
            validate_launch_extra_args(context, extra_args)?;
        }
        Ok(())
    }
}

/// The resolved tune for one `Assignment`: the bound (or legacy)
/// `Tune` with sparse `Assignment` overrides applied, plus per-key
/// `sources` provenance and the S-27 restart marker
/// (`tune_effective{…,sources}`, ADR-0005 Q4).
///
/// Serializes flat (the `Tune` fields alongside `sources`,
/// `restart_required`, and `restart_required_keys`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectiveTune {
    #[serde(flatten)]
    pub tune: Tune,
    pub sources: TuneSources,
    /// Whether an override changed a restart-class key relative to
    /// the bound tune (S-27).
    pub restart_required: bool,
    /// The overridden restart-class keys (`context_length`,
    /// `extra_args`, `sentinel`, `vision`, `speculation`); empty
    /// when only `enable_thinking` was overridden (recorded without
    /// restart; reserved toggle not yet consumed by engines).
    pub restart_required_keys: Vec<&'static str>,
}

/// Base tune values captured before sparse overrides, for the
/// S-27 restart marker comparison.
struct BaseTuneValues {
    context_length: u64,
    launch: TuneLaunch,
    vision: bool,
    speculation: bool,
}

impl BaseTuneValues {
    fn from_tune(tune: &Tune) -> Self {
        Self {
            context_length: tune.context_length,
            launch: tune.launch.clone(),
            vision: tune.vision,
            speculation: tune.speculation,
        }
    }
}

fn apply_tune_overrides(tune: &mut Tune, sources: &mut TuneSources, overrides: &TuneOverrides) {
    if let Some(context_length) = overrides.context_length {
        tune.context_length = context_length;
        sources.context_length = TuneSource::Assignment;
    }
    if let Some(launch) = &overrides.launch {
        if let Some(extra_args) = &launch.extra_args {
            tune.launch.extra_args.clone_from(extra_args);
            sources.extra_args = TuneSource::Assignment;
        }
        if let Some(sentinel) = launch.sentinel {
            tune.launch.sentinel = sentinel;
            sources.sentinel = TuneSource::Assignment;
        }
    }
    if let Some(vision) = overrides.vision {
        tune.vision = vision;
        sources.vision = TuneSource::Assignment;
    }
    if let Some(speculation) = overrides.speculation {
        tune.speculation = speculation;
        sources.speculation = TuneSource::Assignment;
    }
    if let Some(enable_thinking) = overrides.enable_thinking {
        tune.enable_thinking = enable_thinking;
        sources.enable_thinking = TuneSource::Assignment;
    }
}

/// Restart-class keys whose override changed the effective value
/// relative to the bound tune (an equal override keeps assignment
/// provenance but does not require a restart).
fn restart_required_keys(
    tune: &Tune,
    sources: TuneSources,
    base: &BaseTuneValues,
) -> Vec<&'static str> {
    let mut keys = Vec::new();
    for (key, changed) in [
        (
            "context_length",
            sources.context_length == TuneSource::Assignment
                && tune.context_length != base.context_length,
        ),
        (
            "extra_args",
            sources.extra_args == TuneSource::Assignment
                && tune.launch.extra_args != base.launch.extra_args,
        ),
        (
            "sentinel",
            sources.sentinel == TuneSource::Assignment
                && tune.launch.sentinel != base.launch.sentinel,
        ),
        (
            "vision",
            sources.vision == TuneSource::Assignment && tune.vision != base.vision,
        ),
        (
            "speculation",
            sources.speculation == TuneSource::Assignment && tune.speculation != base.speculation,
        ),
    ] {
        if changed {
            keys.push(key);
        }
    }
    keys
}

/// Resolves `Assignment`s to [`EffectiveTune`]s against a catalog's
/// tunes (S-26/S-27). Cheap to clone; the gateway worker carries
/// one alongside its assignment/recipe maps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TuneResolver {
    tunes: std::collections::HashMap<String, Tune>,
    /// Ids whose active values come from a persisted operator
    /// edit (ADR-0007): those keys resolve with
    /// [`TuneSource::SeededEdit`] provenance.
    edited: std::collections::HashSet<String>,
}

impl TuneResolver {
    /// Builds a resolver from explicit `Tune`s.
    #[must_use]
    pub fn from_tunes(tunes: impl IntoIterator<Item = Tune>) -> Self {
        Self {
            tunes: tunes
                .into_iter()
                .map(|tune| (tune.id.clone(), tune))
                .collect(),
            edited: std::collections::HashSet::new(),
        }
    }

    /// Replaces the resolved values for `tune.id` with a
    /// persisted operator edit (ADR-0007). Callers (the gateway
    /// load path) own the validation/quarantine decision; this
    /// is the single mutation point so preview == launch.
    pub fn set_tune_override(&mut self, tune: Tune) {
        self.tunes.insert(tune.id.clone(), tune);
    }

    /// Marks `id` as resolved from a persisted operator edit
    /// (ADR-0007): its keys report [`TuneSource::SeededEdit`]
    /// unless a sparse `Assignment` override wins.
    pub fn mark_edited(&mut self, id: &str) {
        self.edited.insert(id.to_string());
    }

    /// Whether `id` is known to resolve from a persisted edit.
    #[must_use]
    pub fn is_edited(&self, id: &str) -> bool {
        self.edited.contains(id)
    }

    /// Clears the persisted-edit mark for `id` (W2-08 restore):
    /// resolution falls back to the shipped values already
    /// installed via [`Self::set_tune_override`].
    pub fn clear_edited(&mut self, id: &str) {
        self.edited.remove(id);
    }

    /// The `Tune` currently resolved for `id`, if known (the
    /// edited values while an edit applies, else the shipped
    /// catalog values).
    #[must_use]
    pub fn tune_by_id(&self, id: &str) -> Option<&Tune> {
        self.tunes.get(id)
    }

    /// Ids currently marked as resolved from a persisted edit.
    pub fn edited_ids(&self) -> impl Iterator<Item = &String> {
        self.edited.iter()
    }

    /// Ids of every `Tune` this resolver can currently resolve.
    pub fn tune_ids(&self) -> impl Iterator<Item = &String> {
        self.tunes.keys()
    }

    /// Whether a catalog `Tune` with this id is known.
    #[must_use]
    pub fn has_tune(&self, id: &str) -> bool {
        self.tunes.contains_key(id)
    }

    /// Resolves the effective tune for `recipe` under `assignment`
    /// (S-27 read contract).
    ///
    /// `assignment.tune_ref` names a catalog `Tune` (source `tune`);
    /// a missing `tune_ref`, dangling ref, or `engine` mismatch
    /// errors. Sparse overrides then replace individual keys
    /// (source `assignment`; `extra_args` replaces the whole
    /// vector).
    pub fn effective_tune(
        &self,
        recipe: &Recipe,
        assignment: &Assignment,
    ) -> Result<EffectiveTune, CoreError> {
        assignment.validate()?;
        if assignment.recipe_id != recipe.id {
            return Err(validation(format!(
                "assignment {} targets recipe {} but resolution was asked for recipe {}",
                assignment.name, assignment.recipe_id, recipe.id
            )));
        }
        let Some(tune_ref) = assignment.tune_ref.as_deref() else {
            return Err(validation(format!(
                "assignment {} has no tune_ref: bind a strixd.tune.v1 Tune via Assignment.tune_ref (recipe {})",
                assignment.name, recipe.id
            )));
        };
        let mut tune = self.resolve_bound_tune(recipe, tune_ref, &assignment.name)?;
        let mut sources = TuneSources::all(if self.is_edited(tune_ref) {
            TuneSource::SeededEdit
        } else {
            TuneSource::Tune
        });
        let base = BaseTuneValues::from_tune(&tune);
        apply_tune_overrides(&mut tune, &mut sources, &assignment.overrides);
        tune.validate()?;
        tune.validate_for_recipe(recipe)?;
        let restart_required_keys = restart_required_keys(&tune, sources, &base);
        Ok(EffectiveTune {
            tune,
            sources,
            restart_required: !restart_required_keys.is_empty(),
            restart_required_keys,
        })
    }

    fn resolve_bound_tune(
        &self,
        recipe: &Recipe,
        tune_ref: &str,
        assignment_name: &str,
    ) -> Result<Tune, CoreError> {
        let tune = self.tunes.get(tune_ref).ok_or_else(|| {
            validation(format!(
                "assignment {assignment_name} tune_ref {tune_ref:?} does not resolve to a tune id in catalog"
            ))
        })?;
        if let Some(engine) = tune.engine
            && engine != recipe.engine
        {
            return Err(validation(format!(
                "recipe {} engine {} does not match bound tune {} engine {}",
                recipe.id,
                recipe.engine.as_str(),
                tune.id,
                engine.as_str()
            )));
        }
        Ok(tune.clone())
    }
}

/// Compiled recipe catalog (`strixd.catalog.v2`): the `JSON`
/// document the sibling `strixd-recipes` repo builds from its
/// `TOML` recipes (`scripts/build-catalog.py`). It carries slim
/// `strixd.recipe.v2` `Recipe`s plus the `Tune` forever-library —
/// no `Route`s and no model paths; `Route`s are persisted in the
/// `SQLite` store (migration `0002`) and model paths are derived
/// from each `Recipe`'s primary artifact inside the configured
/// `Tier Store` at boot.
///
/// The S-26 slim break retired `strixd.catalog.v1` and
/// `strixd.recipe.v1`: both are rejected naming the migration
/// (ADR-0005 Q7 step 4).
/// One first-run kit tier (S-60): RAM floor plus curated
/// membership and the full eligible set at/below the floor.
/// Advisory catalog metadata only — never gates loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogKit {
    pub min_ram_gb: u64,
    pub recipes: Vec<String>,
    pub eligible: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecipeCatalog {
    pub schema: String,
    #[serde(default)]
    pub recipes: Vec<Recipe>,
    #[serde(default)]
    pub tunes: Vec<Tune>,
    /// First-run kits (S-60); empty for pre-kits catalogs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kits: Vec<CatalogKit>,
}

impl RecipeCatalog {
    /// Parses `strixd.catalog.v2` `JSON` text and validates every
    /// entry (schema, duplicate ids, per-`Recipe`/`Tune`
    /// invariants). Legacy v1 catalogs/recipes are rejected naming
    /// the migration.
    pub fn from_json(raw: &str) -> Result<Self, CoreError> {
        let value: serde_json::Value = serde_json::from_str(raw)
            .map_err(|error| CoreError::CatalogParse(error.to_string()))?;
        let catalog = Self::from_value(&value)?;
        catalog.validate()?;
        Ok(catalog)
    }

    fn from_value(value: &serde_json::Value) -> Result<Self, CoreError> {
        let parse_error = |detail: String| CoreError::CatalogParse(detail);
        let object = value
            .as_object()
            .ok_or_else(|| parse_error("catalog must be a JSON object".to_string()))?;
        for key in object.keys() {
            if !matches!(key.as_str(), "schema" | "recipes" | "tunes" | "kits") {
                return Err(parse_error(format!(
                    "unknown field `{key}`, expected one of `schema`, `recipes`, `tunes`, `kits`"
                )));
            }
        }
        let schema = object
            .get("schema")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| parse_error("catalog missing string field `schema`".to_string()))?
            .to_string();
        if schema == CATALOG_SCHEMA {
            return Err(validation(format!(
                "catalog schema `{CATALOG_SCHEMA}` is retired by the S-26 slim break: migrate to `{CATALOG_V2_SCHEMA}` (slim `{RECIPE_SCHEMA}` recipes plus `tunes`); v1 catalogs are no longer accepted"
            )));
        }
        if schema != CATALOG_V2_SCHEMA {
            return Err(validation(format!(
                "catalog schema must be `{CATALOG_V2_SCHEMA}`: {schema}"
            )));
        }
        let mut recipes = Vec::new();
        if let Some(raw_recipes) = object.get("recipes") {
            let raw_recipes = raw_recipes
                .as_array()
                .ok_or_else(|| parse_error("catalog `recipes` must be an array".to_string()))?;
            for raw_recipe in raw_recipes {
                let recipe_schema = raw_recipe
                    .get("schema")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let recipe_id = raw_recipe
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<unknown>");
                if recipe_schema == RECIPE_SCHEMA_V1 {
                    return Err(validation(format!(
                        "recipe {recipe_id} uses legacy schema `{RECIPE_SCHEMA_V1}`: the S-26 slim break requires `{RECIPE_SCHEMA}` (context_length/launch/toggles moved to strixd.tune.v1; update the catalog)"
                    )));
                }
                if recipe_schema != RECIPE_SCHEMA {
                    return Err(validation(format!(
                        "recipe {recipe_id} schema must be `{RECIPE_SCHEMA}`: {recipe_schema}"
                    )));
                }
                if let Some(map) = raw_recipe.as_object() {
                    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
                    reject_tune_keys_at_recipe_top_level(&format!("recipe {recipe_id}"), &keys)?;
                }
                let recipe: Recipe = serde_json::from_value(raw_recipe.clone())
                    .map_err(|error| parse_error(error.to_string()))?;
                recipes.push(recipe);
            }
        }
        let tunes: Vec<Tune> = match object.get("tunes") {
            None => Vec::new(),
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| parse_error(error.to_string()))?,
        };
        // S-60 kits: advisory metadata. Absent = pre-kits catalog
        // (tolerated); malformed = parse error; membership
        // consistency is validated in `validate()`.
        let kits: Vec<CatalogKit> = match object.get("kits") {
            None => Vec::new(),
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| parse_error(format!("catalog `kits`: {error}")))?,
        };
        Ok(Self {
            schema,
            recipes,
            tunes,
            kits,
        })
    }

    /// Loads a catalog from `path`.
    ///
    /// A directory is searched `catalog-v2.json` first, then
    /// `catalog.json` (the sibling recipes repo `dist/` layout): a
    /// `dist/` carrying both upgrades to v2. A present-but-unreadable
    /// `catalog-v2.json` is an error, never a silent fallback to v1.
    /// A `catalog.json` fallback carrying the retired
    /// `strixd.catalog.v1` schema is rejected naming the migration.
    ///
    /// A missing or unreadable path is an error — a configured
    /// catalog must never degrade silently to an empty one.
    pub fn load_from_path(path: &Path) -> Result<Self, CoreError> {
        if path.as_os_str().is_empty() {
            return Err(CoreError::InvalidPath(path.to_path_buf()));
        }
        let metadata = fs::metadata(path).map_err(|source| CoreError::CatalogIo {
            path: path.to_path_buf(),
            source,
        })?;
        let file = if metadata.is_dir() {
            let v2 = path.join("catalog-v2.json");
            // Distinguish a genuinely absent entry from a dangling
            // symlink: `fs::metadata` follows links, so a broken
            // link would also report `NotFound`. `symlink_metadata`
            // sees the link itself.
            match fs::symlink_metadata(&v2) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    path.join("catalog.json")
                }
                Err(error) => {
                    return Err(CoreError::CatalogIo {
                        path: v2.clone(),
                        source: error,
                    });
                }
                Ok(_) => {
                    // Entry exists (file, symlink, directory, …):
                    // follow links and require the target to be a
                    // regular file. Present-but-not-a-regular-file
                    // (broken symlink, directory, fifo…) must NOT
                    // silently fall back — that would downgrade the
                    // catalog invisibly.
                    match fs::metadata(&v2) {
                        Ok(v2_metadata) if v2_metadata.is_file() => v2,
                        Ok(_v2_metadata) => {
                            return Err(validation(format!(
                                "catalog-v2.json is present but is not a regular file: {}",
                                v2.display()
                            )));
                        }
                        Err(error) => {
                            return Err(CoreError::CatalogIo {
                                path: v2.clone(),
                                source: error,
                            });
                        }
                    }
                }
            }
        } else if metadata.is_file() {
            path.to_path_buf()
        } else {
            return Err(validation(format!(
                "catalog path is neither a file nor a directory: {}",
                path.display()
            )));
        };
        let raw = fs::read_to_string(&file).map_err(|source| CoreError::CatalogIo {
            path: file.clone(),
            source,
        })?;
        Self::from_json(&raw)
    }

    /// Resolves a catalog `Tune` by id.
    #[must_use]
    pub fn tune_by_id(&self, id: &str) -> Option<&Tune> {
        self.tunes.iter().find(|tune| tune.id == id)
    }

    /// Builds a resolver over this catalog's tunes (cheap clone for
    /// the gateway worker).
    #[must_use]
    pub fn tune_resolver(&self) -> TuneResolver {
        TuneResolver {
            tunes: self
                .tunes
                .iter()
                .map(|tune| (tune.id.clone(), tune.clone()))
                .collect(),
            edited: std::collections::HashSet::new(),
        }
    }

    /// Resolves the effective tune for `assignment` against this
    /// catalog (S-27 read contract): looks up its recipe and
    /// delegates to [`TuneResolver::effective_tune`].
    pub fn effective_tune_for_assignment(
        &self,
        assignment: &Assignment,
    ) -> Result<EffectiveTune, CoreError> {
        let recipe = self
            .recipes
            .iter()
            .find(|recipe| recipe.id == assignment.recipe_id)
            .ok_or_else(|| {
                validation(format!(
                    "assignment {} recipe {} not found in catalog",
                    assignment.name, assignment.recipe_id
                ))
            })?;
        self.tune_resolver().effective_tune(recipe, assignment)
    }

    /// Checks the invariants a recipe catalog must satisfy.
    ///
    /// `strixd.catalog.v2` requires a non-empty `tunes` list and
    /// duplicate tune/recipe ids are refused. Retired v1 catalogs
    /// are rejected naming the migration.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema == CATALOG_SCHEMA {
            return Err(validation(format!(
                "catalog schema `{CATALOG_SCHEMA}` is retired by the S-26 slim break: migrate to `{CATALOG_V2_SCHEMA}` (slim `{RECIPE_SCHEMA}` recipes plus `tunes`); v1 catalogs are no longer accepted"
            )));
        }
        if self.schema != CATALOG_V2_SCHEMA {
            return Err(validation(format!(
                "catalog schema must be `{CATALOG_V2_SCHEMA}`: {}",
                self.schema
            )));
        }
        if self.recipes.is_empty() {
            return Err(validation("catalog recipes must not be empty".to_string()));
        }
        if self.tunes.is_empty() {
            return Err(validation(format!(
                "catalog schema `{CATALOG_V2_SCHEMA}` requires a non-empty tunes list"
            )));
        }
        let mut seen_tune_ids: HashSet<&str> = HashSet::new();
        for tune in &self.tunes {
            tune.validate()?;
            if !seen_tune_ids.insert(tune.id.as_str()) {
                return Err(validation(format!(
                    "duplicate tune id in catalog: {}",
                    tune.id
                )));
            }
        }
        let mut seen_ids: HashSet<&str> = HashSet::new();
        for recipe in &self.recipes {
            recipe.validate()?;
            if !seen_ids.insert(recipe.id.as_str()) {
                return Err(validation(format!(
                    "duplicate recipe id in catalog: {}",
                    recipe.id
                )));
            }
        }
        // S-60 kits: every listed id must exist, fit its tier
        // floor, and tiers must be strictly ascending (builder
        // invariants, re-checked so a hand-edited catalog
        // cannot promise a recipe the host cannot run).
        let by_id: std::collections::HashMap<&str, &Recipe> = self
            .recipes
            .iter()
            .map(|recipe| (recipe.id.as_str(), recipe))
            .collect();
        let mut previous_floor: Option<u64> = None;
        for kit in &self.kits {
            if previous_floor.is_some_and(|floor| kit.min_ram_gb <= floor) {
                return Err(validation(format!(
                    "catalog kits must be strictly ascending by min_ram_gb: {}",
                    kit.min_ram_gb
                )));
            }
            previous_floor = Some(kit.min_ram_gb);
            for field in [&kit.recipes, &kit.eligible] {
                let mut seen: HashSet<&str> = HashSet::new();
                for recipe_id in field {
                    if !seen.insert(recipe_id.as_str()) {
                        return Err(validation(format!(
                            "catalog kit {} GiB repeats recipe id: {recipe_id}",
                            kit.min_ram_gb
                        )));
                    }
                    match by_id.get(recipe_id.as_str()) {
                        None => {
                            return Err(validation(format!(
                                "catalog kit {} GiB names unknown recipe id: {recipe_id}",
                                kit.min_ram_gb
                            )));
                        }
                        Some(recipe) if recipe.memory.min_host_ram_gib > kit.min_ram_gb => {
                            return Err(validation(format!(
                                "catalog kit {} GiB member {recipe_id} requires {} GiB host RAM",
                                kit.min_ram_gb, recipe.memory.min_host_ram_gib
                            )));
                        }
                        Some(_) => {}
                    }
                }
            }
            // Curated members are a subset of eligible by
            // definition (both lists are floor-checked above).
            let eligible: HashSet<&str> = kit.eligible.iter().map(String::as_str).collect();
            for recipe_id in &kit.recipes {
                if !eligible.contains(recipe_id.as_str()) {
                    return Err(validation(format!(
                        "catalog kit {} GiB curated member {recipe_id} is not in eligible",
                        kit.min_ram_gb
                    )));
                }
            }
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for RecipeCatalog {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::from_value(&value).map_err(serde::de::Error::custom)
    }
}

/// Lifecycle state of a supervised `Slot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotState {
    #[default]
    Pending,
    Starting,
    /// Health answered but the layered readiness phase (S-04:
    /// `/v1/models` nonempty, opt-in sentinel) is still running.
    /// Serde-additive (`"warming"`); never dispatch-ready.
    Warming,
    Running,
    Stopping,
    Stopped,
    Failed,
}

impl SlotState {
    /// `snake_case` name used in persisted `Slot` rows.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Starting => "starting",
            Self::Warming => "warming",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    /// Whether the legal lifecycle permits `self -> to` (S-06).
    ///
    /// Derived from the actual supervisor/scheduler lifecycle:
    /// `Pending -> Starting` (spawn), `Starting -> Warming`
    /// (layered readiness, S-04) or straight to `Running`
    /// (health-only launches), any live phase (`Starting`,
    /// `Warming`, `Running`) -> `Failed` (spawn/health/readiness
    /// failure, unexpected child exit), `Running -> Stopping`
    /// (stop), `Failed -> Stopping` (retrying the stop of a
    /// retained child after unconfirmed termination), and
    /// `Stopping -> Stopped` (confirmed stop completion).
    /// `Stopped` is terminal, and re-applying the current state
    /// is not a transition. Anything else is illegal unless a
    /// caller forces it at a confirmed-cleanup site (see
    /// [`SlotState::transition`]).
    #[must_use]
    pub const fn can_transition(self, to: Self) -> bool {
        match self {
            Self::Pending => matches!(to, Self::Starting),
            Self::Starting => matches!(to, Self::Warming | Self::Running | Self::Failed),
            Self::Warming => matches!(to, Self::Running | Self::Failed),
            Self::Running => matches!(to, Self::Stopping | Self::Failed),
            Self::Stopping => matches!(to, Self::Stopped),
            Self::Stopped => false,
            Self::Failed => matches!(to, Self::Stopping),
        }
    }

    /// Moves to `to` when the transition is legal, or unconditionally
    /// when `force` is set (S-06).
    ///
    /// `force` is reserved for confirmed-cleanup sites: the caller
    /// has physically confirmed the outcome (e.g. the supervisor
    /// reaped the child), so a drifted record state must not strand
    /// the `Slot` in a non-terminal state. It is never a license to
    /// skip lifecycle phases on spec.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Validation`] naming both states when
    /// the transition is illegal and `force` is false.
    pub fn transition(self, to: Self, force: bool) -> Result<Self, CoreError> {
        if force || self.can_transition(to) {
            Ok(to)
        } else {
            Err(validation(format!(
                "illegal slot state transition: {} -> {}",
                self.as_str(),
                to.as_str()
            )))
        }
    }
}

/// A live, supervised `Engine` process or container serving a loaded
/// `Recipe`. Timestamps are Unix epoch milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Slot {
    pub id: String,
    pub recipe_id: String,
    pub engine: Engine,
    #[serde(default)]
    pub state: SlotState,
    #[serde(default)]
    pub pinned: bool,
    pub estimated_ram_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub last_used_at_unix_ms: i64,
    /// Hung-but-accepting report (S-05): the child is alive and the
    /// `Slot` is still `Running`, but repeated watchdog health
    /// probes failed. Serde-additive: absent/`false` on the wire for
    /// healthy `Slot`s (skipped when `false`), defaults `false` when
    /// absent. This is an observability flag only — the `Slot` is
    /// never killed and remains dispatchable on it alone (see
    /// `docs/NOTES.md`, S-05).
    #[serde(default, skip_serializing_if = "is_false")]
    pub stalled: bool,
    /// Cumulative completed inference requests served by this
    /// Slot process (S-37 live counters; scheduler-owned,
    /// serde-additive, skipped at zero).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub requests_served: u64,
    /// Cumulative failed inference requests served by this Slot
    /// process (S-37 live counters).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub requests_failed: u64,
    /// Last observed time-to-first-token in ms (S-37 live
    /// counters, CLI bench TTFT definition: first complete SSE
    /// line carrying content delta). `None` until a request
    /// streams successfully.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ttft_ms: Option<f64>,
    /// Why this `Slot` failed, when known (S-77): carried only by
    /// persisted `failed` rows merged into `GET /api/v1/slots`
    /// (e.g. `daemon_restart` from boot reconciliation, persisted
    /// as `slots.failure_reason`). Serde-additive: absent for
    /// every live `Slot`, so healthy `Slot` JSON is unchanged.
    /// Live-path construction always sets `None` — a live `Slot`
    /// has not failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

/// Crash-loop breaker state for one `Slot` id (S-77), snapshotted
/// from the scheduler's in-memory crash-loop map (S-03) onto
/// `GET /api/v1/slots` entries. Presence in the map means at least
/// one consecutive load failure was recorded; `retry_after_secs`
/// is `None` when the breaker is not currently refusing (backoff
/// expired — the next attempt is a half-open trial), and the
/// parked backoff cap while parked. Surfaced read-only: this type
/// never gates admission by itself (the scheduler gate does).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotBreakerState {
    /// Stable id of the `Slot` this breaker guards.
    pub slot_id: String,
    /// Consecutive spawn/health load failures since the last
    /// success or operator reset.
    pub failures: u32,
    /// Whether the breaker is parked (terminal until an operator
    /// reset via pin/unload): set at the 5th consecutive failure.
    pub parked: bool,
    /// Seconds until a retry may be attempted, per the same
    /// backoff the gate enforces right now; `None` when not
    /// refusing (half-open).
    pub retry_after_secs: Option<u64>,
    /// Caller-supplied `now_ms` of the most recent failure.
    pub last_failure_ms: i64,
}

/// `false` predicate for `skip_serializing_if` on additive bool
/// fields (keeps healthy `Slot` JSON byte-identical to pre-S-05).
/// The `&bool` signature is serde's required shape, hence the
/// targeted clippy allow (pass-by-value cannot be used here).
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Dead-`Slot` record retained by the watchdog (S-05): NOT a
/// [`Slot`] — a `Slot` is a live supervised process, this is the
/// bounded history of one that was live (`Running`/`Warming`/
/// `Starting`) and then died and was pruned. Timestamps are Unix
/// epoch milliseconds. In-memory only in v1 (see `docs/NOTES.md`,
/// S-05); load failures that never produced a live `Slot` are NOT
/// tombstoned (the crash-loop breaker already reports them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotTombstone {
    /// Stable id of the dead `Slot`.
    pub slot_id: String,
    /// `Recipe` the dead `Slot` was serving, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<String>,
    /// Child pid of the dead `Slot`, when recorded (also the
    /// dedupe identity together with `slot_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Why the death was recorded (exit status or unconfirmed).
    pub last_error: String,
    /// When the death was discovered/pruned (Unix epoch ms).
    pub died_at_ms: i64,
    /// Exit code when the child exited normally, if captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Terminating signal when the child was signalled, if captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_signal: Option<i32>,
    /// Display form of the captured exit status, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<String>,
    /// Consecutive deaths recorded for this `slot_id` since the
    /// last operator reset (`pin`/`unload`): 1 for the first death,
    /// incrementing on each repeat death of the same id. A
    /// successful reload clears the tombstone record itself (live
    /// wins) but not this count.
    pub flap_count: u32,
}

impl Slot {
    /// Moves this `Slot` to `to` under the legal-transition guard
    /// (S-06): see [`SlotState::can_transition`] for the table and
    /// [`SlotState::transition`] for the `force` contract reserved
    /// for confirmed-cleanup sites.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Validation`] naming both states when
    /// the transition is illegal and `force` is false; the `Slot`
    /// state is unchanged in that case.
    pub fn transition(&mut self, to: SlotState, force: bool) -> Result<(), CoreError> {
        self.state = self.state.transition(to, force)?;
        Ok(())
    }

    /// Checks the invariants a `Slot` record must satisfy.
    pub fn validate(&self) -> Result<(), CoreError> {
        if is_blank_or_whitespace(&self.id) {
            return Err(validation(
                "slot id must be a non-empty string without whitespace".to_string(),
            ));
        }
        if is_blank_or_whitespace(&self.recipe_id) {
            return Err(validation(format!(
                "slot {} recipe_id must be a non-empty string without whitespace",
                self.id
            )));
        }
        if self.estimated_ram_bytes == 0 {
            return Err(validation(format!(
                "slot {} estimated_ram_bytes must be greater than 0",
                self.id
            )));
        }
        if self.pid == Some(0) {
            return Err(validation(format!("slot {} pid must not be 0", self.id)));
        }
        if self.last_used_at_unix_ms < 0 {
            return Err(validation(format!(
                "slot {} last_used_at_unix_ms must not be negative",
                self.id
            )));
        }
        Ok(())
    }
}

/// One persistent `Assignment` (S-25, ADR-0005 Q3): the durable
/// binding of a stable operator-chosen name to the `Recipe` file it
/// runs (plus reserved `Tune`/`priority` seams). Distinct from a
/// live `Slot`: a `Slot` is spawned *from* an `Assignment` and stays
/// derivable/disposable; swapping `recipe_id` behind the same
/// `Assignment` name leaves every `Route` alias and client model
/// name untouched. Identity derives from `name`, so a rename is
/// delete+create, never a relabel under a live `Slot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    #[schemars(length(min = 1, max = 128))]
    pub name: String,
    #[schemars(length(min = 1))]
    pub recipe_id: String,
    /// `Tune` id bound at this site (S-26/S-27, ADR-0005 Q3):
    /// shape-only here (`^[a-z0-9][a-z0-9._-]*$`); resolution and
    /// existence are the file catalog's job (S-26). `None` is only
    /// valid for a normalized legacy v1 recipe (its own fields
    /// synthesize the legacy tune); a slim v2 recipe requires a
    /// bound `strixd.tune.v1` Tune.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^[a-z0-9][a-z0-9._-]*$"))]
    pub tune_ref: Option<String>,
    /// Per-`Assignment` launch mode override; `None` = the
    /// backend's configured default mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_mode: Option<ExecutionMode>,
    /// Persistent pin intent mirroring live `Slot.pinned`: a pinned
    /// `Assignment`'s `Slot` is re-pinned on (re)load and exempt
    /// from LRU eviction.
    #[serde(default)]
    pub pinned: bool,
    /// Eviction priority tier (S-31): valid range 0..=255
    /// (strict in `validate`; the API clamps into range);
    /// lower evicts first. `None` = default tier 50 at load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    /// Sparse per-`Assignment` `Tune` overrides (S-27, ADR-0005
    /// Q4): closed `Tune`-field key set, replace-whole-vector for
    /// `launch.extra_args`. Empty = inherit the bound `Tune`.
    #[serde(default, skip_serializing_if = "TuneOverrides::is_empty")]
    pub overrides: TuneOverrides,
    /// Per-Slot request admission cap (S-30): maximum concurrent
    /// in-flight inference requests for this Assignment's Slot;
    /// `None` (absent) = unlimited. Requests beyond the cap wait
    /// FIFO in the gateway (never in the worker command lane) and
    /// shed with 503 + `Retry-After` on timeout. `Some(0)` is
    /// invalid (see `validate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inflight: Option<u32>,
}

impl Assignment {
    /// Checks the invariants an `Assignment` must satisfy.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.name.is_empty()
            || self.name.chars().count() > 128
            || self
                .name
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(validation(
                "assignment name must be a non-empty string without whitespace or control \
                 characters, at most 128 characters"
                    .to_string(),
            ));
        }
        if is_blank_or_whitespace(&self.recipe_id) {
            return Err(validation(format!(
                "assignment {} recipe_id must be a non-empty string without whitespace",
                self.name
            )));
        }
        if let Some(tune_ref) = &self.tune_ref
            && !is_valid_tune_id(tune_ref)
        {
            return Err(validation(format!(
                "assignment {} tune_ref must match ^[a-z0-9][a-z0-9._-]*$",
                self.name
            )));
        }
        if let Some(priority) = self.priority
            && !(0..=255).contains(&priority)
        {
            return Err(validation(format!(
                "assignment {} priority must be within 0..=255 (got {priority})",
                self.name
            )));
        }
        if self.max_inflight == Some(0) {
            return Err(validation(format!(
                "assignment {} max_inflight must be positive when set (absent = unlimited)",
                self.name
            )));
        }
        self.overrides
            .validate(&format!("assignment {}", self.name))?;
        Ok(())
    }
}

/// Derived tune-id slug for a recipe (`/` -> `-` only; dots and
/// underscores kept). Shared by legacy v1 synthesis and the gateway's
/// default `Assignment.tune_ref` binding for unbound assignments.
#[must_use]
pub fn derived_tune_id(recipe_id: &str) -> String {
    recipe_id.replace('/', "-")
}

/// Hand-checked `^[a-z0-9][a-z0-9._-]*$` tune-id shape (S-26
/// contract; no regex dependency in core). Shared by
/// `Assignment.tune_ref` and `Tune.id`. Shape only: whether the
/// named `Tune` exists is the file catalog's resolution job.
pub(crate) fn is_valid_tune_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    bytes.all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
    })
}

/// Wire shape accepted for a `Route` during the one-release
/// `recipe_ids` deprecation (S-25, ADR-0005 Q3): either the new
/// `{alias, assignment_name}` form or the legacy
/// `{alias, recipe_ids}` form. Conversion lives in
/// `Route`'s `Deserialize` impl (via `TryFrom`); the legacy
/// `recipe_ids[0]` is NOT stored on `Route` — it becomes the
/// auto-created `Assignment`'s recipe at the backfill/API layer —
/// and `recipe_ids[1..]` rides one release in
/// `legacy_recipe_ids_json` (ignored/deprecated, then dropped).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteLegacy {
    alias: String,
    #[serde(default)]
    assignment_name: Option<String>,
    #[serde(default)]
    recipe_ids: Option<Vec<String>>,
    #[serde(default)]
    fallback_assignment_names: Vec<String>,
    #[serde(default)]
    owns_assignments: bool,
    #[serde(default)]
    legacy_recipe_ids_json: Option<String>,
}

/// Maximum number of Recipes in one Route failover chain (ADR-0006
/// amendment). Bounded so a misconfigured Route can never fan out
/// into an unbounded series of load attempts; mirrors the reference
/// alias-manager depth cap (10).
pub const MAX_ROUTE_CHAIN_LEN: usize = 10;

/// Deterministic name for an implicit fallback `Assignment` created
/// from a Route's ordered `recipe_ids` chain. `position` is the
/// 1-based position in the chain (2 for the second Recipe, ...).
#[must_use]
pub fn fallback_assignment_name(alias: &str, position: usize) -> String {
    format!("{alias}#{position}")
}

/// A stable API model alias on the `/v1/*` gateway naming one
/// primary persistent `Assignment` (S-25, ADR-0005 Q3) plus an
/// optional ordered failover chain of fallback Assignments tried in
/// order when the primary fails to resolve/load (ADR-0006 amendment).
///
/// Deserialization accepts both the new `{alias, assignment_name}`
/// form and the legacy `{alias, recipe_ids}` payload for one release
/// (see [`RouteLegacy`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Route {
    pub alias: String,
    pub assignment_name: String,
    /// Ordered fallback `Assignment` names tried after
    /// `assignment_name` when its load fails (bounded by
    /// [`MAX_ROUTE_CHAIN_LEN`]; unique within the chain).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_assignment_names: Vec<String>,
    /// Whether the `Assignment`s in this Route's chain are owned by
    /// the Route (implicitly created from `recipe_ids`) and cleaned
    /// up with it. Explicit `assignment_name` Routes own nothing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub owns_assignments: bool,
    /// Deprecated mirror of a legacy `recipe_ids` tail (`[1..]`),
    /// preserved one release for wire compatibility. It is no longer
    /// the failover source of truth (the ordered chain is); dropped
    /// at the next break.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_recipe_ids_json: Option<String>,
}

impl TryFrom<RouteLegacy> for Route {
    type Error = CoreError;

    fn try_from(legacy: RouteLegacy) -> Result<Self, CoreError> {
        // S-25 fix: a legacy payload with an EMPTY `recipe_ids`
        // list and no explicit `assignment_name` references
        // nothing — reject here (not just in `Route::validate`,
        // which cannot distinguish it from the valid derived
        // {alias} form) so API and direct-core paths both refuse.
        if legacy.assignment_name.is_none() && legacy.recipe_ids.as_ref().is_some_and(Vec::is_empty)
        {
            return Err(validation(format!(
                "route {} must reference at least one recipe_id or name an assignment_name",
                legacy.alias
            )));
        }
        // Assignment name defaults to the alias (the backfill
        // naming rule); an explicit `legacy_recipe_ids_json`
        // (new-form round-trip) wins over deriving one from a
        // legacy `recipe_ids` tail.
        let legacy_recipe_ids_json = match legacy.legacy_recipe_ids_json {
            Some(json) => Some(json),
            None => match legacy.recipe_ids.as_deref() {
                Some(ids) if ids.len() > 1 => {
                    let tail = serde_json::to_string(&ids[1..])
                        .map_err(|error| validation(error.to_string()))?;
                    Some(tail)
                }
                _ => None,
            },
        };
        Ok(Self {
            assignment_name: legacy
                .assignment_name
                .unwrap_or_else(|| legacy.alias.clone()),
            alias: legacy.alias,
            fallback_assignment_names: legacy.fallback_assignment_names,
            owns_assignments: legacy.owns_assignments,
            legacy_recipe_ids_json,
        })
    }
}

impl<'de> Deserialize<'de> for Route {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let legacy = RouteLegacy::deserialize(deserializer)?;
        Route::try_from(legacy).map_err(serde::de::Error::custom)
    }
}

impl Route {
    /// Ordered `Assignment` chain for this Route: primary first, then
    /// fallbacks in configured order.
    #[must_use]
    pub fn assignment_names(&self) -> Vec<&str> {
        let mut names = Vec::with_capacity(1 + self.fallback_assignment_names.len());
        names.push(self.assignment_name.as_str());
        names.extend(self.fallback_assignment_names.iter().map(String::as_str));
        names
    }

    /// Checks the invariants a `Route` must satisfy before it can serve.
    pub fn validate(&self) -> Result<(), CoreError> {
        if is_blank_or_whitespace(&self.alias) {
            return Err(validation(
                "route alias must be a non-empty string without whitespace".to_string(),
            ));
        }
        if is_blank_or_whitespace(&self.assignment_name) {
            return Err(validation(format!(
                "route {} must name an assignment",
                self.alias
            )));
        }
        if 1 + self.fallback_assignment_names.len() > MAX_ROUTE_CHAIN_LEN {
            return Err(validation(format!(
                "route {} failover chain exceeds the maximum of {MAX_ROUTE_CHAIN_LEN} assignments",
                self.alias
            )));
        }
        let mut seen: Vec<&str> = vec![self.assignment_name.as_str()];
        for fallback in &self.fallback_assignment_names {
            if is_blank_or_whitespace(fallback) {
                return Err(validation(format!(
                    "route {} fallback assignment name must be non-empty without whitespace",
                    self.alias
                )));
            }
            if seen.contains(&fallback.as_str()) {
                return Err(validation(format!(
                    "route {} failover chain repeats assignment {fallback} (duplicate/cycle refused)",
                    self.alias
                )));
            }
            seen.push(fallback.as_str());
        }
        Ok(())
    }
}

/// Credential scope of a bearer API key (S-40): `Inference`
/// keys reach only the `/v1/*` inference surface; `Admin`
/// keys also reach the management API (like the UI token).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyScope {
    #[default]
    Inference,
    Admin,
}

impl KeyScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inference => "inference",
            Self::Admin => "admin",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inference" => Some(Self::Inference),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// One managed bearer credential for the `/v1/*` gateway. `key_hash` is the
/// lowercase hex `SHA-256` digest of the bearer key, never the plaintext.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyConfig {
    pub id: String,
    #[serde(default)]
    pub label: String,
    pub key_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_unix_ms: Option<i64>,
    #[serde(default)]
    pub disabled: bool,
    /// Credential scope (S-40); absent = `Inference` (env keys
    /// are inference-only unless explicitly minted admin).
    #[serde(default)]
    pub scopes: KeyScope,
}

impl ApiKeyConfig {
    /// Checks the invariants an API key record must satisfy.
    pub fn validate(&self) -> Result<(), CoreError> {
        if is_blank_or_whitespace(&self.id) {
            return Err(validation(
                "api key id must be a non-empty string without whitespace".to_string(),
            ));
        }
        if self.label.chars().any(char::is_control) {
            return Err(validation(format!(
                "api key {} label must not contain control characters",
                self.id
            )));
        }
        if !is_sha256_hex(&self.key_hash) {
            return Err(validation(format!(
                "api key {} key_hash must be 64 lowercase hex characters",
                self.id
            )));
        }
        if self
            .created_at_unix_ms
            .is_some_and(|created_at| created_at < 0)
        {
            return Err(validation(format!(
                "api key {} created_at_unix_ms must not be negative",
                self.id
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn affordable_context_scales_with_envelope_and_weights() {
        // 16 GiB envelope, 8 GiB weights, default 8 MiB/1K:
        // 8 GiB KV headroom * 1000 / 8 MiB = 1,024,000 tokens.
        assert_eq!(
            affordable_context(16 * 1024 * MIB, 8 * 1024 * MIB, KV_MIB_PER_1K_TOKENS),
            1_024_000
        );
        // Weights alone exceed the envelope: nothing affordable.
        assert_eq!(affordable_context(4 * 1024 * MIB, 8 * 1024 * MIB, 8), 0);
        assert_eq!(affordable_context(8 * 1024 * MIB, 8 * 1024 * MIB, 8), 0);
        // Zero rate selects no division (assessor substitutes).
        assert_eq!(affordable_context(16 * 1024 * MIB, 0, 0), 0);
        // Absurd rate: u128 intermediates keep it exact — a
        // saturating u64 divisor would overstate affordability
        // (review regression): max envelope affords 0 tokens.
        assert_eq!(affordable_context(u64::MAX, 8 * 1024 * MIB, u64::MAX), 0);
        assert_eq!(kv_bytes_for(1, u64::MAX), u64::MAX);
        // Saturating: huge rate, tiny headroom -> 0, no wrap.
        assert_eq!(affordable_context(MIB, 0, u64::MAX), 0);
    }

    fn memory_with_assumption(assumption: Option<u64>) -> RecipeMemory {
        RecipeMemory {
            estimated_ram_gib: 8.0,
            min_host_ram_gib: 32,
            context_assumption: assumption,
            kv_mib_per_1k_tokens: None,
            source: FootprintSource::default(),
            measured_on: None,
        }
    }

    #[test]
    fn assess_context_envelope_warns_over_and_missing() {
        let envelope = 16 * 1024 * MIB;
        let weights = 8 * 1024 * MIB;
        // The 8 GiB footprint includes KV for the declared 131072
        // context assumption: 131072 * 8 MiB / 1000 rounded up =
        // 1,099,511,628 B, leaving 7,490,422,964 B base weights.
        // Tight 9 GiB envelope then leaves 2,173,253,452 B for KV,
        // affording 259,072 tokens at 8 MiB/1K (previously the
        // assumption was ignored and it reported 128,000).
        let tight = 9 * 1024 * MIB;
        let over = assess_context_envelope(
            &memory_with_assumption(Some(131_072)),
            262_144,
            tight,
            weights,
            0,
        );
        match &over {
            ContextEnvelope::OverEnvelope {
                context_length,
                affordable,
                kv_bytes_needed,
                kv_bytes_available,
            } => {
                assert_eq!(*context_length, 262_144);
                assert_eq!(*affordable, 259_072);
                assert_eq!(*kv_bytes_needed, 2_199_023_256);
                assert_eq!(*kv_bytes_available, 2_173_253_452);
            }
            other => panic!("expected OverEnvelope, got {other:?}"),
        }
        assert!(over.reason().contains("262144"));
        assert!(over.reason().contains("259072"));

        // Inside the envelope: silent WithinEnvelope.
        let within = assess_context_envelope(
            &memory_with_assumption(Some(131_072)),
            65_536,
            tight,
            weights,
            0,
        );
        assert_eq!(
            within,
            ContextEnvelope::WithinEnvelope {
                affordable: 259_072
            }
        );

        // Missing assumption warns (still loads — advisory type).
        let missing =
            assess_context_envelope(&memory_with_assumption(None), 262_144, envelope, weights, 0);
        assert_eq!(
            missing,
            ContextEnvelope::MissingAssumption {
                context_length: 262_144
            }
        );
        assert!(missing.reason().contains("no context_assumption"));
    }

    #[test]
    fn recipe_kv_rate_and_assumption_change_fit_math() {
        // 32 GiB envelope, 16 GiB footprint budgeted at 131,072
        // tokens. At the Flash-Next f16 upper reference (26 MiB/1K)
        // the assumption consumes ~3.4 GiB, whereas q4 (7 MiB/1K)
        // consumes ~0.9 GiB, leaving different affordable contexts.
        let envelope = 32 * 1024 * MIB;
        let footprint = 16 * 1024 * MIB;
        let mut memory = memory_with_assumption(Some(131_072));
        memory.kv_mib_per_1k_tokens = Some(26);
        let f16 = assess_context_envelope(&memory, 4_000_000, envelope, footprint, 0);
        let f16_affordable = match f16 {
            ContextEnvelope::OverEnvelope { affordable, .. } => affordable,
            other => panic!("expected f16 26 MiB/1K to exceed at 4M tokens, got {other:?}"),
        };
        assert_eq!(f16_affordable, 761_225);
        memory.kv_mib_per_1k_tokens = Some(7);
        let q4 = assess_context_envelope(&memory, 4_000_000, envelope, footprint, 0);
        let q4_affordable = match q4 {
            ContextEnvelope::OverEnvelope { affordable, .. } => affordable,
            other => panic!("expected q4 7 MiB/1K to exceed at 4M tokens, got {other:?}"),
        };
        assert!(
            q4_affordable > f16_affordable,
            "lower per-token KV rate must afford more context: q4 {q4_affordable} vs f16 {f16_affordable}"
        );
        // An explicit override argument (non-zero) beats the recipe
        // field, matching the S-36 caller-override contract; zero
        // selects the recipe rate.
        assert_eq!(effective_kv_mib_per_1k(&memory, 12), 12);
        assert_eq!(effective_kv_mib_per_1k(&memory, 0), 7);
        memory.kv_mib_per_1k_tokens = None;
        assert_eq!(effective_kv_mib_per_1k(&memory, 0), KV_MIB_PER_1K_TOKENS);
        assert_eq!(effective_kv_mib_per_1k(&memory, 12), 12);
        // A zero recipe rate is rejected by RecipeMemory validation.
        let mut bad = memory_with_assumption(Some(131_072));
        bad.kv_mib_per_1k_tokens = Some(0);
        assert!(bad.validate().is_err());
    }

    #[test]
    fn tune_typed_speculation_and_kv_quant_parse_and_validate() {
        let raw = r#"
schema = "strixd.tune.v1"
id = "gufo-typed"
name = "Typed Tune"
context_length = 262144
speculation_mode = "dflash2"
kv_cache_quant = "q8"
vision = true
"#;
        let tune = Tune::from_toml(raw).expect("typed tune parses");
        assert_eq!(tune.effective_speculation_mode(), SpeculationMode::Dflash2);
        assert_eq!(tune.kv_cache_quant, Some(KvCacheQuant::Q8));
        let json = serde_json::to_value(&tune).expect("serialize");
        assert_eq!(json["speculation_mode"], "dflash2");
        assert_eq!(json["kv_cache_quant"], "q8");
        // Legacy boolean still parses and maps to Auto; absent fields
        // stay omitted so existing seed stamps are unchanged.
        let legacy = Tune::from_toml(
            "schema = \"strixd.tune.v1\"\nid = \"legacy\"\nname = \"x\"\ncontext_length = 1\nspeculation = true\n",
        )
        .expect("legacy tune");
        assert_eq!(legacy.effective_speculation_mode(), SpeculationMode::Auto);
        assert_eq!(legacy.kv_cache_quant, None);
        let serialized = serde_json::to_value(&legacy).expect("legacy serializes");
        assert!(serialized.get("speculation_mode").is_none());
        assert!(serialized.get("kv_cache_quant").is_none());

        // Recipe validation requires drafter/vision components for
        // named speculation/vision and gates named modes on runner
        // draft_kinds.
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("recipe");
        let err = tune
            .validate_for_recipe(&recipe)
            .expect_err("drafter/vision required");
        assert!(err.to_string().contains("drafter"), "{err}");
        let mut with_components = recipe.clone();
        with_components.drafter = Some(RecipeComponent {
            tier: Some(ArtifactTier::ModelDir),
            source: "hf://o/r/drafter.gguf".to_string(),
            revision: None,
            sha256: None,
        });
        with_components.vision = Some(RecipeComponent {
            tier: Some(ArtifactTier::ModelDir),
            source: "hf://o/r/mmproj.gguf".to_string(),
            revision: None,
            sha256: None,
        });
        tune.validate_for_recipe(&with_components)
            .expect("components satisfy tune");
        let supports = RunnerSupports {
            draft_kinds: vec!["dspark".to_string()],
            min_build: None,
            accel: None,
            prompt_cache: None,
        };
        let err = tune
            .validate_for_recipe_and_supports(&with_components, Some(&supports))
            .expect_err("runner draft_kinds must include mode");
        assert!(
            err.to_string().contains("supports.draft_kinds") && err.to_string().contains("dflash2"),
            "{err}"
        );
        let supports_ok = RunnerSupports {
            draft_kinds: vec!["dflash2".to_string()],
            min_build: None,
            accel: None,
            prompt_cache: None,
        };
        tune.validate_for_recipe_and_supports(&with_components, Some(&supports_ok))
            .expect("supported mode admits");
        // Requires restart when typed mode/quant changes.
        let mut changed = tune.clone();
        changed.kv_cache_quant = Some(KvCacheQuant::Q4);
        assert!(tune.requires_restart_from(&changed));
    }

    #[test]
    fn recipe_task_wire_names_cover_all_seven_modalities() {
        let expected = [
            (RecipeTask::Llm, "llm"),
            (RecipeTask::Embedding, "embedding"),
            (RecipeTask::Rerank, "rerank"),
            (RecipeTask::Tts, "tts"),
            (RecipeTask::Asr, "asr"),
            (RecipeTask::Decision, "decision"),
            (RecipeTask::Image, "image"),
        ];
        assert_eq!(RecipeTask::ALL, expected.map(|(task, _)| task));
        for (task, wire) in expected {
            assert_eq!(task.as_str(), wire);
            let serialized = serde_json::to_string(&task).expect("task serializes");
            assert_eq!(serialized, format!("\"{wire}\""));
            let parsed: RecipeTask = serde_json::from_str(&serialized).expect("task parses");
            assert_eq!(parsed, task);
            let schema = recipe_json_schema();
            assert!(
                schema["$defs"]["RecipeTask"]["enum"]
                    .as_array()
                    .is_some_and(|values| values.iter().any(|v| v == wire)),
                "generated schema must list task {wire}"
            );
        }
        assert!(RecipeTask::Llm.is_default());
        assert!(
            expected
                .iter()
                .all(|(task, _)| *task == RecipeTask::Llm || !task.is_default())
        );
        for (task, wire) in expected {
            let raw = LIBOSMOS_RECIPE_TOML.replace(
                "engine = \"libosmos\"",
                &format!("engine = \"gufo\"\ntask = \"{wire}\""),
            );
            let recipe = Recipe::from_toml(&raw).unwrap_or_else(|error| {
                panic!("recipe task {wire} must validate: {error}");
            });
            assert_eq!(recipe.task, task);
        }
    }

    #[test]
    fn generated_recipe_schema_matches_committed_copy() {
        // S-39: the committed schema is generator output,
        // byte-for-byte (regenerate with
        // `cargo run -p strixd-core --bin generate-recipe-schema`
        // and mirror to strixd-recipes when it changes).
        let committed = include_str!("../schemas/recipe.schema.json");
        let generated = format!(
            "{}\n",
            serde_json::to_string_pretty(&recipe_json_schema()).expect("schema serializes")
        );
        assert_eq!(generated, committed);
    }

    const VALID_CONFIG_TOML: &str = r#"
bind_addr = "127.0.0.1:9090"
default_channel = "verified"
execution_mode = "container"
catalog_path = "/opt/strixd/catalog.json"
container_image = "ghcr.io/example/strixd-runner:test"

[memory_budget]
max_bytes = 137438953472
reserve_bytes = 8589934592

[tier_store]
model_dir = "/opt/strixd/models"
nvme_tier_dir = "/opt/strixd/nvme-tier"
"#;

    const LIBOSMOS_RECIPE_TOML: &str = r#"
schema = "strixd.recipe.v2"
id = "libosmos/muse-glimmer-1.5"
name = "Meta Muse-Glimmer-1.5-30B (libosmos)"
engine = "libosmos"

[memory]
estimated_ram_gib = 23.1
min_host_ram_gib = 32

[[artifacts]]
kind = "weights"
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/muse-glimmer-1.5"
"#;

    const CRUCIBLE_RECIPE_TOML: &str = r#"
schema = "strixd.recipe.v2"
id = "crucible-strix-halo/qwen4-exl3"
name = "Qwen4 EXL3 (crucible-strix-halo)"
engine = "crucible-strix-halo"

[memory]
estimated_ram_gib = 28.0
min_host_ram_gib = 64

[[artifacts]]
kind = "weights"
tier = "model_dir"
source = "hf://jaedync/qwen4-exl3"

[[artifacts]]
kind = "kv-pool"
tier = "nvme_tier_dir"
source = "local://crucible-kv/qwen4-exl3"
"#;

    const RUNNERS_JSON: &str = r#"{
  "schema": "strixd.runners.v1",
  "rocm_base": {
    "target": "gfx1151",
    "source_index": "https://nightly.repo.amd.com/rocm/core/tarball/",
    "channels": {"nightly": null, "verified": null}
  },
  "runners": [
    {
      "id": "libosmos-rocm-gfx1151",
      "engine": "libosmos",
      "upstream_repo": "mrsirg97-rgb/libosmos",
      "configuration": "rocm-gfx1151",
      "recipe_dir": "runners/libosmos",
      "channels": {"nightly": null, "verified": null}
    },
    {
      "id": "project-maya-vulkan",
      "engine": "project-maya",
      "upstream_repo": "mw00/project-maya",
      "configuration": "vulkan",
      "recipe_dir": "runners/project-maya",
      "channels": {"nightly": null, "verified": null}
    }
  ]
}"#;

    fn sample_sha256() -> String {
        "0123456789abcdef".repeat(4)
    }

    fn recipe_toml_with_all_revisions() -> String {
        r#"
schema = "strixd.recipe.v2"
id = "libosmos/muse-glimmer-1.5"
name = "Meta Muse-Glimmer-1.5-30B (libosmos)"
engine = "libosmos"
revision = "4.05bpw_h6_ng6"

[memory]
estimated_ram_gib = 23.1
min_host_ram_gib = 32

[drafter]
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/dflash2"
revision = "drafter_v2"

[vision]
source = "hf://mrsirg97-rgb/osmos-packs/vit"
revision = "vision.2026"

[[overlays]]
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/q5k-dense"
revision = "overlay-1"

[[artifacts]]
kind = "weights"
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/muse-glimmer-1.5"
revision = "art/1.0"
"#
        .to_string()
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-core-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn memory_budget_subtracts_reserve_safely() {
        let budget = MemoryBudget {
            max_bytes: 128,
            reserve_bytes: 16,
        };
        assert_eq!(budget.allocatable_bytes(), 112);

        let underflow = MemoryBudget {
            max_bytes: 8,
            reserve_bytes: 16,
        };
        assert_eq!(underflow.allocatable_bytes(), 0);
    }

    #[test]
    fn memory_budget_allocatable_capped_tracks_live_pool() {
        // Configured ceiling 110 - 8 = 102 GiB (the static default).
        let budget = MemoryBudget {
            max_bytes: 110 * 1024 * 1024 * 1024,
            reserve_bytes: 8 * 1024 * 1024 * 1024,
        };
        let allocatable = budget.allocatable_bytes();
        assert_eq!(allocatable, 102 * 1024 * 1024 * 1024);

        // Unknown pool: operator ceiling stands unchanged (never 0).
        assert_eq!(budget.allocatable_capped(None), allocatable);

        // Fixture hosts smaller than the configuration cap it.
        for host_gib in [32_u64, 64] {
            let pool = host_gib * 1024 * 1024 * 1024;
            assert_eq!(
                budget.allocatable_capped(Some(pool)),
                pool,
                "{host_gib} GiB host must cap the ceiling"
            );
        }

        // A host larger than the configuration never raises the
        // configured ceiling.
        let pool_128 = 128 * 1024 * 1024 * 1024;
        assert_eq!(budget.allocatable_capped(Some(pool_128)), allocatable);

        // Regression (S-02 fix round, MINOR 1): `Some(0)` is the
        // latent API trap for "unknown" — it must behave like
        // `None`, never zero the ceiling.
        assert_eq!(budget.allocatable_capped(Some(0)), allocatable);
    }

    #[test]
    fn slot_state_transition_table_is_exhaustive() {
        // S-06 expected table, written out in full (rows = from,
        // cols = to, order Pending/Starting/Warming/Running/
        // Stopping/Stopped/Failed) so the guard cannot drift
        // without this matrix failing. Self-transitions are not
        // transitions; Stopped is terminal.
        let states = [
            SlotState::Pending,
            SlotState::Starting,
            SlotState::Warming,
            SlotState::Running,
            SlotState::Stopping,
            SlotState::Stopped,
            SlotState::Failed,
        ];
        let expected: [[bool; 7]; 7] = [
            // to: Pending Starting Warming Running Stopping Stopped Failed
            [false, true, false, false, false, false, false], // Pending
            [false, false, true, true, false, false, true],   // Starting
            [false, false, false, true, false, false, true],  // Warming
            [false, false, false, false, true, false, true],  // Running
            [false, false, false, false, false, true, false], // Stopping
            [false, false, false, false, false, false, false], // Stopped
            [false, false, false, false, true, false, false], // Failed
        ];
        for (row, from) in states.iter().enumerate() {
            for (col, to) in states.iter().enumerate() {
                let legal = expected[row][col];
                assert_eq!(from.can_transition(*to), legal, "{from:?} -> {to:?}");
                match from.transition(*to, false) {
                    Ok(next) => {
                        assert!(legal, "{from:?} -> {to:?} must be refused unforced");
                        assert_eq!(next, *to);
                    }
                    Err(error) => {
                        assert!(!legal, "{from:?} -> {to:?} must be legal unforced");
                        let message = error.to_string();
                        assert!(
                            message.contains(from.as_str()) && message.contains(to.as_str()),
                            "error must name both states: {message}"
                        );
                    }
                }
                // Forced transitions always land on the target;
                // force is the confirmed-cleanup escape hatch.
                assert_eq!(from.transition(*to, true).ok(), Some(*to));
            }
        }
    }

    #[test]
    fn slot_transition_applies_guard_and_force() {
        let mut slot = Slot {
            id: "slot-1".to_string(),
            recipe_id: "test/model".to_string(),
            engine: Engine::LlamaCpp,
            state: SlotState::Pending,
            pinned: false,
            estimated_ram_bytes: 1024,
            pid: None,
            last_used_at_unix_ms: 1_700_000_000_000,
            stalled: false,
            requests_served: 0,
            requests_failed: 0,
            last_ttft_ms: None,
            failure_reason: None,
        };
        assert!(slot.transition(SlotState::Running, false).is_err());
        assert_eq!(slot.state, SlotState::Pending);
        slot.transition(SlotState::Starting, false)
            .expect("Pending -> Starting is legal");
        assert_eq!(slot.state, SlotState::Starting);
        // Drifted-record rescue at a confirmed-cleanup site:
        // force lands on Stopped from any state.
        slot.transition(SlotState::Stopped, true)
            .expect("forced transition lands on the target");
        assert_eq!(slot.state, SlotState::Stopped);
    }

    #[test]
    fn default_config_binds_localhost() {
        let cfg = StrixdConfig::default();
        assert_eq!(cfg.bind_addr, "127.0.0.1:8080");
        assert_eq!(cfg.default_channel, Channel::Nightly);
        assert_eq!(cfg.execution_mode, ExecutionMode::Native);
        assert_eq!(cfg.catalog_path, None);
    }

    #[test]
    fn default_model_dir_resolves_absolute_state_then_xdg_then_home() {
        use std::ffi::OsStr;
        let state = OsStr::new("/var/lib/strixd");
        let xdg = OsStr::new("/xdg-data");
        let home = OsStr::new("/home/tester");
        assert_eq!(
            default_model_dir_from(Some(state), Some(xdg), Some(home)),
            Some(PathBuf::from("/var/lib/strixd/models"))
        );
        assert_eq!(
            default_model_dir_from(None, Some(xdg), Some(home)),
            Some(PathBuf::from("/xdg-data/strixd/models"))
        );
        assert_eq!(
            default_model_dir_from(None, None, Some(home)),
            Some(PathBuf::from("/home/tester/.local/share/strixd/models"))
        );
        assert_eq!(default_model_dir_from(None, None, None), None);
        // Empty and relative env entries never anchor against cwd.
        let empty = OsStr::new("");
        let relative = OsStr::new("relative/path");
        assert_eq!(
            default_model_dir_from(Some(empty), Some(empty), Some(empty)),
            None
        );
        assert_eq!(
            default_model_dir_from(Some(relative), Some(relative), Some(home)),
            Some(PathBuf::from("/home/tester/.local/share/strixd/models"))
        );
        // systemd may list several directories: first absolute wins.
        let multi = OsStr::new("/var/lib/strixd:/var/lib/other");
        assert_eq!(
            default_model_dir_from(Some(multi), Some(xdg), Some(home)),
            Some(PathBuf::from("/var/lib/strixd/models"))
        );
    }

    #[test]
    fn config_parses_valid_toml() {
        let cfg = StrixdConfig::from_toml(VALID_CONFIG_TOML).expect("valid config");
        assert_eq!(cfg.bind_addr, "127.0.0.1:9090");
        assert_eq!(cfg.default_channel, Channel::Verified);
        assert_eq!(cfg.execution_mode, ExecutionMode::Container);
        assert_eq!(
            cfg.container_image.as_deref(),
            Some("ghcr.io/example/strixd-runner:test")
        );
        assert_eq!(
            cfg.catalog_path,
            Some(PathBuf::from("/opt/strixd/catalog.json"))
        );
        assert_eq!(cfg.memory_budget.allocatable_bytes(), 128_849_018_880);
        assert_eq!(
            cfg.tier_store.nvme_tier_dir,
            Some(PathBuf::from("/opt/strixd/nvme-tier"))
        );
    }

    #[test]
    fn config_parses_per_engine_container_images() {
        let raw = VALID_CONFIG_TOML.replace(
            "container_image = \"ghcr.io/example/strixd-runner:test\"\n",
            "",
        ) + "\n[container_images]\ngufo = \"ghcr.io/example/gufo:1\"\n\"gufo/rocm-gfx1151-npu\" = \"ghcr.io/example/gufo-npu:1\"\n\"llama-cpp\" = \"ghcr.io/example/llama:1\"\n";
        let cfg = StrixdConfig::from_toml(&raw).expect("container_images map parses");
        let value = serde_json::to_value(&cfg).expect("config serializes");
        assert_eq!(value["container_images"]["gufo"], "ghcr.io/example/gufo:1");
        assert_eq!(
            value["container_images"]["gufo/rocm-gfx1151-npu"],
            "ghcr.io/example/gufo-npu:1"
        );
        // Invalid image values and unknown engine keys are rejected.
        let bad_value = raw.replace("ghcr.io/example/gufo:1", "bad image");
        assert!(StrixdConfig::from_toml(&bad_value).is_err());
        let bad_key = raw.replace("\"llama-cpp\" =", "\"not-an-engine\" =");
        assert!(StrixdConfig::from_toml(&bad_key).is_err());
        // Resolution precedence: engine/config > engine > global.
        assert_eq!(
            cfg.resolve_container_image(Engine::Gufo, Some("rocm-gfx1151-npu")),
            Some("ghcr.io/example/gufo-npu:1")
        );
        assert_eq!(
            cfg.resolve_container_image(Engine::Gufo, Some("rocm-gfx1151")),
            Some("ghcr.io/example/gufo:1")
        );
        assert_eq!(
            cfg.resolve_container_image(Engine::LlamaCpp, None),
            Some("ghcr.io/example/llama:1")
        );
        assert_eq!(cfg.resolve_container_image(Engine::ProjectMaya, None), None);
        let with_fallback = raw.replace(
            "catalog_path = \"/opt/strixd/catalog.json\"\n",
            "catalog_path = \"/opt/strixd/catalog.json\"\ncontainer_image = \"ghcr.io/example/fallback:1\"\n",
        );
        let cfg = StrixdConfig::from_toml(&with_fallback).expect("fallback config");
        assert_eq!(
            cfg.resolve_container_image(Engine::ProjectMaya, None),
            Some("ghcr.io/example/fallback:1")
        );
    }

    #[test]
    fn config_rejects_container_mode_without_image() {
        // Regression (CodeRabbit #93 finding 1): container mode
        // with no image source must fail validation (boot-loud),
        // never degrade to per-Route 503s. Native stays lenient.
        let missing = VALID_CONFIG_TOML.replace(
            "container_image = \"ghcr.io/example/strixd-runner:test\"\n",
            "",
        );
        let err =
            StrixdConfig::from_toml(&missing).expect_err("container mode without image must fail");
        assert!(
            err.to_string().contains("container_image"),
            "error must name the missing key: {err}"
        );

        let blank = VALID_CONFIG_TOML.replace("ghcr.io/example/strixd-runner:test", "  ");
        assert!(StrixdConfig::from_toml(&blank).is_err());

        let native_ok = missing.replace(
            "execution_mode = \"container\"",
            "execution_mode = \"native\"",
        );
        assert!(
            StrixdConfig::from_toml(&native_ok).is_ok(),
            "native mode needs no image"
        );
    }

    #[test]
    fn config_rejects_invalid_bind_addr() {
        let raw = VALID_CONFIG_TOML.replace("127.0.0.1:9090", "not-an-address");
        assert!(StrixdConfig::from_toml(&raw).is_err());
    }

    #[test]
    fn config_rejects_reserve_not_less_than_max() {
        let raw = VALID_CONFIG_TOML.replace("8589934592", "137438953472");
        assert!(StrixdConfig::from_toml(&raw).is_err());
    }

    #[test]
    fn config_rejects_parent_dir_model_path() {
        let raw = VALID_CONFIG_TOML.replace("/opt/strixd/models", "models/../../etc/models");
        assert!(StrixdConfig::from_toml(&raw).is_err());
    }

    #[test]
    fn config_rejects_unknown_field() {
        let raw = format!("{VALID_CONFIG_TOML}\nunknown_key = true\n");
        assert!(StrixdConfig::from_toml(&raw).is_err());
    }

    #[test]
    fn config_load_or_default_missing_file_returns_default() {
        let dir = unique_temp_dir("missing");
        let missing = dir.join("does-not-exist.toml");
        let cfg = StrixdConfig::load_or_default(&missing).expect("missing file defaults");
        assert_eq!(cfg, StrixdConfig::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_load_or_default_reads_existing_file() {
        let dir = unique_temp_dir("load-valid");
        let path = dir.join("config.toml");
        fs::write(&path, VALID_CONFIG_TOML).expect("write config");
        let cfg = StrixdConfig::load_or_default(&path).expect("load valid config");
        assert_eq!(cfg.bind_addr, "127.0.0.1:9090");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_load_or_default_rejects_corrupt_file() {
        let dir = unique_temp_dir("load-corrupt");
        let path = dir.join("config.toml");
        fs::write(&path, "bind_addr = [\n").expect("write corrupt config");
        assert!(StrixdConfig::load_or_default(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_load_or_default_rejects_empty_and_directory_paths() {
        assert!(matches!(
            StrixdConfig::load_or_default(Path::new("")),
            Err(CoreError::InvalidPath(_))
        ));
        assert!(StrixdConfig::load_or_default(&std::env::temp_dir()).is_err());
    }

    #[test]
    fn recipe_parses_libosmos_fixture() {
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        assert_eq!(recipe.schema, RECIPE_SCHEMA);
        assert_eq!(recipe.engine, Engine::Libosmos);
        assert_eq!(recipe.engine.as_str(), "libosmos");
        assert_eq!(recipe.artifacts.len(), 1);
        assert_eq!(recipe.artifacts[0].tier, ArtifactTier::ModelDir);
        // S-26 slim break: a Recipe serializes file facts only, no
        // tune fields.
        let serialized = serde_json::to_string(&recipe).expect("serialize recipe");
        for forbidden in ["context_length", "launch", "tune_ref"] {
            assert!(
                !serialized.contains(forbidden),
                "slim Recipe must not serialize {forbidden}: {serialized}"
            );
        }
    }

    #[test]
    fn tune_validate_rejects_universal_managed_flags_in_extra_args() {
        // S-07 save-time screen: every universal managed flag, in
        // every spelling, is rejected naming the declared flag and
        // the universal owner. The screen moved with the field from
        // Recipe to Tune (S-26).
        let base = sample_tune();
        for (extra_args, declared) in [
            (vec!["--host"], "--host"),
            (vec!["--port=9999"], "--port"),
            (vec!["--ctx_size=4096"], "--ctx-size"),
            (vec!["--config=/tmp/pack"], "--config"),
            (vec!["--ctx", "4096"], "--ctx"),
            (vec!["--speculative", "dflash2"], "--speculative"),
            (vec!["--mmproj", "/tmp/mmproj.gguf"], "--mmproj"),
            (vec!["--model", "/tmp/m.gguf"], "--model"),
            (vec!["--context=4096"], "--context"),
            (vec!["-i"], "-i"),
            (vec!["-p8080"], "-p"),
            (vec!["-m=/tmp/m.gguf"], "-m"),
            (vec!["-c4096"], "-c"),
        ] {
            let mut tune = base.clone();
            tune.launch.extra_args = extra_args.iter().map(ToString::to_string).collect();
            let err = tune.validate().expect_err("managed flag must be rejected");
            let message = err.to_string();
            assert!(
                message.contains(declared) && message.contains("universal managed set"),
                "extra_args {extra_args:?} must name {declared} + universal owner, got {message}"
            );
            assert!(
                matches!(err, CoreError::Validation(_)),
                "managed-flag rejection must be Validation, got {err:?}"
            );
        }
    }

    #[test]
    fn tune_validate_passes_non_managed_and_post_terminator_extra_args() {
        // S-07: non-owned flags (the sibling catalog's are among
        // them), near-miss names, case variants, malformed tokens,
        // and anything after a bare `--` pass the save-time screen.
        let base = sample_tune();
        for extra_args in [
            vec!["--speculative-legacy"],
            vec!["--dflash2"],
            vec!["--flash-attn", "on"],
            vec!["--ports"],
            vec!["--Port=9999"],
            vec!["=x", "-", "--=x"],
            vec!["--", "--port", "-p8080"],
        ] {
            let mut tune = base.clone();
            tune.launch.extra_args = extra_args.iter().map(ToString::to_string).collect();
            tune.validate()
                .unwrap_or_else(|err| panic!("extra_args {extra_args:?} must pass, got {err}"));
        }
    }

    #[test]
    fn managed_flag_matching_rules_are_token_exact() {
        // S-07 matcher (shared with launch screening): exact name
        // after `=` split and `_`/`-` folding, case-sensitive,
        // first-letter shorts, no prefix matches.
        let managed: &[&str] = &["--port", "--ctx-size", "-p", "-c"];
        for (token, declared) in [
            ("--port", "--port"),
            ("--port=8080", "--port"),
            ("--ctx_size=4096", "--ctx-size"),
            ("-p", "-p"),
            ("-p=8080", "-p"),
            ("-p8080", "-p"),
            ("-c4096", "-c"),
        ] {
            assert_eq!(
                managed_flag_for_token(token, managed),
                Some(declared),
                "token {token:?}"
            );
        }
        for token in [
            "--ports", "--Port", "--=x", "-", "=x", "port", "-1", "---port",
        ] {
            assert_eq!(
                managed_flag_for_token(token, managed),
                None,
                "token {token:?} must not match"
            );
        }
        let args: Vec<String> = ["--", "--port"].iter().map(ToString::to_string).collect();
        assert_eq!(first_managed_flag_offense(&args, managed), None);
        let args: Vec<String> = ["--other", "-p8080"]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            first_managed_flag_offense(&args, managed),
            Some(("-p", "-p8080"))
        );
    }

    #[test]
    fn tune_launch_sentinel_parses_when_present() {
        // S-04/S-26: `launch.sentinel` moved to the Tune.
        let raw = r#"
schema = "strixd.tune.v1"
id = "gufo-sentinel"
name = "Sentinel Tune"
context_length = 32768

[launch]
extra_args = ["--dflash2"]
sentinel = true
"#;
        let tune = Tune::from_toml(raw).expect("valid tune");
        assert!(tune.launch.sentinel);
        tune.validate().expect("sentinel tune validates");
        let json = serde_json::to_string(&tune).expect("serialize tune");
        assert!(json.contains("\"sentinel\":true"), "got {json}");
    }

    #[test]
    fn recipe_parses_nvme_tier_artifacts() {
        let recipe = Recipe::from_toml(CRUCIBLE_RECIPE_TOML).expect("valid recipe");
        assert_eq!(recipe.engine, Engine::CrucibleStrixHalo);
        assert_eq!(recipe.artifacts.len(), 2);
        assert_eq!(recipe.artifacts[1].kind, "kv-pool");
        assert_eq!(recipe.artifacts[1].tier, ArtifactTier::NvmeTierDir);
    }

    #[test]
    fn recipe_rejects_legacy_v1_schema() {
        // S-26 slim break: the TOML reader accepts the slim v2 shape
        // only; a v1 Recipe is normalized by the catalog reader only.
        let raw = LIBOSMOS_RECIPE_TOML.replace("strixd.recipe.v2", "strixd.recipe.v1");
        let err = Recipe::from_toml(&raw).expect_err("v1 TOML must be rejected");
        assert!(
            err.to_string().contains("strixd.recipe.v2"),
            "error names the current schema: {err}"
        );
    }

    #[test]
    fn recipe_v2_rejects_tune_keys_at_top_level_naming_replacement() {
        let inject = |key: &str, value: &str| {
            LIBOSMOS_RECIPE_TOML.replace(
                "engine = \"libosmos\"",
                &format!("engine = \"libosmos\"\n{key} = {value}"),
            )
        };
        for (key, value) in [
            ("context_length", "4096"),
            ("launch", "{ extra_args = [] }"),
            ("tune_ref", "\"gufo-default-chat\""),
            ("speculation", "true"),
            ("enable_thinking", "true"),
        ] {
            let raw = inject(key, value);
            let err = Recipe::from_toml(&raw)
                .expect_err(&format!("tune key {key} at recipe top level must fail"));
            let message = err.to_string();
            assert!(
                message.contains(key) && message.contains("strixd.tune.v1"),
                "error for {key} must name the key and strixd.tune.v1 replacement: {message}"
            );
        }
        // Same rejection through the catalog JSON reader.
        let catalog = r#"{
  "recipes": [{
    "schema": "strixd.recipe.v2",
    "id": "libosmos/muse-glimmer-1.5",
    "name": "Meta Muse-Glimmer-1.5-30B (libosmos)",
    "engine": "libosmos",
    "context_length": 4096,
    "memory": {"estimated_ram_gib": 23.1, "min_host_ram_gib": 32},
    "artifacts": [{"kind": "weights", "tier": "model_dir", "source": "hf://example/model"}]
  }],
  "schema": "strixd.catalog.v2",
  "tunes": [{
    "schema": "strixd.tune.v1",
    "id": "gufo-default-chat",
    "name": "Default",
    "context_length": 4096
  }]
}"#;
        let err = RecipeCatalog::from_json(catalog).expect_err("tune key in v2 recipe must fail");
        assert!(
            err.to_string().contains("context_length")
                && err.to_string().contains("strixd.tune.v1"),
            "catalog error must name the key and replacement: {err}"
        );
    }

    #[test]
    fn recipe_rejects_unknown_tier() {
        let raw = LIBOSMOS_RECIPE_TOML.replace("\"model_dir\"", "\"scratch_dir\"");
        assert!(Recipe::from_toml(&raw).is_err());
    }

    #[test]
    fn recipe_rejects_empty_artifacts() {
        let no_artifacts = LIBOSMOS_RECIPE_TOML
            .replace("[memory]\n", "artifacts = []\n\n[memory]\n")
            .replace(
                "\n[[artifacts]]\nkind = \"weights\"\ntier = \"model_dir\"\nsource = \"hf://mrsirg97-rgb/osmos-packs/muse-glimmer-1.5\"\n",
                "\n",
            );
        let err = Recipe::from_toml(&no_artifacts).expect_err("empty artifacts should fail");
        assert!(
            err.to_string()
                .contains("recipe artifacts must not be empty"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn config_rejects_equivalent_tier_store_paths() {
        let raw = VALID_CONFIG_TOML
            .replace("/opt/strixd/models", "models")
            .replace("/opt/strixd/nvme-tier", "./models");
        let err = StrixdConfig::from_toml(&raw).expect_err("equivalent tier paths should fail");
        assert!(
            err.to_string().contains("must differ"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn runner_manifest_rejects_hostless_url_and_extra_repo_segment() {
        let hostless_index = RUNNERS_JSON.replace(
            "https://nightly.repo.amd.com/rocm/core/tarball/",
            "https://",
        );
        assert!(RunnerManifest::from_json(&hostless_index).is_err());

        let hostless_release = RUNNERS_JSON.replace(
            "\"nightly\": null, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
            "\"nightly\": {\"url\": \"https://\"}, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
        );
        assert!(RunnerManifest::from_json(&hostless_release).is_err());

        let extra_segment = RUNNERS_JSON.replace("mrsirg97-rgb/libosmos", "owner/repo/extra");
        assert!(RunnerManifest::from_json(&extra_segment).is_err());
    }

    #[test]
    fn recipe_parses_optional_sha256_overlays_drafter_and_vision() {
        let sha = sample_sha256();
        let raw = format!(
            r#"
schema = "strixd.recipe.v2"
id = "libosmos/muse-glimmer-1.5"
name = "Meta Muse-Glimmer-1.5-30B (libosmos)"
engine = "libosmos"
sha256 = "{sha}"

[memory]
estimated_ram_gib = 23.1
min_host_ram_gib = 32

[drafter]
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/dflash2"
sha256 = "{sha}"

[vision]
source = "hf://mrsirg97-rgb/osmos-packs/vit"

[[overlays]]
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/q5k-dense"

[[artifacts]]
kind = "weights"
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/muse-glimmer-1.5"
sha256 = "{sha}"
"#
        );
        let recipe = Recipe::from_toml(&raw).expect("recipe with optional components");
        assert_eq!(recipe.sha256.as_deref(), Some(sha.as_str()));
        assert_eq!(recipe.overlays.len(), 1);
        assert!(recipe.drafter.is_some());
        assert!(recipe.vision.is_some());
        assert_eq!(recipe.artifacts[0].sha256.as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn recipe_parses_optional_revision_at_all_levels_and_round_trips() {
        let recipe = Recipe::from_toml(&recipe_toml_with_all_revisions()).expect("valid revisions");
        assert_eq!(recipe.revision.as_deref(), Some("4.05bpw_h6_ng6"));
        assert_eq!(recipe.artifacts[0].revision.as_deref(), Some("art/1.0"));
        assert_eq!(recipe.overlays[0].revision.as_deref(), Some("overlay-1"));
        assert_eq!(
            recipe.drafter.as_ref().and_then(|d| d.revision.as_deref()),
            Some("drafter_v2")
        );
        assert_eq!(
            recipe.vision.as_ref().and_then(|v| v.revision.as_deref()),
            Some("vision.2026")
        );
        let serialized = toml::to_string(&recipe).expect("recipe serializes");
        assert!(
            serialized.contains("revision = \"4.05bpw_h6_ng6\""),
            "serialized recipe missing top-level revision: {serialized}"
        );
        let reparsed = Recipe::from_toml(&serialized).expect("round-tripped recipe");
        assert_eq!(reparsed, recipe);
        // The schema ban is case-sensitive: only lowercase `.lock` is barred.
        let upper = recipe_toml_with_all_revisions().replace("4.05bpw_h6_ng6", "x.LOCK");
        let recipe = Recipe::from_toml(&upper).expect("uppercase LOCK revision");
        assert_eq!(recipe.revision.as_deref(), Some("x.LOCK"));
    }

    #[test]
    fn recipe_absent_revision_parses_as_none() {
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        assert!(recipe.revision.is_none());
        assert!(recipe.artifacts[0].revision.is_none());
    }

    #[test]
    fn recipe_parses_present_context_assumption_and_round_trips() {
        let raw = LIBOSMOS_RECIPE_TOML.replace(
            "min_host_ram_gib = 32",
            "min_host_ram_gib = 32\ncontext_assumption = 131072",
        );
        let recipe = Recipe::from_toml(&raw).expect("valid context_assumption");
        assert_eq!(recipe.memory.context_assumption, Some(131_072));
        recipe
            .validate()
            .expect("present context_assumption validates");
        let serialized = toml::to_string(&recipe).expect("recipe serializes");
        assert!(
            serialized.contains("context_assumption = 131072"),
            "serialized recipe missing context_assumption: {serialized}"
        );
        let reparsed = Recipe::from_toml(&serialized).expect("round-tripped recipe");
        assert_eq!(reparsed, recipe);
    }

    #[test]
    fn recipe_rejects_zero_context_assumption_via_validate() {
        let mut recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        recipe.memory.context_assumption = Some(0);
        let err = recipe
            .validate()
            .expect_err("zero context_assumption should fail");
        assert!(
            matches!(err, CoreError::Validation(_)),
            "zero context_assumption should fail validation, got: {err}"
        );
        assert!(
            err.to_string()
                .contains("recipe memory.context_assumption must be greater than 0"),
            "unexpected error: {err}"
        );
        let raw = LIBOSMOS_RECIPE_TOML.replace(
            "min_host_ram_gib = 32",
            "min_host_ram_gib = 32\ncontext_assumption = 0",
        );
        let err = Recipe::from_toml(&raw).expect_err("zero context_assumption should fail parsing");
        assert!(
            err.to_string()
                .contains("recipe memory.context_assumption must be greater than 0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn recipe_absent_context_assumption_parses_validates_and_is_omitted() {
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        assert_eq!(recipe.memory.context_assumption, None);
        recipe
            .validate()
            .expect("absent context_assumption validates");
        let serialized = toml::to_string(&recipe).expect("recipe serializes");
        assert!(
            !serialized.contains("context_assumption"),
            "absent context_assumption must be omitted: {serialized}"
        );
        let reparsed = Recipe::from_toml(&serialized).expect("round-tripped recipe");
        assert_eq!(reparsed, recipe);
    }

    fn recipe_with_memory_fragment(fragment: &str) -> String {
        LIBOSMOS_RECIPE_TOML.replace(
            "min_host_ram_gib = 32",
            &format!("min_host_ram_gib = 32\n{fragment}"),
        )
    }

    #[test]
    fn recipe_absent_source_defaults_to_estimated() {
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        assert_eq!(recipe.memory.source, FootprintSource::Estimated);
        assert_eq!(recipe.memory.source.as_str(), "estimated");
        assert_eq!(recipe.memory.measured_on, None);
        recipe.validate().expect("absent source validates");
    }

    #[test]
    fn recipe_parses_estimated_and_vendor_sources() {
        for (fragment, expected) in [
            ("source = \"estimated\"", FootprintSource::Estimated),
            ("source = \"vendor\"", FootprintSource::Vendor),
        ] {
            let raw = recipe_with_memory_fragment(fragment);
            let recipe = Recipe::from_toml(&raw).expect("valid source");
            assert_eq!(recipe.memory.source, expected);
            assert_eq!(recipe.memory.source.as_str(), expected.as_str());
        }
    }

    #[test]
    fn recipe_parses_measured_source_with_valid_date_and_round_trips() {
        let raw =
            recipe_with_memory_fragment("source = \"measured\"\nmeasured_on = \"2024-02-29\"");
        let recipe = Recipe::from_toml(&raw).expect("valid measured source");
        assert_eq!(recipe.memory.source, FootprintSource::Measured);
        assert_eq!(recipe.memory.measured_on.as_deref(), Some("2024-02-29"));
        recipe.validate().expect("measured with date validates");
        let serialized = toml::to_string(&recipe).expect("recipe serializes");
        assert!(
            serialized.contains("source = \"measured\""),
            "serialized recipe missing source: {serialized}"
        );
        assert!(
            serialized.contains("measured_on = \"2024-02-29\""),
            "serialized recipe missing measured_on: {serialized}"
        );
        let reparsed = Recipe::from_toml(&serialized).expect("round-tripped recipe");
        assert_eq!(reparsed, recipe);
    }

    #[test]
    fn recipe_rejects_measured_source_without_date_via_validate() {
        let mut recipe = Recipe::from_toml(&recipe_with_memory_fragment(
            "source = \"measured\"\nmeasured_on = \"2024-02-29\"",
        ))
        .expect("valid measured source");
        recipe.memory.measured_on = None;
        let err = recipe
            .validate()
            .expect_err("measured without date should fail");
        assert!(
            matches!(err, CoreError::Validation(_)),
            "measured without date should fail validation, got: {err}"
        );
        assert!(
            err.to_string()
                .contains("recipe memory.measured_on is required when memory.source is 'measured'"),
            "unexpected error: {err}"
        );
        let err = Recipe::from_toml(&recipe_with_memory_fragment("source = \"measured\""))
            .expect_err("measured without date should fail parsing");
        assert!(
            err.to_string()
                .contains("recipe memory.measured_on is required when memory.source is 'measured'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn recipe_rejects_invalid_measured_on_dates() {
        // Mirrors sibling `_valid_measured_on` (regex + fromisoformat):
        // leap/non-leap Feb 29, century rule, month 13, day 00, bad
        // separators, non-digits, wrong lengths, non-calendar days.
        let invalid = [
            "2023-02-29",
            "1900-02-29",
            "2026-13-01",
            "2026-00-10",
            "2026-01-00",
            "2026-04-31",
            "0000-01-01",
            "2026/01/15",
            "2026-1-15",
            "2026-01-5",
            "abcd-01-15",
            "2026-01-1x",
            "2026-01-15 ",
            "",
        ];
        for value in invalid {
            for source in ["measured", "estimated", "vendor"] {
                let fragment = format!("source = \"{source}\"\nmeasured_on = \"{value}\"");
                let err = Recipe::from_toml(&recipe_with_memory_fragment(&fragment))
                    .expect_err(&format!("measured_on {value:?} ({source}) should fail"));
                assert!(
                    matches!(err, CoreError::Validation(_)),
                    "measured_on {value:?} ({source}) should fail validation, got: {err}"
                );
                assert!(
                    err.to_string()
                        .contains("recipe memory.measured_on must be a YYYY-MM-DD date"),
                    "measured_on {value:?} ({source}) unexpected error: {err}"
                );
            }
        }
        // Leap-year-valid (div-400) and boundary dates pass.
        for value in ["2000-02-29", "2024-02-29", "0001-01-01", "9999-12-31"] {
            let fragment = format!("source = \"measured\"\nmeasured_on = \"{value}\"");
            let recipe = Recipe::from_toml(&recipe_with_memory_fragment(&fragment))
                .unwrap_or_else(|e| panic!("measured_on {value} should parse: {e}"));
            assert_eq!(recipe.memory.measured_on.as_deref(), Some(value));
        }
    }

    #[test]
    fn recipe_allows_valid_measured_on_with_non_measured_source() {
        // Sibling validator: a present-but-valid date is accepted for
        // any source; only an invalid date errors.
        for fragment in [
            "source = \"estimated\"\nmeasured_on = \"2026-01-15\"",
            "source = \"vendor\"\nmeasured_on = \"2026-01-15\"",
            "measured_on = \"2026-01-15\"",
        ] {
            let recipe = Recipe::from_toml(&recipe_with_memory_fragment(fragment))
                .unwrap_or_else(|e| panic!("valid measured_on ({fragment}) should parse: {e}"));
            assert_eq!(recipe.memory.measured_on.as_deref(), Some("2026-01-15"));
            recipe.validate().expect("valid measured_on validates");
        }
    }

    #[test]
    fn recipe_footprint_source_serialization_round_trips() {
        // Absent on the wire defaults to Estimated; serializing the
        // default emits source = "estimated" and re-parses equal.
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        let serialized = toml::to_string(&recipe).expect("recipe serializes");
        assert!(
            serialized.contains("source = \"estimated\""),
            "serialized recipe missing default source: {serialized}"
        );
        assert!(
            !serialized.contains("measured_on"),
            "absent measured_on must be omitted: {serialized}"
        );
        let reparsed = Recipe::from_toml(&serialized).expect("round-tripped recipe");
        assert_eq!(reparsed, recipe);
        assert_eq!(FootprintSource::default(), FootprintSource::Estimated);
        assert_eq!(FootprintSource::Measured.as_str(), "measured");
    }

    #[test]
    fn recipe_rejects_invalid_top_level_revision() {
        // Values are TOML-escaped contents, so every case is structurally
        // valid TOML that must reach `validate()` and fail there. The
        // control-char case uses the TOML `\uXXXX` escape.
        let invalid = [
            "",
            "has space",
            "..",
            "a..b",
            "trailing.",
            "x.lock",
            "/leading-slash",
            "trailing/",
            "a//b",
            "-leading-dash",
            "ünïcode",
            r"a\u0001b",
        ];
        for value in invalid {
            let raw = LIBOSMOS_RECIPE_TOML.replace(
                "engine = \"libosmos\"",
                &format!("engine = \"libosmos\"\nrevision = \"{value}\""),
            );
            let err =
                Recipe::from_toml(&raw).expect_err(&format!("revision {value:?} should fail"));
            assert!(
                matches!(err, CoreError::Validation(_)),
                "revision {value:?} should fail validation, got: {err}"
            );
            assert!(
                err.to_string()
                    .contains("recipe revision must be a valid Hub revision name"),
                "revision {value:?} unexpected error: {err}"
            );
        }
    }

    #[test]
    fn recipe_rejects_invalid_artifact_and_component_revision() {
        let artifact_raw = format!("{LIBOSMOS_RECIPE_TOML}revision = \"a..b\"\n");
        let err =
            Recipe::from_toml(&artifact_raw).expect_err("invalid artifact revision should fail");
        assert!(
            matches!(err, CoreError::Validation(_)),
            "artifact revision should fail validation, got: {err}"
        );
        assert!(
            err.to_string()
                .contains("recipe artifacts[0].revision must be a valid Hub revision name"),
            "unexpected error: {err}"
        );

        let valid = recipe_toml_with_all_revisions();
        for (from, context) in [
            ("drafter_v2", "recipe drafter.revision"),
            ("overlay-1", "recipe overlays[0].revision"),
            ("vision.2026", "recipe vision.revision"),
        ] {
            let raw = valid.replace(from, "..");
            let err = Recipe::from_toml(&raw).expect_err("invalid component revision");
            assert!(
                matches!(err, CoreError::Validation(_)),
                "{context} should fail validation, got: {err}"
            );
            assert!(
                err.to_string()
                    .contains(&format!("{context} must be a valid Hub revision name")),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn runner_manifest_parses_sibling_fixture() {
        let manifest = RunnerManifest::from_json(RUNNERS_JSON).expect("valid manifest");
        assert_eq!(manifest.schema, RUNNERS_SCHEMA);
        assert_eq!(manifest.rocm_base.target, "gfx1151");
        assert_eq!(manifest.runners.len(), 2);
        assert_eq!(manifest.runners[0].engine, Engine::Libosmos);
        assert_eq!(manifest.runners[1].configuration, "vulkan");
        assert!(manifest.runners[0].channels.nightly.is_none());
        assert!(manifest.runners[0].channels.verified.is_none());
    }

    #[test]
    fn runner_manifest_parses_populated_channel_release() {
        let sha256 = sample_sha256();
        let raw = RUNNERS_JSON.replace(
            "\"nightly\": null, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
            &format!(
                "\"nightly\": {{\"version\": \"1.2.3\", \"url\": \"https://example.invalid/libosmos.deb\", \"sha256\": \"{sha256}\"}}, \"verified\": null}}\n    }},\n    {{\n      \"id\": \"project-maya-vulkan\""
            ),
        );
        let manifest = RunnerManifest::from_json(&raw).expect("populated release");
        let release = manifest.runners[0]
            .channels
            .nightly
            .as_ref()
            .expect("nightly release present");
        assert_eq!(release.version.as_deref(), Some("1.2.3"));
        assert_eq!(release.sha256.as_deref(), Some(sha256.as_str()));
    }

    #[test]
    fn runner_manifest_rejects_wrong_schema() {
        let raw = RUNNERS_JSON.replace("strixd.runners.v1", "strixd.runners.v2");
        assert!(RunnerManifest::from_json(&raw).is_err());
    }

    fn runners_json_with_first_supports(supports: &str) -> String {
        RUNNERS_JSON.replace(
            "\"recipe_dir\": \"runners/libosmos\",",
            &format!("\"recipe_dir\": \"runners/libosmos\", \"supports\": {supports},"),
        )
    }

    #[test]
    fn runner_supports_absent_on_wire_parses_as_none_and_is_omitted() {
        // S-35 back-compat: every pre-S-35 manifest (and the sibling
        // entries without `supports`) parses with `None`, and
        // serializes byte-identically (no `supports` key emitted).
        let manifest = RunnerManifest::from_json(RUNNERS_JSON).expect("valid manifest");
        assert!(
            manifest
                .runners
                .iter()
                .all(|entry| entry.supports.is_none())
        );
        let serialized = serde_json::to_string(&manifest).expect("manifest serializes");
        assert!(!serialized.contains("supports"), "{serialized}");
    }

    #[test]
    fn runner_supports_llama_shape_parses_round_trips_and_omits_null_floor() {
        // The sibling llama entries' exact shape on the wire.
        let raw = runners_json_with_first_supports(r#"{"draft_kinds": [], "min_build": null}"#);
        let manifest = RunnerManifest::from_json(&raw).expect("llama-shaped supports");
        let supports = manifest.runners[0]
            .supports
            .clone()
            .expect("supports present");
        assert_eq!(supports.draft_kinds, Vec::<String>::new());
        assert_eq!(supports.min_build, None);
        assert!(manifest.runners[1].supports.is_none());
        let entry_json = serde_json::to_string(&manifest.runners[0]).expect("entry serializes");
        assert!(
            entry_json.contains(r#""supports":{"draft_kinds":[]}"#),
            "min_build None must be skipped, got {entry_json}"
        );
        let reparsed = RunnerManifest::from_json(
            &serde_json::to_string(&manifest).expect("manifest serializes"),
        )
        .expect("round-tripped manifest");
        assert_eq!(reparsed, manifest);
    }

    #[test]
    fn runner_supports_accel_parses_validates_and_omits_when_absent() {
        // W4-03: `accel` is the additive accelerator floor. A
        // present value round-trips after min_build; absent it is
        // skipped on the wire (byte-identical legacy output).
        let raw = runners_json_with_first_supports(
            r#"{"draft_kinds": [], "min_build": null, "accel": "accel0"}"#,
        );
        let manifest = RunnerManifest::from_json(&raw).expect("accel supports");
        let supports = manifest.runners[0]
            .supports
            .as_ref()
            .expect("supports present");
        assert_eq!(supports.accel.as_deref(), Some("accel0"));
        let serialized = serde_json::to_string(&manifest).expect("manifest serializes");
        assert!(serialized.contains(r#""accel":"accel0""#), "{serialized}");
        let reparsed = RunnerManifest::from_json(&serialized).expect("round-tripped manifest");
        assert_eq!(reparsed, manifest);

        // Blank/whitespace accel tokens are rejected.
        for blank in ["", " ", "has space"] {
            let raw = runners_json_with_first_supports(&format!(
                r#"{{"draft_kinds": [], "accel": "{blank}"}}"#
            ));
            let err = RunnerManifest::from_json(&raw).expect_err("blank accel must fail");
            assert!(
                err.to_string().contains("supports.accel"),
                "unexpected error for {blank:?}: {err}"
            );
        }

        // Direct validation path too (constructed manifests).
        let mut manifest = RunnerManifest::from_json(&runners_json_with_first_supports(
            r#"{"draft_kinds": [], "accel": "accel0"}"#,
        ))
        .expect("accel parses");
        manifest.runners[0].supports = Some(RunnerSupports {
            draft_kinds: vec![],
            min_build: None,
            accel: Some(" ".to_string()),
            prompt_cache: None,
        });
        let err = manifest
            .validate()
            .expect_err("blank accel must fail validate");
        assert!(
            err.to_string()
                .contains("runners[libosmos-rocm-gfx1151].supports.accel"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn runner_supports_empty_object_is_some_default() {
        let raw = runners_json_with_first_supports("{}");
        let manifest = RunnerManifest::from_json(&raw).expect("empty supports object");
        assert_eq!(
            manifest.runners[0].supports,
            Some(RunnerSupports::default())
        );
        manifest.validate().expect("empty supports validates");
    }

    #[test]
    fn runner_supports_with_values_parses_and_round_trips() {
        let raw = runners_json_with_first_supports(
            r#"{"draft_kinds": ["dflash", "speculative"], "min_build": 1000}"#,
        );
        let manifest = RunnerManifest::from_json(&raw).expect("valued supports");
        let supports = manifest.runners[0]
            .supports
            .as_ref()
            .expect("supports present");
        assert_eq!(supports.draft_kinds, ["dflash", "speculative"]);
        assert_eq!(supports.min_build, Some(1000));
        let serialized = serde_json::to_string(&manifest).expect("manifest serializes");
        assert!(serialized.contains(r#""min_build":1000"#), "{serialized}");
        let reparsed = RunnerManifest::from_json(&serialized).expect("round-tripped manifest");
        assert_eq!(reparsed, manifest);
    }

    #[test]
    fn runner_supports_zero_min_build_rejected_via_validate_and_from_json() {
        let raw = runners_json_with_first_supports(r#"{"draft_kinds": [], "min_build": 0}"#);
        let err = RunnerManifest::from_json(&raw).expect_err("zero min_build must fail");
        assert!(
            matches!(err, CoreError::Validation(_)),
            "zero min_build must be Validation, got {err:?}"
        );
        assert!(
            err.to_string()
                .contains("runners[libosmos-rocm-gfx1151].supports.min_build"),
            "unexpected error: {err}"
        );

        let mut manifest = RunnerManifest::from_json(&runners_json_with_first_supports(
            r#"{"draft_kinds": [], "min_build": 5}"#,
        ))
        .expect("positive min_build parses");
        manifest.runners[0].supports = Some(RunnerSupports {
            draft_kinds: vec![],
            min_build: Some(0),
            accel: None,
            prompt_cache: None,
        });
        let err = manifest
            .validate()
            .expect_err("zero min_build must fail validate");
        assert!(
            err.to_string().contains(
                "runners[libosmos-rocm-gfx1151].supports.min_build must be greater than 0"
            ),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn runner_supports_blank_draft_kind_rejected_without_echoing_value() {
        for blank in ["", " ", "has space", "trail "] {
            let raw = runners_json_with_first_supports(&format!(
                r#"{{"draft_kinds": ["{blank}"], "min_build": null}}"#
            ));
            let err =
                RunnerManifest::from_json(&raw).expect_err(&format!("blank {blank:?} must fail"));
            let message = err.to_string();
            assert!(
                message.contains(
                    "runners[libosmos-rocm-gfx1151].supports.draft_kinds[0] must be a \
                     non-empty string without whitespace"
                ),
                "blank {blank:?} unexpected error: {message}"
            );
            if !blank.trim().is_empty() {
                assert!(
                    !message.contains(blank),
                    "offending draft kind must not be echoed: {message}"
                );
            }
        }

        let raw =
            runners_json_with_first_supports(r#"{"draft_kinds": ["ok", " "], "min_build": null}"#);
        let err = RunnerManifest::from_json(&raw).expect_err("second blank kind must fail");
        assert!(
            err.to_string()
                .contains("runners[libosmos-rocm-gfx1151].supports.draft_kinds[1]"),
            "unexpected error: {err}"
        );

        let mut manifest = RunnerManifest::from_json(&runners_json_with_first_supports(
            r#"{"draft_kinds": ["ok"], "min_build": null}"#,
        ))
        .expect("valid draft kind parses");
        manifest.runners[0].supports = Some(RunnerSupports {
            draft_kinds: vec!["a b".to_string()],
            min_build: None,
            accel: None,
            prompt_cache: None,
        });
        let err = manifest
            .validate()
            .expect_err("whitespace kind must fail validate");
        assert!(
            err.to_string()
                .contains("runners[libosmos-rocm-gfx1151].supports.draft_kinds[0]"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn runner_manifest_rejects_duplicate_ids_and_bad_sha256() {
        let duplicate = RUNNERS_JSON.replace("project-maya-vulkan", "libosmos-rocm-gfx1151");
        assert!(RunnerManifest::from_json(&duplicate).is_err());

        let bad_sha = RUNNERS_JSON.replace(
            "\"nightly\": null, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
            "\"nightly\": {\"sha256\": \"not-hex\"}, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
        );
        assert!(RunnerManifest::from_json(&bad_sha).is_err());
    }

    #[test]
    fn slot_tombstone_roundtrips() {
        // S-05: dead-Slot record (not a `Slot`) serde shape.
        let tombstone = SlotTombstone {
            slot_id: "a".to_string(),
            recipe_id: Some("test/a".to_string()),
            pid: Some(4242),
            last_error: "child exited: signal: 9 (SIGKILL)".to_string(),
            died_at_ms: 5000,
            exit_code: None,
            exit_signal: Some(9),
            exit_status: Some("signal: 9 (SIGKILL)".to_string()),
            flap_count: 2,
        };
        let json = serde_json::to_string(&tombstone).expect("tombstone json");
        let parsed: SlotTombstone = serde_json::from_str(&json).expect("tombstone parses");
        assert_eq!(parsed, tombstone);
    }

    #[test]
    fn slot_failure_reason_serde_additive() {
        // S-77: live Slots never carry `failure_reason` on the
        // wire; a persisted-failed Slot merged into the slots DTO
        // does, and absent fields parse as `None`.
        let absent: Slot = serde_json::from_str(
            r#"{"id":"s","recipe_id":"r","engine":"llama-cpp","estimated_ram_bytes":1,"last_used_at_unix_ms":0}"#,
        )
        .expect("slot without failure_reason parses");
        assert_eq!(absent.failure_reason, None);
        let healthy = serde_json::to_string(&absent).expect("healthy json");
        assert!(!healthy.contains("failure_reason"), "{healthy}");

        let mut failed = absent;
        failed.failure_reason = Some("daemon_restart".to_string());
        let failed_json = serde_json::to_string(&failed).expect("failed json");
        assert!(
            failed_json.contains("\"failure_reason\":\"daemon_restart\""),
            "{failed_json}"
        );
    }

    #[test]
    fn slot_route_and_api_key_validate() {
        let mut slot = Slot {
            id: "slot-1".to_string(),
            recipe_id: "libosmos/muse-glimmer-1.5".to_string(),
            engine: Engine::Libosmos,
            state: SlotState::Running,
            pinned: true,
            estimated_ram_bytes: 24 * 1024 * 1024 * 1024,
            pid: Some(4242),
            last_used_at_unix_ms: 1_700_000_000_000,
            stalled: false,
            requests_served: 0,
            requests_failed: 0,
            last_ttft_ms: None,
            failure_reason: None,
        };
        assert!(slot.validate().is_ok());
        // S-05 additive serde (also covers the S-37 counter skips).
        let healthy = serde_json::to_string(&slot).expect("slot json");
        assert!(!healthy.contains("stalled"), "healthy json: {healthy}");
        let mut stalled_slot = slot.clone();
        stalled_slot.stalled = true;
        let stalled_json = serde_json::to_string(&stalled_slot).expect("stalled json");
        assert!(stalled_json.contains("\"stalled\":true"), "{stalled_json}");
        let absent: Slot = serde_json::from_str(
            r#"{"id":"s","recipe_id":"r","engine":"llama-cpp","estimated_ram_bytes":1,"last_used_at_unix_ms":0}"#,
        )
        .expect("slot without stalled parses");
        assert!(!absent.stalled);
        slot.estimated_ram_bytes = 0;
        assert!(slot.validate().is_err());

        let mut route = Route {
            alias: "strixd/muse-glimmer".to_string(),
            assignment_name: "strixd/muse-glimmer".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        };
        assert!(route.validate().is_ok());
        route.assignment_name = " ".to_string();
        assert!(route.validate().is_err());
        route.assignment_name = "ok".to_string();
        route.alias = String::new();
        assert!(route.validate().is_err());

        // S-25 legacy wire compat: `{alias, recipe_ids}` derives
        // assignment := alias, tail [1..] preserved, [0] not stored.
        let legacy: Route = serde_json::from_str(r#"{"alias":"a","recipe_ids":["r1","r2","r3"]}"#)
            .expect("legacy route parses");
        assert_eq!(legacy.assignment_name, "a");
        assert_eq!(
            legacy.legacy_recipe_ids_json.as_deref(),
            Some(r#"["r2","r3"]"#)
        );
        let legacy_one: Route = serde_json::from_str(r#"{"alias":"a","recipe_ids":["r1"]}"#)
            .expect("single-recipe legacy route parses");
        assert_eq!(legacy_one.assignment_name, "a");
        assert_eq!(legacy_one.legacy_recipe_ids_json, None);
        let new_form: Route = serde_json::from_str(r#"{"alias":"a","assignment_name":"shared"}"#)
            .expect("new-form route parses");
        assert_eq!(new_form.assignment_name, "shared");
        // S-25 fix: empty legacy list with no assignment_name is
        // rejected at deserialize; with one, it parses harmlessly.
        assert!(
            serde_json::from_str::<Route>(r#"{"alias":"a","recipe_ids":[]}"#).is_err(),
            "empty legacy recipe_ids without assignment_name must fail"
        );
        let empty_with_assignment: Route =
            serde_json::from_str(r#"{"alias":"a","recipe_ids":[],"assignment_name":"x"}"#)
                .expect("empty recipe_ids with assignment_name parses");
        assert_eq!(empty_with_assignment.assignment_name, "x");

        let assignment = Assignment {
            name: "shared".to_string(),
            recipe_id: "libosmos/muse-glimmer-1.5".to_string(),
            tune_ref: Some("tune.default-1".to_string()),
            execution_mode: Some(ExecutionMode::Container),
            pinned: true,
            priority: Some(7),
            overrides: TuneOverrides::default(),
            max_inflight: None,
        };
        assert!(assignment.validate().is_ok());
        let mut bad = assignment.clone();
        for name in ["has space".to_string(), "x".repeat(129)] {
            bad.name = name;
            assert!(bad.validate().is_err());
            bad = assignment.clone();
        }
        bad = assignment.clone();
        bad.recipe_id = " ".to_string();
        assert!(bad.validate().is_err());
        for priority in [256, -1] {
            bad = assignment.clone();
            bad.priority = Some(priority);
            assert!(bad.validate().is_err(), "{priority} rejected");
        }
        bad = assignment.clone();
        bad.tune_ref = Some("Bad Tune".to_string());
        assert!(bad.validate().is_err());
        bad = assignment.clone();
        bad.tune_ref = Some("-leading-dash".to_string());
        assert!(bad.validate().is_err());
    }

    #[test]
    fn route_chain_validation_bounds_duplicates_and_names() {
        let mut chain = Route {
            alias: "chain".to_string(),
            assignment_name: "chain".to_string(),
            fallback_assignment_names: vec![
                fallback_assignment_name("chain", 2),
                fallback_assignment_name("chain", 3),
            ],
            owns_assignments: true,
            legacy_recipe_ids_json: None,
        };
        assert_eq!(
            chain.assignment_names(),
            vec!["chain", "chain#2", "chain#3"]
        );
        assert!(chain.validate().is_ok());
        chain.fallback_assignment_names.push("chain".to_string());
        assert!(chain.validate().is_err());
        chain.fallback_assignment_names = (2..=MAX_ROUTE_CHAIN_LEN + 1)
            .map(|position| fallback_assignment_name("chain", position))
            .collect();
        assert!(chain.validate().is_err());
    }

    #[test]
    fn api_key_validate() {
        let mut api_key = ApiKeyConfig {
            id: "laptop".to_string(),
            label: "Laptop".to_string(),
            key_hash: sample_sha256(),
            created_at_unix_ms: Some(1_700_000_000_000),
            disabled: false,
            scopes: KeyScope::Inference,
        };
        assert!(api_key.validate().is_ok());
        api_key.key_hash = "plaintext-secret".to_string();
        assert!(api_key.validate().is_err());
    }

    /// Retired `strixd.catalog.v1` fixture (legacy v1 recipe with
    /// tune fields): rejected naming the migration.
    const CATALOG_V1_JSON: &str = r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "revision": "4.05bpw_h6_ng6", "source": "hf://turboderp/Qwen3.8-Flash-Next-exl3", "tier": "model_dir"}
      ],
      "context_length": 524288,
      "engine": "crucible-strix-halo",
      "id": "crucible-strix-halo/flash-next-exl3-4.05bpw",
      "launch": {"extra_args": ["--flash-attn"]},
      "memory": {"estimated_ram_gib": 108.0, "min_host_ram_gib": 128},
      "name": "Qwen3.8-Flash-Next EXL3 4.05bpw (crucible-strix-halo)",
      "revision": "4.05bpw_h6_ng6",
      "schema": "strixd.recipe.v1"
    }
  ],
  "schema": "strixd.catalog.v1"
}"#;

    /// `strixd.catalog.v2` still carrying a legacy `strixd.recipe.v1`
    /// recipe (pre-slim dual-publish shape): rejected at the slim break.
    const CATALOG_V2_LEGACY_RECIPE_JSON: &str = r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "revision": "4.05bpw_h6_ng6", "source": "hf://turboderp/Qwen3.8-Flash-Next-exl3", "tier": "model_dir"}
      ],
      "context_length": 524288,
      "engine": "crucible-strix-halo",
      "id": "crucible-strix-halo/flash-next-exl3-4.05bpw",
      "launch": {"extra_args": ["--flash-attn"]},
      "memory": {"estimated_ram_gib": 108.0, "min_host_ram_gib": 128},
      "name": "Qwen3.8-Flash-Next EXL3 4.05bpw (crucible-strix-halo)",
      "revision": "4.05bpw_h6_ng6",
      "schema": "strixd.recipe.v1"
    }
  ],
  "schema": "strixd.catalog.v2",
  "tunes": [
    {
      "context_length": 524288,
      "id": "crucible-strix-halo-flash-next-exl3-4.05bpw",
      "launch": {"extra_args": ["--flash-attn"], "sentinel": false},
      "name": "Qwen3.8-Flash-Next EXL3 4.05bpw (crucible-strix-halo)",
      "schema": "strixd.tune.v1"
    }
  ]
}"#;

    /// Fixture modeled on the slim-break sibling
    /// `dist/catalog-v2.json`: slim `strixd.recipe.v2` Recipe plus
    /// its `strixd.tune.v1` Tune.
    const CATALOG_V2_SLIM_JSON: &str = r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "revision": "4.05bpw_h6_ng6", "source": "hf://turboderp/Qwen3.8-Flash-Next-exl3", "tier": "model_dir"}
      ],
      "engine": "crucible-strix-halo",
      "id": "crucible-strix-halo/flash-next-exl3-4.05bpw",
      "memory": {"estimated_ram_gib": 108.0, "min_host_ram_gib": 128},
      "name": "Qwen3.8-Flash-Next EXL3 4.05bpw (crucible-strix-halo)",
      "revision": "4.05bpw_h6_ng6",
      "schema": "strixd.recipe.v2"
    }
  ],
  "schema": "strixd.catalog.v2",
  "tunes": [
    {
      "context_length": 524288,
      "id": "crucible-strix-halo-flash-next-exl3-4.05bpw",
      "launch": {"extra_args": ["--flash-attn"], "sentinel": false},
      "name": "Qwen3.8-Flash-Next EXL3 4.05bpw (crucible-strix-halo)",
      "schema": "strixd.tune.v1"
    }
  ]
}"#;

    fn assignment_for(recipe_id: &str, tune_ref: Option<&str>) -> Assignment {
        Assignment {
            name: "chat".to_string(),
            recipe_id: recipe_id.to_string(),
            tune_ref: tune_ref.map(ToString::to_string),
            execution_mode: None,
            pinned: false,
            priority: None,
            overrides: TuneOverrides::default(),
            max_inflight: None,
        }
    }

    #[test]
    fn catalog_kits_parse_validate_and_round_trip() {
        const KITS_JSON: &str = r#""kits": [{"min_ram_gb": 128, "recipes": ["crucible-strix-halo/flash-next-exl3-4.05bpw"], "eligible": ["crucible-strix-halo/flash-next-exl3-4.05bpw"]}], "#;
        // S-60: kits are additive — absent parses as empty;
        // present validates membership/floors and round-trips.
        let bare = RecipeCatalog::from_json(CATALOG_V2_SLIM_JSON).expect("pre-kits catalog parses");
        assert_eq!(bare.kits.len(), 0);

        let with_kits =
            CATALOG_V2_SLIM_JSON.replacen("\"tunes\": [", &format!("{KITS_JSON}\"tunes\": ["), 1);
        let catalog = RecipeCatalog::from_json(&with_kits).expect("kits catalog parses");
        assert_eq!(catalog.kits.len(), 1);
        assert_eq!(catalog.kits[0].min_ram_gb, 128);
        assert_eq!(
            catalog.kits[0].recipes,
            vec!["crucible-strix-halo/flash-next-exl3-4.05bpw"]
        );
        let serialized = serde_json::to_string(&catalog).expect("catalog serializes");
        assert!(serialized.contains("\"kits\""), "{serialized}");

        // Unknown member id refused; over-floor member refused.
        let unknown = with_kits.replacen(
            "\"recipes\": [\"crucible-strix-halo/flash-next-exl3-4.05bpw\"]",
            "\"recipes\": [\"crucible-strix-halo/nope\"]",
            1,
        );
        let err = RecipeCatalog::from_json(&unknown).expect_err("unknown kit id must fail");
        assert!(err.to_string().contains("unknown recipe id"), "{err}");

        let over_floor = with_kits.replacen("\"min_ram_gb\": 128", "\"min_ram_gb\": 64", 1);
        let err = RecipeCatalog::from_json(&over_floor).expect_err("over-floor kit must fail");
        assert!(err.to_string().contains("requires 128 GiB"), "{err}");
    }

    #[test]
    fn catalog_parses_fixture_and_loads_from_file_and_dir() {
        let catalog = RecipeCatalog::from_json(CATALOG_V2_SLIM_JSON).expect("valid catalog");
        assert_eq!(catalog.schema, CATALOG_V2_SCHEMA);
        assert_eq!(catalog.recipes.len(), 1);
        let recipe = &catalog.recipes[0];
        assert_eq!(recipe.id, "crucible-strix-halo/flash-next-exl3-4.05bpw");
        assert_eq!(recipe.engine, Engine::CrucibleStrixHalo);
        assert_eq!(recipe.revision.as_deref(), Some("4.05bpw_h6_ng6"));
        assert_eq!(recipe.memory.min_host_ram_gib, 128);
        assert_eq!(catalog.tunes.len(), 1);
        assert_eq!(
            catalog
                .tune_by_id("crucible-strix-halo-flash-next-exl3-4.05bpw")
                .map(|tune| tune.context_length),
            Some(524_288)
        );

        let dir = unique_temp_dir("catalog");
        let file = dir.join("catalog-v2.json");
        fs::write(&file, CATALOG_V2_SLIM_JSON).expect("write catalog");
        // Both the file path and its containing directory load.
        assert_eq!(
            RecipeCatalog::load_from_path(&file).expect("load by file"),
            catalog
        );
        assert_eq!(
            RecipeCatalog::load_from_path(&dir).expect("load by dir"),
            catalog
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_rejects_v1_catalog_and_legacy_recipe_naming_migration() {
        // S-26 slim break (ADR-0005 Q7 step 4): retired v1 catalog
        // and legacy v1 recipes are rejected naming the migration.
        let err = RecipeCatalog::from_json(CATALOG_V1_JSON).expect_err("v1 catalog retired");
        let message = err.to_string();
        assert!(
            message.contains("strixd.catalog.v1") && message.contains("strixd.catalog.v2"),
            "v1 catalog error names migration: {message}"
        );
        let err = RecipeCatalog::from_json(CATALOG_V2_LEGACY_RECIPE_JSON)
            .expect_err("legacy v1 recipe retired");
        let message = err.to_string();
        assert!(
            message.contains("strixd.recipe.v1")
                && message.contains("strixd.recipe.v2")
                && message.contains("strixd.tune.v1"),
            "legacy recipe error names migration: {message}"
        );
        let unknown = CATALOG_V2_SLIM_JSON.replace("strixd.catalog.v2", "strixd.catalog.v9");
        assert!(RecipeCatalog::from_json(&unknown).is_err());
        let unknown_recipe = CATALOG_V2_SLIM_JSON.replace("strixd.recipe.v2", "strixd.recipe.v9");
        assert!(RecipeCatalog::from_json(&unknown_recipe).is_err());
    }

    #[test]
    fn catalog_rejects_wrong_schema_duplicates_and_bad_recipe() {
        let one = RecipeCatalog::from_json(CATALOG_V2_SLIM_JSON).expect("valid catalog");
        let duplicated = RecipeCatalog {
            schema: CATALOG_V2_SCHEMA.to_string(),
            recipes: vec![one.recipes[0].clone(), one.recipes[0].clone()],
            tunes: one.tunes.clone(),
            kits: Vec::new(),
        };
        assert!(duplicated.validate().is_err(), "duplicate ids must fail");

        let bad_recipe = CATALOG_V2_SLIM_JSON.replace("108.0", "0");
        assert!(RecipeCatalog::from_json(&bad_recipe).is_err());
        let empty = r#"{"recipes": [], "schema": "strixd.catalog.v2", "tunes": [{"schema":"strixd.tune.v1","id":"t","name":"T","context_length":1}]}"#;
        assert!(RecipeCatalog::from_json(empty).is_err());
        let no_tunes = CATALOG_V2_SLIM_JSON.replace(
            "\"tunes\": [\n    {\n      \"context_length\": 524288,\n      \"id\": \"crucible-strix-halo-flash-next-exl3-4.05bpw\",\n      \"launch\": {\"extra_args\": [\"--flash-attn\"], \"sentinel\": false},\n      \"name\": \"Qwen3.8-Flash-Next EXL3 4.05bpw (crucible-strix-halo)\",\n      \"schema\": \"strixd.tune.v1\"\n    }\n  ]",
            "\"tunes\": []",
        );
        assert!(
            RecipeCatalog::from_json(&no_tunes).is_err(),
            "v2 without tunes must fail"
        );
    }

    #[test]
    fn catalog_load_missing_path_and_config_catalog_validation() {
        let dir = unique_temp_dir("catalog-missing");
        let missing = dir.join("no-such-catalog.json");
        let err = RecipeCatalog::load_from_path(&missing).expect_err("missing catalog");
        assert!(
            matches!(err, CoreError::CatalogIo { .. }),
            "missing catalog must be an IO error, got: {err}"
        );
        assert!(matches!(
            RecipeCatalog::load_from_path(Path::new("")),
            Err(CoreError::InvalidPath(_))
        ));
        let _ = fs::remove_dir_all(&dir);

        // Config-level: empty or `..` catalog paths never validate.
        for bad in ["", "../catalog.json", "a/../../catalog.json"] {
            let raw = format!("catalog_path = \"{bad}\"\n");
            assert!(
                StrixdConfig::from_toml(&raw).is_err(),
                "catalog_path {bad:?} must be rejected"
            );
        }
        let ok = StrixdConfig::from_toml("catalog_path = \"catalogs/dist/catalog.json\"\n")
            .expect("relative catalog path");
        assert_eq!(
            ok.catalog_path,
            Some(PathBuf::from("catalogs/dist/catalog.json"))
        );
    }

    fn sample_tune() -> Tune {
        Tune::from_toml(
            r#"
schema = "strixd.tune.v1"
id = "gufo-qwen3.8-27b"
name = "Qwen3.8-27B UD-Q4_K_XL (gufo)"
context_length = 262144

[launch]
extra_args = ["--flash-attn"]
sentinel = false
"#,
        )
        .expect("valid tune")
    }

    #[test]
    fn tune_validate_table() {
        let tune = sample_tune();
        assert_eq!(tune.engine, None);
        assert!(!tune.vision && !tune.speculation && !tune.enable_thinking);
        assert_eq!(tune.launch.extra_args, ["--flash-attn"]);
        assert!(!tune.launch.sentinel);

        let mut bad = tune.clone();
        bad.schema = "strixd.tune.v2".to_string();
        assert!(bad.validate().is_err(), "wrong schema must fail");
        for id in [
            "",
            "Gufo-x",
            ".leading-dot",
            "-leading-dash",
            "has/slash",
            "has space",
        ] {
            let mut bad = tune.clone();
            bad.id = id.to_string();
            assert!(bad.validate().is_err(), "id {id:?} must fail");
        }
        assert!(tune.validate().is_ok(), "base tune stays valid");
        let mut bad = tune.clone();
        bad.name = String::new();
        assert!(bad.validate().is_err(), "empty name must fail");
        // Mirror schema `minLength 1` + sibling validator exactly:
        // a whitespace-only name/arg passes (only empty rejects).
        let mut spaced = tune.clone();
        spaced.name = " ".to_string();
        spaced.launch.extra_args = vec![" ".to_string()];
        assert!(spaced.validate().is_ok(), "whitespace-only mirrors sibling");
        let mut bad = tune.clone();
        bad.context_length = 0;
        assert!(bad.validate().is_err(), "context_length 0 must fail");
        let mut bad = tune.clone();
        bad.launch.extra_args = vec![String::new()];
        assert!(bad.validate().is_err(), "empty extra_arg must fail");
        // Universal managed-flag screen (S-07), incl. `--flag=value`
        // and underscore-folded spellings; tokens after `--` pass.
        for arg in ["--port=8080", "--ctx_size", "-p8080"] {
            let mut bad = tune.clone();
            bad.launch.extra_args = vec![arg.to_string()];
            assert!(bad.validate().is_err(), "managed flag {arg} must fail");
        }
        let mut after_terminator = tune.clone();
        after_terminator.launch.extra_args = vec!["--".to_string(), "--port".to_string()];
        assert!(
            after_terminator.validate().is_ok(),
            "managed spelling after `--` must pass"
        );
        // Runner configuration identity (W4-04/#234): non-empty and
        // whitespace-free when present; any malformed value fails.
        for configuration in ["", " ", "rocm gfx1151", "rocm-gfx1151\nnpu"] {
            let mut bad = tune.clone();
            bad.launch.runner_configuration = Some(configuration.to_string());
            assert!(
                bad.validate().is_err(),
                "runner_configuration {configuration:?} must fail"
            );
        }
        let mut configured = tune.clone();
        configured.launch.runner_configuration = Some("rocm-gfx1151-npu".to_string());
        assert!(configured.validate().is_ok());
        // Unknown fields rejected on both wire formats.
        let unknown_toml = r#"
schema = "strixd.tune.v1"
id = "gufo-qwen3.8-27b"
name = "x"
context_length = 1
bogus = 1
"#;
        assert!(Tune::from_toml(unknown_toml).is_err());
        let unknown_json = r#"{"schema":"strixd.tune.v1","id":"gufo-qwen3.8-27b","name":"x","context_length":1,"bogus":1}"#;
        assert!(serde_json::from_str::<Tune>(unknown_json).is_err());
    }

    #[test]
    fn tune_launch_runner_configuration_json_toml_roundtrip() {
        // W4-04/#234: launch.runner_configuration is additive and
        // validates in both Tune wire formats; unset tunes stay
        // byte-stable (field omitted from serialized JSON).
        let json_raw = r#"{
            "schema": "strixd.tune.v1",
            "id": "gufo-npu",
            "name": "Gufo NPU",
            "engine": "gufo",
            "context_length": 32768,
            "launch": {
                "extra_args": [],
                "sentinel": false,
                "runner_configuration": "rocm-gfx1151-npu"
            }
        }"#;
        let from_json = Tune::from_json(json_raw).expect("json tune parses");
        assert_eq!(
            from_json.launch.runner_configuration.as_deref(),
            Some("rocm-gfx1151-npu")
        );
        let toml_raw = r#"
schema = "strixd.tune.v1"
id = "gufo-npu"
name = "Gufo NPU"
engine = "gufo"
context_length = 32768

[launch]
extra_args = []
sentinel = false
runner_configuration = "rocm-gfx1151-npu"
"#;
        let from_toml = Tune::from_toml(toml_raw).expect("toml tune parses");
        assert_eq!(from_toml, from_json);
        let json = serde_json::to_value(&from_json).expect("tune serializes");
        assert_eq!(json["launch"]["runner_configuration"], "rocm-gfx1151-npu");
        let toml_roundtrip = toml::to_string(&from_json).expect("tune serializes to TOML");
        assert_eq!(
            Tune::from_toml(&toml_roundtrip).expect("reserialized tune parses"),
            from_json
        );
        let reparsed: Tune = serde_json::from_value(json).expect("reserialized tune parses");
        assert_eq!(reparsed, from_json);

        // Existing tunes (unset configuration) unchanged: omitted on
        // the wire and equal to the default launch shape.
        let base = sample_tune();
        assert_eq!(base.launch.runner_configuration, None);
        let base_json = serde_json::to_value(&base).expect("base tune serializes");
        assert!(base_json["launch"].get("runner_configuration").is_none());
        assert_eq!(TuneLaunch::default().runner_configuration, None);
    }

    #[test]
    fn tune_engine_absent_null_some_toml_and_json() {
        // TOML absent engine = null (any Engine); present parses.
        assert_eq!(sample_tune().engine, None);
        let some_toml = r#"
schema = "strixd.tune.v1"
id = "tune.any-1"
name = "x"
engine = "gufo"
context_length = 1
vision = true
"#;
        let tune = Tune::from_toml(some_toml).expect("engine tune parses");
        assert_eq!(tune.engine, Some(Engine::Gufo));
        assert!(tune.vision && !tune.speculation && !tune.enable_thinking);
        assert_eq!(tune.launch, TuneLaunch::default());
        // JSON: explicit null and absent both mean None.
        for raw in [
            r#"{"schema":"strixd.tune.v1","id":"tune.any-1","name":"x","engine":null,"context_length":1}"#,
            r#"{"schema":"strixd.tune.v1","id":"tune.any-1","name":"x","context_length":1}"#,
        ] {
            let tune: Tune = serde_json::from_str(raw).expect("json tune parses");
            tune.validate().expect("json tune validates");
            assert_eq!(tune.engine, None);
        }
        let raw = r#"{"schema":"strixd.tune.v1","id":"tune.any-1","name":"x","engine":"llama-cpp","context_length":1,"speculation":true}"#;
        let tune: Tune = serde_json::from_str(raw).expect("json tune parses");
        assert_eq!(tune.engine, Some(Engine::LlamaCpp));
        assert!(tune.speculation);
    }

    #[test]
    fn effective_tune_slim_recipe_requires_tune_ref() {
        let catalog = RecipeCatalog::from_json(CATALOG_V2_SLIM_JSON).expect("slim catalog");
        let recipe_id = &catalog.recipes[0].id;
        let unbound = assignment_for(recipe_id, None);
        let err = catalog
            .effective_tune_for_assignment(&unbound)
            .expect_err("slim recipe without tune_ref must fail");
        assert!(
            err.to_string().contains("tune_ref") && err.to_string().contains("strixd.tune.v1"),
            "error names the required tune binding: {err}"
        );
        // Bound tune resolves to the catalog tune (source tune).
        let bound_assignment = assignment_for(recipe_id, Some(&catalog.tunes[0].id));
        let bound = catalog
            .effective_tune_for_assignment(&bound_assignment)
            .expect("bound tune");
        assert_eq!(bound.tune, catalog.tunes[0]);
        assert_eq!(bound.sources.context_length, TuneSource::Tune);
        assert_eq!(bound.sources.enable_thinking, TuneSource::Tune);
        assert!(!bound.restart_required);
        // Dangling ref errors defensively.
        let dangling_assignment = assignment_for(recipe_id, Some("missing-tune"));
        assert!(
            catalog
                .effective_tune_for_assignment(&dangling_assignment)
                .is_err()
        );
        // Engine-constrained tune must agree with the recipe.
        let mut constrained = catalog.clone();
        constrained.tunes[0].engine = Some(Engine::LlamaCpp);
        let bound = assignment_for(recipe_id, Some(&constrained.tunes[0].id));
        assert!(
            constrained.effective_tune_for_assignment(&bound).is_err(),
            "engine mismatch must fail resolution"
        );
    }

    #[test]
    fn effective_tune_sparse_overrides_sources_and_restart_marker() {
        let catalog = RecipeCatalog::from_json(CATALOG_V2_SLIM_JSON).expect("slim catalog");
        let recipe_id = catalog.recipes[0].id.clone();
        let tune_id = catalog.tunes[0].id.clone();
        let base_assignment = assignment_for(&recipe_id, Some(&tune_id));
        let base = catalog
            .effective_tune_for_assignment(&base_assignment)
            .expect("base effective tune");
        assert_eq!(base.tune.context_length, 524_288);
        assert_eq!(base.tune.launch.extra_args, ["--flash-attn"]);

        // Thinking-only override: differs only there, recorded
        // without restart (no restart marker; reserved toggle not yet
        // consumed by engines), provenance assignment on that key only.
        let mut thinking = base_assignment.clone();
        thinking.overrides.enable_thinking = Some(true);
        let effective = catalog
            .effective_tune_for_assignment(&thinking)
            .expect("thinking override");
        assert!(effective.tune.enable_thinking);
        assert_eq!(effective.tune.context_length, base.tune.context_length);
        assert_eq!(effective.tune.launch, base.tune.launch);
        assert_eq!(effective.tune.vision, base.tune.vision);
        assert_eq!(effective.tune.speculation, base.tune.speculation);
        assert_eq!(effective.sources.enable_thinking, TuneSource::Assignment);
        assert_eq!(effective.sources.context_length, TuneSource::Tune);
        assert_eq!(effective.sources.extra_args, TuneSource::Tune);
        assert_eq!(effective.sources.sentinel, TuneSource::Tune);
        assert_eq!(effective.sources.vision, TuneSource::Tune);
        assert_eq!(effective.sources.speculation, TuneSource::Tune);
        assert!(!effective.restart_required);
        assert_eq!(effective.restart_required_keys, Vec::<&str>::new());

        // Context override: restart-required marker names the key.
        let mut ctx = base_assignment.clone();
        ctx.overrides.context_length = Some(131_072);
        let effective = catalog
            .effective_tune_for_assignment(&ctx)
            .expect("ctx override");
        assert_eq!(effective.tune.context_length, 131_072);
        assert_eq!(effective.tune.launch, base.tune.launch);
        assert_eq!(effective.sources.context_length, TuneSource::Assignment);
        assert!(effective.restart_required);
        assert_eq!(effective.restart_required_keys, vec!["context_length"]);

        // extra_args override replaces the whole vector (never a
        // token merge), sentinel stays from the tune.
        let mut args = base_assignment.clone();
        args.overrides.launch = Some(TuneLaunchOverrides {
            extra_args: Some(vec!["--flash-attn-2".to_string()]),
            sentinel: None,
        });
        let effective = catalog
            .effective_tune_for_assignment(&args)
            .expect("extra_args override");
        assert_eq!(effective.tune.launch.extra_args, ["--flash-attn-2"]);
        assert!(!effective.tune.launch.sentinel);
        assert_eq!(effective.sources.extra_args, TuneSource::Assignment);
        assert_eq!(effective.sources.sentinel, TuneSource::Tune);
        assert_eq!(effective.restart_required_keys, vec!["extra_args"]);

        // Overrides equal to the bound Tune's values keep their
        // assignment provenance but do not mark a restart (nothing
        // changed for the running Slot).
        let mut same = base_assignment.clone();
        same.overrides.context_length = Some(base.tune.context_length);
        same.overrides.launch = Some(TuneLaunchOverrides {
            extra_args: Some(base.tune.launch.extra_args.clone()),
            sentinel: Some(base.tune.launch.sentinel),
        });
        same.overrides.vision = Some(base.tune.vision);
        same.overrides.speculation = Some(base.tune.speculation);
        let effective = catalog
            .effective_tune_for_assignment(&same)
            .expect("equal overrides");
        assert_eq!(effective.sources.context_length, TuneSource::Assignment);
        assert_eq!(effective.sources.extra_args, TuneSource::Assignment);
        assert_eq!(effective.sources.sentinel, TuneSource::Assignment);
        assert_eq!(effective.sources.vision, TuneSource::Assignment);
        assert_eq!(effective.sources.speculation, TuneSource::Assignment);
        assert!(!effective.restart_required);
        assert_eq!(effective.restart_required_keys, Vec::<&str>::new());

        // Serialized read contract is flat Tune fields + sources +
        // restart marker (recompute the changed extra_args case).
        let effective = catalog
            .effective_tune_for_assignment(&args)
            .expect("extra_args override again");
        let json = serde_json::to_value(&effective).expect("effective tune serializes");
        assert_eq!(json["context_length"], 524_288);
        assert_eq!(json["sources"]["extra_args"], "assignment");
        assert_eq!(json["sources"]["sentinel"], "tune");
        assert_eq!(json["restart_required"], true);
        assert_eq!(
            json["restart_required_keys"],
            serde_json::json!(["extra_args"])
        );
    }

    #[test]
    fn tune_overrides_closed_set_and_validation() {
        // Unknown override keys are refused naming the Tune owner.
        for raw in [
            r#"{"bogus":1}"#,
            r#"{"id":"x"}"#,
            r#"{"schema":"strixd.tune.v1"}"#,
            r#"{"engine":"gufo"}"#,
            r#"{"name":"x"}"#,
        ] {
            let err = TuneOverrides::from_json(raw).expect_err("unknown override key must fail");
            assert!(
                err.to_string().contains("strixd.tune.v1"),
                "unknown key must name the Tune owner: {err}"
            );
        }
        let ok = TuneOverrides::from_json(
            r#"{"context_length":4096,"launch":{"extra_args":["--flash-attn"],"sentinel":true},"vision":false,"speculation":true,"enable_thinking":true}"#,
        )
        .expect("closed set parses");
        assert_eq!(ok.context_length, Some(4096));
        assert_eq!(
            ok.launch
                .as_ref()
                .and_then(|launch| launch.extra_args.as_deref()),
            Some(&["--flash-attn".to_string()][..])
        );
        assert_eq!(
            ok.launch.as_ref().and_then(|launch| launch.sentinel),
            Some(true)
        );
        assert_eq!(ok.speculation, Some(true));
        assert_eq!(ok.enable_thinking, Some(true));
        assert!(!ok.is_empty());
        assert!(TuneOverrides::default().is_empty());

        // Value validation: zero context and managed flags rejected.
        assert!(TuneOverrides::from_json(r#"{"context_length":0}"#).is_err());
        assert!(
            TuneOverrides::from_json(r#"{"launch":{"extra_args":["--port=9999"]}}"#).is_err(),
            "override extra_args keep the S-07 screen"
        );
        assert!(
            TuneOverrides::from_json(r#"{"launch":{"extra_args":[""]}}"#).is_err(),
            "empty extra_arg rejected"
        );

        // Assignment wire shape omits empty overrides and round-trips
        // a sparse override object.
        let empty = assignment_for("libosmos/muse-glimmer-1.5", Some("gufo-default-chat"));
        let json = serde_json::to_value(&empty).expect("assignment serializes");
        assert!(json.get("overrides").is_none(), "empty overrides omitted");
        let mut sparse = empty.clone();
        sparse.overrides.context_length = Some(4096);
        let wire = serde_json::to_string(&sparse).expect("serialize sparse");
        assert!(
            wire.contains("\"overrides\":{\"context_length\":4096}"),
            "got {wire}"
        );
        let parsed: Assignment = serde_json::from_str(&wire).expect("parse sparse");
        assert_eq!(parsed, sparse);
        // Assignment::validate checks override values too.
        let mut bad = sparse.clone();
        bad.overrides.launch = Some(TuneLaunchOverrides {
            extra_args: Some(vec!["--port=9999".to_string()]),
            sentinel: None,
        });
        assert!(bad.validate().is_err());
    }

    #[test]
    fn tune_requires_restart_from_only_ignores_thinking_toggle() {
        let base = sample_tune();
        assert!(!base.requires_restart_from(&base));
        let mut thinking = base.clone();
        thinking.enable_thinking = true;
        assert!(
            !base.requires_restart_from(&thinking),
            "thinking-only change needs no restart (recorded, reserved)"
        );
        let mut ctx = base.clone();
        ctx.context_length += 1;
        assert!(base.requires_restart_from(&ctx));
        let mut args = base.clone();
        args.launch.extra_args.push("--dflash2".to_string());
        assert!(base.requires_restart_from(&args));
        let mut sentinel = base.clone();
        sentinel.launch.sentinel = true;
        assert!(base.requires_restart_from(&sentinel));
        let mut vision = base.clone();
        vision.vision = true;
        assert!(base.requires_restart_from(&vision));
        let mut speculation = base.clone();
        speculation.speculation = true;
        assert!(base.requires_restart_from(&speculation));
        let mut engine = base.clone();
        engine.engine = Some(Engine::Gufo);
        assert!(base.requires_restart_from(&engine));
    }

    #[test]
    fn catalog_dir_prefers_v2_and_rejects_retired_v1_fallback() {
        let dir = unique_temp_dir("catalog-v2-precedence");
        let fallback_file = dir.join("catalog.json");
        let v2_file = dir.join("catalog-v2.json");
        fs::write(&fallback_file, CATALOG_V1_JSON).expect("write v1 catalog");
        fs::write(&v2_file, CATALOG_V2_SLIM_JSON).expect("write v2 catalog");
        // Both present: the directory load upgrades to v2; explicit
        // file paths are honored as-is (the v1 file is rejected).
        let by_dir = RecipeCatalog::load_from_path(&dir).expect("load by dir");
        assert_eq!(by_dir.schema, CATALOG_V2_SCHEMA);
        assert_eq!(by_dir.tunes.len(), 1);
        let err = RecipeCatalog::load_from_path(&fallback_file)
            .expect_err("explicit v1 catalog file must be rejected");
        assert!(
            err.to_string().contains("strixd.catalog.v2"),
            "v1 rejection names the migration: {err}"
        );
        assert_eq!(
            RecipeCatalog::load_from_path(&v2_file)
                .expect("load v2 file")
                .schema,
            CATALOG_V2_SCHEMA
        );
        // Only catalog.json remaining: the directory falls back to
        // it, but a retired v1 document still fails naming migration.
        fs::remove_file(&v2_file).expect("remove v2 catalog");
        let err =
            RecipeCatalog::load_from_path(&dir).expect_err("retired v1 fallback must be rejected");
        assert!(
            err.to_string().contains("strixd.catalog.v1")
                && err.to_string().contains("strixd.catalog.v2"),
            "fallback v1 rejection names migration: {err}"
        );
        // A slim catalog placed at catalog.json loads via fallback.
        fs::write(&fallback_file, CATALOG_V2_SLIM_JSON).expect("write slim fallback");
        let fallback = RecipeCatalog::load_from_path(&dir).expect("load by dir");
        assert_eq!(fallback.schema, CATALOG_V2_SCHEMA);
        // Present-but-not-a-file v2 (a directory squatting the
        // name) must error, never silently downgrade.
        fs::create_dir(&v2_file).expect("mkdir v2 impostor");
        let err = RecipeCatalog::load_from_path(&dir)
            .expect_err("non-file catalog-v2.json must not fall back");
        assert!(
            err.to_string().contains("catalog-v2.json"),
            "error names the v2 path: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn catalog_dir_v2_symlinks_are_followed_but_dangling_links_do_not_fall_back() {
        use std::os::unix::fs::symlink;
        let dir = unique_temp_dir("catalog-v2-symlink");
        let fallback_file = dir.join("catalog.json");
        let v2_file = dir.join("catalog-v2.json");
        fs::write(&fallback_file, CATALOG_V1_JSON).expect("write v1 catalog");
        // A symlink to a regular file is followed and loads v2.
        let target = dir.join("real-v2.json");
        fs::write(&target, CATALOG_V2_SLIM_JSON).expect("write v2 target");
        symlink(&target, &v2_file).expect("symlink v2");
        let linked = RecipeCatalog::load_from_path(&dir).expect("followed symlink loads v2");
        assert_eq!(linked.schema, CATALOG_V2_SCHEMA);
        // A dangling symlink is a present entry: it must error,
        // never silently downgrade to the v1 fallback.
        fs::remove_file(&target).expect("remove target");
        let err = RecipeCatalog::load_from_path(&dir)
            .expect_err("dangling catalog-v2.json symlink must not fall back");
        assert!(
            err.to_string().contains("catalog-v2.json"),
            "error names the v2 path: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_models_normalize_primary_and_dedupe() {
        let entries = |raw: &[(&str, bool)]| -> Vec<StartupModel> {
            raw.iter()
                .map(|(model, primary)| StartupModel {
                    model: (*model).to_string(),
                    primary: *primary,
                })
                .collect()
        };
        assert_eq!(normalize_startup_models(&[]), Vec::new());
        assert_eq!(
            normalize_startup_models(&entries(&[(" b ", false), ("a", false), ("b", false)])),
            entries(&[("b", true), ("a", false)])
        );
        assert_eq!(
            normalize_startup_models(&entries(&[("a", false), (" b ", true), ("c", true),])),
            entries(&[("a", false), ("b", true), ("c", false)])
        );
        assert_eq!(
            normalize_startup_models(&entries(&[("", true), ("only", false)])),
            entries(&[("only", true)])
        );
    }

    #[test]
    fn config_validates_startup_models_shape() {
        let mut config = StrixdConfig {
            startup_models: vec![
                StartupModel {
                    model: "fast-chat".to_string(),
                    primary: true,
                },
                StartupModel {
                    model: "embed".to_string(),
                    primary: false,
                },
            ],
            ..StrixdConfig::default()
        };
        config.validate().expect("valid startup models");
        let parsed =
            StrixdConfig::from_toml("[[startup_models]]\nmodel = \"fast-chat\"\nprimary = true\n")
                .expect("toml startup models parse");
        assert_eq!(parsed.startup_models.len(), 1);
        assert!(parsed.startup_models[0].primary);

        config.startup_models.push(StartupModel {
            model: "fast-chat".to_string(),
            primary: false,
        });
        let err = config.validate().expect_err("duplicate rejected");
        assert!(err.to_string().contains("duplicate"), "{err}");

        let mut two_primary = StrixdConfig {
            startup_models: vec![
                StartupModel {
                    model: "a".to_string(),
                    primary: true,
                },
                StartupModel {
                    model: "b".to_string(),
                    primary: true,
                },
            ],
            ..StrixdConfig::default()
        };
        let err = two_primary.validate().expect_err("two primaries rejected");
        assert!(err.to_string().contains("at most one"), "{err}");

        two_primary.startup_models = vec![StartupModel {
            model: "has space".to_string(),
            primary: false,
        }];
        let err = two_primary.validate().expect_err("bad name rejected");
        assert!(err.to_string().contains("startup_models"), "{err}");
    }

    #[test]
    fn slot_state_as_str_matches_persisted_names() {
        assert_eq!(SlotState::Pending.as_str(), "pending");
        assert_eq!(SlotState::Starting.as_str(), "starting");
        assert_eq!(SlotState::Warming.as_str(), "warming");
        assert_eq!(SlotState::Running.as_str(), "running");
        assert_eq!(SlotState::Stopping.as_str(), "stopping");
        assert_eq!(SlotState::Stopped.as_str(), "stopped");
        assert_eq!(SlotState::Failed.as_str(), "failed");
    }

    #[test]
    fn host_guard_config_defaults_and_overrides_parse() {
        let default = StrixdConfig::default();
        assert_eq!(default.host_guard.reserve_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(default.host_guard.buddy_margin_bytes, 512 * 1024 * 1024);

        let raw = format!(
            "{VALID_CONFIG_TOML}\n[host_guard]\nreserve_bytes = 2147483648\nbuddy_margin_bytes = 134217728\n"
        );
        let cfg = StrixdConfig::from_toml(&raw).expect("host_guard config parses");
        assert_eq!(cfg.host_guard.reserve_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(cfg.host_guard.buddy_margin_bytes, 128 * 1024 * 1024);

        let partial = format!("{VALID_CONFIG_TOML}\n[host_guard]\nreserve_bytes = 6442450944\n");
        let cfg = StrixdConfig::from_toml(&partial).expect("partial host_guard parses");
        assert_eq!(cfg.host_guard.reserve_bytes, 6 * 1024 * 1024 * 1024);
        assert_eq!(cfg.host_guard.buddy_margin_bytes, 512 * 1024 * 1024);

        let patch = serde_json::json!({
            "host_guard": { "reserve_bytes": 3_221_225_472_u64 }
        });
        let changeset =
            config_store::compute_changeset(&cfg, &patch).expect("host_guard settings patch");
        assert_eq!(changeset.merged().host_guard.reserve_bytes, 3_221_225_472);
        assert!(changeset.requires_restart());
    }

    #[test]
    fn runner_supports_prompt_cache_parses_validates_and_round_trips() {
        let raw = runners_json_with_first_supports(
            r#"{"draft_kinds": [], "prompt_cache": {"modes": ["ram", "disk"], "identity_scoped": true, "capabilities": {"continuation": true, "persistent_encoding": true, "shared_restore": false}}}"#,
        );
        let manifest = RunnerManifest::from_json(&raw).expect("prompt_cache parses");
        let supports = manifest.runners[0]
            .supports
            .as_ref()
            .expect("supports present");
        let cache = supports
            .prompt_cache
            .as_ref()
            .expect("prompt_cache present");
        assert!(cache.supports_mode(cache_contracts::CacheMode::Ram));
        assert!(cache.supports_mode(cache_contracts::CacheMode::Disk));
        assert!(cache.identity_scoped);
        assert!(cache.capabilities.continuation);
        assert!(cache.capabilities.persistent_encoding);
        let serialized = serde_json::to_string(&manifest).expect("manifest serializes");
        assert!(serialized.contains(r#""prompt_cache""#), "{serialized}");
        let reparsed = RunnerManifest::from_json(&serialized).expect("round-trip");
        assert_eq!(reparsed, manifest);

        // Invalid claims fail with the contextual path.
        let unscoped = runners_json_with_first_supports(
            r#"{"draft_kinds": [], "prompt_cache": {"modes": ["disk"], "identity_scoped": false}}"#,
        );
        let err = RunnerManifest::from_json(&unscoped).expect_err("disk needs identity scope");
        assert!(
            err.to_string()
                .contains("supports.prompt_cache.identity_scoped"),
            "unexpected error: {err}"
        );

        let no_modes =
            runners_json_with_first_supports(r#"{"draft_kinds": [], "prompt_cache": {}}"#);
        let err = RunnerManifest::from_json(&no_modes).expect_err("modes required");
        assert!(
            err.to_string().contains("supports.prompt_cache.modes"),
            "unexpected error: {err}"
        );
    }
}
