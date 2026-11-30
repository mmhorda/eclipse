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
            match run_check(eclipse_bin.clone(), CHECK_TIMEOUT).await {
                Ok(out) => log_verdict(out),
                Err(why) => eprintln!("[upgrade] {why}"),
            }
        }
    });
}

/// How long `upgrade --check` gets. It talks to the releases API, and a check that never returns
/// used to take the whole schedule with it: `output()` on a blocking thread that never comes back,
/// a loop that never reaches its `sleep` again, and not one line in the log to say why the
/// scheduled check stopped happening.
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

/// Run one `upgrade --check` and bring back what it said, or why there is nothing.
///
/// `kill_on_drop` is what makes the timeout real: the `Child` owns the process, so dropping it when
/// the timer fires kills the check instead of leaving an orphan holding the old binary.
async fn run_check(bin: PathBuf, limit: Duration) -> Result<std::process::Output, String> {
    let mut command = tokio::process::Command::new(&bin);
    command
        .args(["upgrade", "--check"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn().map_err(|e| format!("could not run: {e}"))?;
    collect(child, limit).await
}

/// Wait for a started check, up to `limit`. Split from `run_check` so the waiting rules can be
/// tested against a process a test controls.
///
/// The caller must have piped stdout and stderr: `wait_with_output` returns empty buffers for
/// handles that were never captured, and an empty "verdict" would read as a clean check.
async fn collect(
    child: tokio::process::Child,
    limit: Duration,
) -> Result<std::process::Output, String> {
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(format!("could not run: {e}")),
        Err(_) => Err(format!("timed out after {}s", limit.as_secs())),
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

fn log_verdict(o: std::process::Output) {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A check that never returns used to lose its blocking thread and the whole schedule, with
    /// nothing in the log. It now has a deadline, and `kill_on_drop` makes the deadline real.
    #[tokio::test]
    async fn a_check_that_hangs_is_given_up_on() {
        let mut command = tokio::process::Command::new("sleep");
        command
            .arg("30")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().unwrap();
        let pid = child.id().expect("a spawned child has a pid");
        let started = std::time::Instant::now();
        let out = collect(child, Duration::from_millis(100)).await;
        let err = out.expect_err("a hanging check does not come back Ok");
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "giving up is not the same as waiting: {:?}",
            started.elapsed()
        );
        // Giving up on the wait is only half of it: the process itself has to go, or every hung
        // check leaves one behind. `kill_on_drop` is what does that, and this is what notices if
        // someone drops it. (Tokio reaps the child, so give it a moment; a zombie counts as gone.)
        let mut gone = false;
        for _ in 0..100 {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            // "pid (name) Z …" — the state is the first field after the parenthesised name.
            let state = stat
                .rsplit(')')
                .next()
                .and_then(|s| s.split_whitespace().next());
            if stat.is_empty() || state == Some("Z") {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "the check is killed, not left running");
    }

    /// And a check that answers is still read, stdout and all.
    #[tokio::test]
    async fn a_check_that_answers_is_read() {
        let mut command = tokio::process::Command::new("echo");
        command
            .arg("0.6.0")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().unwrap();
        let out = collect(child, Duration::from_secs(10)).await.unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0.6.0");
    }

    /// A binary that is not there is a sentence, not a panic.
    #[tokio::test]
    async fn a_missing_binary_is_reported() {
        let err = run_check(PathBuf::from("/nonexistent/eclipse"), CHECK_TIMEOUT)
            .await
            .expect_err("nothing to run");
        assert!(err.contains("could not run"), "{err}");
    }
}
