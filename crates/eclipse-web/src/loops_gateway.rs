//! `#173` in the dashboard: the gateway owns the timer.
//!
//! A loop started from the browser is not owned by the browser. The tab can be closed, the page
//! reloaded, the laptop shut — the record lives in `<root>/state/loops/<session>.json`, and this
//! module is the thing that reads it on a clock and sends the prompt back into the session. That
//! is the whole difference from the terminal: there, the timer dies with the process that owns the
//! conversation, which is the honest answer for a CLI. Here the process outlives the window.
//!
//! Two rules shape it.
//!
//! **A tick has nobody watching its stream.** The chat route streams a turn to a browser tab over
//! SSE; a tick fires while no tab is listening, so it runs with a sink that drops its events and
//! its reply lands in the store, where the page shows it on the next load. That is stated on the
//! row `/loop` answers with rather than left to be discovered.
//!
//! **A tick cannot ask for an approval.** `WebApprover` parks a call until a browser answers it,
//! and there is no browser; parking forever would be worse than refusing. So a tick runs under
//! [`Unattended`], which denies every call that would have needed a card — with the reason, so the
//! model can say what it could not do instead of failing silently.

use crate::app::{AppState, Shared};
use eclipse_core::approvals::Decision;
use eclipse_core::loops::{self, Owner, State, Status};
use eclipse_core::runtime::{AgentEvent, RunOptions};
use eclipse_core::tools::Approver;
use eclipse_core::{approvals::Pending, Agent};
use std::path::PathBuf;
use std::sync::Arc;

/// How often the record is looked at. A loop's shortest interval is a minute, so a few seconds of
/// lag is invisible and a tighter poll would read the disk for nothing.
const POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// Start the sweeper. Called once, by whatever serves the dashboard, and it runs for the life of
/// the process: an ended loop writes `Ended` to its record, so there is nothing to cancel per loop.
pub fn spawn(st: Shared) {
    tokio::spawn(async move {
        loop {
            sweep(&st).await;
            tokio::time::sleep(POLL).await;
        }
    });
}

/// One pass: everything due, fired off. Each tick runs in its own task so a slow turn in one
/// session does not delay the next tick of another.
///
/// Two kinds of work are due here, and they are the same machinery: a `/loop` record whose
/// `next_due_ms` has passed, and a `/goal` row that is active and under its budget (`#172`). A
/// goal is "due" the moment the previous turn was judged "continue", which is why it needs no
/// clock — the row is the schedule.
async fn sweep(st: &Shared) {
    sweep_goals(st).await;
    sweep_loops(st).await;
}

/// `#172`: every active goal that owes a turn gets one.
async fn sweep_goals(st: &Shared) {
    // `#775`: `live_goals` is a SQLite query behind the store mutex, and the sweep runs every five
    // seconds for the life of the process — on a runtime worker that the whole server shares. It
    // goes to the blocking pool, as every other store call in the dashboard does.
    let store = st.store.clone();
    let Some(read) = tokio::task::spawn_blocking(move || store.live_goals())
        .await
        .ok()
    else {
        eprintln!("goal sweep: the blocking pool is gone, so nothing was listed");
        return;
    };
    let live = match read {
        Ok(live) => live,
        // Swallowed, this looked like "no goals are due" for the life of the process (#752).
        Err(why) => {
            eprintln!("goal sweep: could not list goals: {why}");
            return;
        }
    };
    for goal in live {
        if !goal.wants_turn() {
            continue;
        }
        let session = goal.session.clone();
        if !st.claim_tick(&session) {
            continue;
        }
        let st = st.clone();
        let prompt = goal.continuation_prompt();
        tokio::spawn(async move {
            goal_turn(st.clone(), &session, &prompt).await;
            st.release_tick(&session);
        });
    }
}

/// One goal turn: the run, and nothing else — the judge happens inside the runtime, at the end of
/// the run, so a goal's next turn is decided by the same code whichever front started it.
///
/// `#573`: the agent comes from the session's origin, not from the dashboard. A `/goal` in a
/// `bot:<name>` conversation is that bot's continuation, and running it on the human's agent handed
/// it the human's instructions, memory and skills — the isolation `#509` exists to provide.
async fn goal_turn(st: Shared, session: &str, prompt: &str) {
    let agent = match st.agent_for(session) {
        Ok(Some(agent)) => agent,
        Ok(None) => return,
        Err(why) => {
            // No `tracing` in this crate: the server's own voice is stderr, as in startup.rs. This
            // is the case an operator has to see — a bot that is no longer declared cannot run
            // the goal it left behind, and a silent return would look like a working timer.
            eprintln!("goal turn not run: {why}");
            return;
        }
    };
    if let Err(why) = run_turn(&st, &agent, session, prompt).await {
        eprintln!("goal turn for `{session}` failed: {why}");
        record_goal_failure(&st, session, why.to_string()).await;
    }
}

/// Why a turn in the gateway produced no reply.
///
/// Kept apart because its two readers want different things from it: a goal turn counts every one
/// of them against the goal's budget, while a loop tick must not count a cancel — or a turn parked
/// on an approval — as a failure, or three of them end the loop (#865).
enum TurnEnd {
    /// The turn did not happen and nothing is broken: cancelled, or waiting on a person.
    Stopped(String),
    /// The run itself could not be made to happen.
    Failed(String),
}

impl std::fmt::Display for TurnEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TurnEnd::Stopped(why) | TurnEnd::Failed(why) => f.write_str(why),
        }
    }
}

/// A goal turn that failed is a turn the goal spent.
///
/// It used to change nothing: the row stayed `Active` with its `turns` untouched, so `wants_turn()`
/// stayed true and the sweeper claimed the session again five seconds later — a failing model
/// request every five seconds, per goal, for as long as the process lived (#752). Counting the
/// failure against the budget bounds it, and the note says why it is not progressing.
async fn record_goal_failure(st: &Shared, session: &str, why: String) {
    // The read and the write are both SQLite (`#775`): counted on a worker, this ran on the same
    // pool the sweep had just been moved off.
    let store = st.store.clone();
    let session = session.to_string();
    let Some(done) = tokio::task::spawn_blocking(move || {
        let Ok(Some(mut goal)) = store.goal(&session) else {
            return None;
        };
        spend_failed_turn(&mut goal, &why, eclipse_core::session::now_ms() as i64);
        Some((session, store.set_goal(&goal)))
    })
    .await
    .ok() else {
        return;
    };
    if let Some((session, Err(err))) = done {
        eprintln!("goal `{session}`: could not record a failed turn: {err}");
    }
}

/// What one failed turn does to the goal's row: counts it, says why, and ends the goal when that
/// was its last turn.
///
/// Counting alone bounded a failing goal (#752) but never finished it: at `turns == budget`
/// `wants_turn()` is false and no further turn is attempted, while the row stayed `Active`, so
/// `/goal status` reported "active N/N" for the life of the store and the sweeper kept reading it
/// every five seconds (#1072). The budget rule is `goals::apply`'s own, called rather than copied.
fn spend_failed_turn(goal: &mut eclipse_core::goals::Goal, why: &str, now_ms: i64) {
    goal.turns = goal.turns.saturating_add(1);
    goal.note = Some(format!("the turn failed: {why}"));
    goal.updated_ms = now_ms;
    if eclipse_core::goals::end_at_budget(goal) {
        // Keep why it never finished: the budget sentence on its own would hide a failing model.
        if let Some(note) = &goal.note {
            goal.note = Some(format!("{note} (the last turn failed: {why})"));
        }
    }
}

/// `#173`: every loop record whose next tick has passed.
async fn sweep_loops(st: &Shared) {
    let Some(root) = st.cron_root.clone() else {
        return;
    };
    let now = eclipse_core::session::now_ms() as i64;
    // `#775`: `loops::all` reads every loop record off the disk, every five seconds, for the life
    // of the process. Same reason as the store read above.
    let reader = root.clone();
    let Some(read) = tokio::task::spawn_blocking(move || loops::all(&reader))
        .await
        .ok()
    else {
        eprintln!("loop sweep: the blocking pool is gone, so nothing was listed");
        return;
    };
    let found = match read {
        Ok(found) => found,
        Err(why) => {
            eprintln!("loop sweep: could not read the loop records: {why}");
            return;
        }
    };
    for state in found {
        if state.owner != Owner::Gateway || state.status != Status::Running || !state.due(now) {
            continue;
        }
        // Claimed before the spawn, released when the tick ends: two sweeps cannot both fire the
        // same loop, and the record on disk is not read-and-written by two of them at once.
        let session = state.session.clone();
        if !st.claim_tick(&session) {
            continue;
        }
        let st = st.clone();
        let root = root.clone();
        tokio::spawn(async move {
            tick(st.clone(), root, state, now).await;
            st.release_tick(&session);
        });
    }
}

/// One tick: probe, run, record.
async fn tick(st: Shared, root: PathBuf, mut state: State, now: i64) {
    let session = state.session.clone();
    // `#573`: a loop's turns belong to the session's own agent. A loop started in a
    // `bot:<name>` conversation used to tick on the human's agent, which is the isolation hole
    // `#509` closes everywhere else.
    let agent = match st.agent_for(&session) {
        Ok(Some(agent)) => agent,
        Ok(None) => return,
        Err(why) => {
            eprintln!("loop tick not run for {session}: {why}");
            return;
        }
    };
    match agent.loop_tick_begin(&root, &mut state, now) {
        Ok(true) => {}
        Ok(false) => {
            // Busy: the record already says so, and the next tick still fires on schedule.
            return;
        }
        // Swallowed, a failure here left `next_due_ms` unchanged, so the same loop fired again on
        // the very next sweep, every five seconds (#752).
        Err(why) => {
            eprintln!("loop tick for {session} could not start: {why}");
            return;
        }
    }
    let prompt = state.prompt.clone();
    let tick = match run_turn(&st, &agent, &session, &prompt).await {
        Ok(reply) => loops::Tick::Ran(reply),
        Err(TurnEnd::Stopped(why)) => loops::Tick::Stopped(why),
        Err(TurnEnd::Failed(why)) => loops::Tick::Failed(why),
    };
    if let Err(why) = agent.loop_tick_end(&root, &mut state, now, tick).await {
        eprintln!("loop tick for {session} ran but could not be recorded: {why}");
    }
}

/// One turn, quiet: no SSE stream to feed, and an approver that refuses rather than waits.
async fn run_turn(
    st: &Shared,
    agent: &Arc<Agent>,
    session: &str,
    prompt: &str,
) -> Result<Option<String>, TurnEnd> {
    let Some(_permit) = st.try_chat_slot() else {
        // Busy is not broken: the tick was not run, and the next interval will try again.
        return Err(TurnEnd::Stopped("every chat slot was busy".to_string()));
    };
    // `#775`: the row `/stop` walks. Without it a tick was invisible to every cancel path, and
    // the dashboard answered "nothing is running" while this turn was running.
    let (_registered, cancel) = crate::app::TickedRun::register(st, session);
    let sink = |_: AgentEvent| {};
    let opts = RunOptions {
        resume: false,
        // A tick is not the session's opening message: the name belongs to whoever opened it.
        title: false,
        ..RunOptions::default()
    };
    match agent
        .run_cancellable_with(Some(session), prompt, &Unattended, &sink, &cancel, &opts)
        .await
    {
        // `#775`: the reply comes back with the run. `last_reply` used to `load_records` the whole
        // session — O(messages) per tick, on a worker — to find the same text.
        Ok(result) => Ok(Some(result.reply)),
        // `#865`: neither of these is a failure — the turn did not run, and running it again next
        // interval is exactly right.
        Err(eclipse_core::Error::Cancelled) => {
            Err(TurnEnd::Stopped("the tick was cancelled".to_string()))
        }
        Err(eclipse_core::Error::AwaitingApproval(_)) => Err(TurnEnd::Stopped(
            "the tick stopped on an unanswered approval".to_string(),
        )),
        Err(e) => Err(TurnEnd::Failed(format!("{e:#}"))),
    }
}

/// The approver a tick runs under: every call that would have needed a card is refused.
///
/// Denying is the only honest answer. Allowing would turn a scheduled prompt into unattended
/// consent to run anything the model chose; parking would hold the run open until the server
/// stopped. The refusal's own words reach the model as the tool result, so the turn can report
/// what it could not do.
struct Unattended;

#[async_trait::async_trait]
impl Approver for Unattended {
    async fn decide(&self, call: &Pending) -> Decision {
        self.answer(call).await.decision
    }

    /// `#826`: nothing here can ask a person, so a judge over this gate settles nothing — and its
    /// `allow` would be worse than nothing, because it would overturn a refusal that is the whole
    /// point of running a tick unattended.
    async fn answer(&self, _call: &Pending) -> eclipse_core::approvals::Answered {
        eclipse_core::approvals::Answered {
            decision: Decision::Deny(
                "a `/loop` tick in the gateway runs with nobody watching, so this call is \
                 refused: approvals need a person, and a person is at the terminal, not on a timer"
                    .to_string(),
            ),
            by: eclipse_core::approvals::Decider::Policy,
        }
    }

    fn can_ask(&self) -> bool {
        false
    }
}

/// The row `/loop …` answers with, from the record: the same verb handling the terminal gets,
/// with `Owner::Gateway` so the record names the process that will actually drive it.
pub fn manage(st: &AppState, session: Option<&str>, arg: &str) -> Result<String, String> {
    let root = st
        .cron_root
        .clone()
        .ok_or_else(|| "this dashboard was started without an install root".to_string())?;
    // A loop belongs to a session, and the page only has one after its first message: a loop
    // started now would tick into a session the page is not showing, and the browser has no way to
    // name it back. So the refusal says what to do instead of quietly making one.
    let Some(id) = session.filter(|s| !s.is_empty()) else {
        return Ok(
            "no session yet — send a message first, then `/loop 2m <prompt>` starts a loop in it"
                .to_string(),
        );
    };
    let now = eclipse_core::session::now_ms() as i64;
    loops::manage(&root, id, arg, Owner::Gateway, now).map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eclipse_core::goals::{Goal, State as GoalState};

    /// `#1072`: a goal that spent its budget on failures has to end, not sit `Active` at N/N for
    /// the life of the store — `wants_turn()` is already false there, so no turn was ever coming.
    #[test]
    fn a_goal_whose_last_turn_failed_ends_with_the_same_budget_rule() {
        // Under the budget: a failure costs a turn and leaves the goal alone.
        let mut goal = Goal::new("s", "ship it", None, Some(3), 0);
        goal.turns = 1;
        spend_failed_turn(&mut goal, "the model was unreachable", 10);
        assert_eq!(goal.turns, 2);
        assert_eq!(goal.state, GoalState::Active);
        assert!(goal.wants_turn(), "it still has a turn to spend");
        assert_eq!(
            goal.note.as_deref(),
            Some("the turn failed: the model was unreachable")
        );

        // The last turn it had: the budget ends it, with the same sentence `goals::apply` writes.
        let mut goal = Goal::new("s", "ship it", None, Some(2), 0);
        goal.turns = 1;
        spend_failed_turn(&mut goal, "the model was unreachable", 10);
        assert_eq!(goal.turns, 2);
        assert_eq!(goal.state, GoalState::Done);
        assert!(!goal.wants_turn(), "a goal at its budget owes no turn");
        let note = goal.note.as_deref().unwrap();
        assert!(note.contains("budget ran out after 2 turn(s)"), "{note}");
        assert!(
            note.contains("the model was unreachable"),
            "the row still says why it never finished: {note}"
        );
    }
}
