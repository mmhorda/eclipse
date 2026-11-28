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
    /// Use a profile: its config overlay, its own sessions, its own plugins
    #[arg(long, env = "RUST_AGENT_PROFILE")]
    profile: Option<String>,
}

/// The dashboard is plain HTTP behind a single shared token, so it only binds to
/// loopback addresses.
fn bind_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let ip: IpAddr = if host == "localhost" {
        IpAddr::from([127, 0, 0, 1])
    } else {
        host.parse()
            .with_context(|| format!("invalid host {host:?}"))?
    };
    if !ip.is_loopback() {
        bail!("refusing to bind to non-loopback address {ip}: the dashboard is plain HTTP and loopback-only");
    }
    Ok(SocketAddr::new(ip, port))
}

/// Shorter tokens are guessable; `config init` issues 64 hex characters.
const MIN_TOKEN_LEN: usize = 16;

fn auth_token(cfg: &Config) -> Result<String> {
    match cfg.web.auth_token.as_deref().map(str::trim) {
        Some(t) if t.len() >= MIN_TOKEN_LEN => Ok(t.to_string()),
        Some(_) => bail!(
            "web.auth_token is too short (need at least {MIN_TOKEN_LEN} characters); \
             run `rust-agent config init --force` to generate a new config with a random token"
        ),
        None => bail!(
            "web.auth_token is not set, and the dashboard will not start without a login \
             token; run `rust-agent config init` (add --force to replace an existing config) \
             or set auth_token under [web]"
        ),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let cfg = Config::load_with_profile(
        args.config.as_deref(),
        args.profile.as_deref(),
        &process_env,
    )?;
    let token = auth_token(&cfg)?;
    let addr = bind_addr(
        args.host.as_deref().unwrap_or(&cfg.web.host),
        args.port.unwrap_or(cfg.web.port),
    )?;

    let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
    let (agent, config_error) = match Agent::from_config(&cfg) {
        Ok(a) => {
            for problem in &a.plugins().problems {
                eprintln!("plugin: {problem}");
            }
            (Some(Arc::new(a)), None)
        }
        Err(e) => {
            eprintln!("warning: {e}; chat is disabled until the config is fixed");
            (None, Some(e.to_string()))
        }
    };
    let state = Arc::new(AppState::new(
        agent,
        store,
        cfg.provider.model.clone(),
        config_error,
        token,
    ));

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind {addr}"))?;
    println!(
        "rust-agent dashboard on http://{} (sign in with web.auth_token from your config)",
        listener.local_addr()?
    );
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

    #[test]
    fn startup_requires_a_long_enough_token() {
        let mut cfg = Config::default();
        let err = auth_token(&cfg).unwrap_err().to_string();
        assert!(err.contains("auth_token") && err.contains("config init"));
        cfg.web.auth_token = Some("short".into());
        assert!(auth_token(&cfg)
            .unwrap_err()
            .to_string()
            .contains("too short"));
        cfg.web.auth_token = Some(" 0123456789abcdef0123 ".into());
        assert_eq!(auth_token(&cfg).unwrap(), "0123456789abcdef0123");
    }
}
