//! Durable approvals: the pending tool calls of a run, and the answer when it arrives.
//!
//! The approval gate is normally a question asked of whoever is driving the loop, and its answer
//! exists only in that process. That is fine until the process is not there — a CLI run in a
//! script, a dashboard tab that was closed, a shell that lost its terminal — and then a call the
//! model made is neither approved nor denied: it is simply unrecorded, and the transcript repairs
//! it on the next run as "interrupted". The intent is lost.
//!
//! This module is the small amount of state that fixes it, and deliberately nothing more: one row
//! per call the model made and the gate has not answered, keyed by the message that carried it
//! (`seq`, `ord`), with the answer written into the same row when it arrives. There is no second
//! state machine, no run registry and no job queue — a *run* is still just a transcript, and the
//! rows are only the answers that were not in it yet.
//!
//! Three answers, not two:
//!
//! - [`Decision::Allow`] runs the call;
//! - [`Decision::Deny`] answers it as declined, with the reason the model reads;
//! - [`Decision::Defer`] means *nobody has answered and the loop must not guess*. The call is
//!   recorded and the turn stops. Fail-closed: an unanswered gate is never an approval, and it is
//!   no longer a silent denial either.
//!
//! `Defer` is what makes the state durable without a daemon: the process that asked can exit, and
//! any later process can look at the same rows and answer them.

use crate::session::SessionStore;
use crate::Result;

/// Who answered a waiting call, for the `by` column (`#340`).
///
/// `user` is every answer that came through a person — `eclipse approve`, a card, a dashboard
/// button. `judge` is the aux route in `smart` mode. `policy` is reserved for a call a rule
/// settled without either, so the column's vocabulary is fixed before anything writes a third word.
pub const DECIDED_BY_USER: &str = "user";
/// The aux route in `smart` mode (`#340`).
pub const DECIDED_BY_JUDGE: &str = "judge";
/// A rule settled the call without a person and without the judge — today a card whose timer
/// ran out (`#825`), whose answer is a refusal by policy rather than by anybody's choice.
pub const DECIDED_BY_POLICY: &str = "policy";

/// Who refused a call, so the sentence the model reads names the right decider (`#825`).
///
/// The row has recorded this in its `by` column since `#340`, but the *tool result* did not:
/// every denial was spelled ``the user declined to run `shell`: …`` whichever approver produced
/// it, so a judge's refusal reached the transcript as a person's. A model told that reads it to
/// the person as fact, and the person has to work out for himself that nobody asked him.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decider {
    User,
    Judge,
    Policy,
}

impl Decider {
    /// The `by` column's word, which is also the vocabulary `approvals` has always stored.
    pub fn as_str(self) -> &'static str {
        match self {
            Decider::User => DECIDED_BY_USER,
            Decider::Judge => DECIDED_BY_JUDGE,
            Decider::Policy => DECIDED_BY_POLICY,
        }
    }

    /// The subject of the sentence the model reads. A timer is not a person, and saying so is
    /// the whole point: "an approval rule declined" is a different fact from "the user declined".
    fn actor(self) -> &'static str {
        match self {
            Decider::User => "the user",
            Decider::Judge => "the judge",
            Decider::Policy => "an approval rule",
        }
    }
}

/// One answer, and who gave it (`#825`).
///
/// [`Approver::decide`](crate::tools::Approver::decide) stays the three-valued answer it always
/// was; this is the same answer with the one fact the tool result needs to tell the truth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub decision: Decision,
    pub by: Decider,
}

impl Answered {
    /// The answer a timer gives: a refusal nobody made (`#825`).
    ///
    /// A card that lapses is not the person saying no — a fact the model used to be told backwards,
    /// and one that matters, because "you declined" is a sentence the model repeats to the person.
    pub fn timed_out() -> Self {
        Self {
            decision: Decision::Deny("the request timed out before anyone answered".to_string()),
            by: Decider::Policy,
        }
    }
}

/// The sentence a refused call returns to the model (`#825`).
///
/// One constructor, because `eclipse-web`'s call row marks a refusal by its opening: when the
/// judge's refusals were spelled differently, every judged denial drew as a call that succeeded.
pub fn declined(tool: &str, by: Decider, reason: &str) -> String {
    format!("{} declined to run `{tool}`: {reason}", by.actor())
}

/// Whether a tool result is a refusal, for the surfaces that mark one.
///
/// Two sentences the gate itself writes count, and only sentences it writes: the approval's
/// [`declined`] (`the user declined to run \`shell\`: …`) and the question tool's
/// [`crate::question::Answer::Declined`] (`declined: …`). Everything else is a tool that failed —
/// including a tool whose *output* happens to contain the word (`#2834`: `echo "PR declined" &&
/// false` drew the amber refusal mark on a red failure, and folded into the refusal above it).
pub fn is_declined(result: &str) -> bool {
    result.starts_with("declined: ")
        || [Decider::User, Decider::Judge, Decider::Policy]
            .iter()
            .any(|by| result.starts_with(&format!("{} declined to run `", by.actor())))
}

/// One call the model made, as the gate sees it: enough to ask, enough to re-run it later.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Pending {
    /// The model's id for this call, which is also how its result is matched back.
    pub call_id: String,
    pub tool: String,
    /// The one-liner the gate shows a human (`Tool::describe_call`).
    pub summary: String,
    /// The arguments as the call will run: what the model wrote, unless an `on_dispatch` hook
    /// repaired it before the gate saw it. This row — not the transcript — is what a resumed run
    /// replays, so it is what the human is shown and what actually happens.
    pub args: String,
    /// `#1112`: what the filesystem says about the paths this call names, resolved by the tool that
    /// owns the root at dispatch time. Empty for tools with nothing to check; the gate shows them
    /// to the judge so a ruling about a file does not have to guess.
    pub facts: Vec<String>,
}

impl Pending {
    /// `#1112`: carry the facts a ruling needs. A builder rather than a fifth argument, so every
    /// call site that has nothing to add keeps the shape it had.
    pub fn with_facts(mut self, facts: Vec<String>) -> Self {
        self.facts = facts;
        self
    }

    pub fn new(
        call_id: impl Into<String>,
        tool: impl Into<String>,
        summary: String,
        args: String,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            tool: tool.into(),
            summary,
            args,
            facts: Vec::new(),
        }
    }
}

/// The gate's answer to one call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    /// Declined, with the reason the model reads as the tool result. A denial is information:
    /// "the user declined" without a why teaches the model nothing.
    Deny(String),
    /// Not answered yet. The loop stops rather than deciding on the user's behalf.
    Defer,
}

impl Decision {
    /// How this answer is stored. `Defer` has no row value: a call with no decision *is* deferred,
    /// and storing "deferred" would make "waiting" look like an answer that had arrived.
    pub fn store(&self) -> Option<String> {
        match self {
            Decision::Allow => Some("allow".to_string()),
            Decision::Deny(reason) => Some(format!("deny:{reason}")),
            Decision::Defer => None,
        }
    }

    /// How this answer is stored **in the log**, which is not the same question as
    /// [`store`](Self::store) (`#831`).
    ///
    /// The pending table has no value for a deferral on purpose — a call with no decision *is*
    /// deferred, and storing "deferred" would make a waiting row look answered. The log is the
    /// other way round: a hand-off is the one row that says a person was asked, and `why` is the
    /// sentence the card carried. Without it an escalated call left no trace at all, so "the judge
    /// sent this to me and I allowed it" could not be read back afterwards.
    pub fn store_ruling(&self, why: Option<&str>) -> Option<String> {
        match self {
            Decision::Allow => Some("allow".to_string()),
            Decision::Deny(reason) => Some(format!("deny:{reason}")),
            Decision::Defer => Some(format!(
                "escalate:{}",
                why.unwrap_or("the judge passed this call to you")
            )),
        }
    }

    /// The inverse of [`store`](Self::store), for a row that has a decision column set.
    ///
    /// Fails closed (`#427`). This used to read anything without a `deny:` prefix as Allow, so a
    /// row this build did not write — an older scheme, a higher version's word, a hand-edited
    /// `state.db` — became an approval for a call nobody approved. An unknown answer is a denial
    /// that says what it did not understand; the only way to allow is to say `allow`.
    pub fn parse(stored: &str) -> Self {
        // `#831`: a log row for a call a judge sent to a person. The gate's answer at the moment it
        // was written was "nobody here decided", which is what `Defer` means — the person's own row
        // follows it in the log, and that one is an `allow` or a `deny`.
        if stored.starts_with("escalate:") {
            return Decision::Defer;
        }
        match stored.strip_prefix("deny:") {
            Some(reason) => Decision::Deny(reason.to_string()),
            None if stored == "allow" => Decision::Allow,
            None => Decision::Deny(format!(
                "the stored answer {stored:?} is not one this build understands, so the call was \
                 not run"
            )),
        }
    }
}

/// One line of the append-only log: a call, its answer, and who gave it (`#340`).
///
/// The waiting rows in `approvals` are deleted as soon as the answer reaches the transcript, so
/// this is what a later reader has: "what did the model wave through last week" is a query over
/// these, and it is answerable because nothing removes them.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Ruling {
    pub at_ms: i64,
    pub call_id: String,
    pub tool: String,
    pub summary: String,
    pub decision: Decision,
    pub by: String,
}

/// One stored row: a call, and the answer if one arrived.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PendingCall {
    /// The `seq` of the assistant message that carried the call.
    pub seq: i64,
    /// Its position within that message, so two calls can never collide on one row.
    pub ord: usize,
    pub call: Pending,
    pub decision: Option<Decision>,
    pub decided_ms: Option<i64>,
    /// Who answered: `user`, `judge` or `policy` (`#340`). `None` for a row that has no answer
    /// yet, and for one written before the column existed — nobody recorded it, and saying so is
    /// better than guessing a name.
    pub by: Option<String>,
    /// What this row is (`#3071`): a call **asking** for an answer, or the intent `#2993` records
    /// for a call before it is dispatched. Both carry a `NULL` decision while they are open, so
    /// this is the only thing that separates "the person owes this call an answer" from "this call
    /// is running right now".
    pub kind: RowKind,
}

/// Which of the two an `approvals` row is (`#3071`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RowKind {
    /// A call the gate deferred: nobody answered it, and the turn is stopped on it.
    Question,
    /// A call the run wrote down before dispatching it, so a death mid-flight leaves something to
    /// resume from (`#2993`). The run deletes this row the moment the call's result is stored.
    Intent,
}

impl RowKind {
    /// How it is stored in the `kind` column. Anything unrecognised reads as [`RowKind::Question`]:
    /// counting a row the build does not understand is the direction that shows a person a real
    /// call rather than hiding one.
    pub fn parse(stored: &str) -> Self {
        match stored {
            "intent" => RowKind::Intent,
            _ => RowKind::Question,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RowKind::Question => "question",
            RowKind::Intent => "intent",
        }
    }
}

impl PendingCall {
    /// Is somebody actually owed an answer for this row?
    ///
    /// `#3071`: an undecided **question** is waiting; an undecided **intent** is a call in flight.
    /// Before the `kind` column this read only `decision.is_none()`, so every running turn counted
    /// as a session holding a question for the person, and the dashboard offered to approve the
    /// call it was running.
    pub fn is_waiting(&self) -> bool {
        self.decision.is_none() && self.kind == RowKind::Question
    }
}

/// What a run left behind when it stopped on the gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub session: String,
    /// How many calls are waiting for an answer.
    pub calls: usize,
}

impl Waiting {
    /// The line a human needs: what is waiting and the command that resolves it.
    pub fn hint(&self) -> String {
        format!(
            "{} tool call(s) in {} waiting for an answer; run `eclipse approve {} --all` \
             (or `--index N`, `--deny <reason>`) to resolve them",
            self.calls, self.session, self.session
        )
    }
}

/// Record the calls of one assistant message as pending. An existing row is left alone: the same
/// call re-recorded has the same answer or none, and overwriting it would lose a decision that
/// arrived while the run was stopping.
pub fn record(store: &SessionStore, session: &str, seq: i64, calls: &[Pending]) -> Result<()> {
    store.record_pending(session, seq, calls)
}

/// Record `calls` as pending, starting at `ord` — the position `calls[0]` holds in the assistant
/// message that carried it.
///
/// A caller that records a turn's deferred calls one at a time must pass each call's own position.
/// `ord` is half the row's key, so writing them all at 0 makes the second one collide with the
/// first and `ON CONFLICT DO NOTHING` drops it (#547).
pub fn record_at(
    store: &SessionStore,
    session: &str,
    seq: i64,
    ord: usize,
    calls: &[Pending],
) -> Result<()> {
    store.record_pending_at(session, seq, ord, calls)
}

/// `#3071`: record the **intent** to run `calls`, before any of them is dispatched (`#2993`).
///
/// This is not a question and nobody owes it an answer: it exists so a run that dies mid-flight
/// leaves something the next run can ask about. [`waiting`] and
/// [`SessionStore::waiting_counts`](crate::SessionStore::waiting_counts) skip it, and
/// [`defer_at`] promotes it the moment the gate really does defer the call.
pub fn record_intent_at(
    store: &SessionStore,
    session: &str,
    seq: i64,
    ord: usize,
    calls: &[Pending],
) -> Result<()> {
    store.record_intent_at(session, seq, ord, calls)
}

/// `#3071`: the gate deferred this call, so the intent row it already has is now a question.
///
/// The intent is recorded before the batch is dispatched and its insert leaves an existing row
/// alone, so the deferral arm has nothing to insert — this is what makes the row visible to the
/// count and to `eclipse approve --list` instead.
pub fn defer_at(store: &SessionStore, session: &str, seq: i64, ord: usize) -> Result<()> {
    store.defer_pending_at(session, seq, ord)
}

/// The calls waiting for an answer, oldest first.
pub fn waiting(store: &SessionStore, session: &str) -> Result<Vec<PendingCall>> {
    Ok(store
        .pending_calls(session)?
        .into_iter()
        .filter(PendingCall::is_waiting)
        .collect())
}

/// Answer one waiting call by position, counting from 1 in the order `waiting` prints them.
pub fn answer(
    store: &SessionStore,
    session: &str,
    index: usize,
    decision: &Decision,
) -> Result<()> {
    let waiting = waiting(store, session)?;
    // `--index 0` used to be `saturating_sub(1)` == 0, so it silently answered the *first* call: an
    // operator asking for nothing got the one thing they did not ask for (`#427`). The numbers a
    // person sees in `eclipse approve` start at 1.
    let Some(position) = index.checked_sub(1) else {
        return Err(crate::Error::Session(
            "call numbers start at 1: there is no call 0 to answer".into(),
        ));
    };
    let Some(row) = waiting.get(position) else {
        return Err(crate::Error::Session(format!(
            "there is no waiting call {index} in {session}: {} waiting",
            waiting.len()
        )));
    };
    store.decide_pending(session, row.seq, row.ord, decision, DECIDED_BY_USER)
}

/// Answer every waiting call.
pub fn answer_all(store: &SessionStore, session: &str, decision: &Decision) -> Result<usize> {
    let waiting = waiting(store, session)?;
    for row in &waiting {
        store.decide_pending(session, row.seq, row.ord, decision, DECIDED_BY_USER)?;
    }
    Ok(waiting.len())
}

/// What the store says about one call. Used by the resumed run, which must run exactly what was
/// approved and nothing else.
///
/// Three answers, not two: `None` is no row at all — a call the resumed tool made itself, which is
/// a new question — and `Some(None)` is a row nobody has answered. Collapsing them made an
/// unanswered row reach the live gate, which is the opposite of failing closed (`#556`).
pub fn decision_for(
    store: &SessionStore,
    session: &str,
    call_id: &str,
) -> Result<Option<Option<Decision>>> {
    Ok(store
        .pending_calls(session)?
        .into_iter()
        .find(|row| row.call.call_id == call_id)
        .map(|row| row.decision))
}

/// The store's answers, asked of the gate that replays a paused turn.
///
/// A resumed call is not asked of the user again: the answer is already in the row. But a call the
/// resumed tool makes *itself* — a subagent's, or one a router re-dispatches — is a new decision
/// with no row, and that one goes to the live gate as usual rather than being waved through by
/// association. `Defer` for a row that has gone missing is the fail-closed answer: the transcript
/// says this call was waiting, so nothing else may stand in for the answer.
pub struct Recorded<'a> {
    store: &'a SessionStore,
    session: &'a str,
    inner: &'a dyn crate::tools::Approver,
}

impl<'a> Recorded<'a> {
    pub fn new(
        store: &'a SessionStore,
        session: &'a str,
        inner: &'a dyn crate::tools::Approver,
    ) -> Self {
        Self {
            store,
            session,
            inner,
        }
    }
}

#[async_trait::async_trait]
impl crate::tools::Approver for Recorded<'_> {
    async fn decide(&self, call: &Pending) -> Decision {
        self.answer(call).await.decision
    }

    /// The stored answer, with the decider the row does not carry (`#825`).
    ///
    /// Every row that reaches here was written by `eclipse approve` or a card — that is, by a
    /// person — so the default decider is right; a call with no row at all is a new question and
    /// goes to the live gate, which answers for itself.
    async fn answer(&self, call: &Pending) -> crate::approvals::Answered {
        match decision_for(self.store, self.session, &call.call_id) {
            Ok(Some(Some(decision))) => Answered {
                decision,
                by: Decider::User,
            },
            // The row exists and has no answer: the transcript says a person was asked, so nothing
            // else may answer for them (#556).
            Ok(Some(None)) => Answered {
                decision: Decision::Defer,
                by: Decider::User,
            },
            // No row at all: a call the resumed tool made itself, which is a new question.
            Ok(None) => self.inner.answer(call).await,
            Err(_) => Answered {
                decision: Decision::Defer,
                by: Decider::User,
            },
        }
    }

    fn can_ask(&self) -> bool {
        self.inner.can_ask()
    }

    /// The question a paused run replays is asked of the live gate (`#1223`).
    ///
    /// A resumed turn replays the assistant message that carried the `question` call, and the
    /// stored row holds a *decision*, never words — so there is nothing here to answer with. What
    /// this used to inherit was `Approver::ask`'s default, "nothing in this run can put a question
    /// to a person", which made the hint `eclipse approve <session> --all` the user sees promise
    /// something the replay could not deliver: the model was told it was alone and walked on.
    /// Forwarding is the honest reading of "a person is there, ask them again", and it is the same
    /// omission `#962` found one layer up.
    async fn ask(&self, asked: &crate::question::Asked) -> crate::question::Answer {
        self.inner.ask(asked).await
    }

    /// `#2620`: the same omission one layer down — a resumed `sudo` could not reach the person in
    /// front of the live gate, because `Approver::ask_secret`'s default refusal was inherited.
    async fn ask_secret(
        &self,
        asked: &crate::question::SecretAsked,
    ) -> crate::question::SecretAnswer {
        self.inner.ask_secret(asked).await
    }
}

#[cfg(test)]
mod tests;
