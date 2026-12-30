//! What one turn's ending looked like, in a word a person can read.
//!
//! A session store records what a turn *did* — the route, the model, the tokens, the effort — and
//! nothing about whether it came out whole. That gap was filled outside the product, by a script
//! that re-derived a verdict from row shapes and pushed it to Telegram; the six questions it asked
//! are questions about a session, so the answer belongs here, once, where every front can read it.
//!
//! Two inputs decide the verdict, and both are things the engine already knows when a run settles:
//! how the run ended ([`Ended`]), and what the transcript's last row is. The second is what tells
//! a clean Stop from a turn that died holding an unanswered tool call — the state that answers
//! `interrupted before the tool finished` on the next run (`#2596`'s sibling, `resume_tool_calls`).
//!
//! This module is free of the store, the agent and the network on purpose: it is the rule, and a
//! rule that needs a database to be tested is a rule that stops being tested.

use crate::message::{Message, Role};

/// How the run itself ended. Mirrors [`crate::hooks::Ending`] without its borrows, so a verdict
/// can be stored and compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    /// The model produced a final answer.
    Answered,
    /// `#2431`: the iteration budget ran out and the reply is the model's summary.
    BudgetReached,
    /// `#3015`: the turn's own wall clock ran out and the reply is the model's summary.
    TurnTimedOut,
    /// A hook, a guard or a stop sentence ended the run.
    Stopped,
    /// The person pressed Stop, or the stream's cancel token fired.
    Cancelled,
    /// The run errored, or parked on an approval nobody answered.
    Failed,
}

/// What the turn's ending was, as one word.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The model answered.
    #[default]
    Answered,
    /// The iteration budget ran out; the reply is the model's summary of what it did.
    Budget,
    /// `#3015`: the turn's own wall clock ran out; the reply is the model's summary of what it
    /// did. Its own word rather than `budget`, because a surface that says "the iteration budget
    /// ran out" about a turn that ran out of *time* is telling the person the wrong thing.
    TimedOut,
    /// A hook or a guard stopped the run, and said why.
    Stopped,
    /// Stop was pressed — and the turn ended on something the model could have gone on from.
    Cancelled,
    /// The turn died holding a tool call: the transcript ends on a call that never ran, or on a
    /// result the model never read. This is the shape a dropped stream leaves, and the one that
    /// makes the next turn stamp `interrupted before the tool finished`.
    Interrupted,
    /// The run failed.
    Failed,
}

impl Kind {
    /// The word a surface draws. Short enough for a sidebar row, and the same word in the CLI, the
    /// dashboard and the app — two surfaces wording one verdict differently is how a bug gets
    /// reported twice.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Answered => "answered",
            Kind::Budget => "budget",
            Kind::TimedOut => "timed out",
            Kind::Stopped => "stopped",
            Kind::Cancelled => "stopped",
            Kind::Interrupted => "interrupted",
            Kind::Failed => "failed",
        }
    }

    /// Whether this ending is worth a row marker at all. An answered turn is the ordinary case
    /// and drawing it on every session would make the marker noise; everything else is news.
    pub fn is_news(self) -> bool {
        !matches!(self, Kind::Answered)
    }

    /// One sentence naming what happened, for the row's own detail line. Empty for an answer.
    pub fn sentence(self) -> &'static str {
        match self {
            Kind::Answered => "",
            Kind::Budget => "the iteration budget ran out — the reply is the summary",
            Kind::TimedOut => "the turn ran out of time — the reply is the summary",
            Kind::Stopped => "a hook stopped this turn",
            Kind::Cancelled => "stopped",
            Kind::Interrupted => {
                "the turn died mid-tool: a call never ran or its result was never read"
            }
            Kind::Failed => "the run failed",
        }
    }
}

/// One turn's ending, as it is stored beside the session it belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TurnVerdict {
    pub kind: Kind,
    /// Unix milliseconds when the run settled.
    pub at_ms: u64,
    /// Why a run stopped or failed, when the engine had a sentence for it. `None` for an answer.
    #[serde(default)]
    pub note: Option<String>,
}

impl TurnVerdict {
    /// Build the verdict for a settled run.
    ///
    /// `tail` is the transcript's newest row, read after the run wrote everything it was going to
    /// write. It is what separates a Stop pressed between two steps from a turn that died holding
    /// a tool call: the ending says a cancel arrived, the tail says what the cancel landed on.
    pub fn of(ended: Ended, at_ms: u64, tail: Option<&Message>, note: Option<String>) -> Self {
        let kind = match ended {
            Ended::Answered => Kind::Answered,
            Ended::BudgetReached => Kind::Budget,
            Ended::TurnTimedOut => Kind::TimedOut,
            Ended::Stopped => Kind::Stopped,
            // `#2801`: a run that failed while holding a tool call is the same shape a dropped
            // stream leaves, and the next turn has to repair the transcript either way — so it
            // is `interrupted`, not `failed`. The failure reason survives in `note` below.
            Ended::Failed if died_mid_tool(tail) => Kind::Interrupted,
            Ended::Failed => Kind::Failed,
            // A cancel is the one ending whose meaning depends on where it landed.
            Ended::Cancelled if died_mid_tool(tail) => Kind::Interrupted,
            Ended::Cancelled => Kind::Cancelled,
        };
        // `#2801`: an `Interrupted` keeps its note — for a run that died mid-tool with a failure
        // sentence, that note is the only place the reason is still recorded.
        let note = match kind {
            Kind::Answered | Kind::Cancelled => None,
            _ => note,
        };
        Self { kind, at_ms, note }
    }
}

/// Whether a turn stopped on a tool call nobody answered — either the call never ran (the model
/// asked and the turn ended), or the result came back and the model never read it.
///
/// Both are the same failure seen from two sides, and both leave a transcript the next run has to
/// repair before a provider will accept the history again.
pub fn died_mid_tool(tail: Option<&Message>) -> bool {
    let Some(m) = tail else { return false };
    match m.role {
        // The result is in and the model never answered it.
        Role::Tool => true,
        // The model asked for a tool and the turn ended before the call ran.
        Role::Assistant => !m.tool_calls.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant_asking() -> Message {
        Message::assistant_tool_calls(
            None,
            vec![crate::message::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: crate::message::FunctionCall {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
            }],
        )
    }

    fn assistant_answering() -> Message {
        Message::assistant("done, the file is written")
    }

    fn tool_result() -> Message {
        Message::tool_result("c1", "exit 0")
    }

    fn user_row() -> Message {
        Message::user("do the thing")
    }

    #[test]
    fn an_answer_is_the_ordinary_case_and_draws_no_marker() {
        let v = TurnVerdict::of(Ended::Answered, 1_000, Some(&assistant_answering()), None);
        assert_eq!(v.kind, Kind::Answered);
        assert!(!v.kind.is_news(), "an answered turn is not news");
        assert_eq!(v.kind.sentence(), "");
    }

    #[test]
    fn a_cancel_between_steps_is_a_stop() {
        let v = TurnVerdict::of(Ended::Cancelled, 1_000, Some(&assistant_answering()), None);
        assert_eq!(v.kind, Kind::Cancelled);
        assert_eq!(v.kind.as_str(), "stopped");
    }

    #[test]
    fn a_cancel_holding_a_tool_call_is_an_interruption() {
        // The dropped-stream shape: the model asked, the turn ended, nothing ran.
        let v = TurnVerdict::of(Ended::Cancelled, 1_000, Some(&assistant_asking()), None);
        assert_eq!(v.kind, Kind::Interrupted);
        assert!(v.kind.is_news());
        assert_eq!(
            v.kind.sentence(),
            "the turn died mid-tool: a call never ran or its result was never read"
        );
    }

    #[test]
    fn a_failure_holding_a_tool_call_is_an_interruption_too() {
        // `#2801`: a stream that drops mid-tool ends `Failed`, and recording that as `failed`
        // hid the shape the next turn has to repair. The failure sentence survives in the note.
        let v = TurnVerdict::of(
            Ended::Failed,
            1_000,
            Some(&assistant_asking()),
            Some("the provider reset the connection".into()),
        );
        assert_eq!(v.kind, Kind::Interrupted);
        assert_eq!(
            v.note.as_deref(),
            Some("the provider reset the connection"),
            "the reason the run died is the one thing that must not be lost"
        );
    }

    #[test]
    fn a_failure_with_nothing_dangling_is_still_a_failure() {
        // The whole point of the guard is that a run which failed on a plain answer row is not
        // dressed up as an interruption.
        let v = TurnVerdict::of(Ended::Failed, 1_000, Some(&user_row()), None);
        assert_eq!(v.kind, Kind::Failed);
    }

    #[test]
    fn the_interrupted_sentence_covers_an_unread_result() {
        // `#2802`: the sentence said the last call "never ran" even when its result was in the
        // transcript — which is a false statement about side effects that already happened.
        let said = Kind::Interrupted.sentence();
        assert!(said.contains("never ran"), "{said}");
        assert!(said.contains("never read"), "{said}");
    }

    #[test]
    fn a_cancel_holding_an_unread_tool_result_is_also_an_interruption() {
        let v = TurnVerdict::of(Ended::Cancelled, 1_000, Some(&tool_result()), None);
        assert_eq!(
            v.kind,
            Kind::Interrupted,
            "a result the model never read is the same failure from the other side"
        );
    }

    #[test]
    fn a_cancel_on_a_user_row_is_not_an_interruption() {
        // Cancelled before the first step: nothing was in flight, so nothing was lost mid-tool.
        let v = TurnVerdict::of(Ended::Cancelled, 1_000, Some(&user_row()), None);
        assert_eq!(v.kind, Kind::Cancelled);
        assert!(!died_mid_tool(Some(&user_row())));
    }

    #[test]
    fn an_empty_session_is_not_an_interruption() {
        assert!(!died_mid_tool(None));
    }

    #[test]
    fn the_budget_and_a_hook_stop_keep_their_own_words() {
        let b = TurnVerdict::of(Ended::BudgetReached, 1_000, None, None);
        assert_eq!(b.kind, Kind::Budget);
        assert_eq!(b.kind.as_str(), "budget");
        let s = TurnVerdict::of(
            Ended::Stopped,
            1_000,
            Some(&assistant_answering()),
            Some("stalled".into()),
        );
        assert_eq!(s.kind, Kind::Stopped);
        assert_eq!(s.note.as_deref(), Some("stalled"));
    }

    #[test]
    fn a_failure_keeps_the_sentence_and_an_answer_drops_it() {
        let f = TurnVerdict::of(
            Ended::Failed,
            1_000,
            None,
            Some("provider unreachable".into()),
        );
        assert_eq!(f.kind, Kind::Failed);
        assert_eq!(f.note.as_deref(), Some("provider unreachable"));
        let a = TurnVerdict::of(
            Ended::Answered,
            1_000,
            Some(&assistant_answering()),
            Some("should not be kept".into()),
        );
        assert!(a.note.is_none(), "an answer carries no note");
    }

    #[test]
    fn a_verdict_round_trips_through_json() {
        let v = TurnVerdict::of(Ended::Cancelled, 1_000, Some(&assistant_asking()), None);
        let json = serde_json::to_string(&v).unwrap();
        assert!(json.contains("\"interrupted\""), "{json}");
        let back: TurnVerdict = serde_json::from_str(&json).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn an_old_row_with_no_kind_reads_as_answered_not_as_a_failure() {
        // A session that never had a verdict stored is not a session that went wrong.
        let d: TurnVerdict = serde_json::from_str("{}").unwrap_or_default();
        assert_eq!(d.kind, Kind::Answered);
    }
}
