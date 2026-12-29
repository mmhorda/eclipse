//! `eclipse verify`: run the project's own way of being checked, and say what it proved.
//!
//! The engine is [`eclipse_core::verify`]; this module is the door. Two rules live here rather
//! than there, because they are about what a *command* may do:
//!
//! 1. **A detected recipe runs, and is never mistaken for a promise.** With no
//!    `.eclipse/environment.json`, `verify` runs what `verify::detect` proposes and the report says
//!    which it is: `detected`, not declared. Only the verify *gate* refuses to run or block on a
//!    guess, because a guess it acts on is a guess it holds a model's run hostage to.
//! 2. **The exit code carries the verdict**, so a script can branch on it:
//!    `0` pass · `1` fail · `2` unverified (nothing was proven) · `4` no recipe.
//!    `unverified` is its own code precisely so `verify` cannot be used as a green light that
//!    happened to check nothing — which is the failure `#1229` measured.
//!
//! `--save` and `--detect-only` answer `2` for the same reason: they propose or write a recipe and
//! run nothing, so a `0` there was a green light with no evidence behind it at all (`#1295`). And
//! `--json` is a contract with a program, so every path — no recipe, no recognizable project, a
//! recipe that will not parse — answers with a JSON object rather than prose and a bare error.
//!
//! Output is deliberately plain here: the engine's report is the truth, and a colour scheme is
//! polish that belongs in a commit of its own.

use crate::ui::Style;
use anyhow::{bail, Result};
use eclipse_core::verify::{self, Options, Phase, Recipe, Verdict};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Exit codes, as documented in `docs/USER.md`.
pub const EXIT_PASS: i32 = 0;
pub const EXIT_FAIL: i32 = 1;
pub const EXIT_UNVERIFIED: i32 = 2;
pub const EXIT_NO_RECIPE: i32 = 4;

/// What the flags asked for.
#[derive(Debug, Clone, Default)]
pub struct Args {
    pub detect_only: bool,
    pub save: bool,
    pub json: bool,
    pub phases: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub ready_timeout_secs: Option<u64>,
}

pub fn run(_style: &Style, path: Option<&str>, args: &Args) -> Result<i32> {
    let root = match path {
        Some(p) => PathBuf::from(p),
        // `#1678`: under `--json` every way out is a JSON object, and a bare `Err` here was the one
        // that was not.
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(e) => {
                return refuse(
                    Path::new("."),
                    args.json,
                    format!("cannot read the current directory: {e}"),
                )
            }
        },
    };
    let root = root.canonicalize().unwrap_or(root);
    if !root.is_dir() {
        return refuse(
            &root,
            args.json,
            format!("{} is not a directory", root.display()),
        );
    }

    // The path matters: a project's own file and the store are both legitimate homes, and the
    // reader should never have to wonder which promise was kept.
    // `#1295`: a recipe this build cannot read is an answer, not a bare error. Under `--json` it is
    // the same object every other outcome uses, so a program that reads `verdict`/`error` never has
    // to fall back to parsing stderr for the one case that had none.
    let resolved = match verify::resolve(&root) {
        Ok(found) => found,
        Err(e) => {
            if args.json {
                let (answer, code) = unreadable_recipe(&root, &format!("{e}"));
                println!("{}", serde_json::to_string_pretty(&answer)?);
                return Ok(code);
            }
            return Err(e.into());
        }
    };
    let recipe_path = resolved.as_ref().map(|loaded| loaded.path.clone());
    let stored = resolved.map(|loaded| loaded.recipe);

    if args.detect_only || args.save {
        let recipe = match stored.clone().or_else(|| verify::detect(&root)) {
            Some(r) => r,
            None => {
                return no_recipe(
                    &root,
                    args.json,
                    &[
                        format!("no recognizable project at {}", root.display()),
                        format!("write {} to declare a recipe by hand", verify::RECIPE_FILE),
                    ],
                );
            }
        };
        // `#1678`: the save happens before the recipe is printed. It used to run afterwards, so a
        // `--save --json` that could not write answered with a bare `Err` *after* printing the
        // recipe — one document short of the shape `--json` promises, and the document it did print
        // had no verdict and no error in it.
        let written = if args.save {
            match verify::save(&root, &recipe) {
                Ok(path) => Some(path),
                Err(e) => {
                    return refuse(&root, args.json, format!("could not write the recipe: {e}"))
                }
            }
        } else {
            None
        };
        if args.json {
            // `#2832`: every other `--json` path answers with `without_report`'s shape — `verdict`,
            // `phases`, `root`, `error` — and this one printed the bare `Recipe`, so a caller that
            // switches on `verdict` (as `without_report`'s own doc comment promises it can) got a
            // missing field on the one path that had just succeeded. `--save`/`--detect-only` prove
            // nothing, which is `unverified` and exit `2` below, so the envelope says exactly that.
            println!(
                "{}",
                serde_json::to_string_pretty(&without_report_recipe(
                    &root,
                    &recipe,
                    written.as_deref()
                ))?
            );
        } else {
            describe(&recipe);
        }
        if let Some(written) = written {
            // Where the file went is a status line, and a program parsing `--json` is not reading
            // stderr — so on that path stdout stays exactly one JSON document.
            if args.json {
                eprintln!("wrote {}", written.display());
            } else {
                println!("wrote {}", written.display());
            }
        }
        // `#1295`: nothing was verified. A `0` here was read by a script as "verified" on exactly
        // the trees that have no evidence, so this answers with the code this command already has
        // for "nothing was proven".
        return Ok(EXIT_UNVERIFIED);
    }

    // No declared recipe: run the proposal instead of refusing. A detected recipe is evidence
    // about the shape of a tree, not a promise the project made, so the report says which it is
    // and the gate never blocks on one (`verify_gate::decide`). Refusing outright made the command
    // useless on a fresh install, which is where it is needed most.
    let detected;
    let recipe = match stored {
        Some(recipe) => {
            detected = false;
            recipe
        }
        None => match verify::detect(&root) {
            Some(recipe) => {
                detected = true;
                recipe
            }
            None => {
                let mut lines = vec![format!(
                    "no recipe at {}",
                    root.join(verify::RECIPE_FILE).display()
                )];
                if let Some(store) = verify::store_dir() {
                    lines.push(format!("and none stored for it in {}", store.display()));
                }
                lines.push(format!(
                    "and no recognizable project at {} either: write {} to declare how it is \
                     built and tested",
                    root.display(),
                    verify::RECIPE_FILE
                ));
                return no_recipe(&root, args.json, &lines);
            }
        },
    };

    let mut only = Vec::new();
    for name in &args.phases {
        match Phase::parse(name) {
            Some(p) => only.push(p),
            None => {
                return refuse(
                    &root,
                    args.json,
                    format!(
                        "unknown phase `{name}`: expected one of bootstrap, build, test, start"
                    ),
                )
            }
        }
    }
    let opts = Options {
        only: if only.is_empty() { None } else { Some(only) },
        timeout: args
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(verify::DEFAULT_PHASE_TIMEOUT),
        ready_timeout: args
            .ready_timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(verify::DEFAULT_READY_TIMEOUT),
        // `eclipse verify` is a person waiting on the terminal for this answer, so the run is not
        // interruptible: it ends when the recipe does (`#1456`).
        stop: None,
    };

    let report = if detected {
        verify::run_detected(&root, &recipe, &opts)
    } else {
        verify::run(&root, &recipe, &opts)
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report.to_json())?);
    } else {
        println!(
            "{} ({}): {}",
            report.recipe,
            report.source.name(),
            root.display()
        );
        match &recipe_path {
            Some(path) => println!("recipe: {}", path.display()),
            None => println!("recipe: nothing saved yet - inferred from the tree"),
        }
        for phase in &report.phases {
            println!(
                "  {:<10} {:<11} {:>6.2}s  {}",
                phase.phase.name(),
                phase.verdict.name(),
                phase.duration_ms as f64 / 1000.0,
                phase.command.as_deref().unwrap_or("(nothing declared)")
            );
            if let Some(note) = &phase.note {
                println!("             {}", note);
            }
            if phase.verdict == Verdict::Fail {
                let lines: Vec<&str> = phase.output_tail.lines().collect();
                let skip = lines.len().saturating_sub(15);
                for line in &lines[skip..] {
                    println!("             {line}");
                }
            }
        }
        println!("verdict: {}", report.verdict.name());
    }

    Ok(match report.verdict {
        Verdict::Pass => EXIT_PASS,
        Verdict::Fail => EXIT_FAIL,
        Verdict::Unverified => EXIT_UNVERIFIED,
    })
}

/// The answer to a question that could not be asked at all: the object every other `--json` path
/// prints and exit `1`, or the plain error for a person (`#1538`).
///
/// Both of these used to `bail!`, so `eclipse verify /nonexistent --json` and
/// `eclipse verify --phase bogus --json` printed nothing at all — on the one path this module
/// promises is always a document. A caller switching on `verdict` cannot recover from an empty
/// stdout, and `#1376` was the same lesson one outcome over.
fn refuse(root: &Path, json: bool, why: String) -> Result<i32> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&without_report(root, &why, Verdict::Fail))?
        );
        return Ok(EXIT_FAIL);
    }
    bail!("{why}")
}

/// The answer when there is no recipe to run: the sentences for a person, or one object for a
/// program. `EXIT_NO_RECIPE` either way — the code is about the tree, not about the format.
fn no_recipe(root: &Path, json: bool, lines: &[String]) -> Result<i32> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&without_report(
                root,
                &lines.join("; "),
                Verdict::Unverified
            ))?,
        );
    } else {
        for line in lines {
            println!("{line}");
        }
    }
    Ok(EXIT_NO_RECIPE)
}

/// The `--json` answer for a tree whose recipe will not parse, and the code that goes with it.
///
/// One value because the two have to agree (`#1376`): the process exits `1`, so the object says
/// `fail`. It said `unverified` — normally exit `2` — which is the one thing a caller switching on
/// `verdict` cannot recover from without also reading the exit code it was promised it could
/// ignore.
fn unreadable_recipe(root: &Path, error: &str) -> (serde_json::Value, i32) {
    (without_report(root, error, Verdict::Fail), EXIT_FAIL)
}

/// The JSON answer for a run that has no report to give.
///
/// The same keys [`verify::Report::to_json`] prints, with the verdict the CLI would have reached
/// for the same outcome — `unverified` when nothing was proven, `fail` when the reason is a
/// failure — and the reason in `error`. A caller that switches on `verdict` therefore needs no
/// second code path for the outcomes that never ran (`#1295`).
fn without_report(root: &Path, error: &str, verdict: Verdict) -> serde_json::Value {
    serde_json::json!({
        "root": root,
        "recipe": serde_json::Value::Null,
        "verdict": verdict.name(),
        "source": serde_json::Value::Null,
        "writtenThisRun": false,
        "phases": [],
        "error": error,
    })
}

/// The `--json` answer for `--save` and `--detect-only`: the same envelope as
/// [`without_report`], with the recipe it proposes or wrote in place of the null.
///
/// `#2832`: this path printed the bare [`Recipe`] while every other `--json` path printed a report
/// with a `verdict`, so the promise in [`without_report`]'s doc comment — a caller switches on
/// `verdict` and needs no second code path — held everywhere except the one outcome that had
/// succeeded. Nothing was proven here, so the verdict is `unverified`, the same one the exit code
/// carries.
fn without_report_recipe(
    root: &Path,
    recipe: &Recipe,
    written: Option<&Path>,
) -> serde_json::Value {
    serde_json::json!({
        "root": root,
        "recipe": recipe,
        "verdict": Verdict::Unverified.name(),
        "source": "detected",
        "writtenThisRun": written.is_some(),
        "phases": [],
        "error": serde_json::Value::Null,
    })
}

fn describe(recipe: &Recipe) {
    println!("{} ({})", recipe.name, recipe.kind);
    for phase in Phase::all() {
        let commands = recipe.commands(phase);
        if commands.is_empty() {
            continue;
        }
        for command in commands {
            println!("  {:<10} {}", phase.name(), command);
        }
    }
    if let Some(port) = recipe.port {
        println!("  {:<10} port {port}", "readiness");
    }
    for line in &recipe.evidence {
        println!("  note: {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style() -> Style {
        Style {
            color: false,
            tty: false,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eclipse-verify-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `#1678`: `--save --json` that cannot write used to print the recipe and then fail with a
    /// bare `Err`. Under `--json` every way out is one JSON object, and this one is a failure.
    #[cfg(unix)]
    #[test]
    fn a_save_that_cannot_write_answers_instead_of_erroring() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("save-shape");
        // A project that already declares its recipe: `save` then rewrites that file rather than
        // reaching for the store, so a directory that refuses the write is enough to fail it. (A
        // root with no recipe would be saved into `$ECLIPSE_HOME`, which is nobody's to litter.)
        let local = root.join(".eclipse");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(
            local.join("environment.json"),
            "{ \"version\": 1, \"recipe\": { \"name\": \"x\", \"kind\": \"generic\", \n              \"bootstrap\": [], \"build\": [\"true\"], \"test\": [], \"start\": null } }\n",
        )
        .unwrap();
        let before = std::fs::metadata(&local).unwrap().permissions();
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o555)).unwrap();
        let args = Args {
            save: true,
            json: true,
            ..Args::default()
        };
        let result = run(&style(), Some(root.to_str().unwrap()), &args);
        std::fs::set_permissions(&local, before).unwrap();
        let code = result.expect("under --json a failure is an answer, not a bare Err");
        assert_eq!(code, EXIT_FAIL, "and it is the code a failure carries");
    }

    /// `#1295`: every way out of `--json` is a JSON object — including the paths with no report.
    #[test]
    fn a_path_with_no_report_still_answers_in_json() {
        let root = scratch("json-shape");
        let answer = without_report(&root, "no recipe at /x", Verdict::Unverified);
        assert_eq!(
            answer["verdict"], "unverified",
            "the same word a report uses, so a caller has one code path"
        );
        assert_eq!(answer["recipe"], serde_json::Value::Null);
        assert_eq!(
            answer["error"], "no recipe at /x",
            "and the reason is in it"
        );
        assert!(
            answer["phases"]
                .as_array()
                .is_some_and(|phases| phases.is_empty()),
            "an empty list, not a missing key"
        );
    }

    /// `#1376`: the object and the exit code are one answer. A recipe that will not parse exits
    /// `1`, and the verdict it prints used to be `unverified` — the word that goes with exit `2` —
    /// so a script that switched on `verdict` read a failure as "nothing was proven".
    #[test]
    fn a_recipe_that_will_not_parse_prints_the_verdict_it_exits_with() {
        let root = scratch("unreadable");
        let (answer, code) = unreadable_recipe(&root, "not a recipe: expected value");
        assert_eq!(code, EXIT_FAIL);
        assert_eq!(
            answer["verdict"], "fail",
            "the exit code says fail, so the object does: {answer}"
        );
        assert_eq!(answer["error"], "not a recipe: expected value");
        assert!(
            answer["recipe"].is_null(),
            "and nothing was run to report on"
        );
    }

    /// `#1295`: `--detect-only` ran nothing, so it must not answer `0`. A script that reads `0` as
    /// "verified" is wrong on exactly the trees that have no evidence.
    #[test]
    fn detect_only_does_not_exit_as_a_pass() {
        let root = scratch("detect");
        std::fs::write(root.join("package.json"), r#"{"scripts":{"test":"true"}}"#).unwrap();
        let code = run(
            &style(),
            Some(root.to_str().unwrap()),
            &Args {
                detect_only: true,
                json: true,
                ..Args::default()
            },
        )
        .unwrap();
        assert_eq!(code, EXIT_UNVERIFIED);
    }

    /// `#1295`: and neither does `--json` on a tree with no recipe at all — the code is "no
    /// recipe", not zero.
    #[test]
    fn json_with_no_recipe_says_no_recipe_and_not_pass() {
        let root = scratch("none");
        let code = run(
            &style(),
            Some(root.to_str().unwrap()),
            &Args {
                json: true,
                ..Args::default()
            },
        )
        .unwrap();
        assert_eq!(code, EXIT_NO_RECIPE);
    }

    /// `#1538`: every way out of `--json` is a JSON object — including the two that used to return
    /// a bare error and print nothing.
    #[test]
    fn a_path_that_is_not_a_directory_answers_in_json() {
        let root = "/nonexistent-eclipse-verify-root";
        let code = run(
            &style(),
            Some(root),
            &Args {
                json: true,
                ..Args::default()
            },
        )
        .expect("a --json run answers rather than returning an error with no document");
        assert_eq!(code, EXIT_FAIL, "the exit code says fail, like the object");
        assert!(
            run(&style(), Some(root), &Args::default()).is_err(),
            "without --json the error is still the answer a person reads"
        );
    }

    /// `#1538`: and the same for a phase this build does not have, whose `bail!` came after the
    /// recipe was resolved — so the one document a caller was promised never appeared.
    #[test]
    fn an_unknown_phase_answers_in_json() {
        let root = scratch("bogus-phase");
        std::fs::write(root.join("package.json"), r#"{"scripts":{"test":"true"}}"#).unwrap();
        let args = Args {
            json: true,
            phases: vec!["bogus".into()],
            ..Args::default()
        };
        let code = run(&style(), Some(root.to_str().unwrap()), &args)
            .expect("a --json run answers rather than returning an error with no document");
        assert_eq!(code, EXIT_FAIL);
        let mut plain = args.clone();
        plain.json = false;
        assert!(
            run(&style(), Some(root.to_str().unwrap()), &plain).is_err(),
            "and a person still gets the sentence naming the phases that exist"
        );
    }

    /// `#1295`: a recipe this build cannot read answers in JSON too, rather than returning the
    /// error and printing nothing on stdout.
    #[test]
    fn a_broken_recipe_answers_in_json() {
        let root = scratch("broken");
        std::fs::create_dir_all(root.join(".eclipse")).unwrap();
        std::fs::write(root.join(verify::RECIPE_FILE), "{ not json").unwrap();
        let code = run(
            &style(),
            Some(root.to_str().unwrap()),
            &Args {
                json: true,
                ..Args::default()
            },
        )
        .unwrap();
        assert_eq!(code, EXIT_FAIL);
    }
}
