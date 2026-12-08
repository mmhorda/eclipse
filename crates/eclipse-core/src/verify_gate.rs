//! The gate behind `eclipse verify` (`#1229`, part B): a run that wrote files is not finished
//! until the recipe the workspace declares has been run.
//!
//! Part A shipped a command nobody has to run. This is the half that makes it unavoidable, and it
//! is written as three small pieces so each can be judged on its own:
//!
//! - [`Gate`] is the mode, from `[agent] verify_gate`: `off`, `warn` (the default), `block`.
//! - [`decide`] is *policy only* — a report plus a mode becomes a [`Decision`]. It runs no process
//!   and touches no state, so the whole table below is testable without a model or a filesystem.
//! - [`gate`] is the one function that looks at the world: did this run write inside the workspace,
//!   does the workspace declare a recipe, what does the recipe say.
//!
//! ## Why `warn` is the default
//!
//! A recipe is a project's claim about how it is checked, and a wrong one is worse than none: a
//! stale `test` command turns a working run into a red one, and a red one that blocks would stop
//! work on a tree somebody else configured months ago. So the shipped default states the outcome
//! and lets the run end. `block` is opt-in per install, and what it buys is the thing part A could
//! not: a failing phase comes back to the model as work to do, not as a sentence to read.
//!
//! `unverified` never blocks in either mode. It is not a failure — it is the honest report that
//! nothing was proven, and there is nothing for the model to fix until the project declares a test
//! command. It is still *stated*, because a silent `unverified` is exactly the "it's verified"
//! sentence `#1229` was filed about.

use crate::verify::{self, Report, Verdict};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// How many times a blocking gate may hand a failing phase back to the model.
///
/// Two, not unlimited: the first retry is the model getting a real diagnosis, the second is it
/// getting a chance after a partial fix. Past that, the loop is the model failing to converge and
/// the honest output is the failure, stated, rather than a budget spent rediscovering it.
pub const MAX_ATTEMPTS: usize = 2;

/// `[agent] verify_gate`: what a run does when the workspace recipe does not pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Gate {
    /// Say nothing. The command is still there for a person to run.
    Off,
    /// State the outcome in the answer, and let the run finish.
    #[default]
    Warn,
    /// A failing phase goes back to the model as work to do, [`MAX_ATTEMPTS`] times at most.
    Block,
}

impl std::fmt::Display for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Off => "off",
            Self::Warn => "warn",
            Self::Block => "block",
        })
    }
}

/// What the runtime should do about one report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Nothing to say: the recipe passed, or there is no recipe.
    Silent,
    /// Add this sentence to the answer the run is about to give.
    Notify(String),
    /// Not finished: hand this back to the model as a user message and let it work.
    Retry(String),
}

/// Policy: a report and a mode become a decision.
///
/// `attempts` is how many retries this run has already spent, so the gate cannot loop.
pub fn decide(gate: Gate, report: &Report, attempts: usize) -> Decision {
    // `off` is honoured here, not only in [`gate`]: the policy table should be right for every
    // caller, and a mode that a function accepts but ignores is a trap for the next one.
    if gate == Gate::Off {
        return Decision::Silent;
    }
    match report.verdict {
        Verdict::Pass => Decision::Silent,
        // Not a failure: there is nothing to fix, and blocking on it would hold a run hostage to a
        // recipe that declares no test command. Said, always.
        Verdict::Unverified => Decision::Notify(unverified_sentence(report)),
        Verdict::Fail => {
            if gate == Gate::Block && attempts < MAX_ATTEMPTS {
                Decision::Retry(retry_note(report))
            } else {
                Decision::Notify(failure_sentence(report))
            }
        }
    }
}

/// The gate for one run: did it write into `workspace`, and does `workspace` declare a recipe?
///
/// `Off` and a run that wrote nothing cost one comparison each. A workspace with no recipe is
/// silent — a project that has not said how it is checked is not being failed by this.
pub fn gate(mode: Gate, wrote: &[PathBuf], workspace: &Path, attempts: &mut usize) -> Decision {
    if mode == Gate::Off || wrote.is_empty() {
        return Decision::Silent;
    }
    if !wrote.iter().any(|path| path.starts_with(workspace)) {
        return Decision::Silent;
    }
    match inspect(workspace) {
        Ok(None) => Decision::Silent,
        Err(why) => {
            // A recipe that cannot be read is a finding in itself, and worth saying once. It does
            // not retry: the model cannot fix a file it was not asked to write.
            Decision::Notify(format!("verification: {why}"))
        }
        Ok(Some(report)) => {
            let decision = decide(mode, &report, *attempts);
            if matches!(decision, Decision::Retry(_)) {
                *attempts += 1;
            }
            decision
        }
    }
}

/// Run the workspace's own recipe, or `None` when it declares none.
pub fn inspect(root: &Path) -> Result<Option<Report>, String> {
    let recipe = match verify::load(root) {
        Ok(Some(recipe)) => recipe,
        Ok(None) => return Ok(None),
        Err(e) => return Err(format!("{e}")),
    };
    Ok(Some(verify::run(
        root,
        &recipe,
        &verify::Options::default(),
    )))
}

/// The sentence a person reads when a recipe fails and the run ended anyway.
fn failure_sentence(report: &Report) -> String {
    let failing: Vec<&verify::PhaseOutcome> = report
        .phases
        .iter()
        .filter(|p| p.verdict == Verdict::Fail)
        .collect();
    let detail = failing
        .first()
        .map(|p| {
            let code = match p.exit_code {
                Some(code) => format!("exit {code}"),
                None => p.note.clone().unwrap_or_else(|| "did not finish".into()),
            };
            format!("the `{}` phase {code}", p.phase.name())
        })
        .unwrap_or_else(|| "a phase failed".into());
    let mut sentence = format!(
        "verification: `{}` does not pass — {detail}. This artifact has not been shown to work.",
        report.recipe
    );
    if let Some(tail) = failing
        .first()
        .map(|p| p.output_tail.trim())
        .filter(|t| !t.is_empty())
    {
        let lines: Vec<&str> = tail.lines().collect();
        let take = lines.len().saturating_sub(3);
        sentence.push('\n');
        for line in &lines[take..] {
            sentence.push_str("    ");
            sentence.push_str(line);
            sentence.push('\n');
        }
        sentence.truncate(sentence.trim_end().len());
    }
    sentence
}

/// The sentence a person reads when nothing was proven.
fn unverified_sentence(report: &Report) -> String {
    let why = report
        .phases
        .iter()
        .find(|p| p.verdict == Verdict::Unverified)
        .and_then(|p| p.note.clone())
        .unwrap_or_else(|| "no phase proved anything".into());
    format!(
        "verification: `{}` is unverified — {why}. Read that as “nothing was proven”, not as “it \
         works”.",
        report.recipe
    )
}

/// What the model is told when a failing phase comes back to it.
fn retry_note(report: &Report) -> String {
    let mut note = format!(
        "Your changes do not pass the recipe this project declares (`{}`). Fix it, then finish.\n",
        report.recipe
    );
    for phase in report.phases.iter().filter(|p| p.verdict == Verdict::Fail) {
        note.push_str(&format!(
            "\n`{}`{} failed:\n",
            phase.phase.name(),
            phase
                .exit_code
                .map(|c| format!(" (exit {c})"))
                .unwrap_or_default()
        ));
        let lines: Vec<&str> = phase.output_tail.lines().collect();
        let take = lines.len().saturating_sub(20);
        for line in &lines[take..] {
            note.push_str("    ");
            note.push_str(line);
            note.push('\n');
        }
    }
    note.push_str(
        "\nIf it cannot pass, say what is broken and why instead of reporting success. Do not edit \
         the recipe to silence it unless the recipe is what is wrong — and say so when you do.",
    );
    note
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eclipse-gate-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A workspace with a recipe, run for real: the reports below are the ones `verify` produces.
    fn report_for(name: &str, test: Option<&str>) -> (PathBuf, Report) {
        let root = scratch(name);
        let mut recipe = verify::Recipe {
            name: "fixture".into(),
            build: vec!["true".into()],
            ..verify::Recipe::default()
        };
        if let Some(command) = test {
            recipe.test = vec![command.to_string()];
        }
        verify::save(&root, &recipe).unwrap();
        let report = verify::run(&root, &recipe, &verify::Options::default());
        (root, report)
    }

    #[test]
    fn off_says_nothing_even_when_the_recipe_fails() {
        let (root, report) = report_for("off", Some("echo broken && exit 1"));
        let mut attempts = 0;
        let wrote = vec![root.join("index.html")];
        assert_eq!(
            gate(Gate::Off, &wrote, &root, &mut attempts),
            Decision::Silent
        );
        assert_eq!(decide(Gate::Off, &report, 0), Decision::Silent);
    }

    #[test]
    fn a_run_that_wrote_nothing_is_not_gated() {
        let (root, _) = report_for("nowrite", Some("exit 1"));
        let mut attempts = 0;
        assert_eq!(
            gate(Gate::Block, &[], &root, &mut attempts),
            Decision::Silent
        );
    }

    #[test]
    fn a_write_outside_the_workspace_is_not_a_reason_to_gate_it() {
        let (root, _) = report_for("outside", Some("exit 1"));
        let mut attempts = 0;
        let elsewhere = vec![std::path::PathBuf::from("/tmp/not-here/file.txt")];
        assert_eq!(
            gate(Gate::Block, &elsewhere, &root, &mut attempts),
            Decision::Silent
        );
    }

    #[test]
    fn a_workspace_with_no_recipe_is_silent_rather_than_failed() {
        let root = scratch("norecipe");
        std::fs::write(root.join("index.html"), "x").unwrap();
        let mut attempts = 0;
        let wrote = vec![root.join("index.html")];
        assert_eq!(
            gate(Gate::Block, &wrote, &root, &mut attempts),
            Decision::Silent
        );
    }

    #[test]
    fn a_passing_recipe_says_nothing() {
        let (_root, report) = report_for("pass", Some("true"));
        assert_eq!(report.verdict, Verdict::Pass);
        assert_eq!(decide(Gate::Block, &report, 0), Decision::Silent);
    }

    /// The reason `warn` is the default: the failure is stated, the run ends, nobody is blocked.
    #[test]
    fn warn_states_a_failure_and_lets_the_run_end() {
        let (_root, report) = report_for("warnfail", Some("echo broken && exit 3"));
        let decision = decide(Gate::Warn, &report, 0);
        let Decision::Notify(sentence) = decision else {
            panic!("warn must state the failure, not retry it: {decision:?}");
        };
        assert!(sentence.contains("does not pass"), "{sentence}");
        assert!(sentence.contains("exit 3"), "{sentence}");
        assert!(
            sentence.contains("broken"),
            "the failing line rides along: {sentence}"
        );
    }

    #[test]
    fn block_hands_a_failing_phase_back_twice_and_then_states_it() {
        let (_root, report) = report_for("blockfail", Some("echo broken && exit 1"));
        let first = decide(Gate::Block, &report, 0);
        assert!(matches!(first, Decision::Retry(_)), "{first:?}");
        let Decision::Retry(note) = first else {
            unreachable!()
        };
        assert!(note.contains("do not pass the recipe"), "{note}");
        assert!(
            note.contains("broken"),
            "the model gets the actual output: {note}"
        );

        let second = decide(Gate::Block, &report, 1);
        assert!(
            matches!(second, Decision::Retry(_)),
            "a second chance: {second:?}"
        );

        let third = decide(Gate::Block, &report, MAX_ATTEMPTS);
        assert!(
            matches!(third, Decision::Notify(_)),
            "past the budget the failure is stated, not retried forever: {third:?}"
        );
    }

    /// Unverified is said and never blocks — in either mode, at any attempt count.
    #[test]
    fn unverified_is_stated_and_never_blocks() {
        let (_root, report) = report_for("unverified", None);
        assert_eq!(report.verdict, Verdict::Unverified);
        for mode in [Gate::Warn, Gate::Block] {
            let decision = decide(mode, &report, 0);
            let Decision::Notify(sentence) = decision else {
                panic!("unverified must never retry: {decision:?}");
            };
            assert!(sentence.contains("unverified"), "{sentence}");
            assert!(sentence.contains("nothing was proven"), "{sentence}");
        }
    }

    #[test]
    fn the_gate_counts_its_own_attempts() {
        let (root, _) = report_for("counting", Some("exit 1"));
        let wrote = vec![root.join("a.html")];
        let mut attempts = 0;
        assert!(matches!(
            gate(Gate::Block, &wrote, &root, &mut attempts),
            Decision::Retry(_)
        ));
        assert_eq!(attempts, 1);
        assert!(matches!(
            gate(Gate::Block, &wrote, &root, &mut attempts),
            Decision::Retry(_)
        ));
        assert_eq!(attempts, 2);
        assert!(matches!(
            gate(Gate::Block, &wrote, &root, &mut attempts),
            Decision::Notify(_)
        ));
        assert_eq!(
            attempts, 2,
            "a stated failure does not spend another attempt"
        );
    }

    #[test]
    fn an_unreadable_recipe_is_stated_once_and_never_retried() {
        let root = scratch("brokenrecipe");
        std::fs::create_dir_all(root.join(".eclipse")).unwrap();
        std::fs::write(root.join(verify::RECIPE_FILE), "{ not json").unwrap();
        let wrote = vec![root.join("x.html")];
        let mut attempts = 0;
        let decision = gate(Gate::Block, &wrote, &root, &mut attempts);
        let Decision::Notify(sentence) = decision else {
            panic!("a broken recipe is not the model's work to redo: {decision:?}");
        };
        assert!(sentence.contains("not a recipe"), "{sentence}");
        assert_eq!(attempts, 0);
    }
}
