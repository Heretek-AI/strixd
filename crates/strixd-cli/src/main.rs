use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use strixd_core::{Recipe, RecipeCatalog, Route, StrixdConfig, TierStore, TuneResolver};
use strixd_gateway::{GatewayState, SchedulerBackend};
use strixd_runtime::TierStoreManager;
use strixd_store::Store;
use strixd_sysfs::{DoctorReport, SetupCommand, SetupPlan};
use tokio::io::AsyncWriteExt;
use tokio::process::Command as TokioCommand;
use tracing::{info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "strixd",
    version,
    about = "AMD Strix Halo AI inference control plane"
)]
struct Cli {
    /// Gateway base URL for the client subcommands (`models`,
    /// `runners`, `slots`, `routes`, `bench`).
    #[arg(long, global = true, default_value = "http://127.0.0.1:8080")]
    api_url: String,
    /// Bearer token for the gateway API (default: first `admin:`
    /// entry of `STRIXD_API_KEYS`, else its first entry).
    #[arg(long, global = true)]
    token: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the strixd HTTP gateway and embedded `WebUI`.
    Serve {
        /// Bind address. When omitted, the `bind_addr` from the
        /// config file wins (default `127.0.0.1:8080`); an
        /// explicit `--bind` always wins over the config file.
        #[arg(long)]
        bind: Option<String>,
        /// Maximum queued admission waiters per Slot (MB-05;
        /// default 16, 0 disables the global cap).
        #[arg(long, default_value_t = 16)]
        max_pending: usize,
        /// Maximum queued admission waiters per client (defaults
        /// to `--max-pending`, matching `MBufo` serve defaults).
        #[arg(long)]
        max_pending_per_client: Option<usize>,
        /// Per-request deadline in ms from dispatch start
        /// (`408 deadline_exceeded`; 0 disables).
        #[arg(long, default_value_t = 0)]
        request_timeout_ms: u64,
        /// No-progress stall watchdog window in ms (0 disables;
        /// otherwise >= 60000 to match `MBufo`'s minimum).
        #[arg(long, default_value_t = 0)]
        stall_timeout_ms: u64,
        /// SSE heartbeat `: ping` interval in ms (0 disables;
        /// default 15000).
        #[arg(long, default_value_t = 15_000)]
        sse_heartbeat_ms: u64,
        /// Deferred stream-header delay in ms (0 disables; default
        /// 5000).
        #[arg(long, default_value_t = 5000)]
        stream_headers_timeout_ms: u64,
        /// Per-response streamed output byte ceiling (0 disables;
        /// default 1 MiB).
        #[arg(long, default_value_t = 1_048_576)]
        stream_max_output_bytes: u64,
    },
    /// Inspect Strix Halo host readiness (`TTM`, `ROCm`, GPU groups, `NVMe`).
    #[command(alias = "diagnose")]
    Doctor {
        /// Print the report as pretty JSON.
        #[arg(long)]
        json: bool,
        /// Also write `strixd.install-report.v1` next to the
        /// store database (postinstall failure evidence, S-46).
        #[arg(long = "write-report")]
        write_report: bool,
        /// Converge ownership/permissions drift on managed system
        /// paths (S-68). Requires root; read-only without this flag.
        #[arg(long)]
        fix: bool,
        /// Print a canonical machine fingerprint (`strixd.machine-fingerprint.v1`)
        /// and exit without checking host readiness.
        #[arg(long)]
        fingerprint: bool,
        /// Validate a previously written `strixd.install-report.v1`
        /// JSON artifact, then exit non-zero when tampered or malformed.
        #[arg(long = "validate-report", visible_alias = "validate-artifact")]
        validate_report: Option<PathBuf>,
    },
    /// Authenticate a signed channel manifest (`stable.json` /
    /// `nightly.json`) against its cosign bundle BEFORE parsing it,
    /// then validate its fields (read-only; S-16).
    VerifyChannel {
        /// Path to the channel manifest JSON to authenticate.
        #[arg(long)]
        manifest: PathBuf,
        /// Path to the cosign bundle (default: `<manifest>.bundle`).
        #[arg(long)]
        bundle: Option<PathBuf>,
        /// Expected keyless certificate identity (default: the
        /// single pinned strixd release identity). WARNING: overriding
        /// this — or `--issuer` — weakens the production pin; only for
        /// local/test proofs against non-production bundles.
        #[arg(long, default_value = CHANNEL_SIGNER_IDENTITY)]
        identity: String,
        /// Expected OIDC issuer (default: GitHub Actions). WARNING:
        /// overriding weakens the production pin (see `--identity`).
        #[arg(long, default_value = CHANNEL_SIGNER_ISSUER)]
        issuer: String,
        /// cosign binary to invoke (default: `$STRIXD_COSIGN_BIN`,
        /// else `cosign` from `PATH`).
        #[arg(long)]
        cosign_bin: Option<String>,
        /// Print the verification summary as pretty JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the exact host setup commands (dry-run unless `--apply` runs them).
    Setup {
        /// Execute the printed commands after showing them.
        #[arg(long)]
        apply: bool,
    },
    /// List models (`GET /v1/models`) from a running gateway.
    Models,
    /// List `Runner`s from the registry (`GET /api/v1/runners`).
    Runners {
        /// Filter to a `Channel` (`nightly` or `verified`).
        #[arg(long)]
        channel: Option<String>,
        /// Filter to one `Engine` (kebab-case, e.g. `llama-cpp`).
        #[arg(long)]
        engine: Option<String>,
    },
    /// Manage live `Slot`s on a running gateway.
    Slots {
        #[command(subcommand)]
        command: SlotsCommand,
    },
    /// Manage gateway `Route`s on a running gateway.
    Routes {
        #[command(subcommand)]
        command: RoutesCommand,
    },
    /// Benchmark a `Route`: time a streaming chat completion
    /// (time-to-first-token + total), print the measurements, and
    /// post a benchmark record to `/api/v1/benchmarks`.
    Bench {
        /// Route alias to benchmark.
        alias: String,
        /// Prompt sent to the route.
        #[arg(long)]
        prompt: Option<String>,
        /// `Engine` label stored on the benchmark record.
        #[arg(long)]
        engine: Option<String>,
        /// Maximum completion tokens to request.
        #[arg(long = "max-tokens", default_value_t = 64)]
        max_tokens: u32,
        /// Repetitions to run; medians are posted (S-37).
        #[arg(long, default_value_t = 1)]
        reps: u32,
    },
    /// Inspect and edit `Tune`s on a running gateway (ADR-0007).
    Tunes {
        #[command(subcommand)]
        command: TunesCommand,
    },
    /// Summarize recorded usage (`GET /api/v1/usage`, W2-05).
    Usage {
        /// Filter to one route alias.
        #[arg(long)]
        route: Option<String>,
        /// Filter to one assignment name.
        #[arg(long)]
        assignment: Option<String>,
        /// Filter to one outcome (`ok`|`error`|`cancelled`).
        #[arg(long)]
        outcome: Option<String>,
        /// Time bucket (`hour`|`day`); omit for a single rollup.
        #[arg(long)]
        bucket: Option<String>,
        /// Print the rollup as pretty JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SlotsCommand {
    /// List live `Slot`s.
    List,
    /// Unload (stop and remove) a live `Slot`.
    Unload {
        /// Slot id.
        id: String,
    },
    /// Pin a live `Slot` (eviction-protected) or unpin it.
    Pin {
        /// Slot id.
        id: String,
        /// Pin the slot (the default when neither flag is given).
        #[arg(long)]
        pinned: bool,
        /// Unpin the slot instead of pinning it.
        #[arg(long)]
        unpinned: bool,
    },
}

#[derive(Debug, Subcommand)]
enum RoutesCommand {
    /// List gateway `Route`s.
    List,
    /// Create a runtime `Route` (persisted in the gateway store;
    /// survives a `serve` restart).
    Create {
        /// Stable API model alias.
        #[arg(long)]
        alias: String,
        /// Recipe id the alias maps to (repeatable; ordered failover
        /// chain, primary first).
        #[arg(long = "recipe", required = true)]
        recipes: Vec<String>,
        /// Tune id bound to the implicit Assignment (S-26/S-27);
        /// omitted defaults to the recipe's derived tune when present.
        #[arg(long = "tune-ref")]
        tune_ref: Option<String>,
    },
    /// Update a runtime `Route`'s recipe chain or Assignment binding
    /// (`PUT /api/v1/routes/{alias}`).
    Update {
        /// Stable API model alias to update.
        #[arg(long)]
        alias: String,
        /// Replacement ordered recipe chain (repeatable). Mutually
        /// exclusive with --assignment-name.
        #[arg(long = "recipe")]
        recipes: Vec<String>,
        /// Bind the Route to an existing Assignment instead of recipes.
        #[arg(long = "assignment-name")]
        assignment_name: Option<String>,
        /// Tune id bound to the implicit primary Assignment when
        /// updating with --recipe.
        #[arg(long = "tune-ref")]
        tune_ref: Option<String>,
    },
    /// Delete a runtime `Route` (and clean up its owned Assignments).
    Delete {
        /// Stable API model alias to delete.
        #[arg(long)]
        alias: String,
    },
}

#[derive(Debug, Subcommand)]
enum TunesCommand {
    /// List catalog `Tune`s with their edit state.
    List,
    /// Show one `Tune` snapshot as JSON.
    Show {
        /// Tune id.
        id: String,
    },
    /// Edit a built-in `Tune` in place (ADR-0007): applies the
    /// given field changes to the tune's active values and PUTs
    /// the full document. At least one change flag is required.
    Edit {
        /// Tune id.
        id: String,
        /// New context length (must be > 0).
        #[arg(long = "context-length")]
        context_length: Option<u64>,
        /// Launch flags (repeatable; replaces `extra_args` wholesale).
        /// Values starting with `-` are accepted (engine flags).
        #[arg(long = "extra-arg", allow_hyphen_values = true)]
        extra_args: Vec<String>,
        /// Clear all launch flags.
        #[arg(long = "clear-extra-args")]
        clear_extra_args: bool,
        /// Readiness sentinel probe on/off.
        #[arg(long)]
        sentinel: Option<bool>,
        /// Vision toggle on/off.
        #[arg(long)]
        vision: Option<bool>,
        /// Speculation toggle on/off.
        #[arg(long)]
        speculation: Option<bool>,
        /// Enable-thinking toggle on/off.
        #[arg(long = "enable-thinking")]
        enable_thinking: Option<bool>,
    },
    /// Restore a `Tune` to its shipped values (removes the edit).
    Restore {
        /// Tune id.
        id: String,
    },
}

/// First entry of a systemd directory environment variable
/// (`$STATE_DIRECTORY` / `$CONFIGURATION_DIRECTORY`), which may
/// carry a colon-separated list when several directories are
/// configured. Empty entries never count.
fn first_path_entry(value: Option<&OsString>) -> Option<PathBuf> {
    value.and_then(|raw| std::env::split_paths(raw).find(|entry| !entry.as_os_str().is_empty()))
}

/// Config file path under the service model (S-17): the
/// systemd-provided `$CONFIGURATION_DIRECTORY` (the `/etc/strixd`
/// directory itself) wins, then `$XDG_CONFIG_HOME/strixd`, then
/// `$HOME/.config/strixd`. `None` when no directory can be
/// determined at all (callers fall back to defaults, as before).
fn config_path_from(
    configuration_directory: Option<&OsString>,
    xdg_config_home: Option<&OsString>,
    home: Option<&OsString>,
) -> Option<PathBuf> {
    if let Some(dir) = first_path_entry(configuration_directory) {
        return Some(dir.join("config.toml"));
    }
    if let Some(dir) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join("strixd").join("config.toml"));
    }
    home.filter(|value| !value.is_empty()).map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("strixd")
            .join("config.toml")
    })
}

/// Load the daemon config. Precedence (S-17): system service
/// `$CONFIGURATION_DIRECTORY/config.toml`, then
/// `$XDG_CONFIG_HOME/strixd/config.toml`, then
/// `~/.config/strixd/config.toml` — so user-mode runs are
/// unchanged. A missing file falls back to defaults silently; an
/// existing but unreadable/invalid file is returned as an error
/// string so doctor can report it (as a `config` check) instead
/// of silently losing the configured `nvme_tier_dir`.
/// The resolved config file path (same precedence as
/// [`load_config`]); `serve` also hands it to the gateway so
/// `PUT /api/v1/config` writes the very file that was loaded
/// (S-28). `None` when no home directory is determinable.
fn config_file_path() -> Option<PathBuf> {
    config_path_from(
        std::env::var_os("CONFIGURATION_DIRECTORY").as_ref(),
        std::env::var_os("XDG_CONFIG_HOME").as_ref(),
        std::env::var_os("HOME").as_ref(),
    )
}

fn load_config() -> Result<StrixdConfig, String> {
    let path = config_file_path();
    let Some(path) = path else {
        return Ok(StrixdConfig::default());
    };
    StrixdConfig::load_or_default(&path).map_err(|error| format!("{}: {error}", path.display()))
}

/// Effective `Tier Store` for `serve` (S-17 system service model,
/// #265 cwd anchoring). An unset `tier_store.model_dir` — still equal
/// to the resolved default or the legacy compiled relative default
/// written by older configs — resolves under `$STATE_DIRECTORY/models`
/// when systemd provides a state directory, otherwise to the
/// absolute XDG/HOME default (never the launch cwd). An explicitly
/// configured different `model_dir` always wins.
fn effective_tier_store(config: &StrixdConfig, state_directory: Option<&OsString>) -> TierStore {
    let mut tier_store = config.tier_store.clone();
    let resolved_default = strixd_core::default_model_dir();
    let legacy_default = Path::new(strixd_core::LEGACY_DEFAULT_MODEL_DIR);
    if tier_store.model_dir == resolved_default || tier_store.model_dir == legacy_default {
        if let Some(state) = first_path_entry(state_directory) {
            tier_store.model_dir = state.join("models");
        } else if tier_store.model_dir == legacy_default {
            tier_store.model_dir = resolved_default;
        }
    }
    tier_store
}

/// Effective `serve` config (S-17): the remapped Tier Store applied
/// to `config`, then re-validated. The remap can collide the two
/// tier roots (omitted `model_dir` + `nvme_tier_dir` at
/// `$STATE_DIRECTORY/models`), which the pre-remap validation in
/// `load_or_default` cannot see; both tiers would then share one
/// destination namespace.
fn effective_serve_config(
    mut config: StrixdConfig,
    state_directory: Option<&OsString>,
) -> Result<StrixdConfig, String> {
    config.tier_store = effective_tier_store(&config, state_directory);
    config.validate().map_err(|error| error.to_string())?;
    Ok(config)
}

/// First non-empty comma-separated entry of an env value, preferring
/// an `admin:`-scoped `STRIXD_API_KEYS` entry (`#267`) and stripping
/// the scope prefix from the returned bearer token.
fn first_env_key(value: Option<&str>) -> Option<String> {
    let raw = value?;
    let entries: Vec<&str> = raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    if let Some(admin) = entries.iter().find_map(|entry| {
        entry
            .strip_prefix("admin:")
            .map(str::trim)
            .filter(|key| !key.is_empty())
    }) {
        return Some(admin.to_string());
    }
    entries.first().and_then(|entry| {
        let key = entry.strip_prefix("inference:").unwrap_or(entry).trim();
        (!key.is_empty()).then(|| key.to_string())
    })
}

/// Resolves the bearer token: the `--token` flag wins, otherwise
/// the first `admin:` entry of `STRIXD_API_KEYS` (admin keys work on
/// both management and inference), else its first entry (`#267`).
fn resolve_token_from(flag: Option<&str>, env_value: Option<&str>) -> Option<String> {
    flag.filter(|token| !token.trim().is_empty())
        .map(ToString::to_string)
        .or_else(|| first_env_key(env_value))
}

fn resolve_token(flag: Option<&str>) -> Option<String> {
    let env_value = std::env::var("STRIXD_API_KEYS").ok();
    resolve_token_from(flag, env_value.as_deref())
}

/// Data directory database path (S-17): the systemd-provided
/// `$STATE_DIRECTORY/strixd.db` (`/var/lib/strixd/strixd.db` under
/// the system service) wins, then
/// `$XDG_DATA_HOME/strixd/strixd.db`, then
/// `~/.local/share/strixd/strixd.db`.
fn data_db_path_from(
    state_directory: Option<&OsString>,
    xdg_data_home: Option<&OsString>,
    home: Option<&OsString>,
) -> Option<PathBuf> {
    strixd_gateway::doctor::data_db_path_from(state_directory, xdg_data_home, home)
}

fn data_db_path() -> Option<PathBuf> {
    data_db_path_from(
        std::env::var_os("STATE_DIRECTORY").as_ref(),
        std::env::var_os("XDG_DATA_HOME").as_ref(),
        std::env::var_os("HOME").as_ref(),
    )
}

/// Minimal gateway HTTP client for the management subcommands.
struct ApiClient {
    base: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl ApiClient {
    fn new(base: &str, token: Option<String>) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token,
            client: reqwest::Client::new(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut request = self.client.request(method, self.url(path));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        request
    }

    async fn request_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut request = self.request(method.clone(), path);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            bail!("{method} {path} failed ({status}): {text}");
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .map_err(|error| anyhow::anyhow!("{method} {path} returned invalid JSON: {error}"))
    }

    async fn get_json(&self, path: &str) -> Result<Value> {
        self.request_json(reqwest::Method::GET, path, None).await
    }

    async fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.request_json(reqwest::Method::POST, path, Some(body))
            .await
    }

    async fn delete_json(&self, path: &str) -> Result<Value> {
        self.request_json(reqwest::Method::DELETE, path, None).await
    }

    async fn put_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.request_json(reqwest::Method::PUT, path, Some(body))
            .await
    }
}

fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Estimated output tokens: total generated characters / 4
/// (ceil). A heuristic only — documented as such wherever the
/// resulting tokens/second figures are printed or stored.
/// Token counts are small (bounded by `max_tokens`); the cast
/// precision lint does not apply at bench scale.
#[allow(clippy::cast_precision_loss)]
fn tokens_as_f64(tokens: usize) -> f64 {
    tokens as f64
}

fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// Concatenates streamed `delta.content` text from an `SSE`
/// chat-completion body (non-`data:` lines and `[DONE]` ignored).
fn extract_sse_content(raw: &str) -> String {
    let mut out = String::new();
    for line in raw.lines() {
        if let Some(content) = sse_line_content_delta(line) {
            out.push_str(&content);
        }
    }
    out
}

/// Content delta carried by one SSE `data:` line, if any. Role-only
/// and heartbeat events yield `None` (no content yet).
fn sse_line_content_delta(line: &str) -> Option<String> {
    let payload = line.strip_prefix("data:")?.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return None;
    }
    let value: Value = serde_json::from_str(payload).ok()?;
    value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("delta"))
        .and_then(|delta| delta.get("content"))
        .and_then(Value::as_str)
        .filter(|content| !content.is_empty())
        .map(str::to_string)
}

#[allow(clippy::cast_precision_loss)] // token counts are small; the cast is for tok/s display math
struct BenchRep {
    ttft_ms: f64,
    total_ms: f64,
    est_tokens: usize,
    decode_tok_s: f64,
}

/// Sorted median of finite samples; `None` for empty input.
fn median(samples: &[f64]) -> Option<f64> {
    let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some(f64::midpoint(sorted[mid - 1], sorted[mid]))
    }
}

/// One streaming bench repetition (S-37): TTFT uses the CLI
/// definition (first complete SSE line carrying content delta);
/// raw bytes accumulate across chunks (multibyte splits safe).
async fn bench_once(
    api: &ApiClient,
    payload: &Value,
    sys_root: &std::path::Path,
) -> Result<(BenchRep, Option<u64>, Option<u64>)> {
    let request = api
        .request(reqwest::Method::POST, "/v1/chat/completions")
        .json(payload);
    let started = Instant::now();
    let mut peak_gtt: Option<u64> = None;
    let mut peak_vram: Option<u64> = None;
    let sample_peaks = |peak_gtt: &mut Option<u64>, peak_vram: &mut Option<u64>| {
        let snap = strixd_sysfs::read_telemetry(sys_root);
        if let Some(v) = snap.gtt_used_bytes {
            *peak_gtt = Some(peak_gtt.map_or(v, |p| p.max(v)));
        }
        if let Some(v) = snap.vram_used_bytes {
            *peak_vram = Some(peak_vram.map_or(v, |p| p.max(v)));
        }
    };
    sample_peaks(&mut peak_gtt, &mut peak_vram);
    let response = request.send().await?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await?;
        bail!("bench chat request failed ({status}): {text}");
    }
    let mut stream = response.bytes_stream();
    let mut raw_bytes: Vec<u8> = Vec::new();
    let mut ttft_ms: Option<f64> = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        raw_bytes.extend_from_slice(&chunk);
        if ttft_ms.is_none() {
            let text_so_far = String::from_utf8_lossy(&raw_bytes);
            if text_so_far
                .lines()
                .any(|line| sse_line_content_delta(line).is_some())
            {
                ttft_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
            }
        }
        sample_peaks(&mut peak_gtt, &mut peak_vram);
    }
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    let ttft_ms = ttft_ms.unwrap_or(total_ms);
    let raw = String::from_utf8_lossy(&raw_bytes).into_owned();
    let output = extract_sse_content(&raw);
    let est_tokens = estimate_tokens(&output);
    let decode_secs = (total_ms - ttft_ms) / 1000.0;
    let decode_tok_s = if decode_secs > 0.0 {
        tokens_as_f64(est_tokens) / decode_secs
    } else {
        0.0
    };
    Ok((
        BenchRep {
            ttft_ms,
            total_ms,
            est_tokens,
            decode_tok_s,
        },
        peak_gtt,
        peak_vram,
    ))
}

#[allow(clippy::too_many_arguments)]
/// Runs `reps` bench repetitions, merging peak samples and
/// stopping at the first failure (S-37).
async fn bench_reps(
    api: &ApiClient,
    alias: &str,
    payload: &Value,
    sys_root: &std::path::Path,
    reps: u32,
) -> (Vec<BenchRep>, Option<u64>, Option<u64>, bool) {
    let mut rep_results = Vec::new();
    let mut peak_gtt: Option<u64> = None;
    let mut peak_vram: Option<u64> = None;
    let mut failed = false;
    for _ in 0..reps {
        match bench_once(api, payload, sys_root).await {
            Ok((rep, gtt, vram)) => {
                println!(
                    "bench {alias}: ttft_ms={:.1} total_ms={:.1} est_tokens={} decode_tok_s={:.2}",
                    rep.ttft_ms, rep.total_ms, rep.est_tokens, rep.decode_tok_s
                );
                peak_gtt = Some(peak_gtt.unwrap_or(0).max(gtt.unwrap_or(0)));
                peak_vram = Some(peak_vram.unwrap_or(0).max(vram.unwrap_or(0)));
                rep_results.push(rep);
            }
            Err(error) => {
                failed = true;
                eprintln!("bench rep failed: {error}");
                break;
            }
        }
    }
    (rep_results, peak_gtt, peak_vram, failed)
}

/// Builds the S-37/S-38 benchmark report + post body from rep
/// medians, peaks, host snapshot, and correctness outcome.
#[allow(clippy::too_many_arguments)]
fn bench_report_body(
    alias: &str,
    engine_label: &str,
    prompt: &str,
    max_tokens: u32,
    outcome: &str,
    ttft_med: f64,
    decode_med: f64,
    est_med: f64,
    rep_results: &[BenchRep],
    peak_gtt: Option<u64>,
    peak_vram: Option<u64>,
    contended: bool,
    correctness: &Value,
) -> (Value, Value) {
    let workload = json!({
        "kind": "chat-stream",
        "prompt_tokens": estimate_tokens(prompt),
        "gen_tokens": est_med,
        "depth": 1,
        "sampler": "default",
        "concurrency": 1,
        "reps": rep_results.len(),
        "rep_ttft_ms": rep_results.iter().map(|r| r.ttft_ms).collect::<Vec<_>>(),
        "rep_decode_tok_s": rep_results.iter().map(|r| r.decode_tok_s).collect::<Vec<_>>(),
        "median_ttft_ms": ttft_med,
        "median_decode_tok_s": decode_med,
    });
    let host_memory = strixd_sysfs::HostMemoryReader::live().read();
    let host = json!({
        "kernel": kernel_release(),
        "rocm_version": "unknown",
        "total_memory_bytes": host_memory.mem_total_bytes,
        "exclusive": !contended,
        "user_count": if contended { 2 } else { 1 },
    });
    let report = json!({
        "alias": alias,
        "outcome": outcome,
        "ttft_ms": ttft_med,
        "depth": 1,
        "est_tokens": est_med,
        "decode_tok_s": decode_med,
        "heuristic": "chars/4",
        "max_tokens": max_tokens,
        "workload": workload,
        "host": host,
    });
    let body = json!({
        "engine": engine_label,
        "route": alias,
        "ttft_ms": ttft_med,
        "decode_tok_s": decode_med,
        "peak_gtt_bytes": peak_gtt,
        "peak_vram_bytes": peak_vram,
        "notes": "bench via strixd CLI (chars/4 token heuristic)",
        "report_json": report.to_string(),
        "outcome": outcome,
        "heuristic": true,
        "workload": workload,
        "host": host,
        "correctness": correctness,
    });
    (report, body)
}

async fn run_bench(
    api: &ApiClient,
    alias: &str,
    prompt: Option<String>,
    engine: Option<String>,
    max_tokens: u32,
    reps: u32,
) -> Result<()> {
    let reps = reps.max(1);
    let prompt = prompt.unwrap_or_else(|| "Hello, bench! Reply briefly.".to_string());
    let payload = json!({
        "model": alias,
        "stream": true,
        "max_tokens": max_tokens,
        "messages": [{ "role": "user", "content": prompt }],
    });
    let sys_root = std::path::Path::new("/sys");
    // S-37: other slots serving suppresses measurement validity.
    let contended = api
        .get_json("/api/v1/slots")
        .await
        .ok()
        .and_then(|slots| slots["slots"].as_array().cloned())
        .is_some_and(|slots| slots.iter().any(|s| s["users"].as_u64().unwrap_or(0) > 0));
    let (rep_results, peak_gtt, peak_vram, failed) =
        bench_reps(api, alias, &payload, sys_root, reps).await;
    let mut outcome = if failed {
        "failed"
    } else if contended {
        "skipped-contended"
    } else {
        "ok"
    };
    if rep_results.is_empty() {
        bail!("bench produced no successful repetitions (outcome={outcome})");
    }
    let ttft_med = median(&rep_results.iter().map(|r| r.ttft_ms).collect::<Vec<_>>())
        .unwrap_or(rep_results[0].ttft_ms);
    let decode_med = median(
        &rep_results
            .iter()
            .map(|r| r.decode_tok_s)
            .collect::<Vec<_>>(),
    )
    .unwrap_or(rep_results[0].decode_tok_s);
    let est_med = median(
        &rep_results
            .iter()
            .map(|r| tokens_as_f64(r.est_tokens))
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|| tokens_as_f64(rep_results[0].est_tokens));
    println!(
        "bench {alias} median over {} rep(s): ttft_ms={ttft_med:.1} decode_tok_s={decode_med:.2} est_tokens~{est_med:.0}",
        rep_results.len()
    );
    println!(
        "token estimate uses the chars/4 heuristic; figures are estimates, not tokenizer counts"
    );
    if contended {
        println!(
            "WARNING: other slots were serving concurrently; outcome recorded as skipped-contended (not gate evidence)"
        );
    }
    // S-38 correctness probe: one short sanity completion with a
    // fixed token budget. Passes iff the engine returns
    // non-empty content within budget. Recorded in the row so
    // the promoter can bind evidence to this run.
    let correctness = match correctness_probe(api, alias).await {
        Ok(passed) => json!({
            "prompt": CORRECTNESS_PROMPT,
            "passed": passed,
            "budget_tokens": CORRECTNESS_BUDGET_TOKENS,
        }),
        Err(error) => {
            if outcome == "ok" {
                outcome = "failed";
            }
            eprintln!("correctness probe failed: {error}");
            json!({
                "prompt": CORRECTNESS_PROMPT,
                "passed": false,
                "budget_tokens": CORRECTNESS_BUDGET_TOKENS,
                "error": error.to_string(),
            })
        }
    };
    if correctness["passed"] != true && outcome == "ok" {
        outcome = "failed";
    }
    let (report, body) = bench_report_body(
        alias,
        &engine.unwrap_or_else(|| "unknown".to_string()),
        &prompt,
        max_tokens,
        outcome,
        ttft_med,
        decode_med,
        est_med,
        &rep_results,
        peak_gtt,
        peak_vram,
        contended,
        &correctness,
    );
    let _ = report;
    let posted = api.post_json("/api/v1/benchmarks", &body).await?;
    if let Some(id) = posted.get("id").and_then(Value::as_str) {
        println!("posted benchmark {id} (outcome={outcome})");
    }
    Ok(())
}

/// Fixed sanity prompt for the S-38 correctness probe.
const CORRECTNESS_PROMPT: &str = "Reply with exactly: ok";
/// Token budget for the correctness probe completion.
const CORRECTNESS_BUDGET_TOKENS: u32 = 8;

/// One short non-streaming sanity completion (S-38): passes iff
/// the engine returns non-empty content for the fixed prompt
/// within the token budget.
async fn correctness_probe(api: &ApiClient, alias: &str) -> Result<bool> {
    let payload = json!({
        "model": alias,
        "stream": false,
        "max_tokens": CORRECTNESS_BUDGET_TOKENS,
        "messages": [{ "role": "user", "content": CORRECTNESS_PROMPT }],
    });
    let response = api
        .request(reqwest::Method::POST, "/v1/chat/completions")
        .json(&payload)
        .send()
        .await?;
    if !response.status().is_success() {
        bail!("correctness probe HTTP {}", response.status());
    }
    let value: Value = response.json().await?;
    let content = value["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("");
    Ok(!content.trim().is_empty())
}

fn kernel_release() -> String {
    match std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        Ok(text) => text.trim().to_string(),
        Err(_) => "unknown".to_string(),
    }
}

/// Human doctor rendering (S-18): the legacy
/// `STATUS name: detail` line first (statuses stay greppable),
/// then the diagnosis fields — frozen id, severity,
/// confidence, evidence lines, and numbered next steps with
/// their display commands.
fn format_doctor_human(report: &DoctorReport) -> String {
    use std::fmt::Write as _;
    let mut out = format!(
        "strixd doctor: ok={} amd_card={}\n",
        report.ok,
        report.amd_card.as_deref().unwrap_or("none")
    );
    for entry in &report.checks {
        // Legacy `STATUS name: detail` line stays intact for
        // consumers matching e.g. `FAIL config:`; the diagnosis
        // fields go on the following line.
        let _ = writeln!(
            out,
            "{} {}: {}",
            entry.status.as_str().to_uppercase(),
            entry.name,
            entry.detail
        );
        let _ = writeln!(
            out,
            "  id={} severity={} confidence={}",
            entry.id,
            entry.severity.as_str(),
            entry.confidence.as_str()
        );
        for line in &entry.evidence {
            let _ = writeln!(out, "  evidence: {line}");
        }
        if !entry.next_steps.is_empty() {
            out.push_str("  next steps:\n");
            for (index, step) in entry.next_steps.iter().enumerate() {
                let _ = writeln!(out, "    {}. {}", index + 1, step.label);
                if let Some(command) = &step.command {
                    let _ = writeln!(out, "       $ {command}");
                }
                if let Some(stdin) = &step.stdin {
                    for line in stdin.lines() {
                        let _ = writeln!(out, "       | {line}");
                    }
                }
            }
        }
    }
    out
}

fn print_doctor_human(report: &DoctorReport) {
    print!("{}", format_doctor_human(report));
}

/// Shell-quotes one argv element for display (same POSIX single-quote
/// rule as the doctor fix-step renderer): bare only for shell-safe
/// characters, single-quoted with embedded quotes escaped otherwise.
fn shell_quote_arg(arg: &str) -> String {
    let bare = !arg.is_empty()
        && arg.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'_' | b'-' | b'.' | b'/' | b':' | b',' | b'=' | b'+' | b'%' | b'@'
                )
        });
    if bare {
        arg.to_owned()
    } else if arg.is_empty() {
        "''".to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn render_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| shell_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_setup_plan(plan: &SetupPlan) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for (index, command) in plan.commands.iter().enumerate() {
        let _ = writeln!(out, "{}. {}", index + 1, command.description);
        let _ = writeln!(out, "   $ {}", render_argv(&command.argv));
        if let Some(stdin) = &command.stdin {
            for line in stdin.lines() {
                let _ = writeln!(out, "   | {line}");
            }
        }
    }
    out
}

fn print_setup_plan(plan: &SetupPlan) {
    print!("{}", format_setup_plan(plan));
}

/// Absolute trusted setup binaries resolved without consulting `PATH`
/// (issue #269). Tests inject alternate absolute paths through the
/// same allowlist mapping.
#[derive(Debug, Clone)]
struct SetupPrograms {
    tee: PathBuf,
    modprobe: PathBuf,
    usermod: PathBuf,
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

impl SetupPrograms {
    fn resolve_candidates(name: &str, candidates: &[&str]) -> Result<PathBuf> {
        for candidate in candidates {
            let path = Path::new(candidate);
            if path.is_absolute() && is_executable_file(path) {
                return Ok(path.to_path_buf());
            }
        }
        bail!(
            "required setup binary {name} not found at trusted absolute paths ({})",
            candidates.join(", ")
        );
    }

    fn system() -> Result<Self> {
        Ok(Self {
            tee: Self::resolve_candidates("tee", &[strixd_sysfs::SETUP_TEE_PROGRAM, "/bin/tee"])?,
            modprobe: Self::resolve_candidates(
                "modprobe",
                &[
                    strixd_sysfs::SETUP_MODPROBE_PROGRAM,
                    "/sbin/modprobe",
                    "/usr/bin/modprobe",
                    "/bin/modprobe",
                ],
            )?,
            usermod: Self::resolve_candidates(
                "usermod",
                &[
                    strixd_sysfs::SETUP_USERMOD_PROGRAM,
                    "/sbin/usermod",
                    "/usr/bin/usermod",
                    "/bin/usermod",
                ],
            )?,
        })
    }

    fn for_program(&self, program: &str) -> Result<&Path> {
        match program {
            "tee" | "/usr/bin/tee" | "/bin/tee" => Ok(&self.tee),
            "modprobe" | "/usr/sbin/modprobe" | "/sbin/modprobe" | "/usr/bin/modprobe"
            | "/bin/modprobe" => Ok(&self.modprobe),
            "usermod" | "/usr/sbin/usermod" | "/sbin/usermod" | "/usr/bin/usermod"
            | "/bin/usermod" => Ok(&self.usermod),
            other => bail!("untrusted setup program (not an absolute trusted binary): {other}"),
        }
    }
}

fn valid_setup_login(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 32
        && (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn passwd_uid_for_name(passwd: &str, name: &str) -> Option<u32> {
    for line in passwd.lines() {
        let mut fields = line.split(':');
        let entry_name = fields.next()?;
        if entry_name != name {
            continue;
        }
        let _password = fields.next()?;
        return fields.next()?.parse::<u32>().ok();
    }
    None
}

fn passwd_name_for_uid(passwd: &str, uid: u32) -> Option<String> {
    for line in passwd.lines() {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        let Some(entry_uid) = fields.next().and_then(|raw| raw.parse::<u32>().ok()) else {
            continue;
        };
        if entry_uid == uid && valid_setup_login(name) {
            return Some(name.to_string());
        }
    }
    None
}

/// Resolves the setup target account without trusting `$USER`: only
/// the real effective uid and (when root) a validated `SUDO_USER`
/// passwd entry are used. `--apply` requires effective uid 0 and a
/// non-root target account; dry-run returns `None` for the `<user>`
/// placeholder when no safe account is resolvable.
fn resolve_setup_username(
    apply: bool,
    effective_uid: Option<u32>,
    sudo_user: Option<&str>,
    passwd: &str,
) -> Result<Option<String>> {
    if apply && effective_uid != Some(0) {
        match effective_uid {
            Some(uid) => {
                bail!("setup --apply requires root (effective uid {uid}); nothing was changed")
            }
            None => bail!(
                "setup --apply requires root (could not determine effective uid); nothing was changed"
            ),
        }
    }
    match effective_uid {
        Some(0) => {
            if let Some(raw) = sudo_user.map(str::trim).filter(|value| !value.is_empty()) {
                if !valid_setup_login(raw) {
                    bail!("invalid SUDO_USER username; refusing to choose a setup target account");
                }
                let Some(uid) = passwd_uid_for_name(passwd, raw) else {
                    bail!("SUDO_USER account {raw} not found in /etc/passwd");
                };
                if uid == 0 || raw == "root" {
                    bail!(
                        "refusing to target root account for setup; run via sudo as the operator account"
                    );
                }
                return Ok(Some(raw.to_string()));
            }
            if apply {
                bail!(
                    "setup --apply cannot determine a non-root target account (SUDO_USER is unset); run via sudo as the operator account"
                );
            }
            Ok(None)
        }
        Some(uid) => Ok(passwd_name_for_uid(passwd, uid).filter(|name| name != "root")),
        None => Ok(None),
    }
}

async fn run_setup_command_with(command: &SetupCommand, programs: &SetupPrograms) -> Result<()> {
    let Some((program, args)) = command.argv.split_first() else {
        bail!("setup command has empty argv");
    };
    let executable = programs.for_program(program)?;
    let rendered = render_argv(&command.argv);
    println!("Running: {rendered}");
    let mut process = TokioCommand::new(executable)
        .args(args)
        .stdin(if command.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .spawn()?;
    if let (Some(stdin), Some(mut handle)) = (&command.stdin, process.stdin.take()) {
        handle.write_all(stdin.as_bytes()).await?;
    }
    let status = process.wait().await?;
    if status.success() {
        println!("ok: {rendered}");
        Ok(())
    } else {
        bail!("command failed with {status}: {rendered}")
    }
}

async fn execute_setup_plan_with(plan: &SetupPlan, programs: &SetupPrograms) -> Result<()> {
    for command in &plan.commands {
        if let Err(error) = run_setup_command_with(command, programs).await {
            eprintln!("failed: {}: {error}", render_argv(&command.argv));
            return Err(error);
        }
    }
    Ok(())
}

async fn execute_setup_plan(plan: &SetupPlan) -> Result<()> {
    let programs = SetupPrograms::system()?;
    execute_setup_plan_with(plan, &programs).await
}

/// Derives the scheduler maps from a loaded catalog: recipes by
/// id, and a model path per recipe resolved from its primary
/// (`weights`, else first) artifact inside the configured
/// `Tier Store`. A recipe whose artifact cannot resolve (e.g.
/// its `NVMe` tier is unconfigured) keeps its catalogue entry
/// but gets no model path — loads for it fail later with a clear
/// backend error instead of aborting boot for every recipe.
fn catalog_maps(
    catalog: &RecipeCatalog,
    tier_store: &TierStore,
) -> (
    HashMap<String, Recipe>,
    HashMap<String, PathBuf>,
    HashMap<String, strixd_runtime::LaunchComponents>,
) {
    use strixd_runtime::{LaunchComponents, ResolvedOverlay};

    let manager = TierStoreManager::new(tier_store.clone());
    let mut recipes = HashMap::new();
    let mut model_paths = HashMap::new();
    let mut components_by_recipe: HashMap<String, LaunchComponents> = HashMap::new();
    for recipe in &catalog.recipes {
        let primary = recipe
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == "weights")
            .or_else(|| recipe.artifacts.first());
        if let Some(artifact) = primary {
            match manager.resolve_recipe_artifact(&recipe.id, artifact) {
                Ok(path) => {
                    model_paths.insert(recipe.id.clone(), path);
                }
                Err(error) => {
                    warn!(
                        recipe_id = %recipe.id,
                        error = %error,
                        "catalog recipe artifact did not resolve in the Tier Store; no model path"
                    );
                }
            }
        }
        let mut components = LaunchComponents::default();
        if let Some(drafter) = &recipe.drafter {
            match manager.resolve_recipe_component_launch(&recipe.id, drafter) {
                Ok(path) => components.drafter_path = Some(path),
                Err(error) => {
                    warn!(
                        recipe_id = %recipe.id,
                        error = %error,
                        "catalog recipe drafter component did not resolve in the Tier Store"
                    );
                }
            }
        }
        if let Some(vision) = &recipe.vision {
            match manager.resolve_recipe_component_launch(&recipe.id, vision) {
                Ok(path) => components.vision_path = Some(path),
                Err(error) => {
                    warn!(
                        recipe_id = %recipe.id,
                        error = %error,
                        "catalog recipe vision component did not resolve in the Tier Store"
                    );
                }
            }
        }
        for overlay in &recipe.overlays {
            match manager.resolve_recipe_component_launch(&recipe.id, overlay) {
                Ok(path) => components.overlays.push(ResolvedOverlay {
                    kind: "overlay".to_string(),
                    path,
                }),
                Err(error) => {
                    warn!(
                        recipe_id = %recipe.id,
                        error = %error,
                        "catalog recipe overlay component did not resolve in the Tier Store"
                    );
                }
            }
        }
        if !components.overlays.is_empty()
            || components.drafter_path.is_some()
            || components.vision_path.is_some()
        {
            components_by_recipe.insert(recipe.id.clone(), components);
        }
        recipes.insert(recipe.id.clone(), recipe.clone());
    }
    (recipes, model_paths, components_by_recipe)
}

/// Builds the scheduler backend from daemon config: the
/// configured `Memory Budget`, `execution_mode`, and default
/// `Channel` are honored (previously `Native` was hardcoded).
/// The live host memory is read once here (S-02) and injected
/// into the scheduler worker: the effective ceiling is capped
/// at the live pool and `min_host_ram_gib` is enforced. Unknown
/// host RAM warns: with a known live pool (finite `cgroup`
/// limit) the ceiling is still capped by it; with no pool at
/// all the configured ceiling stands unchanged.
#[allow(clippy::too_many_arguments)] // boot wiring bundle, mirrors backend constructors
fn build_scheduler_backend(
    config: &StrixdConfig,
    routes: Vec<Route>,
    recipes: HashMap<String, Recipe>,
    model_paths: HashMap<String, PathBuf>,
    assignments: HashMap<String, strixd_core::Assignment>,
    resolver: TuneResolver,
    kits: Vec<strixd_core::CatalogKit>,
    shipped_tunes: Vec<strixd_core::Tune>,
    store: Option<Store>,
) -> SchedulerBackend {
    let host_memory = strixd_sysfs::HostMemoryReader::live().read();
    match (host_memory.live_pool_bytes(), host_memory.host_ram_gib()) {
        (Some(pool_bytes), Some(host_gib)) => {
            info!(
                host_ram_gib = host_gib,
                live_pool_bytes = pool_bytes,
                configured_allocatable_bytes = config.memory_budget.allocatable_bytes(),
                "host memory read for the Memory Budget ceiling (S-02)"
            );
        }
        (Some(pool_bytes), None) => {
            warn!(
                live_pool_bytes = pool_bytes,
                "host RAM unknown (MemTotal missing, unreadable, or below 1 GiB); \
                 Memory Budget ceiling capped by the live pool and \
                 min_host_ram_gib enforcement is skipped"
            );
        }
        (None, _) => {
            warn!(
                "host memory counters unknown (MemTotal/cgroup unreadable); \
                 configured Memory Budget ceiling stands unchanged and \
                 min_host_ram_gib enforcement is skipped"
            );
        }
    }
    let host_guard_probe: strixd_runtime::HostGuardProbe = Arc::new(|| {
        let (gpu_usable_free_bytes, order9_free_bytes) =
            strixd_sysfs::guard::read_host_guard_fields(Path::new("/proc"));
        strixd_core::host_guard::HostGuardSnapshot::new(gpu_usable_free_bytes, order9_free_bytes)
    });
    let backend = SchedulerBackend::with_tune_resolver(
        config.memory_budget,
        Arc::new(|engine| strixd_runtime::adapter_for(engine)),
        routes,
        recipes,
        model_paths,
        config.execution_mode,
        config.container_image.clone(),
        config.default_channel,
        store,
        Some(host_memory),
        strixd_gateway::DEFAULT_WATCHDOG_INTERVAL,
        strixd_core::budget::HEALTH_TIMEOUT,
        strixd_core::budget::HEALTH_INTERVAL,
        assignments,
        resolver,
        std::time::Duration::from_secs(config.idle_ttl_secs),
        std::path::PathBuf::from("/sys"),
        kits,
        shipped_tunes,
        config.host_guard,
        Some(host_guard_probe),
    );
    backend.set_container_images(config.container_images.clone());
    backend
}

/// Installs the boot snapshots on the worker (S-63 quarantine
/// report + W2-08 tune state). Split out of `run_serve` for the
/// line budget.
async fn install_boot_state(
    backend: &Arc<SchedulerBackend>,
    quarantined: Vec<strixd_gateway::QuarantinedAssignment>,
    shipped_tunes: Vec<strixd_core::Tune>,
    tune_load: strixd_gateway::TuneLoadOutcome,
) -> Result<()> {
    backend
        .set_quarantined_assignments(quarantined)
        .await
        .map_err(|error| {
            anyhow::anyhow!("failed to install quarantined assignment report: {error}")
        })?;
    backend
        .set_tune_state(shipped_tunes, tune_load)
        .await
        .map_err(|error| anyhow::anyhow!("failed to install tune state at boot: {error}"))?;
    Ok(())
}

/// Boot tune reconciliation (W2-08): pairs the shipped tunes,
/// then delegates to [`persisted_tunes`]. Split out of
/// `run_serve` for the line budget.
async fn reconcile_boot_tunes(
    store: &Store,
    shipped_tunes: &[strixd_core::Tune],
    resolver: &mut TuneResolver,
) -> strixd_gateway::TuneLoadOutcome {
    let catalog: Vec<(String, strixd_core::Tune)> = shipped_tunes
        .iter()
        .map(|tune| (tune.id.clone(), tune.clone()))
        .collect();
    persisted_tunes(store, &catalog, resolver).await
}

/// Reconciles persisted `Tune` rows against the shipped catalog
/// at boot (W2-07/W2-08, ADR-0007): seeds absent tunes, refreshes
/// unedited rows, applies stamped edits, and quarantines
/// corrupt/stamp-less rows with reasons (S-63 discipline). A
/// store read failure yields an empty outcome with a warning.
async fn persisted_tunes(
    store: &Store,
    catalog: &[(String, strixd_core::Tune)],
    resolver: &mut TuneResolver,
) -> strixd_gateway::TuneLoadOutcome {
    let records = match store.list_tunes().await {
        Ok(records) => records,
        Err(error) => {
            warn!(error = %error, "failed to load persisted tunes at boot; starting with shipped values only");
            return strixd_gateway::TuneLoadOutcome::default();
        }
    };
    let outcome =
        strixd_gateway::load_tunes_from_store(records, catalog, resolver, Some(store)).await;
    for id in &outcome.edited {
        info!(tune = %id, "applied persisted tune edit at boot (ADR-0007)");
    }
    for id in &outcome.default_updated {
        warn!(tune = %id, "shipped tune default changed since the edit was stamped; edit still wins (ADR-0007)");
    }
    for entry in &outcome.quarantined {
        warn!(
            tune = %entry.id,
            reason = %strixd_core::redaction::redact_log_line(&entry.reason),
            "quarantining invalid persisted tune edit at boot (ADR-0007)"
        );
    }
    for id in &outcome.orphaned {
        warn!(tune = %id, "persisted tune edit has no shipped catalog entry; kept dormant (ADR-0007)");
    }
    outcome
}

/// Loads persisted `Assignment`s for boot (S-25/S-26/S-63): valid
/// entries stay active (unbound rows migrate to derived tunes),
/// invalid operator-edited entries are quarantined with a reason
/// so the rest keep serving. A store read failure yields none with
/// a warning (routes naming them then fail resolution with a typed
/// backend error, never silently).
async fn persisted_assignments(
    store: &Store,
    recipes: &HashMap<String, Recipe>,
    resolver: &TuneResolver,
) -> strixd_gateway::AssignmentLoadOutcome {
    let records = match store.list_assignments().await {
        Ok(records) => records,
        Err(error) => {
            warn!(error = %error, "failed to load persisted assignments at boot; starting with none");
            return strixd_gateway::AssignmentLoadOutcome::default();
        }
    };
    let outcome =
        strixd_gateway::load_assignments_from_store(records, recipes, resolver, Some(store)).await;
    if outcome.bound > 0 {
        info!(
            bound = outcome.bound,
            "bound unbound assignments to derived catalog tunes (S-26)"
        );
    }
    for entry in &outcome.quarantined {
        warn!(
            assignment = %entry.name,
            reason = %strixd_core::redaction::redact_log_line(&entry.reason),
            "quarantining invalid persisted assignment at boot (S-63)"
        );
    }
    if !outcome.quarantined.is_empty() {
        warn!(
            count = outcome.quarantined.len(),
            "invalid persisted assignments quarantined at boot; remaining assignments still served"
        );
    }
    outcome
}

/// Loads persisted `Route`s for boot (post-backfill shape, S-25).
/// Rows still carrying NULL `assignment_name` (skipped by the
/// backfill as broken legacy rows) are skipped with a warning;
/// unreadable/invalid rows likewise never brick boot, and a store
/// read failure yields no routes.
async fn persisted_routes(store: &Store) -> Vec<Route> {
    let records = match store.list_routes().await {
        Ok(records) => records,
        Err(error) => {
            warn!(error = %error, "failed to load persisted routes at boot; starting with none");
            return Vec::new();
        }
    };
    let mut routes = Vec::new();
    for record in records {
        let parsed = match &record.assignment_name {
            Some(assignment_name) => match record
                .fallback_assignment_names_json
                .as_deref()
                .map(serde_json::from_str::<Vec<String>>)
                .transpose()
            {
                Ok(fallback_assignment_names) => {
                    let route = Route {
                        alias: record.alias.clone(),
                        assignment_name: assignment_name.clone(),
                        fallback_assignment_names: fallback_assignment_names.unwrap_or_default(),
                        owns_assignments: record.owns_assignments,
                        legacy_recipe_ids_json: record.legacy_recipe_ids_json.clone(),
                    };
                    route
                        .validate()
                        .map(|()| route)
                        .map_err(|error| error.to_string())
                }
                Err(error) => Err(format!("invalid fallback_assignment_names_json: {error}")),
            },
            None => {
                Err("legacy route row was not backfilled (assignment_name is NULL)".to_string())
            }
        };
        match parsed {
            Ok(route) => routes.push(route),
            Err(error) => {
                warn!(
                    alias = %record.alias,
                    error = %error,
                    "skipping invalid persisted route at boot"
                );
            }
        }
    }
    routes
}

/// Boot reconciliation (S-01, #239): persisted `Slot` rows left in a
/// live state by a previous daemon process become
/// `Failed{daemon_restart}` with pins preserved. Each pre-reconcile
/// PID is verified via `/proc` (marker or engine/runtime cmdline)
/// and only verified orphaned Engine processes are signalled; DB
/// `pid` values are cleared. Failures warn and never block boot.
async fn reconcile_stale_slots_at_boot(store: &Store) {
    match store.reconcile_stale_slots().await {
        Ok(rows) if !rows.is_empty() => {
            let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
            let cleanup = strixd_runtime::reconcile_orphan_slot_pids(&rows).await;
            warn!(
                count = rows.len(),
                slot_ids = ?ids,
                killed_pids = ?cleanup.killed,
                skipped_pids = ?cleanup.skipped,
                "reconciled stale slots from a previous daemon run to failed \
                 (daemon_restart); verified orphans killed, pins preserved, \
                 nothing respawned or adopted"
            );
        }
        Ok(_) => {}
        Err(error) => {
            warn!(error = %error, "boot slot reconciliation failed; continuing to serve");
        }
    }
}

/// Audit retention age bound env knob (S-12; days).
const AUDIT_RETENTION_DAYS_ENV: &str = "STRIXD_AUDIT_RETENTION_DAYS";

/// Audit retention size bound env knob (S-12; rows).
const AUDIT_MAX_ROWS_ENV: &str = "STRIXD_AUDIT_MAX_ROWS";

/// Usage-ledger retention age bound env knob (W2-04; days).
const USAGE_RETENTION_DAYS_ENV: &str = "STRIXD_USAGE_RETENTION_DAYS";

/// Usage-ledger retention size bound env knob (W2-04; rows).
const USAGE_MAX_ROWS_ENV: &str = "STRIXD_USAGE_MAX_ROWS";

/// Parses one positive audit-retention value. Retention is not
/// security-critical (unlike the fail-loud `Origin` allowlist), so
/// an absent/invalid/non-positive value falls back to `default`
/// instead of refusing to serve.
fn parse_retention_value(raw: Option<&str>, default: i64) -> i64 {
    match raw {
        Some(text) => match text.trim().parse::<i64>() {
            Ok(value) if value > 0 => value,
            _ => {
                warn!(
                    value = %text,
                    default,
                    "ignoring invalid audit retention setting; using default"
                );
                default
            }
        },
        None => default,
    }
}

/// Effective (`retention_days`, `max_rows`) for the boot audit
/// prune, from the environment over the store defaults
/// ([`strixd_store::DEFAULT_AUDIT_RETENTION_DAYS`] /
/// [`strixd_store::DEFAULT_AUDIT_MAX_ROWS`]).
fn audit_retention_from_env() -> (i64, i64) {
    let days = parse_retention_value(
        std::env::var(AUDIT_RETENTION_DAYS_ENV).ok().as_deref(),
        strixd_store::DEFAULT_AUDIT_RETENTION_DAYS,
    );
    let max_rows = parse_retention_value(
        std::env::var(AUDIT_MAX_ROWS_ENV).ok().as_deref(),
        strixd_store::DEFAULT_AUDIT_MAX_ROWS,
    );
    (days, max_rows)
}

/// Effective (`retention_days`, `max_rows`) for the boot
/// usage-ledger prune (W2-04), from the environment over the
/// store defaults ([`strixd_store::DEFAULT_USAGE_RETENTION_DAYS`]
/// / [`strixd_store::DEFAULT_USAGE_MAX_ROWS`]).
fn usage_retention_from_env() -> (i64, i64) {
    let days = parse_retention_value(
        std::env::var(USAGE_RETENTION_DAYS_ENV).ok().as_deref(),
        strixd_store::DEFAULT_USAGE_RETENTION_DAYS,
    );
    let max_rows = parse_retention_value(
        std::env::var(USAGE_MAX_ROWS_ENV).ok().as_deref(),
        strixd_store::DEFAULT_USAGE_MAX_ROWS,
    );
    (days, max_rows)
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Boot retention prune for the audit table (S-12): rows older
/// than the retention age and any excess over the row cap are
/// deleted once at startup (the gateway never prunes mid-flight).
/// Failures warn and never block boot, like slot reconciliation.
async fn prune_audit_at_boot(store: &Store) {
    let (retention_days, max_rows) = audit_retention_from_env();
    let cutoff_ms = now_unix_ms().saturating_sub(retention_days.saturating_mul(86_400_000));
    match store.prune_audit(cutoff_ms, max_rows).await {
        Ok(0) => {}
        Ok(pruned) => {
            info!(
                pruned,
                retention_days, max_rows, "pruned audit rows at boot (S-12 retention)"
            );
        }
        Err(error) => {
            warn!(error = %error, "audit retention prune failed at boot; continuing to serve");
        }
    }
}

/// Boot retention prune for the usage ledger (W2-04): same
/// contract as the audit prune above.
async fn prune_usage_at_boot(store: &Store) {
    let (retention_days, max_rows) = usage_retention_from_env();
    let cutoff_ms = now_unix_ms().saturating_sub(retention_days.saturating_mul(86_400_000));
    match store.prune_usage_events(cutoff_ms, max_rows).await {
        Ok(0) => {}
        Ok(pruned) => {
            info!(
                pruned,
                retention_days, max_rows, "pruned usage rows at boot (W2-04 retention)"
            );
        }
        Err(error) => {
            warn!(error = %error, "usage retention prune failed at boot; continuing to serve");
        }
    }
}

/// Resolves the effective serve bind (S-28 review): an explicit
/// `--bind` flag wins; otherwise the config file's `bind_addr`
/// (itself defaulting to `127.0.0.1:8080`) is the bind that
/// actually takes effect — previously the clap default silently
/// overrode the config value on every run.
fn resolve_serve_bind<'a>(cli_bind: Option<&'a str>, config_bind_addr: &'a str) -> &'a str {
    cli_bind.unwrap_or(config_bind_addr)
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        strixd_core::fs_perms::create_dir_all_with_mode(
            parent,
            strixd_core::fs_perms::STATE_DIR_MODE,
        )
        .map_err(|error| {
            anyhow::anyhow!("failed to create data dir {}: {error}", parent.display())
        })?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ServeOptions {
    bind: Option<String>,
    max_pending: usize,
    max_pending_per_client: Option<usize>,
    request_timeout_ms: u64,
    stall_timeout_ms: u64,
    sse_heartbeat_ms: u64,
    stream_headers_timeout_ms: u64,
    stream_max_output_bytes: u64,
}

/// Resolves `--stall-timeout-ms` to the gateway watchdog duration:
/// 0 disables; non-zero values below 60000 are rejected (`MBufo`
/// minimum) to avoid false-positive stalls during long prefill.
fn resolve_stall_timeout_ms(stall_timeout_ms: u64) -> Result<std::time::Duration> {
    if stall_timeout_ms == 0 {
        return Ok(std::time::Duration::ZERO);
    }
    if stall_timeout_ms < 60_000 {
        bail!("--stall-timeout-ms must be 0 (disabled) or at least 60000 ms");
    }
    Ok(std::time::Duration::from_millis(stall_timeout_ms))
}

#[allow(clippy::too_many_lines)] // boot wiring sequence (catalog, components, store, gateway)
async fn run_serve(options: ServeOptions) -> Result<()> {
    let bind = options.bind.as_deref();
    let stall_timeout = resolve_stall_timeout_ms(options.stall_timeout_ms)?;
    let admission_policy = strixd_gateway::AdmissionPolicy {
        max_pending: options.max_pending,
        max_pending_per_client: options
            .max_pending_per_client
            .unwrap_or(options.max_pending),
    };
    // S-01 wiring: config file (Memory Budget, Tier Store,
    // execution_mode/default_channel, catalog_path), the SQLite
    // store under the data dir, boot reconciliation of stale
    // persisted Slots, catalog recipes + derived model paths,
    // persisted Routes, and a scheduler-backed gateway honoring
    // the configured execution mode. Auth from the env bootstrap
    // (`STRIXD_API_KEYS`, including `admin:` entries / `STRIXD_UI_TOKEN` /
    // `STRIXD_ALLOWED_ORIGINS`).
    let loaded_config = load_config()
        .map_err(|detail| anyhow::anyhow!("invalid config (refusing to serve): {detail}"))?;
    // S-17 system service model: an unset Tier Store model_dir
    // resolves under $STATE_DIRECTORY (/var/lib/strixd/models);
    // explicit config and user-mode runs are unchanged. The
    // remapped config is re-validated before anything is built
    // from it: the remap can collide the tier roots (see
    // `effective_serve_config`).
    let state_directory = std::env::var_os("STATE_DIRECTORY");
    // The gateway's changeset base stays the config as loaded
    // from disk (S-28); the validated effective config (S-17
    // Tier Store remap, re-validated) rides along separately.
    let gateway_base_config = loaded_config.clone();
    let file_config = effective_serve_config(loaded_config, state_directory.as_ref())
        .map_err(|detail| anyhow::anyhow!("invalid config (refusing to serve): {detail}"))?;
    let effective_bind = resolve_serve_bind(bind, &file_config.bind_addr);
    let bind_addr: std::net::SocketAddr = effective_bind
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid bind address {effective_bind}: {error}"))?;
    let db_path = data_db_path().ok_or_else(|| {
        anyhow::anyhow!(
            "cannot determine data directory: set STATE_DIRECTORY (system service), XDG_DATA_HOME or HOME"
        )
    })?;
    ensure_parent_dir(&db_path)?;
    let store = Store::connect(&db_path).await.map_err(|error| {
        anyhow::anyhow!("failed to open store at {}: {error}", db_path.display())
    })?;
    reconcile_stale_slots_at_boot(&store).await;
    prune_audit_at_boot(&store).await;
    prune_usage_at_boot(&store).await;
    // S-25 boot backfill: legacy route rows become Assignments
    // before routes load. A failure refuses to serve (anyhow) —
    // a half-migrated route set must not serve silently.
    strixd_gateway::backfill_assignments(&store)
        .await
        .map_err(|error| {
            anyhow::anyhow!("assignment backfill failed (refusing to serve): {error}")
        })?;
    // Issue #281 boot migration: legacy recipe_ids tails become
    // executable ordered failover chains before routes load.
    strixd_gateway::backfill_route_chains(&store)
        .await
        .map_err(|error| {
            anyhow::anyhow!("route chain backfill failed (refusing to serve): {error}")
        })?;
    // A configured catalog path must load: silently serving an
    // empty catalog would hide an operator misconfiguration.
    let catalog = match &file_config.catalog_path {
        Some(path) => Some(RecipeCatalog::load_from_path(path).map_err(|error| {
            anyhow::anyhow!("failed to load catalog at {}: {error}", path.display())
        })?),
        None => None,
    };
    let (recipes, model_paths, component_paths) = catalog.as_ref().map_or_else(
        || (HashMap::new(), HashMap::new(), HashMap::new()),
        |catalog| {
            info!(count = catalog.recipes.len(), "loaded recipe catalog");
            catalog_maps(catalog, &file_config.tier_store)
        },
    );
    let routes = persisted_routes(&store).await;
    let mut resolver = catalog
        .as_ref()
        .map_or_else(TuneResolver::default, RecipeCatalog::tune_resolver);
    // W2-07/W2-08 (ADR-0007): seed + reconcile persisted tune
    // edits before assignments resolve through the resolver.
    let shipped_tunes: Vec<strixd_core::Tune> =
        catalog.as_ref().map_or_else(Vec::new, |c| c.tunes.clone());
    let tune_load = reconcile_boot_tunes(&store, &shipped_tunes, &mut resolver).await;
    // S-26/S-63: bind unbound valid assignments to derived tunes,
    // quarantine invalid operator-edited entries with reasons.
    let assignment_load = persisted_assignments(&store, &recipes, &resolver).await;
    let gateway_model_paths = model_paths.clone();
    let backend = Arc::new(build_scheduler_backend(
        &file_config,
        routes.clone(),
        recipes,
        model_paths,
        assignment_load.assignments,
        resolver,
        catalog.as_ref().map_or_else(Vec::new, |c| c.kits.clone()),
        shipped_tunes.clone(),
        Some(store.clone()),
    ));
    if !component_paths.is_empty() {
        backend
            .set_component_paths(component_paths)
            .await
            .map_err(|error| {
                anyhow::anyhow!("failed to install catalog component paths: {error}")
            })?;
    }
    install_boot_state(
        &backend,
        assignment_load.quarantined,
        shipped_tunes,
        tune_load,
    )
    .await?;
    // Fail loud on an invalid STRIXD_ALLOWED_ORIGINS entry
    // (S-09): a skipped typo would silently punch a hole in
    // the Origin defence.
    let env_config = strixd_gateway::env_gateway_config(bind_addr)
        .map_err(|error| anyhow::anyhow!("gateway config: {error}"))?;
    let runners_url = std::env::var("STRIXD_RUNNERS_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    let state = GatewayState::with_store(
        routes,
        env_config.api_keys,
        env_config.ui_token,
        bind_addr,
        backend,
        Some(store),
    )
    .map_err(|error| anyhow::anyhow!("gateway config: {error}"))?
    .with_config(gateway_base_config)
    .with_effective_tier_store(file_config.tier_store.clone())
    .with_config_path(config_file_path())
    .with_runners_url(runners_url)
    .with_origin_policy(env_config.allowed_origins)
    .with_stream_idle_timeout(std::time::Duration::from_secs(
        file_config.stream_idle_timeout_secs,
    ))
    .with_stream_total_timeout(std::time::Duration::from_secs(
        file_config.stream_total_timeout_secs,
    ))
    .with_admission_policy(admission_policy)
    .with_admission_request_timeout(std::time::Duration::from_millis(options.request_timeout_ms))
    .with_stall_timeout(stall_timeout)
    .with_sse_heartbeat_interval(std::time::Duration::from_millis(options.sse_heartbeat_ms))
    .with_stream_headers_timeout(std::time::Duration::from_millis(
        options.stream_headers_timeout_ms,
    ))
    .with_stream_max_output_bytes(options.stream_max_output_bytes)
    .with_model_paths(gateway_model_paths);
    info!(bind = %bind_addr, store = %db_path.display(), "starting strixd gateway");
    strixd_gateway::serve(state).await?;
    Ok(())
}

/// Pinned cosign keyless identity for strixd channel manifests
/// (S-16, issue #41): the single program identity, confirmed
/// 2026-12-21. Bundles only (`sign-blob --bundle`); no legacy
/// `.sig`/`.crt`. The same constants are pinned in
/// `scripts/release-manifest.py` and `release.yml`. This is the
/// Fulcio certificate URI SAN (cosign `--certificate-identity`
/// matches the SAN), not the OIDC `repo:...` subject claim.
pub(crate) const CHANNEL_SIGNER_IDENTITY: &str =
    "https://github.com/Heretek-AI/strixd/.github/workflows/release.yml@refs/heads/main";

/// Pinned OIDC issuer for the keyless certificates above.
pub(crate) const CHANNEL_SIGNER_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// Parsed channel-manifest shape (`packaging/release-manifest.schema.json`).
/// Unknown fields are rejected: the schema sets
/// `additionalProperties: false`, and a verifier must not silently
/// ignore fields a future format may make load-bearing.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelManifest {
    schema_version: u32,
    version: String,
    channel: String,
    url_deb: String,
    url_rpm: String,
    sha256_deb: String,
    sha256_rpm: String,
    signer_identity: String,
    signer_issuer: String,
    min_schema_version: u32,
    upgrade_from: Option<String>,
    published_at: String,
}

/// Default bundle path for `verify-channel`: `<manifest>.bundle`
/// (the name the release workflow uploads beside `stable.json` /
/// `nightly.json`).
fn default_bundle_path(manifest: &Path) -> PathBuf {
    let mut os = manifest.as_os_str().to_owned();
    os.push(".bundle");
    PathBuf::from(os)
}

/// Release-download base every manifest URL must use (the URLs are
/// derived from `version` and compared exactly, so a look-alike
/// host or path can never validate).
const CHANNEL_RELEASE_BASE: &str = "https://github.com/Heretek-AI/strixd/releases/download";

/// Expected `(url_deb, url_rpm)` for a manifest `version` tag,
/// mirroring `release.yml`'s asset naming
/// (`strixd_<version>_amd64.deb`, `strixd_<version>-1.x86_64.rpm`
/// with `version` the tag without its leading `v`).
fn expected_asset_urls(version: &str) -> (String, String) {
    let bare = version.strip_prefix('v').unwrap_or(version);
    (
        format!("{CHANNEL_RELEASE_BASE}/{version}/strixd_{bare}_amd64.deb"),
        format!("{CHANNEL_RELEASE_BASE}/{version}/strixd_{bare}-1.x86_64.rpm"),
    )
}

/// Light tag-shape check for manifest `version` / `upgrade_from`:
/// `vX.Y.Z` or `vX.Y.Z-(alpha|beta|rc).N`, ASCII digits, no leading
/// zeros (mirrors the S-15 grammar in `scripts/release-policy.py`;
/// no regex dependency in this crate).
fn is_release_tag_shape(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('v') else {
        return false;
    };
    let (core, suffix) = match rest.split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (rest, None),
    };
    let numeric = |part: &str| -> bool {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
    };
    let mut components = core.split('.');
    let shaped =
        (0..3).all(|_| components.next().is_some_and(numeric)) && components.next().is_none();
    if !shaped {
        return false;
    }
    match suffix {
        None => true,
        Some(suffix) => {
            let Some((stage, seq)) = suffix.split_once('.') else {
                return false;
            };
            matches!(stage, "alpha" | "beta" | "rc") && numeric(seq)
        }
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validates an AUTHENTICATED manifest (authentication happens in
/// [`run_verify_channel`] before this is ever called): shape,
/// exact asset URLs for `version`, digest formats, pinned signer
/// fields, and the Tier Store schema floor.
fn validate_channel_manifest(
    manifest: &ChannelManifest,
    expected_identity: &str,
    expected_issuer: &str,
) -> Result<()> {
    if manifest.schema_version != 1 {
        bail!(
            "channel manifest schema_version {} is not supported (expected 1)",
            manifest.schema_version
        );
    }
    if !is_release_tag_shape(&manifest.version) {
        bail!(
            "channel manifest version {:?} is not a release tag (vX.Y.Z[-(alpha|beta|rc).N])",
            manifest.version
        );
    }
    if !matches!(manifest.channel.as_str(), "stable" | "nightly") {
        bail!(
            "channel manifest channel {:?} is not stable|nightly",
            manifest.channel
        );
    }
    // Channel/version coherence (post-auth defense-in-depth; the
    // generator never emits incoherent pairs): a stable tag belongs
    // to the stable channel, a preview (suffixed) tag to nightly.
    // In a shape-valid tag a `-` only occurs in the preview suffix,
    // so its absence is exactly the S-15 stable grammar.
    let version_is_stable = !manifest.version.contains('-');
    if version_is_stable != (manifest.channel == "stable") {
        bail!(
            "channel manifest channel {:?} is incoherent with version {:?} (stable tags require channel \"stable\"; preview tags require channel \"nightly\")",
            manifest.channel,
            manifest.version
        );
    }
    let (expected_deb, expected_rpm) = expected_asset_urls(&manifest.version);
    if manifest.url_deb != expected_deb {
        bail!(
            "channel manifest url_deb {:?} does not match expected {expected_deb:?} for version {:?}",
            manifest.url_deb,
            manifest.version
        );
    }
    if manifest.url_rpm != expected_rpm {
        bail!(
            "channel manifest url_rpm {:?} does not match expected {expected_rpm:?} for version {:?}",
            manifest.url_rpm,
            manifest.version
        );
    }
    if !is_sha256_hex(&manifest.sha256_deb) {
        bail!(
            "channel manifest sha256_deb {:?} is not a lowercase sha256 hex digest",
            manifest.sha256_deb
        );
    }
    if !is_sha256_hex(&manifest.sha256_rpm) {
        bail!(
            "channel manifest sha256_rpm {:?} is not a lowercase sha256 hex digest",
            manifest.sha256_rpm
        );
    }
    if manifest.signer_identity != expected_identity {
        bail!(
            "channel manifest signer_identity {:?} != expected {expected_identity:?}",
            manifest.signer_identity
        );
    }
    if manifest.signer_issuer != expected_issuer {
        bail!(
            "channel manifest signer_issuer {:?} != expected {expected_issuer:?}",
            manifest.signer_issuer
        );
    }
    if manifest.min_schema_version == 0 {
        bail!("channel manifest min_schema_version 0 is invalid (schema minimum 1)");
    }
    let current_schema = strixd_store::schema_version();
    if manifest.min_schema_version > current_schema {
        bail!(
            "channel manifest min_schema_version {} exceeds this host's Tier Store schema_version {current_schema}; refusing",
            manifest.min_schema_version
        );
    }
    if let Some(upgrade_from) = &manifest.upgrade_from {
        if !is_release_tag_shape(upgrade_from) {
            bail!("channel manifest upgrade_from {upgrade_from:?} is not a release tag");
        }
        if upgrade_from == &manifest.version {
            bail!("channel manifest upgrade_from must not be the version itself");
        }
    }
    if manifest.published_at.is_empty() {
        bail!("channel manifest published_at is empty");
    }
    Ok(())
}

/// RAII cleanup for the private snapshot directory below: removed
/// on every exit path (success, bail, and panic unwind alike).
struct SnapshotDir {
    path: PathBuf,
}

impl Drop for SnapshotDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Writes *bytes* to a fresh private snapshot file (dir `0700`,
/// file `0600` on Unix) in the system temp dir and returns its
/// cleanup guard plus path. Cosign authenticates this snapshot;
/// the caller parses the identical in-memory *bytes* only after
/// verification succeeds, so a replacement of the original
/// manifest between verify and parse (TOCTOU) — or a non-UTF8
/// original filename — cannot change what gets authenticated
/// versus what gets parsed.
fn write_manifest_snapshot(bytes: &[u8]) -> std::io::Result<(SnapshotDir, PathBuf)> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let attempt = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "strixd-channel-verify-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
        let guard = SnapshotDir { path: dir };
        let snapshot_path = guard.path.join("manifest.json");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write_result = (|| -> std::io::Result<()> {
            let mut file = options.open(&snapshot_path)?;
            file.write_all(bytes)
        })();
        return match write_result {
            Ok(()) => Ok((guard, snapshot_path)),
            Err(error) => Err(error),
        };
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique snapshot directory",
    ))
}

/// Authenticates then validates a channel manifest (S-16).
///
/// Authenticate-before-parse (Hal0 `updater.py` discipline): the
/// manifest bytes are read ONCE, written to a private snapshot
/// file, and that snapshot is handed to `cosign verify-blob` with
/// the pinned identity/issuer; the identical in-memory bytes are
/// parsed only after verification succeeds. The original path is
/// never re-read after cosign runs, so a swap of the manifest (or
/// a lossy filename conversion) between verify and parse cannot
/// smuggle unauthenticated bytes into the returned summary.
/// Paths are passed to cosign as `Path`/`OsStr` arguments, never
/// through `to_string_lossy()`. cosign is invoked by explicit
/// argv (no shell); a missing binary is a clean error naming the
/// install hint. The snapshot is removed on success and failure.
fn run_verify_channel(
    manifest_path: &Path,
    bundle_path: &Path,
    identity: &str,
    issuer: &str,
    cosign_bin: &str,
) -> Result<Value> {
    if !manifest_path.is_file() {
        bail!("channel manifest not found: {}", manifest_path.display());
    }
    if !bundle_path.is_file() {
        bail!(
            "channel manifest bundle not found: {} (refusing to parse an unauthenticated manifest)",
            bundle_path.display()
        );
    }
    // Read the manifest bytes ONCE, before authentication, and
    // snapshot them privately. Reading is not parsing: nothing is
    // interpreted until cosign succeeds on these exact bytes. The
    // snapshot guard removes the snapshot on every exit path.
    let raw_bytes = std::fs::read(manifest_path).map_err(|error| {
        anyhow::anyhow!(
            "cannot read channel manifest {}: {error}",
            manifest_path.display()
        )
    })?;
    let (_snapshot_guard, snapshot_path) =
        write_manifest_snapshot(&raw_bytes).map_err(|error| {
            anyhow::anyhow!(
                "cannot create private verification snapshot for channel manifest {}: {error}",
                manifest_path.display()
            )
        })?;
    let output = (|| {
        // ETXTBSY (26) is transient: the kernel refuses exec of a
        // file still being written/published (observed as a CI
        // flake exec'ing the just-written test shim). Retry briefly
        // only for that errno; every other error is final.
        for attempt in 0..20 {
            match std::process::Command::new(cosign_bin)
                .arg("verify-blob")
                .arg("--bundle")
                .arg(bundle_path)
                .arg("--certificate-identity")
                .arg(identity)
                .arg("--certificate-oidc-issuer")
                .arg(issuer)
                .arg(snapshot_path.as_path())
                .stdin(Stdio::null())
                .output()
            {
                Ok(output) => return Ok(output),
                Err(error) if error.raw_os_error() == Some(26) && attempt < 19 => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("retry loop always returns")
    })()
    .map_err(|error| {
        anyhow::anyhow!(
            "cosign not found or not executable: {cosign_bin} ({error}); \
                 install cosign 3.x (see packaging/release-manifest.schema.json / \
                 .github/workflows/release.yml pinned install) or pass --cosign-bin"
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let tail: String = stderr
            .chars()
            .rev()
            .take(400)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        bail!(
            "channel manifest authentication failed: cosign verify-blob exited {}: {tail}",
            output.status
        );
    }
    // Authenticated: only now may the snapshot bytes be parsed.
    // These are the exact bytes cosign verified (the original
    // manifest path is never re-read, so a swap between verify
    // and parse cannot affect the returned summary).
    let manifest: ChannelManifest = serde_json::from_slice(&raw_bytes).map_err(|error| {
        anyhow::anyhow!(
            "channel manifest is not valid JSON for the S-16 schema (after authentication): {error}"
        )
    })?;
    validate_channel_manifest(&manifest, identity, issuer)?;
    Ok(json!({
        "ok": true,
        "authenticated": true,
        "version": manifest.version,
        "channel": manifest.channel,
        "url_deb": manifest.url_deb,
        "url_rpm": manifest.url_rpm,
        "sha256_deb": manifest.sha256_deb,
        "sha256_rpm": manifest.sha256_rpm,
        "signer_identity": manifest.signer_identity,
        "signer_issuer": manifest.signer_issuer,
        "min_schema_version": manifest.min_schema_version,
        "upgrade_from": manifest.upgrade_from,
        "published_at": manifest.published_at,
    }))
}

/// `verify-channel` command body: resolves the bundle/cosign
/// defaults, runs the authenticate-then-validate flow, and prints
/// the summary as JSON or one human line.
#[allow(clippy::fn_params_excessive_bools)]
fn run_verify_channel_command(
    manifest: &Path,
    bundle: Option<PathBuf>,
    identity: &str,
    issuer: &str,
    cosign_bin: Option<&str>,
    json: bool,
) -> Result<()> {
    let bundle = bundle.unwrap_or_else(|| default_bundle_path(manifest));
    let env_cosign_bin = std::env::var("STRIXD_COSIGN_BIN").ok();
    let cosign_bin = cosign_bin.or(env_cosign_bin.as_deref()).unwrap_or("cosign");
    let summary = run_verify_channel(manifest, &bundle, identity, issuer, cosign_bin)?;
    if json {
        print_json(&summary)?;
    } else {
        println!(
            "ok: {} ({}) authenticated for identity {}; version {} channel {} min_schema_version {}",
            manifest.display(),
            bundle.display(),
            summary["signer_identity"].as_str().unwrap_or_default(),
            summary["version"].as_str().unwrap_or_default(),
            summary["channel"].as_str().unwrap_or_default(),
            summary["min_schema_version"]
        );
    }
    Ok(())
}

/// `setup` command body: print the plan, optionally execute it.
/// The target account is resolved from the real effective uid and a
/// validated `SUDO_USER` passwd entry BEFORE any host change (never
/// `$USER`); the dry-run keeps the `<user>` placeholder when no safe
/// account is resolvable, and `--apply` never runs tee/modprobe ahead
/// of a doomed usermod.
async fn run_setup(apply: bool) -> Result<()> {
    let effective_uid = tokio::fs::read_to_string("/proc/self/status")
        .await
        .ok()
        .and_then(|status| strixd_sysfs::parse_effective_uid(&status));
    let sudo_user = std::env::var("SUDO_USER").ok();
    let passwd = tokio::fs::read_to_string("/etc/passwd")
        .await
        .unwrap_or_default();
    let user = resolve_setup_username(apply, effective_uid, sudo_user.as_deref(), &passwd)?
        .unwrap_or_default();
    let plan = strixd_sysfs::setup_plan(&user);
    print_setup_plan(&plan);
    if apply {
        println!("--apply: executing the commands printed above");
        execute_setup_plan(&plan).await?;
    } else {
        println!("dry-run: re-run with --apply to execute these exact commands");
    }
    Ok(())
}

/// Well-known install-report path (S-46): beside the store
/// database (`strixd.db` -> `install-report.json`).
fn install_report_path(db_path: &std::path::Path) -> std::path::PathBuf {
    db_path.with_file_name("install-report.json")
}

/// Routes `strixd help [command...]` to the same clap help surface as
/// `strixd <command...> --help` (PB-13/MB-06), including nested
/// subcommands (`help slots list`). Only the leading `help` token is
/// rewritten; later occurrences are ordinary arguments.
fn normalize_help_args(mut args: Vec<OsString>) -> Vec<OsString> {
    if args.get(1).and_then(|arg| arg.to_str()) == Some("help") {
        args.remove(1);
        args.push(OsString::from("--help"));
    }
    args
}

/// Build revision string: runtime `STRIXD_BUILD_REVISION` wins over a
/// compile-time `option_env!("STRIXD_BUILD_REVISION")` stamp so
/// packaged builds and source builds both report provenance.
fn build_revision() -> Option<String> {
    std::env::var("STRIXD_BUILD_REVISION")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| option_env!("STRIXD_BUILD_REVISION").map(str::to_string))
        .map(|value| value.trim().to_string())
}

fn version_line(version: &str, revision: Option<&str>) -> String {
    let revision = revision
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown");
    format!("strixd {version} (revision {revision})")
}

/// Validates one `doctor.checks[]` entry; returns whether it is a `fail`.
fn validate_doctor_check(value: &Value, index: usize) -> Result<bool> {
    let check = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("install report checks[{index}] must be an object"))?;
    for field in ["name", "id", "detail"] {
        if check.get(field).and_then(Value::as_str).is_none() {
            bail!("install report checks[{index}].{field} must be a string");
        }
    }
    let status = check
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("install report checks[{index}].status missing"))?;
    if !matches!(status, "pass" | "warn" | "fail") {
        bail!("install report checks[{index}].status {status:?} is not pass|warn|fail");
    }
    let severity = check
        .get("severity")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("install report checks[{index}].severity missing"))?;
    if !matches!(severity, "ok" | "warn" | "fail" | "critical") {
        bail!("install report checks[{index}].severity {severity:?} is invalid");
    }
    let confidence = check
        .get("confidence")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("install report checks[{index}].confidence missing"))?;
    if !matches!(confidence, "high" | "medium" | "low") {
        bail!("install report checks[{index}].confidence {confidence:?} is invalid");
    }
    let evidence = check
        .get("evidence")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("install report checks[{index}].evidence must be array"))?;
    if !evidence.iter().all(Value::is_string) {
        bail!("install report checks[{index}].evidence entries must be strings");
    }
    let next_steps = check
        .get("next_steps")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!("install report checks[{index}].next_steps must be array")
        })?;
    for step in next_steps {
        let step = step.as_object().ok_or_else(|| {
            anyhow::anyhow!("install report checks[{index}].next_steps entries must be objects")
        })?;
        if step.get("id").and_then(Value::as_str).is_none()
            || step.get("label").and_then(Value::as_str).is_none()
            || !matches!(step.get("command"), Some(Value::Null | Value::String(_)))
            || !matches!(
                step.get("stdin"),
                None | Some(Value::Null | Value::String(_))
            )
        {
            bail!("install report checks[{index}].next_steps entry has invalid shape");
        }
    }
    if check.get("fixable").and_then(Value::as_bool).is_none() {
        bail!("install report checks[{index}].fixable must be boolean");
    }
    Ok(status == "fail")
}

/// Validates a `strixd.install-report.v1` artifact (PB-03/MB-06):
/// schema/field types, status vocabularies, `doctor.ok` consistency,
/// and the secret-shape guard. Returns a compact summary on success;
/// any deviation is a hard error so CI can gate on the exit status.
fn validate_install_report(text: &str) -> Result<Value> {
    const MAX_REPORT_BYTES: usize = 8 * 1024 * 1024;
    if text.len() > MAX_REPORT_BYTES {
        bail!("install report exceeds {MAX_REPORT_BYTES} bytes");
    }
    if text.contains("Bearer ") || text.contains("STRIXD_API_KEYS") {
        bail!("install report refused: payload contains secret-shaped content");
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|error| anyhow::anyhow!("install report is not valid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("install report must be a JSON object"))?;
    if object.get("schema").and_then(Value::as_str) != Some("strixd.install-report.v1") {
        bail!("install report schema must be strixd.install-report.v1");
    }
    if object
        .get("generated_at")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        bail!("install report missing string field generated_at");
    }
    let strixd_version = object
        .get("strixd_version")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("install report missing string field strixd_version"))?;
    let schema_version = object
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("install report missing integer field schema_version"))?;
    let min_schema_version = object
        .get("min_schema_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            anyhow::anyhow!("install report missing integer field min_schema_version")
        })?;
    if min_schema_version == 0 || min_schema_version > schema_version {
        bail!("install report schema_version/min_schema_version are inconsistent");
    }
    let doctor = object
        .get("doctor")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("install report missing doctor object"))?;
    let claimed_ok = doctor
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow::anyhow!("install report missing boolean doctor.ok"))?;
    if !matches!(doctor.get("amd_card"), Some(Value::Null | Value::String(_))) {
        bail!("install report doctor.amd_card must be string or null");
    }
    let checks = doctor
        .get("checks")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("install report missing doctor.checks array"))?;
    let mut computed_ok = true;
    for (index, check) in checks.iter().enumerate() {
        if validate_doctor_check(check, index)? {
            computed_ok = false;
        }
    }
    if claimed_ok != computed_ok {
        bail!(
            "install report doctor.ok={claimed_ok} contradicts check statuses (computed ok={computed_ok})"
        );
    }
    Ok(json!({
        "valid": true,
        "schema": "strixd.install-report.v1",
        "strixd_version": strixd_version,
        "schema_version": schema_version,
        "checks": checks.len(),
        "doctor_ok": claimed_ok,
    }))
}

fn run_validate_report_command(path: &Path, json: bool) -> Result<()> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        anyhow::anyhow!("failed to read install report {}: {error}", path.display())
    })?;
    let summary = validate_install_report(&text)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "valid install report: schema={} strixd={} checks={} doctor_ok={}",
            summary["schema"].as_str().unwrap_or(""),
            summary["strixd_version"].as_str().unwrap_or(""),
            summary["checks"].as_u64().unwrap_or(0),
            summary["doctor_ok"].as_bool().unwrap_or(false)
        );
    }
    Ok(())
}

fn parse_os_release(raw: &str) -> Option<String> {
    for line in raw.lines() {
        if let Some(value) = line.strip_prefix("PRETTY_NAME=") {
            let trimmed = value.trim().trim_matches('"');
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_cpu_model(raw: &str) -> Option<String> {
    for line in raw.lines() {
        if line.starts_with("model name")
            && let Some((_, value)) = line.split_once(':')
        {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_mem_total_kib(raw: &str) -> Option<u64> {
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

fn host_ram_gib_from_kib(kib: u64) -> u64 {
    (kib.saturating_mul(1024)) / (1024 * 1024 * 1024)
}

fn sha256_hex_text(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn fingerprint_payload(
    strixd_version: &str,
    store_schema_version: u32,
    os: &str,
    kernel: &str,
    arch: &str,
    cpu_model: &str,
    host_ram_gib: u64,
) -> Value {
    let canonical = json!({
        "schema": "strixd.machine-fingerprint.v1",
        "strixd_version": strixd_version,
        "store_schema_version": store_schema_version,
        "os": os,
        "kernel": kernel,
        "arch": arch,
        "cpu_model": cpu_model,
        "host_ram_gib": host_ram_gib,
    });
    let digest = sha256_hex_text(&canonical.to_string());
    let mut payload = canonical;
    payload["digest"] = json!(digest);
    payload
}

fn machine_fingerprint() -> Value {
    let os_raw = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let os = parse_os_release(&os_raw).unwrap_or_else(|| "unknown".to_string());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|value| value.trim().to_string())
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let cpu_raw = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let cpu = parse_cpu_model(&cpu_raw).unwrap_or_else(|| "unknown".to_string());
    let mem_raw = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let host_ram_gib = parse_mem_total_kib(&mem_raw).map_or(0, host_ram_gib_from_kib);
    fingerprint_payload(
        env!("CARGO_PKG_VERSION"),
        strixd_store::schema_version(),
        &os,
        &kernel,
        std::env::consts::ARCH,
        &cpu,
        host_ram_gib,
    )
}

#[cfg(unix)]
const O_NOFOLLOW: i32 = 0o400_000;

/// Temp file guard for the atomic install-report write.
struct InstallReportTemp {
    path: PathBuf,
    armed: bool,
}

impl Drop for InstallReportTemp {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn reject_symlink_install_report_path(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!(
                "refusing to write install report through symlink: {}",
                path.display()
            );
        }
        Ok(metadata) if !metadata.is_file() => {
            anyhow::bail!(
                "refusing to replace non-regular install report path: {}",
                path.display()
            );
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            anyhow::bail!(
                "cannot inspect install report path {}: {error}",
                path.display()
            );
        }
    }
}

fn render_install_report(report: &strixd_sysfs::DoctorReport) -> Result<String> {
    let payload = serde_json::json!({
        "schema": "strixd.install-report.v1",
        "generated_at": strixd_core::now_rfc3339_utc(),
        "strixd_version": env!("CARGO_PKG_VERSION"),
        "schema_version": strixd_store::schema_version(),
        "min_schema_version": strixd_store::MIN_SCHEMA_VERSION,
        "doctor": report,
    });
    let text = serde_json::to_string_pretty(&payload)?;
    // Best-effort secret-shape guard: doctor output is built
    // from sysfs/config diagnostics and must never carry bearer
    // material; refuse to write if a secret-shaped string slips in.
    if text.contains("Bearer ") || text.contains("STRIXD_API_KEYS") {
        anyhow::bail!("install report refused: payload contains secret-shaped content");
    }
    Ok(text)
}

fn create_install_report_temp(parent: &Path, file_name: &str) -> Result<(PathBuf, std::fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let attempt = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.tmp.{}-{nanos}-{attempt}",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(O_NOFOLLOW);
        }
        match options.open(&candidate) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(std::fs::Permissions::from_mode(0o600))
                        .map_err(|error| {
                            anyhow::anyhow!(
                                "cannot set install report temp mode {}: {error}",
                                candidate.display()
                            )
                        })?;
                }
                return Ok((candidate, file));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "cannot create install report temp file {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
    Err(anyhow::anyhow!(
        "could not allocate a unique install report temp file in {}",
        parent.display()
    ))
}

fn publish_install_report_text(path: &Path, parent: &Path, text: &str) -> Result<()> {
    use std::io::Write as _;
    let file_name = path.file_name().map_or_else(
        || "install-report.json".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let (temp_path, mut file) = create_install_report_temp(parent, &file_name)?;
    let mut guard = InstallReportTemp {
        path: temp_path.clone(),
        armed: true,
    };
    file.write_all(text.as_bytes()).map_err(|error| {
        anyhow::anyhow!(
            "cannot write install report temp file {}: {error}",
            temp_path.display()
        )
    })?;
    file.flush().map_err(|error| {
        anyhow::anyhow!(
            "cannot flush install report temp file {}: {error}",
            temp_path.display()
        )
    })?;
    file.sync_all().map_err(|error| {
        anyhow::anyhow!(
            "cannot sync install report temp file {}: {error}",
            temp_path.display()
        )
    })?;
    drop(file);
    std::fs::rename(&temp_path, path).map_err(|error| {
        anyhow::anyhow!("cannot publish install report {}: {error}", path.display())
    })?;
    guard.armed = false;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Writes the report text atomically beside `path` without following
/// a symlink at the final component (issue #266): an existing symlink
/// is refused fail-closed, a legitimate regular report is atomically
/// replaced via same-dir temp + rename, and a symlink raced in before
/// the rename is replaced itself rather than followed.
fn write_install_report_file(path: &Path, report: &strixd_sysfs::DoctorReport) -> Result<()> {
    reject_symlink_install_report_path(path)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    strixd_core::fs_perms::create_dir_all_with_mode(parent, strixd_core::fs_perms::STATE_DIR_MODE)
        .map_err(|error| {
            anyhow::anyhow!(
                "failed to create install report directory {}: {error}",
                parent.display()
            )
        })?;
    let text = render_install_report(report)?;
    publish_install_report_text(path, parent, &text)
}

/// Writes `strixd.install-report.v1` (S-46): versions + the full
/// doctor diagnosis (which already names failed checks such as
/// missing `/dev/kfd`) to the well-known path beside the DB.
/// The payload is doctor output only — no env values, tokens,
/// or key material — and the parent dir is created as needed.
/// Write failures surface as errors (postinstall is fail-soft
/// and ignores them; interactive doctor callers see them).
fn write_install_report(report: &strixd_sysfs::DoctorReport) -> Result<()> {
    let Some(db_path) = data_db_path() else {
        anyhow::bail!(
            "cannot resolve data directory for install report              (STATE_DIRECTORY, XDG_DATA_HOME and HOME are unset)"
        );
    };
    let path = install_report_path(&db_path);
    write_install_report_file(&path, report)?;
    // stderr, not stdout: `doctor --json --write-report` must
    // keep stdout a single parseable JSON document.
    eprintln!("wrote install report {}", path.display());
    Ok(())
}

/// S-68 ownership/permissions drift audit over managed system paths
/// (read-only). With root-gated `--fix`, converge first so the
/// shared report assembly below audits and reports the converged state.
fn fix_managed_permissions() {
    let identity = strixd_sysfs::PermIdentity::resolve(
        std::path::Path::new("/etc/passwd"),
        std::path::Path::new("/run/systemd/dynamic-uid"),
    );
    let audit_root = std::path::Path::new("/");
    let outcome = strixd_sysfs::fix_permissions(audit_root, &identity);
    for failure in &outcome.failed {
        eprintln!("permission fix failed: {failure}");
    }
    if !outcome.fixed.is_empty() {
        eprintln!(
            "converged {} managed path(s) (S-68 permissions)",
            outcome.fixed.len()
        );
    }
}

/// Root gate for `doctor --fix` (S-68): explicit, checked before
/// any host change; a non-root invocation changes nothing.
fn require_root_for_doctor_fix(proc_status: &std::path::Path) -> Result<()> {
    let content = std::fs::read_to_string(proc_status).map_err(|error| {
        anyhow::anyhow!(
            "--fix requires root (could not read {}: {error}); nothing was changed",
            proc_status.display()
        )
    })?;
    match strixd_sysfs::parse_effective_uid(&content) {
        Some(0) => Ok(()),
        Some(uid) => {
            anyhow::bail!("--fix requires root (effective uid {uid}); nothing was changed")
        }
        None => anyhow::bail!(
            "--fix requires root (could not determine effective uid from {}); nothing was changed",
            proc_status.display()
        ),
    }
}

async fn run_doctor(json: bool, write_report: bool, fix: bool) -> Result<()> {
    if fix {
        require_root_for_doctor_fix(std::path::Path::new("/proc/self/status"))?;
        fix_managed_permissions();
    }
    // `doctor` command body (config-aware `O_DIRECT` probe).
    // Config load so the `O_DIRECT` probe sees the configured
    // `nvme_tier_dir`; a corrupt existing config becomes a
    // `config` doctor check (kept inside the JSON report).
    let (cfg, config_error) = match load_config() {
        Ok(cfg) => (cfg, None),
        Err(detail) => (StrixdConfig::default(), Some(detail)),
    };
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    // #237: shared assembly with the gateway `/api/v1/doctor`
    // handler so the CLI-appended checks (config error,
    // schema_version, context_envelope, permissions) cannot drift.
    let report =
        strixd_gateway::doctor::assemble_doctor_report(strixd_gateway::doctor::DoctorRequest {
            roots: strixd_gateway::SysfsRoots::default(),
            config: cfg,
            config_error,
            paths: strixd_gateway::doctor::DoctorPaths::default(),
            path_dirs,
        })
        .await;
    if write_report {
        write_install_report(&report)?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_doctor_human(&report);
    }
    Ok(())
}

fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let args = normalize_help_args(std::env::args_os().collect());
    if args.len() == 2 && matches!(args[1].to_str(), Some("--version" | "-V")) {
        println!(
            "{}",
            version_line(env!("CARGO_PKG_VERSION"), build_revision().as_deref())
        );
        return Ok(());
    }
    let cli = Cli::parse_from(args);
    run_command(cli).await
}

async fn run_command(cli: Cli) -> Result<()> {
    let api_url = cli.api_url.clone();
    let token = cli.token.clone();
    let command = cli.command;
    match command {
        Command::Serve {
            bind,
            max_pending,
            max_pending_per_client,
            request_timeout_ms,
            stall_timeout_ms,
            sse_heartbeat_ms,
            stream_headers_timeout_ms,
            stream_max_output_bytes,
        } => {
            run_serve(ServeOptions {
                bind,
                max_pending,
                max_pending_per_client,
                request_timeout_ms,
                stall_timeout_ms,
                sse_heartbeat_ms,
                stream_headers_timeout_ms,
                stream_max_output_bytes,
            })
            .await?;
        }
        Command::Doctor {
            json,
            write_report,
            fix,
            fingerprint,
            validate_report,
        } => {
            if let Some(path) = validate_report {
                run_validate_report_command(&path, json)?;
            } else if fingerprint {
                println!("{}", serde_json::to_string_pretty(&machine_fingerprint())?);
            } else {
                run_doctor(json, write_report, fix).await?;
            }
        }
        Command::VerifyChannel {
            manifest,
            bundle,
            identity,
            issuer,
            cosign_bin,
            json,
        } => run_verify_channel_command(
            &manifest,
            bundle,
            &identity,
            &issuer,
            cosign_bin.as_deref(),
            json,
        )?,
        Command::Setup { apply } => run_setup(apply).await?,
        other => run_client_command(&api_url, token.as_deref(), other).await?,
    }
    Ok(())
}

/// Gateway-client subcommands (everything that talks to a running
/// gateway) — split out of `run_command` for the line budget.
async fn run_client_command(api_url: &str, token: Option<&str>, command: Command) -> Result<()> {
    match command {
        Command::Models => {
            let api = ApiClient::new(api_url, resolve_token(token));
            print_json(&api.get_json("/v1/models").await?)?;
        }
        Command::Runners { channel, engine } => {
            let api = ApiClient::new(api_url, resolve_token(token));
            let mut path = String::from("/api/v1/runners");
            let mut params: Vec<String> = Vec::new();
            if let Some(channel) = channel {
                params.push(format!("channel={channel}"));
            }
            if let Some(engine) = engine {
                params.push(format!("engine={engine}"));
            }
            if !params.is_empty() {
                path.push('?');
                path.push_str(&params.join("&"));
            }
            print_json(&api.get_json(&path).await?)?;
        }
        Command::Slots { command } => {
            let api = ApiClient::new(api_url, resolve_token(token));
            match command {
                SlotsCommand::List => {
                    print_json(&api.get_json("/api/v1/slots").await?)?;
                }
                SlotsCommand::Unload { id } => {
                    let path = format!("/api/v1/slots/{id}");
                    print_json(&api.delete_json(&path).await?)?;
                }
                SlotsCommand::Pin {
                    id,
                    pinned,
                    unpinned,
                } => {
                    if pinned && unpinned {
                        bail!("--pinned and --unpinned are mutually exclusive");
                    }
                    let path = format!("/api/v1/slots/{id}/pin");
                    let body = json!({ "pinned": !unpinned });
                    print_json(&api.post_json(&path, &body).await?)?;
                }
            }
        }
        Command::Routes { command } => {
            let api = ApiClient::new(api_url, resolve_token(token));
            run_routes_command(&api, command).await?;
        }
        Command::Bench {
            alias,
            prompt,
            engine,
            max_tokens,
            reps,
        } => {
            let api = ApiClient::new(api_url, resolve_token(token));
            run_bench(&api, &alias, prompt, engine, max_tokens, reps).await?;
        }
        Command::Usage {
            route,
            assignment,
            outcome,
            bucket,
            json,
        } => {
            run_usage_command(api_url, token, route, assignment, outcome, bucket, json).await?;
        }
        Command::Tunes { command } => {
            let api = ApiClient::new(api_url, resolve_token(token));
            run_tunes_command(&api, command).await?;
        }
        // Unreachable: `run_command` dispatches Serve/Doctor/
        // VerifyChannel/Setup itself and only delegates the rest.
        Command::Serve { .. }
        | Command::Doctor { .. }
        | Command::VerifyChannel { .. }
        | Command::Setup { .. } => unreachable!("non-client command delegated"),
    }
    Ok(())
}

/// `strixd usage` (W2-05): fetch the rollup and print it as JSON
/// or a human summary with the provenance split visible.
#[allow(clippy::too_many_arguments)]
async fn run_usage_command(
    api_url: &str,
    token: Option<&str>,
    route: Option<String>,
    assignment: Option<String>,
    outcome: Option<String>,
    bucket: Option<String>,
    json: bool,
) -> Result<()> {
    let api = ApiClient::new(api_url, resolve_token(token));
    let mut path = String::from("/api/v1/usage");
    let mut params: Vec<String> = Vec::new();
    if let Some(route) = route {
        params.push(format!("route={route}"));
    }
    if let Some(assignment) = assignment {
        params.push(format!("assignment={assignment}"));
    }
    if let Some(outcome) = outcome {
        params.push(format!("outcome={outcome}"));
    }
    if let Some(bucket) = bucket {
        params.push(format!("bucket={bucket}"));
    }
    if !params.is_empty() {
        path.push('?');
        path.push_str(&params.join("&"));
    }
    let rollup = api.get_json(&path).await?;
    if json {
        print_json(&rollup)?;
    } else {
        print_usage_summary(&rollup);
    }
    Ok(())
}

/// `strixd routes` (issue #281): list/create/update/delete against a
/// running gateway. Update is a full `PUT` replacement; delete cleans
/// route-owned Assignments server-side.
async fn run_routes_command(api: &ApiClient, command: RoutesCommand) -> Result<()> {
    match command {
        RoutesCommand::List => {
            print_json(&api.get_json("/api/v1/routes").await?)?;
        }
        RoutesCommand::Create {
            alias,
            recipes,
            tune_ref,
        } => {
            let mut body = json!({ "alias": alias, "recipe_ids": recipes });
            if let Some(tune_ref) = tune_ref {
                body["tune_ref"] = json!(tune_ref);
            }
            print_json(&api.post_json("/api/v1/routes", &body).await?)?;
        }
        RoutesCommand::Update {
            alias,
            recipes,
            assignment_name,
            tune_ref,
        } => {
            if recipes.is_empty() && assignment_name.is_none() {
                bail!("routes update needs --recipe (repeatable) or --assignment-name");
            }
            if !recipes.is_empty() && assignment_name.is_some() {
                bail!("--recipe and --assignment-name are mutually exclusive");
            }
            let mut body = json!({});
            if !recipes.is_empty() {
                body["recipe_ids"] = json!(recipes);
                if let Some(tune_ref) = tune_ref {
                    body["tune_ref"] = json!(tune_ref);
                }
            } else if let Some(assignment_name) = assignment_name {
                body["assignment_name"] = json!(assignment_name);
            }
            let path = format!("/api/v1/routes/{alias}");
            print_json(&api.put_json(&path, &body).await?)?;
        }
        RoutesCommand::Delete { alias } => {
            let path = format!("/api/v1/routes/{alias}");
            print_json(&api.delete_json(&path).await?)?;
        }
    }
    Ok(())
}

/// `strixd tunes` (W2-08/ADR-0007): list/show/edit/restore
/// against a running gateway. `edit` loads the snapshot's
/// active document, applies the given field changes, and PUTs
/// the full document back (the API owns screening/persistence).
async fn run_tunes_command(api: &ApiClient, command: TunesCommand) -> Result<()> {
    match command {
        TunesCommand::List => {
            print_json(&api.get_json("/api/v1/tunes").await?)?;
        }
        TunesCommand::Show { id } => {
            let path = format!("/api/v1/tunes/{id}");
            print_json(&api.get_json(&path).await?)?;
        }
        TunesCommand::Restore { id } => {
            let path = format!("/api/v1/tunes/{id}/restore");
            print_json(&api.post_json(&path, &json!({})).await?)?;
        }
        TunesCommand::Edit {
            id,
            context_length,
            extra_args,
            clear_extra_args,
            sentinel,
            vision,
            speculation,
            enable_thinking,
        } => {
            if clear_extra_args && !extra_args.is_empty() {
                bail!("--clear-extra-args and --extra-arg are mutually exclusive");
            }
            let changed = context_length.is_some()
                || !extra_args.is_empty()
                || clear_extra_args
                || sentinel.is_some()
                || vision.is_some()
                || speculation.is_some()
                || enable_thinking.is_some();
            if !changed {
                bail!(
                    "tunes edit needs at least one change flag \
                     (--context-length, --extra-arg, --clear-extra-args, \
                     --sentinel, --vision, --speculation, --enable-thinking)"
                );
            }
            let show_path = format!("/api/v1/tunes/{id}");
            let snapshot = api.get_json(&show_path).await?;
            let Some(mut document) = snapshot.get("active").cloned() else {
                bail!("tune {id} snapshot carries no active document");
            };
            if let Some(value) = context_length {
                document["context_length"] = json!(value);
            }
            if clear_extra_args {
                document["launch"]["extra_args"] = json!([]);
            } else if !extra_args.is_empty() {
                document["launch"]["extra_args"] = json!(extra_args);
            }
            if let Some(value) = sentinel {
                document["launch"]["sentinel"] = json!(value);
            }
            if let Some(value) = vision {
                document["vision"] = json!(value);
            }
            if let Some(value) = speculation {
                document["speculation"] = json!(value);
            }
            if let Some(value) = enable_thinking {
                document["enable_thinking"] = json!(value);
            }
            print_json(&api.put_json(&show_path, &document).await?)?;
        }
    }
    Ok(())
}

/// Human-readable one-block summary for `strixd usage` (W2-05).
/// Token counts are shown with their provenance split — never a
/// single blended number (S-71 guard).
fn print_usage_summary(rollup: &Value) {
    let num = |key: &str| -> String {
        rollup
            .get(key)
            .and_then(serde_json::Value::as_i64)
            .map_or_else(|| "-".to_string(), |v| v.to_string())
    };
    println!(
        "samples {} (ok {}, error {}, cancelled {})",
        num("sample_count"),
        num("ok_count"),
        num("error_count"),
        num("cancelled_count")
    );
    println!(
        "tokens upstream: {} prompt / {} completion / {} total ({} rows)",
        num("prompt_tokens"),
        num("completion_tokens"),
        num("total_tokens"),
        num("upstream_count")
    );
    println!(
        "tokens unknown: {} rows (no upstream usage reported)",
        num("unknown_count")
    );
    if let Some(ttft) = rollup
        .get("avg_ttft_ms")
        .and_then(serde_json::Value::as_f64)
    {
        println!("avg ttft {ttft:.1} ms");
    }
    if let Some(avg) = rollup
        .get("avg_duration_ms")
        .and_then(serde_json::Value::as_f64)
    {
        println!("avg duration {avg:.1} ms");
    }
    if let Some(buckets) = rollup.get("buckets").and_then(serde_json::Value::as_array) {
        for bucket in buckets {
            let start = bucket
                .get("bucket_start_ms")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            println!(
                "bucket {start}: {} samples, {} tokens ({} upstream / {} unknown)",
                bucket
                    .get("sample_count")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                bucket
                    .get("total_tokens")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                bucket
                    .get("upstream_count")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                bucket
                    .get("unknown_count")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_resolution_flag_then_env_first_entry() {
        assert_eq!(
            resolve_token_from(Some("flag-token"), Some("env-one,env-two")),
            Some("flag-token".to_string())
        );
        assert_eq!(
            resolve_token_from(None, Some(" env-one , env-two")),
            Some("env-one".to_string())
        );
        assert_eq!(
            resolve_token_from(Some("  "), Some("env-one")),
            Some("env-one".to_string())
        );
        assert_eq!(resolve_token_from(None, Some(" , ,")), None);
        assert_eq!(resolve_token_from(None, None), None);
        assert_eq!(first_env_key(Some(",,second")), Some("second".to_string()));
        // #267: admin: entries win for management-capable CLI
        // clients; inference: prefix is stripped for the bearer wire.
        assert_eq!(
            resolve_token_from(None, Some("infer-one, admin:admin-one")),
            Some("admin-one".to_string())
        );
        assert_eq!(
            resolve_token_from(None, Some("inference:infer-one, admin:admin-one")),
            Some("admin-one".to_string())
        );
        assert_eq!(
            resolve_token_from(None, Some("inference:infer-one")),
            Some("infer-one".to_string())
        );
        assert_eq!(
            resolve_token_from(Some("flag"), Some("infer-one, admin:admin-one")),
            Some("flag".to_string())
        );
        assert_eq!(
            first_env_key(Some("inference:infer-one, admin:admin-one")),
            Some("admin-one".to_string())
        );
    }

    #[test]
    fn install_report_path_and_payload_are_secret_free() {
        // S-46: report lives beside the DB; payload carries the
        // doctor diagnosis (naming failed checks like /dev/kfd)
        // and no bearer-shaped material.
        let path = install_report_path(std::path::Path::new("/var/lib/strixd/strixd.db"));
        assert_eq!(
            path,
            std::path::PathBuf::from("/var/lib/strixd/install-report.json")
        );

        let report = DoctorReport {
            checks: vec![strixd_sysfs::DoctorCheck::config_error(
                "missing /dev/kfd".to_owned(),
            )],
            ok: false,
            amd_card: None,
        };
        let payload = serde_json::json!({
            "schema": "strixd.install-report.v1",
            "doctor": report,
        });
        let text = payload.to_string();
        assert!(text.contains("strixd.install-report.v1"));
        assert!(
            text.contains("/dev/kfd"),
            "failed check must be named: {text}"
        );
        assert!(!text.contains("Bearer "), "no bearer material: {text}");
        assert!(
            !text.contains("STRIXD_API_KEYS"),
            "no env key material: {text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_install_report_refuses_symlinks_without_touching_victim() {
        use std::os::unix::fs::symlink;
        let dir = unique_temp_dir("report-symlink");
        let state = dir.join("state");
        std::fs::create_dir_all(&state).expect("state dir");
        let victim = dir.join("victim");
        let original = "ORIGINAL VICTIM CONTENT\n";
        std::fs::write(&victim, original).expect("write victim");
        let link = state.join("install-report.json");
        symlink(&victim, &link).expect("plant report symlink");
        let report = DoctorReport {
            checks: Vec::new(),
            ok: true,
            amd_card: None,
        };
        let error = write_install_report_file(&link, &report)
            .expect_err("symlink report path must fail closed");
        assert!(error.to_string().contains("symlink"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&victim).expect("read victim"),
            original,
            "victim must be unchanged"
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("stat symlink")
                .file_type()
                .is_symlink(),
            "symlink must remain in place when refused"
        );

        // Dangling symlink is refused too and its nonexistent target
        // must not be created.
        let missing = dir.join("missing-victim");
        let dangling = state.join("dangling-report.json");
        symlink(&missing, &dangling).expect("plant dangling symlink");
        let error = write_install_report_file(&dangling, &report)
            .expect_err("dangling symlink must fail closed");
        assert!(error.to_string().contains("symlink"), "{error}");
        assert!(!missing.exists(), "dangling target must not be created");

        let dir_target = state.join("report-as-dir");
        std::fs::create_dir(&dir_target).expect("target dir");
        let error = write_install_report_file(&dir_target, &report)
            .expect_err("non-regular target must be refused");
        assert!(error.to_string().contains("non-regular"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_install_report_replaces_legitimate_existing_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_temp_dir("report-replace");
        let state = dir.join("nested").join("state");
        let path = state.join("install-report.json");
        let report = DoctorReport {
            checks: Vec::new(),
            ok: true,
            amd_card: None,
        };
        write_install_report_file(&path, &report).expect("first write");
        let first: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read report"))
                .expect("report JSON");
        assert_eq!(first["schema"], json!("strixd.install-report.v1"));
        assert_eq!(
            std::fs::metadata(&path)
                .expect("stat report")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&state)
                .expect("stat report dir")
                .permissions()
                .mode()
                & 0o7777,
            0o750
        );

        std::fs::write(&path, "{\"old\":true}\n").expect("seed old report");
        write_install_report_file(&path, &report).expect("replace existing report");
        let replaced: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read replaced"))
                .expect("replaced JSON");
        assert_eq!(replaced["schema"], json!("strixd.install-report.v1"));
        let leftovers: Vec<String> = std::fs::read_dir(&state)
            .expect("read state dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_human_format_shows_diagnosis_fields() {
        // S-18: the human rendering keeps the legacy
        // `STATUS name: detail` prefix and adds id, severity,
        // confidence, evidence, and numbered next steps.
        let mut check = strixd_sysfs::DoctorCheck::config_error(
            "invalid config (using defaults): /etc/strixd/config.toml: bad key".to_owned(),
        );
        // A step carrying required stdin (the `ttm` tee step)
        // must display it alongside the command.
        check.next_steps[0].command = Some("tee /etc/modprobe.d/strixd-ttm.conf".to_owned());
        check.next_steps[0].stdin = Some("options ttm pages_limit=29637704\n".to_owned());
        let report = DoctorReport {
            checks: vec![check],
            ok: false,
            amd_card: None,
        };
        let text = format_doctor_human(&report);
        // Regression (#112 review): the legacy `STATUS name: detail`
        // line must stay intact for consumers matching e.g.
        // `FAIL config:`; diagnosis fields go on their own line.
        assert!(
            text.contains("FAIL config: invalid config"),
            "legacy prefix must be intact: {text}"
        );
        assert!(
            !text.contains("FAIL config (id="),
            "diagnosis fields must not break the legacy line: {text}"
        );
        assert!(
            text.contains("id=config severity=fail confidence=high"),
            "diagnosis fields on a separate line: {text}"
        );
        assert!(
            text.contains("evidence: invalid config (using defaults): /etc/strixd/config.toml"),
            "{text}"
        );
        assert!(
            text.contains("next steps:\n    1. Fix the strixd config file"),
            "{text}"
        );
        assert!(
            text.contains(
                "$ tee /etc/modprobe.d/strixd-ttm.conf\n       | options ttm pages_limit=29637704"
            ),
            "required stdin must display alongside its command: {text}"
        );
        let value = serde_json::to_value(&report).expect("doctor report serializes");
        let check = &value["checks"][0];
        assert_eq!(check["id"], "config");
        assert_eq!(check["severity"], "fail");
        assert_eq!(check["confidence"], "high");
        assert_eq!(check["fixable"], false);
    }

    #[test]
    fn median_of_reps() {
        // S-37: odd counts take the middle, even counts average
        // the pair, empty/non-finite yield None.
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[f64::NAN, 5.0]), Some(5.0));
    }

    #[test]
    fn estimate_tokens_is_chars_over_four_ceil() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("hello world"), 3);
    }

    #[test]
    fn extract_sse_content_concatenates_deltas() {
        let raw = "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\ndata: [DONE]\n\n";
        assert_eq!(extract_sse_content(raw), "hello");
        assert_eq!(extract_sse_content(""), "");
        assert_eq!(extract_sse_content("not json\n"), "");
    }

    #[test]
    fn bench_ttft_waits_for_first_content_delta_and_utf8_survives_splits() {
        // Role-only event first (no content), then content: TTFT must
        // be measured at the content event, not the role event.
        let role_only = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}";
        assert!(sse_line_content_delta(role_only).is_none());
        let content_line = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}";
        assert_eq!(sse_line_content_delta(content_line).as_deref(), Some("hi"));
        // Multibyte split across chunks decodes intact when bytes are
        // accumulated before decoding (the bench loop's strategy).
        let bytes = "héllo".as_bytes();
        // é is 2 bytes (indices 1..3): split INSIDE it at byte 2.
        let split = 2;
        let mut joined: Vec<u8> = Vec::new();
        joined.extend_from_slice(&bytes[..split]);
        joined.extend_from_slice(&bytes[split..]);
        assert_eq!(String::from_utf8_lossy(&joined), "héllo");
        // Per-chunk lossy decoding WOULD corrupt the split char:
        assert_ne!(
            format!(
                "{}{}",
                String::from_utf8_lossy(&bytes[..split]),
                String::from_utf8_lossy(&bytes[split..])
            ),
            "héllo"
        );
    }

    #[test]
    fn serve_bind_flag_wins_else_config_wins() {
        // S-28 review regression: the clap default used to
        // silently override config `bind_addr` on every run.
        assert_eq!(
            resolve_serve_bind(Some("127.0.0.1:9999"), "127.0.0.1:9090"),
            "127.0.0.1:9999"
        );
        assert_eq!(resolve_serve_bind(None, "127.0.0.1:9090"), "127.0.0.1:9090");
        assert_eq!(resolve_serve_bind(None, "127.0.0.1:8080"), "127.0.0.1:8080");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_parent_dir_creates_private_state_dir_under_umask_000() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("P2_UMASK_CHILD").is_none() {
            let exe = std::env::current_exe().expect("current test exe");
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg("umask 000; exec \"$0\" --exact \"$1\" --nocapture")
                .arg(&exe)
                .arg("tests::ensure_parent_dir_creates_private_state_dir_under_umask_000")
                .env("P2_UMASK_CHILD", "1")
                .status()
                .expect("spawn umask child");
            assert!(status.success(), "child under umask 000 failed: {status}");
            return;
        }
        let root = unique_temp_dir("umask-000");
        let db = root.join("xdg").join("strixd").join("strixd.db");
        ensure_parent_dir(&db).expect("create state dir");
        let xdg = root.join("xdg");
        let state = xdg.join("strixd");
        for dir in [&xdg, &state] {
            assert_eq!(
                std::fs::metadata(dir)
                    .expect("stat created dir")
                    .permissions()
                    .mode()
                    & 0o7777,
                0o750,
                "{} must be 0750",
                dir.display()
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn data_db_path_prefers_state_then_xdg_then_home() {
        let state = OsString::from("/var/lib/strixd");
        let xdg = OsString::from("/xdg-data");
        let home = OsString::from("/home/tester");
        // S-17: $STATE_DIRECTORY (system service) wins over XDG/HOME;
        // the directory already names strixd, so no extra component.
        assert_eq!(
            data_db_path_from(Some(&state), Some(&xdg), Some(&home)),
            Some(PathBuf::from("/var/lib/strixd/strixd.db"))
        );
        assert_eq!(
            data_db_path_from(None, Some(&xdg), Some(&home)),
            Some(PathBuf::from("/xdg-data/strixd/strixd.db"))
        );
        assert_eq!(
            data_db_path_from(None, None, Some(&home)),
            Some(PathBuf::from("/home/tester/.local/share/strixd/strixd.db"))
        );
        assert_eq!(data_db_path_from(None, None, None), None);
        // Empty values never count at any level.
        let empty = OsString::default();
        assert_eq!(
            data_db_path_from(Some(&empty), Some(&xdg), Some(&home)),
            Some(PathBuf::from("/xdg-data/strixd/strixd.db"))
        );
        assert_eq!(
            data_db_path_from(Some(&empty), Some(&empty), Some(&empty)),
            None
        );
        // systemd may list several directories: the first wins.
        let multi = OsString::from("/var/lib/strixd:/var/lib/other");
        assert_eq!(
            data_db_path_from(Some(&multi), None, None),
            Some(PathBuf::from("/var/lib/strixd/strixd.db"))
        );
    }

    #[test]
    fn config_path_prefers_configuration_directory_then_xdg_then_home() {
        let configuration = OsString::from("/etc/strixd");
        let xdg = OsString::from("/xdg-config");
        let home = OsString::from("/home/tester");
        // S-17: $CONFIGURATION_DIRECTORY already names strixd.
        assert_eq!(
            config_path_from(Some(&configuration), Some(&xdg), Some(&home)),
            Some(PathBuf::from("/etc/strixd/config.toml"))
        );
        assert_eq!(
            config_path_from(None, Some(&xdg), Some(&home)),
            Some(PathBuf::from("/xdg-config/strixd/config.toml"))
        );
        assert_eq!(
            config_path_from(None, None, Some(&home)),
            Some(PathBuf::from("/home/tester/.config/strixd/config.toml"))
        );
        assert_eq!(config_path_from(None, None, None), None);
        let empty = OsString::default();
        assert_eq!(
            config_path_from(Some(&empty), Some(&xdg), Some(&home)),
            Some(PathBuf::from("/xdg-config/strixd/config.toml"))
        );
        assert_eq!(
            config_path_from(Some(&empty), Some(&empty), Some(&empty)),
            None
        );
    }

    #[test]
    fn effective_tier_store_remaps_default_model_dir_under_state_only() {
        let state = OsString::from("/var/lib/strixd");
        // Unset (resolved default) under the system service:
        // resolves under the state directory.
        let default_config = StrixdConfig::default();
        assert_eq!(
            effective_tier_store(&default_config, Some(&state)).model_dir,
            PathBuf::from("/var/lib/strixd/models")
        );
        assert_eq!(
            effective_tier_store(&default_config, Some(&state)).nvme_tier_dir,
            None
        );
        // No state directory (user mode): the default stands.
        assert_eq!(
            effective_tier_store(&default_config, None).model_dir,
            strixd_core::default_model_dir()
        );
        // Explicitly configured model_dir always wins.
        let mut explicit = StrixdConfig::default();
        explicit.tier_store.model_dir = PathBuf::from("/srv/models");
        explicit.tier_store.nvme_tier_dir = Some(PathBuf::from("/mnt/nvme-tier"));
        let effective = effective_tier_store(&explicit, Some(&state));
        assert_eq!(effective.model_dir, PathBuf::from("/srv/models"));
        assert_eq!(
            effective.nvme_tier_dir,
            Some(PathBuf::from("/mnt/nvme-tier"))
        );
        // Empty state directory never remaps.
        let empty = OsString::default();
        assert_eq!(
            effective_tier_store(&default_config, Some(&empty)).model_dir,
            strixd_core::default_model_dir()
        );
    }

    #[test]
    fn effective_tier_store_migrates_legacy_relative_default() {
        // Older configs may contain the compiled relative default
        // verbatim: it counts as unset and resolves under the state
        // directory or the anchored XDG/HOME default, never cwd.
        let legacy = StrixdConfig {
            tier_store: TierStore {
                model_dir: PathBuf::from(strixd_core::LEGACY_DEFAULT_MODEL_DIR),
                nvme_tier_dir: None,
            },
            ..StrixdConfig::default()
        };
        let state = OsString::from("/var/lib/strixd");
        assert_eq!(
            effective_tier_store(&legacy, Some(&state)).model_dir,
            PathBuf::from("/var/lib/strixd/models")
        );
        let user_mode = effective_tier_store(&legacy, None).model_dir;
        assert_eq!(user_mode, strixd_core::default_model_dir());
        assert!(
            user_mode.is_absolute() || std::env::var_os("HOME").is_none(),
            "user-mode default should resolve absolute: {}",
            user_mode.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_model_dir_and_tier_paths_ignore_launch_cwd() {
        if std::env::var_os("P2_MODEL_CWD_CHILD").is_none() {
            let exe = std::env::current_exe().expect("current test exe");
            let root = unique_temp_dir("model-cwd");
            let home = root.join("home");
            let xdg = root.join("data");
            let launch = root.join("launch");
            std::fs::create_dir_all(&home).expect("home dir");
            std::fs::create_dir_all(&xdg).expect("xdg dir");
            std::fs::create_dir_all(&launch).expect("launch dir");
            for (label, xdg_env) in [("xdg", Some(&xdg)), ("home", None)] {
                let mut command = std::process::Command::new("sh");
                command
                    .arg("-c")
                    .arg("exec \"$0\" --exact \"$1\" --nocapture")
                    .arg(&exe)
                    .arg("tests::default_model_dir_and_tier_paths_ignore_launch_cwd")
                    .current_dir(&launch)
                    .env_remove("STATE_DIRECTORY")
                    .env_remove("CONFIGURATION_DIRECTORY")
                    .env("HOME", &home)
                    .env("P2_MODEL_CWD_CHILD", label);
                if let Some(xdg) = xdg_env {
                    command.env("XDG_DATA_HOME", xdg);
                } else {
                    command.env_remove("XDG_DATA_HOME");
                }
                let status = command.status().expect("spawn cwd child");
                assert!(status.success(), "child cwd case {label} failed: {status}");
            }
            assert!(
                !launch.join(".local").exists(),
                "launch cwd must not receive .local tier store dirs"
            );
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let label = std::env::var("P2_MODEL_CWD_CHILD").expect("child label");
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let expected = if label == "xdg" {
            PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("XDG_DATA_HOME"))
                .join("strixd")
                .join("models")
        } else {
            home.join(".local/share/strixd/models")
        };
        assert!(expected.is_absolute());
        let config = StrixdConfig::default();
        assert_eq!(config.tier_store.model_dir, expected);
        let effective = effective_serve_config(config, None).expect("effective config");
        assert_eq!(effective.tier_store.model_dir, expected);
        let scan = strixd_core::scan_roots(std::slice::from_ref(&effective.tier_store.model_dir));
        assert_eq!(scan.scan_roots.len(), 1);
        assert!(
            scan.scan_roots[0].path.is_absolute(),
            "scan root must be absolute: {}",
            scan.scan_roots[0].path.display()
        );
        assert_eq!(scan.scan_roots[0].path, expected);
        let dest = TierStoreManager::new(effective.tier_store.clone())
            .resolve_literal(strixd_core::ArtifactTier::ModelDir, "cwd-probe.bin")
            .expect("resolve download dest");
        assert!(
            dest.is_absolute(),
            "dest must be absolute: {}",
            dest.display()
        );
        assert_eq!(
            dest.file_name().and_then(|name| name.to_str()),
            Some("cwd-probe.bin")
        );
        assert_eq!(
            dest.parent(),
            Some(
                std::fs::canonicalize(&expected)
                    .expect("canonical expected")
                    .as_path()
            )
        );
    }

    #[test]
    fn effective_serve_config_rejects_remap_colliding_tier_roots() {
        let state = OsString::from("/var/lib/strixd");
        // Omitted model_dir (compiled default) + nvme_tier_dir at the
        // remap target: the loaded config validates (roots differ),
        // but after the S-17 remap both roots are
        // /var/lib/strixd/models, violating the distinct-root rule.
        let mut colliding = StrixdConfig::default();
        colliding.tier_store.nvme_tier_dir = Some(PathBuf::from("/var/lib/strixd/models"));
        colliding.validate().expect("pre-remap config validates");
        let error = effective_serve_config(colliding, Some(&state))
            .expect_err("remap-colliding config must be rejected");
        assert!(
            error.contains("must differ from tier_store.model_dir"),
            "unexpected error: {error}"
        );
        // Distinct effective roots stay valid and still remap.
        let mut distinct = StrixdConfig::default();
        distinct.tier_store.nvme_tier_dir = Some(PathBuf::from("/var/lib/strixd/nvme-tiers"));
        let effective = effective_serve_config(distinct, Some(&state))
            .expect("distinct effective roots must validate");
        assert_eq!(
            effective.tier_store.model_dir,
            PathBuf::from("/var/lib/strixd/models")
        );
        assert_eq!(
            effective.tier_store.nvme_tier_dir,
            Some(PathBuf::from("/var/lib/strixd/nvme-tiers"))
        );
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-cli-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    const FIXTURE_CATALOG_JSON: &str = r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "source": "hf://example/Test-Model/model.gguf", "tier": "model_dir"}
      ],
      "engine": "llama-cpp",
      "id": "recipes/test",
      "memory": {"estimated_ram_gib": 1.0, "min_host_ram_gib": 32},
      "name": "Test Recipe",
      "schema": "strixd.recipe.v2"
    }
  ],
  "schema": "strixd.catalog.v2",
  "tunes": [
    {
      "context_length": 32768,
      "id": "recipes-test",
      "launch": {"extra_args": [], "sentinel": false},
      "name": "Test Recipe",
      "schema": "strixd.tune.v1"
    }
  ]
}"#;

    #[test]
    fn catalog_maps_and_backend_honor_config() {
        let dir = unique_temp_dir("catalog-maps");
        let model_dir = dir.join("models");
        std::fs::write(dir.join("catalog-v2.json"), FIXTURE_CATALOG_JSON).expect("write catalog");
        // Directory form: catalog_path points at the catalog dir.
        let catalog = RecipeCatalog::load_from_path(&dir).expect("load catalog from directory");
        let tier_store = TierStore {
            model_dir: model_dir.clone(),
            nvme_tier_dir: None,
        };
        let (recipes, model_paths, components) = catalog_maps(&catalog, &tier_store);
        assert!(recipes.contains_key("recipes/test"));
        assert!(components.is_empty());
        let model_path = model_paths
            .get("recipes/test")
            .expect("model path derived from primary artifact");
        let scoped_dir = std::fs::canonicalize(&model_dir)
            .expect("canonical model dir")
            .join(strixd_runtime::TierStoreManager::recipe_subdir("recipes/test").expect("subdir"));
        assert_eq!(model_path.parent(), Some(scoped_dir.as_path()));
        assert_eq!(
            model_path.file_name().and_then(|name| name.to_str()),
            Some("model.gguf")
        );

        // Config honoring: execution_mode and default_channel from
        // the file config reach the scheduler backend (previously
        // Native was hardcoded in SchedulerBackend::new).
        let config = StrixdConfig {
            execution_mode: strixd_core::ExecutionMode::Container,
            default_channel: strixd_core::Channel::Verified,
            catalog_path: Some(dir.clone()),
            tier_store,
            ..StrixdConfig::default()
        };
        let backend = build_scheduler_backend(
            &config,
            Vec::new(),
            recipes,
            model_paths,
            HashMap::new(),
            TuneResolver::default(),
            Vec::new(),
            Vec::new(),
            None,
        );
        assert_eq!(
            backend.execution_mode(),
            strixd_core::ExecutionMode::Container
        );
        assert_eq!(backend.default_channel(), strixd_core::Channel::Verified);
        drop(backend);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_maps_directory_pack_artifact_to_launch_path() {
        // Regression (CodeRabbit #93 finding 0): a `libosmos`
        // pack artifact installed as the directory
        // `model_dir/pack` must map to a model path; file-only
        // download resolution used to skip the recipe entirely.
        let dir = unique_temp_dir("catalog-packdir");
        let model_dir = dir.join("models");
        std::fs::create_dir_all(model_dir.join("pack")).expect("create pack dir");
        let catalog = RecipeCatalog::from_json(
            r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "source": "local://pack", "tier": "model_dir"}
      ],
      "engine": "libosmos",
      "id": "libosmos/pack-fixture",
      "memory": {"estimated_ram_gib": 23.1, "min_host_ram_gib": 32},
      "name": "Pack Fixture",
      "schema": "strixd.recipe.v2"
    }
  ],
  "schema": "strixd.catalog.v2",
  "tunes": [
    {
      "context_length": 1048576,
      "id": "libosmos-pack-fixture",
      "launch": {"extra_args": ["--dflash2"], "sentinel": false},
      "name": "Pack Fixture",
      "schema": "strixd.tune.v1"
    }
  ]
}"#,
        )
        .expect("pack catalog");
        let tier_store = TierStore {
            model_dir: model_dir.clone(),
            nvme_tier_dir: None,
        };
        let (_recipes, model_paths, _components) = catalog_maps(&catalog, &tier_store);
        let model_path = model_paths
            .get("libosmos/pack-fixture")
            .expect("directory pack artifact must derive a launch path");
        assert_eq!(
            model_path.file_name().and_then(|name| name.to_str()),
            Some("pack")
        );
        assert!(model_path.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persisted_routes_and_boot_reconcile_survive_restart() {
        use strixd_store::{RouteRecord, SlotRecord};

        let dir = unique_temp_dir("restart");
        let db_path = dir.join("strixd.db");
        {
            let store = Store::connect(&db_path).await.expect("first boot store");
            store
                .insert_route(&RouteRecord {
                    alias: "persisted-model".to_string(),
                    recipe_ids_json: r#"["recipes/test"]"#.to_string(),
                    assignment_name: Some("persisted-model".to_string()),
                    fallback_assignment_names_json: None,
                    owns_assignments: false,
                    legacy_recipe_ids_json: None,
                    created_at: 1_700_000_000_000,
                    updated_at: 1_700_000_000_000,
                })
                .await
                .expect("insert route");
            store
                .insert_slot(&SlotRecord {
                    id: "persisted-model".to_string(),
                    recipe_id: "recipes/test".to_string(),
                    engine: "llama-cpp".to_string(),
                    state: "running".to_string(),
                    pinned: true,
                    estimated_ram_bytes: 1024,
                    pid: Some(4242),
                    last_used_at_unix_ms: 1_700_000_100_000,
                    created_at: 1_700_000_000_000,
                    failure_reason: None,
                })
                .await
                .expect("insert running slot");
            store.pool().close().await;
        }

        // Simulated restart through the same boot helpers run_serve uses.
        let store = Store::connect(&db_path).await.expect("restarted store");
        let routes = persisted_routes(&store).await;
        assert_eq!(
            routes,
            vec![Route {
                alias: "persisted-model".to_string(),
                assignment_name: "persisted-model".to_string(),
                fallback_assignment_names: Vec::new(),
                owns_assignments: false,
                legacy_recipe_ids_json: None,
            }]
        );
        reconcile_stale_slots_at_boot(&store).await;
        let slot = store
            .get_slot("persisted-model")
            .await
            .expect("get slot")
            .expect("slot present");
        assert_eq!(slot.state, "failed");
        assert_eq!(slot.failure_reason.as_deref(), Some("daemon_restart"));
        assert!(slot.pinned, "pin preserved across boot reconcile");
        assert_eq!(slot.pid, None);
        store.pool().close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_retention_env_parsing_falls_back_to_defaults() {
        // S-12: invalid retention settings warn + default (never
        // refuse to serve); valid positive values win.
        assert_eq!(parse_retention_value(None, 90), 90);
        assert_eq!(parse_retention_value(Some("30"), 90), 30);
        assert_eq!(parse_retention_value(Some(" 45 "), 90), 45);
        assert_eq!(parse_retention_value(Some("abc"), 90), 90);
        assert_eq!(parse_retention_value(Some("0"), 90), 90);
        assert_eq!(parse_retention_value(Some("-3"), 90), 90);
        assert_eq!(parse_retention_value(Some(""), 90), 90);
    }

    fn valid_manifest_json(min_schema_version: u32) -> String {
        format!(
            r#"{{
  "schema_version": 1,
  "version": "v1.2.3",
  "channel": "stable",
  "url_deb": "https://github.com/Heretek-AI/strixd/releases/download/v1.2.3/strixd_1.2.3_amd64.deb",
  "url_rpm": "https://github.com/Heretek-AI/strixd/releases/download/v1.2.3/strixd_1.2.3-1.x86_64.rpm",
  "sha256_deb": "{}",
  "sha256_rpm": "{}",
  "signer_identity": "{CHANNEL_SIGNER_IDENTITY}",
  "signer_issuer": "{CHANNEL_SIGNER_ISSUER}",
  "min_schema_version": {min_schema_version},
  "upgrade_from": "v1.2.2",
  "published_at": "2026-12-21T12:00:00Z"
}}"#,
            "a".repeat(64),
            "b".repeat(64)
        )
    }

    #[cfg(unix)]
    fn write_cosign_shim(
        dir: &Path,
        exit_code: i32,
        reject_wrong_identity: bool,
    ) -> (PathBuf, PathBuf) {
        use std::fmt::Write as _;
        use std::os::unix::fs::PermissionsExt;
        let args_path = dir.join("cosign-args.txt");
        let shim_path = dir.join("cosign-shim");
        let mut script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            args_path.display()
        );
        if reject_wrong_identity {
            let _ = write!(
                script,
                "for a in \"$@\"; do if [ \"$a\" = '{CHANNEL_SIGNER_IDENTITY}' ]; then exit 0; fi; done\nexit 1\n"
            );
        } else {
            let _ = writeln!(script, "exit {exit_code}");
        }
        // Write-then-rename: exec'ing a just-written file can
        // race the writer's flush under parallel test load
        // (ETXTBSY); the rename publishes the complete file.
        let staged_path = dir.join("cosign-shim.tmp");
        std::fs::write(&staged_path, script).expect("write cosign shim");
        let mut perms = std::fs::metadata(&staged_path)
            .expect("shim metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&staged_path, perms).expect("chmod cosign shim");
        std::fs::rename(&staged_path, &shim_path).expect("publish cosign shim");
        (shim_path, args_path)
    }

    /// Shim that mimics real cosign reading its blob argument:
    /// records raw argv bytes, copies the LAST argument's file
    /// bytes (the manifest blob cosign authenticates) to a capture
    /// file, optionally overwrites the original manifest with the
    /// tamper file's bytes (TOCTOU simulation), then exits.
    #[cfg(unix)]
    fn write_cosign_capture_shim(
        dir: &Path,
        exit_code: i32,
        tamper: Option<(&Path, &Path)>,
    ) -> (PathBuf, PathBuf, PathBuf) {
        use std::fmt::Write as _;
        use std::os::unix::fs::PermissionsExt;
        let args_path = dir.join("cosign-args.bin");
        let captured_path = dir.join("cosign-captured.bin");
        let shim_path = dir.join("cosign-capture-shim");
        let mut script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nfor a in \"$@\"; do last=\"$a\"; done\ncat \"$last\" > '{}'\n",
            args_path.display(),
            captured_path.display()
        );
        if let Some((evil_path, manifest_path)) = tamper {
            let _ = writeln!(
                script,
                "cp '{}' '{}'",
                evil_path.display(),
                manifest_path.display()
            );
        }
        let _ = writeln!(script, "exit {exit_code}");
        std::fs::write(&shim_path, script).expect("write cosign capture shim");
        let mut perms = std::fs::metadata(&shim_path)
            .expect("shim metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&shim_path, perms).expect("chmod cosign capture shim");
        (shim_path, args_path, captured_path)
    }

    #[test]
    fn verify_channel_expected_urls_and_tag_shape() {
        let (deb, rpm) = expected_asset_urls("v1.4.0-rc.1");
        assert_eq!(
            deb,
            "https://github.com/Heretek-AI/strixd/releases/download/v1.4.0-rc.1/strixd_1.4.0-rc.1_amd64.deb"
        );
        assert_eq!(
            rpm,
            "https://github.com/Heretek-AI/strixd/releases/download/v1.4.0-rc.1/strixd_1.4.0-rc.1-1.x86_64.rpm"
        );
        assert!(is_release_tag_shape("v1.2.3"));
        assert!(is_release_tag_shape("v1.4.0-rc.1"));
        assert!(!is_release_tag_shape("1.2.3"));
        assert!(!is_release_tag_shape("v01.2.3"));
        assert!(!is_release_tag_shape("v1.2.3+build"));
        assert!(!is_release_tag_shape("v1.2"));
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(!is_sha256_hex(&"A".repeat(64)));
        assert_eq!(
            default_bundle_path(Path::new("stable.json")),
            PathBuf::from("stable.json.bundle")
        );
        assert_eq!(
            CHANNEL_SIGNER_IDENTITY,
            "https://github.com/Heretek-AI/strixd/.github/workflows/release.yml@refs/heads/main"
        );
        assert_eq!(
            CHANNEL_SIGNER_ISSUER,
            "https://token.actions.githubusercontent.com"
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_authenticates_before_parsing() {
        let dir = unique_temp_dir("verify-auth-first");
        let manifest = dir.join("stable.json");
        let bundle = dir.join("stable.json.bundle");
        std::fs::write(&manifest, "{not json").expect("write manifest");
        std::fs::write(&bundle, "{}").expect("write bundle");
        let (shim, args_path) = write_cosign_shim(&dir, 3, false);
        let error = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect_err("failing cosign must fail verification");
        let message = error.to_string();
        assert!(message.contains("authentication failed"), "{message}");
        assert!(!message.contains("not valid JSON"), "{message}");
        let argv = std::fs::read_to_string(&args_path).expect("read shim argv");
        let lines: Vec<&str> = argv.lines().collect();
        assert_eq!(
            lines[..7],
            [
                "verify-blob",
                "--bundle",
                bundle.to_string_lossy().as_ref(),
                "--certificate-identity",
                CHANNEL_SIGNER_IDENTITY,
                "--certificate-oidc-issuer",
                CHANNEL_SIGNER_ISSUER,
            ]
        );
        // The blob argument is the private snapshot, not the
        // original path, and it is cleaned up after verification.
        assert_ne!(lines[7], manifest.to_string_lossy().as_ref());
        assert!(
            !Path::new(lines[7]).exists(),
            "snapshot must be cleaned up: {}",
            lines[7]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_wrong_identity_fails() {
        let dir = unique_temp_dir("verify-wrong-id");
        let manifest = dir.join("stable.json");
        let bundle = dir.join("stable.json.bundle");
        std::fs::write(
            &manifest,
            valid_manifest_json(strixd_store::schema_version()),
        )
        .expect("write manifest");
        std::fs::write(&bundle, "{}").expect("write bundle");
        let (shim, _) = write_cosign_shim(&dir, 0, true);
        let error = run_verify_channel(
            &manifest,
            &bundle,
            "repo:evil/x:.github/workflows/release.yml@refs/heads/main",
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect_err("wrong identity must fail authentication");
        assert!(
            error.to_string().contains("authentication failed"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_valid_manifest_passes_after_auth() {
        let dir = unique_temp_dir("verify-ok");
        let manifest = dir.join("stable.json");
        let bundle = dir.join("stable.json.bundle");
        std::fs::write(
            &manifest,
            valid_manifest_json(strixd_store::schema_version()),
        )
        .expect("write manifest");
        std::fs::write(&bundle, "{}").expect("write bundle");
        let (shim, _) = write_cosign_shim(&dir, 0, false);
        let summary = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect("authenticated valid manifest verifies");
        assert_eq!(summary["ok"], json!(true));
        assert_eq!(summary["version"], json!("v1.2.3"));
        assert_eq!(summary["channel"], json!("stable"));
        assert_eq!(summary["sha256_deb"], json!("a".repeat(64)));
        assert_eq!(summary["upgrade_from"], json!("v1.2.2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_rejects_bad_digest_and_floor_after_auth() {
        let dir = unique_temp_dir("verify-bad-fields");
        let (shim, _) = write_cosign_shim(&dir, 0, false);

        let manifest = dir.join("stable.json");
        let bundle = dir.join("stable.json.bundle");
        let bad_digest = valid_manifest_json(strixd_store::schema_version())
            .replace(&"a".repeat(64), &"Z".repeat(64));
        std::fs::write(&manifest, &bad_digest).expect("write manifest");
        std::fs::write(&bundle, "{}").expect("write bundle");
        let error = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect_err("bad digest format must fail post-auth validation");
        assert!(error.to_string().contains("sha256_deb"), "{error}");

        let too_new = valid_manifest_json(strixd_store::schema_version() + 1);
        std::fs::write(&manifest, &too_new).expect("rewrite manifest");
        let error = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect_err("min_schema_version above host must fail");
        assert!(error.to_string().contains("min_schema_version"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_rejects_floor_zero_and_channel_incoherence() {
        // Regression (S-16 fix round): post-auth defense-in-depth.
        // The generator never emits these shapes; a hand-crafted but
        // validly-signed manifest must still not validate.
        let dir = unique_temp_dir("verify-floor-incoherent");
        let manifest = dir.join("stable.json");
        let bundle = dir.join("nightly.json.bundle");
        let (shim, _) = write_cosign_shim(&dir, 0, false);
        std::fs::write(&bundle, "{}").expect("write bundle");
        let verify = |json_text: &str| {
            std::fs::write(&manifest, json_text).expect("write manifest");
            run_verify_channel(
                &manifest,
                &bundle,
                CHANNEL_SIGNER_IDENTITY,
                CHANNEL_SIGNER_ISSUER,
                &shim.to_string_lossy(),
            )
        };

        let floor_zero = valid_manifest_json(0);
        let error = verify(&floor_zero).expect_err("min_schema_version 0 must fail");
        assert!(error.to_string().contains("min_schema_version"), "{error}");

        let nightly_on_stable = valid_manifest_json(strixd_store::schema_version())
            .replace("\"channel\": \"stable\"", "\"channel\": \"nightly\"");
        let error =
            verify(&nightly_on_stable).expect_err("nightly channel on stable v1.2.3 must fail");
        assert!(error.to_string().contains("channel"), "{error}");
        assert!(error.to_string().contains("v1.2.3"), "{error}");

        let rc_manifest = |channel: &str| {
            valid_manifest_json(strixd_store::schema_version())
                .replace("v1.2.3", "v1.4.0-rc.1")
                .replace("strixd_1.2.3", "strixd_1.4.0-rc.1")
                .replace(
                    "\"channel\": \"stable\"",
                    &format!("\"channel\": \"{channel}\""),
                )
        };
        let error = verify(&rc_manifest("stable"))
            .expect_err("stable channel on preview v1.4.0-rc.1 must fail");
        assert!(error.to_string().contains("channel"), "{error}");
        assert!(error.to_string().contains("v1.4.0-rc.1"), "{error}");
        // The coherent preview pair passes (§valid stable pair is
        // covered by verify_channel_valid_manifest_passes_after_auth).
        verify(&rc_manifest("nightly")).expect("nightly channel on v1.4.0-rc.1 passes");

        let garbage = valid_manifest_json(strixd_store::schema_version())
            .replace("\"version\": \"v1.2.3\"", "\"version\": \"garbage\"");
        let error = verify(&garbage).expect_err("unparseable version must fail");
        assert!(error.to_string().contains("version"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_non_utf8_paths_authenticate_original_bytes() {
        // Regression (S-16 review round 2): to_string_lossy() maps a
        // 0xFF filename byte to U+FFFD, so cosign could authenticate
        // a DIFFERENT (decoy, validly signed) file while the later
        // read opened the original. The bytes cosign actually reads
        // (captured by the shim) must be the original file's bytes,
        // and the bundle path argv must carry the raw 0xFF byte.
        use std::os::unix::ffi::OsStringExt;
        let dir = unique_temp_dir("verify-nonutf8");
        let original = valid_manifest_json(strixd_store::schema_version());
        let decoy = original
            .replace(&"a".repeat(64), &"c".repeat(64))
            .replace(&"b".repeat(64), &"d".repeat(64));
        let manifest = dir.join(OsString::from_vec(b"stable-\xff.json".to_vec()));
        let decoy_manifest = dir.join(OsString::from_vec(
            "stable-\u{fffd}.json".as_bytes().to_vec(),
        ));
        let bundle = dir.join(OsString::from_vec(b"bundle-\xff.bundle".to_vec()));
        std::fs::write(&manifest, &original).expect("write manifest");
        std::fs::write(&decoy_manifest, &decoy).expect("write decoy manifest");
        std::fs::write(&bundle, "{}").expect("write bundle");
        let (shim, args_path, captured_path) = write_cosign_capture_shim(&dir, 0, None);
        let summary = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect("non-UTF8 paths must verify against the original bytes");
        assert_eq!(summary["sha256_deb"], json!("a".repeat(64)));
        let captured = std::fs::read(&captured_path).expect("read captured blob");
        assert_eq!(
            captured,
            original.as_bytes(),
            "cosign must authenticate the original manifest bytes, not the U+FFFD decoy"
        );
        let argv = std::fs::read(&args_path).expect("read shim argv bytes");
        assert!(
            argv.windows(b"bundle-\xff.bundle".len())
                .any(|w| w == b"bundle-\xff.bundle"),
            "bundle argv must carry raw 0xFF path bytes, got {argv:?}"
        );
        assert!(
            !argv
                .windows(b"bundle-\xef\xbf\xbd.bundle".len())
                .any(|w| w == b"bundle-\xef\xbf\xbd.bundle"),
            "bundle argv must not be lossy-converted to U+FFFD, got {argv:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_parses_snapshot_not_tampered_original() {
        // Regression (S-16 review round 2, TOCTOU): the manifest is
        // replaced AFTER cosign reads it but BEFORE it would be
        // re-read for parsing. The returned digests must come from
        // the snapshot bytes cosign authenticated, and the snapshot
        // must be cleaned up afterwards.
        let dir = unique_temp_dir("verify-toctou");
        let manifest = dir.join("stable.json");
        let bundle = dir.join("stable.json.bundle");
        let evil = dir.join("evil.json");
        let original = valid_manifest_json(strixd_store::schema_version());
        let evil_json = original
            .replace(&"a".repeat(64), &"c".repeat(64))
            .replace(&"b".repeat(64), &"d".repeat(64));
        std::fs::write(&manifest, &original).expect("write manifest");
        std::fs::write(&evil, &evil_json).expect("write evil manifest");
        std::fs::write(&bundle, "{}").expect("write bundle");
        let (shim, args_path, captured_path) =
            write_cosign_capture_shim(&dir, 0, Some((&evil, &manifest)));
        let summary = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect("snapshot bytes authenticate and parse");
        assert_eq!(
            summary["sha256_deb"],
            json!("a".repeat(64)),
            "digests must come from authenticated snapshot bytes, not the tampered file"
        );
        assert_eq!(summary["sha256_rpm"], json!("b".repeat(64)));
        let captured = std::fs::read(&captured_path).expect("read captured blob");
        assert_eq!(captured, original.as_bytes());
        // The tamper really happened (otherwise the test is vacuous):
        assert_eq!(
            std::fs::read_to_string(&manifest).expect("read tampered manifest"),
            evil_json
        );
        let argv = std::fs::read_to_string(&args_path).expect("read shim argv");
        let snapshot_path = argv.lines().last().expect("manifest argv present");
        assert!(
            !Path::new(snapshot_path).exists(),
            "snapshot file must be cleaned up: {snapshot_path}"
        );
        if let Some(parent) = Path::new(snapshot_path).parent() {
            assert!(
                !parent.exists(),
                "snapshot directory must be cleaned up: {}",
                parent.display()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_snapshot_cleaned_up_on_cosign_failure() {
        let dir = unique_temp_dir("verify-snapshot-fail-cleanup");
        let manifest = dir.join("stable.json");
        let bundle = dir.join("stable.json.bundle");
        std::fs::write(
            &manifest,
            valid_manifest_json(strixd_store::schema_version()),
        )
        .expect("write manifest");
        std::fs::write(&bundle, "{}").expect("write bundle");
        let (shim, args_path, _) = write_cosign_capture_shim(&dir, 3, None);
        let error = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect_err("failing cosign must fail verification");
        assert!(
            error.to_string().contains("authentication failed"),
            "{error}"
        );
        let argv = std::fs::read_to_string(&args_path).expect("read shim argv");
        let snapshot_path = argv.lines().last().expect("manifest argv present");
        assert!(
            !Path::new(snapshot_path).exists(),
            "snapshot file must be cleaned up on failure too: {snapshot_path}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_channel_rejects_unknown_field_and_missing_cosign() {
        let dir = unique_temp_dir("verify-extra-missing");
        let manifest = dir.join("stable.json");
        let bundle = dir.join("stable.json.bundle");
        let with_extra = valid_manifest_json(strixd_store::schema_version())
            .replace("\"published_at\"", "\"surprise\": 1, \"published_at\"");
        std::fs::write(&manifest, &with_extra).expect("write manifest");
        std::fs::write(&bundle, "{}").expect("write bundle");
        let (shim, _) = write_cosign_shim(&dir, 0, false);
        let error = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &shim.to_string_lossy(),
        )
        .expect_err("unknown manifest field must fail parsing");
        assert!(error.to_string().contains("not valid JSON"), "{error}");

        let missing = dir.join("no-such-cosign");
        let error = run_verify_channel(
            &manifest,
            &bundle,
            CHANNEL_SIGNER_IDENTITY,
            CHANNEL_SIGNER_ISSUER,
            &missing.to_string_lossy(),
        )
        .expect_err("missing cosign must be a clean error");
        assert!(error.to_string().contains("cosign not found"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_fix_root_gate_rejects_non_root_and_missing() {
        let dir = unique_temp_dir("doctor-root-gate");
        let status = dir.join("status");
        std::fs::write(&status, "Name:\ttest\nUid:\t0\t0\t0\t0\n").expect("write status");
        assert!(require_root_for_doctor_fix(&status).is_ok());
        std::fs::write(&status, "Uid:\t1000\t1000\t1000\t1000\n").expect("write status");
        let error = require_root_for_doctor_fix(&status).expect_err("non-root refused");
        assert!(error.to_string().contains("requires root"), "{error}");
        assert!(error.to_string().contains("nothing was changed"), "{error}");
        let missing = dir.join("missing");
        let error = require_root_for_doctor_fix(&missing).expect_err("missing status refused");
        assert!(error.to_string().contains("requires root"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tunes_subcommands_parse() {
        use clap::Parser as _;
        let cli = Cli::try_parse_from(["strixd", "tunes", "list"]).expect("list parses");
        assert!(matches!(cli.command, Command::Tunes { .. }));
        let cli = Cli::try_parse_from(["strixd", "tunes", "show", "tune-a"]).expect("show parses");
        assert!(matches!(
            cli.command,
            Command::Tunes {
                command: TunesCommand::Show { id }
            } if id == "tune-a"
        ));
        let cli = Cli::try_parse_from([
            "strixd",
            "tunes",
            "edit",
            "tune-a",
            "--context-length",
            "8192",
            "--extra-arg",
            "--flash-attn",
            "--extra-arg",
            "on",
        ])
        .expect("edit parses");
        assert!(matches!(
            cli.command,
            Command::Tunes {
                command: TunesCommand::Edit {
                    context_length: Some(8192),
                    ref extra_args,
                    ..
                }
            } if extra_args == &["--flash-attn".to_string(), "on".to_string()]
        ));
        let cli =
            Cli::try_parse_from(["strixd", "tunes", "restore", "tune-a"]).expect("restore parses");
        assert!(matches!(
            cli.command,
            Command::Tunes {
                command: TunesCommand::Restore { id }
            } if id == "tune-a"
        ));
    }

    #[test]
    fn routes_update_and_delete_subcommands_parse() {
        use clap::Parser as _;
        let cli = Cli::try_parse_from([
            "strixd",
            "routes",
            "update",
            "--alias",
            "failover-demo",
            "--recipe",
            "recipes/a",
            "--recipe",
            "recipes/b",
        ])
        .expect("routes update parses");
        assert!(matches!(
            cli.command,
            Command::Routes {
                command: RoutesCommand::Update {
                    ref alias,
                    ref recipes,
                    assignment_name: None,
                    ..
                }
            } if alias == "failover-demo"
                && recipes == &["recipes/a".to_string(), "recipes/b".to_string()]
        ));
        let cli = Cli::try_parse_from([
            "strixd",
            "routes",
            "update",
            "--alias",
            "failover-demo",
            "--assignment-name",
            "shared",
        ])
        .expect("routes update assignment parses");
        assert!(matches!(
            cli.command,
            Command::Routes {
                command: RoutesCommand::Update {
                    assignment_name: Some(ref name),
                    ref recipes,
                    ..
                }
            } if name == "shared" && recipes.is_empty()
        ));
        let cli = Cli::try_parse_from(["strixd", "routes", "delete", "--alias", "failover-demo"])
            .expect("routes delete parses");
        assert!(matches!(
            cli.command,
            Command::Routes {
                command: RoutesCommand::Delete { ref alias }
            } if alias == "failover-demo"
        ));
    }

    #[test]
    fn stall_timeout_validation_accepts_zero_or_at_least_60s() {
        assert_eq!(
            resolve_stall_timeout_ms(0).expect("disabled ok"),
            std::time::Duration::ZERO
        );
        assert_eq!(
            resolve_stall_timeout_ms(60_000).expect("min ok"),
            std::time::Duration::from_secs(60)
        );
        let error = resolve_stall_timeout_ms(59_999).expect_err("below minimum refused");
        assert!(error.to_string().contains("at least 60000"), "{error}");
    }

    #[test]
    fn serve_flags_parse_mb05_defaults() {
        use clap::Parser as _;
        let cli = Cli::try_parse_from(["strixd", "serve"]).expect("serve parses");
        match cli.command {
            Command::Serve {
                max_pending,
                max_pending_per_client,
                stall_timeout_ms,
                sse_heartbeat_ms,
                stream_headers_timeout_ms,
                stream_max_output_bytes,
                ..
            } => {
                assert_eq!(max_pending, 16);
                assert_eq!(max_pending_per_client, None);
                assert_eq!(stall_timeout_ms, 0);
                assert_eq!(sse_heartbeat_ms, 15_000);
                assert_eq!(stream_headers_timeout_ms, 5_000);
                assert_eq!(stream_max_output_bytes, 1_048_576);
            }
            other => panic!("not Serve: {other:?}"),
        }
    }

    #[test]
    fn unit_directory_modes_match_permission_table() {
        let unit = include_str!("../../../packaging/strixd.service");
        assert!(unit.contains("StateDirectoryMode=0750"));
        assert!(unit.contains("ConfigurationDirectoryMode=0750"));
        assert!(unit.contains("UMask=0027"));
        for id in ["state_dir", "config_dir"] {
            let row = strixd_sysfs::PERMISSION_TABLE
                .iter()
                .find(|entry| entry.id == id)
                .expect("permission row");
            assert_eq!(row.mode, 0o750, "{id}");
        }
    }

    #[test]
    fn packaged_unit_supports_rootless_containers_and_kills_group() {
        let unit = include_str!("../../../packaging/strixd.service");
        assert!(unit.contains("User=strixd"));
        assert!(unit.contains("Group=strixd"));
        assert!(
            !unit.contains("DynamicUser=yes"),
            "container mode needs a static user with subuid/subgid"
        );
        assert!(unit.contains("KillMode=control-group"));
        assert!(unit.contains("RuntimeDirectory=strixd"));
        assert!(unit.contains("Environment=HOME="));
        assert!(unit.contains("Environment=XDG_RUNTIME_DIR="));
        // Unrelated hardening stays intact.
        assert!(unit.contains("ProtectSystem=strict"));
        assert!(unit.contains("ProtectHome=yes"));
        assert!(unit.contains("PrivateTmp=yes"));
        assert!(unit.contains("RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6"));
        let postinstall = include_str!("../../../packaging/scripts/postinstall.sh");
        assert!(postinstall.contains("--add-subuids"));
        assert!(postinstall.contains("--add-subgids"));
        let sysusers = include_str!("../../../packaging/sysusers.d/strixd.conf");
        assert!(sysusers.contains("strixd"));
    }

    #[test]
    fn normalize_help_args_routes_top_level_and_nested_help() {
        let os = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };
        assert_eq!(
            normalize_help_args(os(&["strixd", "help"])),
            os(&["strixd", "--help"])
        );
        assert_eq!(
            normalize_help_args(os(&["strixd", "help", "slots"])),
            os(&["strixd", "slots", "--help"])
        );
        assert_eq!(
            normalize_help_args(os(&["strixd", "help", "slots", "list"])),
            os(&["strixd", "slots", "list", "--help"])
        );
        // Only the leading `help` is rewritten.
        assert_eq!(
            normalize_help_args(os(&["strixd", "slots", "help"])),
            os(&["strixd", "slots", "help"])
        );
    }

    #[test]
    fn version_line_includes_revision_or_unknown() {
        assert_eq!(
            version_line("0.2.1", Some("235c2736e5a3")),
            "strixd 0.2.1 (revision 235c2736e5a3)"
        );
        assert_eq!(
            version_line("0.2.1", None),
            "strixd 0.2.1 (revision unknown)"
        );
        assert_eq!(
            version_line("0.2.1", Some("  ")),
            "strixd 0.2.1 (revision unknown)"
        );
    }

    #[test]
    fn fingerprint_is_canonical_stable_and_changes_with_host_facts() {
        let a = fingerprint_payload(
            "0.2.1",
            10,
            "Debian GNU/Linux 13",
            "7.0.14-36-pve",
            "x86_64",
            "AMD Ryzen AI Max+ 395",
            120,
        );
        let b = fingerprint_payload(
            "0.2.1",
            10,
            "Debian GNU/Linux 13",
            "7.0.14-36-pve",
            "x86_64",
            "AMD Ryzen AI Max+ 395",
            120,
        );
        assert_eq!(a, b);
        assert_eq!(a["schema"], "strixd.machine-fingerprint.v1");
        assert_eq!(a["digest"].as_str().expect("digest").len(), 64);
        let c = fingerprint_payload(
            "0.2.1",
            10,
            "Debian GNU/Linux 13",
            "7.0.15-1-pve",
            "x86_64",
            "AMD Ryzen AI Max+ 395",
            120,
        );
        assert_ne!(a["digest"], c["digest"]);
    }

    #[test]
    fn proc_parsers_read_os_cpu_and_memory_facts() {
        assert_eq!(
            parse_os_release("NAME=Debian\nPRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\n"),
            Some("Debian GNU/Linux 13 (trixie)".to_string())
        );
        assert_eq!(
            parse_cpu_model("processor\t: 0\nmodel name\t: AMD Ryzen AI Max+ 395\n"),
            Some("AMD Ryzen AI Max+ 395".to_string())
        );
        assert_eq!(
            parse_mem_total_kib("MemTotal:       131072000 kB\nMemFree: 1 kB\n"),
            Some(131_072_000)
        );
        assert_eq!(host_ram_gib_from_kib(131_072 * 1024), 128);
    }

    fn valid_install_report() -> String {
        json!({
            "schema": "strixd.install-report.v1",
            "generated_at": "2026-12-27T00:00:00Z",
            "strixd_version": "0.2.1",
            "schema_version": 10,
            "min_schema_version": 10,
            "doctor": {
                "ok": true,
                "amd_card": "card1",
                "checks": [{
                    "name": "amd_gpu_card",
                    "id": "amd_gpu_card",
                    "status": "pass",
                    "severity": "ok",
                    "confidence": "high",
                    "detail": "AMD card present",
                    "evidence": ["/sys/class/drm/card1"],
                    "next_steps": [{
                        "id": "recheck",
                        "label": "Re-run doctor",
                        "command": null
                    }],
                    "fixable": false
                }]
            }
        })
        .to_string()
    }

    #[test]
    fn validate_install_report_accepts_written_shape_and_rejects_tampering() {
        let valid = validate_install_report(&valid_install_report()).expect("valid");
        assert_eq!(valid["valid"], true);
        assert_eq!(valid["checks"], 1);

        let wrong_schema = valid_install_report().replace("install-report.v1", "install-report.v2");
        let err = validate_install_report(&wrong_schema).expect_err("schema");
        assert!(err.to_string().contains("schema"), "{err}");

        let bad_status = valid_install_report().replace("\"pass\"", "\"passed\"");
        let err = validate_install_report(&bad_status).expect_err("status");
        assert!(err.to_string().contains("status"), "{err}");

        let inconsistent = valid_install_report().replace("\"ok\":true", "\"ok\":false");
        let err = validate_install_report(&inconsistent).expect_err("ok mismatch");
        assert!(err.to_string().contains("doctor.ok"), "{err}");

        let garbage = "{not json";
        let err = validate_install_report(garbage).expect_err("garbage");
        assert!(err.to_string().contains("valid JSON"), "{err}");

        let secret = valid_install_report().replace("AMD card present", "Bearer leaked");
        let err = validate_install_report(&secret).expect_err("secret");
        assert!(err.to_string().contains("secret-shaped"), "{err}");

        let bad_generated = valid_install_report().replace("\"2026-12-27T00:00:00Z\"", "[]");
        let err = validate_install_report(&bad_generated).expect_err("generated_at type");
        assert!(err.to_string().contains("generated_at"), "{err}");

        let bad_stdin =
            valid_install_report().replace("\"command\":null", "\"command\":null,\"stdin\":42");
        let err = validate_install_report(&bad_stdin).expect_err("stdin type");
        assert!(err.to_string().contains("next_steps"), "{err}");

        let null_stdin =
            valid_install_report().replace("\"command\":null", "\"command\":null,\"stdin\":null");
        validate_install_report(&null_stdin).expect("explicit null stdin is valid");
    }

    #[test]
    fn agent_clients_doc_is_linked_and_attributed() {
        let doc = include_str!("../../../docs/AGENT_CLIENTS.md");
        assert!(doc.contains("dardeaw/MBufo"));
        assert!(doc.contains("235c2736e5a3eb2a1a9e14245f09733e7db81d3b"));
        assert!(doc.contains("MIT License"));
        assert!(doc.contains("GET /v1/models"));
        assert!(doc.contains("GET /api/v1/connect"));
        let readme = include_str!("../../../README.md");
        assert!(
            readme.contains("docs/AGENT_CLIENTS.md"),
            "README must link the agent-client guidance"
        );
    }

    #[test]
    fn diagnose_alias_and_doctor_flags_parse() {
        use clap::Parser as _;
        let cli = Cli::try_parse_from(["strixd", "diagnose", "--fingerprint"])
            .expect("diagnose alias parses");
        assert!(matches!(
            cli.command,
            Command::Doctor {
                fingerprint: true,
                ..
            }
        ));
        let cli = Cli::try_parse_from([
            "strixd",
            "doctor",
            "--json",
            "--validate-report",
            "/tmp/report.json",
        ])
        .expect("validate-report parses");
        assert!(matches!(
            cli.command,
            Command::Doctor {
                json: true,
                validate_report: Some(_),
                ..
            }
        ));
        let cli = Cli::try_parse_from([
            "strixd",
            "diagnose",
            "--json",
            "--validate-artifact",
            "/tmp/report.json",
        ])
        .expect("validate-artifact alias parses");
        assert!(matches!(
            cli.command,
            Command::Doctor {
                json: true,
                validate_report: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn catalog_maps_resolves_components_into_recipe_subdirs() {
        let dir = unique_temp_dir("catalog-components");
        let model_dir = dir.join("models");
        let catalog = RecipeCatalog::from_json(
            r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "source": "hf://example/Qwen4/model.gguf", "tier": "model_dir"}
      ],
      "drafter": {"source": "hf://example/Qwen4/drafter.gguf", "tier": "model_dir"},
      "engine": "gufo",
      "id": "gufo/qwen4-test",
      "memory": {"context_assumption": 262144, "estimated_ram_gib": 38.0, "min_host_ram_gib": 64},
      "name": "Qwen4 Test",
      "overlays": [
        {"source": "hf://example/Qwen4/overlay.gguf", "tier": "model_dir"}
      ],
      "schema": "strixd.recipe.v2",
      "vision": {"source": "hf://example/Qwen4/mmproj.gguf", "tier": "model_dir"}
    }
  ],
  "schema": "strixd.catalog.v2",
  "tunes": [
    {
      "context_length": 262144,
      "id": "gufo-qwen4-test",
      "launch": {"extra_args": [], "sentinel": false},
      "name": "Qwen4 Test",
      "schema": "strixd.tune.v1",
      "speculation_mode": "dflash2"
    }
  ]
}"#,
        )
        .expect("component catalog");
        let tier_store = TierStore {
            model_dir: model_dir.clone(),
            nvme_tier_dir: None,
        };
        let (recipes, model_paths, components) = catalog_maps(&catalog, &tier_store);
        assert!(recipes.contains_key("gufo/qwen4-test"));
        let subdir = strixd_runtime::TierStoreManager::recipe_subdir("gufo/qwen4-test")
            .expect("recipe subdir");
        let canonical = std::fs::canonicalize(&model_dir).expect("canonical model dir");
        let model_path = model_paths.get("gufo/qwen4-test").expect("model path");
        assert_eq!(model_path, &canonical.join(&subdir).join("model.gguf"));
        let resolved = components
            .get("gufo/qwen4-test")
            .expect("component map entry");
        assert_eq!(
            resolved.drafter_path,
            Some(canonical.join(&subdir).join("drafter.gguf"))
        );
        assert_eq!(
            resolved.vision_path,
            Some(canonical.join(&subdir).join("mmproj.gguf"))
        );
        assert_eq!(resolved.overlays.len(), 1);
        assert_eq!(
            resolved.overlays[0].path,
            canonical.join(&subdir).join("overlay.gguf")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn write_fake_setup_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let staged = dir.join(format!("{name}.tmp"));
        std::fs::write(&staged, format!("#!/bin/sh\n{body}\n")).expect("write fake script");
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake script");
        std::fs::rename(&staged, &path).expect("publish fake script");
        path
    }

    #[test]
    fn setup_target_user_uses_real_euid_and_validated_sudo_user() {
        const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
            operator:x:1000:1000:operator:/home/operator:/bin/bash\n\
            nobody:x:65534:65534:nobody:/:/usr/sbin/nologin\n";
        assert_eq!(
            resolve_setup_username(false, Some(0), None, PASSWD).expect("dry-run placeholder"),
            None
        );
        assert_eq!(
            resolve_setup_username(false, Some(0), Some("operator"), PASSWD).expect("sudo dry-run"),
            Some("operator".to_string())
        );
        assert_eq!(
            resolve_setup_username(true, Some(0), Some("operator"), PASSWD).expect("apply target"),
            Some("operator".to_string())
        );
        assert_eq!(
            resolve_setup_username(false, Some(1000), Some("root"), PASSWD)
                .expect("non-root ignores untrusted SUDO_USER"),
            Some("operator".to_string())
        );
        assert_eq!(
            resolve_setup_username(false, Some(4242), None, PASSWD).expect("unknown uid dry-run"),
            None
        );
        // Hostile, malformed, missing, or root targets are refused.
        for hostile in [
            "ops user; rm -rf /",
            "-o",
            "a\nb",
            "ghost",
            "root",
            "x:0:0",
            "",
        ] {
            let result = resolve_setup_username(true, Some(0), Some(hostile), PASSWD);
            assert!(result.is_err(), "hostile SUDO_USER {hostile:?} must fail");
        }
        assert!(resolve_setup_username(true, Some(0), None, PASSWD).is_err());
        assert!(resolve_setup_username(true, Some(1000), Some("operator"), PASSWD).is_err());
        assert!(resolve_setup_username(true, None, Some("operator"), PASSWD).is_err());
        assert!(resolve_setup_username(true, None, None, PASSWD).is_err());
    }

    #[test]
    fn setup_plan_display_shell_quotes_hostile_arguments() {
        let plan = strixd_sysfs::setup_plan("ops user; rm -rf /");
        let text = format_setup_plan(&plan);
        assert!(
            text.contains("$ /usr/sbin/usermod -aG render,video 'ops user; rm -rf /'"),
            "hostile user must be quoted as one shell word: {text}"
        );
        assert!(
            !text.contains("render,video ops user;"),
            "unquoted hostile user leaked: {text}"
        );
        let quote = strixd_sysfs::setup_plan("a'b");
        assert!(
            format_setup_plan(&quote).contains("'a'\\''b'"),
            "embedded single quote must be escaped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_system_programs_ignore_fake_path_shims() {
        if std::env::var_os("P2_SETUP_PATH_CHILD").is_none() {
            let dir = unique_temp_dir("setup-path");
            let fake_bin = dir.join("bin");
            std::fs::create_dir_all(&fake_bin).expect("fake bin dir");
            let log = dir.join("shim-executed.log");
            for name in ["tee", "modprobe", "usermod"] {
                let body = format!("printf '%s\\n' '{name}' >> '{}'\nexit 0", log.display());
                write_fake_setup_script(&fake_bin, name, &body);
            }
            let exe = std::env::current_exe().expect("current test exe");
            let status = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("tests::setup_system_programs_ignore_fake_path_shims")
                .arg("--nocapture")
                .env("P2_SETUP_PATH_CHILD", "1")
                .env("P2_SETUP_FAKE_BIN", &fake_bin)
                .env("PATH", &fake_bin)
                .status()
                .expect("spawn fake-path child");
            assert!(status.success(), "fake-path child failed: {status}");
            assert!(
                !log.exists(),
                "fake PATH shims must never be executed: {}",
                log.display()
            );
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let fake_bin = PathBuf::from(std::env::var_os("P2_SETUP_FAKE_BIN").expect("fake bin env"));
        let programs = SetupPrograms::system().expect("trusted setup binaries resolve");
        for (program, expected_name) in [
            (&programs.tee, "tee"),
            (&programs.modprobe, "modprobe"),
            (&programs.usermod, "usermod"),
        ] {
            assert!(
                program.is_absolute() && is_executable_file(program),
                "resolved trusted binary must be an absolute executable: {}",
                program.display()
            );
            assert!(
                !program.starts_with(&fake_bin),
                "resolver must not use PATH shim {}",
                program.display()
            );
            assert_eq!(
                program.file_name().and_then(|name| name.to_str()),
                Some(expected_name)
            );
        }
        assert!(
            programs.for_program("/tmp/evil/tee").is_err(),
            "plan programs outside the trusted allowlist must be refused"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_setup_plan_stops_on_first_failure_with_injected_programs() {
        let dir = unique_temp_dir("setup-stop");
        let log = dir.join("log");
        let tee = write_fake_setup_script(
            &dir,
            "fake-tee",
            &format!(
                "printf 'tee:%s\\n' \"$*\" >> '{}'\ncat >/dev/null",
                log.display()
            ),
        );
        let modprobe = write_fake_setup_script(
            &dir,
            "fake-modprobe",
            &format!(
                "printf 'modprobe:%s\\n' \"$*\" >> '{}'\nexit 7",
                log.display()
            ),
        );
        let usermod = write_fake_setup_script(
            &dir,
            "fake-usermod",
            &format!("printf 'usermod:%s\\n' \"$*\" >> '{}'", log.display()),
        );
        let programs = SetupPrograms {
            tee,
            modprobe,
            usermod,
        };
        let plan = strixd_sysfs::setup_plan("operator");
        let error = execute_setup_plan_with(&plan, &programs)
            .await
            .expect_err("modprobe failure must stop the plan");
        assert!(error.to_string().contains("exit status: 7"), "{error}");
        let log_text = std::fs::read_to_string(&log).expect("read setup log");
        assert!(
            log_text.contains("tee:/etc/modprobe.d/strixd-ttm.conf"),
            "{log_text}"
        );
        assert!(log_text.contains("modprobe:ttm"), "{log_text}");
        assert!(
            !log_text.contains("usermod"),
            "plan must stop before usermod after modprobe failure: {log_text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_setup_plan_passes_hostile_user_literally_without_shell() {
        let dir = unique_temp_dir("setup-literal");
        let log = dir.join("args.log");
        let marker = dir.join("shell-injection-marker");
        let script = |name: &str, consume_stdin: bool| {
            let body = format!("printf 'ARG:%s\\n' \"$@\" >> '{}'", log.display());
            let body = if consume_stdin {
                format!("{body}\ncat >/dev/null")
            } else {
                body
            };
            write_fake_setup_script(&dir, name, &body)
        };
        let programs = SetupPrograms {
            tee: script("fake-tee", true),
            modprobe: script("fake-modprobe", false),
            usermod: script("fake-usermod", false),
        };
        let hostile_user = format!("op; touch {}", marker.display());
        let plan = strixd_sysfs::setup_plan(&hostile_user);
        execute_setup_plan_with(&plan, &programs)
            .await
            .expect("literal argv execution succeeds");
        let logged = std::fs::read_to_string(&log).expect("read args log");
        assert!(
            logged.contains(&format!("ARG:{hostile_user}")),
            "hostile user must be passed as one literal argv: {logged}"
        );
        assert!(
            !marker.exists(),
            "no shell interpretation may occur for hostile user args"
        );
        let displayed = format_setup_plan(&plan);
        assert!(
            displayed.contains(&format!("'{hostile_user}'")),
            "display must quote hostile user: {displayed}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
