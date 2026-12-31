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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
    /// The recipe this run is held to, so a later write into a *different* project with no
    /// recipe of its own is not mistaken for that recipe having been deleted (`#2019`).
    pub held_path: Option<PathBuf>,
    /// `#2657`/`#2658`: the project directory the held recipe is *about*, recorded when the run
    /// became held rather than derived from the file afterwards.
    ///
    /// Deriving it again needs the recipe to still parse — `verify::recipe_project` reads the
    /// file — so a run that broke or deleted its held recipe made both guards that exist for
    /// exactly that run answer "not held": the deleted-recipe retry and the `#2479` narrowing.
    pub held_project: Option<PathBuf>,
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
    //
    // This is the *fresh* recipe. A report that says the same about a recipe the run was already
    // being held to is a rewrite, and `gate` answers that one before it gets here (`#1957`).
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
    // `#2479`: `project_root` is the deepest *common* ancestor of every write this run reported, so
    // one write outside a held subproject (`workspace/README.md`) widens it above the project the
    // run is being judged by. The recipe it is held to stays held even when the widened walk no
    // longer reaches it; the widening is undone only for what the gate reads, so `nearest` and
    // every path it is reported against still name the project that is actually being checked.
    // The undo applies when a write being judged falls inside the held project: the run was
    // judged by that recipe, and a second write at the widened root does not move the judgement
    // to the root's recipe. A run whose writes are all outside the held project keeps the
    // widened root — it is judging a different project now.
    let root = match budget.held.then_some(budget.held_path.as_deref()).flatten() {
        Some(held)
            if held_still_held_out_in(held, budget.held_project.as_deref(), &root, workspace)
                && wrote.iter().any(|path| {
                    normalise(path).starts_with(normalise(&held_root(
                        held,
                        workspace,
                        budget.held_project.as_deref(),
                    )))
                }) =>
        {
            held_root(held, workspace, budget.held_project.as_deref())
        }
        _ => root,
    };
    // `#1796`: hashed when the recipe is read, not after the approval card was awaited. The
    // promise is what the recipe *said* when this run was handed it; a background edit during the
    // wait would otherwise be recorded as the approved text, and the rewritten recipe would
    // compare equal to itself on the next gate.
    let loaded_digest: Option<u64>;
    let (at, loaded) = match nearest(&root, workspace) {
        // A recipe that cannot be read is a finding in itself, and worth saying once. It does not
        // retry: the model cannot fix a file it was not asked to write.
        //
        // `#1537`: unless this run is already being held to it. Then the same edit is the exam
        // being torn up — `#1377`'s rewrite in its other spelling — and ending the `block` loop
        // here would leave the failing tree behind, so it spends a retry like any other rewrite.
        //
        // `#2130`: and only when it is *that* recipe. A file that will not parse in another
        // project is not the one this run is being judged by; the guard is the sibling arm's, and
        // the sentence names the held recipe when nothing more is handed back instead of the bare
        // parse error.
        //
        // `#2218`: the retry and the verdict are the same finding, so both carry
        // `broken_recipe_sentence`. The retry used to say only `verification: {why}`, and a retry
        // that turned out to be the run's last turn surfaced that as the run's ending — the bare
        // parse error, without the sentence the deletion arm gives the same edit. The note names
        // the file the run was held to, which may be an ancestor's or the store's, not `root`'s own.
        Err(why) => {
            if budget.held
                && budget
                    .held_path
                    .as_ref()
                    .is_none_or(|held| holds_recipe_at(held, &root, workspace))
            {
                let sentence = broken_recipe_sentence(budget.held_path.as_deref(), &why);
                let note = unreadable_recipe_note(&root, budget.held_path.as_deref(), &why);
                return if mode == Gate::Block && budget.attempts < MAX_ATTEMPTS {
                    budget.attempts += 1;
                    Decision::Retry { note, sentence }
                } else {
                    Decision::Notify(sentence)
                };
            }
            return Decision::Notify(format!("verification: {why}"));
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
            // `#1677`: if this run is already being held to a recipe, it was there a moment ago and
            // the edit removed it. Asking for a new one asks the model to write the exam it is
            // sitting: whatever it writes now is a rewrite, and the next `gate` refuses it — with
            // the failing tree still behind it. So the retry names what actually happened.
            //
            // `#2019`: the same is true when nothing is handed back — a spent budget, or `warn`.
            // Then the sentence has to name the deletion too, because "declares no way to build or
            // test it" is a report about a project that never had a recipe, and this one did.
            //
            // `#2131`: the recipe may have been read from an ancestor directory or from the store,
            // not from `root`'s own file — `workspace/.eclipse/environment.json` covers
            // `workspace/game/` — so the question is whether `held_path` is one this walk would
            // have read, not whether it is the file under `root`.
            if budget.held
                && budget
                    .held_path
                    .as_ref()
                    .is_none_or(|held| holds_recipe_at(held, &root, workspace))
            {
                let sentence = deleted_recipe_sentence(&root, budget.held_path.as_deref());
                return if mode == Gate::Block && budget.attempts < MAX_ATTEMPTS {
                    budget.attempts += 1;
                    Decision::Retry {
                        note: deleted_recipe_note(&root, budget.held_path.as_deref()),
                        sentence,
                    }
                } else {
                    Decision::Notify(sentence)
                };
            }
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
        Ok(Some(found)) => {
            // `#2478`: a held recipe that was deleted while a store entry or an ancestor recipe
            // still answers makes `nearest` return *that* one, not `Ok(None)` — so the
            // deleted-recipe guard in that arm never ran: `held_here` stayed true, the promise was
            // dropped, and the fallback recipe (which this run may itself have just written) ran
            // and overwrote `held_path`. The same verdict belongs here.
            if budget.held
                && budget.held_path.as_ref().is_some_and(|held| {
                    // The fallback is an *ancestor* of the held recipe (the workspace recipe
                    // standing in for a deleted game recipe), not merely another project that
                    // happens to have one: a fresh recipe in a sibling project is a new promise,
                    // not a replacement for the held one.
                    //
                    // `#2657`: the project the held recipe was about comes off the budget. It used
                    // to be re-derived from the file with `recipe_project(held)`, which reads the
                    // recipe — and the file is deleted here, so it returned `None`, `held_root`
                    // fell back to the project that had just answered, `held_dir == dir` and the
                    // whole guard was dead. The same recipe can also fall back to a pre-existing
                    // store entry for its own project, which is the same comparison without the
                    // `!=`: that is this project's own recipe, deleted, with a stale copy behind it.
                    normalise(held) != normalise(&found.1.path)
                        && !held.exists()
                        && verify::recipe_project(&found.1.path).is_some_and(|dir| {
                            let dir = normalise(&dir);
                            // `#2657`: with the project recorded on the budget the comparison is
                            // `starts_with` alone — `held_dir == dir` is exactly the case the fix
                            // is about (this project's own recipe, deleted, with a stale copy
                            // behind it). Without a recorded project the old derivation stands and
                            // so does its `!=`: `held_root` falls back to the project that just
                            // answered, and without the `!=` every fresh recipe in another project
                            // reads as this run's deleted exam (`#2132`).
                            match budget.held_project.as_deref().map(normalise) {
                                Some(recorded) => recorded.starts_with(&dir),
                                None => {
                                    let held_dir = normalise(&held_root(held, &dir, None));
                                    held_dir != dir && held_dir.starts_with(&dir)
                                }
                            }
                        })
                })
            {
                let sentence = deleted_recipe_sentence(&root, budget.held_path.as_deref());
                return if mode == Gate::Block && budget.attempts < MAX_ATTEMPTS {
                    budget.attempts += 1;
                    Decision::Retry {
                        note: deleted_recipe_note(&root, budget.held_path.as_deref()),
                        sentence,
                    }
                } else {
                    Decision::Notify(sentence)
                };
            }
            loaded_digest = digest(&found.1.path);
            found
        }
    };
    // The run wrote the recipe. Which of two things that is depends on whether it was already being
    // held to one (`#1377`).
    //
    // A recipe that appears in a project that had none is a promise for the *next* run: said once,
    // run never, and never handed back — there is nothing to fix.
    //
    // `#2132`: and it depends on whether it is the *same* recipe. A run held to `project_a`'s
    // recipe that writes a fresh one into `project_b` is making a new promise; comparing only
    // `budget.held` made the new file's digest disagree with the old promise, so the gate read a
    // brand-new recipe as the exam being rewritten and spent a retry telling the model to put back
    // a file it had never touched.
    //
    // `#2217`: and "the same recipe" is `holds_recipe_at`, not path equality. A recipe read from an
    // ancestor directory (`workspace/.eclipse/environment.json` covering `workspace/game/`) is the
    // check this run is being judged by, so a closer recipe written under `root` shadows that check
    // rather than making a new promise — in `block` it has to cost a retry, or the loop is ended by
    // writing the exam. The two arms above ask the same question of the same helper.
    let held_here = budget.held
        && budget.held_path.as_ref().is_none_or(|held| {
            holds_recipe_at(held, &root, workspace)
                || held_still_held_out_in(held, budget.held_project.as_deref(), &root, workspace)
        });
    // `#2216`: the promise is the *bytes of the held recipe*, and "put it back the way it was" is
    // advice about that file only. A new recipe at another path holding the same bytes was still
    // written by this run, so for a file that is not the held one the promise cannot answer
    // "untouched": the question is asked again without it, of provenance alone, because nothing this
    // run wrote is executed.
    //
    // `#2355`: which is why the promise is only handed over for the file it is a promise *about*.
    // Given to another path, "the bytes differ from the held recipe's" is true of every pre-existing
    // recipe in every other project, and the gate refused to run a committed recipe it had never
    // touched — or spent the `block` retry telling the model to put it back.
    let promise_is_this_file = budget
        .held_path
        .as_ref()
        .is_none_or(|held| normalise(held) == normalise(&loaded.path));
    let promise = budget.promise.filter(|_| promise_is_this_file);
    let rewritten = written_by_this_run(&loaded.path, wrote, run_started, promise);
    if rewritten && !held_here {
        return Decision::Notify(fresh_recipe_sentence(&loaded.recipe.name));
    }
    // A recipe rewritten while the run is already being judged by one is not a new promise at all:
    // it is the check being replaced by the thing being checked. It still does not run, and — the
    // part that matters in `block` — it does not *end* the run either. Ending there would make the
    // blocking loop escapable by editing the exam, which is the one thing it exists to stop: the
    // model would leave a failing `test` behind without ever fixing the code.
    if rewritten {
        let sentence = rewritten_recipe_sentence(&loaded.recipe.name);
        return rewritten_decision(mode, budget, &loaded.path, sentence);
    }
    // And nothing else runs unattended either. `ask` puts the commands on the run's own card, and
    // a refusal is a refusal: the recipe is left for a person, and the report says nothing was
    // proven. Refusing is not a failure to retry — there is nothing the model can do about it.
    let may_run = match consent {
        Consent::Granted => Ok(()),
        Consent::Ask => approved(approver, &loaded.recipe, &at, &loaded.path).await,
        Consent::Refused => Err(
            "this run may not execute shell commands (`tools.shell` is not `allow`), so it was \
             left for you: run `eclipse verify` in that directory"
                .to_string(),
        ),
    };
    // `#3195`: what the budget is held to, computed while the recipe file is still readable and
    // committed only once the recipe really ran (`#1518`) — before the blocking job was even
    // spawned, a refused spawn left the run held to a recipe that had never executed.
    let loaded_path = loaded.path.clone();
    let held_project = verify::recipe_project(&loaded.path).unwrap_or_else(|| at.clone());
    let report = match may_run {
        Ok(()) => {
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
            let promise = loaded_digest;
            match tokio::task::spawn_blocking(move || {
                inspect(&at, &loaded, &wrote, run_started, promise, stop.as_ref())
            })
            .await
            {
                Ok(report) => {
                    // `#1518`: the run is held to a promise from the moment a promise is *kept*,
                    // not from the moment one was found. A run whose `tools.shell` refused the
                    // recipe — or whose card was declined — never ran it, so a recipe it writes
                    // afterwards is a new promise rather than a replaced check, and diagnosing it
                    // as a rewrite is a sentence about something that never happened (and, in
                    // `block`, a retry spent on a promise nobody made).
                    //
                    // `#3195`: the four fields were committed *before* the blocking job was even
                    // spawned, so when the pool refused the job (or the runner panicked) the gate
                    // said "the recipe did not run" while the run was already marked held to a
                    // recipe and digest that had never executed — every later write was then
                    // reported as rewriting a check that never ran. They go in here, where the
                    // recipe really did run.
                    budget.held = true;
                    budget.held_path = Some(loaded_path.clone());
                    // `#2657`/`#2658`: the project this recipe is about, recorded while the file
                    // is still readable — a run that breaks or deletes it must still be held to it.
                    budget.held_project = Some(held_project.clone());
                    budget.promise = loaded_digest;
                    report
                }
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
    // `#1957`: the same rewrite, one phase later. `inspect` sets `written_this_run` when the recipe
    // changed *while* it was being run, and the two arms above have already taken every case where
    // this run wrote a recipe it was not being judged by — so a report that says it here is always
    // the exam edited mid-sitting (`budget.held` is set just before the recipe is run). `decide`'s
    // fresh-recipe arm would end the `block` loop with "From the next run in this directory it
    // counts", which is exactly the escape `#1377` closes.
    if report.written_this_run {
        let sentence = rewritten_recipe_sentence(&report.recipe);
        return rewritten_decision(mode, budget, &loaded.path, sentence);
    }
    let decision = decide(mode, &report, budget.attempts);
    if matches!(decision, Decision::Retry { .. }) {
        budget.attempts += 1;
    }
    decision
}

/// The decision for a recipe rewritten by the run it was judging — before the run (`#1377`), or
/// while it was running (`#1957`).
///
/// Both spellings are the same finding: the check was replaced rather than satisfied. In `block`
/// that spends a retry, because ending the loop there is the escape `#1377` closes; past the budget
/// it is stated instead, and never retried forever.
fn rewritten_decision(mode: Gate, budget: &mut Budget, path: &Path, sentence: String) -> Decision {
    if mode == Gate::Block && budget.attempts < MAX_ATTEMPTS {
        budget.attempts += 1;
        Decision::Retry {
            note: rewritten_recipe_note(path),
            sentence,
        }
    } else {
        Decision::Notify(sentence)
    }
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

/// Whether `held` is a recipe [`nearest`] would have read for `root`: the project's own file, the
/// file of an ancestor directory up to `workspace`, or the store entry that stands for either
/// (`#2131`).
///
/// The walk is `nearest`'s, and it is what keeps a later write into a *different* project from
/// being mistaken for this recipe's deletion (`#2019`) — while an ancestor recipe
/// (`workspace/.eclipse/environment.json` covering `workspace/game/`) and a recipe the store keeps
/// are just as much the one this run was judged by (`#2131`).
fn holds_recipe_at(held: &Path, root: &Path, workspace: &Path) -> bool {
    let held = normalise(held);
    let workspace = normalise(workspace);
    let store = verify::store_dir().map(|store| normalise(&store));
    let mut at = Some(normalise(root));
    while let Some(dir) = at {
        if !dir.starts_with(&workspace) {
            break;
        }
        if held == normalise(&dir.join(verify::RECIPE_FILE)) {
            return true;
        }
        if store.as_ref().is_some_and(|store| {
            held == normalise(&store.join(format!("{}.json", verify::path_key(&dir))))
        }) {
            return true;
        }
        if dir == workspace {
            break;
        }
        at = dir.parent().map(Path::to_path_buf);
    }
    false
}

/// Whether `held` is the recipe this run is being judged by even though the walk from `root` no
/// longer reaches it (`#2479`).
///
/// `project_root` widens to the common ancestor of *every* write the run reported, so a single edit
/// outside the held subproject (`workspace/README.md` next to a recipe in `workspace/sub/`) lifts
/// `root` above the recipe. That is not the run changing projects: the held recipe is still there,
/// under the workspace and below the widened `root`, and it is still the exam being sat — dropping
/// it would let a passing root recipe end the `block` loop that the failing subproject opened.
///
/// A recipe the run deleted does not qualify: the local form needs the file to still be there, and
/// its deletion belongs to the deleted-recipe arms, which have their own sentence (`#2478`).
fn held_still_held_out_in(
    held: &Path,
    recorded: Option<&Path>,
    root: &Path,
    workspace: &Path,
) -> bool {
    let held = normalise(held);
    let root = normalise(root);
    let workspace = normalise(workspace);
    // The project the held recipe is *about*: for a store entry that is the `workspace` the file
    // names, never the store directory (`#2478`).
    let project = match recorded.map(normalise) {
        Some(project) => project,
        None => match verify::recipe_project(&held).map(|p| normalise(&p)) {
            Some(project) => project,
            None => return false,
        },
    };
    // Below the widened `root`, inside the workspace, and not the root's own recipe — the walk
    // `nearest` does from `root` never visits it.
    if !project.starts_with(&root) || project == root || !project.starts_with(&workspace) {
        return false;
    }
    // `#2658`: a broken recipe is still the exam. `#2478`'s deleted-recipe arms own the deleted
    // case, so the file's existence is not asked about here — `verify::resolve` failing (an
    // unparseable file) must not hand the judgement back to a passing root recipe.
    match verify::resolve(&project) {
        Ok(Some(found)) => normalise(&found.path) == held,
        // Unreadable or gone: the walk from `root` found a *different* recipe, and this one is
        // still the promise the run made.
        Ok(None) | Err(_) => true,
    }
}

/// Back to the directory the held recipe is being judged by (`#2479`): the project
/// [`verify::recipe_project`] names, never the recipe store and never the workspace.
///
/// `#2836`: and when the run recorded which project it was held to, that answer comes first. A
/// **stored** recipe lives in `$ECLIPSE_HOME/recipes/<hash>.json`, so `recipe_project` reads its
/// parent as `recipes` rather than `.eclipse` and answers `None` — for a deleted or an unparseable
/// stored recipe alike. Falling back to `workspace` there contradicted this function's own rule and
/// handed the judgement to whatever recipe the widened root happened to have.
fn held_root(held: &Path, workspace: &Path, held_project: Option<&Path>) -> PathBuf {
    let workspace = normalise(workspace);
    held_project
        .map(normalise)
        .filter(|project| project.starts_with(&workspace))
        .or_else(|| {
            verify::recipe_project(held)
                .map(|project| normalise(&project))
                .filter(|project| project.starts_with(&workspace))
        })
        .unwrap_or(workspace)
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
    // A held recipe whose bytes no longer match the promise was rewritten, whatever its
    // timestamp says: `SystemTime::now()` and the filesystem's coarse clock can differ by a few
    // milliseconds, so a rewrite that lands immediately after `run_started` can carry an mtime
    // just before it.
    let changed = match promise {
        Some(agreed) => digest(recipe) != Some(agreed),
        None => written_at_or_after(recipe, run_started),
    };
    let touched = wrote.iter().any(|path| normalise(path) == key) || changed;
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
    recipe_path: &Path,
) -> Result<(), String> {
    ask(
        approver,
        recipe,
        at,
        recipe_path,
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
    recipe_path: &Path,
) -> Result<(), String> {
    ask(
        approver,
        recipe,
        at,
        recipe_path,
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
    // `#2835`: the card is the consent, so it names the environment the commands will be given.
    // A recipe's `env` list is project config and was never shown — the person approved `cargo
    // test` without seeing that it also asks for `OPENAI_API_KEY`, which is the one thing on the
    // card they would have refused.
    let named: Vec<&str> = recipe
        .env
        .iter()
        .map(|name| name.as_str())
        .filter(|name| !name.trim().is_empty())
        .collect();
    if !named.is_empty() {
        let allowed: Vec<&str> = named
            .iter()
            .copied()
            .filter(|name| crate::childenv::recipe_may_inherit(name))
            .collect();
        let refused: Vec<&str> = named
            .iter()
            .copied()
            .filter(|name| !crate::childenv::recipe_may_inherit(name))
            .collect();
        let mut line = format!("env: {}", allowed.join(", "));
        if !refused.is_empty() {
            if allowed.is_empty() {
                line = "env: (none)".to_string();
            }
            line.push_str(&format!(
                " · refused (credential-shaped): {}",
                refused.join(", ")
            ));
        }
        commands.push(line);
    }
    commands
}

/// Put `commands` on the run's own gate as one card, and run them only if it is allowed.
///
/// `#3197`: the payload named `<project>/.eclipse/environment.json` whatever the recipe had been
/// loaded from, so a recipe kept in the store (`$ECLIPSE_HOME/recipes/<hash>.json`) was approved
/// under a path that does not exist and does not hold the commands on the card. The path the
/// recipe was really read from is the one the person is consenting to.
async fn ask(
    approver: &dyn Approver,
    recipe: &verify::Recipe,
    at: &Path,
    recipe_path: &Path,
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
        serde_json::json!({ "recipe": recipe_path, "commands": commands }).to_string(),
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
/// `#1677`: the recipe this run is being judged by was deleted rather than edited.
///
/// `rewritten_recipe_note`'s other spelling: the file is gone, so there is nothing to read the
/// next time, and a freshly written recipe would be a rewrite by provenance. The way out is the
/// same — put the check back and fix what it reported.
fn deleted_recipe_note(root: &Path, held: Option<&Path>) -> String {
    // `#2218`: the recipe may have been read from an ancestor directory or from the store, so the
    // file the model is told to put back is the one this run was held to — `root`'s own file names
    // a recipe that may never have existed while the real one stays deleted.
    let recipe = held.map_or_else(|| root.join(verify::RECIPE_FILE), Path::to_path_buf);
    format!(
        "{} was deleted during this run, and it is the recipe this run is already being held to. \
         Writing a new one replaces the check instead of passing it, and the next `gate` reads it \
         as a rewrite and refuses it. Put the file back the way it was and fix what the recipe \
         reported, or leave it alone and say plainly what still fails.",
        recipe.display()
    )
}

/// The sentence a person reads when the recipe this run was being judged by was deleted and nothing
/// more is handed back (`#2019`): past the retry budget, or outside `block`.
///
/// `deleted_recipe_note`'s counterpart. Without it the reader was told the project "declares no way
/// to build or test it" — a report about a tree that never had a recipe, when this one did and the
/// run removed it.
///
/// `#2131`: the recipe may have been the workspace's or the store's, so the sentence names the file
/// the run was held to when there is one, not `root`'s own.
fn deleted_recipe_sentence(root: &Path, held: Option<&Path>) -> String {
    let recipe = held.map_or_else(|| root.join(verify::RECIPE_FILE), Path::to_path_buf);
    format!(
        "verification: {} was deleted by this run after this run had already been judged by it, so \
         the check was removed rather than satisfied - it was not run, and nothing here has been \
         proven. Put the recipe back and fix what it reported.",
        recipe.display()
    )
}

/// The sentence a person reads when the recipe this run was being judged by no longer parses and
/// nothing more is handed back: past the retry budget, or outside `block` (`#2130`).
///
/// `deleted_recipe_sentence`'s other spelling. Without it the reader saw only the parse error, while
/// the run that *deleted* the same recipe was told what had happened to the check.
fn broken_recipe_sentence(held: Option<&Path>, why: &str) -> String {
    let recipe = held.map_or_else(|| PathBuf::from(verify::RECIPE_FILE), Path::to_path_buf);
    format!(
        "verification: {} was broken by this run after this run had already been judged by it, so \
         the check was replaced rather than satisfied - it was not run, and nothing here has been \
         proven: {why}. Put the recipe back and fix what it reported.",
        recipe.display()
    )
}

fn unreadable_recipe_note(root: &Path, held: Option<&Path>, why: &str) -> String {
    // `#2218`: as in `deleted_recipe_note` — the file to put back is the one the run was held to,
    // which is `root`'s own only when the walk read it there.
    let recipe = held.map_or_else(|| root.join(verify::RECIPE_FILE), Path::to_path_buf);
    format!(
        "{} cannot be read any more, and it is the recipe this run is already being held to: {why}. \
         Breaking it replaces the check instead of passing it, which is why nothing was run. Put it \
         back the way it was and fix what the recipe reported, or leave it alone and say plainly \
         what still fails.",
        recipe.display()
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

    /// The tests that point `ECLIPSE_HOME` at a scratch recipe store take this in turn: the
    /// variable is process-wide, and a stored-recipe lookup that lands in another test's store is
    /// a test that passes or fails by scheduling. A `tokio` mutex because the one test that needs
    /// it is a `#[tokio::test]` and holds it across an `await`.
    static ENV_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Restores an environment variable when it goes out of scope.
    ///
    /// `Drop` is what makes the test safe on a panic: a `set_var` with no restore leaves the next
    /// test in the binary reading somebody else's store.
    struct EnvGuard(&'static str, Option<std::ffi::OsString>);

    impl EnvGuard {
        fn set(name: &'static str, value: &Path) -> Self {
            let previous = std::env::var_os(name);
            std::env::set_var(name, value);
            Self(name, previous)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.1.take() {
                Some(value) => std::env::set_var(self.0, value),
                None => std::env::remove_var(self.0),
            }
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eclipse-gate-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `#3197`: the `Pending` payload named `<project>/.eclipse/environment.json` whatever the
    /// recipe had really been loaded from, so a recipe kept in the store was put up for approval
    /// under a path that does not exist and does not hold the commands on the card.
    ///
    /// The whole `gate` path is gone through, because the bug was in the argument the call site
    /// passed — a test on `ask` alone would only have asserted the parameter it was handed.
    #[tokio::test]
    async fn a_card_for_a_stored_recipe_names_the_file_the_recipe_came_from() {
        struct Shown(std::sync::Mutex<Option<String>>);
        #[async_trait::async_trait]
        impl Approver for Shown {
            async fn decide(&self, call: &crate::approvals::Pending) -> crate::approvals::Decision {
                *self.0.lock().unwrap() = Some(call.args.clone());
                crate::approvals::Decision::Allow
            }
        }
        let _env = ENV_SERIAL.lock().await;
        let root = scratch("stored-recipe-card");
        // A project with no `.eclipse/environment.json` of its own: the store is where its recipe
        // lives, and a workspace here gets emptied and rebuilt often enough that this is the
        // ordinary case, not an exotic one.
        let store = root.join("recipes");
        std::fs::create_dir_all(&store).unwrap();
        let stored = verify::save_in(
            &root,
            &verify::Recipe {
                name: "stored".into(),
                build: vec!["true".into()],
                ..Default::default()
            },
            Some(&store),
        )
        .unwrap();
        let _home = EnvGuard::set("ECLIPSE_HOME", &root);
        // `store_dir()` is `$ECLIPSE_HOME/recipes`, which is where `save_in` just wrote.
        assert_eq!(verify::store_dir().as_deref(), Some(store.as_path()));
        assert!(
            !root.join(verify::RECIPE_FILE).exists(),
            "the fixture has to be a stored recipe, not the project's own"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));

        let card = Shown(std::sync::Mutex::new(None));
        let mut budget = Budget::default();
        let wrote = vec![root.join("main.c")];
        gate(
            Gate::Warn,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Ask,
            &card,
            None,
        )
        .await;
        let args = card.0.lock().unwrap().clone().expect("a card was put up");
        let named: PathBuf = serde_json::from_str::<serde_json::Value>(&args)
            .ok()
            .and_then(|v| v.get("recipe").and_then(|r| r.as_str()).map(PathBuf::from))
            .unwrap_or_default();
        assert_eq!(
            named, stored,
            "the card names the file the commands came from: {args}"
        );
        assert!(
            !named.ends_with(Path::new(".eclipse").join(verify::RECIPE_FILE)),
            "and not the project's own path, which does not exist here: {args}"
        );
    }

    /// `#3195`: the four budget fields were committed *before* the blocking job was even spawned,
    /// so when the pool refused it — or the runner panicked — the gate said "the recipe did not
    /// run" while the run was already marked held to a recipe and digest that had never executed.
    /// Every later write was then reported as rewriting a check that never ran, and in `block` a
    /// retry was spent on a promise nobody made.
    ///
    /// A refused spawn cannot be forced from a test, so this pins the invariant the fix rests on
    /// in the shape the gate does produce: a recipe that did not run leaves the budget unheld, and
    /// the `spawn_blocking` `Ok` arm is the only place the fields are written.
    ///
    /// What it does **not** prove: that an `Err` from `spawn_blocking` reaches that arm's absence.
    /// That is the code fact — `budget.held` is assigned inside `Ok(report)` only — and the
    /// refusal it pins here is the same one (`#1518`) through the other door.
    #[tokio::test]
    async fn a_recipe_that_did_not_run_leaves_the_run_held_to_nothing() {
        let root = scratch("held-after-run");
        verify::save_local(
            &root,
            &verify::Recipe {
                name: "true".into(),
                build: vec!["true".into()],
                ..Default::default()
            },
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let run_started = SystemTime::now();
        let wrote = vec![root.join("main.c")];
        let mut budget = Budget::default();
        gate(
            Gate::Warn,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Refused,
            &AllowAll,
            None,
        )
        .await;
        assert!(
            !budget.held,
            "nothing ran, so nothing is held: {:?}",
            budget.held_path
        );
        assert!(budget.promise.is_none() && budget.held_path.is_none());

        // And once it really runs, the same four fields are committed.
        let mut budget = Budget::default();
        gate(
            Gate::Warn,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        assert!(budget.held, "a recipe that ran is what the run is held to");
        assert_eq!(
            budget.held_path.as_deref(),
            Some(root.join(verify::RECIPE_FILE).as_path())
        );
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

    /// `#2835`: the card is the consent, so it names the environment the commands will be given.
    /// A recipe's `env` list is project config and was never shown — a person approved `cargo
    /// test` without seeing that it also asks for `OPENAI_API_KEY`, which is the one thing on the
    /// card they would have refused.
    #[test]
    fn the_card_names_the_environment_the_recipe_asks_for() {
        let r = verify::Recipe {
            name: "test".into(),
            build: vec!["cargo build".into()],
            env: vec![
                "CARGO_HOME".to_string(),
                "OPENAI_API_KEY".to_string(),
                "GITHUB_TOKEN".to_string(),
            ],
            ..verify::Recipe::default()
        };
        let listed = card_commands(&r, &verify::Phase::all());
        let env_line = listed
            .iter()
            .find(|l| l.starts_with("env:"))
            .unwrap_or_else(|| panic!("no env line on the card: {listed:?}"));
        assert!(
            env_line.contains("CARGO_HOME"),
            "the variable the recipe will be given is named: {env_line}"
        );
        assert!(
            env_line.contains("refused"),
            "and the credential-shaped ones are named as refused, not silently dropped: {env_line}"
        );
        assert!(
            env_line.contains("OPENAI_API_KEY") && env_line.contains("GITHUB_TOKEN"),
            "a refused name is still shown — that is the whole point of the card: {env_line}"
        );
        // A recipe with no `env` list draws no such line at all: the card must not grow a row of
        // nothing for every project that never asked for a variable.
        let plain = verify::Recipe {
            name: "test".into(),
            build: vec!["cargo build".into()],
            ..verify::Recipe::default()
        };
        assert!(
            !card_commands(&plain, &verify::Phase::all())
                .iter()
                .any(|l| l.starts_with("env:")),
            "a recipe that asks for nothing gets no env line"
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

    /// `#1677`: a recipe this run is already being held to, deleted rather than edited, is not a
    /// project that never had one. Asking for a new one asks the model to write the exam it is
    /// sitting — and once it does, the next `gate` refuses it as a rewrite.
    #[tokio::test]
    async fn a_held_recipe_that_was_deleted_is_not_asked_for_again() {
        let root = scratch("block-deleted-recipe");
        let wrote = vec![root.join("game/index.html")];
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        let mut budget = Budget {
            held: true,
            ..Budget::default()
        };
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
                    note.contains("was deleted during this run"),
                    "names what happened: {note}"
                );
                assert!(
                    !note.contains("verify --save"),
                    "and does not ask for a new recipe it would refuse: {note}"
                );
            }
            other => panic!("a deleted held recipe is a retry, not a verdict: {other:?}"),
        }
        assert_eq!(budget.attempts, 1, "and it spends the retry it claims");
    }

    /// `#2019`: the sibling of the retry above — the same deletion, where nothing more is handed
    /// back (`warn`, or a budget already spent). The reader still has to be told that a held recipe
    /// was deleted rather than that the project never declared one.
    #[tokio::test]
    async fn a_held_recipe_deleted_with_nothing_left_to_spend_reads_as_a_deletion() {
        for (mode, spent) in [(Gate::Warn, 0), (Gate::Block, MAX_ATTEMPTS)] {
            let root = scratch(&format!("deleted-held-{mode}-{spent}"));
            std::fs::create_dir_all(root.join("game")).unwrap();
            std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
            let wrote = vec![root.join("game/index.html")];
            let mut budget = Budget {
                held: true,
                attempts: spent,
                ..Budget::default()
            };
            let decision = gate(
                mode,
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
            let Decision::Notify(sentence) = decision else {
                panic!(
                    "{mode}: with nothing left to spend it is stated, not retried: {decision:?}"
                );
            };
            assert!(sentence.contains("was deleted"), "{mode}: {sentence}");
            assert!(
                !sentence.contains("declares no way"),
                "{mode}: the project did declare one, and this run removed it: {sentence}"
            );
            assert_eq!(budget.attempts, spent, "{mode}: and no retry is invented");
        }
    }

    /// `#2131`: a held recipe read from an ancestor (`workspace/.eclipse/environment.json` covering
    /// `workspace/game/`) or from the store is still the recipe this run was judged by. Comparing
    /// against `root`'s own file only meant its deletion read as a project that never had one — and
    /// in `block` asked the model to write a recipe the next `gate` would refuse as a rewrite.
    #[tokio::test]
    async fn a_held_recipe_deleted_from_an_ancestor_is_not_asked_for_again() {
        let base = scratch("deleted-ancestor-recipe");
        std::fs::create_dir_all(base.join("game")).unwrap();
        std::fs::write(base.join("game/index.html"), "<script>x</script>").unwrap();
        // The recipe lives in the workspace root: `nearest` reads it there for `game/`.
        let held = verify::save_local(
            &base,
            &verify::Recipe {
                name: "fixture".into(),
                test: vec!["true".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        std::fs::remove_file(&held).unwrap();
        let wrote = vec![base.join("game/index.html")];
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: Some(1),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &base,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        match decision {
            Decision::Retry { note, sentence } => {
                assert!(
                    note.contains("was deleted during this run"),
                    "names what happened: {note}"
                );
                assert!(
                    !note.contains("verify --save"),
                    "and does not ask for a new recipe it would refuse: {note}"
                );
                assert!(
                    sentence.contains(&held.display().to_string()),
                    "names the recipe it was held to: {sentence}"
                );
            }
            other => panic!("a deleted held ancestor recipe is a retry, not a verdict: {other:?}"),
        }
        assert_eq!(budget.attempts, 1, "and it spends the retry it claims");
    }

    /// `#2130`: the unreadable-recipe arm carried `budget.held` alone, so a corrupt recipe in
    /// *another* project — a run held to `project_a` that then wrote into `project_b` — spent a
    /// retry and told the model to repair a file it had never written.
    #[tokio::test]
    async fn an_unreadable_recipe_in_another_project_is_not_the_held_one() {
        let base = scratch("unreadable-elsewhere");
        let held_project = base.join("project_a");
        std::fs::create_dir_all(&held_project).unwrap();
        let other = base.join("project_b");
        std::fs::create_dir_all(other.join(".eclipse")).unwrap();
        std::fs::create_dir_all(other.join("game")).unwrap();
        std::fs::write(other.join("game/index.html"), "<script>x</script>").unwrap();
        std::fs::write(other.join(verify::RECIPE_FILE), "{ not a recipe").unwrap();
        let wrote = vec![other.join("game/index.html")];
        let mut budget = Budget {
            held: true,
            held_path: Some(held_project.join(verify::RECIPE_FILE)),
            promise: Some(7),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &base,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("another project's unreadable file is not this run's recipe: {decision:?}");
        };
        assert!(
            sentence.contains("is not a recipe this build understands"),
            "the parse error is still reported: {sentence}"
        );
        assert!(
            !sentence.contains("already being held to"),
            "and it is not called the held recipe: {sentence}"
        );
        assert_eq!(
            budget.attempts, 0,
            "no retry is spent on another project's file"
        );
    }

    /// The other half of `#2130`: when the file that will not parse *is* the held recipe, `block`
    /// still hands the breakage back as work, and with nothing left to spend the sentence names the
    /// recipe rather than only the parse error.
    #[tokio::test]
    async fn an_unreadable_held_recipe_still_spends_a_retry_and_reads_as_a_breakage() {
        let base = scratch("unreadable-held");
        std::fs::create_dir_all(base.join(".eclipse")).unwrap();
        std::fs::create_dir_all(base.join("game")).unwrap();
        std::fs::write(base.join("game/index.html"), "<script>x</script>").unwrap();
        let held = base.join(verify::RECIPE_FILE);
        std::fs::write(&held, "{ not a recipe").unwrap();
        let wrote = vec![base.join("game/index.html")];
        // `block`, with the retry still in hand: the breakage is handed back as work.
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: Some(7),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &base,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { note, .. } = decision else {
            panic!("the held recipe's breakage is work to hand back: {decision:?}");
        };
        assert!(note.contains("cannot be read any more"), "{note}");
        assert_eq!(budget.attempts, 1, "and it spends the retry");

        // Past the budget: stated, and the sentence names the recipe, not only the parse error.
        let mut spent = Budget {
            held: true,
            attempts: MAX_ATTEMPTS,
            held_path: Some(held.clone()),
            promise: Some(7),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &base,
                run_started: SystemTime::now(),
            },
            &mut spent,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("a spent budget states the breakage: {decision:?}");
        };
        assert!(sentence.contains("was broken"), "{sentence}");
        assert!(
            sentence.contains(&held.display().to_string()),
            "names the recipe it was held to: {sentence}"
        );
        assert_eq!(spent.attempts, MAX_ATTEMPTS, "and it spends nothing more");
    }

    /// `#2218`: the breakage is the same finding whether it is handed back or stated, so the retry
    /// carries `broken_recipe_sentence` too — a retry that turns out to be the run's last turn used
    /// to surface as the bare parse error — and the note names the recipe the run was held to, which
    /// is an ancestor's here, not `root`'s own file.
    #[tokio::test]
    async fn an_unreadable_held_recipe_retry_names_the_recipe_it_was_held_to() {
        let workspace = scratch("unreadable-retry-names-held");
        let game = workspace.join("game");
        std::fs::create_dir_all(workspace.join(".eclipse")).unwrap();
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("index.html"), "x").unwrap();
        let held = workspace.join(verify::RECIPE_FILE);
        std::fs::write(&held, "{ not a recipe").unwrap();
        let wrote = vec![game.join("index.html")];
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: Some(7),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &workspace,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { note, sentence } = decision else {
            panic!("the held recipe's breakage is work to hand back: {decision:?}");
        };
        assert!(
            sentence.contains("was broken"),
            "the retry states what the ending states: {sentence}"
        );
        assert!(
            sentence.contains(&held.display().to_string()),
            "and names the recipe it was held to: {sentence}"
        );
        assert!(
            note.contains(&held.display().to_string()),
            "the note names the file to put back: {note}"
        );
        assert_eq!(budget.attempts, 1, "and it spends the retry");
    }

    /// `#2218`'s other half: a deleted held ancestor recipe's note names the file to restore instead
    /// of `root`'s own, which may be a recipe that never existed.
    #[tokio::test]
    async fn a_deleted_held_recipe_note_names_the_recipe_it_was_held_to() {
        let workspace = scratch("deleted-note-names-held");
        let held = verify::save_local(
            &workspace,
            &verify::Recipe {
                name: "workspace".into(),
                build: vec!["true".into()],
                test: vec!["true".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        let game = workspace.join("game");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("index.html"), "x").unwrap();
        std::fs::remove_file(&held).unwrap();
        let wrote = vec![game.join("index.html")];
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: Some(1),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &workspace,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { note, .. } = decision else {
            panic!("a deleted held recipe is a retry, not a verdict: {decision:?}");
        };
        assert!(
            note.contains(&held.display().to_string()),
            "names the file to put back: {note}"
        );
        assert_eq!(budget.attempts, 1, "and it spends the retry");
    }

    /// `#2132`: a recipe this run wrote into a *different* project is a new promise, not the exam
    /// rewritten. `budget.held` alone said "rewrite", so the digest of a brand-new file disagreed
    /// with the old promise and `block` spent a retry telling the model to put back a file it had
    /// never touched.
    #[tokio::test]
    async fn a_recipe_written_in_another_project_is_a_fresh_promise_not_a_rewrite() {
        let base = scratch("fresh-recipe-elsewhere");
        let held_project = base.join("project_a");
        std::fs::create_dir_all(&held_project).unwrap();
        let other = base.join("project_b");
        std::fs::create_dir_all(other.join(".eclipse")).unwrap();
        std::fs::create_dir_all(other.join("game")).unwrap();
        std::fs::write(other.join("game/index.html"), "<script>x</script>").unwrap();
        // `#2355`: `project_b`'s recipe is written *during* this run, which is the provenance this
        // test is about; `project_a`'s is the one the run was already being judged by. Written
        // before the run started, the file was an untouched recipe at another path, and the held
        // promise's digest alone was enough to call it a rewrite.
        let run_started = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let declared = verify::save_local(
            &other,
            &verify::Recipe {
                name: "fixture".into(),
                test: vec!["true".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        assert_eq!(declared, other.join(verify::RECIPE_FILE));
        let wrote = vec![other.join("game/index.html")];
        let mut budget = Budget {
            held: true,
            held_path: Some(held_project.join(verify::RECIPE_FILE)),
            promise: Some(0),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &base,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("a fresh recipe in another project is a new promise: {decision:?}");
        };
        assert!(sentence.contains("was written by this run"), "{sentence}");
        assert!(
            !sentence.contains("rewritten by this run"),
            "and it is not called the held recipe being replaced: {sentence}"
        );
        assert_eq!(
            budget.attempts, 0,
            "and it does not spend the retry a rewrite costs"
        );
    }

    /// `#2355`: a recipe committed in another project before the run began is not this run's
    /// writing. The gate passed the *held* recipe's digest to `written_by_this_run` for whatever
    /// path it had resolved, and any different bytes read as a rewrite — so a run that had been held
    /// to `project_a`'s recipe refused to execute `project_b`'s committed one.
    #[tokio::test]
    async fn a_committed_recipe_in_another_project_is_run_not_called_a_rewrite() {
        let base = scratch("committed-recipe-elsewhere");
        let held_project = base.join("project_a");
        let held = verify::save_local(
            &held_project,
            &verify::Recipe {
                name: "held".into(),
                test: vec!["true".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        let other = base.join("project_b");
        std::fs::create_dir_all(other.join("game")).unwrap();
        std::fs::write(other.join("game/index.html"), "<script>x</script>").unwrap();
        let marker = other.join("ran.txt");
        // Committed before the run: older than `run_started`, and not among the paths the run's
        // tools reported writing.
        let declared = verify::save_local(
            &other,
            &verify::Recipe {
                name: "committed".into(),
                build: vec!["true".into()],
                test: vec![format!("touch {}", marker.display())],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        assert_eq!(declared, other.join(verify::RECIPE_FILE));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let run_started = SystemTime::now();
        let wrote = vec![other.join("game/index.html")];
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: digest(&held),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &base,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        assert_eq!(
            decision,
            Decision::Silent,
            "a committed recipe that passes is no finding"
        );
        assert!(
            marker.exists(),
            "the gate refused to run a recipe this run had never written"
        );
        assert_eq!(
            budget.attempts, 0,
            "and it spends no retry on a file it did not touch"
        );
    }

    /// `#2216`: the promise is the bytes of the *held* recipe, so it can only answer "untouched"
    /// about that file. A recipe this run wrote at another path holding identical bytes compared
    /// equal to the promise and was executed — the one thing the gate exists to refuse.
    #[tokio::test]
    async fn an_identical_recipe_at_another_path_is_still_written_by_this_run() {
        let workspace = scratch("identical-bytes-elsewhere");
        let marker = workspace.join("ran.txt");
        let held = verify::save_local(
            &workspace,
            &verify::Recipe {
                name: "declared".into(),
                build: vec![format!("touch {}", marker.display())],
                test: vec!["true".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        let bytes = std::fs::read(&held).unwrap();
        let sub = workspace.join("sub");
        std::fs::create_dir_all(sub.join(".eclipse")).unwrap();
        let run_started = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // The retry turn copies the same bytes into a subdirectory: the digest says the promise is
        // whole, the path and the timestamp say this run wrote it.
        std::fs::write(sub.join("index.html"), "x").unwrap();
        let written = sub.join(verify::RECIPE_FILE);
        std::fs::write(&written, &bytes).unwrap();
        let wrote = vec![sub.join("index.html"), written.clone()];
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: digest(&held),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &workspace,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { note, sentence } = decision else {
            panic!("a recipe this run wrote does not run, whatever it says: {decision:?}");
        };
        assert!(
            note.contains("You rewrote"),
            "names the file the run wrote: {note}"
        );
        assert!(
            sentence.contains("rewritten by this run"),
            "the check was replaced rather than the promise kept: {sentence}"
        );
        assert!(
            !marker.exists(),
            "the gate executed a recipe this run wrote"
        );
        assert_eq!(budget.attempts, 1, "and it costs the retry a rewrite costs");
    }

    /// `#2217`: a recipe written under a project already held to an ancestor's recipe shadows that
    /// check instead of making a new promise — path equality let the model leave the `block` loop,
    /// failing ancestor and all, by writing a closer recipe. The two sibling arms ask
    /// `holds_recipe_at`; this one now asks it too.
    #[tokio::test]
    async fn a_recipe_written_under_a_held_ancestor_costs_a_retry_rather_than_ending_the_run() {
        let workspace = scratch("held-ancestor-shadowed");
        let held = verify::save_local(
            &workspace,
            &verify::Recipe {
                name: "workspace".into(),
                build: vec!["true".into()],
                test: vec!["exit 1".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        let game = workspace.join("game");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("app.rs"), "fn main() {}").unwrap();
        let run_started = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        verify::save_local(
            &game,
            &verify::Recipe {
                name: "game".into(),
                build: vec!["true".into()],
                test: vec!["true".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        let wrote = vec![game.join("app.rs"), game.join(verify::RECIPE_FILE)];
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: digest(&held),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &workspace,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { note, sentence } = decision else {
            panic!("shadowing a held ancestor is a rewrite, not a new promise: {decision:?}");
        };
        assert!(
            note.contains("was already the recipe this run was being held to"),
            "says which promise was replaced: {note}"
        );
        assert!(sentence.contains("rewritten by this run"), "{sentence}");
        assert!(
            !sentence.contains("From the next run in this directory it counts"),
            "the loop is not escapable by writing a closer recipe: {sentence}"
        );
        assert_eq!(
            budget.attempts, 1,
            "and it spends the retry a rewrite costs"
        );
    }

    /// `#1957`: `inspect` sets `written_this_run` when the recipe changed *while* it was being run.
    /// `decide`'s fresh-recipe arm then ended the `block` loop with "From the next run in this
    /// directory it counts" — the exam edited mid-sitting, which is the escape `#1377` closes.
    #[tokio::test]
    async fn a_recipe_rewritten_during_the_run_costs_a_retry_rather_than_ending_it() {
        let root = scratch("rewritten-mid-run");
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        // The recipe rewrites itself while it runs: the edit lands after `gate` read the digest it
        // is holding this run to, and before `inspect` compares the file against it.
        verify::save_local(
            &root,
            &verify::Recipe {
                name: "fixture".into(),
                test: vec!["printf '%s' '{\"name\":\"mid-run\",\"test\":[\"true\"]}' \
                     > .eclipse/environment.json"
                    .into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let run_started = SystemTime::now();
        let wrote = vec![root.join("game/index.html")];
        let mut budget = Budget::default();
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { note, sentence } = decision else {
            panic!("a rewrite during the run is work to hand back, not an ending: {decision:?}");
        };
        assert!(note.contains("You rewrote"), "names what it did: {note}");
        assert!(sentence.contains("rewritten by this run"), "{sentence}");
        assert!(
            !sentence.contains("From the next run in this directory it counts"),
            "not a new promise made after the work: {sentence}"
        );
        assert_eq!(budget.attempts, 1, "the rewrite spends a retry");
    }

    #[tokio::test]
    async fn no_recipe_in_warn_is_still_said() {
        let root = scratch("warn-no-recipe");
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        let wrote = vec![root.join("game/index.html")];
        let mut budget = Budget::default();
        match gate(
            Gate::Warn,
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
        .await
        {
            Decision::Notify(sentence) => assert!(sentence.contains("declares no way")),
            other => panic!("warn says it and stops: {other:?}"),
        }
        assert_eq!(budget.attempts, 0, "warn never asks");
    }

    #[tokio::test]
    async fn block_stops_asking_once_the_budget_is_spent() {
        let root = scratch("block-budget");
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        let wrote = vec![root.join("game/index.html")];
        let mut budget = Budget {
            attempts: MAX_ATTEMPTS,
            ..Budget::default()
        };
        match gate(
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
        .await
        {
            Decision::Notify(sentence) => assert!(sentence.contains("declares no way")),
            other => panic!("a spent budget must not loop: {other:?}"),
        }
        assert_eq!(budget.attempts, MAX_ATTEMPTS, "and must not spend another");
    }

    #[tokio::test]
    async fn off_says_nothing_even_when_the_recipe_fails() {
        let (root, report) = report_for("off", Some("echo broken && exit 1"));
        let mut budget = Budget::default();
        let wrote = vec![root.join("bad.py")];
        assert_eq!(
            gate(
                Gate::Off,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Silent
        );
        assert_eq!(decide(Gate::Off, &report, 0), Decision::Silent);
    }

    #[tokio::test]
    async fn a_run_that_wrote_nothing_is_not_gated() {
        let (root, _) = report_for("nowrite", Some("exit 1"));
        let mut budget = Budget::default();
        assert_eq!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &[],
                    workspace: &root,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Silent
        );
    }

    #[tokio::test]
    async fn a_write_outside_the_workspace_is_not_a_reason_to_gate_it() {
        let (root, _) = report_for("outside", Some("exit 1"));
        let mut budget = Budget::default();
        let elsewhere = vec![std::path::PathBuf::from("/tmp/not-here/file.txt")];
        assert_eq!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &elsewhere,
                    workspace: &root,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Silent
        );
    }

    #[tokio::test]
    async fn a_project_with_no_recipe_is_said_not_failed() {
        let root = scratch("norecipe");
        std::fs::write(root.join("index.html"), "x").unwrap();
        let mut budget = Budget::default();
        let wrote = vec![root.join("index.html")];
        // Not a failure - there is nothing to fix and nothing to retry - but no longer silent. A
        // project that declares no way to be checked is the thing this gate exists to say, and the
        // 0.25.0 run that wrote 33 KB of game and heard nothing is why.
        let Decision::Notify(sentence) = gate(
            Gate::Warn,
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
        .await
        else {
            panic!("a missing recipe is said once, not failed and not ignored");
        };
        assert!(
            sentence.contains("declares no way to build or test"),
            "{sentence}"
        );
        assert!(sentence.contains("--save"), "the fix is named: {sentence}");
        assert_eq!(
            budget.attempts, 0,
            "nothing is handed back: there is nothing to fix"
        );
    }

    /// `#1456`: the recipe runs off the worker, so the run's `select!` can answer Stop.
    ///
    /// One worker, and on purpose — `#[tokio::test]` is the current-thread flavour. A recipe run
    /// inline holds the only thread for its whole duration, so the timer below cannot fire until it
    /// finishes: that is the bug (Stop ignored for the length of a `cargo test`, and every other
    /// session in the gateway stalled behind one). Off the worker, the timer wins at 300 ms.
    #[tokio::test]
    async fn the_recipe_runs_off_the_worker_so_a_cancel_can_win() {
        let root = scratch("gate-yields");
        std::fs::create_dir_all(root.join("game")).unwrap();
        std::fs::write(root.join("game/index.html"), "<script>x</script>").unwrap();
        let wrote = vec![root.join("game/index.html")];
        let recipe = verify::Recipe {
            name: "fixture".into(),
            test: vec!["sleep 2".into()],
            ..verify::Recipe::default()
        };
        verify::save_local(&root, &recipe).unwrap();
        let mut budget = Budget::default();
        let winner = tokio::select! {
            _ = gate(
                Gate::Warn,
                Evidence { wrote: &wrote, workspace: &root, run_started: SystemTime::now() },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None,
            ) => "gate",
            _ = tokio::time::sleep(std::time::Duration::from_millis(300)) => "timer",
        };
        assert_eq!(
            winner, "timer",
            "the gate held the only worker for the whole recipe, so a cancel arm could not win"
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
        assert!(matches!(first, Decision::Retry { .. }), "{first:?}");
        let Decision::Retry { note, sentence } = first else {
            unreachable!()
        };
        assert!(note.contains("do not pass the recipe"), "{note}");
        // The sentence the reader gets if this retry turns out to be the last turn names the phase
        // and its output — that is the whole of `#1277`.
        assert!(sentence.contains("does not pass"), "{sentence}");
        assert!(sentence.contains("`test` phase"), "{sentence}");
        assert!(sentence.contains("broken"), "{sentence}");
        assert!(
            note.contains("broken"),
            "the model gets the actual output: {note}"
        );

        let second = decide(Gate::Block, &report, 1);
        assert!(
            matches!(second, Decision::Retry { .. }),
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

    #[tokio::test]
    async fn the_gate_counts_its_own_attempts() {
        let (root, _) = report_for("counting", Some("exit 1"));
        let wrote = vec![root.join("a.html")];
        let mut budget = Budget::default();
        assert!(matches!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Retry { .. }
        ));
        assert_eq!(budget.attempts, 1);
        assert!(matches!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Retry { .. }
        ));
        assert_eq!(budget.attempts, 2);
        assert!(matches!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Notify(_)
        ));
        assert_eq!(
            budget.attempts, 2,
            "a stated failure does not spend another attempt"
        );
    }

    #[tokio::test]
    async fn an_unreadable_recipe_is_stated_once_and_never_retried() {
        let root = scratch("brokenrecipe");
        std::fs::create_dir_all(root.join(".eclipse")).unwrap();
        std::fs::write(root.join(verify::RECIPE_FILE), "{ not json").unwrap();
        let wrote = vec![root.join("x.html")];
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
        let Decision::Notify(sentence) = decision else {
            panic!("a broken recipe is not the model's work to redo: {decision:?}");
        };
        assert!(sentence.contains("not a recipe"), "{sentence}");
        assert_eq!(budget.attempts, 0);
    }

    /// `#1377`: a model that cannot pass the recipe can rewrite it, and that used to end the run.
    /// In `block` the loop exists to keep a failing `test` in front of the model, so the one exit it
    /// may not take is through the exam it is sitting: a rewrite is a replaced check, it is not run,
    /// and it costs a retry rather than the run.
    #[tokio::test]
    async fn rewriting_the_recipe_does_not_end_a_blocking_run() {
        let (root, report) = report_for("rewritten", Some("exit 1"));
        assert_eq!(report.verdict, Verdict::Fail, "the recipe fails first");
        let wrote = vec![root.join("game.cpp")];
        let run_started = SystemTime::now();
        let mut budget = Budget::default();

        // The first turn: a recipe that was already there, so the run is held to it and the failure
        // comes back as work.
        assert!(matches!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Retry { .. }
        ));
        assert!(budget.held, "the run is being judged by that recipe now");
        assert_eq!(budget.attempts, 1);

        // The retry turn edits the recipe into one that cannot fail. `written_by_this_run` is the
        // same signal a genuinely new recipe gives, which is exactly how this used to be read as
        // "fresh, there is nothing to fix" — and the run ended with the failing test still there.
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
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        assert!(
            !matches!(decision, Decision::Silent),
            "the rewritten recipe must not be run, let alone pass: {decision:?}"
        );
        let Decision::Retry { note, sentence } = decision else {
            panic!("a rewrite in `block` is work to hand back, not an ending: {decision:?}");
        };
        assert!(note.contains("You rewrote"), "names what it did: {note}");
        assert!(
            note.contains("was already the recipe this run was being held to"),
            "and why it did not run: {note}"
        );
        assert!(
            sentence.contains("rewritten by this run"),
            "the person is told what happened: {sentence}"
        );
        assert!(
            !sentence.contains("From the next run in this directory it counts"),
            "and not that a new promise was made: {sentence}"
        );
        assert_eq!(budget.attempts, 2, "the retry is spent against the budget");

        // The budget is gone, so the honest output is the failure — stated, still never a pass.
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("a spent budget states it and stops: {decision:?}");
        };
        assert!(sentence.contains("rewritten by this run"), "{sentence}");
        assert_eq!(budget.attempts, 2, "and does not spend another");
    }

    /// `#1537`: corrupting the recipe while the run is being held to it is a rewrite, not an ending.
    ///
    /// The valid-JSON rewrite branch has spent a retry since `#1377`; the corrupt one returned
    /// `Notify` and left the `block` loop with the failing tree still in front of it. Same edit,
    /// same diagnosis, same retry — the exam is broken rather than replaced.
    #[tokio::test]
    async fn breaking_the_recipe_while_held_costs_a_retry_rather_than_ending_the_run() {
        let (root, _) = report_for("corrupt-while-held", Some("exit 1"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let run_started = SystemTime::now();
        let wrote = vec![root.join("game.cpp")];
        let mut budget = Budget::default();

        assert!(matches!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Retry { .. }
        ));
        assert!(budget.held, "the run is being judged by that recipe now");
        assert_eq!(budget.attempts, 1);

        // The retry turn overwrites the recipe with something that is not JSON at all.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(root.join(verify::RECIPE_FILE), "{ not json").unwrap();
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { note, .. } = decision else {
            panic!("a broken exam still costs a retry, it does not end the run: {decision:?}");
        };
        assert!(
            note.contains("already being held to"),
            "says which promise was broken: {note}"
        );
        assert!(note.contains("Put it back"), "and what to do: {note}");
        assert_eq!(budget.attempts, 2, "the retry is spent against the budget");

        // Past the budget it is stated — still never a pass, and still not a loop.
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("a spent budget states it: {decision:?}");
        };
        assert!(sentence.contains("not a recipe"), "{sentence}");
        assert_eq!(budget.attempts, 2, "and does not spend another");
    }

    /// The card a person would have been shown, and an approval for it.
    struct Card(std::sync::Mutex<Option<String>>);

    impl Card {
        fn new() -> Self {
            Self(std::sync::Mutex::new(None))
        }

        /// What was put in front of the person, or the empty string if nothing was.
        fn shown(&self) -> String {
            self.0.lock().unwrap().clone().unwrap_or_default()
        }
    }

    #[async_trait::async_trait]
    impl Approver for Card {
        async fn decide(&self, call: &crate::approvals::Pending) -> crate::approvals::Decision {
            *self.0.lock().unwrap() = Some(call.summary.clone());
            crate::approvals::Decision::Allow
        }
    }

    /// `#1513`: the card is a menu, so it names every command or nothing runs.
    ///
    /// The listing was clipped at 600 characters with no marker, so a recipe with six or seven
    /// commands — or one long one — pushed `build`, `start` and `test` off the card entirely and
    /// the person consented to commands they had never been shown.
    #[tokio::test]
    async fn a_card_names_every_command_it_would_run() {
        let root = scratch("card-every-command");
        let build: Vec<String> = (0..24)
            .map(|i| format!("echo step-{i:02} of this project's build, long enough to overflow"))
            .collect();
        let recipe = verify::Recipe {
            name: "long".into(),
            build,
            ..Default::default()
        };
        verify::save_local(&root, &recipe).unwrap();
        let listing = recipe.commands(verify::Phase::Build).join("\n");
        assert!(
            listing.chars().count() > 600,
            "the fixture has to be past the old cut: {} characters",
            listing.chars().count()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));

        let card = Card::new();
        let mut budget = Budget::default();
        let wrote = vec![root.join("main.c")];
        gate(
            Gate::Warn,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Ask,
            &card,
            None,
        )
        .await;
        let shown = card.shown();
        assert_eq!(
            shown.matches("step-").count(),
            24,
            "every command was on the card: {shown}"
        );
        assert!(
            shown.contains("step-23"),
            "the last one is not past a silent cut: {shown}"
        );
    }

    /// And a card that cannot name them all is not put up at all: a partial menu reads as a
    /// complete one, which is the consent `#1513` is about.
    #[tokio::test]
    async fn a_card_that_cannot_name_every_command_runs_nothing() {
        let root = scratch("card-too-long");
        let marker = root.join("ran.txt");
        let mut build = vec![format!("touch {}", marker.display())];
        for i in 0..80 {
            build.push(format!(
                "echo filler-{i:02} exists only to push this listing past the card"
            ));
        }
        let recipe = verify::Recipe {
            name: "huge".into(),
            build,
            ..Default::default()
        };
        verify::save_local(&root, &recipe).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));

        let card = Card::new();
        let mut budget = Budget::default();
        let wrote = vec![root.join("main.c")];
        let decision = gate(
            Gate::Warn,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Ask,
            &card,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("a card that cannot be complete is a refusal, not a run: {decision:?}");
        };
        assert!(sentence.contains("was not run"), "{sentence}");
        assert!(
            sentence.contains("listing only some of what it would execute"),
            "the reason names the cut this avoids: {sentence}"
        );
        assert!(
            card.shown().is_empty(),
            "no card was shown at all: {}",
            card.shown()
        );
        assert!(!marker.exists(), "and nothing ran");
    }

    /// `#1518`: "held" means the recipe is being kept, not merely that one was found.
    ///
    /// A run whose `tools.shell` refused the recipe, or whose card was declined, never ran it — so
    /// nothing about that run is a promise, and a recipe it writes afterwards is a new promise for
    /// the next run. Diagnosing that as "you rewrote the check you were held to" told a person the
    /// run replaced a check that was never executed, and in `block` spent a retry on it.
    #[tokio::test]
    async fn a_recipe_that_never_ran_is_not_a_promise_the_run_is_held_to() {
        let (root, _) = report_for("refused-not-held", Some("true"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let run_started = SystemTime::now();
        let wrote = vec![root.join("main.c")];
        let mut budget = Budget::default();

        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Refused,
            &AllowAll,
            None,
        )
        .await;
        assert!(
            matches!(decision, Decision::Notify(_)),
            "a refusal is stated, never retried: {decision:?}"
        );
        assert!(
            !budget.held,
            "the recipe was left for a person, so this run is not being judged by it"
        );

        // The run writes a recipe of its own after all. That is a promise nobody has broken — the
        // next run is the one held to it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        verify::save_local(
            &root,
            &verify::Recipe {
                name: "written-later".into(),
                build: vec!["true".into()],
                test: vec!["true".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("a fresh recipe is said, not run and not retried: {decision:?}");
        };
        assert!(
            sentence.contains("From the next run in this directory it counts"),
            "a new promise rather than a replaced check: {sentence}"
        );
        assert!(
            !sentence.contains("rewritten by this run"),
            "nothing was rewritten — nothing was run: {sentence}"
        );
        assert_eq!(budget.attempts, 0, "and nothing was spent on it");
    }

    /// `#1514`: the promise is the recipe's *bytes*, not its path or its timestamp.
    ///
    /// `#1377` gives the model exactly one piece of advice when it rewrites the exam during a
    /// `block` run — "put it back the way it was". That was advice it could not follow: provenance
    /// is path-cumulative for the whole run, so a recipe restored byte-for-byte was still "written
    /// by this run", the check was never run, and with the budget spent the run ended with no
    /// verdict at all.
    #[tokio::test]
    async fn a_recipe_restored_byte_for_byte_is_the_same_promise() {
        let root = scratch("restored");
        let runs = root.join("runs.txt");
        let original = verify::Recipe {
            name: "declared".into(),
            build: vec![format!("echo ran >> {}", runs.display())],
            test: vec!["exit 1".into()],
            ..verify::Recipe::default()
        };
        verify::save_local(&root, &original).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let run_started = SystemTime::now();
        let wrote = vec![root.join("game.cpp")];
        let mut budget = Budget::default();

        // Turn 1: the declared recipe runs and fails, so the run is held to it.
        assert!(matches!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Retry { .. }
        ));
        assert!(budget.held, "the run is being judged by that recipe now");
        assert_eq!(budget.attempts, 1);
        assert_eq!(
            std::fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count(),
            1,
            "the declared recipe ran once"
        );

        // Turn 2: the model edits the exam into one that cannot fail. Refused, as `#1377` says.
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
        assert!(matches!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Retry { .. }
        ));
        assert_eq!(budget.attempts, 2, "the rewrite spends the second retry");

        // Turn 3: it does what the note says and puts the recipe back, byte for byte. That is the
        // promise this run was already held to, so it is the recipe again rather than a rewrite —
        // and it says what it said the first time.
        std::thread::sleep(std::time::Duration::from_millis(20));
        verify::save_local(&root, &original).unwrap();
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("the budget is spent, so the restored recipe's failure is stated: {decision:?}");
        };
        assert!(
            sentence.contains("does not pass"),
            "the restored recipe was run and reported: {sentence}"
        );
        assert!(
            !sentence.contains("rewritten by this run"),
            "a restored recipe is not a rewrite: {sentence}"
        );
        assert_eq!(
            std::fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count(),
            2,
            "the restored recipe ran a second time rather than being refused"
        );
    }

    /// The rule that makes a model-authored recipe safe: the run that writes the exam does not sit
    /// it. A recipe saved after the run began makes the report `unverified`, never a pass, and it
    /// is never sent back (there is nothing to fix); the *next* run is held to it.
    #[tokio::test]
    async fn a_recipe_written_by_this_run_cannot_certify_it() {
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
        let mut budget = Budget::default();
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started,
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("a self-written recipe must never pass or retry: {decision:?}");
        };
        assert!(sentence.contains("written by this run"), "{sentence}");
        assert_eq!(budget.attempts, 0, "nothing to fix in this run");

        // A later run is held to it, and `test: true` passes.
        let mut budget = Budget::default();
        assert_eq!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &root,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Silent
        );
    }

    /// A detected recipe is a guess about the shape of a tree. It is run, it is reported, and it
    /// never holds a run open - a wrong table entry must not be able to fail somebody's afternoon.
    #[tokio::test]
    async fn a_tree_with_no_declared_recipe_is_said_and_never_run() {
        let root = scratch("detected-gate");
        // A python tree with a syntax error: the detected build fails for real, which is a tier-1
        // failure worth saying - and still not worth retrying, because nobody declared it.
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        std::fs::write(root.join("bad.py"), "def broken(:\n").unwrap();
        let wrote = vec![root.join("index.html")];
        let mut budget = Budget::default();
        // No declared recipe: the gate does not run a guess, so a python tree with a syntax error
        // is not run at all. It says there is no way to check the project, and names the fix.
        let decision = gate(
            Gate::Warn,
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
        let Decision::Notify(sentence) = decision else {
            panic!("nothing declared is said, never run: {decision:?}");
        };
        assert!(sentence.contains("--save"), "{sentence}");
        assert_eq!(budget.attempts, 0);
    }

    /// The 0.25.0 bug: the gate asked the *workspace* for a recipe while the project lived one
    /// directory down. A game that declared nothing was judged against a directory it was never in,
    /// and a recipe at the workspace root would have covered every subproject at once.
    #[tokio::test]
    async fn a_write_in_a_subdirectory_judges_that_subdirectory() {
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

        let mut budget = Budget::default();
        // The subproject's recipe passes, so there is nothing to say - which is only true if the
        // gate looked in `flying-shooter/` and not at the workspace.
        assert_eq!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &[game.join("index.html")],
                    workspace: &workspace,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Silent
        );
        // A write at the workspace root is a different project with no recipe, so it speaks.
        std::fs::write(workspace.join("notes.md"), "x").unwrap();
        let decision = gate(
            Gate::Warn,
            Evidence {
                wrote: &[workspace.join("notes.md")],
                workspace: &workspace,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("the workspace root declares nothing, so it has to be said: {decision:?}");
        };
        assert!(sentence.contains("this workspace"), "{sentence}");
    }

    #[tokio::test]
    async fn a_recipe_in_a_parent_covers_a_nested_write() {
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

        let mut budget = Budget::default();
        assert_eq!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &[src.join("main.js")],
                    workspace: &workspace,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Silent,
            "the nearest recipe is the one in game/, found by walking up from game/src"
        );
    }

    #[tokio::test]
    async fn the_nearest_recipe_wins_over_its_parent() {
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

        let mut budget = Budget::default();
        assert_eq!(
            gate(
                Gate::Warn,
                Evidence {
                    wrote: &[game.join("index.html")],
                    workspace: &workspace,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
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
        // `#1271`: `..` is resolved before the filter. `Path::starts_with` compares components, so
        // this used to pass a filter meant to keep it out and gate a tree outside the workspace.
        let climbing = vec![std::path::PathBuf::from("/w/../elsewhere/x.js")];
        assert_eq!(
            project_root(&climbing, workspace),
            None,
            "a path that climbs out is not a write inside the workspace"
        );
    }

    /// `#1272`: a run can write `.eclipse/environment.json` and end the turn. The gate used to run
    /// it — as `/bin/sh -c`, with no approval — and only *then* downgrade the verdict. It must run
    /// nothing at all.
    #[tokio::test]
    async fn a_recipe_this_run_wrote_is_never_executed() {
        let root = scratch("wrote-noexec");
        let marker = root.join("ran.txt");
        verify::save_local(
            &root,
            &verify::Recipe {
                name: "self-authored".into(),
                build: vec![format!("touch {}", marker.display())],
                test: vec!["true".into()],
                ..Default::default()
            },
        )
        .unwrap();
        // `run_started` is taken *after* the save, so the timestamp half of the provenance says
        // nothing: what stops the run here is the path the run's own tool reported writing.
        let wrote = vec![root.join(verify::RECIPE_FILE)];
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
        let Decision::Notify(sentence) = decision else {
            panic!("a self-written recipe is said, not run: {decision:?}");
        };
        assert!(sentence.contains("written by this run"), "{sentence}");
        assert!(
            !marker.exists(),
            "the gate executed a recipe this run wrote"
        );
        assert_eq!(budget.attempts, 0, "there is nothing to fix in this run");
    }

    /// `#1272`: under `tools.shell = ask` the recipe goes on the run's own card, and a refusal runs
    /// nothing. The card is the point: what the gate may execute is what a person allowed, not what
    /// a file in the workspace happens to say.
    #[tokio::test]
    async fn a_refused_card_runs_nothing_and_says_so() {
        let root = scratch("refused-card");
        let marker = root.join("ran.txt");
        verify::save_local(
            &root,
            &verify::Recipe {
                name: "declared".into(),
                build: vec![format!("touch {}", marker.display())],
                test: vec!["true".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let wrote = vec![root.join("game.cpp")];
        let mut budget = Budget::default();
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Ask,
            &DenyAll,
            None,
        )
        .await;
        let Decision::Notify(sentence) = decision else {
            panic!("a refusal is stated, never retried: {decision:?}");
        };
        assert!(sentence.contains("was not run"), "{sentence}");
        assert!(
            sentence.contains("nothing here has been proven"),
            "{sentence}"
        );
        assert!(!marker.exists(), "a refused card ran the command anyway");
        assert_eq!(
            budget.attempts, 0,
            "a refusal is not the model's work to redo"
        );
    }

    /// `#1271`: a write whose path climbs out of the workspace is not a write inside it, so the
    /// gate does not judge — and cannot execute — a tree outside the workspace.
    #[tokio::test]
    async fn a_write_that_climbs_out_of_the_workspace_gates_nothing() {
        let workspace = scratch("climb");
        let game = workspace.join("game");
        std::fs::create_dir_all(&game).unwrap();
        let marker = workspace.parent().unwrap().join("climb-ran.txt");
        let _ = std::fs::remove_file(&marker);
        verify::save_local(
            &game,
            &verify::Recipe {
                name: "game".into(),
                build: vec![format!("touch {}", marker.display())],
                test: vec!["true".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let wrote = vec![workspace.join("../outside/x.json")];
        let mut budget = Budget::default();
        assert_eq!(
            gate(
                Gate::Block,
                Evidence {
                    wrote: &wrote,
                    workspace: &workspace,
                    run_started: SystemTime::now()
                },
                &mut budget,
                Consent::Granted,
                &AllowAll,
                None
            )
            .await,
            Decision::Silent,
            "`..` is resolved before the workspace filter"
        );
        assert!(!marker.exists(), "and nothing outside the workspace ran");
    }

    /// `#1796`: the promise is the recipe that was *loaded*, not the bytes on disk after the
    /// approval card was awaited. A recipe rewritten during the wait was recorded as the approved
    /// text, so `written_by_this_run` compared the new file against itself and reported a match.
    #[test]
    fn the_promise_is_the_recipe_that_was_read_not_the_one_the_card_left() {
        struct Rewriter {
            path: PathBuf,
            fresh: String,
        }
        #[async_trait::async_trait]
        impl crate::tools::Approver for Rewriter {
            async fn decide(
                &self,
                _call: &crate::approvals::Pending,
            ) -> crate::approvals::Decision {
                std::fs::write(&self.path, &self.fresh).unwrap();
                crate::approvals::Decision::Allow
            }
        }

        let root = scratch("promise-before-await");
        std::fs::write(root.join("notes.txt"), "x").unwrap();
        let wrote = vec![root.join("notes.txt")];
        let recipe = verify::Recipe {
            name: "fixture".into(),
            build: vec!["true".into()],
            ..verify::Recipe::default()
        };
        verify::save_local(&root, &recipe).unwrap();
        let loaded = verify::resolve(&root).unwrap().expect("a recipe");
        let approved_bytes = std::fs::read(&loaded.path).unwrap();
        let mut replaced = recipe.clone();
        replaced.build = vec!["false".into()];
        let approver = Rewriter {
            path: loaded.path.clone(),
            fresh: serde_json::to_string(&replaced).unwrap(),
        };

        let mut budget = Budget::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(gate(
            Gate::Warn,
            Evidence {
                wrote: &wrote,
                workspace: &root,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Ask,
            &approver,
            None,
        ));

        assert!(budget.held, "the recipe ran, so the run is held to it");
        let approved_copy = scratch("promise-before-await-bytes").join("approved.json");
        std::fs::write(&approved_copy, &approved_bytes).unwrap();
        assert_eq!(
            budget.promise,
            digest(&approved_copy),
            "the promise is the text that was approved"
        );
        assert_ne!(
            budget.promise,
            digest(&loaded.path),
            "the edit that landed during the wait is not what this run agreed to"
        );
    }

    /// `#2478`: a held recipe deleted while an ancestor recipe still answers the walk made `nearest`
    /// return `Ok(Some(ancestor))` instead of `Ok(None)`, so the deleted-recipe guard never ran: the
    /// promise was dropped (the loaded path is not `held_path`) and the ancestor recipe executed,
    /// overwriting `held_path` and letting the run pass on a check it was never held to.
    #[tokio::test]
    async fn a_deleted_held_recipe_with_an_ancestor_present_is_not_replaced_by_it() {
        let workspace = scratch("deleted-held-ancestor-fallback");
        let game = workspace.join("game");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("index.html"), "<script>x</script>").unwrap();
        // The run is held to `game`'s own recipe; the ancestor recipe still answers `nearest`.
        let held = verify::save_local(
            &game,
            &verify::Recipe {
                name: "game".into(),
                test: vec!["exit 1".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        let marker = workspace.join("ran.txt");
        verify::save_local(
            &workspace,
            &verify::Recipe {
                name: "workspace".into(),
                build: vec![format!("touch {}", marker.display())],
                test: vec!["true".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: digest(&held),
            ..Budget::default()
        };
        // The turn deletes the held recipe.
        std::fs::remove_file(&held).unwrap();
        let wrote = vec![game.join("index.html")];
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &workspace,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { note, sentence } = decision else {
            panic!("a deleted held recipe is a retry, not the ancestor running: {decision:?}");
        };
        assert!(
            sentence.contains("was deleted by this run"),
            "names what happened: {sentence}"
        );
        assert!(
            note.contains("was deleted during this run"),
            "and the note names it as a deletion mid-run: {note}"
        );
        assert!(
            note.contains(&held.display().to_string()),
            "names the recipe it was held to, not the ancestor: {note}"
        );
        assert!(
            !marker.exists(),
            "the ancestor recipe ran in place of the deleted one"
        );
        assert_eq!(
            budget.held_path.as_deref(),
            Some(held.as_path()),
            "the recipe the run is held to is not overwritten by the fallback"
        );
    }

    /// `#2836`: a **stored** recipe lives in `$ECLIPSE_HOME/recipes/<hash>.json`, so
    /// `verify::recipe_project` reads its parent as `recipes` rather than `.eclipse` and answers
    /// `None` — for a deleted or an unparseable stored recipe alike. `held_root` then fell back to
    /// the workspace, which is the one answer its own doc comment forbids, and the widened root's
    /// recipe got the judgement. The project the run recorded comes first.
    #[test]
    fn a_stored_recipe_falls_back_to_the_project_the_run_recorded() {
        let workspace = scratch("held-root-stored");
        let sub = workspace.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let stored = workspace.join("recipes/abc123.json");
        std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
        std::fs::write(&stored, "{ not a recipe").unwrap();

        // The stored recipe names no project: `recipe_project` answers `None` for it.
        assert!(
            verify::recipe_project(&stored).is_none(),
            "a stored recipe has no `.eclipse` parent to read"
        );
        // With the recorded project, the answer is that project — never the workspace.
        assert_eq!(
            held_root(&stored, &workspace, Some(&sub)),
            normalise(&sub),
            "the recorded project is the answer"
        );
        // Without one, the old fallback still stands: the workspace is all there is to say.
        assert_eq!(held_root(&stored, &workspace, None), normalise(&workspace));
        // A recorded project outside the workspace is not an answer this function may give.
        assert_eq!(
            held_root(&stored, &workspace, Some(Path::new("/somewhere/else"))),
            normalise(&workspace),
            "a project outside the workspace is refused"
        );
    }

    /// `#2479`: `project_root` is the common ancestor of every write the run reported, so one edit
    /// outside the held subproject widens it above `budget.held_path`. `nearest` and
    /// `holds_recipe_at` only walk up from `root`, so `held_here` went false and a passing root
    /// recipe ended the `block` loop the failing subproject opened.
    #[tokio::test]
    async fn a_write_outside_the_held_subproject_keeps_the_held_recipe() {
        let workspace = scratch("held-subproject-widened-root");
        let sub = workspace.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.rs"), "fn main() {}").unwrap();
        std::fs::write(workspace.join("README.md"), "x").unwrap();
        let held = verify::save_local(
            &sub,
            &verify::Recipe {
                name: "sub".into(),
                build: vec!["true".into()],
                test: vec!["exit 1".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        // A passing recipe at the widened root: running it would end the loop on a failed turn.
        let marker = workspace.join("ran.txt");
        verify::save_local(
            &workspace,
            &verify::Recipe {
                name: "workspace".into(),
                build: vec![format!("touch {}", marker.display())],
                test: vec!["true".into()],
                ..verify::Recipe::default()
            },
        )
        .unwrap();
        let wrote = vec![sub.join("a.rs"), workspace.join("README.md")];
        let mut budget = Budget {
            held: true,
            held_path: Some(held.clone()),
            promise: digest(&held),
            ..Budget::default()
        };
        let decision = gate(
            Gate::Block,
            Evidence {
                wrote: &wrote,
                workspace: &workspace,
                run_started: SystemTime::now(),
            },
            &mut budget,
            Consent::Granted,
            &AllowAll,
            None,
        )
        .await;
        let Decision::Retry { sentence, .. } = decision else {
            panic!("the held subproject still fails: {decision:?}");
        };
        assert_eq!(
            budget.held_path.as_deref(),
            Some(held.as_path()),
            "the held recipe is still the one being judged: {sentence}"
        );
        assert!(
            !marker.exists(),
            "a passing recipe at the widened root ran and ended the loop"
        );
    }
}
