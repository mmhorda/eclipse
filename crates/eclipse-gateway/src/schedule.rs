//! The gateway's background work: the provider probe that keeps `/healthz` a read, and the
//! scheduled upgrade check that reports without installing.
//!
//! Both run inside the serving process. That is the point of the shape: cron keeps its own
//! timer so a wedged tick cannot take the dashboard with it, and nothing here may block a
//! request.

use eclipse_core::config::Config;
use eclipse_web::app::Shared;
use std::path::PathBuf;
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

/// The scheduled upgrade check: run `eclipse upgrade --check`, log the verdict, change
/// nothing. A version change is a decision, and the gateway is not the place to make it.
pub fn spawn_upgrade_check(cfg: &Config) {
    if cfg.gateway.check_interval_hours == 0 {
        return;
    }
    let every = Duration::from_secs(cfg.gateway.check_interval_hours * 3600);
    let eclipse_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("eclipse")))
        .unwrap_or_else(|| PathBuf::from("eclipse"));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let bin = eclipse_bin.clone();
            let out = tokio::task::spawn_blocking(move || {
                std::process::Command::new(bin)
                    .args(["upgrade", "--check"])
                    .output()
            })
            .await;
            log_verdict(out);
        }
    });
}

fn log_verdict(out: Result<std::io::Result<std::process::Output>, tokio::task::JoinError>) {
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
