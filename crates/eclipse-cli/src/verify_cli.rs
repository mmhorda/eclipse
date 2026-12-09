//! `eclipse verify`: run the project's own way of being checked, and say what it proved.
//!
//! The engine is [`eclipse_core::verify`]; this module is the door. Two rules live here rather
//! than there, because they are about what a *command* may do:
//!
//! 1. **A detected recipe is proposed, never used.** With no `.eclipse/environment.json`, `verify`
//!    refuses and points at `--detect-only` / `--save`. Running a proposal the project never
//!    committed would verify a tree against a recipe nobody chose.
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
use anyhow::{bail, Context, Result};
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
        None => std::env::current_dir().context("cannot read the current directory")?,
    };
    let root = root.canonicalize().unwrap_or(root);
    if !root.is_dir() {
        bail!("{} is not a directory", root.display());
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
                println!(
                    "{}",
                    serde_json::to_string_pretty(&without_report(&root, &format!("{e}")))?,
                );
                return Ok(EXIT_FAIL);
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
        if args.json {
            println!("{}", serde_json::to_string_pretty(&recipe)?);
        } else {
            describe(&recipe);
        }
        if args.save {
            let written = verify::save(&root, &recipe)?;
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
                    "and no recognizable project at {} either: `eclipse verify --save` writes one \
                     for you, or write {} to declare how it is built and tested",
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
            None => bail!("unknown phase `{name}`: expected one of bootstrap, build, test, start"),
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

/// The answer when there is no recipe to run: the sentences for a person, or one object for a
/// program. `EXIT_NO_RECIPE` either way — the code is about the tree, not about the format.
fn no_recipe(root: &Path, json: bool, lines: &[String]) -> Result<i32> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&without_report(root, &lines.join("; ")))?,
        );
    } else {
        for line in lines {
            println!("{line}");
        }
    }
    Ok(EXIT_NO_RECIPE)
}

/// The JSON answer for a run that has no report to give.
///
/// The same keys [`verify::Report::to_json`] prints, with the verdict the CLI would have reached
/// — `unverified`, because nothing was proven — and the reason in `error`. A caller that switches on
/// `verdict` therefore needs no second code path for the outcomes that never ran (`#1295`).
fn without_report(root: &Path, error: &str) -> serde_json::Value {
    serde_json::json!({
        "root": root,
        "recipe": serde_json::Value::Null,
        "verdict": Verdict::Unverified.name(),
        "source": serde_json::Value::Null,
        "writtenThisRun": false,
        "phases": [],
        "error": error,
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

    /// `#1295`: every way out of `--json` is a JSON object — including the paths with no report.
    #[test]
    fn a_path_with_no_report_still_answers_in_json() {
        let root = scratch("json-shape");
        let answer = without_report(&root, "no recipe at /x");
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
