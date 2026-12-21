use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use strixd_core::StrixdConfig;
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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Serve { bind } => {
            let cfg = StrixdConfig {
                bind_addr: bind,
                ..StrixdConfig::default()
            };
            let bind_addr: std::net::SocketAddr = cfg.bind_addr.parse().map_err(|error| {
                anyhow::anyhow!("invalid bind address {}: {error}", cfg.bind_addr)
            })?;
            // M7 env bootstrap: STRIXD_API_KEYS (comma-separated
            // plaintext, hashed at load) and STRIXD_UI_TOKEN seed
            // gateway auth. Store-backed keys land in M9.
            let state = strixd_gateway::env_state(bind_addr)
                .map_err(|error| anyhow::anyhow!("gateway config: {error}"))?;
            info!(bind = %cfg.bind_addr, "starting strixd gateway");
            strixd_gateway::serve(state).await?;
        }
        Command::Doctor { json } => {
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
        }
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
    }
    Ok(())
}
