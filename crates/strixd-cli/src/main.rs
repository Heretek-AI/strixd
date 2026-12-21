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
use strixd_core::{Recipe, RecipeCatalog, Route, StrixdConfig, TierStore};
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
    /// Bearer token for the gateway API (default: first entry of
    /// `STRIXD_API_KEYS`).
    #[arg(long, global = true)]
    token: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the strixd HTTP gateway and embedded `WebUI`.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: String,
    },
    /// Inspect Strix Halo host readiness (`TTM`, `ROCm`, GPU groups, `NVMe`).
    Doctor {
        /// Print the report as pretty JSON.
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
        /// Recipe id the alias maps to (repeatable).
        #[arg(long = "recipe", required = true)]
        recipes: Vec<String>,
    },
}

/// Load `~/.config/strixd/config.toml` (`$XDG_CONFIG_HOME` respected).
/// A missing file falls back to defaults silently; an existing but
/// unreadable/invalid file is returned as an error string so doctor
/// can report it (as a `config` check) instead of silently losing the
/// configured `nvme_tier_dir`.
fn load_config() -> Result<StrixdConfig, String> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    let Some(dir) = config_dir else {
        return Ok(StrixdConfig::default());
    };
    let path = dir.join("strixd").join("config.toml");
    StrixdConfig::load_or_default(&path).map_err(|error| format!("{}: {error}", path.display()))
}

/// First non-empty comma-separated entry of an env value.
fn first_env_key(value: Option<&str>) -> Option<String> {
    value.and_then(|raw| {
        raw.split(',')
            .map(str::trim)
            .find(|entry| !entry.is_empty())
            .map(ToString::to_string)
    })
}

/// Resolves the bearer token: the `--token` flag wins, otherwise
/// the first entry of `STRIXD_API_KEYS`.
fn resolve_token_from(flag: Option<&str>, env_value: Option<&str>) -> Option<String> {
    flag.filter(|token| !token.trim().is_empty())
        .map(ToString::to_string)
        .or_else(|| first_env_key(env_value))
}

fn resolve_token(flag: Option<&str>) -> Option<String> {
    let env_value = std::env::var("STRIXD_API_KEYS").ok();
    resolve_token_from(flag, env_value.as_deref())
}

/// Data directory database path: `$XDG_DATA_HOME/strixd/strixd.db`
/// or `~/.local/share/strixd/strixd.db`.
fn data_db_path_from(xdg_data_home: Option<&OsString>, home: Option<&OsString>) -> Option<PathBuf> {
    if let Some(dir) = xdg_data_home
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir).join("strixd").join("strixd.db"));
    }
    home.filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".local/share/strixd/strixd.db"))
}

fn data_db_path() -> Option<PathBuf> {
    data_db_path_from(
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
}

fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Estimated output tokens: total generated characters / 4
/// (ceil). A heuristic only — documented as such wherever the
/// resulting tokens/second figures are printed or stored.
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
async fn run_bench(
    api: &ApiClient,
    alias: &str,
    prompt: Option<String>,
    engine: Option<String>,
    max_tokens: u32,
) -> Result<()> {
    let prompt = prompt.unwrap_or_else(|| "Hello, bench! Reply briefly.".to_string());
    let payload = json!({
        "model": alias,
        "stream": true,
        "max_tokens": max_tokens,
        "messages": [{ "role": "user", "content": prompt }],
    });
    let request = api
        .request(reqwest::Method::POST, "/v1/chat/completions")
        .json(&payload);
    let started = Instant::now();
    let response = request.send().await?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await?;
        bail!("bench chat request failed ({status}): {text}");
    }
    let mut stream = response.bytes_stream();
    // Raw bytes accumulate across chunks (a multibyte character may
    // split at a chunk boundary — per-chunk lossy decoding would
    // corrupt it); decode once at the end. TTFT stamps when the
    // first COMPLETE SSE line carrying nonempty delta content
    // arrives (role-only/heartbeat events do not count).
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
    }
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    let ttft_ms = ttft_ms.unwrap_or(total_ms);
    let raw = String::from_utf8_lossy(&raw_bytes).into_owned();
    let output = extract_sse_content(&raw);
    let est_tokens = estimate_tokens(&output);
    let decode_secs = (total_ms - ttft_ms) / 1000.0;
    let decode_tok_s = if decode_secs > 0.0 {
        est_tokens as f64 / decode_secs
    } else {
        0.0
    };
    println!(
        "bench {alias}: ttft_ms={ttft_ms:.1} total_ms={total_ms:.1} est_tokens={est_tokens} decode_tok_s={decode_tok_s:.2}"
    );
    println!(
        "token estimate uses the chars/4 heuristic ({} output chars); figures are estimates, not tokenizer counts",
        output.chars().count()
    );
    let report = json!({
        "alias": alias,
        "ttft_ms": ttft_ms,
        "total_ms": total_ms,
        "est_tokens": est_tokens,
        "decode_tok_s": decode_tok_s,
        "heuristic": "chars/4",
        "max_tokens": max_tokens,
    });
    let body = json!({
        "engine": engine.unwrap_or_else(|| "unknown".to_string()),
        "route": alias,
        "ttft_ms": ttft_ms,
        "decode_tok_s": decode_tok_s,
        "notes": "bench via strixd CLI (chars/4 token heuristic)",
        "report_json": report.to_string(),
    });
    let posted = api.post_json("/api/v1/benchmarks", &body).await?;
    if let Some(id) = posted.get("id").and_then(Value::as_str) {
        println!("posted benchmark {id}");
    }
    Ok(())
}

fn print_doctor_human(report: &DoctorReport) {
    println!(
        "strixd doctor: ok={} amd_card={}",
        report.ok,
        report.amd_card.as_deref().unwrap_or("none")
    );
    for entry in &report.checks {
        println!(
            "{} {}: {}",
            entry.status.as_str().to_uppercase(),
            entry.name,
            entry.detail
        );
    }
}

fn print_setup_plan(plan: &SetupPlan) {
    for (index, command) in plan.commands.iter().enumerate() {
        println!("{}. {}", index + 1, command.description);
        println!("   $ {}", command.argv.join(" "));
        if let Some(stdin) = &command.stdin {
            for line in stdin.lines() {
                println!("   | {line}");
            }
        }
    }
}

async fn run_setup_command(command: &SetupCommand) -> Result<()> {
    let Some((program, args)) = command.argv.split_first() else {
        bail!("setup command has empty argv");
    };
    println!("Running: {}", command.argv.join(" "));
    let mut process = TokioCommand::new(program)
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
        println!("ok: {}", command.argv.join(" "));
        Ok(())
    } else {
        bail!("command failed with {status}: {}", command.argv.join(" "));
    }
}

async fn execute_setup_plan(plan: &SetupPlan) -> Result<()> {
    let mut first_failure: Option<anyhow::Error> = None;
    for command in &plan.commands {
        if let Err(error) = run_setup_command(command).await {
            eprintln!("failed: {}: {error}", command.argv.join(" "));
            if first_failure.is_none() {
                first_failure = Some(error);
            }
        }
    }
    match first_failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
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
) -> (HashMap<String, Recipe>, HashMap<String, PathBuf>) {
    let manager = TierStoreManager::new(tier_store.clone());
    let mut recipes = HashMap::new();
    let mut model_paths = HashMap::new();
    for recipe in &catalog.recipes {
        let primary = recipe
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == "weights")
            .or_else(|| recipe.artifacts.first());
        if let Some(artifact) = primary {
            match manager.resolve_launch_path(artifact) {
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
        recipes.insert(recipe.id.clone(), recipe.clone());
    }
    (recipes, model_paths)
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
fn build_scheduler_backend(
    config: &StrixdConfig,
    routes: Vec<Route>,
    recipes: HashMap<String, Recipe>,
    model_paths: HashMap<String, PathBuf>,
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
    SchedulerBackend::with_mode_and_store_and_host_memory(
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
    )
}

/// Loads persisted `Route`s for boot. Unreadable or invalid rows
/// are skipped with a warning (one corrupt row must not brick
/// boot); a store read failure likewise yields no routes.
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
        let parsed = serde_json::from_str::<Vec<String>>(&record.recipe_ids_json)
            .map_err(|error| error.to_string())
            .and_then(|recipe_ids| {
                let route = Route {
                    alias: record.alias.clone(),
                    recipe_ids,
                };
                route.validate().map_err(|error| error.to_string())?;
                Ok(route)
            });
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

/// Boot reconciliation (S-01): persisted `Slot` rows left in a
/// live state by a previous daemon process become
/// `Failed{daemon_restart}` with pins preserved. Nothing is
/// respawned or adopted (adoption would require a prior
/// port/pid/cmdline probe). Failures warn and never block boot.
async fn reconcile_stale_slots_at_boot(store: &Store) {
    match store.reconcile_stale_slots().await {
        Ok(rows) if !rows.is_empty() => {
            let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
            warn!(
                count = rows.len(),
                slot_ids = ?ids,
                "reconciled stale slots from a previous daemon run to failed \
                 (daemon_restart); pins preserved, nothing respawned or adopted"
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

async fn run_serve(bind: &str) -> Result<()> {
    // S-01 wiring: config file (Memory Budget, Tier Store,
    // execution_mode/default_channel, catalog_path), the SQLite
    // store under the data dir, boot reconciliation of stale
    // persisted Slots, catalog recipes + derived model paths,
    // persisted Routes, and a scheduler-backed gateway honoring
    // the configured execution mode. Auth still comes from the
    // env bootstrap (`STRIXD_API_KEYS` / `STRIXD_UI_TOKEN` /
    // `STRIXD_ALLOWED_ORIGINS`), and the runners registry URL
    // from `STRIXD_RUNNERS_URL`.
    let file_config = load_config()
        .map_err(|detail| anyhow::anyhow!("invalid config (refusing to serve): {detail}"))?;
    let bind_addr: std::net::SocketAddr = bind
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid bind address {bind}: {error}"))?;
    let db_path = data_db_path().ok_or_else(|| {
        anyhow::anyhow!("cannot determine data directory: set XDG_DATA_HOME or HOME")
    })?;
    if let Some(parent) = db_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            anyhow::anyhow!("failed to create data dir {}: {error}", parent.display())
        })?;
    }
    let store = Store::connect(&db_path).await.map_err(|error| {
        anyhow::anyhow!("failed to open store at {}: {error}", db_path.display())
    })?;
    reconcile_stale_slots_at_boot(&store).await;
    prune_audit_at_boot(&store).await;
    // A configured catalog path must load: silently serving an
    // empty catalog would hide an operator misconfiguration.
    let catalog = match &file_config.catalog_path {
        Some(path) => Some(RecipeCatalog::load_from_path(path).map_err(|error| {
            anyhow::anyhow!("failed to load catalog at {}: {error}", path.display())
        })?),
        None => None,
    };
    let (recipes, model_paths) = catalog.as_ref().map_or_else(
        || (HashMap::new(), HashMap::new()),
        |catalog| {
            info!(count = catalog.recipes.len(), "loaded recipe catalog");
            catalog_maps(catalog, &file_config.tier_store)
        },
    );
    let routes = persisted_routes(&store).await;
    let backend = Arc::new(build_scheduler_backend(
        &file_config,
        routes.clone(),
        recipes,
        model_paths,
        Some(store.clone()),
    ));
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
    .with_config(file_config)
    .with_runners_url(runners_url)
    .with_origin_policy(env_config.allowed_origins);
    info!(bind = %bind_addr, store = %db_path.display(), "starting strixd gateway");
    strixd_gateway::serve(state).await?;
    Ok(())
}

fn run_doctor(json: bool) -> Result<()> {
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
    let mut report = strixd_sysfs::doctor(
        Path::new("/sys"),
        Path::new("/dev"),
        Path::new("/opt"),
        Path::new("/proc/self/status"),
        Path::new("/etc/group"),
        &path_dirs,
        cfg.tier_store.nvme_tier_dir.as_deref(),
    );
    if let Some(detail) = config_error {
        report.checks.push(strixd_sysfs::DoctorCheck {
            name: "config".to_owned(),
            status: strixd_sysfs::DoctorStatus::Fail,
            detail: format!("invalid config (using defaults): {detail}"),
        });
        report.ok = false;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_doctor_human(&report);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Serve { bind } => run_serve(&bind).await?,
        Command::Doctor { json } => run_doctor(json)?,
        Command::Setup { apply } => {
            let user = std::env::var("USER").unwrap_or_default();
            // Resolve the target account BEFORE any host change: the
            // dry-run keeps the `<user>` placeholder, but `--apply`
            // never runs tee/modprobe ahead of a doomed usermod.
            if apply && user.trim().is_empty() {
                bail!(
                    "--apply requires a target account: set USER (dry-run shows the placeholder plan)"
                );
            }
            let plan = strixd_sysfs::setup_plan(&user);
            print_setup_plan(&plan);
            if apply {
                println!("--apply: executing the commands printed above");
                execute_setup_plan(&plan).await?;
            } else {
                println!("dry-run: re-run with --apply to execute these exact commands");
            }
        }
        Command::Models => {
            let api = ApiClient::new(&cli.api_url, resolve_token(cli.token.as_deref()));
            print_json(&api.get_json("/v1/models").await?)?;
        }
        Command::Runners { channel, engine } => {
            let api = ApiClient::new(&cli.api_url, resolve_token(cli.token.as_deref()));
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
            let api = ApiClient::new(&cli.api_url, resolve_token(cli.token.as_deref()));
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
            let api = ApiClient::new(&cli.api_url, resolve_token(cli.token.as_deref()));
            match command {
                RoutesCommand::List => {
                    print_json(&api.get_json("/api/v1/routes").await?)?;
                }
                RoutesCommand::Create { alias, recipes } => {
                    let body = json!({ "alias": alias, "recipe_ids": recipes });
                    print_json(&api.post_json("/api/v1/routes", &body).await?)?;
                }
            }
        }
        Command::Bench {
            alias,
            prompt,
            engine,
            max_tokens,
        } => {
            let api = ApiClient::new(&cli.api_url, resolve_token(cli.token.as_deref()));
            run_bench(&api, &alias, prompt, engine, max_tokens).await?;
        }
    }
    Ok(())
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
    fn data_db_path_prefers_xdg_then_home() {
        let xdg = OsString::from("/xdg-data");
        let home = OsString::from("/home/tester");
        assert_eq!(
            data_db_path_from(Some(&xdg), Some(&home)),
            Some(PathBuf::from("/xdg-data/strixd/strixd.db"))
        );
        assert_eq!(
            data_db_path_from(None, Some(&home)),
            Some(PathBuf::from("/home/tester/.local/share/strixd/strixd.db"))
        );
        assert_eq!(data_db_path_from(None, None), None);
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
      "context_length": 32768,
      "engine": "llama-cpp",
      "id": "recipes/test",
      "launch": {"extra_args": []},
      "memory": {"estimated_ram_gib": 1.0, "min_host_ram_gib": 32},
      "name": "Test Recipe",
      "schema": "strixd.recipe.v1"
    }
  ],
  "schema": "strixd.catalog.v1"
}"#;

    #[test]
    fn catalog_maps_and_backend_honor_config() {
        let dir = unique_temp_dir("catalog-maps");
        let model_dir = dir.join("models");
        std::fs::write(dir.join("catalog.json"), FIXTURE_CATALOG_JSON).expect("write catalog");
        // Directory form: catalog_path points at the catalog dir.
        let catalog = RecipeCatalog::load_from_path(&dir).expect("load catalog from directory");
        let tier_store = TierStore {
            model_dir: model_dir.clone(),
            nvme_tier_dir: None,
        };
        let (recipes, model_paths) = catalog_maps(&catalog, &tier_store);
        assert!(recipes.contains_key("recipes/test"));
        let model_path = model_paths
            .get("recipes/test")
            .expect("model path derived from primary artifact");
        assert_eq!(
            model_path.parent(),
            Some(
                std::fs::canonicalize(&model_dir)
                    .expect("canonical model dir")
                    .as_path()
            )
        );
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
        let backend = build_scheduler_backend(&config, Vec::new(), recipes, model_paths, None);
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
      "context_length": 1048576,
      "engine": "libosmos",
      "id": "libosmos/pack-fixture",
      "launch": {"extra_args": ["--dflash2"]},
      "memory": {"estimated_ram_gib": 23.1, "min_host_ram_gib": 32},
      "name": "Pack Fixture",
      "schema": "strixd.recipe.v1"
    }
  ],
  "schema": "strixd.catalog.v1"
}"#,
        )
        .expect("pack catalog");
        let tier_store = TierStore {
            model_dir: model_dir.clone(),
            nvme_tier_dir: None,
        };
        let (_recipes, model_paths) = catalog_maps(&catalog, &tier_store);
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
                recipe_ids: vec!["recipes/test".to_string()],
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
}
