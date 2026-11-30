mod app;

use anyhow::{bail, Context, Result};
use app::{router, AppState};
use clap::Parser;
use eclipse_core::config::{process_env, Config};
use eclipse_core::runtime::Agent;
use eclipse_core::session::SessionStore;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "eclipse-web",
    version,
    about = "Local web dashboard for eclipse"
)]
struct Args {
    /// Path to config file (default: $XDG_CONFIG_HOME/eclipse/config.toml)
    #[arg(long, env = "ECLIPSE_CONFIG")]
    config: Option<PathBuf>,
    /// Override web.host (must be a loopback address)
    #[arg(long)]
    host: Option<String>,
    /// Override web.port
    #[arg(long)]
    port: Option<u16>,
    /// Use a profile: its config overlay, its own sessions, its own plugins
    #[arg(long, env = "ECLIPSE_PROFILE")]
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

/// A year. A login that outlives the process is pointless — sessions live in memory — and a
/// typo like `session_ttl_hours = 999999` should not mint a cookie that never expires.
const MAX_TTL_HOURS: u64 = 24 * 365;

/// The config the dashboard serves: `[web] default_profile` decides which profile when the
/// command line names none, resolved by loading again with it named so the overlay, session
/// directories and plugins are exactly what a `--profile` run would get. An explicit
/// `--profile`/`ECLIPSE_PROFILE` always wins.
fn dashboard_config(
    path: Option<&std::path::Path>,
    profile: Option<&str>,
    env: eclipse_core::config::EnvFn<'_>,
) -> Result<Config> {
    let cfg = Config::load_with_profile(path, profile, env)?;
    match (cfg.profile.as_deref(), cfg.web.default_profile.clone()) {
        (None, Some(wanted)) => Ok(Config::load_with_profile(path, Some(&wanted), env)?),
        _ => Ok(cfg),
    }
}

fn auth_token(cfg: &Config) -> Result<String> {
    match cfg.web.auth_token.as_deref().map(str::trim) {
        Some(t) if t.len() >= MIN_TOKEN_LEN => Ok(t.to_string()),
        Some(_) => bail!(
            "web.auth_token is too short (need at least {MIN_TOKEN_LEN} characters); \
             run `eclipse config init --force` to generate a new config with a random token"
        ),
        None => bail!(
            "web.auth_token is not set, and the dashboard will not start without a login \
             token; run `eclipse config init` (add --force to replace an existing config) \
             or set auth_token under [web]"
        ),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let cfg = dashboard_config(
        args.config.as_deref(),
        args.profile.as_deref(),
        &process_env,
    )?;
    let token = auth_token(&cfg)?;
    // `0` means "unset" rather than "expire at once", which would be a dashboard nobody can
    // stay signed in to.
    let ttl_hours = match cfg.web.session_ttl_hours {
        0 => eclipse_core::config::DEFAULT_SESSION_TTL_HOURS,
        h => h.min(MAX_TTL_HOURS),
    };
    let login_ttl = std::time::Duration::from_secs(ttl_hours * 60 * 60);
    let addr = bind_addr(
        args.host.as_deref().unwrap_or(&cfg.web.host),
        args.port.unwrap_or(cfg.web.port),
    )?;

    let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
    let mut model_name = cfg.provider.model.clone();
    // One long-lived process serves every run, so the hooks' report is said once, not once per
    // run: the same sentence for each prompt would teach whoever reads stderr to skip it.
    let (agent, config_error) = match Agent::from_config_reporting(
        &cfg,
        &process_env,
        eclipse_core::hooks::Reporting::stderr_once_per_process(),
    ) {
        Ok(a) => {
            for problem in &a.plugins().problems {
                eprintln!("plugin: {problem}");
            }
            // `[provider]` may be absent when `fallback` names routes: show the first route's model.
            if let Some(first) = a.route_infos().into_iter().next() {
                model_name = first.model;
            }
            // One probe for the life of the process: without a window `compact_at` has no share
            // to take, and a long conversation in the browser would never be compacted while the
            // same conversation in the terminal would be. Capped at 2 s and best effort, so a
            // server that is down costs startup one timeout and nothing else.
            a.probe_advertised_window(&cfg, std::time::Duration::from_secs(2))
                .await;
            (Some(Arc::new(a)), None)
        }
        Err(e) => {
            eprintln!("warning: {e}; chat is disabled until the config is fixed");
            (None, Some(e.to_string()))
        }
    };
    let cron_root = eclipse_core::config::home_root(&process_env);
    let mut state = AppState::new(agent, store, model_name, config_error, token, login_ttl)
        // The settings page reads and writes this file, so the process has to say which one
        // it was started with — including the overlay, which is where a profile's writes go.
        .with_config_path(
            args.config
                .clone()
                .or_else(|| eclipse_core::config::config_path(&process_env)),
            // The profile actually served: `default_profile` may have chosen it, and a write
            // belongs in the overlay of the profile whose settings the page is showing.
            Some(cfg.profile_name().to_string()).filter(|p| p != "default"),
        );
    if let Some(root) = cron_root {
        // The cron state the health check reads.
        state = state.with_cron_root(root);
    }
    let state = Arc::new(state);

    // Probe the provider once a minute so /healthz stays a read, never a slow request.
    if let Some(agent) = state.agent.clone() {
        let cfg = cfg.clone();
        let probe_state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                interval.tick().await;
                let (model, endpoint) = match agent.route_infos().into_iter().next() {
                    Some(r) => (r.model, r.endpoint),
                    None => (cfg.provider.model.clone(), cfg.provider.base_url.clone()),
                };
                let reachable = eclipse_core::provider::advertised_context_window(
                    &endpoint,
                    cfg.provider.api_key.as_deref(),
                    &model,
                    std::time::Duration::from_secs(2),
                )
                .await
                .is_some();
                *probe_state
                    .model_probe
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) =
                    Some((std::time::Instant::now(), reachable));
            }
        });
    }

    // The scheduled upgrade check: log what it found, never install it. A version change is a
    // decision, and the gateway is not the place to make it.
    if cfg.gateway.check_interval_hours > 0 {
        let interval = std::time::Duration::from_secs(cfg.gateway.check_interval_hours * 3600);
        let eclipse_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("eclipse")))
            .unwrap_or_else(|| std::path::PathBuf::from("eclipse"));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let bin = eclipse_bin.clone();
                let out = tokio::task::spawn_blocking(move || {
                    std::process::Command::new(bin)
                        .args(["upgrade", "--check"])
                        .output()
                })
                .await;
                match out {
                    Ok(Ok(o)) => {
                        let stdout = String::from_utf8_lossy(&o.stdout);
                        let stderr = String::from_utf8_lossy(&o.stderr);
                        eprintln!(
                            "[upgrade] {} (exit {}) {}",
                            if o.status.success() {
                                "current"
                            } else {
                                "behind"
                            },
                            o.status
                                .code()
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| "?".into()),
                            stdout.trim()
                        );
                        if !stderr.trim().is_empty() && !o.status.success() {
                            eprintln!("[upgrade] {}", stderr.trim());
                        }
                    }
                    Ok(Err(e)) => eprintln!("[upgrade] could not run: {e}"),
                    Err(e) => eprintln!("[upgrade] task failed: {e}"),
                }
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind {addr}"))?;
    println!(
        "eclipse dashboard on http://{} (sign in with web.auth_token from your config)",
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

    /// A temp home whose base config names `default_profile = "work"`, with the overlay that
    /// profile carries. Returns the config path and the env closure's input.
    fn home_with_default_profile() -> (tempfile::TempDir, std::path::PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".eclipse");
        std::fs::create_dir_all(dir.join("profiles/work")).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(
            &cfg,
            "[provider]\nbase_url = \"http://x/v1\"\nmodel = \"base-model\"\n\
             [web]\ndefault_profile = \"work\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("profiles/work/config.toml"),
            "[provider]\nmodel = \"work-model\"\n",
        )
        .unwrap();
        (home, cfg)
    }

    #[test]
    fn default_profile_decides_when_the_command_line_names_none() {
        let (home, cfg) = home_with_default_profile();
        let env = |k: &str| match k {
            "HOME" => Some(home.path().to_string_lossy().into_owned()),
            _ => None,
        };
        let loaded = dashboard_config(Some(&cfg), None, &env).unwrap();
        assert_eq!(loaded.profile.as_deref(), Some("work"));
        assert_eq!(loaded.provider.model, "work-model", "the overlay applied");
    }

    #[test]
    fn an_explicit_profile_beats_the_configured_default() {
        let (home, cfg) = home_with_default_profile();
        let env = |k: &str| match k {
            "HOME" => Some(home.path().to_string_lossy().into_owned()),
            _ => None,
        };
        let loaded = dashboard_config(Some(&cfg), Some("default"), &env).unwrap();
        assert_eq!(loaded.profile.as_deref(), Some("default"));
        assert_eq!(
            loaded.provider.model, "base-model",
            "no overlay was applied"
        );
    }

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
