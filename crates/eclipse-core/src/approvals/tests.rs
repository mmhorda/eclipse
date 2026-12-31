use super::*;
use crate::message::Message;
use crate::session::SessionStore;
use crate::tools::{Approver, ToolRegistry};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn store() -> (SessionStore, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.keep();
    (SessionStore::new(path.join("sessions")), path)
}

/// The model's call, as the message type stores it.
fn tool_call(id: &str, tool: &str) -> crate::message::ToolCall {
    crate::message::ToolCall {
        id: id.to_string(),
        kind: "function".to_string(),
        function: crate::message::FunctionCall {
            name: tool.to_string(),
            arguments: "{}".to_string(),
        },
    }
}

fn call(id: &str, tool: &str) -> Pending {
    Pending::new(
        id,
        tool,
        format!("{tool} the thing"),
        format!(r#"{{"path":"{tool}.txt"}}"#),
    )
}

#[test]
fn a_deferral_is_stored_as_no_answer_at_all() {
    assert_eq!(Decision::Allow.store().as_deref(), Some("allow"));
    assert_eq!(
        Decision::Deny("because".into()).store().as_deref(),
        Some("deny:because")
    );
    // The distinction the whole module exists for: waiting is the absence of a row value, not a
    // fourth word that a reader could confuse with an answer.
    assert_eq!(Decision::Defer.store(), None);
    assert_eq!(Decision::parse("allow"), Decision::Allow);
    assert_eq!(
        Decision::parse("deny:no, that path is outside the workspace"),
        Decision::Deny("no, that path is outside the workspace".into())
    );
}

/// `#427`: the reader used to take anything that was not a `deny:` for an approval, so a row this
/// build did not write became consent for a call nobody consented to. Only the word means allow.
#[test]
fn an_answer_this_build_does_not_understand_is_a_denial() {
    for stored in ["", "Allow", "allow ", "yes", "approve", "1", "ok"] {
        match Decision::parse(stored) {
            Decision::Deny(reason) => assert!(
                reason.contains(stored.trim()) || reason.contains("does not understand"),
                "{stored:?} denied with a reason that names it: {reason}"
            ),
            other => panic!("{stored:?} must not read as {other:?}"),
        }
    }
    // And the two words the CLI writes keep working, including a denial with an empty reason.
    assert_eq!(Decision::parse("allow"), Decision::Allow);
    assert_eq!(Decision::parse("deny:"), Decision::Deny(String::new()));
}

/// `#427`: `--index 0` was `saturating_sub(1)` == 0, so asking for nothing answered the first
/// call — the one answer the operator did not give.
#[test]
fn call_number_zero_is_refused_rather_than_answered_with_the_first_call() {
    let (store, _dir) = store();
    store.append("s1", &Message::user("do one thing")).unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(None, vec![tool_call("c1", "write_file")]),
        )
        .unwrap();
    record(&store, "s1", seq, &[call("c1", "write_file")]).unwrap();

    let err = answer(&store, "s1", 0, &Decision::Allow).expect_err("0 is not a call");
    assert!(err.to_string().contains("start at 1"), "{err}");
    assert!(
        waiting(&store, "s1").unwrap()[0].is_waiting(),
        "nothing was answered by the refusal"
    );
    // 1 is the first call, and it is still answerable by its number.
    answer(&store, "s1", 1, &Decision::Allow).unwrap();
    assert!(
        waiting(&store, "s1").unwrap().is_empty(),
        "the answer landed and nothing keeps waiting"
    );
    assert_eq!(
        store.pending_calls("s1").unwrap()[0]
            .decision
            .as_ref()
            .map(|d| d.store()),
        Some(Some("allow".into())),
        "the row is answered, not deleted"
    );
}

#[test]
fn recorded_calls_wait_in_the_order_the_model_made_them() {
    let (store, _dir) = store();
    store
        .append("s1", &Message::user("touch two files"))
        .unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(
                None,
                vec![tool_call("c1", "write_file"), tool_call("c2", "patch")],
            ),
        )
        .unwrap();

    record(
        &store,
        "s1",
        seq,
        &[call("c1", "write_file"), call("c2", "patch")],
    )
    .unwrap();
    let waiting = waiting(&store, "s1").unwrap();
    assert_eq!(waiting.len(), 2);
    assert_eq!(waiting[0].call.tool, "write_file");
    assert_eq!(waiting[1].call.tool, "patch");
    assert!(waiting.iter().all(PendingCall::is_waiting));
}

#[test]
fn an_answer_lands_on_the_call_it_was_meant_for_and_the_others_keep_waiting() {
    let (store, _dir) = store();
    store.append("s1", &Message::user("do two things")).unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(
                None,
                vec![tool_call("c1", "write_file"), tool_call("c2", "shell")],
            ),
        )
        .unwrap();
    record(
        &store,
        "s1",
        seq,
        &[call("c1", "write_file"), call("c2", "shell")],
    )
    .unwrap();

    // `--index 2` is the second waiting call, counting from one, in the order they were printed.
    answer(&store, "s1", 2, &Decision::Allow).unwrap();
    let waiting = waiting(&store, "s1").unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].call.call_id, "c1");
    assert_eq!(
        decision_for(&store, "s1", "c2").unwrap(),
        Some(Some(Decision::Allow)),
        "the answer has to be findable by the call it belongs to"
    );
    // `c1` is still waiting: a row with no answer, which is not the same thing as no row at all
    // — the distinction the resumed gate needs to fail closed (`#556`). This assertion used to say
    // `None`, which is what made the two cases indistinguishable.
    assert_eq!(decision_for(&store, "s1", "c1").unwrap(), Some(None));
}

/// `#556`: a row that exists and has no answer must fail closed.
///
/// It used to fall through to the live approver, so a fresh decision stood in for the one a person
/// was asked to make — the opposite of what this module's own doc says a missing answer means.
#[tokio::test]
async fn a_row_nobody_answered_defers_instead_of_asking_the_live_gate() {
    let (store, _dir) = store();
    store.append("s1", &Message::user("touch it")).unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(None, vec![tool_call("c1", "shell")]),
        )
        .unwrap();
    record(&store, "s1", seq, &[call("c1", "shell")]).unwrap();

    let waiting = waiting(&store, "s1").unwrap();
    let gate = Recorded::new(&store, "s1", &crate::tools::AllowAll);
    assert_eq!(
        gate.decide(&waiting[0].call).await,
        Decision::Defer,
        "an unanswered row is not an invitation to ask again"
    );

    // The same gate with no row at all is a new question, and the live gate may answer it.
    let fresh = call("c9", "read_file");
    assert_eq!(gate.decide(&fresh).await, Decision::Allow);
}

/// `#1223`: a replayed question reaches the live gate instead of `Approver::ask`'s default.
///
/// The default answers "nothing in this run can put a question to a person", so the hint a paused
/// session prints — `eclipse approve <session> --all` — promised a replay that could not deliver.
/// The row carries a decision and never words, so the only honest answer is to ask the person
/// again through the gate the resuming front actually has.
#[tokio::test]
async fn a_replayed_question_is_asked_of_the_live_gate() {
    use crate::tools::Approver as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Asking(std::sync::Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl crate::tools::Approver for Asking {
        async fn decide(&self, _: &Pending) -> Decision {
            Decision::Allow
        }

        async fn ask(&self, asked: &crate::question::Asked) -> crate::question::Answer {
            self.0.fetch_add(1, Ordering::SeqCst);
            crate::question::Answer::Answered(vec![asked.question.clone()])
        }
    }

    let (store, _dir) = store();
    let asked_count = std::sync::Arc::new(AtomicUsize::new(0));
    let inner = Asking(asked_count.clone());
    let gate = Recorded::new(&store, "s1", &inner);
    let asked = crate::question::Asked::parse(&serde_json::json!({ "question": "which crate?", "options": [{ "label": "core" }, { "label": "web" }] }))
        .expect("well-formed");
    assert_eq!(
        gate.ask(&asked).await,
        crate::question::Answer::Answered(vec!["which crate?".to_string()]),
        "the inner gate answered, not the default refusal"
    );
    assert_eq!(
        asked_count.load(Ordering::SeqCst),
        1,
        "the person was asked again"
    );
}

#[test]
fn an_index_nobody_answered_is_refused_rather_than_ignored() {
    let (store, _dir) = store();
    store.append("s1", &Message::user("one thing")).unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(None, vec![tool_call("c1", "shell")]),
        )
        .unwrap();
    record(&store, "s1", seq, &[call("c1", "shell")]).unwrap();

    let e = answer(&store, "s1", 4, &Decision::Allow).expect_err("there is no fourth waiting call");
    let text = e.to_string();
    assert!(
        text.contains("no waiting call 4") && text.contains("1 waiting"),
        "the error has to say what is actually waiting: {text}"
    );
    // And it changed nothing.
    assert_eq!(waiting(&store, "s1").unwrap().len(), 1);
}

#[test]
fn recording_the_same_calls_again_does_not_erase_a_decision_that_arrived() {
    // The race the module has to survive: a run records its calls, an answer arrives from another
    // process, and the run — still stopping — records them once more on its way out. The second
    // recording is the same fact and must not overwrite the newer one.
    let (store, _dir) = store();
    store.append("s1", &Message::user("write")).unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(None, vec![tool_call("c1", "shell")]),
        )
        .unwrap();
    record(&store, "s1", seq, &[call("c1", "shell")]).unwrap();
    answer_all(&store, "s1", &Decision::Deny("not that program".into())).unwrap();
    record(&store, "s1", seq, &[call("c1", "shell")]).unwrap();

    assert_eq!(
        decision_for(&store, "s1", "c1").unwrap(),
        Some(Some(Decision::Deny("not that program".into())))
    );
    assert!(waiting(&store, "s1").unwrap().is_empty());
}

#[test]
fn answering_everything_reports_how_many_it_answered() {
    let (store, _dir) = store();
    store.append("s1", &Message::user("three calls")).unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(
                None,
                vec![
                    tool_call("a", "write_file"),
                    tool_call("b", "patch"),
                    tool_call("c", "shell"),
                ],
            ),
        )
        .unwrap();
    record(
        &store,
        "s1",
        seq,
        &[
            call("a", "write_file"),
            call("b", "patch"),
            call("c", "shell"),
        ],
    )
    .unwrap();
    assert_eq!(answer_all(&store, "s1", &Decision::Allow).unwrap(), 3);
    assert_eq!(answer_all(&store, "s1", &Decision::Allow).unwrap(), 0);
    assert_eq!(store.clear_pending("s1").unwrap(), 3);
    assert!(store.pending_calls("s1").unwrap().is_empty());
}

#[tokio::test]
async fn a_deferred_gate_runs_nothing_and_reports_that_nothing_was_answered() {
    // The trait-level half of the contract: `Defer` is not a denial dressed up. Nothing runs, the
    // outcome says so, and the caller is told to stop rather than to feed the model a result.
    struct Deferring(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl Approver for Deferring {
        async fn decide(&self, _: &crate::approvals::Pending) -> Decision {
            self.0.fetch_add(1, Ordering::SeqCst);
            Decision::Defer
        }
    }

    struct Ran(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl crate::tools::Tool for Ran {
        fn name(&self) -> &str {
            "side_effect"
        }
        fn description(&self) -> &str {
            "records that it ran"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn call(
            &self,
            _: serde_json::Value,
        ) -> std::result::Result<String, crate::tools::ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("ran".into())
        }
    }

    let asked = Arc::new(AtomicUsize::new(0));
    let ran = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new(4096);
    registry.register(Arc::new(Ran(Arc::clone(&ran))), crate::config::Policy::Ask);

    let outcome = registry
        .dispatch("side_effect", "{}", &Deferring(Arc::clone(&asked)))
        .await;
    assert_eq!(asked.load(Ordering::SeqCst), 1, "the gate was asked");
    assert_eq!(ran.load(Ordering::SeqCst), 0, "and nothing ran");
    assert!(outcome.deferred, "the loop needs to know to stop");
    assert!(outcome.is_error, "not running is not success");
    assert!(!outcome.malformed, "a deferral is not a malformed call");
}

/// `#3071`: a call in flight is not a session waiting for a person.
///
/// `#2993` records a row for every call of a batch before any of them is dispatched, so an
/// undecided row is the ordinary state of a call that is *running*. Counting those as waiting is
/// how the dashboard came to offer `1 waiting — press to approve it and carry the turn on` about
/// the call it was in the middle of running, and how pressing it reached `resume_session`'s
/// one-run-per-session guard instead of doing anything.
///
/// Both sides are asserted: the intent row is not counted, and the deferred row is.
#[test]
fn a_call_in_flight_is_not_waiting_for_an_answer() {
    let (store, _dir) = store();
    store.append("s1", &Message::user("do two things")).unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(
                None,
                vec![tool_call("c1", "write_file"), tool_call("c2", "shell")],
            ),
        )
        .unwrap();

    // Both calls are recorded as intents before either is dispatched — what the runtime does for
    // every batch. Neither is a question anybody has been asked.
    store
        .record_intent_at("s1", seq, 0, &[call("c1", "write_file")])
        .unwrap();
    store
        .record_intent_at("s1", seq, 1, &[call("c2", "shell")])
        .unwrap();
    assert!(
        waiting(&store, "s1").unwrap().is_empty(),
        "a call in flight has nobody waiting on it"
    );
    assert_eq!(
        store
            .waiting_counts()
            .unwrap()
            .get("s1")
            .copied()
            .unwrap_or(0),
        0,
        "and the sidebar counts nothing for it"
    );

    // The gate defers `c2`: that one really is a question now, and exactly one of them is.
    store
        .record_pending_at("s1", seq, 1, &[call("c2", "shell")])
        .unwrap();
    defer_at(&store, "s1", seq, 1).unwrap();
    let still = waiting(&store, "s1").unwrap();
    assert_eq!(still.len(), 1, "one deferred call is one waiting call");
    assert_eq!(still[0].call.call_id, "c2");
    assert_eq!(
        store
            .waiting_counts()
            .unwrap()
            .get("s1")
            .copied()
            .unwrap_or(0),
        1,
        "and the count agrees with the rows"
    );
    // `c1`'s row is untouched by the deferral of its sibling: it is still an intent.
    let rows = store.pending_calls("s1").unwrap();
    let inflight = rows
        .iter()
        .find(|r| r.call.call_id == "c1")
        .expect("the in-flight call is still on record");
    assert_eq!(inflight.kind, RowKind::Intent);
    assert!(!inflight.is_waiting());
}

/// `#3071`: a question's answer is not the same thing as its row going away, and promoting an
/// intent must not undo a decision that arrived while the run was stopping.
#[test]
fn promoting_an_intent_leaves_an_answer_that_already_arrived_alone() {
    let (store, _dir) = store();
    store.append("s1", &Message::user("one thing")).unwrap();
    let seq = store
        .append_seq(
            "s1",
            &Message::assistant_tool_calls(None, vec![tool_call("c1", "write_file")]),
        )
        .unwrap();
    store
        .record_intent_at("s1", seq, 0, &[call("c1", "write_file")])
        .unwrap();
    answer(&store, "s1", 1, &Decision::Allow).expect_err("nothing is waiting to answer yet");
    store
        .decide_pending("s1", seq, 0, &Decision::Allow, "user")
        .unwrap();
    defer_at(&store, "s1", seq, 0).unwrap();
    let row = &store.pending_calls("s1").unwrap()[0];
    assert_eq!(
        row.decision,
        Some(Decision::Allow),
        "the decision that arrived first is not rewritten: {row:?}"
    );
    assert!(
        !row.is_waiting(),
        "an answered row is not waiting whatever kind it is: {row:?}"
    );
}
