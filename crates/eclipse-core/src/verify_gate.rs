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
//!
//! ## Two rules about *running* things (`#1272`)
//!
//! Part B ran a declared recipe as `/bin/sh -c` with no approval, whatever `tools.shell` said, and
//! it ran it *before* asking whether this run had written it — so a run could write
//! `.eclipse/environment.json` and have the gate execute whatever it named. Both are fixed here,
//! and the fixes are why [`gate`] is `async` and takes an [`Approver`]:
//!
//! - **Nothing the run wrote is executed.** A recipe whose file this run wrote is reported, never
//!   run: the guard used to downgrade the verdict *after* `verify::run` had already spawned the
//!   command, which is a report about a hole rather than a gate on it.
//! - **A rewrite cannot end a `block` run.** A recipe this run wrote is said, never run. If the run
//!   was *already* being judged by one, rewriting it is a replaced check rather than a new promise:
//!   it still does not run, and in `block` it costs a retry instead of ending the run (`#1377`).
//! - **Nothing runs without the permission a typed command needs.** [`Consent`] is what the
//!   runtime read from the registry: `tools.shell = allow` runs the recipe unattended, `ask` puts
//!   the commands on the run's own approval card, and `deny` leaves the recipe for a person and
//!   says nothing was proven. A new execution path is wired into the rule that already exists, not
//!   beside it.

use crate::tools::Approver;
use crate::verify::{self, Report, Verdict};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// How many times a blocking gate may hand a failing phase back to the model.
///
/// Two, not unlimited: the first retry is the model getting a real diagnosis, the second is it
/// getting a chance after a partial fix. Past that, the loop is the model failing to converge and
/// the honest output is the failure, stated, rather than a budget spent rediscovering it.
pub const MAX_ATTEMPTS: usize = 2;

/// What a run has spent at the gate, and what it is already being held to.
///
/// Both outlive a turn, because a retry *is* another turn (`#1377`). `attempts` is the budget a
/// failing phase may spend; `held` records that this run has already been read against a declared
/// recipe, which is what separates a promise the run is making from a promise it is rewriting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Budget {
    /// Retries handed back to the model so far, bounded by [`MAX_ATTEMPTS`].
    pub attempts: usize,
    /// The run has already been judged against a declared recipe. A recipe file this run writes
    /// from here on is not a new promise — it is the check being replaced by the thing checked.
    pub held: bool,
    /// The bytes of the recipe this run is being held to, as a digest (`#1514`).
    ///
    /// `held` alone cannot tell a rewrite from a restore: provenance is path-cumulative for the
    /// whole run, and a file written back byte-for-byte still carries a timestamp after
    /// `run_started`. So a model told to "put it back the way it was" could do exactly that and
    /// still be refused, with the gate's own advice impossible to follow. What a recipe *says* is
    /// the promise; this is what it said when the run agreed to run it.
    pub promise: Option<u64>,
}

/// Whether this run may execute a shell command it did not type.
///
/// The runtime reads it from the registry's `shell` policy, once, before the gate: `allow` is the
/// one value that means "run it without asking", and everything else has to pass the same gate a
/// typed command passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    /// `tools.shell` is `allow`: the recipe runs unattended, as a `cargo test` in a loop must.
    Granted,
    /// `tools.shell` is `ask`: the card names the commands, and a refusal runs nothing.
    Ask,
    /// `tools.shell` is `deny`, or there is no `shell` tool at all: nothing runs.
    Refused,
}

/// The registry's answer for `shell`, read into the one decision the gate needs (`#1519`).
///
/// `None` is a registry with no `shell` tool at all — a flare or a subagent narrowed with
/// `ToolRegistry::only`, which still holds `write_file` and so can still trip the gate. That case
/// is [`Consent::Refused`], not [`Consent::Ask`]: the rule this module, its header and
/// `docs/TECHNICAL.md` all state is that a front without the tool cannot run the recipe at all,
/// and `Ask` handed the decision to an approver that is permissive by default — a run with no way
/// to type a shell command still executed the project's `build`/`test`.
pub fn consent(policy: Option<(crate::config::Policy, bool)>) -> Consent {
    use crate::config::Policy;
    match policy {
        Some((Policy::Allow, false)) => Consent::Granted,
        Some((_, true)) | Some((Policy::Deny, _)) | None => Consent::Refused,
        Some((Policy::Ask, false)) => Consent::Ask,
    }
}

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
    /// Not finished: hand `note` back to the model as a user message and let it work.
    ///
    /// `sentence` is the same failure in the words a person reads, kept because the retry may be
    /// the run's last turn: the loop then has no request left to spend, and reporting the iteration
    /// budget instead of the phase that failed is a report about the wrong thing (`#1277`).
    Retry { note: String, sentence: String },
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
        return Decision::Notify(fresh_recipe_sentence(&report.recipe));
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
                Decision::Retry {
                    note: retry_note(report),
                    sentence: failure_sentence(report),
                }
            } else {
                Decision::Notify(failure_sentence(report))
            }
        }
    }
}

/// What the gate is told about the run that is asking: the paths it wrote, the workspace those
/// paths are clamped to, and when it started.
///
/// One argument because the three only mean anything together — `wrote` is authoritative
/// provenance (`#1295`), and `run_started` is what makes a recipe written *by this run*
/// recognisable — and because a seventh parameter is where the gate stopped fitting.
pub struct Evidence<'a> {
    pub wrote: &'a [PathBuf],
    pub workspace: &'a Path,
    pub run_started: SystemTime,
}

/// The gate for one run: did it write into `workspace`, and does `workspace` declare a recipe?
///
/// `Off` and a run that wrote nothing cost one comparison each. A workspace with no recipe is
/// silent — a project that has not said how it is checked is not being failed by this.
///
/// `consent` is what the runtime read from `tools.shell`, and `approver` is the run's own gate: the
/// only two things that decide whether a command the model did not type may run (`#1272`).
///
/// `stop` is the run's own Stop (`#1456`): the recipe is a blocking loop, so the flag is how it
/// learns the run was cancelled — see the note at the `spawn_blocking` below.
pub async fn gate(
    mode: Gate,
    evidence: Evidence<'_>,
    budget: &mut Budget,
    consent: Consent,
    approver: &dyn Approver,
    stop: Option<&crate::cancel::Cancel>,
) -> Decision {
    // Shared and `Copy`, so the body below reads exactly as it did when these were parameters.
    let Evidence {
        wrote,
        workspace,
        run_started,
    } = evidence;
    if mode == Gate::Off || wrote.is_empty() {
        return Decision::Silent;
    }
    // Judge the project the run wrote into, not the directory the workspace was configured with:
    // `workspace/game/` is a project and `workspace/` is only the directory it sits in, so a gate
    // anchored on the workspace asks the wrong tree for a recipe and always finds none.
    let Some(root) = project_root(wrote, workspace) else {
        return Decision::Silent;
    };
    let (at, loaded) = match nearest(&root, workspace) {
        // A recipe that cannot be read is a finding in itself, and worth saying once. It does not
        // retry: the model cannot fix a file it was not asked to write.
        //
        // `#1537`: unless this run is already being held to it. Then the same edit is the exam
        // being torn up — `#1377`'s rewrite in its other spelling — and ending the `block` loop
        // here would leave the failing tree behind, so it spends a retry like any other rewrite.
        Err(why) => {
            return if budget.held && mode == Gate::Block && budget.attempts < MAX_ATTEMPTS {
                budget.attempts += 1;
                Decision::Retry {
                    note: unreadable_recipe_note(&root, &why),
                    sentence: format!("verification: {why}"),
                }
            } else {
                Decision::Notify(format!("verification: {why}"))
            };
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
            return if mode == Gate::Block && budget.attempts < MAX_ATTEMPTS {
                budget.attempts += 1;
                let note = format!(
                    "{sentence}\n\nBefore you finish: declare how this project is checked. Run \
                     `eclipse verify --save` in {} - it proposes only what it can prove, and refuses \
                     to invent a test - or write {} by hand, then say what the verdict was.",
                    root.display(),
                    root.join(verify::RECIPE_FILE).display()
                );
                Decision::Retry { note, sentence }
            } else {
                Decision::Notify(sentence)
            };
        }
        Ok(Some(found)) => found,
    };
    // The run wrote the recipe. Which of two things that is depends on whether it was already being
    // held to one (`#1377`).
    //
    // A recipe that appears in a project that had none is a promise for the *next* run: said once,
    // run never, and never handed back — there is nothing to fix.
    if written_by_this_run(&loaded.path, wrote, run_started, budget.promise) && !budget.held {
        return Decision::Notify(fresh_recipe_sentence(&loaded.recipe.name));
    }
    // A recipe rewritten while the run is already being judged by one is not a new promise at all:
    // it is the check being replaced by the thing being checked. It still does not run, and — the
    // part that matters in `block` — it does not *end* the run either. Ending there would make the
    // blocking loop escapable by editing the exam, which is the one thing it exists to stop: the
    // model would leave a failing `test` behind without ever fixing the code.
    if written_by_this_run(&loaded.path, wrote, run_started, budget.promise) {
        let sentence = rewritten_recipe_sentence(&loaded.recipe.name);
        return if mode == Gate::Block && budget.attempts < MAX_ATTEMPTS {
            budget.attempts += 1;
            Decision::Retry {
                note: rewritten_recipe_note(&loaded.path),
                sentence,
            }
        } else {
            Decision::Notify(sentence)
        };
    }
    // And nothing else runs unattended either. `ask` puts the commands on the run's own card, and
    // a refusal is a refusal: the recipe is left for a person, and the report says nothing was
    // proven. Refusing is not a failure to retry — there is nothing the model can do about it.
    let may_run = match consent {
        Consent::Granted => Ok(()),
        Consent::Ask => approved(approver, &loaded.recipe, &at).await,
        Consent::Refused => Err(
            "this run may not execute shell commands (`tools.shell` is not `allow`), so it was \
             left for you: run `eclipse verify` in that directory"
                .to_string(),
        ),
    };
    let report = match may_run {
        Ok(()) => {
            // `#1518`: the run is held to a promise from the moment a promise is *kept*, not from
            // the moment one was found. A run whose `tools.shell` refused the recipe — or whose card
            // was declined — never ran it, so a recipe it writes afterwards is a new promise rather
            // than a replaced check, and diagnosing it as a rewrite is a sentence about something
            // that never happened (and, in `block`, a retry spent on a promise nobody made).
            budget.held = true;
            budget.promise = digest(&loaded.path);
            // `#1456`: the recipe is `std::process` — `try_wait` polling and drain threads — not a
            // future, so running it on this task made the gate a single poll that never yields:
            // `select!`'s cancel arm could not win, Stop looked ignored for the length of a
            // `cargo test`, and in the gateway one session's recipe held a runtime thread that every
            // other session shares. Off the worker the await is real.
            //
            // The flag matters for the other half: dropping this task's handle cannot stop a
            // blocking job that has already begun, so `verify::run` checks the run's own `Cancel`
            // and tears the child group down instead of running it to completion.
            let at = at.clone();
            let loaded = loaded.clone();
            let wrote = wrote.to_vec();
            let stop = stop.cloned();
            // The same promise the pre-run check used: `inspect` asks the same question after the
            // recipe has run, and answering it from the mtime alone would report the run as having
            // written a recipe it restored (`#1514`).
            let promise = budget.promise;
            match tokio::task::spawn_blocking(move || {
                inspect(&at, &loaded, &wrote, run_started, promise, stop.as_ref())
            })
            .await
            {
                Ok(report) => report,
                // The pool refused the job, or the recipe runner panicked. Nothing was proven, and
                // saying so is the honest answer: a silent gate would read as a pass.
                Err(error) => {
                    return Decision::Notify(format!(
                        "verification: the recipe did not run: {error}"
                    ))
                }
            }
        }
        Err(why) => return Decision::Notify(not_run_sentence(&loaded.recipe.name, &why)),
    };
    let decision = decide(mode, &report, budget.attempts);
    if matches!(decision, Decision::Retry { .. }) {
        budget.attempts += 1;
    }
    decision
}

/// The project directory a run's writes belong to: the deepest common ancestor of the files it
/// wrote, clamped to the workspace.
///
/// One file in `workspace/game/` is the project `workspace/game`. Two files in `game/` and one in
/// the workspace root resolve to the workspace, because there is no narrower answer that is true.
///
/// `#1620`: `pub(crate)` because `diagnostics` asks the same question before it builds — the tool
/// and the gate must name the same project, or a diagnostic would come from a tree nobody edited.
pub(crate) fn project_root(
    wrote: &[std::path::PathBuf],
    workspace: &Path,
) -> Option<std::path::PathBuf> {
    // `#1272`: `.` and `..` are resolved before the filter runs. `Path::starts_with` compares
    // components, so a write to `workspace/../outside/x` kept its `..` and passed a filter meant to
    // keep it out — and the gate then went looking for a recipe outside the workspace, on a write
    // that may itself have been refused.
    let workspace = normalise(workspace);
    let mut dirs = wrote
        .iter()
        .map(|path| normalise(path))
        .filter(|path| path.starts_with(&workspace))
        .map(|path| path.parent().unwrap_or(workspace.as_path()).to_path_buf());
    let mut common = dirs.next()?;
    for dir in dirs {
        while !dir.starts_with(&common) {
            match common.parent() {
                Some(parent) => common = parent.to_path_buf(),
                None => return Some(workspace.clone()),
            }
        }
    }
    if common.starts_with(&workspace) {
        Some(common)
    } else {
        Some(workspace)
    }
}

/// A path with `.` dropped and `..` applied lexically — no filesystem, so a path that does not
/// exist yet is still comparable, which is exactly the case a write is about.
fn normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The nearest declared recipe for `root`, and the directory it was declared in.
///
/// Nearest wins, so a subproject's own promise beats one its parent made, and a recipe in the
/// parent still covers a nested directory - which is what a repository-level recipe is for. The
/// report carries the directory it ran in, so "verified against something" can always be read as
/// "verified against that" - which is why the directory comes back here and not from `root`.
///
/// Two halves on purpose: finding a recipe is one question, running it another, and the gate has to
/// answer the second one (did this run write it, may this run run it) before it does.
///
/// `#1620`: `pub(crate)` for `diagnostics`, which has to find the same recipe before it can run the
/// same `build` phase — a second lookup with its own rules would be a second answer.
pub(crate) fn nearest(
    root: &Path,
    workspace: &Path,
) -> Result<Option<(PathBuf, verify::Loaded)>, String> {
    let workspace = normalise(workspace);
    let mut at = Some(normalise(root));
    while let Some(dir) = at {
        if !dir.starts_with(&workspace) {
            break;
        }
        if let Some(loaded) = verify::resolve(&dir).map_err(|e| format!("{e}"))? {
            return Ok(Some((dir, loaded)));
        }
        if dir == workspace {
            break;
        }
        at = dir.parent().map(Path::to_path_buf);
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

/// Run a declared recipe in `at` and stamp its provenance.
///
/// Only a declared recipe is run here. Detection belongs to `eclipse verify` and `--save`, where a
/// person asked for it: a *guess* run inside the loop can be expensive and can have side effects,
/// and `cargo test --workspace` proposed for a tree that happens to hold a `Cargo.toml` re-enters
/// the suite that is already running (which is how this gate once ate a box at load 478).
///
/// `wrote` is authoritative provenance (`#1295`, item 4): the paths this run's own tools reported
/// writing, so a recipe among them is known — not inferred from a timestamp that a failed
/// `metadata` call silently answered "no" to.
pub fn inspect(
    at: &Path,
    loaded: &verify::Loaded,
    wrote: &[PathBuf],
    run_started: SystemTime,
    promise: Option<u64>,
    stop: Option<&crate::cancel::Cancel>,
) -> Report {
    let opts = verify::Options {
        stop: stop.cloned(),
        ..verify::Options::default()
    };
    let mut report = verify::run(at, &loaded.recipe, &opts);
    if written_by_this_run(&loaded.path, wrote, run_started, promise) {
        report.written_this_run = true;
        // A pass cannot survive this: the run that wrote the exam does not get to sit it.
        report.verdict = report.verdict.max(verify::Verdict::Unverified);
    }
    report
}

/// Whether the recipe file was written by this run: by a tool that said so, or (for a file a
/// `shell` wrote, which no tool names) by being newer than the moment the run began.
///
/// `promise` is the digest of the recipe this run is already being held to. A file that still says
/// exactly that has not been rewritten, whatever its timestamp now is: putting the recipe back is
/// the advice `rewritten_recipe_note` hands the model, and it has to be advice it can follow
/// (`#1514`). A recipe this process cannot read back is counted as changed, because "the same
/// promise" is not something to assume.
pub(crate) fn written_by_this_run(
    recipe: &Path,
    wrote: &[PathBuf],
    run_started: SystemTime,
    promise: Option<u64>,
) -> bool {
    let key = normalise(recipe);
    let touched =
        wrote.iter().any(|path| normalise(path) == key) || written_at_or_after(recipe, run_started);
    touched && promise.is_none_or(|agreed| digest(recipe) != Some(agreed))
}

/// The digest of a file's bytes: FNV-1a, the same dependency-free hash `verify::path_key` uses.
///
/// What matters here is only that the same bytes give the same number within one run — but the
/// stable-everywhere version costs nothing and does not tempt the next caller into `DefaultHasher`.
fn digest(path: &Path) -> Option<u64> {
    let bytes = std::fs::read(path).ok()?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Some(hash)
}

/// How much room the card's command list has before the card is refused instead of clipped.
///
/// Not a message limit: a card is a menu, and consent to a menu somebody was shown part of is not
/// consent. Under this the listing is complete; over it nothing runs and the sentence says why
/// (`#1513`).
const CARD_LISTING_MAX: usize = 1800;

/// The listing a card shows, or the reason it cannot be shown in full.
fn card_listing(commands: &[String]) -> Result<String, String> {
    // `#1675`: a card naming no command at all is not a menu. `ask` still put one up — a summary
    // ending in a colon and nothing after it — and the person was asked to approve nothing, which
    // is the one thing an approval must never be.
    if commands.is_empty() {
        return Err(
            "the recipe declares nothing to run, so there is nothing to approve and nothing was \
             run"
                .to_string(),
        );
    }
    let listing = commands.join("\n");
    let width = listing.chars().count();
    if width <= CARD_LISTING_MAX {
        return Ok(listing);
    }
    Err(format!(
        "the recipe declares {} commands, and naming every one on a single card would take {width} \
         characters — past the {CARD_LISTING_MAX} this card has. Nothing was run rather than put a \
         card in front of you listing only some of what it would execute",
        commands.len()
    ))
}

/// Put the recipe on the run's own approval gate, once, naming every command it would run.
///
/// One card rather than one per phase: a person answering "may this run build and test itself" is
/// answering one question, and four prompts in a row is how that question stops being read.
///
/// `Err` is a card that was declined, or one that could not be asked honestly at all (`#1513`) —
/// the listing used to be cut at 600 characters with no marker, so `build`, `start` and `test`
/// could fall off the card entirely and the person consented to commands they never saw.
async fn approved(
    approver: &dyn Approver,
    recipe: &verify::Recipe,
    at: &Path,
) -> Result<(), String> {
    ask(
        approver,
        recipe,
        at,
        card_commands(recipe, &verify::Phase::all()),
    )
    .await
}

/// The same card for the one phase `diagnostics` may run (`#1620`).
///
/// A card naming a `test` command this call will not run is a menu of things that do not happen:
/// `#1513` is about a person consenting to what they were shown, and a `diagnostics` call shows
/// them the build and runs the build.
pub(crate) async fn approved_build(
    approver: &dyn Approver,
    recipe: &verify::Recipe,
    at: &Path,
) -> Result<(), String> {
    ask(
        approver,
        recipe,
        at,
        card_commands(recipe, &[verify::Phase::Build]),
    )
    .await
}

fn card_commands(recipe: &verify::Recipe, phases: &[verify::Phase]) -> Vec<String> {
    let mut commands = Vec::new();
    for phase in phases {
        for command in recipe.commands(*phase) {
            // `#1676`: `test: ["   "]` drew a card line with no command on it and then ran
            // `/bin/sh -c "   "`, which exits 0 and read as a pass. A blank command is not a
            // command: it is not shown, and `verify::run` reports the phase unverified.
            if command.trim().is_empty() {
                continue;
            }
            commands.push(format!("{}: {command}", phase.name()));
        }
    }
    commands
}

/// Put `commands` on the run's own gate as one card, and run them only if it is allowed.
async fn ask(
    approver: &dyn Approver,
    recipe: &verify::Recipe,
    at: &Path,
    commands: Vec<String>,
) -> Result<(), String> {
    let listing = card_listing(&commands)?;
    let pending = crate::approvals::Pending::new(
        "verify-gate",
        "shell",
        format!(
            "run the recipe `{}` in {}:\n{listing}",
            recipe.name,
            at.display()
        ),
        serde_json::json!({ "recipe": at.join(verify::RECIPE_FILE), "commands": commands })
            .to_string(),
    );
    match approver.decide(&pending).await {
        crate::approvals::Decision::Allow => Ok(()),
        _ => Err("the command was not approved".to_string()),
    }
}

/// The sentence a person reads when the recipe was not run, and why.
fn not_run_sentence(recipe: &str, why: &str) -> String {
    format!("verification: `{recipe}` was not run — nothing here has been proven. {why}.")
}

/// Whether the recipe file that was read was modified at or after `since`.
fn written_at_or_after(path: &Path, since: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|written| written >= since)
        .unwrap_or(false)
}

/// The sentence a person reads when the run wrote the recipe it would be judged by.
fn fresh_recipe_sentence(recipe: &str) -> String {
    format!(
        "verification: `{recipe}` was written by this run, so it cannot certify it - the recipe \
         states nothing before the work and everything after. It was not run either: the run that \
         writes the exam does not sit it. From the next run in this directory it counts."
    )
}

/// The sentence a person reads when a run rewrote the recipe it was already being judged by.
fn rewritten_recipe_sentence(recipe: &str) -> String {
    format!(
        "verification: `{recipe}` was rewritten by this run after this run had already been judged \
         by it, so the check was replaced rather than satisfied - it was not run. Nothing here has \
         been proven: what the code this run changed still fails at is whatever that recipe said \
         before it was edited."
    )
}

/// The same thing said to the model, as the retry it has to answer.
fn rewritten_recipe_note(path: &Path) -> String {
    format!(
        "You rewrote {} during this run. That file is how this project says it is checked, and it \
         was already the recipe this run was being held to - changing it replaces the check instead \
         of passing it, which is why it was not run. Put it back the way it was and fix what the \
         recipe reported, or leave it alone and say plainly what still fails.",
        path.display()
    )
}

/// The same thing said to the model when the recipe it is being held to no longer parses.
///
/// `#1537`: the corrupt branch is `rewritten_recipe_note` in its other spelling — the exam is not
/// just edited but broken — and the advice is the same, because the fix is the same.
fn unreadable_recipe_note(root: &Path, why: &str) -> String {
    format!(
        "{} cannot be read any more, and it is the recipe this run is already being held to: {why}. \
         Breaking it replaces the check instead of passing it, which is why nothing was run. Put it \
         back the way it was and fix what the recipe reported, or leave it alone and say plainly \
         what still fails.",
        root.join(verify::RECIPE_FILE).display()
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
    use crate::tools::{AllowAll, DenyAll};

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eclipse-gate-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `#1675`: a card naming no command at all is not a menu. `ask` still put one up — a summary
    /// ending in a colon and nothing after it — and the person was asked to approve nothing.
    #[test]
    fn a_card_that_names_no_command_is_not_a_card() {
        let why = card_listing(&[]).expect_err("nothing to approve is not a card");
        assert!(why.contains("nothing to approve"), "{why}");
        assert_eq!(
            card_listing(&["build: cargo build".to_string()]).unwrap(),
            "build: cargo build",
            "and a listing with something in it is unchanged"
        );
    }

    /// `#1676`: `test: ["   "]` drew a card line with no command on it, and the same blank string
    /// was the phase's only entry — so the card named a phase that ran nothing.
    #[test]
    fn a_blank_command_is_not_put_on_the_card() {
        let mut r = verify::Recipe {
            name: "test".into(),
            build: vec!["cargo build".into()],
            test: vec!["   ".into()],
            ..verify::Recipe::default()
        };
        let listed = card_commands(&r, &verify::Phase::all());
        assert_eq!(listed, vec!["build: cargo build".to_string()], "{listed:?}");
        // A recipe whose only command is blank has nothing to approve at all.
        r.build.clear();
        assert!(card_listing(&card_commands(&r, &verify::Phase::all())).is_err());
    }

    /// `#1519`: a registry with no `shell` tool is not a registry that may run the recipe.
    ///
    /// The rule is written in this module's header, on [`Consent::Refused`] and in
    /// `docs/TECHNICAL.md`; the mapping in the runtime read the absence as `ask`, which every
    /// permissive approver answers with a yes — so a flare narrowed to the readers still ran the
    /// project's `build`/`test`.
    #[test]
    fn a_registry_without_a_shell_tool_refuses_the_recipe() {
        use crate::config::Policy;
        assert_eq!(
            consent(None),
            Consent::Refused,
            "no shell tool: nothing runs"
        );
        assert_eq!(consent(Some((Policy::Deny, false))), Consent::Refused);
        assert_eq!(
            consent(Some((Policy::Allow, true))),
            Consent::Refused,
            "a disabled tool is not in the registry in any useful sense"
        );
        assert_eq!(
            consent(Some((Policy::Ask, true))),
            Consent::Refused,
            "and disabling it does not turn `ask` into a card"
        );
        assert_eq!(
            consent(Some((Policy::Ask, false))),
            Consent::Ask,
            "the permission a typed command needs"
        );
        assert_eq!(
            consent(Some((Policy::Allow, false))),
            Consent::Granted,
            "the one answer that runs unattended"
        );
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

    #[tokio::test]
    async fn no_recipe_in_block_hands_the_model_one_turn() {
        // The whole point of `block`: the model is asked to declare the project, not merely told
        // afterwards that nobody did (#1244).
        let root = scratch("block-no-recipe");
        let wrote = vec![root.join("game/index.html")];
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        let mut budget = Budget::default();
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        match decision {
            Decision::Retry { note, .. } => {
                assert!(
                    note.contains("declares no way"),
                    "names the finding: {note}"
                );
                assert!(note.contains("verify --save"), "says what to do: {note}");
                assert!(note.contains("environment.json"), "and where: {note}");
            }
            other => panic!("block should ask the model, not decide for it: {other:?}"),
        }
        assert_eq!(budget.attempts, 1, "the retry spends one attempt");
    }


