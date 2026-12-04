//! A message typed while a run is already working (`#646`).
//!
//! A [`Steer`] is a cloneable, bounded queue of user messages. The front that owns the run fills
//! it while the model is thinking, calling a tool or writing; the run drains it at its own
//! iteration boundary — after the previous turn's tool results have come back and before the next
//! model call — and appends what it finds to the conversation as ordinary `user` messages. That
//! is the one moment a message can join the conversation without rewriting a request that is
//! already streaming, and it is the same boundary the loop hooks fire on.
//!
//! Why a channel and not an interface: the terminal, the dashboard, `eclipse run`, cron and the
//! gateway all go through [`Agent::run_cancellable_with`](crate::runtime::Agent::run_cancellable_with),
//! and a front with no keyboard simply never fills the queue it was given. Nothing in the runtime
//! knows what a keystroke is.
//!
//! Bounded on purpose. A queue that grows is a queue nobody reads while they type, and a run that
//! reads forty messages at once is a run whose context was replaced mid-turn by a conversation the
//! model did not have. The cap is [`STEER_CAP`] messages of at most [`STEER_MAX_CHARS`] characters,
//! and a message the queue refuses says so in a sentence naming the number — a steer silently
//! dropped is worse than one refused.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// How many steered messages one run will hold before it refuses the next one.
pub const STEER_CAP: usize = 8;

/// How long one steered message may be. A steer is a correction, not a second prompt: a run that
/// has already made three requests cannot usefully be handed a new specification, and a queue of
/// eight of them would be a second conversation spliced into the middle of the first.
pub const STEER_MAX_CHARS: usize = 4_000;

/// The queue a run reads at its iteration boundary.
#[derive(Clone, Debug, Default)]
pub struct Steer {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    queue: Mutex<VecDeque<String>>,
}

/// What [`Steer::push`] did, so a front can echo what it accepted and name what it refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerPush {
    /// Held for the run's next boundary, with how many messages are now waiting.
    Queued { pending: usize },
    /// Not held. The sentence says why, and is written to be shown to the person who typed it.
    Refused(String),
}

impl Steer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hold `text` for the run's next boundary.
    ///
    /// Blank text is not a message; a message longer than [`STEER_MAX_CHARS`] is refused rather
    /// than clipped, because a clipped instruction reads as complete.
    pub fn push(&self, text: impl Into<String>) -> SteerPush {
        let text = text.into();
        let text = text.trim();
        if text.is_empty() {
            return SteerPush::Refused("a steer with no words is not a message".to_string());
        }
        let chars = text.chars().count();
        if chars > STEER_MAX_CHARS {
            return SteerPush::Refused(format!(
                "that steer is {chars} characters and the limit is {STEER_MAX_CHARS} — it was \
                 not queued; say the correction in fewer words or stop the run and send it"
            ));
        }
        let mut queue = self.lock();
        if queue.len() >= STEER_CAP {
            return SteerPush::Refused(format!(
                "{STEER_CAP} messages are already waiting for this run, which is the cap — this \
                 one was not queued"
            ));
        }
        queue.push_back(text.to_string());
        SteerPush::Queued {
            pending: queue.len(),
        }
    }

    /// Everything waiting, oldest first. The run calls this once per iteration boundary; what it
    /// takes is gone, so the same words cannot reach a second request.
    pub fn drain(&self) -> Vec<String> {
        let mut queue = self.lock();
        queue.drain(..).collect()
    }

    /// Everything waiting, oldest first, without taking it.
    ///
    /// `#723`: the panel above the composer lists the *words* of each waiting message, not only
    /// how many there are — so this reads the queue rather than a copy of the count, and the list
    /// empties itself at the moment the run drains it. A front holding this answer keeps nothing.
    pub fn waiting(&self) -> Vec<String> {
        self.lock().iter().cloned().collect()
    }

    /// How many messages are waiting. What a readout paints, so a steer never waits invisibly.
    pub fn pending(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending() == 0
    }

    /// Drop everything waiting, answering how many went.
    ///
    /// A stopped run has no next boundary, so its queue would never be read. `/stop` and esc call
    /// this rather than leaving text behind that a later run would treat as a new turn.
    pub fn clear(&self) -> usize {
        let mut queue = self.lock();
        let dropped = queue.len();
        queue.clear();
        dropped
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<String>> {
        // A panic while holding the queue cannot leave it half-written — a `VecDeque` push is not
        // observable until it returns — so a poisoned lock is still a sound queue.
        self.inner.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steer_waits_in_order_until_the_run_drains_it() {
        let steer = Steer::new();
        assert_eq!(
            steer.push("check the tests first"),
            SteerPush::Queued { pending: 1 }
        );
        assert_eq!(
            steer.push("and then the changelog"),
            SteerPush::Queued { pending: 2 }
        );
        assert_eq!(steer.pending(), 2);
        assert_eq!(
            steer.drain(),
            vec!["check the tests first", "and then the changelog"]
        );
        // Drained is gone: a boundary reads each message once, not once per request.
        assert!(steer.is_empty());
        assert!(steer.drain().is_empty());
    }

    #[test]
    fn clones_fill_and_drain_one_queue() {
        let front = Steer::new();
        let run = front.clone();
        front.push("stop after this file");
        assert_eq!(run.pending(), 1);
        assert_eq!(run.drain(), vec!["stop after this file"]);
        assert_eq!(front.pending(), 0);
    }

    #[test]
    fn the_queue_is_bounded_and_names_what_it_refused() {
        let steer = Steer::new();
        for i in 0..STEER_CAP {
            assert_eq!(
                steer.push(format!("message {i}")),
                SteerPush::Queued { pending: i + 1 }
            );
        }
        let refused = steer.push("one too many");
        match refused {
            SteerPush::Refused(sentence) => {
                assert!(
                    sentence.contains(&STEER_CAP.to_string()),
                    "the refusal has to name the cap: {sentence}"
                );
                assert!(
                    sentence.contains("not queued"),
                    "the refusal has to say nothing was held: {sentence}"
                );
            }
            SteerPush::Queued { .. } => panic!("the cap did not hold"),
        }
        assert_eq!(steer.pending(), STEER_CAP);
    }

    #[test]
    fn blank_text_is_not_a_message_and_a_long_one_is_refused_whole() {
        assert!(matches!(Steer::new().push("   \n "), SteerPush::Refused(_)));
        let steer = Steer::new();
        let long = "x".repeat(STEER_MAX_CHARS + 1);
        let refused = steer.push(long);
        match refused {
            SteerPush::Refused(sentence) => assert!(
                sentence.contains(&STEER_MAX_CHARS.to_string()),
                "the refusal has to name the limit: {sentence}"
            ),
            SteerPush::Queued { .. } => panic!("a clipped steer would read as complete"),
        }
        assert!(steer.is_empty());
    }

    #[test]
    fn clear_answers_how_many_it_dropped() {
        let steer = Steer::new();
        steer.push("a");
        steer.push("b");
        assert_eq!(steer.clear(), 2);
        assert_eq!(steer.clear(), 0, "clearing an empty queue is not an error");
    }
}
