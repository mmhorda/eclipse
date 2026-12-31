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

/// How long a shutdown waits for a turn the sweeper fired before letting the process go (`#2275`).
///
/// A turn is a whole agent run, so this is far longer than the five-second sweep interval — and
/// still shorter than a `systemctl stop`'s own `TimeoutStopSec`: a provider that has stopped
/// answering must not hold the unit's stop past the point where systemd gives up and kills it.
const TURN_DRAIN: std::time::Duration = std::time::Duration::from_secs(30);

/// Start the sweeper. Called once, by whatever serves the dashboard, and it runs for the life of
/// the process: an ended loop writes `Ended` to its record, so there is nothing to cancel per loop.
///
/// The handle it returns is not a convenience. `#2275`: a turn a pass fires is a task on this
/// process's runtime, so returning from `serve` aborts it wherever it stood — no `RunScope`
/// cleanup, no tool process groups reaped, no session write. [`Sweeper::drain`] is what keeps that
/// from happening, and it needs the handle to do it.
pub fn spawn(st: Shared) -> Sweeper {
    // `false` until a shutdown asks the clock to stop. A `watch` rather than a plain flag because
    // the clock is asleep between passes, and it has to wake on the ask instead of serving out the
    // rest of `POLL`.
    let (stop, mut asked) = tokio::sync::watch::channel(false);
    let turns = LiveTurns::default();
    let clock = tokio::spawn({
        let turns = turns.clone();
        async move {
            loop {
                if *asked.borrow() {
                    break;
                }
                sweep(&st, &turns).await;
                // `#2348`: the pass is on a clock. Sleeping *and* watching the switch in one
                // `select!` is both halves of it — a loop or goal that becomes due while the
                // process is up fires on the next `POLL`, and a shutdown still wakes the clock
                // instead of serving out the rest of the wait.
                tokio::select! {
                    _ = tokio::time::sleep(POLL) => {}
                    // `Ok` is a send: `drain` flipping the switch, or the value it already had sent
                    // again — the loop's own check at the top tells those apart. `Err` is every
                    // sender gone, and a `watch` nobody can signal answers `changed()` at once, so
                    // waiting again would spin.
                    changed = asked.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    Sweeper { stop, turns, clock }
}

/// A running [`spawn`]ed clock: the switch that stops it, the turns it has fired, and the task
/// itself (`#2275`).
pub struct Sweeper {
    /// `true` stops the clock; `watch` for the reason [`spawn`] gives.
    stop: tokio::sync::watch::Sender<bool>,
    /// The turns already fired. Kept here rather than by the clock's own task because the clock
    /// ends first, and a turn outlives the pass that started it.
    turns: LiveTurns,
    clock: tokio::task::JoinHandle<()>,
}

impl Sweeper {
    /// The stop switch, cloned — so the shutdown future can flip it while `serve` still owns the
    /// handle it is going to [`drain`](Sweeper::drain).
    pub fn stopper(&self) -> tokio::sync::watch::Sender<bool> {
        self.stop.clone()
    }

    /// Stop the clock, then wait for the turns it had already fired.
    ///
    /// `#2275`: this is the fix for the turn `SIGTERM` used to cut in half. The clock stops first,
    /// so no new turn is started into a process that is leaving; the ones in flight are waited for,
    /// which is what lets `loop_tick_end` and `record_goal_failure` write their records instead of
    /// losing them with the runtime.
    ///
    /// Bounded, for [`TURN_DRAIN`]'s reason.
    pub async fn drain(self) {
        let _ = self.stop.send(true);
        // The clock wakes on the stop, so this costs the pass in progress and not another `POLL`.
        let _ = self.clock.await;
        if !self.turns.wait_idle(TURN_DRAIN).await {
            eprintln!(
                "stopping: a turn the sweeper fired did not end within {TURN_DRAIN:?}; \
                 leaving anyway"
            );
        }
    }
}

/// The turns the sweeper has fired and not yet seen end, so a shutdown can wait for them
/// (`#2275`).
///
/// A turn is not the sweep that fired it: the sweep spawns and moves on, which is what lets a slow
/// turn in one session not delay the next tick of another. Counting the turns here is what makes
/// "moves on" survivable — the shutdown waits for this count to reach zero.
#[derive(Clone, Default)]
struct LiveTurns(Arc<LiveTurnsInner>);

#[derive(Default)]
struct LiveTurnsInner {
    count: std::sync::Mutex<usize>,
    /// A permit rather than a waiter: `notify_one` leaves one behind when nothing is waiting, so a
    /// turn that ends between a waiter's count read and its await is not missed.
    idle: tokio::sync::Notify,
}

impl LiveTurns {
    /// Count one turn as running until the guard is dropped.
    fn enter(&self) -> LiveTurn {
        *self.0.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        LiveTurn(Arc::clone(&self.0))
    }

    /// How many turns are running right now.
    fn running(&self) -> usize {
        *self.0.count.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait until no turn is running, no longer than `limit`. `false` on the timeout.
    async fn wait_idle(&self, limit: std::time::Duration) -> bool {
        tokio::time::timeout(limit, async {
            loop {
                if self.running() == 0 {
                    return;
                }
                self.0.idle.notified().await;
            }
        })
        .await
        .is_ok()
    }
}

/// One running turn; dropping it is the turn ending.
struct LiveTurn(Arc<LiveTurnsInner>);

impl Drop for LiveTurn {
    fn drop(&mut self) {
        let idle = {
            let mut count = self.0.count.lock().unwrap_or_else(|e| e.into_inner());
            *count = count.saturating_sub(1);
            *count == 0
        };
        if idle {
            self.0.idle.notify_one();
        }
    }
}

/// One pass: everything due, fired off. Each tick runs in its own task so a slow turn in one
/// session does not delay the next tick of another.
///
/// Two kinds of work are due here, and they are the same machinery: a `/loop` record whose
/// `next_due_ms` has passed, and a `/goal` row that is active and under its budget (`#172`). A
/// goal is "due" the moment the previous turn was judged "continue", which is why it needs no
/// clock — the row is the schedule.
async fn sweep(st: &Shared, turns: &LiveTurns) {
    sweep_goals(st, turns).await;
    sweep_loops(st, turns).await;
}

/// `#172`: every active goal that owes a turn gets one.
async fn sweep_goals(st: &Shared, turns: &LiveTurns) {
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
        // `#2275`: counted before the spawn, dropped when the turn ends however it ends — that
        // guard is what the shutdown waits on.
        let turn = turns.enter();
        tokio::spawn(async move {
            let _turn = turn;
            goal_turn(st.clone(), &session, &prompt).await;
            st.release_tick(&session);
        });
    }
}

/// One goal turn: the run, and nothing else — the judge happens inside the runtime, at the end of
/// the run, so a goal's next turn is decided by the same code whichever front started it.
///
/// `#1494`, reversing `#573` on purpose: a loop or a goal is **the dashboard's** scheduler, so its
/// turns run on the dashboard's agent whichever `origin` the row carries. `origin` is who wrote the
/// transcript, not who continues it — the front decides, and this front is the dashboard. A
/// `bot:<name>` row is still readable here, and the lane still answers its own turns on the bot's.
async fn goal_turn(st: Shared, session: &str, prompt: &str) {
    let agent = match st.agent() {
        Some(agent) => agent,
        // `#1435`: the same early return the tick had, with the same consequence — the goal kept
        // `wants_turn()` true with `turns` untouched, so the sweeper claimed the session again five
        // seconds later, for ever. A turn the goal cannot spend is a turn it has spent.
        None => {
            record_goal_failure(
                &st,
                session,
                "this session has no agent to run the turn on".into(),
            )
            .await;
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
async fn sweep_loops(st: &Shared, turns: &LiveTurns) {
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
        // `#2275`: the tick is counted as a turn for the same reason the goal turn above is.
        let turn = turns.enter();
        tokio::spawn(async move {
            let _turn = turn;
            tick(st.clone(), root, state, now).await;
            st.release_tick(&session);
        });
    }
}

/// One tick: probe, run, record.
async fn tick(st: Shared, root: PathBuf, mut state: State, now: i64) {
    let session = state.session.clone();
    // `#1494`: a loop is the dashboard's scheduler, so its turns run on the dashboard's agent
    // whichever `origin` the row carries — the front decides, and this front is the dashboard.
    let agent = match st.agent() {
        Some(agent) => agent,
        // `#1435`: a loop whose agent cannot be resolved is not a loop that keeps ticking. The
        // record used to be left untouched, so `next_due_ms` stayed in the past and the sweeper
        // fired the same loop on every pass — one `eprintln` per five seconds for the life of the
        // process, with the row still saying `Running` and a due time already gone.
        None => {
            record_unrun(
                root,
                state,
                now,
                "this session has no agent to run the tick on".into(),
            )
            .await;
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
        // the very next sweep, every five seconds (#752). `#1511`: this arm returned without
        // writing anything either, which is the same state `record_unrun` was added to end — the
        // record still said `Running` with a due time already gone. A tick that cannot start is a
        // failed tick, so it is recorded as one: re-armed, counted, and ended after three.
        Err(why) => {
            eprintln!("loop tick for {session} could not start: {why}");
            record_unrun(root, state, now, format!("the tick could not start: {why}")).await;
            return;
        }
    }
    let prompt = state.prompt.clone();
    let tick = match run_turn(&st, &agent, &session, &prompt).await {
        Ok(reply) => loops::Tick::Ran(reply),
        Err(TurnEnd::Stopped(why)) => loops::Tick::Stopped(why),
        Err(TurnEnd::Failed(why)) => loops::Tick::Failed(why),
    };
    // `#1436`: the clock `State::record` arms `next_due_ms` from has to be the moment the turn
    // *ended*. Handed the sweep's clock — captured before the turn ran — a loop whose turn outlasted
    // its interval wrote a due time already in the past, so the next sweep five seconds later fired
    // at once: turns back to back, token spend continuous, and a row reading "next: now" for ever.
    // The sweep's clock is still the right one for `loop_tick_begin`'s skipped-tick record.
    let ended = eclipse_core::session::now_ms() as i64;
    // `#1684`: what the repair path has to record depends on what happened. A one-shot loop whose
    // turn *ran* has had its moment: recording it as a failure re-arms it at the past instant it was
    // due, and the next sweep runs the same prompt again — up to three times.
    let ran_once = matches!(tick, loops::Tick::Ran(_)) && state.is_once();
    if let Err(why) = agent.loop_tick_end(&root, &mut state, ended, tick).await {
        eprintln!("loop tick for {session} ran but could not be recorded: {why}");
        // `#1511`: the turn ran and the record that would have re-armed it was never written, so
        // the disk still held the past due moment this tick was fired for and the next sweep fired
        // the same loop at once — turn after turn, at whatever a turn costs.
        //
        // Not blindly, though: `loop_tick_end` saves before it asks the `--until` question and
        // again after it, so an `Err` from the second save leaves a record that is already correct.
        // Counting that as a failed tick would spend one of the three a loop gets for no reason.
        // The state to repair is the one the audit found — `Running`, still due — so the record is
        // read back first.
        let probe_root = root.clone();
        let probe_session = session.clone();
        let repair = tokio::task::spawn_blocking(move || -> bool {
            match loops::load(&probe_root, &probe_session) {
                Ok(Some(stored)) => stored.status == Status::Running && stored.next_due_ms <= ended,
                // A record that cannot be read is the same failure again; `record_unrun` reads it
                // too, and answers without writing anything.
                Ok(None) | Err(_) => false,
            }
        });
        // `Ok(true)` is a record still waiting to be re-armed; `Ok(false)`, or a panic in the
        // blocking pool, is a record that needs nothing from here.
        if matches!(repair.await, Ok(true)) {
            let said = format!("the tick's record could not be written: {why}");
            if ran_once {
                record_ended_once(root, state, said).await;
            } else {
                record_unrun(root, state, ended, said).await;
            }
        }
    }
}

/// `#1684`: a one-shot loop whose turn ran and whose record could not be written is finished, not
/// failed. `Outcome::Failed` does not end a `Schedule::Once` loop — `arm(ended)` puts `next_due_ms`
/// back to the `Once` instant that has already passed, so the sweep re-runs the prompt.
///
/// The same read-at-the-write rule as `record_unrun` (`#1390`): a `/loop stop` typed since the turn
/// started is the later word.
async fn record_ended_once(root: PathBuf, state: State, why: String) {
    let session = state.session.clone();
    let done = tokio::task::spawn_blocking(move || -> eclipse_core::Result<()> {
        let mut state = match loops::load(&root, &state.session)? {
            Some(stored)
                if stored.created_ms != state.created_ms || stored.status != Status::Running =>
            {
                return Ok(());
            }
            Some(stored) => stored,
            None => state,
        };
        state.end(loops::Ended::Once);
        state.note = Some(why);
        loops::save(&root, &state)
    })
    .await;
    match done {
        Ok(Err(e)) => eprintln!("loop tick for {session} could not be recorded: {e}"),
        Err(_) => {
            eprintln!("loop tick for {session} could not be recorded: the blocking pool is gone")
        }
        Ok(Ok(())) => {}
    }
}

/// A tick that could not run at all: recorded as a failed tick, saved, and armed again (`#1435`).
///
/// `Outcome::Failed` is the honest one of the three: the run could not be made to happen, which is
/// what counts towards `MAX_CONSECUTIVE_FAILURES` and ends a loop after
/// three in a row. A loop whose session has no agent will not acquire one by being asked again every
/// five seconds, so ending it is the truthful destination as well as the cheap one.
///
/// `#2150`: a `Schedule::Once` is ended here rather than failed, because there is no next moment to
/// arm it for — see the branch below.
async fn record_unrun(root: PathBuf, state: State, now: i64, why: String) {
    // `#1390`: read the record again at the write, not at the sweep. The copy this tick was spawned
    // with was read before the turn was set up, and a `/loop stop` typed since is the later word —
    // recording against the stale copy wrote `Running` back over it and re-armed a loop nobody is
    // driving any more.
    let session = state.session.clone();
    let done = tokio::task::spawn_blocking(move || -> eclipse_core::Result<()> {
        let mut state = match loops::load(&root, &state.session)? {
            Some(stored)
                if stored.created_ms != state.created_ms || stored.status != Status::Running =>
            {
                return Ok(());
            }
            Some(stored) => stored,
            None => state,
        };
        // `#2150`: a one-shot has no next moment to be armed for. Recorded as `Failed` it stayed
        // `Running` with `next_due_ms` at the `Once` instant — already in the past — so the sweep
        // re-fired the same prompt every five seconds until three failures ended it. A tick that
        // could not start is the loop's last moment, not a retry of it.
        if state.is_once() {
            state.end(loops::Ended::Once);
            state.note = Some(why);
        } else {
            state.record(now, loops::Outcome::Failed(why));
        }
        // The write is a file, so it goes to the blocking pool like every other record in this
        // module — this whole closure is that pool.
        loops::save(&root, &state)
    })
    .await;
    match done {
        Ok(Err(e)) => eprintln!("loop tick for {session} could not be recorded: {e}"),
        Err(_) => {
            eprintln!("loop tick for {session} could not be recorded: the blocking pool is gone")
        }
        Ok(Ok(())) => {}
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
    // A tick has no keyboard and never fills its queue (docs/TECHNICAL.md, `Steer`).
    let (_registered, cancel, calls) =
        crate::app::TickedRun::register(st, session, eclipse_core::steer::Steer::new());
    let sink = |_: AgentEvent| {};
    let opts = RunOptions {
        resume: false,
        // A tick is not the session's opening message: the name belongs to whoever opened it.
        title: false,
        // `#3087`: the registry the row above holds, so a `×` on a tick's card reaches the call.
        calls,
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
    use eclipse_core::cron::Schedule;

    /// `#1684`: a one-shot whose turn ran and whose record could not be written is finished.
    /// `Outcome::Failed` does not end a `Once` loop — it re-arms `next_due_ms` to the instant that
    /// has already passed, and the next sweep runs the same prompt again.
    #[tokio::test]
    async fn a_once_loop_that_ran_is_ended_when_its_record_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let spec = loops::Spec {
            prompt: "the one thing".into(),
            schedule: Schedule::Once { at_ms: 5_000 },
            times: None,
            until: None,
        };
        let mut state = loops::State::start("s1", spec, loops::Owner::Gateway, 1_000);
        state.status = loops::Status::Running;
        state.next_due_ms = 5_000;
        loops::save(dir.path(), &state).unwrap();

        record_ended_once(
            dir.path().to_path_buf(),
            state.clone(),
            "the tick's record could not be written".to_string(),
        )
        .await;

        let after = loops::load(dir.path(), "s1").unwrap().unwrap();
        assert_eq!(
            after.status,
            loops::Status::Ended,
            "a one-shot that ran was left armed at its past instant"
        );
        assert_eq!(after.ended, Some(loops::Ended::Once));
        assert!(!after.due(9_999_999), "and it is not due again");
    }

    /// A provider that answers after `pause`, so a tick's turn has a length the test can measure.
    struct Quiet(std::time::Duration);

    #[async_trait::async_trait]
    impl eclipse_core::provider::ChatProvider for Quiet {
        async fn chat(
            &self,
            _: &[eclipse_core::message::Message],
            _: &[eclipse_core::tools::ToolSpec],
        ) -> eclipse_core::Result<eclipse_core::message::Message> {
            tokio::time::sleep(self.0).await;
            Ok(eclipse_core::message::Message::assistant("done"))
        }
    }
    use eclipse_core::goals::{Goal, State as GoalState};
    use eclipse_core::session::SessionStore;
    use eclipse_core::tools::ToolRegistry;

    /// A dashboard whose one agent answers after `pause`, with its store and loop records under
    /// `dir`. Nothing here reaches a network: the provider is a stub, and the store is the temp dir.
    fn dashboard(dir: &std::path::Path, pause: std::time::Duration) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let agent = Agent::new(
            Arc::new(Quiet(pause)),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        );
        let state = AppState::new(
            Some(Arc::new(agent)),
            store,
            "stub-model".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        )
        // `#2275`: the sweeper's own path is what the shutdown test drives, and it reads the
        // records from the cron root.
        .with_cron_root(dir.to_path_buf());
        Arc::new(state)
    }

    /// A due one-minute loop for `session`, armed as the sweep would find it.
    fn due(session: &str, now: i64) -> State {
        let spec = loops::Spec {
            prompt: "tick".into(),
            schedule: Schedule::Every(60),
            times: None,
            until: None,
        };
        let mut state = State::start(session, spec, Owner::Gateway, now);
        state.next_due_ms = now;
        state
    }

    /// `#1435`: a tick whose agent cannot be resolved returned without writing the record, so
    /// `next_due_ms` stayed in the past and the sweeper fired the same loop on every pass — one
    /// `eprintln` per five seconds for the life of the process, with the row still saying `Running`
    /// and a due time already gone.
    ///
    /// `#1494` moved the case, not the rule: the front decides, so a `bot:` row is no longer the way
    /// to have no agent. An install with no provider configured is — there is nothing for the tick
    /// to run on at all.
    #[tokio::test]
    async fn a_tick_whose_agent_is_gone_re_arms_instead_of_firing_for_ever() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let store = SessionStore::new(root.join("sessions"));
        let st: Shared = Arc::new(AppState::new(
            None,
            store.clone(),
            "stub-model".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        ));
        store.begin_bot("bot-conv-1", "ghost").unwrap();
        let now = eclipse_core::session::now_ms() as i64;
        let state = due("bot-conv-1", now);
        loops::save(&root, &state).unwrap();

        tick(Arc::clone(&st), root.clone(), state, now).await;

        let stored = loops::load(&root, "bot-conv-1")
            .expect("the record")
            .expect("it is still there");
        assert_eq!(stored.failures, 1, "the tick was recorded: {stored:?}");
        assert_eq!(stored.status, Status::Running, "{stored:?}");
        assert!(
            stored.next_due_ms > now,
            "the record was not re-armed, so the next sweep fires it again: {} <= {now}",
            stored.next_due_ms
        );
    }

    /// `#2150`: a one-shot whose tick cannot start has no next moment to be armed for.
    /// `Outcome::Failed` put `next_due_ms` back at the `Once` instant — already in the past — so the
    /// sweep re-fired the same prompt every five seconds until three failures ended it.
    #[tokio::test]
    async fn a_once_loop_whose_tick_cannot_start_is_ended_rather_than_re_armed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let store = SessionStore::new(root.join("sessions"));
        // No agent at all: the tick cannot start, which is the arm under test.
        let st: Shared = Arc::new(AppState::new(
            None,
            store.clone(),
            "stub-model".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        ));
        store.begin_bot("bot-conv-3", "ghost").unwrap();
        let now = eclipse_core::session::now_ms() as i64;
        let spec = loops::Spec {
            prompt: "the one thing".into(),
            schedule: Schedule::Once { at_ms: now - 1_000 },
            times: None,
            until: None,
        };
        let mut state = State::start("bot-conv-3", spec, Owner::Gateway, now - 2_000);
        state.next_due_ms = now - 1_000;
        loops::save(&root, &state).unwrap();

        tick(Arc::clone(&st), root.clone(), state, now).await;

        let stored = loops::load(&root, "bot-conv-3")
            .expect("the record")
            .expect("it is still there");
        assert_eq!(
            stored.status,
            Status::Ended,
            "a one-shot whose tick could not start was left running: {stored:?}"
        );
        assert_eq!(stored.ended, Some(loops::Ended::Once), "{stored:?}");
        assert!(
            !stored.due(now + 60_000),
            "and the sweep does not fire it again: {stored:?}"
        );
        assert!(
            stored
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("no agent to run the tick"),
            "the reason travels with the record: {stored:?}"
        );
    }

    /// `#1436`: `loop_tick_end` was handed the clock captured before the turn ran, and
    /// `State::record` arms `next_due_ms` from that number. A turn that outlasted its interval
    /// therefore wrote a due time already in the past, and the next sweep — five seconds later —
    /// fired at once: turns back to back, and a row whose "next" had always gone by.
    #[tokio::test]
    async fn a_tick_is_armed_from_the_moment_its_turn_ended() {
        const PAUSE: std::time::Duration = std::time::Duration::from_millis(1_200);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let st = dashboard(&root, PAUSE);
        let started = eclipse_core::session::now_ms() as i64;
        let state = due("long-turn", started);

        tick(Arc::clone(&st), root.clone(), state, started).await;

        let stored = loops::load(&root, "long-turn")
            .expect("the record")
            .expect("it is still there");
        assert_eq!(stored.fired, 1, "the turn ran: {stored:?}");
        // A one-minute interval, armed from the end of a turn that took over a second. Armed from
        // the sweep's clock the figure is `started + 60_000` — a moment the turn itself used up.
        assert!(
            stored.next_due_ms >= started + 60_000 + 1_000,
            "armed from the sweep's clock, not the turn's end: {} (started {started})",
            stored.next_due_ms
        );
    }

    /// `#1390`: `record_unrun` wrote the copy the sweep had read. A `/loop stop` typed between the
    /// sweep and the record was rolled back to `Running` — the loop came back, and kept firing turns
    /// nobody asked it for.
    #[tokio::test]
    async fn a_stop_that_lands_before_an_unrun_tick_is_not_written_back_by_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let st = dashboard(&root, std::time::Duration::ZERO);
        // The agent resolves for nobody: `bot-conv-2` names a bot that is not in `[bots]`.
        st.store.begin_bot("bot-conv-2", "ghost").unwrap();
        let now = eclipse_core::session::now_ms() as i64;
        let state = due("bot-conv-2", now);

        // Stopped after the sweep read this copy, before the tick got to record anything.
        let mut stopped = state.clone();
        stopped.end(loops::Ended::Stopped);
        loops::save(&root, &stopped).unwrap();

        tick(Arc::clone(&st), root.clone(), state, now).await;

        let stored = loops::load(&root, "bot-conv-2")
            .expect("the record")
            .expect("it is still there");
        assert_eq!(
            stored.status,
            Status::Ended,
            "the stop was written back over: {stored:?}"
        );
        assert_eq!(stored.ended, Some(loops::Ended::Stopped), "{stored:?}");
        assert_eq!(
            stored.failures, 0,
            "a stopped loop has no tick to record: {stored:?}"
        );
        assert!(stored.note.is_none(), "{:?}", stored.note);
    }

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

    /// `#2275`: a pass fires its tick on a task of its own and moves on, so the turn was never
    /// awaited by anything. `serve` returning dropped the runtime and the turn with it — no
    /// `loop_tick_end`, no session write. The turn is counted until it ends, and waiting on the
    /// count is waiting for the record to be written.
    #[tokio::test]
    async fn a_shutdown_waits_for_the_loop_turn_that_is_still_running() {
        const PAUSE: std::time::Duration = std::time::Duration::from_millis(600);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let st = dashboard(&root, PAUSE);
        let now = eclipse_core::session::now_ms() as i64;
        loops::save(&root, &due("slow-turn", now)).unwrap();

        // One pass, made the way the clock makes it: the tick is spawned and `sweep` returns
        // without waiting for it.
        let turns = LiveTurns::default();
        sweep(&st, &turns).await;
        assert_eq!(turns.running(), 1, "the pass did not fire the due tick");

        assert!(
            turns.wait_idle(TURN_DRAIN).await,
            "the wait gave up on a turn that was still running"
        );
        assert_eq!(turns.running(), 0, "the count did not come back to zero");

        let stored = loops::load(&root, "slow-turn")
            .expect("the record")
            .expect("it is still there");
        assert_eq!(
            stored.fired, 1,
            "the turn was dropped rather than finished: {stored:?}"
        );
        assert!(
            stored.next_due_ms > now,
            "the tick was never recorded: {stored:?}"
        );
    }

    /// `#2348`: the pass is on a clock. The sweeper used to sweep once and then park on the stop
    /// switch for the life of the process, so a `/loop` or `/goal` that became due afterwards —
    /// one started from a browser tab, which is what the dashboard is for — never fired.
    #[tokio::test]
    async fn a_loop_that_becomes_due_after_the_first_pass_fires_on_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let st = dashboard(&root, std::time::Duration::ZERO);
        let now = eclipse_core::session::now_ms() as i64;
        // Present before `spawn`, so the startup pass has something to fire and the test can tell
        // that pass has run at all.
        loops::save(&root, &due("first-pass", now)).unwrap();

        let sweeper = spawn(Arc::clone(&st));
        assert_eq!(
            wait_for_fired(&root, "first-pass").await,
            1,
            "the first pass did not fire a due tick"
        );

        // Saved after that pass read the disk: only a later pass can see it.
        loops::save(&root, &due("later", eclipse_core::session::now_ms() as i64)).unwrap();
        let fired_later = wait_for_fired(&root, "later").await;
        sweeper.drain().await;
        assert_eq!(
            fired_later, 1,
            "the sweeper never looked at the record again, so the tick stayed due for ever"
        );
    }

    /// How many turns the record for `session` has run, `0` if there is no record.
    fn fired_count(root: &std::path::Path, session: &str) -> u32 {
        loops::load(root, session)
            .expect("the record")
            .map_or(0, |stored| stored.fired)
    }

    /// Wait up to two `POLL`s for the record to show a fired turn — `loop_tick_end` writes it, so
    /// the count moves only once the pass that fired it has finished.
    async fn wait_for_fired(root: &std::path::Path, session: &str) -> u32 {
        let deadline = std::time::Instant::now() + POLL * 2;
        loop {
            let fired = fired_count(root, session);
            if fired > 0 || std::time::Instant::now() >= deadline {
                return fired;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// `#2275`: the clock wakes on the stop rather than serving out the rest of `POLL`, so a
    /// `systemctl stop` costs the turn in flight and not five seconds on top of it.
    #[tokio::test]
    async fn a_drained_sweeper_stops_without_waiting_out_the_poll() {
        let dir = tempfile::tempdir().unwrap();
        let st = dashboard(dir.path(), std::time::Duration::ZERO);
        let sweeper = spawn(st);
        let started = std::time::Instant::now();
        sweeper.drain().await;
        assert!(
            started.elapsed() < POLL,
            "the clock slept out the poll before it noticed the stop: {:?}",
            started.elapsed()
        );
    }
}
