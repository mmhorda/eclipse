//! The gateway's background work: the provider probe that keeps `/healthz` a read, and the
//! scheduled upgrade check that reports without installing.
//!
//! Both run inside the serving process. That is the point of the shape: cron keeps its own
//! timer so a wedged tick cannot take the dashboard with it, and nothing here may block a
//! request.

use eclipse_core::config::Config;
use eclipse_web::app::Shared;
use std::time::Duration;

/// Probe the provider once a minute and cache the answer on the state. `/healthz` reads the
/// cache, so a stopped model is reported as a fact rather than as a timeout inside a
/// conversation.
pub fn spawn_model_probe(state: Shared, cfg: Config) {
    let Some(agent) = state.agent.clone() else {
        return;
    };
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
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
                Duration::from_secs(2),
            )
            .await
            .is_some();
            *state.model_probe.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((std::time::Instant::now(), reachable));
        }
    });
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
    let every = Duration::from_secs(cfg.gateway.check_interval_hours * 3600);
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
pub fn spawn_session_prune(state: Shared, cfg: Config) {
    let ttl = cfg.gateway.api_session_ttl_hours;
    if ttl == 0 {
        return;
    }
    let Some(agent) = state.agent.clone() else {
        return;
    };
    tokio::spawn(async move {
        // The first tick is immediate: a machine that was off for a week catches up on start.
        let mut interval = tokio::time::interval(Duration::from_secs(3600));
        loop {
            interval.tick().await;
            let cutoff = eclipse_core::session::now_ms().saturating_sub(ttl * 3_600_000);
            match agent.store().prune_api_sessions(cutoff) {
                Ok(0) => {}
                Ok(n) => eprintln!("[sessions] pruned {n} API session(s) older than {ttl}h"),
                Err(e) => eprintln!("[sessions] could not prune API sessions: {e}"),
            }
        }
    });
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
}
