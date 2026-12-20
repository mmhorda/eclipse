//! `#172` end to end: a goal that spans turns, judged by a real aux route, stored in a real
//! `sessions.db`.
//!
//! What is asserted is the shape the issue asked for: the work continues by itself while the judge
//! says so, it stops on a "done" answer without one extra turn, the budget ends it with a note
//! rather than going quiet, and a judge that answers nothing usable stops the goal instead of
//! being read as success. The stub endpoint answers the turns and the judgements, and keeps every
//! body so the request that carried the goal can be checked.

use eclipse_core::config::Config;
use eclipse_core::goals::{self, State, Verdict};
use eclipse_core::message::Role;
use eclipse_core::tools::AllowAll;
use eclipse_core::Agent;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn answer(text: &str) -> String {
    serde_json::json!({"choices": [{"message": {"role": "assistant", "content": text}}]})
        .to_string()
}

/// A stub endpoint. A body carrying `GOAL:` is a judgement and gets the next scripted verdict; a
/// body carrying `TOOL:` is nothing in particular; anything else is a turn's request.
struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<String>>>,
    judgements: Arc<AtomicUsize>,
}

async fn stub(verdicts: &'static [&'static str]) -> Stub {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let judgements = Arc::new(AtomicUsize::new(0));
    let (log, count) = (Arc::clone(&seen), Arc::clone(&judgements));
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let (log, count) = (Arc::clone(&log), Arc::clone(&count));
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
                let is_judge = body.contains("GOAL:");
                log.lock().unwrap().push(body);
                let reply = if is_judge {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let verdict = verdicts.get(n).copied().unwrap_or("done");
                    answer(verdict)
                } else {
                    answer("still working on it")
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
    Stub {
        base,
        seen,
        judgements,
    }
}

struct Fixture {
    agent: Agent,
    dir: tempfile::TempDir,
    stub: Stub,
}

async fn fixture(verdicts: &'static [&'static str]) -> Fixture {
    let stub = stub(verdicts).await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(home.join(".eclipse")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        home.join(".eclipse/config.toml"),
        format!(
            "[provider]\nbase_url = \"{}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             aux = \"aux\"\n[tools]\nworkspace_root = \"{}\"\npolicy = \"ask\"\n\
             [sessions]\nautotitle = false\n\
             \n[[provider.route]]\nname = \"aux\"\nbase_url = \"{}\"\nmodel = \"m\"\n\
             max_retries = 0",
            stub.base,
            ws.display(),
            stub.base
        ),
    )
    .unwrap();
    let env = [("HOME".to_string(), home.display().to_string())];
    let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let cfg = Config::load_with_profile(None, None, &lookup).expect("config loads");
    let agent = Agent::from_config_with_env(&cfg, &lookup).expect("agent builds");
    Fixture { agent, dir, stub }
}

/// Run turns until the goal stops owing one, or until `limit` turns have been made — the loop a
/// front runs, in four lines.
async fn drive(fx: &Fixture, session: &str, limit: usize) -> Vec<String> {
    let mut prompts = Vec::new();
    for _ in 0..limit {
        let Some(prompt) = fx.agent.goal_continuation(session).unwrap() else {
            break;
        };
        prompts.push(prompt.clone());
        fx.agent
            .run(Some(session), &prompt, &AllowAll, &|_| {})
            .await
            .expect("the turn finishes");
    }
    prompts
}

#[tokio::test]
async fn a_goal_is_worked_turn_by_turn_and_stops_on_a_done_answer() {
    let fx = fixture(&["continue", "continue", "done"]).await;
    goals::manage(fx.agent.store(), "s1", "ship the release", 0).unwrap();

    let prompts = drive(&fx, "s1", 10).await;
    assert_eq!(prompts.len(), 3, "three turns, no more: {prompts:?}");

    let goal = fx.agent.store().goal("s1").unwrap().expect("a goal");
    assert_eq!(goal.state, State::Done);
    assert_eq!(goal.turns, 3);
    assert!(goal.note.as_deref().unwrap_or_default().contains("done"));

    let judgements = fx.agent.store().goal_turns("s1").unwrap();
    assert_eq!(
        judgements
            .iter()
            .map(|j| j.verdict.as_str())
            .collect::<Vec<_>>(),
        ["continue", "continue", "done"],
        "every judgement is on the record, in order"
    );
    assert_eq!(judgements[0].turn, 1);
    assert_eq!(judgements[2].turn, 3);

    // No extra turn is owed, and none was fired: the run after "done" is the one that produced it.
    assert!(fx.agent.goal_continuation("s1").unwrap().is_none());
    assert_eq!(fx.stub.judgements.load(Ordering::SeqCst), 3);

    // The continuation prompt names the goal, and the second turn's request carries the first.
    let bodies = fx.stub.seen.lock().unwrap().clone();
    assert!(prompts[1].contains("ship the release"), "{}", prompts[1]);
    assert!(
        bodies.iter().any(|b| b.contains("still working on it")),
        "a later request carries an earlier turn's answer"
    );
    drop(fx.dir);
}

#[tokio::test]
async fn the_budget_ends_it_with_a_note_rather_than_going_quiet() {
    let fx = fixture(&["continue", "continue", "continue", "continue"]).await;
    goals::manage(fx.agent.store(), "s1", "ship it --budget 2", 0).unwrap();

    let prompts = drive(&fx, "s1", 10).await;
    assert_eq!(prompts.len(), 2, "the budget is the number of turns");

    let goal = fx.agent.store().goal("s1").unwrap().unwrap();
    assert_eq!(goal.state, State::Done);
    assert_eq!(goal.turns, 2);
    assert!(
        goal.note
            .as_deref()
            .unwrap_or_default()
            .contains("budget ran out"),
        "{:?}",
        goal.note
    );
    assert!(fx.agent.goal_continuation("s1").unwrap().is_none());
    drop(fx.dir);
}

#[tokio::test]
async fn a_judge_that_answers_nothing_usable_stops_the_goal_instead_of_being_read_as_done() {
    let fx = fixture(&["It is going quite well, I think.", "hard to say"]).await;
    goals::manage(fx.agent.store(), "s1", "ship it", 0).unwrap();

    let prompts = drive(&fx, "s1", 10).await;
    assert_eq!(prompts.len(), 2, "one tolerated, the second stops it");

    let goal = fx.agent.store().goal("s1").unwrap().unwrap();
    assert_eq!(
        goal.state,
        State::Blocked,
        "not done: a guess is not a finish"
    );
    assert!(
        goal.note.as_deref().unwrap_or_default().contains("twice"),
        "{:?}",
        goal.note
    );
    assert!(fx.agent.goal_continuation("s1").unwrap().is_none());
    drop(fx.dir);
}

#[tokio::test]
async fn a_gate_that_passes_lets_done_through_and_a_gate_that_fails_does_not() {
    let fx = fixture(&["done", "done", "done"]).await;
    goals::manage(fx.agent.store(), "s1", "ship it --gate true", 0).unwrap();
    drive(&fx, "s1", 3).await;
    let goal = fx.agent.store().goal("s1").unwrap().unwrap();
    assert_eq!(goal.state, State::Done);
    assert!(
        goal.note.as_deref().unwrap_or_default().contains("passed"),
        "{:?}",
        goal.note
    );

    // The same goal with a gate that fails: "done" is turned back into "continue", so the goal is
    // still open and its note says why.
    let fx = fixture(&["done", "done"]).await;
    goals::manage(fx.agent.store(), "s2", "ship it --gate false", 0).unwrap();
    drive(&fx, "s2", 3).await;
    let goal = fx.agent.store().goal("s2").unwrap().unwrap();
    assert_eq!(
        goal.state,
        State::Active,
        "a failing gate keeps the goal open"
    );
    assert!(
        goal.note
            .as_deref()
            .unwrap_or_default()
            .contains("did not pass"),
        "{:?}",
        goal.note
    );
    drop(fx.dir);
}

#[tokio::test]
async fn pausing_and_clearing_stop_further_turns_immediately() {
    let fx = fixture(&["continue", "continue", "continue"]).await;
    goals::manage(fx.agent.store(), "s1", "ship it", 0).unwrap();
    drive(&fx, "s1", 1).await;
    assert!(fx.agent.store().goal("s1").unwrap().unwrap().state == State::Active);

    goals::manage(fx.agent.store(), "s1", "pause", 1).unwrap();
    assert!(
        fx.agent.goal_continuation("s1").unwrap().is_none(),
        "a paused goal owes nothing"
    );

    goals::manage(fx.agent.store(), "s1", "resume", 2).unwrap();
    assert!(fx.agent.goal_continuation("s1").unwrap().is_some());

    goals::manage(fx.agent.store(), "s1", "clear", 3).unwrap();
    assert!(fx.agent.store().goal("s1").unwrap().is_none());
    assert!(fx.agent.goal_continuation("s1").unwrap().is_none());
    assert!(fx.agent.store().goal_turns("s1").unwrap().is_empty());
    drop(fx.dir);
}

#[tokio::test]
async fn the_judge_question_carries_the_goal_and_the_reply_and_not_the_transcript() {
    let fx = fixture(&["done"]).await;
    goals::manage(fx.agent.store(), "s1", "ship the release", 0).unwrap();
    let prompts = drive(&fx, "s1", 2).await;
    let bodies = fx.stub.seen.lock().unwrap().clone();
    let judged: Vec<&String> = bodies.iter().filter(|b| b.contains("GOAL:")).collect();
    assert_eq!(judged.len(), 1, "one judgement for one turn");
    let body = judged[0];
    assert!(body.contains("ship the release"), "{body}");
    assert!(
        body.contains("still working on it"),
        "the reply is what it judges: {body}"
    );
    // `#2239`: the other half of the name, which nothing asserted. The turn's prompt is the row of
    // the transcript this run continued, and a judge handed that transcript would be reading the
    // work instead of the answer it has to judge.
    let asked = prompts
        .first()
        .and_then(|prompt| prompt.lines().next())
        .expect("the turn was asked for a continuation prompt");
    assert!(
        !body.contains(asked),
        "the turn's prompt reached the judge: {body}"
    );
    drop(fx.dir);
}

#[tokio::test]
async fn a_goal_that_is_replaced_keeps_one_row_and_the_new_text() {
    let fx = fixture(&["done"]).await;
    goals::manage(fx.agent.store(), "s1", "first thing", 0).unwrap();
    goals::manage(fx.agent.store(), "s1", "second thing --budget 3", 1).unwrap();
    let goal = fx.agent.store().goal("s1").unwrap().unwrap();
    assert_eq!(goal.text, "second thing");
    assert_eq!(goal.budget, 3);
    assert_eq!(goal.turns, 0);
    assert_eq!(Verdict::parse("continue"), Verdict::Continue);
    drop(fx.dir);
}

#[tokio::test]
async fn a_run_with_no_goal_is_unchanged_and_judges_nothing() {
    let fx = fixture(&["done"]).await;
    fx.agent
        .run(Some("s9"), "just a question", &AllowAll, &|_| {})
        .await
        .unwrap();
    assert_eq!(
        fx.stub.judgements.load(Ordering::SeqCst),
        0,
        "no goal, no judge call"
    );
    assert!(fx.agent.store().goal("s9").unwrap().is_none());
    drop(fx.dir);
}

/// The `RunOptions` a goal turn runs under, read where they show (#2134).
///
/// `resume: false` is the whole of the store's half: a continuation is a question of its own, so
/// every goal turn leaves a user row behind and a restart replays a history that holds it. The
/// previous version of this test asserted `!RunOptions::default().resume` and never reached a
/// goal turn at all — it could not fail on the behaviour it named. A front that built its own
/// options with `resume: true` would store none of these rows, and this is the assertion that
/// catches it.
#[tokio::test]
async fn a_goal_turn_is_its_own_question_in_the_store() {
    let fx = fixture(&["continue", "continue", "done"]).await;
    goals::manage(fx.agent.store(), "s1", "ship the release", 0).unwrap();
    let prompts = drive(&fx, "s1", 10).await;
    assert_eq!(prompts.len(), 3, "three turns, no more: {prompts:?}");
    let rows = fx.agent.store().load_records("s1").unwrap();
    let asked: Vec<&str> = rows
        .iter()
        .filter(|record| record.message.role == Role::User)
        .filter_map(|record| record.message.content.as_deref())
        .collect();
    assert_eq!(
        asked,
        prompts.iter().map(String::as_str).collect::<Vec<_>>(),
        "a goal turn that resumed would have stored no question of its own"
    );
    drop(fx.dir);
}

/// `#2431`: a goal turn that runs out of its iteration budget is judged on the *summary* the cap
/// produced, not dropped as a dead turn. The stub answers every turn request with a tool call, so
/// the turn can only end at the cap; the runtime's last, tool-less call gets the summary, and the
/// judge is handed that sentence as the turn's reply.
#[tokio::test]
async fn a_goal_turn_that_spends_its_budget_is_judged_on_its_summary() {
    // The stub: a judging body carries `GOAL:`, the summary call carries the nudge, and anything
    // else is a turn asking for a tool call so the budget runs out.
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
                log.lock().unwrap().push(body.clone());
                let reply = if body.contains("GOAL:") {
                    answer("continue")
                } else if body.contains(eclipse_core::BUDGET_SUMMARY_NUDGE) {
                    answer("I fixed the build; the tests are next.")
                } else {
                    // A tool call to a tool the run does not have: it fails, and the model is
                    // asked again until the iteration budget is gone.
                    serde_json::json!({"choices": [{"message": {"role": "assistant",
                        "content": null,
                        "tool_calls": [{"id": "c1", "type": "function",
                            "function": {"name": "nope", "arguments": "{}"}}]}}]})
                    .to_string()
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

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(home.join(".eclipse")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        home.join(".eclipse/config.toml"),
        format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             aux = \"aux\"\n[tools]\nworkspace_root = \"{}\"\npolicy = \"ask\"\n\
             [agent]\nmax_iterations = 1\n[sessions]\nautotitle = false\n\
             \n[[provider.route]]\nname = \"aux\"\nbase_url = \"{base}\"\nmodel = \"m\"\n\
             max_retries = 0",
            ws.display(),
        ),
    )
    .unwrap();
    let env = [("HOME".to_string(), home.display().to_string())];
    let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let cfg = Config::load_with_profile(None, None, &lookup).expect("config loads");
    let agent = Agent::from_config_with_env(&cfg, &lookup).expect("agent builds");
    goals::manage(agent.store(), "s1", "ship it", 0).unwrap();

    let run = agent
        .run(Some("s1"), "do the work", &AllowAll, &|_| {})
        .await
        .expect("the budget is a summary, not a dead turn");
    assert_eq!(run.ended, eclipse_core::RunEnd::BudgetReached);
    assert!(
        run.reply.contains("the tests are next"),
        "the summary is the turn's reply: {}",
        run.reply
    );

    // The judge was handed the summary — not an error string about iterations.
    let bodies = seen.lock().unwrap().clone();
    let judged: Vec<&String> = bodies.iter().filter(|b| b.contains("GOAL:")).collect();
    assert_eq!(judged.len(), 1, "one judgement for one turn");
    assert!(
        judged[0].contains("the tests are next"),
        "the judge judges the summary: {}",
        judged[0]
    );
    assert!(
        !judged[0].contains("iterations without a final answer"),
        "and not a bare count: {}",
        judged[0]
    );
    // The goal moved on the verdict, so the record exists: the turn was not swallowed.
    let goal = agent.store().goal("s1").unwrap().unwrap();
    assert_eq!(goal.turns, 1, "the turn counted against the goal");
}
