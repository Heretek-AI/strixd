use anyhow::Result;
use clap::{Parser, Subcommand};
use strixd_core::StrixdConfig;
use tokio::net::TcpListener;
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
    /// Inspect Strix Halo host readiness (TTM, `ROCm`, GPU groups, `NVMe`).
    Doctor,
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
            let listener = TcpListener::bind(&cfg.bind_addr).await?;
            info!(bind = %cfg.bind_addr, "starting strixd gateway");
            axum::serve(listener, strixd_gateway::build_router()).await?;
        }
        Command::Doctor => {
            println!("strixd doctor: scaffold ready (full Strix Halo checks implemented in M3)");
        }
    }
    Ok(())
}
