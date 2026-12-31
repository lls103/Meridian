//! kb-mcp-rs CLI entrypoint supporting Streamable HTTP (server) and stdio (local).

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use tracing::info;
use tracing_subscriber::EnvFilter;

use kb_mcp_rs::auth::AgentIdentity;
use kb_mcp_rs::config::load_config;
use kb_mcp_rs::mcp::{build_router, run_stdio};
use kb_mcp_rs::store::KBManager;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Transport {
    Http,
    Stdio,
}

#[derive(Debug, Parser)]
#[command(name = "kb-mcp-rs", about = "High-performance GitLab KB MCP server in Rust")]
struct Cli {
    #[arg(long, env = "KB_CONFIG", default_value = "repos.yaml")]
    config: PathBuf,
    #[arg(long, value_enum, default_value_t = Transport::Http)]
    transport: Transport,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    port: Option<u16>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let config = load_config(Some(&cli.config))?;
    let host = cli.host.unwrap_or_else(|| config.host.clone());
    let port = cli.port.unwrap_or(config.port);

    let manager = Arc::new(KBManager::new(config)?);

    match cli.transport {
        Transport::Stdio => {
            let name = env::var("KB_DEFAULT_AGENT")
                .unwrap_or_else(|_| "local".to_string())
                .trim()
                .to_ascii_lowercase();
            let agent = AgentIdentity {
                email: format!("{name}@kb.local"),
                name,
            };
            run_stdio(manager, agent).await?;
        }
        Transport::Http => {
            let app = build_router(manager);
            let addr: SocketAddr = format!("{host}:{port}").parse()?;
            info!(%addr, "kb-mcp-rs Streamable HTTP server listening");
            let listener = tokio::net::TcpListener::bind(addr).await?;
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await?;
        }
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
