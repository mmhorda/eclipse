//! The gateway's background work: the provider probe that keeps `/healthz` a read, and the
//! scheduled upgrade check that reports without installing.
//!
//! Both run inside the serving process. That is the point of the shape: cron keeps its own
//! timer so a wedged tick cannot take the dashboard with it, and nothing here may block a
//! request.

use eclipse_core::config::Config;
use eclipse_core::runtime::Agent;
use eclipse_web::app::Shared;
use std::time::Duration;

/// How long one probe may take. Long enough for a busy local server, short enough that the
/// sixty-second tick never stacks two of them.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// One probe of the endpoint a run would actually use.
///
/// The model, the endpoint **and the credential** come from the selected route (#575). Reading
/// `[provider].api_key` while taking the endpoint from `route_infos()` sent the default route's
/// key to whichever fallback host was picked, every minute — a leak as much as a wrong answer —
/// and reported a healthy routes-only config as unreachable because the key it used belonged to
/// a route that was not in the chain at all.
async fn probe_reachable(agent: &Agent, cfg: &Config) -> bool {
    let (endpoint, key, model) = match agent.selected_config() {
        Some(route) => (
            route.base_url.clone(),
            route.api_key.clone(),
            agent.model().unwrap_or_else(|| route.model.clone()),
        ),
        // No route config on the agent: a bare provider, where the configured endpoint is the
        // only one there is and owns its own key.
        None => (
            cfg.provider.base_url.clone(),
            cfg.provider.api_key.clone(),
            cfg.provider.model.clone(),
        ),
    };
    eclipse_core::provider::advertised_context_window(
        &endpoint,
        key.as_deref(),
        &model,
        PROBE_TIMEOUT,
    )
    .await
    .is_some()
}

/// The config as the file says *now*, for a tick that must not ask a stale endpoint (`#2027`).
///
/// A route or a provider written while this process runs is applied to the agent atomically
/// (`eclipse_web::startup`) and to the file it names; only the snapshot handed to this function at
/// startup does not change. A load that fails is not a reason to stop probing — the startup
/// snapshot is what this install was configured with, so it is the fallback.
fn live_config(state: &Shared) -> Option<Config> {
    Config::load_with_profile(
        state.config_path.as_deref(),
        state.profile.as_deref(),
        &eclipse_core::config::process_env,
    )
    .ok()
}

/// One probe: `Some(reachable)` when there is an agent to ask, `None` when there is none.
///
/// The agent and the config are read here, per tick, rather than captured once at startup: a
/// gateway that booted with no provider never probed at all — `/healthz` said nothing for ever,
/// even after a provider was configured — and one that booted with a provider kept asking the
/// endpoint it started with after every route change (`#2027`).
async fn probe_once(state: &Shared, startup: &Config) -> Option<bool> {
    let agent = state.agent()?;
    let cfg = live_config(state).unwrap_or_else(|| startup.clone());
    Some(probe_reachable(&agent, &cfg).await)
}

/// Probe the provider once a minute and cache the answer on the state. `/healthz` reads the
/// cache, so a stopped model is reported as a fact rather than as a timeout inside a
/// conversation.
///
/// `startup` is the config this process loaded, used only when the file cannot be read now: the
/// probe itself asks what the live agent and the file say (`#2027`).
pub fn spawn_model_probe(state: Shared, startup: Config) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            let reachable = probe_once(&state, &startup).await;
            // No provider is not a stale answer: a removed one must stop being reported as
            // reachable at the moment it went.
            *state.model_probe.lock().unwrap_or_else(|e| e.into_inner()) =
                reachable.map(|reachable| (std::time::Instant::now(), reachable));
        }
    });
}

/// Two unchecked multiplications became this: `#396`.
///
/// `hours * 3_600_000` and `hours * 3600` are `u64` arithmetic and the workspace sets no overflow
/// checks, so a release build wraps instead of refusing. A TTL large enough to wrap can land on
/// **zero** milliseconds — `2**57` hours does exactly that — which turns "keep forever" into "prune
/// everything" on the next tick. Saturating keeps a huge value meaning "never", which is what it
/// says, and needs no cap to be agreed on.
fn hours_as_secs(hours: u64) -> u64 {
    hours.saturating_mul(3600)
}

fn hours_as_ms(hours: u64) -> u64 {
    hours.saturating_mul(3_600_000)
}

/// The scheduled upgrade check: ask through the library, log the verdict, change nothing. A
/// version change is a decision, and the gateway is not the place to make it.
///
/// It writes the same `update.json` a CLI run reads, so whichever of them asked first spares the
/// other the request — which is what keeps three open dashboard tabs from counting as three
/// clients. `refresh` is what decides whether a question is due, so the first tick after a
/// restart costs a file read when the answer is still fresh, and catches a machine that has
/// been off instead of showing it nothing for a whole interval.
pub fn spawn_upgrade_check(cfg: Config, state: std::path::PathBuf) {
    if cfg.gateway.check_interval_hours == 0 {
        return;
    }
    let every = Duration::from_secs(hours_as_secs(cfg.gateway.check_interval_hours));
    tokio::spawn(async move {
        loop {
            log_outcome(eclipse_core::update::refresh(&state, &cfg.update).await);
            tokio::time::sleep(every).await;
        }
    });
}

/// One line per tick that did something. `NotDue` is the ordinary case once the answer is
/// cached, and saying so every six hours would be noise in a journal — so it is silent, and the
/// caller writes whatever this returns.
fn verdict_line(outcome: &eclipse_core::update::Outcome) -> Option<String> {
    use eclipse_core::update::Outcome;
    match outcome {
        Outcome::NotDue => None,
        Outcome::Current => Some("[upgrade] current".to_string()),
        Outcome::Behind(behind) => Some(format!(
            "[upgrade] behind: {} available, installed {}",
            behind.latest, behind.installed
        )),
        Outcome::Failed(why) => Some(format!("[upgrade] {why}")),
    }
}

fn log_outcome(outcome: eclipse_core::update::Outcome) {
    if let Some(line) = verdict_line(&outcome) {
        eprintln!("{line}");
    }
}

/// Sweep the sessions the API left behind.
///
/// `POST /v1/chat/completions` drives a real run, and the loop stores every turn — there is no
/// stateless path through it. So each call leaves a session, tagged `api`; this deletes the ones
/// older than `[gateway] api_session_ttl_hours`, once at startup and then hourly. A script polling
/// the endpoint therefore reaches a steady state instead of filling the store.
///
/// `false` when nothing was started — `api_session_ttl_hours = 0` is the only reason now: the
/// sweep needs the store, not a provider, so a gateway that booted with no model configured still
/// sweeps once one is (`#2026`).
pub fn spawn_session_prune(state: Shared, cfg: Config) -> bool {
    let ttl = cfg.gateway.api_session_ttl_hours;
    if ttl == 0 {
        return false;
    }
    tokio::spawn(async move {
        // The first tick is immediate: a machine that was off for a week catches up on start.
        let mut interval = tokio::time::interval(Duration::from_secs(3600));
        loop {
            interval.tick().await;
            if let Some(line) = prune_once(&state, ttl).await {
                eprintln!("{line}");
            }
        }
    });
    true
}

/// One sweep, as the loop runs it: the line worth writing, or `None` when nothing was due.
///
/// Split out for the fact this fix is about: the sweep asks `state.store` and nothing else. It
/// used to read `state.agent()` first and return when there was none, so a gateway started
/// without a provider never pruned anything — not even after one was configured at runtime.
async fn prune_once(state: &Shared, ttl: u64) -> Option<String> {
    let cutoff = eclipse_core::session::now_ms().saturating_sub(hours_as_ms(ttl));
    // `prune_api_sessions` is synchronous SQLite behind the store mutex (#776): after downtime,
    // or a week of a script polling `/v1`, thousands of sessions are due, and running it on a
    // worker stalls the store for every request that waits on that mutex.
    let store = state.store.clone();
    let pruned = tokio::task::spawn_blocking(move || store.prune_api_sessions(cutoff)).await;
    match pruned {
        Ok(Ok(0)) => None,
        Ok(Ok(n)) => Some(format!(
            "[sessions] pruned {n} API session(s) older than {ttl}h"
        )),
        Ok(Err(e)) => Some(format!("[sessions] could not prune API sessions: {e}")),
        Err(e) => Some(format!("[sessions] could not prune API sessions: {e}")),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use eclipse_core::update::{Behind, Outcome};

    /// A tick that asked and found something newer says what it found, with both numbers. A tick
    /// that asked nothing (the ordinary case once the cache is fresh) says nothing at all: a
    /// journal line every six hours saying "still current" is noise, not information.
    #[test]
    fn a_tick_reports_what_it_found_and_stays_quiet_when_it_asked_nothing() {
        let behind = Outcome::Behind(Behind {
            installed: "0.7.0".into(),
            latest: "v0.8.0".into(),
        });
        let line = verdict_line(&behind).expect("a behind tick says so");
        assert!(
            line.contains("v0.8.0") && line.contains("0.7.0"),
            "both numbers, or the operator cannot tell what to do: {line}"
        );
        assert_eq!(verdict_line(&Outcome::NotDue), None);
        assert!(verdict_line(&Outcome::Failed("no route".into()))
            .expect("a failure is worth a line")
            .contains("no route"));
    }

    /// `#396`: a TTL big enough to overflow must saturate to "never", never wrap to a small number.
    /// `2**57` hours is the value that wraps to exactly zero: the cutoff then becomes *now* and the
    /// next tick deletes every API session. In a debug build the unreverted multiplication panics on
    /// overflow instead of wrapping, so this fails either way round.
    #[test]
    fn a_huge_ttl_means_never_and_does_not_wrap_into_pruning_everything() {
        let never = 1_u64 << 57;
        assert_eq!(hours_as_ms(never), u64::MAX, "2**57 hours is not zero ms");
        assert_eq!(hours_as_secs(never), u64::MAX, "2**57 hours is not zero s");

        // …and the cutoff that follows from it is the beginning of the clock: nothing is older.
        let now = 1_700_000_000_000_u64;
        assert_eq!(now.saturating_sub(hours_as_ms(never)), 0);

        // The audit's own exemplar is enormous rather than exactly wrapping: still "never".
        let exemplar = 10_249_152_000_000_u64;
        assert_eq!(now.saturating_sub(hours_as_ms(exemplar)), 0);

        // Ordinary values are untouched — this fix is not a cap.
        assert_eq!(hours_as_ms(24), 86_400_000);
        assert_eq!(hours_as_secs(6), 21_600);
    }

    /// `#575`: the probe asks the route a run would use, with *that* route's credential.
    ///
    /// It used to take the endpoint from `route_infos()` and the key from `[provider]`, so a
    /// routes-only config was reported unreachable for a key it never had, and a config with
    /// both sent the default route's key to the fallback host every minute.
    #[tokio::test]
    async fn the_model_probe_sends_the_selected_routes_credential() {
        use eclipse_core::message::Message;
        use eclipse_core::provider::ChatProvider;
        use eclipse_core::session::SessionStore;
        use eclipse_core::tools::{ToolRegistry, ToolSpec};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct Unused;
        #[async_trait::async_trait]
        impl ChatProvider for Unused {
            async fn chat(
                &self,
                _: &[Message],
                _: &[ToolSpec],
            ) -> eclipse_core::error::Result<Message> {
                Ok(Message::assistant("unused"))
            }
        }

        // A stand-in for the route's endpoint: it records the Authorization header it is sent
        // and answers the shape a llama.cpp server answers, so the probe reads it as reachable.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some(line) = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                {
                    record.lock().unwrap().push(line.to_string());
                }
                let body = r#"{"default_generation_settings":{"n_ctx":8192}}"#;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(answer.as_bytes()).await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let agent = Agent::new(
            Arc::new(Unused),
            Arc::new(ToolRegistry::default()),
            SessionStore::new(dir.path().join("sessions")),
            "sys".into(),
            3,
        )
        .with_provider_config(eclipse_core::config::ProviderConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: Some("route-key".into()),
            model: "route-model".into(),
            ..Default::default()
        });
        let mut cfg = Config::default();
        // The default route lives somewhere else and owns a different key: nothing may send it
        // to the endpoint above.
        cfg.provider.base_url = "http://127.0.0.1:1/v1".into();
        cfg.provider.api_key = Some("default-key".into());

        assert!(
            probe_reachable(&agent, &cfg).await,
            "the selected route answered, so it is reachable"
        );
        let seen = seen.lock().unwrap().clone();
        assert!(
            seen.iter().any(|l| l.ends_with("route-key")),
            "the route's own key: {seen:?}"
        );
        assert!(
            !seen.iter().any(|l| l.contains("default-key")),
            "the default route's key never leaves its own endpoint: {seen:?}"
        );
    }

    /// `#2027`: the probe asks what the file says *now*, not what the process started with.
    ///
    /// A route or a provider written while the gateway runs is what the next turn will reach, so a
    /// `/healthz` that kept asking the startup endpoint described a model nothing would use — and
    /// one booted with no provider described nothing at all, for ever.
    #[tokio::test]
    async fn the_model_probe_asks_the_config_the_file_says_now() {
        use eclipse_core::message::Message;
        use eclipse_core::provider::ChatProvider;
        use eclipse_core::session::SessionStore;
        use eclipse_core::tools::{ToolRegistry, ToolSpec};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct Unused;
        #[async_trait::async_trait]
        impl ChatProvider for Unused {
            async fn chat(
                &self,
                _: &[Message],
                _: &[ToolSpec],
            ) -> eclipse_core::error::Result<Message> {
                Ok(Message::assistant("unused"))
            }
        }

        // The endpoint the file is rewritten to point at *after* the first tick.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"default_generation_settings":{"n_ctx":8192}}"#;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(answer.as_bytes()).await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eclipse.toml");
        std::fs::write(
            &path,
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"startup\"\n",
        )
        .unwrap();
        // No route config on the agent, so the *file's* `[provider]` is what a run would use.
        let agent = Agent::new(
            Arc::new(Unused),
            Arc::new(ToolRegistry::default()),
            SessionStore::new(dir.path().join("sessions")),
            "sys".into(),
            3,
        );
        let state: Shared = Arc::new(
            eclipse_web::app::AppState::new(
                Some(Arc::new(agent)),
                SessionStore::new(dir.path().join("sessions")),
                "startup".into(),
                None,
                "test-token".into(),
                Duration::from_secs(60),
            )
            .with_config_path(Some(path.clone()), None),
        );
        // The snapshot this process started with names a dead endpoint, so only a live read can
        // find the second one.
        let startup = Config::default();
        assert_eq!(
            probe_once(&state, &startup).await,
            Some(false),
            "the endpoint the file names is not reachable"
        );

        std::fs::write(
            &path,
            format!("[provider]\nbase_url = \"http://{addr}/v1\"\nmodel = \"live\"\n"),
        )
        .unwrap();
        assert_eq!(
            probe_once(&state, &startup).await,
            Some(true),
            "the probe kept asking the endpoint this process started with"
        );
    }

    /// `#2026`: the hourly sweep needs the store, not a provider.
    ///
    /// It used to read `state.agent()` and return when there was none, so a gateway started
    /// without a provider never pruned anything — not even after one was configured at runtime.
    #[tokio::test]
    async fn the_session_prune_starts_without_a_provider() {
        use eclipse_core::session::SessionStore;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let state: Shared = Arc::new(eclipse_web::app::AppState::new(
            // The whole point: no provider configured yet.
            None,
            SessionStore::new(dir.path().join("sessions")),
            String::new(),
            None,
            "test-token".into(),
            Duration::from_secs(60),
        ));
        assert!(
            spawn_session_prune(state.clone(), Config::default()),
            "a gateway that booted without a provider never started the sweep"
        );
        // A TTL of zero is still the one way to turn it off.
        let mut off = Config::default();
        off.gateway.api_session_ttl_hours = 0;
        assert!(
            !spawn_session_prune(state, off),
            "0 hours is the off switch"
        );
    }

    /// And the tick asks the store and nothing else: a store that cannot answer is named in the
    /// journal rather than skipped — again with no agent anywhere in the state.
    #[tokio::test]
    async fn the_sweep_names_what_it_could_not_do_without_an_agent() {
        use eclipse_core::session::SessionStore;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        // A file where the store's directory should be: nothing can open it.
        std::fs::write(dir.path().join("sessions"), b"not a directory").unwrap();
        let state: Shared = Arc::new(eclipse_web::app::AppState::new(
            None,
            SessionStore::new(dir.path().join("sessions")),
            String::new(),
            None,
            "test-token".into(),
            Duration::from_secs(60),
        ));
        let line = prune_once(&state, 1)
            .await
            .expect("a sweep that could not run says so");
        assert!(line.contains("could not prune"), "{line}");
    }
}
