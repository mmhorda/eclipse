//! `#173` end to end: a real config, a real `Agent`, a loop record on disk, and a local server
//! standing in for the model.
//!
//! The interesting claim in the issue is not that a prompt is sent twice — it is that the second
//! tick's **request** carries the first tick's history. That is a property of the request body, so
//! that is where it is asserted: the stub keeps every body it was sent, and the test compares the
//! bytes rather than the screen.
//!
//! The clock is the test's. `State::next_due_ms` is a field, so a two-minute interval fires twice
//! in a millisecond and nothing here waits.

use eclipse_core::cancel::Cancel;
use eclipse_core::config::Config;
use eclipse_core::loops::{self, Ended, Outcome, Owner, Status, Tick};
use eclipse_core::runtime::RunOptions;
use eclipse_core::tools::AllowAll;
use eclipse_core::Agent;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What the model says when it is asked a question, and what it says when it is asked whether a
/// condition holds. The second sentence is the one the test looks for in the next request.
const TICK_REPLY: &str = "the build is green and nothing changed";
const CONDITION_ANSWER: &str = "yes";

fn answer(text: &str) -> String {
    serde_json::json!({"choices": [{"message": {"role": "assistant", "content": text}}]})
        .to_string()
}

/// Where a probe is taken, and what it saw: the loop's root, and the `fired` counts read out of
/// the record on disk at each `--until` check (`#2135`).
type Probe = (Arc<Mutex<Option<std::path::PathBuf>>>, Arc<Mutex<Vec<u32>>>);

/// A stub endpoint that records every request body. A body carrying a `CONDITION:` (the `--until`
/// check) is answered with [`CONDITION_ANSWER`]; anything else with [`TICK_REPLY`]. When a
/// [`Probe`] is given, the record on disk is read the moment that check arrives.
async fn serve(probe: Probe) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let log = Arc::clone(&log);
            let probe = probe.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let body = loop {
                    let mut chunk = [0u8; 8192];
                    let read = s.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(idx) = text.find("\r\n\r\n") else {
                        if read == 0 {
                            return;
                        }
                        continue;
                    };
                    let len = text[..idx]
                        .to_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: ")?.trim().parse().ok())
                        .unwrap_or(0usize);
                    if buf.len() >= idx + 4 + len {
                        break text[idx + 4..].to_string();
                    }
                };
                let is_check = body.contains("CONDITION:");
                if is_check {
                    // `#2135`: read the record from outside the run, at the instant the check is
                    // asked. This is the moment a crash would lose the tick, so this is where the
                    // count has to already be on disk.
                    let fired = probe
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                        .and_then(|root| loops::load(&root, "s1").ok().flatten())
                        .map(|state| state.fired);
                    probe
                        .1
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(fired.unwrap_or(u32::MAX));
                }
                log.lock().unwrap().push(body);
                let reply = if is_check {
                    answer(CONDITION_ANSWER)
                } else {
                    answer(TICK_REPLY)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    (base, seen)
}

struct Fixture {
    agent: Agent,
    root: std::path::PathBuf,
    dir: tempfile::TempDir,
    seen: Arc<Mutex<Vec<String>>>,
}

/// An install with a session in it, and an `aux` route on the same stub so the `--until` check has
/// somewhere to go.
async fn fixture(aux: bool) -> Fixture {
    fixture_with(
        aux,
        (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(Vec::new()))),
    )
    .await
}

/// The same install, with a [`Probe`] pointed at its loop records.
async fn fixture_with(aux: bool, probe: Probe) -> Fixture {
    let (base, seen) = serve(probe.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    let eclipse = home.join(".eclipse");
    std::fs::create_dir_all(&eclipse).unwrap();
    *probe.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(eclipse.clone());
    std::fs::create_dir_all(&ws).unwrap();
    let routes = if aux {
        format!(
            "\n[[provider.route]]\nname = \"aux\"\nbase_url = \"{base}\"\nmodel = \"m\"\n\
             max_retries = 0"
        )
    } else {
        String::new()
    };
    let aux_key = if aux { "aux = \"aux\"\n" } else { "" };
    std::fs::write(
        eclipse.join("config.toml"),
        format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             {aux_key}[tools]\nworkspace_root = \"{}\"\n[sessions]\nautotitle = false\n{routes}",
            ws.display()
        ),
    )
    .unwrap();
    let env = [("HOME".to_string(), home.display().to_string())];
    let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let cfg = Config::load_with_profile(None, None, &lookup).expect("config loads");
    let agent = Agent::from_config_with_env(&cfg, &lookup).expect("agent builds");
    Fixture {
        agent,
        root: eclipse,
        dir,
        seen,
    }
}

/// One tick, exactly as a front does it: probe, run, record. The clock is the record's own
/// `next_due_ms` forced to "now", so the interval never has to elapse.
async fn tick(fx: &Fixture, state: &mut loops::State, now: i64) -> bool {
    state.next_due_ms = now;
    if !state.due(now) {
        return false;
    }
    if !fx.agent.loop_tick_begin(&fx.root, state, now).unwrap() {
        return false;
    }
    let prompt = state.prompt.clone();
    let cancel = Cancel::new();
    let run = fx
        .agent
        .run_cancellable_with(
            Some(&state.session),
            &prompt,
            &AllowAll,
            &|_| {},
            &cancel,
            &RunOptions::default(),
        )
        .await;
    let tick = match run {
        Ok(_) => Tick::Ran(Some(TICK_REPLY.to_string())),
        Err(e) => Tick::Failed(e.to_string()),
    };
    fx.agent
        .loop_tick_end(&fx.root, state, now, tick)
        .await
        .unwrap();
    true
}

fn start(root: &std::path::Path, session: &str, line: &str, now: i64) -> loops::State {
    loops::manage(root, session, line, Owner::Cli, now).unwrap();
    loops::load(root, session).unwrap().expect("a record")
}

#[tokio::test]
async fn a_failed_tick_never_asks_the_until_judge_and_three_in_a_row_end_the_loop() {
    // A tick that never ran used to be handed to the `--until` judge as "(the turn produced no
    // text)" — one aux call per failed tick, and a "yes" ended the loop as "its condition was met"
    // after a tick that failed to happen. Nothing else counted either, so the loop retried every
    // interval for ever (#742).
    let fx = fixture(true).await;
    let mut state = start(
        &fx.root,
        "s1",
        "2m check the build --until \"the build is green\"",
        0,
    );
    let before = fx.seen.lock().unwrap().len();

    fx.agent
        .loop_tick_end(
            &fx.root,
            &mut state,
            120_000,
            Tick::Failed("provider said no".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(
        fx.seen.lock().unwrap().len(),
        before,
        "a tick that never ran still spent an aux call judging it"
    );
    assert_eq!(state.status, Status::Running, "one failure is not the end");
    assert!(state
        .note
        .as_deref()
        .unwrap_or("")
        .contains("provider said no"));
    assert_eq!(state.failures, 1);

    fx.agent
        .loop_tick_end(
            &fx.root,
            &mut state,
            240_000,
            Tick::Failed("still no".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(state.status, Status::Running);

    fx.agent
        .loop_tick_end(
            &fx.root,
            &mut state,
            360_000,
            Tick::Failed("nope".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(
        state.status,
        Status::Ended,
        "a loop that can never run retried for ever"
    );
    assert_eq!(state.ended, Some(Ended::Failed));
    assert_eq!(
        fx.seen.lock().unwrap().len(),
        before,
        "not one judge call across three failed ticks"
    );
}

#[tokio::test]
async fn a_cancelled_or_parked_tick_is_skipped_and_never_ends_the_loop() {
    // `#865`: every `Err` a run returned was a `Failed` tick, and three in a row ended the loop as
    // "a turn that cannot run". Esc on three slow ticks did that, and so did a loop whose turn was
    // parked on an approval — neither is a loop that cannot run.
    let fx = fixture(true).await;
    let mut state = start(
        &fx.root,
        "s1",
        "2m check the build --until \"the build is green\"",
        0,
    );
    let before = fx.seen.lock().unwrap().len();

    for (now, why) in [
        (120_000, "the tick was cancelled"),
        (240_000, "the tick stopped on an unanswered approval"),
        (360_000, "the tick was cancelled"),
        (480_000, "the tick was cancelled"),
    ] {
        fx.agent
            .loop_tick_end(&fx.root, &mut state, now, Tick::Stopped(why.to_string()))
            .await
            .unwrap();
    }

    assert_eq!(
        state.status,
        Status::Running,
        "a person pressing Esc is not a loop that cannot run"
    );
    assert_eq!(state.failures, 0, "a stopped tick is not a failure");
    assert_eq!(state.skipped, 4, "each one is counted as the skip it was");
    assert!(state
        .note
        .as_deref()
        .unwrap_or_default()
        .contains("the tick was cancelled"));
    assert_eq!(
        fx.seen.lock().unwrap().len(),
        before,
        "a tick that did not run still spent an aux call judging it"
    );

    // A real failure after them counts from where it stands, so the two are never confused.
    fx.agent
        .loop_tick_end(
            &fx.root,
            &mut state,
            600_000,
            Tick::Failed("provider down".into()),
        )
        .await
        .unwrap();
    assert_eq!(state.failures, 1);
    assert_eq!(state.status, Status::Running);
}

#[tokio::test]
async fn a_tick_that_runs_again_clears_the_failure_count() {
    let fx = fixture(false).await;
    let mut state = start(&fx.root, "s2", "2m check the build", 0);
    state.record(120_000, loops::Outcome::Failed("a blip".into()));
    state.record(240_000, loops::Outcome::Failed("another".into()));
    assert_eq!(state.failures, 2);
    state.record(360_000, loops::Outcome::Ran);
    assert_eq!(
        state.failures, 0,
        "a tick that ran is not a failure in a row"
    );
    assert_eq!(state.status, Status::Running);
}

#[tokio::test]
async fn the_second_tick_carries_the_first_ticks_history_in_its_request() {
    let fx = fixture(false).await;
    let mut state = start(&fx.root, "s1", "2m check the build --times 2", 0);

    assert!(tick(&fx, &mut state, 120_000).await);
    assert_eq!(state.fired, 1);
    assert!(tick(&fx, &mut state, 240_000).await);
    assert_eq!(state.fired, 2);
    assert_eq!(state.status, Status::Ended);
    assert_eq!(state.ended, Some(Ended::Times));

    let bodies = fx.seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "two ticks, two requests: {bodies:?}");
    assert!(
        !bodies[0].contains(TICK_REPLY),
        "the first request cannot carry a reply that has not happened yet"
    );
    assert!(
        bodies[0].contains("check the build"),
        "the first request carries the prompt: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains(TICK_REPLY),
        "the second request carries the first tick's answer, which is what \"same session\" \
         buys: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains("check the build"),
        "and the prompt is asked again: {}",
        bodies[1]
    );
    // The record is the file, not a copy: what a second process reads is what this wrote.
    let reread = loops::load(&fx.root, "s1").unwrap().expect("still there");
    assert_eq!(reread, state);
    drop(fx.dir);
}

#[tokio::test]
async fn a_tick_that_lands_on_a_run_in_flight_is_recorded_as_skipped_and_not_queued() {
    let fx = fixture(false).await;
    let mut state = start(&fx.root, "s1", "2m check the build", 0);

    // Somebody is running this session: the lock the run takes for a turn, taken here and held.
    let held = fx.agent.store().try_lock("s1").unwrap();
    assert!(held.is_some(), "nothing else holds it yet");
    let outcome = fx
        .agent
        .loop_tick_begin(&fx.root, &mut state, 120_000)
        .unwrap();
    assert!(!outcome, "a busy session loses the tick");
    assert_eq!(state.fired, 0);
    assert_eq!(state.skipped, 1);
    assert_eq!(state.status, Status::Running);
    assert_eq!(
        state.next_due_ms, 240_000,
        "the schedule keeps its shape: the next tick is one interval from the one that was dropped"
    );
    assert!(
        state.note.as_deref().unwrap().contains("in flight"),
        "{:?}",
        state.note
    );

    // Released, the next tick runs and the record says so.
    drop(held);
    assert!(tick(&fx, &mut state, 240_000).await);
    assert_eq!(state.fired, 1);
    assert_eq!(state.skipped, 1);
    assert!(state.note.is_none(), "a tick that ran clears the note");
    drop(fx.dir);
}

#[tokio::test]
async fn an_until_check_that_answers_yes_ends_the_loop_without_waiting_for_the_next_tick() {
    let fx = fixture(true).await;
    let mut state = start(
        &fx.root,
        "s1",
        "2m is the deploy done --until the deploy is green",
        0,
    );

    assert!(tick(&fx, &mut state, 120_000).await);
    assert_eq!(state.status, Status::Ended);
    assert_eq!(state.ended, Some(Ended::Until));
    assert_eq!(state.fired, 1);
    assert_eq!(state.next_due_ms, 0);

    let bodies = fx.seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "one turn and one check: {bodies:?}");
    assert!(
        bodies[1].contains("CONDITION: the deploy is green"),
        "the check is asked the condition: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains(TICK_REPLY),
        "and it is given the reply it judges: {}",
        bodies[1]
    );
    drop(fx.dir);
}

#[tokio::test]
async fn a_stopped_loop_does_not_fire_and_a_paused_one_keeps_its_count() {
    let fx = fixture(false).await;
    let mut state = start(&fx.root, "s1", "2m go", 0);
    assert!(tick(&fx, &mut state, 120_000).await);

    loops::manage(&fx.root, "s1", "pause", Owner::Cli, 130_000).unwrap();
    let mut paused = loops::load(&fx.root, "s1").unwrap().unwrap();
    paused.next_due_ms = 240_000;
    assert!(!paused.due(240_000), "a paused loop is never due");
    assert_eq!(paused.fired, 1);

    loops::manage(&fx.root, "s1", "stop", Owner::Cli, 250_000).unwrap();
    let stopped = loops::load(&fx.root, "s1").unwrap().unwrap();
    assert_eq!(stopped.status, Status::Ended);
    assert_eq!(stopped.ended, Some(Ended::Stopped));
    assert_eq!(stopped.fired, 1, "the count survives the ending");
    drop(fx.dir);
}

#[tokio::test]
async fn an_unreadable_until_answer_keeps_the_loop_going_and_is_recorded() {
    // An aux route that answers with an explanation instead of a word: the case where treating
    // "no" and "unclear" as the same thing would end a loop on a model's rambling.
    let (base, _seen) = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let body = loop {
                        let mut chunk = [0u8; 8192];
                        let read = s.read(&mut chunk).await.unwrap_or(0);
                        buf.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        let Some(idx) = text.find("\r\n\r\n") else {
                            if read == 0 {
                                return;
                            }
                            continue;
                        };
                        let len = text[..idx]
                            .to_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: ")?.trim().parse().ok())
                            .unwrap_or(0usize);
                        if buf.len() >= idx + 4 + len {
                            break text[idx + 4..].to_string();
                        }
                    };
                    let is_check = body.contains("CONDITION:");
                    log.lock().unwrap().push(body);
                    let reply = if is_check {
                        answer("It depends on what you mean by green.")
                    } else {
                        answer(TICK_REPLY)
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, seen)
    };
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    let eclipse = home.join(".eclipse");
    std::fs::create_dir_all(&eclipse).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        eclipse.join("config.toml"),
        format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             aux = \"aux\"\n[tools]\nworkspace_root = \"{}\"\n[sessions]\nautotitle = false\n\
             \n[[provider.route]]\nname = \"aux\"\nbase_url = \"{base}\"\nmodel = \"m\"\n\
             max_retries = 0",
            ws.display()
        ),
    )
    .unwrap();
    let env = [("HOME".to_string(), home.display().to_string())];
    let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let cfg = Config::load_with_profile(None, None, &lookup).expect("config loads");
    let agent = Agent::from_config_with_env(&cfg, &lookup).expect("agent builds");
    let root = eclipse.clone();

    let mut state = loops::manage(&root, "s1", "2m go --until it is green", Owner::Cli, 0)
        .map(|_| loops::load(&root, "s1").unwrap().unwrap())
        .unwrap();
    state.next_due_ms = 120_000;
    assert!(agent.loop_tick_begin(&root, &mut state, 120_000).unwrap());
    agent
        .run_cancellable_with(
            Some("s1"),
            "go",
            &AllowAll,
            &|_| {},
            &Cancel::new(),
            &RunOptions::default(),
        )
        .await
        .unwrap();
    agent
        .loop_tick_end(
            &root,
            &mut state,
            120_000,
            Tick::Ran(Some(TICK_REPLY.into())),
        )
        .await
        .unwrap();

    assert_eq!(
        state.status,
        Status::Running,
        "an unreadable answer is not a yes"
    );
    assert!(state
        .note
        .as_deref()
        .unwrap_or_default()
        .contains("not yes or no"));
    assert_eq!(state.skipped, 0);
    drop(dir);
}

#[tokio::test]
async fn a_tick_keeps_the_prompt_the_record_gained_while_it_was_running() {
    // `#865`: the tick saved the copy the front loaded before the turn, which is minutes old. Every
    // field came from that copy, so anything written to the record in between — a hand edit, an
    // edit from another window — was rolled back by the tick that finished after it.
    let fx = fixture(false).await;
    let mut state = start(&fx.root, "s1", "2m the old prompt", 0);
    state.next_due_ms = 120_000;
    assert!(fx
        .agent
        .loop_tick_begin(&fx.root, &mut state, 120_000)
        .unwrap());

    // Somebody rewrites the prompt while this tick runs: same record, same interval.
    let mut edited = loops::load(&fx.root, "s1").unwrap().unwrap();
    edited.prompt = "the new prompt".to_string();
    loops::save(&fx.root, &edited).unwrap();

    fx.agent
        .loop_tick_end(
            &fx.root,
            &mut state,
            120_000,
            Tick::Ran(Some("done".into())),
        )
        .await
        .unwrap();

    let after = loops::load(&fx.root, "s1").unwrap().unwrap();
    assert_eq!(
        after.prompt, "the new prompt",
        "the tick put its stale copy of the prompt back"
    );
    assert_eq!(after.fired, 1, "and the tick's own count still landed");
    assert_eq!(
        state.prompt, "the new prompt",
        "the front's copy is the file's"
    );
    drop(fx.dir);
}

#[tokio::test]
async fn a_stop_that_lands_before_a_skipped_tick_is_not_written_back_by_it() {
    // `#1390`: the sweep reads the records, then hands one to a tick. A `/loop stop` typed in that
    // window is the later word, and the tick used to save the copy it was handed — recording a skip
    // against a stopped loop, re-arming it and putting `Running` back on disk.
    let fx = fixture(false).await;
    let mut state = start(&fx.root, "s1", "2m check the build", 0);
    assert_eq!(state.next_due_ms, 120_000, "armed for the next sweep");

    // Stopped after the sweep read it.
    let mut stopped = state.clone();
    stopped.end(Ended::Stopped);
    loops::save(&fx.root, &stopped).unwrap();

    // ... and the tick finds the session busy, so the only thing left to do is record a skip.
    let held = fx.agent.store().try_lock("s1").unwrap();
    assert!(held.is_some(), "nothing else holds it yet");
    assert!(
        !fx.agent
            .loop_tick_begin(&fx.root, &mut state, 120_000)
            .unwrap(),
        "a busy session does not run the tick"
    );

    let after = loops::load(&fx.root, "s1").unwrap().expect("still there");
    assert_eq!(
        after.status,
        Status::Ended,
        "the stop was written back over: {after:?}"
    );
    assert_eq!(after.ended, Some(Ended::Stopped), "{after:?}");
    assert_eq!(after.fired, 0, "{after:?}");
    assert_eq!(
        after.skipped, 0,
        "a stopped loop has no tick to record: {after:?}"
    );
    assert!(after.note.is_none(), "{:?}", after.note);
    assert_eq!(
        state.status,
        Status::Ended,
        "the front's copy is the file's, so it cannot report a loop that is not running"
    );
    drop(held);
    drop(fx.dir);
}

/// `#2135`: the record reaches disk *before* the `--until` check is asked, so a tick lost inside
/// that check is still counted when the next process reads the file. The test used to call
/// `state.record` and `loops::save` itself, which exercised `save` and `load` and never
/// `loop_tick_end`; the check is now observed from outside the run, at the instant it arrives.
#[tokio::test]
async fn the_record_is_written_before_the_until_check_so_a_crash_still_counts_the_tick() {
    let root = Arc::new(Mutex::new(None));
    let fired_at_check = Arc::new(Mutex::new(Vec::new()));
    let fx = fixture_with(true, (Arc::clone(&root), Arc::clone(&fired_at_check))).await;
    let mut state = start(&fx.root, "s1", "2m go --until it is green", 0);
    assert_eq!(state.fired, 0, "nothing has run yet");

    fx.agent
        .loop_tick_end(
            &fx.root,
            &mut state,
            120_000,
            Tick::Ran(Some(TICK_REPLY.to_string())),
        )
        .await
        .unwrap();

    assert_eq!(
        fired_at_check.lock().unwrap().clone(),
        vec![1],
        "the check was asked before the tick was on disk, so a crash there loses the count"
    );
    // And the same file, read after the check, still counts the tick once.
    let reread = loops::load(&fx.root, "s1").unwrap().unwrap();
    assert_eq!(reread.fired, 1);
    assert_eq!(
        reread.status,
        Status::Ended,
        "the check answered yes, so the loop is over: {reread:?}"
    );
    drop(fx.dir);
}
