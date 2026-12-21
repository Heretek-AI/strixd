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
use strixd_core::StrixdConfig;
use strixd_gateway::{GatewayState, SchedulerBackend};
use strixd_store::Store;
use strixd_sysfs::{DoctorReport, SetupCommand, SetupPlan};
use tokio::io::AsyncWriteExt;
use tokio::process::Command as TokioCommand;
use tracing::info;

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
    /// Create a runtime `Route` (in-memory only; resets on restart).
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

async fn run_serve(bind: &str) -> Result<()> {
    // Full M9 wiring: config file (memory budget, Tier
    // Store), the SQLite store under the data dir, and a
    // scheduler-backed gateway. Recipes/model paths are
    // not loaded yet (empty catalog: routes are created
    // at runtime via the management API and reset on
    // restart) — catalog loading lands with the later
    // milestones. Auth still comes from the env bootstrap
    // (`STRIXD_API_KEYS` / `STRIXD_UI_TOKEN`), and the
    // runners registry URL from `STRIXD_RUNNERS_URL`.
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
    let backend = Arc::new(SchedulerBackend::new(
        file_config.memory_budget,
        Arc::new(|engine| strixd_runtime::adapter_for(engine)),
        Vec::new(),
        HashMap::new(),
        HashMap::new(),
    ));
    let env_config = strixd_gateway::env_gateway_config(bind_addr);
    let runners_url = std::env::var("STRIXD_RUNNERS_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    let state = GatewayState::with_store(
        Vec::new(),
        env_config.api_keys,
        env_config.ui_token,
        bind_addr,
        backend,
        Some(store),
    )
    .map_err(|error| anyhow::anyhow!("gateway config: {error}"))?
    .with_config(file_config)
    .with_runners_url(runners_url);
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
}
