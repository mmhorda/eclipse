//! What `question` refuses to draw, and the words it hands back.
//!
//! The rules are asserted on the message as well as on the error: a model that reads "invalid
//! arguments" learns nothing, and the next call breaks the same rule.

use super::*;
use serde_json::json;

fn ask(question: &str, options: &[&str]) -> Value {
    json!({
        "question": question,
        "options": options.iter().map(|l| json!({ "label": l })).collect::<Vec<_>>(),
    })
}

#[test]
fn a_well_formed_question_is_read_into_its_parts() {
    let asked = Asked::parse(&json!({
        "question": "Which crate owns the retry?",
        "options": [
            { "label": "eclipse-core", "description": "the loop's own retries" },
            { "label": "eclipse-gateway" },
        ],
        "multi": true,
    }))
    .expect("well-formed");
    assert_eq!(asked.question, "Which crate owns the retry?");
    assert_eq!(asked.labels(), vec!["eclipse-core", "eclipse-gateway"]);
    assert_eq!(
        asked.options[0].description.as_deref(),
        Some("the loop's own retries")
    );
    assert_eq!(asked.options[1].description, None);
    assert!(asked.multi);
    assert!(asked.offers("eclipse-gateway"));
    assert!(!asked.offers("eclipse-web"));
    assert_eq!(
        asked.summary(),
        "Which crate owns the retry? (2 options)",
        "the one-liner a front shows above the rows"
    );
}

#[test]
fn a_malformed_call_is_an_error_that_names_the_rule() {
    // One option: an instruction with a receipt.
    let e = Asked::parse(&ask("Which one?", &["only"])).expect_err("one option");
    assert!(e.contains("between 2 and 9"), "{e}");

    // Ten options in one call: the cap has a ceiling, not a slope.
    let labels: Vec<String> = (1..=10).map(|n| format!("option {n}")).collect();
    let many: Vec<&str> = labels.iter().map(String::as_str).collect();
    let e = Asked::parse(&ask("Which one?", &many)).expect_err("ten options");
    assert!(e.contains("between 2 and 9") && e.contains("10"), "{e}");

    // Duplicates: two rows a person cannot tell apart are one row.
    let e = Asked::parse(&ask("Which?", &["a", "b", "a"])).expect_err("duplicate labels");
    assert!(e.contains("repeats") && e.contains("option 3"), "{e}");

    // Empty question, and one that is only whitespace.
    let e = Asked::parse(&ask("   ", &["a", "b"])).expect_err("empty question");
    assert!(e.contains("empty"), "{e}");

    // An empty label, and one longer than a row.
    let e = Asked::parse(&ask("Which?", &["a", "  "])).expect_err("empty label");
    assert!(e.contains("option 2") && e.contains("empty"), "{e}");
    let long = "x".repeat(MAX_LABEL + 1);
    let e = Asked::parse(&ask("Which?", &["a", &long])).expect_err("long label");
    assert!(e.contains(&MAX_LABEL.to_string()), "{e}");

    // A question that is a paragraph.
    let e = Asked::parse(&ask("line one\nline two", &["a", "b"])).expect_err("two lines");
    assert!(e.contains("one line"), "{e}");

    // The shapes that are not a question at all.
    let e = Asked::parse(&json!("which?")).expect_err("a string");
    assert!(e.contains("`question` takes an object"), "{e}");
    let e = Asked::parse(&json!({ "options": [{ "label": "a" }, { "label": "b" }] }))
        .expect_err("no question");
    assert!(e.contains("`question` is required"), "{e}");
    let e = Asked::parse(&json!({ "question": "which?" })).expect_err("no options");
    assert!(e.contains("`options` is required"), "{e}");
    let e = Asked::parse(&json!({ "question": "which?", "options": "a, b" }))
        .expect_err("options is not an array");
    assert!(e.contains("`options` must be an array"), "{e}");
    let e =
        Asked::parse(&json!({ "question": 7, "options": [] })).expect_err("question is a number");
    assert!(e.contains("`question` must be a string"), "{e}");
    let e = Asked::parse(&json!({
        "question": "which?",
        "options": [{ "label": "a" }, { "label": "b" }],
        "multi": "yes",
    }))
    .expect_err("multi is not a boolean");
    assert!(e.contains("`multi` must be a boolean"), "{e}");
}

/// The answer is words. A single choice is the label itself, because a bullet in front of one
/// word is noise the model then has to strip.
#[test]
fn an_answer_reaches_the_model_as_the_label_verbatim() {
    assert_eq!(
        Answer::Answered(vec!["eclipse-gateway".into()]).result(),
        "eclipse-gateway"
    );
    assert_eq!(
        Answer::Answered(vec!["a".into(), "b".into()]).result(),
        "- a\n- b"
    );
    // Typed text is an answer like any other: it is what the person wrote, not a label.
    assert_eq!(
        Answer::Answered(vec!["neither — the retry lives in the proxy".into()]).result(),
        "neither — the retry lives in the proxy"
    );
    // Trimmed, and empty entries dropped: a stray space is not a second answer.
    assert_eq!(
        Answer::answered(vec![" a ".into(), "   ".into()]),
        Answer::Answered(vec!["a".into()])
    );
}

/// Dismissing is a decline with a reason, never option 1 — and an empty answer is a dismissal,
/// because that is what it is.
#[test]
fn no_path_turns_a_dismissal_into_an_option() {
    assert_eq!(
        Answer::answered(Vec::new()),
        Answer::Declined("the question was dismissed without an answer".into())
    );
    let declining = Answer::Declined("escape was pressed".into()).result();
    assert!(
        declining.contains("declined: escape was pressed"),
        "{declining}"
    );
    assert!(
        declining.contains("proceed on a stated assumption"),
        "the model is told what to do instead: {declining}"
    );
    // The sentence a front without a person hands the model names what it is.
    assert!(Answer::Deferred.result().contains("waiting"));
}

/// A front that only answers questions, so the loop's side of `#714` can be read without a terminal.
struct Words(Answer);

#[async_trait::async_trait]
impl crate::tools::Approver for Words {
    async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
        crate::approvals::Decision::Deny("this front approves nothing".to_string())
    }

    async fn ask(&self, _: &Asked) -> Answer {
        self.0.clone()
    }
}

/// Nobody answers, and the run stops waiting.
struct Defers;

#[async_trait::async_trait]
impl crate::tools::Approver for Defers {
    async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
        crate::approvals::Decision::Defer
    }

    async fn ask(&self, _: &Asked) -> Answer {
        Answer::Deferred
    }
}

/// A registry holding the question tool and nothing else: the dispatch, its policy and its result
/// are what the loop's side of `#714` is asserted on.
fn only_the_question() -> crate::tools::ToolRegistry {
    let mut registry = crate::tools::ToolRegistry::new(64_000);
    registry.register(
        std::sync::Arc::new(crate::tools::Question),
        crate::config::Policy::Allow,
    );
    registry
}

fn question_call() -> String {
    json!({
        "question": "Which crate owns the retry?",
        "options": [
            { "label": "eclipse-core" },
            { "label": "eclipse-gateway" },
        ],
    })
    .to_string()
}

/// `Done when`, first bullet: the model reads the label it was given, verbatim, as the tool result
/// — and the same for words the model never offered.
#[tokio::test]
async fn the_model_reads_the_words_a_person_chose() {
    let registry = only_the_question();
    let run = crate::tools::RunScope::new("s1");
    let gate = Words(Answer::Answered(vec!["eclipse-gateway".into()]));
    let out = registry
        .dispatch_scoped("question", &question_call(), &gate, Some("c1"), &run)
        .await;
    assert!(!out.is_error && !out.deferred, "{out:?}");
    assert_eq!(out.output, "eclipse-gateway");

    // The free-text row: the answer is the person's line, not a label the model offered.
    let gate = Words(Answer::Answered(vec![
        "neither: the retry lives in the proxy".into(),
    ]));
    let out = registry
        .dispatch_scoped("question", &question_call(), &gate, Some("c2"), &run)
        .await;
    assert_eq!(out.output, "neither: the retry lives in the proxy");
    let asked = Asked::parse(&serde_json::from_str(&question_call()).unwrap()).unwrap();
    assert!(
        !asked.offers(&out.output),
        "the model was offered no such label"
    );
}

/// Second half of that bullet: a decline is information, and it never becomes option 1.
#[tokio::test]
async fn a_declined_question_teaches_the_model_what_to_do_instead() {
    let registry = only_the_question();
    let run = crate::tools::RunScope::new("s1");
    let gate = Words(Answer::Declined("escape was pressed".into()));
    let out = registry
        .dispatch_scoped("question", &question_call(), &gate, Some("c1"), &run)
        .await;
    assert!(!out.deferred, "a decline is an answer, not a wait: {out:?}");
    assert!(
        out.output.contains("declined: escape was pressed"),
        "{}",
        out.output
    );
    assert!(out.output.contains("stated assumption"), "{}", out.output);
    assert!(
        !out.output.contains("eclipse-core"),
        "no path yields option 1: {}",
        out.output
    );
}

/// Fourth bullet: an unattended run answers with one sentence naming what it is, and the run
/// continues on that sentence instead of stopping.
#[tokio::test]
async fn an_unattended_run_is_told_that_nobody_can_answer() {
    let registry = only_the_question();
    let run = crate::tools::RunScope::new("s1");
    let out = registry
        .dispatch_scoped(
            "question",
            &question_call(),
            &crate::tools::AllowAll,
            Some("c1"),
            &run,
        )
        .await;
    assert!(!out.deferred, "the run carries on: {out:?}");
    assert!(!out.is_error, "{out:?}");
    assert!(
        out.output.contains("`--yes` approves tool calls"),
        "{}",
        out.output
    );
    assert!(out.output.contains("stated assumption"), "{}", out.output);

    // Nobody answers: the run stops waiting rather than inventing a choice.
    let asked = question_call();
    let out = registry
        .dispatch_scoped("question", &asked, &Defers, Some("c2"), &run)
        .await;
    assert!(out.deferred, "an unanswered question is a wait: {out:?}");
}

/// A malformed call is the model's error to read, and it is never a rendered menu.
#[tokio::test]
async fn a_malformed_question_is_a_tool_error_not_a_menu() {
    let registry = only_the_question();
    let run = crate::tools::RunScope::new("s1");
    let gate = Words(Answer::Answered(vec!["x".into()]));
    let out = registry
        .dispatch_scoped(
            "question",
            &json!({ "question": "Which?", "options": [{ "label": "only" }] }).to_string(),
            &gate,
            Some("c1"),
            &run,
        )
        .await;
    assert!(out.is_error, "{out:?}");
    assert!(out.output.contains("between 2 and 9"), "{}", out.output);
    assert!(
        !out.output.contains("only"),
        "no menu was drawn: {}",
        out.output
    );
}
