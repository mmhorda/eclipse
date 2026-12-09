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
use std::time::SystemTime;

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
    // The run wrote the recipe. It stated nothing before the work and everything after, which is
    // the shape of a model grading its own homework - so it is said, it is never a pass, and it is
    // never sent back for a fix: there is nothing to fix, the next run is held to it.
    if report.written_this_run {
        return Decision::Notify(fresh_recipe_sentence(report));
    }
    match report.verdict {
        Verdict::Pass => Decision::Silent,
        // Not a failure: there is nothing to fix, and blocking on it would hold a run hostage to a
        // recipe that declares no test command.
        //
        // Said only when the project *promised* a check and did not run one - that is the draw
        // that shipped on `node --check` while reporting "verified". A guess that proves nothing
        // is not news, and saying it on every run in such a tree is a nag.
        Verdict::Unverified if report.source.may_block() => {
            Decision::Notify(unverified_sentence(report))
        }
        Verdict::Unverified => Decision::Silent,
        Verdict::Fail => {
            if gate == Gate::Block && report.source.may_block() && attempts < MAX_ATTEMPTS {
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
pub fn gate(
    mode: Gate,
    wrote: &[PathBuf],
    workspace: &Path,
    run_started: SystemTime,
    attempts: &mut usize,
) -> Decision {
    if mode == Gate::Off || wrote.is_empty() {
        return Decision::Silent;
    }
    // Judge the project the run wrote into, not the directory the workspace was configured with:
    // `workspace/game/` is a project and `workspace/` is only the directory it sits in, so a gate
    // anchored on the workspace asks the wrong tree for a recipe and always finds none.
    let Some(root) = project_root(wrote, workspace) else {
        return Decision::Silent;
    };
    match inspect_nearest(&root, workspace, run_started) {
        // A recipe that cannot be read is a finding in itself, and worth saying once. It does not
        // retry: the model cannot fix a file it was not asked to write.
        Err(why) => Decision::Notify(format!("verification: {why}")),
        Ok(Some(report)) => {
            let decision = decide(mode, &report, *attempts);
            if matches!(decision, Decision::Retry(_)) {
                *attempts += 1;
            }
            decision
        }
        // Nothing declared anywhere up to the workspace: said once, because a project nobody
        // declared a way to check is the reason this gate exists. Silence here was the whole
        // failure - a 33 KB game, no recipe, and nothing said.
        //
        // In `block` that sentence is a request rather than a verdict: the model is handed one turn
        // to declare the project, bounded by the same budget a failing recipe gets. A model that
        // does not comply still ends the run with the sentence said, so the two modes differ in who
        // is asked, never in whether the reader is told.
        Ok(None) => {
            let sentence = no_recipe_sentence(&root, workspace);
            if mode == Gate::Block && *attempts < MAX_ATTEMPTS {
                *attempts += 1;
                Decision::Retry(format!(
                    "{sentence}\n\nBefore you finish: declare how this project is checked. Run \
                     `eclipse verify --save` in {} - it proposes only what it can prove, and refuses \
                     to invent a test - or write {} by hand, then say what the verdict was.",
                    root.display(),
                    root.join(verify::RECIPE_FILE).display()
                ))
            } else {
                Decision::Notify(sentence)
            }
        }
    }
}

/// The project directory a run's writes belong to: the deepest common ancestor of the files it
/// wrote, clamped to the workspace.
///
/// One file in `workspace/game/` is the project `workspace/game`. Two files in `game/` and one in
/// the workspace root resolve to the workspace, because there is no narrower answer that is true.
fn project_root(wrote: &[std::path::PathBuf], workspace: &Path) -> Option<std::path::PathBuf> {
    let mut dirs = wrote
        .iter()
        .filter(|path| path.starts_with(workspace))
        .map(|path| path.parent().unwrap_or(workspace).to_path_buf());
    let mut common = dirs.next()?;
    for dir in dirs {
        while !dir.starts_with(&common) {
            match common.parent() {
                Some(parent) => common = parent.to_path_buf(),
                None => return Some(workspace.to_path_buf()),
            }
        }
    }
    if common.starts_with(workspace) {
        Some(common)
    } else {
        Some(workspace.to_path_buf())
    }
}

/// The nearest declared recipe for `root`: itself first, then each parent up to the workspace.
///
/// Nearest wins, so a subproject's own promise beats one its parent made, and a recipe in the
/// parent still covers a nested directory - which is what a repository-level recipe is for. The
/// report carries the directory it ran in, so "verified against something" can always be read as
/// "verified against that".
fn inspect_nearest(
    root: &Path,
    workspace: &Path,
    run_started: SystemTime,
) -> Result<Option<Report>, String> {
    let mut at = Some(root);
    while let Some(dir) = at {
        if !dir.starts_with(workspace) {
            break;
        }
        if let Some(report) = inspect(dir, run_started)? {
            return Ok(Some(report));
        }
        if dir == workspace {
            break;
        }
        at = dir.parent();
    }
    Ok(None)
}

/// What the reader is told when a run wrote something into a project that declares no way to check
/// it. Names the directory, because the fix is a command typed *there*.
fn no_recipe_sentence(root: &Path, workspace: &Path) -> String {
    let named = root
        .strip_prefix(workspace)
        .ok()
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| format!("`{}`", path.display()))
        .unwrap_or_else(|| "this workspace".to_string());
    format!(
        "verification: {named} declares no way to build or test it, so nothing here has been \
         checked beyond the commands this run typed. `eclipse verify --save` in that directory \
         writes a recipe, and the next run there is held to it."
    )
}

/// Run what the workspace declares, or what this build proposes for its shape.
///
/// `run_started` is the provenance key: a recipe whose file is newer than the run began was
/// written *by* that run, and its report can never be a pass.
pub fn inspect(root: &Path, run_started: SystemTime) -> Result<Option<Report>, String> {
    // Only a declared recipe is run here. Detection belongs to `eclipse verify` and `--save`, where
    // a person asked for it: a *guess* run inside the loop can be expensive and can have side
    // effects, and `cargo test --workspace` proposed for a tree that happens to hold a
    // `Cargo.toml` re-enters the suite that is already running (which is how this gate once ate a
    // box at load 478).
    let Some(loaded) = verify::resolve(root).map_err(|e| format!("{e}"))? else {
        return Ok(None);
    };
    let recipe = loaded.recipe;
    let declared = true;
    let written_this_run = declared && written_at_or_after(&loaded.path, run_started);
    let mut report = if declared {
        verify::run(root, &recipe, &verify::Options::default())
    } else {
        verify::run_detected(root, &recipe, &verify::Options::default())
    };
    if written_this_run {
        report.written_this_run = true;
        // A pass cannot survive this: the run that wrote the exam does not get to sit it.
        report.verdict = report.verdict.max(verify::Verdict::Unverified);
    }
    Ok(Some(report))
}

/// Whether the recipe file that was read was modified at or after `since`.
fn written_at_or_after(path: &Path, since: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|written| written >= since)
        .unwrap_or(false)
}

/// The sentence a person reads when the run wrote the recipe it is being judged by.
fn fresh_recipe_sentence(report: &Report) -> String {
    format!(
        "verification: `{}` was written by this run, so it cannot certify it - the recipe states \
         nothing before the work and everything after. The build was run and is reported above; \
         from the next run in this directory it counts.",
        report.recipe
    )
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
        verify::save_local(&root, &recipe).unwrap();
        let report = verify::run(&root, &recipe, &verify::Options::default());
        (root, report)
    }

    #[test]
    fn no_recipe_in_block_hands_the_model_one_turn() {
        // The whole point of `block`: the model is asked to declare the project, not merely told
        // afterwards that nobody did (#1244).
        let root = scratch("block-no-recipe");
        let wrote = vec![root.join("game/index.html")];
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        let mut attempts = 0;
        let decision = gate(Gate::Block, &wrote, &root, SystemTime::now(), &mut attempts);
        match decision {
            Decision::Retry(note) => {
                assert!(
                    note.contains("declares no way"),
                    "names the finding: {note}"
                );
                assert!(note.contains("verify --save"), "says what to do: {note}");
                assert!(note.contains("environment.json"), "and where: {note}");
            }
            other => panic!("block should ask the model, not decide for it: {other:?}"),
        }
        assert_eq!(attempts, 1, "the retry spends one attempt");
    }

    #[test]
    fn no_recipe_in_warn_is_still_said() {
        let root = scratch("warn-no-recipe");
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        let wrote = vec![root.join("game/index.html")];
        let mut attempts = 0;
        match gate(Gate::Warn, &wrote, &root, SystemTime::now(), &mut attempts) {
            Decision::Notify(sentence) => assert!(sentence.contains("declares no way")),
            other => panic!("warn says it and stops: {other:?}"),
        }
        assert_eq!(attempts, 0, "warn never asks");
    }

    #[test]
    fn block_stops_asking_once_the_budget_is_spent() {
        let root = scratch("block-budget");
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        let wrote = vec![root.join("game/index.html")];
        let mut attempts = MAX_ATTEMPTS;
        match gate(Gate::Block, &wrote, &root, SystemTime::now(), &mut attempts) {
            Decision::Notify(sentence) => assert!(sentence.contains("declares no way")),
            other => panic!("a spent budget must not loop: {other:?}"),
        }
        assert_eq!(attempts, MAX_ATTEMPTS, "and must not spend another");
    }

    #[test]
    fn off_says_nothing_even_when_the_recipe_fails() {
        let (root, report) = report_for("off", Some("echo broken && exit 1"));
        let mut attempts = 0;
        let wrote = vec![root.join("bad.py")];
        assert_eq!(
            gate(Gate::Off, &wrote, &root, SystemTime::now(), &mut attempts),
            Decision::Silent
        );
        assert_eq!(decide(Gate::Off, &report, 0), Decision::Silent);
    }

    #[test]
    fn a_run_that_wrote_nothing_is_not_gated() {
        let (root, _) = report_for("nowrite", Some("exit 1"));
        let mut attempts = 0;
        assert_eq!(
            gate(Gate::Block, &[], &root, SystemTime::now(), &mut attempts),
            Decision::Silent
        );
    }

    #[test]
    fn a_write_outside_the_workspace_is_not_a_reason_to_gate_it() {
        let (root, _) = report_for("outside", Some("exit 1"));
        let mut attempts = 0;
        let elsewhere = vec![std::path::PathBuf::from("/tmp/not-here/file.txt")];
        assert_eq!(
            gate(
                Gate::Block,
                &elsewhere,
                &root,
                SystemTime::now(),
                &mut attempts
            ),
            Decision::Silent
        );
    }

    #[test]
    fn a_project_with_no_recipe_is_said_not_failed() {
        let root = scratch("norecipe");
        std::fs::write(root.join("index.html"), "x").unwrap();
        let mut attempts = 0;
        let wrote = vec![root.join("index.html")];
        // Not a failure - there is nothing to fix and nothing to retry - but no longer silent. A
        // project that declares no way to be checked is the thing this gate exists to say, and the
        // 0.25.0 run that wrote 33 KB of game and heard nothing is why.
        let Decision::Notify(sentence) =
            gate(Gate::Warn, &wrote, &root, SystemTime::now(), &mut attempts)
        else {
            panic!("a missing recipe is said once, not failed and not ignored");
        };
        assert!(
            sentence.contains("declares no way to build or test"),
            "{sentence}"
        );
        assert!(sentence.contains("--save"), "the fix is named: {sentence}");
        assert_eq!(
            attempts, 0,
            "nothing is handed back: there is nothing to fix"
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
            gate(Gate::Block, &wrote, &root, SystemTime::now(), &mut attempts),
            Decision::Retry(_)
        ));
        assert_eq!(attempts, 1);
        assert!(matches!(
            gate(Gate::Block, &wrote, &root, SystemTime::now(), &mut attempts),
            Decision::Retry(_)
        ));
        assert_eq!(attempts, 2);
        assert!(matches!(
            gate(Gate::Block, &wrote, &root, SystemTime::now(), &mut attempts),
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
        let decision = gate(Gate::Block, &wrote, &root, SystemTime::now(), &mut attempts);
        let Decision::Notify(sentence) = decision else {
            panic!("a broken recipe is not the model's work to redo: {decision:?}");
        };
        assert!(sentence.contains("not a recipe"), "{sentence}");
        assert_eq!(attempts, 0);
    }

    /// The rule that makes a model-authored recipe safe: the run that writes the exam does not sit
    /// it. A recipe saved after the run began makes the report `unverified`, never a pass, and it
    /// is never sent back (there is nothing to fix); the *next* run is held to it.
    #[test]
    fn a_recipe_written_by_this_run_cannot_certify_it() {
        let root = scratch("fresh");
        let run_started = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        verify::save_local(
            &root,
            &verify::Recipe {
                name: "self-certified".into(),
                build: vec!["true".into()],
                test: vec!["true".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let wrote = vec![root.join("game.cpp")];
        let mut attempts = 0;
        let decision = gate(Gate::Block, &wrote, &root, run_started, &mut attempts);
        let Decision::Notify(sentence) = decision else {
            panic!("a self-written recipe must never pass or retry: {decision:?}");
        };
        assert!(sentence.contains("written by this run"), "{sentence}");
        assert_eq!(attempts, 0, "nothing to fix in this run");

        // A later run is held to it, and `test: true` passes.
        let mut attempts = 0;
        assert_eq!(
            gate(Gate::Block, &wrote, &root, SystemTime::now(), &mut attempts),
            Decision::Silent
        );
    }

    /// A detected recipe is a guess about the shape of a tree. It is run, it is reported, and it
    /// never holds a run open - a wrong table entry must not be able to fail somebody's afternoon.
    #[test]
    fn a_tree_with_no_declared_recipe_is_said_and_never_run() {
        let root = scratch("detected-gate");
        // A python tree with a syntax error: the detected build fails for real, which is a tier-1
        // failure worth saying - and still not worth retrying, because nobody declared it.
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        std::fs::write(root.join("bad.py"), "def broken(:\n").unwrap();
        let wrote = vec![root.join("index.html")];
        let mut attempts = 0;
        // No declared recipe: the gate does not run a guess, so a python tree with a syntax error
        // is not run at all. It says there is no way to check the project, and names the fix.
        let decision = gate(Gate::Warn, &wrote, &root, SystemTime::now(), &mut attempts);
        let Decision::Notify(sentence) = decision else {
            panic!("nothing declared is said, never run: {decision:?}");
        };
        assert!(sentence.contains("--save"), "{sentence}");
        assert_eq!(attempts, 0);
    }

    /// The 0.25.0 bug: the gate asked the *workspace* for a recipe while the project lived one
    /// directory down. A game that declared nothing was judged against a directory it was never in,
    /// and a recipe at the workspace root would have covered every subproject at once.
    #[test]
    fn a_write_in_a_subdirectory_judges_that_subdirectory() {
        let workspace = scratch("ws-deep");
        let game = workspace.join("flying-shooter");
        std::fs::create_dir_all(&game).unwrap();
        let mut recipe = verify::Recipe {
            name: "game".into(),
            build: vec!["true".into()],
            ..verify::Recipe::default()
        };
        recipe.test = vec!["true".into()];
        verify::save_local(&game, &recipe).unwrap();
        std::fs::write(game.join("index.html"), "x").unwrap();

        let mut attempts = 0;
        // The subproject's recipe passes, so there is nothing to say - which is only true if the
        // gate looked in `flying-shooter/` and not at the workspace.
        assert_eq!(
            gate(
                Gate::Block,
                &[game.join("index.html")],
                &workspace,
                SystemTime::now(),
                &mut attempts
            ),
            Decision::Silent
        );
        // A write at the workspace root is a different project with no recipe, so it speaks.
        std::fs::write(workspace.join("notes.md"), "x").unwrap();
        let decision = gate(
            Gate::Warn,
            &[workspace.join("notes.md")],
            &workspace,
            SystemTime::now(),
            &mut attempts,
        );
        let Decision::Notify(sentence) = decision else {
            panic!("the workspace root declares nothing, so it has to be said: {decision:?}");
        };
        assert!(sentence.contains("this workspace"), "{sentence}");
    }

    #[test]
    fn a_recipe_in_a_parent_covers_a_nested_write() {
        let workspace = scratch("ws-nested");
        let game = workspace.join("game");
        let src = game.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut recipe = verify::Recipe {
            name: "game".into(),
            build: vec!["true".into()],
            ..verify::Recipe::default()
        };
        recipe.test = vec!["true".into()];
        verify::save_local(&game, &recipe).unwrap();
        std::fs::write(src.join("main.js"), "x").unwrap();

        let mut attempts = 0;
        assert_eq!(
            gate(
                Gate::Block,
                &[src.join("main.js")],
                &workspace,
                SystemTime::now(),
                &mut attempts
            ),
            Decision::Silent,
            "the nearest recipe is the one in game/, found by walking up from game/src"
        );
    }

    #[test]
    fn the_nearest_recipe_wins_over_its_parent() {
        let workspace = scratch("ws-nearest");
        let game = workspace.join("game");
        std::fs::create_dir_all(&game).unwrap();
        let mut failing = verify::Recipe {
            name: "root".into(),
            build: vec!["true".into()],
            ..verify::Recipe::default()
        };
        failing.test = vec!["exit 1".into()];
        verify::save_local(&workspace, &failing).unwrap();
        let mut passing = verify::Recipe {
            name: "game".into(),
            build: vec!["true".into()],
            ..verify::Recipe::default()
        };
        passing.test = vec!["true".into()];
        verify::save_local(&game, &passing).unwrap();
        std::fs::write(game.join("index.html"), "x").unwrap();

        let mut attempts = 0;
        assert_eq!(
            gate(
                Gate::Warn,
                &[game.join("index.html")],
                &workspace,
                SystemTime::now(),
                &mut attempts
            ),
            Decision::Silent,
            "the subproject's own promise beats the one its parent made"
        );
    }

    #[test]
    fn the_project_root_is_the_deepest_common_directory() {
        let workspace = Path::new("/w");
        let one = vec![std::path::PathBuf::from("/w/game/index.html")];
        assert_eq!(
            project_root(&one, workspace),
            Some(std::path::PathBuf::from("/w/game")),
            "one file in a subdirectory is a project in that subdirectory"
        );
        let nested = vec![
            std::path::PathBuf::from("/w/game/a.js"),
            std::path::PathBuf::from("/w/game/src/b.js"),
        ];
        assert_eq!(
            project_root(&nested, workspace),
            Some(std::path::PathBuf::from("/w/game"))
        );
        let scattered = vec![
            std::path::PathBuf::from("/w/game/a.js"),
            std::path::PathBuf::from("/w/notes.md"),
        ];
        assert_eq!(
            project_root(&scattered, workspace),
            Some(std::path::PathBuf::from("/w")),
            "writes either side of the workspace are the workspace's own"
        );
        let outside = vec![std::path::PathBuf::from("/tmp/x")];
        assert_eq!(project_root(&outside, workspace), None);
    }
}
