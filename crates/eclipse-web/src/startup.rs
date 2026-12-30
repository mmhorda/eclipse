//! Startup shared by both binaries: the dashboard (`eclipse-web`) and the gateway
//! (`eclipse-gateway`, which serves the same dashboard plus the `/v1` API and the scheduled
//! upgrade check).
//!
//! Nothing here decides *what* to serve — only what config to load, which port to bind and
//! what state the router gets. The routers are the binaries' business.

use crate::app::{AppState, Shared};
use anyhow::{bail, Context, Result};
use eclipse_core::config::{process_env, Config};
use eclipse_core::runtime::Agent;
use eclipse_core::session::SessionStore;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

/// Shorter tokens are guessable; `config init` issues 64 hex characters (`token::generate` is 32
/// random bytes in hex), so this floor only ever bites a token typed by hand.
///
/// 32 is Hermes's number — its dashboard session-token provider warns below
/// `len(token) < 32` — and it is the strictest of the two tools in the house (Pi ships no
/// dashboard and so has no floor to copy). Hermes warns at that length; this refuses, because a
/// dashboard that will not start tells you before the browser does.
pub const MIN_TOKEN_LEN: usize = 32;

/// A year. A login that outlives the process is pointless — sessions live in memory — and a
/// typo like `session_ttl_hours = 999999` should not mint a cookie that never expires.
pub const MAX_TTL_HOURS: u64 = 24 * 365;

/// What the command line said. Both binaries take the same flags.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub config: Option<PathBuf>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub profile: Option<String>,
}

/// Everything a server needs before it can serve.
pub struct Prepared {
    pub cfg: Config,
    pub state: Shared,
    pub addr: SocketAddr,
    /// `#2204`: bound in [`prepare`], before the binaries spend the maintenance marker or start a
    /// Telegram poller, a schedule or the `/loop` sweeper. A second instance now fails here, on the
    /// port, instead of competing with the first for a few seconds before `serve` gave up.
    pub listener: tokio::net::TcpListener,
}

/// The config the dashboard serves: `[web] default_profile` decides which profile when the
/// command line names none, resolved by loading again with it named so the overlay, session
/// directories and plugins are exactly what a `--profile` run would get. An explicit
/// `--profile`/`ECLIPSE_PROFILE` always wins.
pub fn dashboard_config(
    path: Option<&std::path::Path>,
    profile: Option<&str>,
    env: eclipse_core::config::EnvFn<'_>,
) -> Result<Config> {
    let cfg = Config::load_with_profile(path, profile, env)?;
    // Asked of the *argument*, not of the loaded config: `default` names the base config, so an
    // explicit `--profile default` arrives here as `profile: None` — and letting `default_profile`
    // fill that in made the configured default beat the flag (#544). `ECLIPSE_PROFILE` always won
    // here too, so it is asked the same way.
    let named = profile.map(str::trim).is_some_and(|p| !p.is_empty())
        || env("ECLIPSE_PROFILE").is_some_and(|p| !p.trim().is_empty());
    if named {
        return Ok(cfg);
    }
    match (cfg.profile.as_deref(), cfg.web.default_profile.clone()) {
        (None, Some(wanted)) => Ok(Config::load_with_profile(path, Some(&wanted), env)?),
        _ => Ok(cfg),
    }
}

/// The login token the dashboard and the API share: one secret, no second credential to keep.
pub fn auth_token(cfg: &Config) -> Result<String> {
    match cfg
        .web
        .auth_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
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

/// The dashboard is plain HTTP behind a single shared token, so it only binds to
/// loopback addresses.
pub fn bind_addr(host: &str, port: u16) -> Result<SocketAddr> {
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

/// Who may sign in (`#266`): a username and a password hash from `.env`, or — on an install that
/// has no hash yet — the shared token, which keeps working until `eclipse web passwd` runs.
///
/// The lookup order is the config loader's: a real environment variable beats `.env`, so exporting
/// one to try something appears to work, exactly as `${ECLIPSE_WEB_AUTH_TOKEN}` does for the token.
/// A hash that does not parse refuses to start: quietly falling back to the token would be a
/// security decision taken by a typo.
pub fn credentials(cfg: &Config) -> Result<eclipse_core::auth::Credentials> {
    eclipse_core::auth::Credentials::resolve(|name| {
        process_env(name).or_else(|| cfg.dotenv.values.get(name).cloned())
    })
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Ask the endpoint what the model can hold, on a task of its own (`#2152`).
///
/// Best effort, bounded, and detached: startup has nothing to do with the answer, and a provider
/// that is down or merely slow must not hold the listener shut. The window is read per frame and
/// per request, so an answer that arrives a second later is picked up by whatever draws next; an
/// answer that never arrives leaves it unknown, which is what a window nobody stated is.
fn probe_window_in_background(agent: Arc<Agent>, cfg: Config) {
    tokio::spawn(async move {
        agent
            .probe_advertised_window(&cfg, std::time::Duration::from_secs(2))
            .await;
    });
}

/// Bind the listener the process will serve on.
///
/// `#2204`: this used to happen inside [`serve`], after the binaries had already consumed the
/// one-shot maintenance announcement, started the Telegram pollers and launched the schedules —
/// so an instance that lost the port race did all of that and then exited. Bound while `prepare`
/// still has nothing to lose, the loser stops at the port.
pub async fn bind_listener(addr: SocketAddr) -> Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind {addr}"))
}

/// Load the config, build the agent and the store, decide the address, and take the port.
/// Shared by the dashboard and the gateway so the two can never disagree about what a profile
/// means.
pub async fn prepare(opts: &Options) -> Result<Prepared> {
    let cfg = dashboard_config(
        opts.config.as_deref(),
        opts.profile.as_deref(),
        &process_env,
    )?;
    let token = auth_token(&cfg)?;
    let credentials = credentials(&cfg)?;
    let ttl_hours = match cfg.web.session_ttl_hours {
        0 => eclipse_core::config::DEFAULT_SESSION_TTL_HOURS,
        h => h.min(MAX_TTL_HOURS),
    };
    let login_ttl = std::time::Duration::from_secs(ttl_hours * 60 * 60);
    let addr = bind_addr(
        opts.host.as_deref().unwrap_or(&cfg.web.host),
        opts.port.unwrap_or(cfg.web.port),
    )?;
    // `#2204`: the port is taken first, while nothing has been started and nothing spent. A second
    // instance then stops here instead of consuming the maintenance marker and launching its own
    // pollers and schedules only to exit on `cannot bind`.
    let listener = bind_listener(addr).await?;

    let sessions_dir = cfg.sessions_dir(&process_env)?;
    let store = SessionStore::new(sessions_dir.clone())
        // `#2994`: the project this gateway serves, so its sessions record which one they belong
        // to — the same canonical root the file tools are confined to.
        .in_workspace(Some(cfg.workspace_root(&process_env)));
    // `#2408`: clear lock files whose holder died, once at startup — a restart or an upgrade
    // leaves the previous process's in-flight locks behind, and the count is reported back
    // (`#2409`) to the chat that asked for the maintenance.
    let swept = eclipse_core::session::sweep_stale_locks(&sessions_dir);
    // Recorded in the plain state directory: that is where `announce_maintenance` reads it on
    // the way up, also for a profiled gateway.
    if let Some(state) = eclipse_core::config::state_dir(&process_env) {
        eclipse_core::maintenance::record_sweep(&state, swept, eclipse_core::maintenance::now());
    }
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
            //
            // `#2152`: it runs on its own task. Awaited here it stood between `prepare` and
            // `serve`'s `bind`, so a dead or merely slow endpoint kept `/healthz` — the one route
            // that exists to say "I am up" — from answering for two seconds. Nothing the window
            // feeds is needed to serve: the store, the agent and the router are all built.
            let a = Arc::new(a);
            probe_window_in_background(Arc::clone(&a), cfg.clone());
            (Some(a), None)
        }
        Err(e) => {
            eprintln!("warning: {e}; chat is disabled until the config is fixed");
            (None, Some(e.to_string()))
        }
    };
    // `AppState::new` wraps the live runtime (agent, bots, model name, config error) in a single
    // `RwLock`. A later dashboard write to a `NextRun` setting or to `/api/routes*` rebuilds that
    // runtime without re-probing the advertised window (which stays a startup cost) and swaps it
    // atomically so "the next run uses it" means the next message, not the next process.
    let mut state = AppState::new(agent, store, model_name, config_error, token, login_ttl)
        .with_credentials(credentials)
        // `#509`: one agent per declared bot. A bot's declaration is read with the same config the
        // rest of the process runs on — same provider, same store, same permissions — so a bot
        // differs in its instructions, its memory file and its skills and in nothing else.
        .with_bots(&cfg, &process_env)
        // `#813`: the header's terminal button, and the socket behind it. Off unless the file
        // asks; read here because it is a `[web]` key and every one of those is a startup read.
        .with_terminal(&cfg, &process_env)
        // The settings page reads and writes this file, so the process has to say which one
        // it was started with — including the overlay, which is where a profile's writes go.
        .with_config_path(
            opts.config
                .clone()
                .or_else(|| eclipse_core::config::config_path(&process_env)),
            // The profile actually served: `default_profile` may have chosen it, and a write
            // belongs in the overlay of the profile whose settings the page is showing.
            Some(cfg.profile_name().to_string()).filter(|p| p != "default"),
        )
        // `#571`: a path that came from `--config` is the file a write lands in, as it is for
        // `config set`; a path this process defaulted to is not, and then the profile decides.
        .with_config_targets(
            opts.config.is_some(),
            eclipse_core::config::home_root(&process_env),
        );
    if let Some(root) = eclipse_core::config::home_root(&process_env) {
        // The cron state the health check reads.
        state = state.with_cron_root(root);
    }
    // The install marker and the update cache live in the plain state directory, never a
    // profile's: an install belongs to the machine user. A read only — the gateway's schedule
    // is what asks the repository.
    if let Some(dir) = eclipse_core::config::state_dir(&process_env) {
        state.update = Some(eclipse_core::update::Watch::at(dir.clone(), &cfg.update));
        // `#713`: the background registry reads the same state directory `/bg` writes to.
        state = state.with_task_root(dir);
    }
    // `#1324`: the address this process serves, so `/api/status` can name its own endpoints
    // without a second copy of `bind_addr`'s rule. The dashboard and the gateway both arrive here,
    // so the row on the page and the banner in the journal cannot disagree about where it is.
    state.life().set_url(format!("http://{addr}/"));
    Ok(Prepared {
        cfg,
        state: Arc::new(state),
        addr,
        listener,
    })
}

/// Bind and serve until Ctrl-C. The router is the caller's: the dashboard passes the
/// dashboard router, the gateway passes the dashboard router with the API merged on.
///
/// `#2275`: it also does not return until the `/loop` and `/goal` turns the sweeper had in flight
/// have ended. A stop is not a crash on the HTTP side alone.
pub async fn serve(prepared: Prepared, router: axum::Router, banner: &str) -> Result<()> {
    // `#173`: a loop started from the browser belongs to this process, not to the tab. The
    // sweeper is started with the server and lives as long as it does, which is what makes
    // `/loop` here a timer rather than a promise the window has to keep open.
    //
    // `#2275`: the handle is kept, not dropped on the floor. The turns it fires are tasks on this
    // runtime, and this function returning is what ends them.
    let sweeper = crate::loops_gateway::spawn(prepared.state.clone());
    let stop = sweeper.stopper();
    // `#2204`: bound by `prepare`, before the pollers and the marker — not here, where a second
    // instance had already done both before learning the port was taken.
    let listener = prepared.listener;
    println!("{} on http://{}", banner, listener.local_addr()?);
    let served = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // `#2275`: the clock stops with the signal, not with the last connection. A browser tab
            // holding an SSE stream open drains for as long as it likes, and `/loop` and `/goal`
            // turns must not keep arriving in a process that is on its way out.
            let _ = stop.send(true);
        })
        .await;
    // `#2275`: the HTTP side draining is not the process being done. A turn was spawned by the
    // sweeper and nothing awaited it, so returning here dropped the runtime — and the turn — mid
    // run: no `RunScope` cleanup, no tool process groups reaped, no session write, which is the
    // exact loss `shutdown_signal` exists to prevent. Drained before the error is even looked at,
    // so a failed `serve` still lets its turns finish.
    sweeper.drain().await;
    served?;
    Ok(())
}

/// Resolve when the process is asked to stop, so the server drains instead of dying.
///
/// `SIGINT` was the only arm (`#425`). `systemctl stop`, `docker stop` and a `kill` all send
/// `SIGTERM`, and a process with no handler for it is terminated immediately — an in-flight run
/// loses its `RunScope` cleanup, its tool process groups and its session write, and the operator
/// sees a clean stop that left the state directory mid-turn.
async fn shutdown_signal() {
    // On a platform without unix signals there is nothing to listen for beyond Ctrl-C.
    let signalled = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            match signal(SignalKind::terminate()) {
                Ok(mut term) => {
                    term.recv().await;
                }
                Err(e) => {
                    eprintln!("cannot listen for SIGTERM ({e}); Ctrl-C still stops the server");
                    std::future::pending::<()>().await;
                }
            }
        }
        #[cfg(not(unix))]
        std::future::pending::<()>().await;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = signalled => {}
    }
    // Straight to stderr: the point of the message is that a stop is not a crash, and a log line
    // through the usual sink is the one thing that may not have been flushed yet.
    eprintln!("stopping: no new requests, in-flight runs are draining");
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
        // `default` is the base config, so the answer is "no profile" — and the flag still wins:
        // the configured `work` does not fill the gap (#544).
        assert_eq!(loaded.profile.as_deref(), None);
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
        // The boundary, both sides of it, with the padding a pasted value carries.
        cfg.web.auth_token = Some(" 0123456789abcdef0123456789abcde ".into()); // 31
        assert!(auth_token(&cfg)
            .unwrap_err()
            .to_string()
            .contains("too short"));
        cfg.web.auth_token = Some(" 0123456789abcdef0123456789abcdef ".into()); // 32
        assert_eq!(
            auth_token(&cfg).unwrap(),
            "0123456789abcdef0123456789abcdef",
            "32 characters is the floor, and the padding is trimmed before it is measured"
        );
    }

    /// `#2152`: the advertised-window probe is the one thing startup needs a network for, and it
    /// used to be awaited before `serve` bound the listener — so a provider that was down kept
    /// `/healthz` from answering for the whole 2 s timeout.
    #[tokio::test]
    async fn a_dead_endpoint_does_not_hold_startup_before_the_listener() {
        // A listener that accepts and never answers: a provider that is down, as the probe sees it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let mut cfg = Config::default();
        cfg.provider.base_url = format!("http://{addr}/v1");
        cfg.provider.model = "stub".into();
        let provider = eclipse_core::provider::OpenAiProvider::new(&cfg.provider).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let agent = Arc::new(Agent::new(
            Arc::new(provider),
            Arc::new(eclipse_core::tools::ToolRegistry::default()),
            SessionStore::new(dir.path().join("sessions")),
            "sys".into(),
            3,
        ));

        let started = std::time::Instant::now();
        probe_window_in_background(Arc::clone(&agent), cfg);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1_000),
            "the probe was awaited, so the listener waited the endpoint's whole timeout: {:?}",
            started.elapsed()
        );
        hold.abort();
    }

    /// `#2204`: the port is taken in `prepare`, so a second instance fails there — before the
    /// one-shot maintenance marker is spent or a poller, a schedule and the `/loop` sweeper are
    /// started. `serve` used to be the first thing to bind, after all of that.
    #[tokio::test]
    async fn the_port_is_taken_before_anything_is_started() {
        let first = bind_listener(bind_addr("127.0.0.1", 0).unwrap())
            .await
            .expect("a free port binds");
        let addr = first.local_addr().unwrap();
        let err = bind_listener(addr)
            .await
            .expect_err("the second instance cannot take the port the first holds")
            .to_string();
        assert!(err.contains("cannot bind"), "{err}");
    }
}
