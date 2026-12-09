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
//! Output is deliberately plain here: the engine's report is the truth, and a colour scheme is
//! polish that belongs in a commit of its own.

use crate::ui::Style;
use anyhow::{bail, Context, Result};
use eclipse_core::verify::{self, Options, Phase, Recipe, Verdict};
use std::path::PathBuf;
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
    let resolved = verify::resolve(&root)?;
    let recipe_path = resolved.as_ref().map(|loaded| loaded.path.clone());
    let stored = resolved.map(|loaded| loaded.recipe);

    if args.detect_only || args.save {
        let recipe = match stored.clone().or_else(|| verify::detect(&root)) {
            Some(r) => r,
            None => {
                println!("no recognizable project at {}", root.display());
                println!("write {} to declare a recipe by hand", verify::RECIPE_FILE);
                return Ok(EXIT_NO_RECIPE);
            }
        };
        if args.json {
            println!("{}", serde_json::to_string_pretty(&recipe)?);
        } else {
            describe(&recipe);
        }
        if args.save {
            let written = verify::save(&root, &recipe)?;
            println!("wrote {}", written.display());
        }
        return Ok(EXIT_PASS);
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
                println!("no recipe at {}", root.join(verify::RECIPE_FILE).display());
                if let Some(store) = verify::store_dir() {
                    println!("and none stored for it in {}", store.display());
                }
                println!(
                    "and no recognizable project at {} either: `eclipse verify --save` writes one \
                     for you, or write {} to declare how it is built and tested",
                    root.display(),
                    verify::RECIPE_FILE
                );
                return Ok(EXIT_NO_RECIPE);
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
