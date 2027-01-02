//! Cooperative cancellation for a run.
//!
//! A [`Cancel`] is a cloneable flag plus a wakeup. The caller (a CLI signal handler, the
//! dashboard) sets it; the agent checks it at its own boundaries — before each provider
//! request, before each tool call, and between iterations — and returns
//! [`Error::Cancelled`](crate::Error::Cancelled) when it sees the flag.
//!
//! It is cooperative on purpose: the run stops at the next check point rather than being
//! aborted mid-write, so a cancelled run never leaves half-written records behind. What
//! has already been written (the user message, any completed tool results) stays in the
//! session, and the next run repairs an unanswered tool call.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Clone, Debug, Default)]
pub struct Cancel {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    flag: AtomicBool,
    notify: Notify,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation. Calling it more than once, or after the run finished, is
    /// harmless.
    pub fn cancel(&self) {
        self.inner.flag.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::SeqCst)
    }

    /// Resolves as soon as [`cancel`](Self::cancel) has been called; immediately if it
    /// already was, and never if it is not.
    pub async fn cancelled(&self) {
        // `#2630`: `Notified` registers its waiter on the first poll (or `enable()`), not on
        // construction — so a `cancel` between the check and the await saw no waiter and the
        // `await` parked forever. Enable it first, then check.
        let notified = self.inner.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// `#3087`: a per-call cancel registry, keyed by the `call_id` the model gave the call.
///
/// The run's own [`Cancel`] stops the run; this stops **one call** inside it. The loop registers a
/// call before it dispatches it, races that dispatch on the call's own flag, and a front that holds
/// the registry (the dashboard's `LiveRun`, the terminal's running flight) flips the flag for the
/// one call a person pointed at. The batch is a `join_all`, so the other calls keep running and the
/// turn carries on; the cancelled call is answered `cancelled` rather than as an error.
///
/// One map per run, cloned by handle: the registry the run was given and the row the surface
/// reaches have to be the same one — the mistake `#2374` wrote down for `steer`.
#[derive(Debug, Clone, Default)]
pub struct CallCancels {
    inner: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Slot>>>,
}

/// One registered call: its flag, and who flipped it.
///
/// `who` is the caller's own word, not the flag's: a flag says *that* it stopped, and the sentence
/// the model reads has to name the issuer (§3 of `#3087`) — a person's `×` is not a deadline.
#[derive(Debug, Clone)]
struct Slot {
    flag: Cancel,
    who: Who,
    /// `#3143`: reference count of active [`CallGuard`]s for this `call_id`, so dropping an
    /// earlier guard while another guard is still live does not remove the slot.
    refs: usize,
}

impl CallCancels {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a fresh flag for `call_id`, and hand back a guard whose `Drop` removes it.
    ///
    /// The guard rather than a manual pair of calls: a call that is dropped mid-flight (the run
    /// cancelled, the batch dropped) must not leave a row behind that a later `×` would find.
    pub fn register(&self, call_id: &str) -> CallGuard {
        let flag = Cancel::new();
        let mut inner = self.lock();
        // A second registration of one id keeps the first flag: a person who pressed `×` between
        // the two must not lose the cancel to a reset.
        let slot = inner
            .entry(call_id.to_string())
            .and_modify(|s| s.refs += 1)
            .or_insert(Slot {
                flag: flag.clone(),
                who: Who::User,
                refs: 1,
            });
        CallGuard {
            registry: self.clone(),
            call_id: call_id.to_string(),
            flag: slot.flag.clone(),
        }
    }

    /// Stop one call, crediting `who`. `false` when the id is not registered — a call that has
    /// already settled, or one the loop has not reached yet, which is what the route turns into a
    /// 404.
    pub fn cancel_as(&self, call_id: &str, who: Who) -> bool {
        let mut inner = self.lock();
        let Some(slot) = inner.get_mut(call_id) else {
            return false;
        };
        slot.who = who;
        slot.flag.cancel();
        true
    }

    /// Stop one call at a person's request — the `×` on a card and `Ctrl-X` in the terminal.
    pub fn cancel(&self, call_id: &str) -> bool {
        self.cancel_as(call_id, Who::User)
    }

    /// The flag for `call_id`, if it is running.
    pub fn get(&self, call_id: &str) -> Option<Cancel> {
        self.lock().get(call_id).map(|slot| slot.flag.clone())
    }

    /// Who stopped `call_id`. Answered after the flag is set, so an unregistered call — settled, or
    /// never dispatched — reads as the run's own stop rather than inventing an issuer.
    pub fn who(&self, call_id: &str) -> Who {
        self.lock()
            .get(call_id)
            .map(|slot| slot.who)
            .unwrap_or(Who::Run)
    }

    /// Whether `call_id` is currently registered — the surface's way of telling "running, and a
    /// `×` would do something" from "already settled".
    pub fn is_running(&self, call_id: &str) -> bool {
        self.lock().contains_key(call_id)
    }

    fn forget(&self, call_id: &str) {
        let mut inner = self.lock();
        if let Some(slot) = inner.get_mut(call_id) {
            slot.refs = slot.refs.saturating_sub(1);
            if slot.refs == 0 {
                inner.remove(call_id);
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, Slot>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The registration of one in-flight call. Dropped when the call's own dispatch ends — however it
/// ends — and the id leaves the registry with it.
#[derive(Debug)]
pub struct CallGuard {
    registry: CallCancels,
    call_id: String,
    flag: Cancel,
}

impl CallGuard {
    /// This call's own flag, for the dispatch to race on.
    pub fn flag(&self) -> Cancel {
        self.flag.clone()
    }

    /// The id this guard registered.
    pub fn call_id(&self) -> &str {
        &self.call_id
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.registry.forget(&self.call_id);
    }
}

/// Who stopped a call (`#3087`).
///
/// Four issuers, distinct on purpose: a person's `×` is not a deadline, and a sentence that calls
/// both "cancelled" tells the model nothing about what to expect next. Only [`Who::User`] is
/// produced by a per-call flag today — the other three are the run-level stops this enum exists to
/// keep apart, so a later surface cannot quietly fold them into one word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Who {
    /// A person pressed the `×` on a card, or `Ctrl-X` in the terminal.
    #[default]
    User,
    /// A new message from the person stopped the work (`#2378`'s steer path, which keeps its own
    /// sentence — see the note in [`cancelled_sentence`]).
    Steer,
    /// The turn's own time limit ran out.
    Timeout,
    /// The whole run was stopped.
    Run,
}

/// How far a cancelled call got (`#3087`).
///
/// The two are not the same fact and the model must be told which one it has. `shell` is really
/// stopped on drop — `kill_on_drop` and a process group — but `write_file`, a memory write and a
/// `delegate` mid-await are not: dropping the future does not unwind them, so their effects are
/// unknown. Hermes draws the same line (`agent/tool_executor.py`): "was already running, so its
/// effects are unknown".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The dispatch was never polled — the flag was already set when the loop looked.
    NotStarted,
    /// The dispatch had started and its future was dropped.
    InFlight,
}

/// The sentence a cancelled call's result carries (`#3087`).
///
/// One stable opening for every issuer and both phases, so `calls::outcome` can recognise a row
/// written before the store had a column for it — the same anchored-prefix rule a refusal uses
/// (`approvals::is_declined`). It is **not** `interrupted before the tool finished`: that is the
/// stand-in `resume_tool_calls` writes for a call the store never recorded, i.e. a call that never
/// started, and reusing it for an in-flight stop is a quiet lie about work that may have happened.
///
/// The steer sentence (`interrupted by a new message from the user after Ns`, `tools.rs`) is a
/// different issuer with its own wording and stays as it is — do not tidy the two into one.
pub fn cancelled_sentence(who: Who, phase: Phase) -> String {
    let by = match who {
        Who::User => "at your request",
        Who::Steer => "by a new message from the user",
        Who::Timeout => "when the turn's time ran out",
        Who::Run => "with the run",
    };
    match phase {
        Phase::NotStarted => format!("cancelled {by} before it started; nothing ran"),
        Phase::InFlight => {
            format!("cancelled {by} while it was running; its effects are unknown")
        }
    }
}

/// Whether `result` is the sentence a cancelled call writes — the store-agnostic half of the
/// verdict, for a row written before `tool_outcomes` had a `cancelled` column.
///
/// Anchored to the four openings, never to the word "cancelled": a `grep` over this file, a diff
/// or a log line all contain it, and `#392` is the incident that taught this codebase the
/// difference between a word and a sentence.
pub fn is_cancelled_sentence(result: &str) -> bool {
    const OPENINGS: [&str; 4] = [
        "cancelled at your request",
        "cancelled by a new message from the user",
        "cancelled when the turn's time ran out",
        "cancelled with the run",
    ];
    OPENINGS.iter().any(|opening| result.starts_with(opening))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// `#3087`: one call's flag stops that call and leaves the next one alone, and the guard takes
    /// the id out of the registry when the dispatch ends — so a `×` on a settled call finds nothing
    /// to cancel, which is what the route answers 404 for.
    #[test]
    fn a_call_has_its_own_flag_and_leaves_the_registry_with_its_guard() {
        let calls = CallCancels::new();
        let a = calls.register("call_a");
        let b = calls.register("call_b");
        assert!(!a.flag().is_cancelled());
        assert!(calls.cancel("call_a"), "the registered call is stoppable");
        assert!(a.flag().is_cancelled(), "A stopped");
        assert!(!b.flag().is_cancelled(), "B untouched");
        assert!(!calls.cancel("nobody"), "an unknown id cancels nothing");
        drop(a);
        assert!(!calls.cancel("call_a"), "a settled call has no entry left");
        assert!(!calls.is_running("call_a"));
        assert!(calls.is_running("call_b"));
        assert_eq!(
            calls.who("call_a"),
            Who::Run,
            "no slot, no attributed issuer"
        );
    }

    /// A second registration of one id keeps the first flag: a person who cancelled between the
    /// two must not lose the cancel to a reset.
    #[test]
    fn registering_twice_keeps_the_flag_that_was_already_flipped() {
        let calls = CallCancels::new();
        let first = calls.register("c");
        assert!(calls.cancel("c"));
        let second = calls.register("c");
        assert!(
            second.flag().is_cancelled(),
            "the cancel survives a re-register"
        );
        drop((first, second));
        assert!(!calls.is_running("c"));
    }

    /// `#3143`: dropping one guard while a second guard for the same id is still live must keep
    /// the slot registered, cancellable, and attributed until the last guard drops.
    #[test]
    fn dropping_the_first_guard_keeps_the_slot_live_until_the_second_drops() {
        let calls = CallCancels::new();
        let first = calls.register("c");
        let second = calls.register("c");
        drop(first);
        assert!(
            calls.is_running("c"),
            "slot stays live while second guard exists"
        );
        assert!(calls.cancel_as("c", Who::User));
        assert!(second.flag().is_cancelled());
        assert_eq!(calls.who("c"), Who::User);
        drop(second);
        assert!(!calls.is_running("c"), "slot removed once refcount hits 0");
    }

    /// The sentence names both facts the model has to know: whether the call had acted, and who
    /// stopped it. And the prefix test finds each of them while refusing the word alone.
    #[test]
    fn the_sentence_says_who_and_had_it_acted() {
        for who in [Who::User, Who::Steer, Who::Timeout, Who::Run] {
            for phase in [Phase::NotStarted, Phase::InFlight] {
                let said = cancelled_sentence(who, phase);
                assert!(
                    is_cancelled_sentence(&said),
                    "the opening is the same for every issuer: {said}"
                );
                assert!(
                    !said.contains("interrupted"),
                    "never the stand-in sentence: {said}"
                );
            }
        }
        assert_eq!(
            cancelled_sentence(Who::User, Phase::NotStarted),
            "cancelled at your request before it started; nothing ran"
        );
        assert_eq!(
            cancelled_sentence(Who::User, Phase::InFlight),
            "cancelled at your request while it was running; its effects are unknown"
        );
        // The word is not the sentence (`#392`).
        assert!(!is_cancelled_sentence(
            "crates/x.rs:12: // cancelled at your request is what the route writes"
        ));
        assert!(!is_cancelled_sentence("exit code: 0\nstdout:\ncancelled\n"));
        assert!(!is_cancelled_sentence(
            "interrupted before the tool finished"
        ));
    }

    #[test]
    fn starts_uncancelled_and_latches() {
        let c = Cancel::new();
        assert!(!c.is_cancelled());
        c.cancel();
        assert!(c.is_cancelled());
        c.cancel();
        assert!(c.is_cancelled());
    }

    #[test]
    fn clones_share_one_flag() {
        let a = Cancel::new();
        let b = a.clone();
        b.cancel();
        assert!(a.is_cancelled());
    }

    #[tokio::test]
    async fn cancelled_wakes_a_waiter() {
        let c = Cancel::new();
        let woken = {
            let c = c.clone();
            tokio::spawn(async move { c.cancelled().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!woken.is_finished());
        c.cancel();
        tokio::time::timeout(Duration::from_secs(1), woken)
            .await
            .expect("waiter should wake")
            .unwrap();
    }

    #[tokio::test]
    async fn cancelled_returns_at_once_when_already_set() {
        let c = Cancel::new();
        c.cancel();
        tokio::time::timeout(Duration::from_millis(200), c.cancelled())
            .await
            .expect("an already-cancelled token must not wait");
    }
}
