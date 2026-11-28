mod app;

use agent_core::config::{process_env, Config};
use agent_core::runtime::Agent;
use agent_core::session::SessionStore;
use anyhow::{bail, Context, Result};
use app::{router, AppState};
use clap::Parser;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "rust-agent-web",
    version,
    about = "Local web dashboard for rust-agent"
)]
struct Args {
    /// Path to config file (default: $XDG_CONFIG_HOME/rust-agent/config.toml)
    #[arg(long, env = "RUST_AGENT_CONFIG")]
    config: Option<PathBuf>,
    /// Override web.host (must be a loopback address)
    #[arg(long)]
    host: Option<String>,
    /// Override web.port
    #[arg(long)]
    port: Option<u16>,
}

/// The dashboard has no authentication yet, so it only binds to loopback addresses.
fn bind_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let ip: IpAddr = if host == "localhost" {
        IpAddr::from([127, 0, 0, 1])
    } else {
        host.parse()
            .with_context(|| format!("invalid host {host:?}"))?
    };
    if !ip.is_loopback() {
        bail!("refusing to bind to non-loopback address {ip}: the dashboard has no authentication");
    }
    Ok(SocketAddr::new(ip, port))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let cfg = Config::load(args.config.as_deref())?;
    let addr = bind_addr(
        args.host.as_deref().unwrap_or(&cfg.web.host),
        args.port.unwrap_or(cfg.web.port),
    )?;

    let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
    let (agent, config_error) = match Agent::from_config(&cfg) {
        Ok(a) => (Some(Arc::new(a)), None),
        Err(e) => {
            eprintln!("warning: {e}; chat is disabled until the config is fixed");
            (None, Some(e.to_string()))
        }
    };
    let state = Arc::new(AppState {
        agent,
        store,
        model: cfg.provider.model.clone(),
        config_error,
    });

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind {addr}"))?;
    println!("rust-agent dashboard on http://{}", listener.local_addr()?);
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_binds_are_allowed() {
        assert!(bind_addr("127.0.0.1", 1).is_ok());
        assert!(bind_addr("localhost", 1).is_ok());
        assert!(bind_addr("::1", 1).is_ok());
        assert!(bind_addr("0.0.0.0", 1).is_err());
        assert!(bind_addr("192.168.1.5", 1).is_err());
        assert!(bind_addr("nonsense", 1).is_err());
    }
}
