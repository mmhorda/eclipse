//! `#171`: a flare run — N sibling agents on one task, and the merge of what they said.
//!
//! A **flare** is one child agent: its own session (`origin = "flare:<run>:<n>"`), its own route,
//! a small iteration budget, and by default a registry holding **only the readers**
//! ([`READ_TOOLS`]). A **flare run** is the set of them on one task, plus the merge.
//!
//! When a run explicitly asks for `write: true` (`#171` slice 3), each flare is isolated in its
//! own git worktree and branch ([`crate::worktree::WorktreeRun`]) and receives `write_file` and
//! `patch` rooted at that worktree alongside the readers ([`WRITE_TOOLS`]) — still never `shell`,
//! `execute_code`, `script`, `memory`, `cronjob_manage`, `skill_manage`, plugins or MCP tools.
//! One merge operation at the end lands all disjoint branches back into the base branch, refusing
//! when any two flares touch the same file or a branch conflicts with the base branch.
//!
//! This is not a second runtime. A flare is what a `delegate` child is, times N, plus a scheduler:
//! [`DelegateTool::run_child`] builds both, so the preamble, the hooks, the usage capture and the
//! cancellation are one implementation with two callers.
//!
//! # Why local runs are serial, and why that is correct
//!
//! A local server serves one model at a time — llama-swap swaps by stopping one to start another —
//! so N flares on one local route are N sequential turns. Parallelism buys nothing there; what it
//! buys is **isolation**: each flare reads its own files, and the lead's context never fills with
//! them. Mixed routes are the case where concurrency is real: three cheap local readers plus one
//! cloud thinker run in two slots, not four. So the cap is per *server*, which is why a route can
//! name a `group`: two routes pointed at one box are one slot.
//!
//! # What keeps a fan-out safe
//!
//! By default every flare is read-only, and read-only is a property of its registry, not of a
//! policy: it is narrowed to [`READ_TOOLS`] by [`crate::tools::ToolRegistry::only`], so a
//! `tool_call` bridge cannot reach anything that is not there. Write-capable runs keep that same
//! allowlist, add only worktree-confined `write_file` and `patch`, refuse up front when worktrees
//! cannot be created, and never route approvals to the lead's approver: the run is approved once
//! on the `flares` call itself, never N times from its children.

use crate::cancel::Cancel;
use crate::config::FlaresConfig;
use crate::session::{FlareJobRow, SessionStore};
use crate::tools::{Approver, CallScope, Tool, ToolError, ToolRegistry};
use crate::tools_delegate::{ChildJob, ChildOrigin, DelegateTool};
use crate::worktree::{WorktreeError, WorktreeRun};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The row a flare gets when the run was stopped from another process (`#554`, `#1366`): a
/// dashboard button, `flares cancel` in a second terminal. One spelling, because the state a run
/// ends in is decided from these rows.
const CANCELLED_ELSEWHERE: &str = "cancelled from another process";

/// The row a flare gets when *this* run was stopped: the person pressed Esc (`#171`, `#1539`).
/// Distinct from [`CANCELLED_ELSEWHERE`] because the two have different authors, and a readout
/// that said "another process" about the keystroke in front of it would be a lie.
const CANCELLED_HERE: &str = "the run was cancelled";

/// The tools a flare **does** have (`#548`): the readers, named one at a time.
///
/// This is an allowlist on purpose, and the direction is the fix. A denylist was only correct
/// until the next tool was registered: `cronjob_manage` and `skill_manage` sit in the same registry
/// as the readers, so does every plugin tool and every MCP server's tool, and each of those was
/// handed to a read-only flare by default. Approvals `ask` on them is not the guarantee the tool's
/// own doc claims — under `auto`, `smart` or `--yes` a flare could schedule cron runs and rewrite
/// the skills directory while its description said the capability was not there.
///
/// Nothing here writes, schedules work for later, spends a budget nobody is watching, or edits the
/// user's install: a flare reads what it is pointed at and answers. `delegate` and `flares` are
/// absent for the reason a `delegate` child does not get `delegate` — no nesting — and `memory`
/// because a flare is a worker, not an identity: it has no memory of its own to write to. The
/// `tool_search` bridge is absent as well: it reaches whatever the registry holds, so naming it
/// back would hand a flare the deferred half of the lead's capability.
pub const READ_TOOLS: &[&str] = &[
    "read_file",
    "search_files",
    "fetch",
    "session_search",
    "skill_view",
    "skill_search",
];

/// The tools a write-capable flare holds (`#171` slice 3, `#3240`): [`READ_TOOLS`] plus
/// worktree-confined `write_file`, `patch`, and `diagnostics`. `shell`, `execute_code`, `script`,
/// `memory`, `cronjob_manage`, `skill_manage`, plugin tools, MCP tools and `tool_call` are never
/// in the registry.
pub const WRITE_TOOLS: &[&str] = &[
    "read_file",
    "search_files",
    "fetch",
    "session_search",
    "skill_view",
    "skill_search",
    "write_file",
    "patch",
    "diagnostics",
];

/// Default iteration budget for a `write: true` flare when neither the job nor `[flares]` overrides
/// `max_iterations` (`#3240`): higher than the 6-turn read-only default so a cold child has room
/// to read, patch, and check diagnostics without starving, still bounded by `total_iterations`.
pub const WRITE_FLARE_DEFAULT_ITERATIONS: usize = 10;

/// The most jobs one call may name. A model that wants more has not split the task, it has
/// multiplied it; the CLI's `-n` is where a bigger number is typed deliberately.
pub const MAX_FLARES_PER_RUN: usize = 16;

/// One job as the lead states it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlareJob {
    pub prompt: String,
    pub route: Option<String>,
    /// `#1188`: an outside agent runs this job instead of a child agent on `route`.
    pub worker: Option<String>,
    pub max_iterations: Option<usize>,
    pub system: Option<String>,
    /// `#3240`: optional workspace-relative file/line-range slices preloaded into the child prompt.
    pub files: Vec<String>,
}

/// How a run's answers come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merge {
    /// One block, children in the lead's order.
    Concat,
    /// The children's answers, labelled, with the instruction that the lead writes the merge.
    Lead,
}

impl Merge {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "concat" => Some(Self::Concat),
            "lead" => Some(Self::Lead),
            _ => None,
        }
    }
}

/// How a child ended, as one word the ledger and the readout both use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Done,
    Failed,
    /// Never started: the run was cancelled, its budget was gone, or its spend cap was reached.
    Dropped,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Dropped => "dropped",
        }
    }
}

/// One child's row in the run's report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlareLine {
    pub n: usize,
    pub route: String,
    pub session_id: Option<String>,
    pub state: State,
    pub text: String,
    pub why: Option<String>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub iterations: usize,
    /// `#3240`: distinct files written by this flare, read from its write ledger.
    pub files_written: usize,
    /// `#3240`: total edits recorded in this flare's write ledger.
    pub edits: usize,
    /// `#3240`: whether the flare stopped on its iteration cap with a partial summary.
    pub partial: bool,
}

impl FlareLine {
    fn dropped(n: usize, route: &str, why: &str) -> Self {
        Self {
            n,
            route: route.to_string(),
            session_id: None,
            state: State::Dropped,
            text: String::new(),
            why: Some(why.to_string()),
            prompt_tokens: None,
            completion_tokens: None,
            iterations: 0,
            files_written: 0,
            edits: 0,
            partial: false,
        }
    }
}

/// What a route offers a run: its name, how many flares may share it, and which server it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSlot {
    pub name: String,
    pub parallel: usize,
    /// Routes with the same group are one server's worth of slots.
    pub group: Option<String>,
}

impl RouteSlot {
    pub fn of(route: &crate::config::NamedRoute) -> Self {
        Self::of_with(route, &[])
    }

    /// `#3238`: [`of`](Self::of) with the plugin profiles the caller resolved, so a manifest's
    /// `max_parallel` reaches the pool. `runtime.rs` builds the slot table with
    /// `loaded.provider_profiles()` already in scope, which is why this seam exists.
    pub fn of_with(
        route: &crate::config::NamedRoute,
        profiles: &[crate::provider::ProviderProfile],
    ) -> Self {
        Self {
            name: route.name.clone(),
            parallel: route.parallel_from(profiles),
            group: route.group.clone(),
        }
    }

    fn key(&self) -> String {
        self.group.clone().unwrap_or_else(|| self.name.clone())
    }
}

/// The lanes a fan-out may use (`#800`).
///
/// `[flares] routes` narrows the declared set when it is written, in the operator's order; unset
/// leaves every route usable, which is what a config written before the key means. A pin wins
/// over both: `--route` is a statement about where text may go, and a fan-out preference cannot
/// widen it.
///
/// A name the pool does not hold is dropped rather than invented — the config refuses one at load
/// (`Config::validate_routes`), so reaching that branch means a route was renamed under a file that
/// still lists it, and the honest answer is the routes that do exist.
pub fn pool(
    all: Vec<RouteSlot>,
    listed: Option<&[String]>,
    pinned: Option<&str>,
) -> Vec<RouteSlot> {
    if let Some(name) = pinned {
        return all.into_iter().filter(|r| r.name == name).collect();
    }
    let Some(listed) = listed else {
        return all;
    };
    let mut out = Vec::new();
    for name in listed {
        if let Some(slot) = all.iter().find(|r| r.name == *name) {
            out.push(slot.clone());
        }
    }
    out
}

/// The cap a run actually has: one number per server, and the sum of them, floored by
/// `[flares] max_concurrent`.
///
/// A group takes its **lowest** member's bound — the conservative reading of "these are the same
/// box", because the cost of guessing high is a swap cycle that stops one model mid-turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slots {
    pub per_group: BTreeMap<String, usize>,
    pub total: usize,
}

pub fn slots(routes: &[RouteSlot], max_concurrent: usize) -> Slots {
    let mut per_group: BTreeMap<String, usize> = BTreeMap::new();
    for route in routes {
        let entry = per_group.entry(route.key()).or_insert(route.parallel);
        *entry = (*entry).min(route.parallel.max(1));
    }
    let available: usize = per_group.values().copied().sum();
    Slots {
        total: max_concurrent.max(1).min(available.max(1)),
        per_group,
    }
}

/// Land what the flares wrote: commit each finished flare, merge the branches back, and keep the
/// branches when the merge is refused (`#784`).
///
/// Every one of these calls shells out to `git`, which is why this runs on the blocking pool rather
/// than inside the flaring task (`#757`).
/// What the ledger records for a finished run.
///
/// `State::Dropped` means "never started", which covers three different things: a cancel, a budget
/// that ran out, and a spend cap that was reached. The old code read every one of them as
/// `cancelled` — so a run nobody cancelled was reported as one — and it checked that before
/// `failed`, so a run whose children broke read as a clean cancel (`#769`).
fn run_state(lines: &[FlareLine], cancelled: bool) -> &'static str {
    if lines.iter().any(|l| l.state == State::Failed) {
        "failed"
    } else if lines.iter().any(|l| l.state == State::Dropped) {
        if cancelled {
            "cancelled"
        } else {
            "partial"
        }
    } else {
        "done"
    }
}

fn land_worktrees(
    store: &SessionStore,
    run: &str,
    mut wt_run: WorktreeRun,
    mut lines: Vec<FlareLine>,
) -> (Vec<FlareLine>, Option<String>) {
    // `#1111`: a flare that stopped short is not a flare that wrote nothing. `Done` is what the
    // merge takes, but an unfinished flare's worktree holds every byte it wrote and `cleanup`
    // deletes the branch with it — so its work is committed here and the branch is kept, exactly
    // as a refused merge keeps its branches (`#784`). The line records which happened, so the
    // result can say "kept" or "dropped" for every flare instead of implying "nothing".
    let mut committed = Vec::new();
    let mut kept_work: Vec<String> = Vec::new();
    for line in &mut lines {
        let finished = line.state == State::Done;
        match wt_run.commit_flare(line.n) {
            Ok(change) if finished => committed.push(change),
            Ok(change) if change.commit.is_some() => {
                kept_work.push(format!(
                    "`{}` (flare {}, {} file{})",
                    change.branch,
                    line.n,
                    change.files.len(),
                    if change.files.len() == 1 { "" } else { "s" }
                ));
                let why = line
                    .why
                    .clone()
                    .unwrap_or_else(|| "the flare did not finish".to_string());
                line.why = Some(format!(
                    "{why}; what it wrote was committed and kept on `{}` — not merged, so inspect \
                     it there",
                    change.branch
                ));
                record_job(store, run, line);
            }
            Ok(_) => {}
            Err(err) if finished => {
                line.state = State::Failed;
                line.why = Some(err.to_string());
                record_job(store, run, line);
            }
            Err(err) => {
                let why = line
                    .why
                    .clone()
                    .unwrap_or_else(|| "the flare did not finish".to_string());
                line.why = Some(format!("{why}; its work could not be committed: {err}"));
                record_job(store, run, line);
            }
        }
    }
    let (merged_ok, mut note): (bool, Option<String>) = match wt_run.merge_back(&committed) {
        Ok(summary) => {
            // `#1111`: "no file changes to merge" means no flare wrote anything. A flare that
            // wrote and then failed is the other case, and the agent's next move depends on which
            // one it is — recover, or start over.
            let note = Some(if summary.landed_files.is_empty() && kept_work.is_empty() {
                format!(
                    "worktree merge: no file changes to merge into `{}`",
                    summary.base_branch
                )
            } else if summary.landed_files.is_empty() {
                format!(
                    "worktree merge: nothing was merged into `{}`, but {} unfinished flare{} wrote \
                     and kept its work on {}",
                    summary.base_branch,
                    kept_work.len(),
                    if kept_work.len() == 1 { "" } else { "s" },
                    kept_work.join(", ")
                )
            } else {
                format!(
                    "worktree merge: merged {} flare{} ({} file{}) into `{}`: {}",
                    summary.landed_flares.len(),
                    if summary.landed_flares.len() == 1 {
                        ""
                    } else {
                        "s"
                    },
                    summary.landed_files.len(),
                    if summary.landed_files.len() == 1 {
                        ""
                    } else {
                        "s"
                    },
                    summary.base_branch,
                    summary.landed_files.join(", "),
                )
            });
            (true, note)
        }
        Err(WorktreeError::Collisions(collisions)) => {
            let mut by_second: BTreeMap<usize, Vec<String>> = BTreeMap::new();
            for c in &collisions {
                by_second
                    .entry(c.second_flare)
                    .or_default()
                    .push(c.sentence());
            }
            for line in &mut lines {
                if let Some(reasons) = by_second.get(&line.n) {
                    line.state = State::Failed;
                    line.why = Some(format!("{}; merge back refused", reasons.join("; ")));
                    record_job(store, run, line);
                }
            }
            let summary = WorktreeError::Collisions(collisions).to_string();
            (false, Some(format!("worktree merge refused: {summary}")))
        }
        Err(err) => {
            let reason = err.to_string();
            let active_flares: Vec<usize> = committed
                .iter()
                .filter(|c| c.commit.is_some())
                .map(|c| c.n)
                .collect();
            for line in &mut lines {
                if active_flares.contains(&line.n) {
                    line.state = State::Failed;
                    line.why = Some(reason.clone());
                    record_job(store, run, line);
                }
            }
            (false, Some(format!("worktree merge refused: {reason}")))
        }
    };
    // Only a merge that landed may delete the branches, and only when nothing unfinished is
    // sitting on one. A refusal keeps them (#784) and so does a flare that wrote and did not
    // finish (#1111): they hold the only copy of what it wrote.
    if merged_ok && kept_work.is_empty() {
        wt_run.cleanup();
    } else {
        let kept = wt_run.keep();
        let note_in = note
            .take()
            .unwrap_or_else(|| "the merge did not land".to_string());
        note = Some(format!(
            "{note_in}; kept flare branches: {}",
            kept.join(", ")
        ));
    }

    (lines, note)
}

/// The `flares` tool.
pub struct FlareTool {
    runner: Arc<DelegateTool>,
    /// The registry every flare gets: the lead's, without [`WRITE_TOOLS`].
    tools: Arc<ToolRegistry>,
    store: SessionStore,
    cfg: FlaresConfig,
    routes: Vec<RouteSlot>,
    workspace: Option<PathBuf>,
    rewrite_guard_bytes: usize,
    description: String,
}

impl FlareTool {
    pub fn new(
        runner: Arc<DelegateTool>,
        store: SessionStore,
        cfg: FlaresConfig,
        routes: Vec<RouteSlot>,
    ) -> Self {
        let lanes = if routes.is_empty() {
            "(none)".to_string()
        } else {
            routes
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let description = format!(
            "Run several sibling agents on one task at the same time. Name every job: a job is \
             one prompt and the route it runs on. By default each agent is read-only, holding only \
             the readers (`read_file`, `search_files`, `fetch`, `session_search`, `skill_view`, \
             `skill_search`). Pass `write: true` to isolate each agent in its own git worktree \
             branch with `write_file` and `patch` (still never `shell`, `execute_code`, `script`, \
             `memory`, `cronjob_manage`, `skill_manage`, plugins or MCP tools) and merge disjoint \
             edits back once at the end. Refused if worktrees cannot be created. Use it for work \
             that splits cleanly across disjoint files or areas; do not use it for work you could \
             do in one turn. At most {MAX_FLARES_PER_RUN} jobs. Routes this run may use, in the \
             operator's order: {lanes}. A job that names none runs on the delegate route when the \
             pool holds it, else on the first of these."
        );
        Self {
            tools: Arc::new(runner.flare_registry()),
            runner,
            store,
            cfg,
            routes,
            workspace: None,
            rewrite_guard_bytes: 0,
            description,
        }
    }

    /// Attach the workspace path so write-capable flare runs can isolate each flare in its own
    /// git worktree (`#171` slice 3).
    pub fn with_workspace(mut self, workspace: PathBuf, rewrite_guard_bytes: usize) -> Self {
        self.workspace = Some(workspace);
        self.rewrite_guard_bytes = rewrite_guard_bytes;
        self
    }

    /// The cap this tool's routes give it.
    pub fn slots(&self) -> Slots {
        slots(&self.routes, self.cfg.concurrency())
    }

    /// Where a job that names no route goes: the delegate route when the pool holds it, else the
    /// pool's first entry (`#800`).
    ///
    /// Never round-robin: the same prompt on the same run must not land on a different model
    /// because a lane happened to be busy.
    fn default_route(&self) -> String {
        let wanted = self.runner.default_route();
        if self.routes.iter().any(|r| r.name == wanted) {
            return wanted;
        }
        self.routes
            .first()
            .map(|r| r.name.clone())
            .unwrap_or(wanted)
    }

    fn resolve_route(&self, named: Option<&str>) -> Result<String, ToolError> {
        let name = match named {
            Some(name) => name.to_string(),
            None => self.default_route(),
        };
        if self.routes.iter().any(|r| r.name == name) {
            return Ok(name);
        }
        Err(ToolError::InvalidArgs(format!(
            "`{name}` is not a route this run may use. Pool: {}",
            if self.routes.is_empty() {
                "(no route)".to_string()
            } else {
                self.routes
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        )))
    }
}

#[async_trait]
impl Tool for FlareTool {
    fn name(&self) -> &str {
        "flares"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "jobs": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_FLARES_PER_RUN,
                    "description": "One entry per agent. Name the jobs — never a count.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "prompt": {
                                "type": "string",
                                "description": "The job, stated so it makes sense with no other context."
                            },
                            "route": {
                                "type": "string",
                                "description": "Which route this agent runs on. Unset: the delegate route, else this run's."
                            },
                            "worker": {
                                "type": "string",
                                "description": "An outside agent (`[[worker]]`) to run this job instead of a child agent. Unset: an agent on `route`."
                            },
                            "max_iterations": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "Model requests this agent may make. Unset: the configured default."
                            },
                            "system": {
                                "type": "string",
                                "description": "Extra instructions for this agent, added to its preamble."
                            },
                            "files": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Optional workspace-relative files or line ranges (`path` or `path:start-end`, 1-indexed inclusive) preloaded into this agent's initial prompt."
                            }
                        },
                        "required": ["prompt"]
                    }
                },
                "merge": {
                    "type": "string",
                    "enum": ["concat", "lead"],
                    "description": "`concat` (default) joins the answers; `lead` returns them labelled and the lead writes the merge."
                },
                "write": {
                    "type": "boolean",
                    "description": "Allow each flare to use `write_file` and `patch` inside its own isolated git worktree branch, merged back into the base branch in one operation at the end. Default false (read-only). Refused if worktrees cannot be created."
                }
            },
            "required": ["jobs"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let jobs = args
            .get("jobs")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        let routes: Vec<String> = args
            .get("jobs")
            .and_then(Value::as_array)
            .map(|jobs| {
                let mut seen: Vec<String> = Vec::new();
                for job in jobs {
                    if let Some(route) = job.get("route").and_then(Value::as_str) {
                        if !seen.iter().any(|r| r == route) {
                            seen.push(route.to_string());
                        }
                    }
                }
                seen
            })
            .unwrap_or_default();
        let routes = if routes.is_empty() {
            self.default_route()
        } else {
            routes.join(", ")
        };
        let write = args.get("write").and_then(Value::as_bool).unwrap_or(false);
        if write {
            format!("flare run: {jobs} write-capable agent(s) on {routes} (isolated worktrees)")
        } else {
            format!("flare run: {jobs} read-only agent(s) on {routes}")
        }
    }

    async fn call(&self, _args: Value) -> Result<String, ToolError> {
        Err(ToolError::Failed(
            "`flares` only runs inside an agent run".into(),
        ))
    }

    async fn call_scoped(&self, args: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
        let raw = args
            .get("jobs")
            .and_then(Value::as_array)
            .ok_or_else(|| ToolError::InvalidArgs("`jobs` is not a list".into()))?;
        if raw.is_empty() {
            return Err(ToolError::InvalidArgs("`jobs` is empty".into()));
        }
        if raw.len() > MAX_FLARES_PER_RUN {
            return Err(ToolError::InvalidArgs(format!(
                "{} jobs is more than the {MAX_FLARES_PER_RUN} one run may start; split the task",
                raw.len()
            )));
        }
        let merge = match args.get("merge") {
            None | Some(Value::Null) => Merge::Concat,
            Some(Value::String(s)) => Merge::parse(s).ok_or_else(|| {
                ToolError::InvalidArgs(format!("`merge` is `concat` or `lead`, not {s:?}"))
            })?,
            Some(_) => return Err(ToolError::InvalidArgs("`merge` is not a string".into())),
        };
        let write = match args.get("write") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(ToolError::InvalidArgs("`write` is not a boolean".into())),
        };

        let jobs = self.parse_jobs(raw, write)?;
        // `#3240`: validate preloaded `files` entries against the workspace up front before
        // creating worktrees or ledger rows so escaping/missing paths fail fast.
        let preload_root = self
            .workspace
            .as_deref()
            .unwrap_or_else(|| self.runner.workspace());
        let preload_cap = self.tools.max_output_bytes();
        let mut preloaded_blocks = Vec::with_capacity(jobs.len());
        for job in &jobs {
            preloaded_blocks.push(crate::tools_delegate::preload_files(
                preload_root,
                &job.files,
                preload_cap,
            )?);
        }
        let run = self.store.new_id();
        // `#171` slice 3: write-capable flares require isolated git worktrees before anything runs.
        // If worktrees cannot be created, refuse immediately with the named error — no model calls
        // and no half-started ledger row.
        // `#757`: up to sixteen `git worktree add` calls, each now bounded but still slow on a
        // large repo. On this thread they would hold a runtime worker that `/healthz` and every
        // chat share, so the checkouts happen on the blocking pool.
        let mut worktrees = if write {
            let repo = self
                .workspace
                .clone()
                .ok_or_else(|| ToolError::Failed(WorktreeError::NoWorkspace.to_string()))?;
            let branch_run = run.clone();
            let n = jobs.len();
            Some(
                tokio::task::spawn_blocking(move || WorktreeRun::create(&repo, &branch_run, n))
                    .await
                    .map_err(|e| {
                        ToolError::Failed(format!("worktree creation was cancelled: {e}"))
                    })?
                    .map_err(|e| ToolError::Failed(e.to_string()))?,
            )
        } else {
            None
        };
        let task = crate::compact::clean(&jobs[0].prompt, 200);
        let routes: Vec<String> = {
            let mut seen: Vec<String> = Vec::new();
            for job in &jobs {
                let name = job.route.clone().unwrap_or_default();
                if !seen.contains(&name) {
                    seen.push(name);
                }
            }
            seen
        };
        self.store
            .begin_flare_run(&run, &task, &routes, jobs.len(), &scope.run.session)
            .map_err(store_error)?;

        // The runtime cancels a run by dropping its future (`tokio::select!`), and then nothing
        // after the `.await` below ever runs — so the row stayed `running`, which this file calls
        // "a run nothing can ever cancel" (`#553`). A guard is the one piece of this that a dropped
        // future cannot skip. `worktrees` also cleans up on Drop if the future is cancelled.
        let mut close = CloseOnDrop {
            store: &self.store,
            run: &run,
            armed: true,
        };
        // `#3135`: the cancel this run answers to is **this call's** flag, resolved the way
        // `delegate` resolves its child's (`#3087`): a `×` on a flares card must stop this run and
        // leave the rest of the batch going, and a per-call cancel never sets `scope.run.cancel`.
        // The run's own token is the fallback for a call that has none registered.
        let call_cancel = scope
            .call_id
            .and_then(|id| scope.run.calls.get(id))
            .unwrap_or_else(|| scope.run.cancel.clone());
        let mut result = self
            .execute(
                &run,
                &jobs,
                &preloaded_blocks,
                merge,
                worktrees.as_ref(),
                &call_cancel,
            )
            .await;

        // `#757`: committing and merging shell out to `git` as well. Bounded per call now, but a
        // merge across sixteen branches is still slow, so it leaves the runtime worker too. The
        // lines are cloned in: if the task is cancelled or panics, the run keeps its own copy and
        // reports the landing as failed rather than losing the record of what the flares did.
        if let Some(wt_run) = worktrees.take() {
            let store = self.store.clone();
            let branch_run = run.clone();
            let lines_in = result.lines.clone();
            match tokio::task::spawn_blocking(move || {
                land_worktrees(&store, &branch_run, wt_run, lines_in)
            })
            .await
            {
                Ok((lines, note)) => {
                    result.lines = lines;
                    result.merge_note = note;
                }
                Err(e) => {
                    for line in &mut result.lines {
                        if line.state == State::Done {
                            line.state = State::Failed;
                            line.why = Some(format!("the worktree landing task failed: {e}"));
                        }
                    }
                    result.merge_note = Some(format!("worktree landing was cancelled: {e}"));
                }
            }
        }

        let merged = result.merge(merge);
        // The ledger closes even when the run failed: a row left `running` is a run nothing can
        // ever cancel.
        //
        // `#1366`: a cancel that arrived from the store is a cancel. The parent's token cannot see
        // one, so `run_state` was told `false` and closed these runs `partial` or `failed`.
        let state = run_state(
            &result.lines,
            call_cancel.is_cancelled() || result.cancelled_by_store,
        );
        let _ = self.store.finish_flare_run(
            &run,
            state,
            result.prompt_tokens(),
            result.completion_tokens(),
            result.iterations(),
        );
        close.armed = false;

        Ok(result.readout(&run, merge, &merged))
    }
}

/// Closes a flare run's ledger row as `cancelled` if the call is dropped before it can close it.
///
/// The counts are `None` rather than zero: a cancelled run does not know them, and a zero would read
/// as "this ran and cost nothing" (`#553`).
struct CloseOnDrop<'a> {
    store: &'a SessionStore,
    run: &'a str,
    armed: bool,
}

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self
                .store
                .finish_flare_run(self.run, "cancelled", None, None, 0);
        }
    }
}

/// A finished run: its children, in the lead's order.
pub struct RunResult {
    pub run: String,
    pub lines: Vec<FlareLine>,
    /// Summary of the worktree merge-back for write-capable runs, when applicable.
    pub merge_note: Option<String>,
    /// `#1366`: the store's flag stopped this run. The in-process token cannot say so — it is
    /// `false` when a person cancels from the dashboard or from `flares cancel` in another
    /// terminal — and `run_state` reads only that token otherwise, so those runs were recorded
    /// `partial` or `failed` while the ledger said nobody had cancelled them.
    pub cancelled_by_store: bool,
}

impl RunResult {
    pub fn prompt_tokens(&self) -> Option<u64> {
        self.lines
            .iter()
            .filter_map(|l| l.prompt_tokens)
            .reduce(|a, b| a + b)
    }

    pub fn completion_tokens(&self) -> Option<u64> {
        self.lines
            .iter()
            .filter_map(|l| l.completion_tokens)
            .reduce(|a, b| a + b)
    }

    pub fn iterations(&self) -> usize {
        self.lines.iter().map(|l| l.iterations).sum()
    }

    /// The children's answers, in the order they were asked for.
    pub fn merge(&self, how: Merge) -> String {
        let mut out = String::new();
        for line in &self.lines {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            match how {
                Merge::Concat => out.push_str(&format!(
                    "--- flare {} ({}) ---\n{}",
                    line.n,
                    line.route,
                    line.text.trim()
                )),
                Merge::Lead => out.push_str(&format!(
                    "--- flare {} ({}) · session {} ---\n{}\n[the lead merges these]",
                    line.n,
                    line.route,
                    line.session_id.as_deref().unwrap_or("-"),
                    line.text.trim()
                )),
            }
        }
        out
    }

    /// The heading, one line per child, and the merge — what the lead's tool result carries.
    fn readout(&self, run: &str, _how: Merge, merged: &str) -> String {
        let done = self.lines.iter().filter(|l| l.state == State::Done).count();
        let dropped = self
            .lines
            .iter()
            .filter(|l| l.state == State::Dropped)
            .count();
        let failed = self.lines.len() - done - dropped;
        let mut out = format!(
            "flare run `{run}`: {done} of {} finished{}{} \u{2014} {} iteration{}, {} prompt / {} completion tokens\n",
            self.lines.len(),
            if failed > 0 {
                format!(", {failed} failed")
            } else {
                String::new()
            },
            if dropped > 0 {
                format!(", {dropped} dropped")
            } else {
                String::new()
            },
            self.iterations(),
            if self.iterations() == 1 { "" } else { "s" },
            count(self.prompt_tokens()),
            count(self.completion_tokens()),
        );
        for line in &self.lines {
            out.push_str(&format!(
                "  {}. {} on {} \u{b7} {} \u{b7} {}",
                line.n,
                line.state.word(),
                line.route,
                line.session_id.as_deref().unwrap_or("-"),
                crate::tools_delegate::edits_summary(line.edits, line.files_written),
            ));
            if line.partial {
                out.push_str(" \u{b7} partial");
            }
            if let Some(why) = &line.why {
                out.push_str(&format!(" \u{b7} {why}"));
            }
            out.push('\n');
        }
        if let Some(note) = &self.merge_note {
            out.push_str(note);
            out.push('\n');
        }
        out.push('\n');
        out.push_str(merged);
        out
    }
}

/// Flares never reach the lead's approval prompt (`#171` slice 3): running N children in parallel
/// behind the runtime's one-at-a-time gate would queue N prompts for one user turn. A
/// write-capable flare's `write_file` and `patch` run against its own isolated worktree under
/// `Policy::Allow` (approved once on the `flares` call itself); anything else requiring approval
/// is declined here without ever waking the lead's approver.
struct NoChildApprovals;

#[async_trait]
impl Approver for NoChildApprovals {
    async fn decide(&self, call: &crate::approvals::Pending) -> crate::approvals::Decision {
        crate::approvals::Decision::Deny(format!(
            "flares cannot prompt for approval (`{}`)",
            call.tool
        ))
    }
}

const WORKTREE_SYSTEM_NOTE: &str = "You are working in an isolated git worktree branch for this \
flare run. You may edit files with `write_file` and `patch` and check project build errors on \
files you wrote with `diagnostics` inside this worktree; only touch files that belong to your job, \
because disjoint branches are merged back together once at the end and colliding writes to the \
same file are refused.";

impl FlareTool {
    /// The jobs a call names, checked before anything runs — including `worker` (`#1188`, `#1282`).
    ///
    /// `write` is what the call asked for, and a worker needs it: a worker is a program outside
    /// Eclipse's tool layer, running its own tools in whatever directory it was given, so the
    /// read-only registry a flare builds is a fence it never touches. Refusing here is the only
    /// honest answer — the alternative is handing the daemon's working directory to it.
    fn parse_jobs(&self, raw: &[Value], write: bool) -> Result<Vec<FlareJob>, ToolError> {
        let mut jobs = Vec::with_capacity(raw.len());
        for job in raw {
            let prompt = job
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            if prompt.is_empty() {
                return Err(ToolError::InvalidArgs("every job needs a `prompt`".into()));
            }
            let route = match job.get("route") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(self.resolve_route(Some(s))?),
                Some(_) => return Err(ToolError::InvalidArgs("`route` is not a string".into())),
            };
            let max_iterations = match job.get("max_iterations") {
                None | Some(Value::Null) => None,
                // `#1994`: the schema says `"minimum": 1`, so `0`, a float or a negative is a
                // caller mistake to refuse, not to clamp the way `delegate` refuses it.
                Some(v) => match v.as_u64() {
                    Some(n) if n >= 1 => Some(n as usize),
                    _ => {
                        return Err(ToolError::InvalidArgs(format!(
                            "`max_iterations` must be a whole number of at least 1 (got {v})"
                        )))
                    }
                },
            };
            let worker = match job.get("worker") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                Some(_) => return Err(ToolError::InvalidArgs("`worker` is not a string".into())),
            };
            if let (Some(name), false) = (&worker, write) {
                return Err(ToolError::InvalidArgs(format!(
                    "a read-only flare cannot name a worker (`worker = \"{name}\"`): a program \
                     outside Eclipse's tool layer runs its own tools and never consults the \
                     read-only registry this flare would give it, so there is nothing fencing it \
                     off. Ask for `write: true` to run it in a worktree of its own, or drop \
                     `worker` to run an agent on `route`"
                )));
            }
            if let Some(name) = &worker {
                // `#1995`: a name that is not configured can never run, and a write-capable
                // flare would create up to sixteen worktrees and a ledger row before the child
                // failed at `run_worker` — so the name is checked before anything is created.
                if let Some(why) = self.runner.worker_error(name) {
                    return Err(ToolError::InvalidArgs(why));
                }
            }
            let files = crate::tools_delegate::parse_files_arg(job)?;
            jobs.push(FlareJob {
                prompt: prompt.to_string(),
                route: Some(route.unwrap_or_else(|| self.default_route())),
                worker,
                max_iterations,
                system: job
                    .get("system")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                files,
            });
        }

        Ok(jobs)
    }

    /// Start every job, in the lead's order, under the run's caps.
    ///
    /// One future per lane, `join_all`ed: a lane is a serial queue on one server, so concurrent
    /// lanes are concurrent *servers*. Every child future lives in the tool call that asked for it,
    /// and a cancelled call drops them — but there is one `tokio::spawn` in here, and the doc that
    /// said there was none was wrong (`#3136`): [`watch_cancel`] spawns a polling task per job to
    /// read the ledger's cancel row, and it is ended by the [`WatchGuard`]'s `Drop` (`#3134`), not
    /// by the code after the `.await` — which a dropped future never reaches.
    async fn execute(
        &self,
        run: &str,
        jobs: &[FlareJob],
        preloaded_blocks: &[String],
        _merge: Merge,
        worktrees: Option<&WorktreeRun>,
        cancel: &Cancel,
    ) -> RunResult {
        let slots = self.slots();
        let mut lanes: Vec<(String, Vec<(usize, &FlareJob)>)> = Vec::new();
        // Lanes are filled round-robin per group, so a group with two slots gets two lanes and a
        // route with one gets one. A job goes to the lane that has least queued at that point.
        let mut lane_of_group: BTreeMap<String, usize> = BTreeMap::new();
        for (index, job) in jobs.iter().enumerate() {
            let route = job.route.clone().unwrap_or_else(|| self.default_route());
            let key = self
                .routes
                .iter()
                .find(|r| r.name == route)
                .map(RouteSlot::key)
                .unwrap_or_else(|| route.clone());
            let bound = slots.per_group.get(&key).copied().unwrap_or(1).max(1);
            let base = {
                let next = lane_of_group.entry(key.clone()).or_insert(0);
                let lane = *next;
                *next = (*next + 1) % bound;
                lane
            };
            let lane_key = format!("{key}#{base}");
            match lanes.iter_mut().find(|(k, _)| *k == lane_key) {
                Some((_, queue)) => queue.push((index + 1, job)),
                None => lanes.push((lane_key, vec![(index + 1, job)])),
            }
        }

        let budget = Arc::new(Mutex::new(self.cfg.budget()));
        let spent = Arc::new(Mutex::new(0u64));
        let token_cap = self.cfg.total_tokens;
        let lines: Arc<Mutex<Vec<FlareLine>>> = Arc::new(Mutex::new(Vec::new()));
        // `#1366`: whether the store's flag, rather than the parent's token, is what stopped this
        // run. Both sources arm the same per-job cancel, so this is recorded where the difference
        // is still visible — before the rows are reduced to a state.
        let cancelled_by_store = Arc::new(AtomicBool::new(false));
        // `#555`: the cap is a cap. `slots.total` was computed and then never spent — the lanes
        // were built from `per_group` alone, so two groups of four ran eight children with
        // `max_concurrent = 2`, and the setting that exists to protect a shared GPU did nothing.
        let gate = Arc::new(tokio::sync::Semaphore::new(slots.total));

        let lanes = futures_util::future::join_all(lanes.into_iter().map(|(_, queue)| {
            let runner = Arc::clone(&self.runner);
            let tools = Arc::clone(&self.tools);
            let rewrite_guard_bytes = self.rewrite_guard_bytes;
            let store = self.store.clone();
            let budget = Arc::clone(&budget);
            let spent = Arc::clone(&spent);
            let lines = Arc::clone(&lines);
            let gate = Arc::clone(&gate);
            let cancelled_by_store = Arc::clone(&cancelled_by_store);
            async move {
                let no_approvals = NoChildApprovals;
                for (n, job) in queue {
                    let route = job.route.clone().unwrap_or_default();
                    // Cancelled, out of budget, or over the spend cap: a dropped flare is a row,
                    // not a silent nothing — `flares list` has to be able to say why.
                    if cancel.is_cancelled() {
                        push(
                            &lines,
                            &store,
                            FlareLine::dropped(n, &route, "the run was cancelled"),
                            run,
                        );
                        continue;
                    }
                    match store.flare_cancel_requested(run) {
                        Ok(true) => {
                            cancelled_by_store.store(true, Ordering::SeqCst);
                            push(
                                &lines,
                                &store,
                                FlareLine::dropped(n, &route, CANCELLED_ELSEWHERE),
                                run,
                            );
                            continue;
                        }
                        Ok(false) => {}
                        Err(_) => {}
                    }
                    if let Some(cap) = token_cap {
                        if *spent.lock().unwrap_or_else(|e| e.into_inner()) >= cap {
                            push(
                                &lines,
                                &store,
                                FlareLine::dropped(n, &route, "the run's token cap was reached"),
                                run,
                            );
                            continue;
                        }
                    }
                    let take = {
                        let mut left = budget.lock().unwrap_or_else(|e| e.into_inner());
                        let default_budget = if worktrees.is_some()
                            && self.cfg.max_iterations
                                == crate::tools_delegate::DEFAULT_CHILD_ITERATIONS
                        {
                            WRITE_FLARE_DEFAULT_ITERATIONS
                        } else {
                            self.cfg.per_flare()
                        };
                        let want = job.max_iterations.unwrap_or(default_budget).min(*left);
                        *left -= want;
                        want
                    };
                    if take == 0 {
                        push(
                            &lines,
                            &store,
                            FlareLine::dropped(n, &route, "the run's iteration budget was spent"),
                            run,
                        );
                        continue;
                    }
                    let session_id = runner.new_session_id();
                    let _ = store.flare_job_running(run, n, &route, &session_id);
                    // `#554`: a cancel from another process is a row, and the child used to get
                    // only the parent's in-process token — with every lane busy, the flag was not
                    // read again until the run was over. One per-job token, armed by either source.
                    let job_cancel = Cancel::new();
                    let watch = watch_cancel(
                        cancel.clone(),
                        job_cancel.clone(),
                        store.clone(),
                        run.to_string(),
                    );
                    let (child_tools, child_system) = match worktrees.and_then(|wt| wt.get(n)) {
                        Some(wt) => {
                            let sys = match job.system.as_deref().filter(|s| !s.trim().is_empty()) {
                                Some(extra) => Some(format!("{WORKTREE_SYSTEM_NOTE}\n\n{extra}")),
                                None => Some(WORKTREE_SYSTEM_NOTE.to_string()),
                            };
                            (
                                Arc::new(
                                    runner.flare_write_registry(&wt.workspace, rewrite_guard_bytes),
                                ),
                                sys,
                            )
                        }
                        None => (Arc::clone(&tools), job.system.clone()),
                    };
                    let preloaded = preloaded_blocks
                        .get(n - 1)
                        .map(String::as_str)
                        .unwrap_or("");
                    let effective_prompt =
                        crate::tools_delegate::prepend_preloaded(preloaded, &job.prompt);
                    let outcome = gated(
                        &gate,
                        runner.run_child(
                            child_tools,
                            ChildJob {
                                session_id: &session_id,
                                prompt: &effective_prompt,
                                system: child_system.as_deref(),
                                route: &route,
                                worker: job.worker.as_deref(),
                                workspace: worktrees
                                    .and_then(|wt| wt.get(n))
                                    .map(|wt| wt.workspace.as_path()),
                                budget: take,
                                origin: ChildOrigin::Flare { run, n },
                            },
                            &no_approvals,
                            &job_cancel,
                        ),
                    )
                    .await;
                    watch.abort();
                    // The reservation is what stops one flare eating the run's turns; what it did
                    // not use goes back, or the fifth one-iteration job is dropped for a budget
                    // nobody spent (#755).
                    //
                    // `#2780`: a `[[worker]]` job never reports iterations — `run_worker` sets
                    // `calls` and `answer` and leaves `iterations` at 0 — so `used` was always 0
                    // and the whole reservation came back. The job was then unmetered by the run's
                    // budget, bounded only by `MAX_FLARES_PER_RUN`, however many iterations it
                    // really took. What an outside program used is not knowable from here, so the
                    // reservation it was granted is charged and nothing is refunded.
                    let used = if outcome.worker.is_some() {
                        take
                    } else {
                        outcome.iterations.min(take)
                    };
                    if take > used {
                        *budget.lock().unwrap_or_else(|e| e.into_inner()) += take - used;
                    }
                    let (state, text, why) = match outcome.answer {
                        Ok(text) => (State::Done, text, None),
                        // `#1366`: a child the store's flag stopped was cancelled, not broken.
                        // `watch_cancel` arms the same per-job token the parent's Esc does, so the
                        // parent's own token is the one thing that separates them — and while this
                        // row read `failed`, `run_state` reported the whole run as failed and the
                        // ledger recorded a cancel nobody had asked for.
                        Err(_) if job_cancel.is_cancelled() && !cancel.is_cancelled() => {
                            cancelled_by_store.store(true, Ordering::SeqCst);
                            (
                                State::Dropped,
                                String::new(),
                                Some(CANCELLED_ELSEWHERE.to_string()),
                            )
                        }
                        // `#1539`: `watch_cancel` arms `job_cancel` from *either* source, so the
                        // parent's own Esc reaches this match with both tokens set — and the arm
                        // above excludes exactly that case, which left the child `failed` and
                        // closed a run somebody stopped as "failed". The store's flag is already
                        // the separate answer above; this one is the person pressing Stop.
                        Err(_) if job_cancel.is_cancelled() || cancel.is_cancelled() => (
                            State::Dropped,
                            String::new(),
                            Some(CANCELLED_HERE.to_string()),
                        ),
                        Err(reason) => (State::Failed, String::new(), Some(reason)),
                    };
                    if let Some(p) = outcome.prompt_tokens {
                        *spent.lock().unwrap_or_else(|e| e.into_inner()) += p;
                    }
                    if let Some(c) = outcome.completion_tokens {
                        *spent.lock().unwrap_or_else(|e| e.into_inner()) += c;
                    }
                    push(
                        &lines,
                        &store,
                        FlareLine {
                            n,
                            route: outcome.route.clone(),
                            session_id: Some(session_id),
                            state,
                            text,
                            why,
                            prompt_tokens: outcome.prompt_tokens,
                            completion_tokens: outcome.completion_tokens,
                            iterations: outcome.iterations,
                            files_written: outcome.files_written,
                            edits: outcome.edits,
                            partial: outcome.partial,
                        },
                        run,
                    );
                }
            }
        }))
        .await;
        let _ = lanes;
        let mut lines = lines
            .lock()
            .map(|l| l.clone())
            .unwrap_or_else(|e| e.into_inner().clone());
        lines.sort_by_key(|l| l.n);
        RunResult {
            run: run.to_string(),
            lines,
            merge_note: None,
            cancelled_by_store: cancelled_by_store.load(Ordering::SeqCst),
        }
    }
}

/// Run one child under the run's total slot count (`#555`). The permit is held for the whole
/// child, not for its start: what the cap is about is how many are reading at once.
async fn gated<T>(
    gate: &Arc<tokio::sync::Semaphore>,
    work: impl std::future::Future<Output = T>,
) -> T {
    let permit = gate
        .acquire()
        .await
        .expect("the flare gate is never closed");
    let out = work.await;
    drop(permit);
    out
}

/// How often a running flare looks at the store's cancel flag (`#554`). Fast enough that a
/// dashboard cancel is felt on the next tool call, slow enough that a minute of reading costs a
/// handful of small reads.
const CANCEL_POLL: Duration = Duration::from_millis(200);

/// Stop a child when either source says so: the parent's token (Esc, `#171`) or the store's flag
/// (`flares cancel` in another process, `#554`). The flag is polled because it is a row, and a row
/// cannot notify a process that is not looking at it.
fn watch_cancel(parent: Cancel, child: Cancel, store: SessionStore, run: String) -> WatchGuard {
    let handle = tokio::spawn(async move {
        loop {
            if parent.is_cancelled() || matches!(store.flare_cancel_requested(&run), Ok(true)) {
                child.cancel();
                return;
            }
            tokio::time::sleep(CANCEL_POLL).await;
        }
    });
    WatchGuard(handle)
}

/// `#3134`: the polling task a job's cancel watcher spawns, and the guard that ends it.
///
/// `watch.abort()` after the child used to be the only thing that stopped this task, and the one
/// way the child's future has of ending is being **dropped** — the runtime cancels a run by
/// `tokio::select!` — which skips everything after the `.await`, including that `abort()`. The
/// task then polled `flare_cancel_requested` every `CANCEL_POLL` until the process exited. A
/// `Drop` guard is the piece of this a dropped future cannot skip; the abort is idempotent, so an
/// explicit `abort()` on the way out is still safe.
struct WatchGuard(tokio::task::JoinHandle<()>);

impl WatchGuard {
    fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Record one child's row in the ledger.
fn record_job(store: &SessionStore, run: &str, line: &FlareLine) {
    let _ = store.flare_job_done(&FlareJobRow {
        run_id: run.to_string(),
        n: line.n,
        route: line.route.clone(),
        session_id: line.session_id.clone(),
        state: line.state.word().to_string(),
        prompt_tokens: line.prompt_tokens,
        completion_tokens: line.completion_tokens,
        iterations: line.iterations,
        why: line.why.clone(),
    });
}

/// Record one child's row and keep it for the merge.
fn push(lines: &Arc<Mutex<Vec<FlareLine>>>, store: &SessionStore, line: FlareLine, run: &str) {
    record_job(store, run, &line);
    if let Ok(mut all) = lines.lock() {
        all.push(line);
    }
}

fn count(tokens: Option<u64>) -> String {
    tokens.map_or_else(|| "?".to_string(), |n| n.to_string())
}

fn store_error(e: crate::error::Error) -> ToolError {
    ToolError::Failed(format!("the flare run's ledger: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Message;
    use crate::provider::ChatProvider;
    use crate::router::RouteInfo;
    use crate::tools::ToolSpec;
    use crate::tools_delegate::{ChildProviders, DelegateSettings};
    use crate::usage::TurnUsage;

    /// A provider that hands out scripted replies and records the tools it was offered.
    struct Scripted {
        replies: Mutex<Vec<String>>,
        offered: Mutex<Vec<Vec<String>>>,
        usage: Mutex<Option<TurnUsage>>,
        /// When set, `chat` never answers: the shape a cancelled run leaves behind (`#553`).
        hang: bool,
    }

    impl Scripted {
        fn new(replies: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.iter().rev().map(|r| r.to_string()).collect()),
                offered: Mutex::new(Vec::new()),
                usage: Mutex::new(Some(TurnUsage {
                    prompt_tokens: Some(10),
                    completion_tokens: Some(2),
                    ..TurnUsage::default()
                })),
                hang: false,
            })
        }

        /// A provider that never answers, so a run can be cancelled while it is really in flight.
        fn hanging() -> Arc<Self> {
            let mut me = Self::new(&[]);
            // `new` returns an `Arc`; nothing else holds it yet.
            Arc::get_mut(&mut me).expect("a fresh Arc").hang = true;
            me
        }
    }

    #[async_trait]
    impl ChatProvider for Scripted {
        async fn chat(&self, _: &[Message], tools: &[ToolSpec]) -> crate::Result<Message> {
            if self.hang {
                std::future::pending::<()>().await;
            }
            self.offered
                .lock()
                .unwrap()
                .push(tools.iter().map(|t| t.function.name.clone()).collect());
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| "no reply scripted".to_string());
            Ok(Message::assistant(&reply))
        }
        fn take_usage(&self) -> Option<TurnUsage> {
            self.usage.lock().unwrap().take()
        }
    }

    struct Routes {
        routes: Vec<(String, Arc<dyn ChatProvider>)>,
        default: String,
    }

    impl ChildProviders for Routes {
        fn routes(&self) -> Vec<RouteInfo> {
            self.routes
                .iter()
                .map(|(n, _)| RouteInfo {
                    name: n.clone(),
                    label: n.clone(),
                    model: format!("{n}-model"),
                    endpoint: String::new(),
                })
                .collect()
        }
        fn default_route(&self) -> String {
            self.default.clone()
        }
        fn provider(
            &self,
            name: &str,
        ) -> std::result::Result<crate::tools_delegate::ChildRoute, String> {
            self.routes
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, p)| crate::tools_delegate::ChildRoute {
                    name: name.to_string(),
                    provider: Arc::clone(p),
                    context_budget_tokens: 8000,
                })
                .ok_or_else(|| format!("unknown route `{name}`"))
        }
    }

    /// The tool a lead would hold: three read tools and one write tool, so a flare's registry can
    /// be shown to be missing the one that matters.
    struct ReadFile;
    #[async_trait]
    impl Tool for ReadFile {
        fn name(&self) -> &str {
            "read_file"
        }
        fn description(&self) -> &str {
            "read"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn call(&self, _: Value) -> std::result::Result<String, ToolError> {
            Ok("contents".into())
        }
    }
    struct WriteFile;
    #[async_trait]
    impl Tool for WriteFile {
        fn name(&self) -> &str {
            "write_file"
        }
        fn description(&self) -> &str {
            "write"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn call(&self, _: Value) -> std::result::Result<String, ToolError> {
            Ok("written".into())
        }
    }

    /// A tool that exists only to be named: these tests are about which names a registry holds,
    /// not about what the tools do.
    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "named"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn call(&self, _: Value) -> std::result::Result<String, ToolError> {
            Ok(String::new())
        }
    }

    fn harness(
        dir: &std::path::Path,
        provider: Arc<Scripted>,
        cfg: FlaresConfig,
    ) -> (FlareTool, SessionStore) {
        let (tool, store, _) = harness_with_extra(dir, provider, cfg, &[]);
        (tool, store)
    }

    /// The same harness with extra tools in the lead's registry, and the names the lead ended up
    /// with — a test about what a flare does *not* hold has to prove the lead held it.
    fn harness_with_extra(
        dir: &std::path::Path,
        provider: Arc<Scripted>,
        cfg: FlaresConfig,
        extra: &[&'static str],
    ) -> (FlareTool, SessionStore, Vec<String>) {
        let store = SessionStore::new(dir.join("sessions"));
        let mut registry = ToolRegistry::new(4096);
        registry.register(Arc::new(ReadFile), crate::config::Policy::Allow);
        registry.register(Arc::new(WriteFile), crate::config::Policy::Allow);
        for name in extra {
            registry.register(Arc::new(Named(name)), crate::config::Policy::Allow);
        }
        let lead_names = registry.names();
        let routes = Routes {
            routes: vec![("local".to_string(), provider as Arc<dyn ChatProvider>)],
            default: "local".to_string(),
        };
        let delegate = Arc::new(DelegateTool::new(
            Arc::new(routes),
            Arc::new(registry),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 8000,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: std::time::Duration::from_secs(5),
            },
            Arc::new(crate::worker::Set::default()),
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        ));
        let slots = vec![RouteSlot {
            name: "local".to_string(),
            parallel: 1,
            group: None,
        }];
        (
            FlareTool::new(delegate, store.clone(), cfg, slots),
            store,
            lead_names,
        )
    }

    /// Read-only is an allowlist, not a subtraction (`#548`). A flare's registry used to be the
    /// lead's minus eight names, which left `cronjob_manage`, `skill_manage` and every plugin and
    /// MCP tool in it — under `auto`, `smart` or `--yes` a flare could schedule future cron runs
    /// and rewrite the user's skills directory while its own description said the capability was
    /// not there.
    #[test]
    fn a_flare_holds_the_readers_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(&["unused"]);
        let extra = [
            "search_files",
            "fetch",
            "session_search",
            "skill_view",
            "skill_search",
            "cronjob_manage",
            "skill_manage",
            "plugin:notes:publish",
            "tool_call",
        ];
        let (tool, _store, lead) =
            harness_with_extra(dir.path(), provider, FlaresConfig::default(), &extra);

        // The lead really did hold the four, or the assertion below proves nothing.
        for name in &extra {
            assert!(
                lead.iter().any(|held| held == name),
                "the lead's registry holds `{name}`: {lead:?}"
            );
        }

        assert_eq!(
            tool.tools.names(),
            [
                "fetch",
                "read_file",
                "search_files",
                "session_search",
                "skill_search",
                "skill_view"
            ],
            "a flare holds the readers and nothing else"
        );
    }

    #[test]
    fn a_group_is_one_server_worth_of_slots_and_the_cap_is_their_sum() {
        let local = |name: &str, parallel: usize, group: Option<&str>| RouteSlot {
            name: name.to_string(),
            parallel,
            group: group.map(str::to_string),
        };
        // Two routes on one box are one slot, and the box takes its lowest member's bound.
        let plan = slots(
            &[local("a", 1, Some("gpu0")), local("b", 4, Some("gpu0"))],
            4,
        );
        assert_eq!(plan.per_group.get("gpu0"), Some(&1));
        assert_eq!(plan.total, 1, "two routes on one server are one slot");

        // Three local readers and one cloud thinker: two slots, not four.
        let plan = slots(
            &[
                local("read1", 1, Some("gpu0")),
                local("read2", 1, Some("gpu0")),
                local("read3", 1, Some("gpu0")),
                local("cloud", 4, None),
            ],
            4,
        );
        // The local group is one slot and the cloud route four: four in flight, and no more
        // than `max_concurrent` allows.
        assert_eq!(plan.total, 4, "one local slot plus the cloud route's four");
        assert_eq!(plan.per_group.len(), 2);

        // `max_concurrent` is a ceiling, never a floor: a config that allows four on a box with
        // one slot gets one.
        let plan = slots(&[local("a", 1, None)], 16);
        assert_eq!(plan.total, 1, "one slot is one slot");
    }

    #[tokio::test]
    async fn a_run_is_n_read_only_sessions_in_the_leads_order_with_one_merge() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(&["alpha", "beta"]);
        let (tool, store) = harness(dir.path(), Arc::clone(&provider), FlaresConfig::default());
        let scope = crate::tools::RunScope::new("lead-session");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let args = json!({"jobs": [
            {"prompt": "read the first crate"},
            {"prompt": "read the second crate"}
        ]});
        let text = tool.call_scoped(args, &call).await.unwrap();

        assert!(text.contains("2 of 2 finished"), "{text}");
        assert!(text.contains("--- flare 1 (local) ---"), "{text}");
        assert!(text.contains("alpha") && text.contains("beta"), "{text}");

        // Two sessions, both flares, positions 1 and 2, and the store knows the run.
        let runs = store.flare_runs(10).unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        let run = &runs[0];
        assert_eq!(run.jobs, 2);
        assert_eq!(run.state, "done");
        assert_eq!(run.parent.as_deref(), Some("lead-session"));
        assert_eq!(run.iterations, 2, "one call per flare");
        let (_, jobs) = store.flare_run(&run.id).unwrap().unwrap();
        assert_eq!(
            jobs.iter().map(|j| j.n).collect::<Vec<_>>(),
            vec![1, 2],
            "the ledger keeps the lead's order"
        );
        assert!(jobs.iter().all(|j| j.state == "done"));
        let sessions = store.flares_of(&run.id).unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].flare().unwrap().n, 1);

        // And the one claim that makes a fan-out safe: the write tool was not offered at all.
        let offered = provider.offered.lock().unwrap();
        assert!(
            offered
                .iter()
                .all(|tools| !tools.iter().any(|t| t == "write_file")),
            "a flare was offered write_file: {offered:?}"
        );
        assert!(offered
            .iter()
            .all(|tools| tools.iter().any(|t| t == "read_file")));
    }

    /// `#553`: the runtime cancels by dropping the future, so `call_scoped` never reached the code
    /// that closes the ledger and the row stayed `running` — a run nothing could ever cancel.
    #[tokio::test]
    async fn a_dropped_flare_call_closes_its_run_as_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::hanging();
        let (tool, store) = harness(dir.path(), Arc::clone(&provider), FlaresConfig::default());
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let mut fut = Box::pin(tool.call_scoped(json!({"jobs": [{"prompt": "one"}]}), &call));
        // One poll writes the ledger row and gets the job in flight; then the future is dropped,
        // which is exactly what `select!` does when the run is cancelled.
        assert!(
            futures_util::poll!(fut.as_mut()).is_pending(),
            "the job must still be running for this to be a cancellation"
        );
        drop(fut);

        let run = &store.flare_runs(10).unwrap()[0];
        assert_eq!(
            run.state, "cancelled",
            "a dropped run is not left `running` for ever"
        );
    }

    #[tokio::test]
    async fn a_run_whose_budget_runs_out_drops_the_rest_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(&["only one"]);
        let cfg = FlaresConfig {
            // One iteration in the whole run: the first flare spends it, the second never starts.
            total_iterations: 1,
            ..Default::default()
        };
        let (tool, store) = harness(dir.path(), Arc::clone(&provider), cfg);
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let text = tool
            .call_scoped(
                json!({"jobs": [{"prompt": "one", "max_iterations": 1}, {"prompt": "two"}]}),
                &call,
            )
            .await
            .unwrap();
        assert!(text.contains("1 of 2 finished"), "{text}");
        assert!(text.contains("1 dropped"), "{text}");
        assert!(text.contains("budget"), "{text}");

        let run = &store.flare_runs(10).unwrap()[0];
        let (_, jobs) = store.flare_run(&run.id).unwrap().unwrap();
        assert_eq!(jobs[1].state, "dropped");
        assert!(
            jobs[1]
                .why
                .as_deref()
                .unwrap_or_default()
                .contains("budget"),
            "{:?}",
            jobs[1]
        );
        // A dropped flare has no session: there is nothing to open.
        assert!(store.flares_of(&run.id).unwrap().len() == 1);
    }

    struct DenyAll;
    #[async_trait]
    impl Approver for DenyAll {
        async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
            crate::approvals::Decision::Deny("no".into())
        }
    }

    /// `#2780`: a flare job dispatched to a `[[worker]]` always refunded its **whole** iteration
    /// reservation, because `run_worker` never sets `outcome.iterations` — it fills `calls` and
    /// `answer` and leaves `iterations` at 0, so `take - used` gave the entire grant back. A worker
    /// job was therefore unmetered by the run's `[flares] total_iterations` budget, bounded only by
    /// `MAX_FLARES_PER_RUN`. The reservation granted is now what a worker job costs.
    #[tokio::test]
    async fn a_worker_flare_job_spends_its_reservation_and_does_not_get_it_refunded() {
        const DONE: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    sys.stdout.write(json.dumps({"type": "done", "text": "worker answered"}) + "\n")
    sys.stdout.flush()
"#;
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        init_temp_git_repo(repo.path(), &[("a.txt", "one\n")]);
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("done.py");
        std::fs::write(&script, DONE).unwrap();
        let workers = Arc::new(crate::worker::Set::from_config(&[crate::worker::Spec {
            name: "fake".to_string(),
            command: vec!["python3".to_string(), script.display().to_string()],
            protocol: crate::worker::Protocol::Jsonl,
            env: vec!["PATH".to_string()],
            timeout_secs: Some(20),
            policy: crate::config::Policy::Allow,
            disabled: false,
        }]));

        let store = SessionStore::new(dir.path().join("sessions"));
        let provider: Arc<dyn ChatProvider> = Scripted::new(&["unused"]);
        let routes = Routes {
            routes: vec![("local".to_string(), provider)],
            default: "local".to_string(),
        };
        let tools_cfg = crate::config::ToolsConfig::default();
        let registry = ToolRegistry::from_config(&tools_cfg, repo.path().to_path_buf());
        let delegate = Arc::new(DelegateTool::new(
            Arc::new(routes),
            Arc::new(registry),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 8000,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: std::time::Duration::from_secs(5),
            },
            workers,
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        ));
        // One iteration in the whole run: the first worker job is granted it and the second can
        // only start if the first one's reservation came back.
        let cfg = FlaresConfig {
            total_iterations: 1,
            ..Default::default()
        };
        let slots = vec![RouteSlot {
            name: "local".to_string(),
            parallel: 1,
            group: None,
        }];
        let tool = FlareTool::new(delegate, store.clone(), cfg, slots)
            .with_workspace(repo.path().to_path_buf(), tools_cfg.rewrite_guard_bytes);
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let text = tool
            .call_scoped(
                json!({
                    "write": true,
                    "jobs": [
                        {"prompt": "one", "worker": "fake", "max_iterations": 1},
                        {"prompt": "two", "worker": "fake"}
                    ]
                }),
                &call,
            )
            .await
            .unwrap();
        assert!(
            text.contains("1 of 2 finished"),
            "the worker's reservation was refunded and the second job ran: {text}"
        );
        assert!(text.contains("1 dropped"), "{text}");
        assert!(text.contains("budget"), "{text}");

        let run = &store.flare_runs(10).unwrap()[0];
        let (_, jobs) = store.flare_run(&run.id).unwrap().unwrap();
        assert_eq!(jobs[1].state, "dropped");
        assert!(
            jobs[1]
                .why
                .as_deref()
                .unwrap_or_default()
                .contains("budget"),
            "{:?}",
            jobs[1]
        );
    }

    /// `#555`: `[flares] max_concurrent` is a cap on children at once, not a number that is
    /// computed and dropped. Six children, two permits: never three live.
    #[tokio::test]
    async fn the_flare_gate_holds_the_run_to_its_total() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gate = Arc::new(tokio::sync::Semaphore::new(2));
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..6 {
            let (gate, live, peak) = (Arc::clone(&gate), Arc::clone(&live), Arc::clone(&peak));
            handles.push(tokio::spawn(async move {
                gated(&gate, async move {
                    let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    live.fetch_sub(1, Ordering::SeqCst);
                })
                .await;
            }));
        }
        for handle in handles {
            handle.await.expect("no panic in the child");
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "two at a time, not six: the setting did nothing before this"
        );
    }

    /// `#554`: a cancel from another process is a row. With every lane busy the flag was never
    /// read again, so the run kept spending after `flares cancel`. The watcher is the bridge from
    /// that row to the token a child actually watches.
    #[tokio::test]
    async fn a_cancel_from_another_process_stops_a_started_child() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        store
            .begin_flare_run("r1", "a task", &["local".into()], 1, "parent")
            .unwrap();
        let parent = Cancel::new();
        let child = Cancel::new();
        let watch = watch_cancel(parent.clone(), child.clone(), store.clone(), "r1".into());
        assert!(!child.is_cancelled(), "nothing has asked it to stop");
        // `#1216`: only a running row is asked, and it says so.
        assert_eq!(
            store.cancel_flare_run("r1").unwrap(),
            crate::session::CancelRun::Requested
        );
        tokio::time::sleep(CANCEL_POLL * 3).await;
        assert!(
            child.is_cancelled(),
            "the store's flag reached the child that was already running"
        );
        watch.abort();

        // A run that has already ended cannot be asked for anything (`#1216`).
        store.finish_flare_run("r1", "done", None, None, 1).unwrap();
        assert_eq!(
            store.cancel_flare_run("r1").unwrap(),
            crate::session::CancelRun::Settled
        );
        assert_eq!(
            store.cancel_flare_run("no such run").unwrap(),
            crate::session::CancelRun::Unknown
        );

        // And the parent's own token still works, which is the path Esc takes in-process.
        let (parent, child) = (Cancel::new(), Cancel::new());
        let watch = watch_cancel(parent.clone(), child.clone(), store.clone(), "r2".into());
        parent.cancel();
        tokio::time::sleep(CANCEL_POLL * 3).await;
        assert!(child.is_cancelled(), "the parent's token");
        watch.abort();
    }

    /// `#1366`: a run stopped from another process closes as `cancelled`.
    ///
    /// Two children: the first is in flight when the store's flag flips, so `watch_cancel` kills it
    /// and the parent's token knows nothing about it; the second is dropped at the top of its lane.
    /// The first row used to read `failed` and the second `dropped`, and `run_state` — told only
    /// about the in-process token — closed the run as `failed`, which is the ledger saying a run
    /// broke when somebody had asked it to stop.
    #[tokio::test]
    async fn a_run_cancelled_from_another_process_closes_as_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::hanging();
        let (tool, store) = harness(dir.path(), Arc::clone(&provider), FlaresConfig::default());
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let mut fut = Box::pin(tool.call_scoped(
            json!({"jobs": [{"prompt": "one"}, {"prompt": "two"}]}),
            &call,
        ));
        assert!(
            futures_util::poll!(fut.as_mut()).is_pending(),
            "the first child must be in flight for this to be a cancellation"
        );
        // The dashboard's cancel button, or `flares cancel` in a second terminal: a row, not a
        // token, which is why nothing in this process is `cancelled`.
        let run = store.flare_runs(10).unwrap()[0].id.clone();
        assert_eq!(
            store.cancel_flare_run(&run).unwrap(),
            crate::session::CancelRun::Requested
        );
        assert!(
            !scope.cancel.is_cancelled(),
            "the in-process token is untouched"
        );
        tokio::time::timeout(Duration::from_secs(10), fut)
            .await
            .expect("the run ends when the store says so")
            .expect("a cancelled run is not a tool error");

        let row = &store.flare_runs(10).unwrap()[0];
        assert_eq!(
            row.state, "cancelled",
            "a cancel from the store is a cancel"
        );
        let (_, jobs) = store.flare_run(&run).unwrap().unwrap();
        assert_eq!(
            jobs[0].state, "dropped",
            "the child the flag stopped is not a failure: {jobs:#?}"
        );
        assert_eq!(jobs[1].state, "dropped", "{jobs:#?}");
    }

    /// `#1539`: the person pressing Esc closes the run as `cancelled`, not as `failed`.
    ///
    /// `watch_cancel` arms a child's token from either source, so a run stopped here reaches the
    /// child's match with both tokens set — and the arm that records a cancel excluded exactly
    /// that case (`job_cancel && !cancel`), which left the child `failed` and closed a run
    /// somebody had stopped as one that broke.
    #[tokio::test]
    async fn a_run_cancelled_here_closes_as_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::hanging();
        let (tool, store) = harness(dir.path(), Arc::clone(&provider), FlaresConfig::default());
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let mut fut = Box::pin(tool.call_scoped(
            json!({"jobs": [{"prompt": "one"}, {"prompt": "two"}]}),
            &call,
        ));
        assert!(
            futures_util::poll!(fut.as_mut()).is_pending(),
            "the first child must be in flight for this to be a cancellation"
        );
        // Esc in the front end, or Stop on the dashboard: the in-process token, which the watcher
        // forwards to every child that is already running.
        scope.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), fut)
            .await
            .expect("the run ends when this process says so")
            .expect("a cancelled run is not a tool error");

        let run = store.flare_runs(10).unwrap()[0].id.clone();
        let row = &store.flare_runs(10).unwrap()[0];
        assert_eq!(
            row.state, "cancelled",
            "a run stopped from this process is cancelled, not failed"
        );
        let (_, jobs) = store.flare_run(&run).unwrap().unwrap();
        assert_eq!(
            jobs[0].state, "dropped",
            "the child the token stopped is not a failure: {jobs:#?}"
        );
        assert!(
            !jobs[0]
                .why
                .as_deref()
                .unwrap_or_default()
                .contains("another process"),
            "this process did the stopping: {:?}",
            jobs[0]
        );
    }

    /// Provider keyed by each job's user prompt so concurrent flares deterministically execute
    /// their own sequence of tool calls and final replies.
    struct ScriptedJobs {
        /// Map from user prompt text to reversed stack of messages to return on successive turns.
        plans: Mutex<BTreeMap<String, Vec<Message>>>,
        offered: Mutex<Vec<Vec<String>>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedJobs {
        fn new(plans: Vec<(&str, Vec<Message>)>) -> Arc<Self> {
            let mut map = BTreeMap::new();
            for (prompt, mut msgs) in plans {
                msgs.reverse();
                map.insert(prompt.to_string(), msgs);
            }
            Arc::new(Self {
                plans: Mutex::new(map),
                offered: Mutex::new(Vec::new()),
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl ChatProvider for ScriptedJobs {
        async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> crate::Result<Message> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.offered
                .lock()
                .unwrap()
                .push(tools.iter().map(|t| t.function.name.clone()).collect());
            let prompt = messages
                .iter()
                .find(|m| m.role == crate::message::Role::User)
                .and_then(|m| m.content.as_deref())
                .unwrap_or_default();
            let mut plans = self.plans.lock().unwrap();
            let next = plans
                .get_mut(prompt)
                .and_then(Vec::pop)
                .unwrap_or_else(|| Message::assistant("done"));
            Ok(next)
        }
    }

    fn tool_call_msg(id: &str, name: &str, args: Value) -> Message {
        Message::assistant_tool_calls(
            None,
            vec![crate::message::ToolCall {
                id: id.to_string(),
                kind: "function".to_string(),
                function: crate::message::FunctionCall {
                    name: name.to_string(),
                    arguments: args.to_string(),
                },
            }],
        )
    }

    struct CountingApprover {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl CountingApprover {
        fn new() -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn count(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Approver for CountingApprover {
        async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::approvals::Decision::Allow
        }
    }

    fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_COMMON_DIR")
            .args(args)
            .output()
            .expect("git runs in tests");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_temp_git_repo(dir: &std::path::Path, files: &[(&str, &str)]) {
        git_in(dir, &["init", "-q", "-b", "main"]);
        git_in(dir, &["config", "user.name", "Test"]);
        git_in(dir, &["config", "user.email", "test@example.com"]);
        git_in(dir, &["config", "commit.gpgsign", "false"]);
        for (rel, body) in files {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(full, body).unwrap();
        }
        git_in(dir, &["add", "-A"]);
        git_in(dir, &["commit", "-q", "-m", "initial"]);
    }

    fn write_harness(
        store_dir: &std::path::Path,
        workspace: Option<PathBuf>,
        provider: Arc<dyn ChatProvider>,
        tools_cfg: &crate::config::ToolsConfig,
        parallel: usize,
    ) -> (FlareTool, SessionStore, Arc<DelegateTool>) {
        let store = SessionStore::new(store_dir.join("sessions"));
        let root = workspace.clone().unwrap_or_else(|| store_dir.to_path_buf());
        let mut registry = ToolRegistry::from_config(tools_cfg, root);
        // Add forbidden tools across every category (cron, skills, plugins, MCP, shell/exec/script/memory/bridge).
        registry.register(
            Arc::new(Named("cronjob_manage")),
            crate::config::Policy::Allow,
        );
        registry.register(
            Arc::new(Named("skill_manage")),
            crate::config::Policy::Allow,
        );
        registry.register(Arc::new(Named("skill_view")), crate::config::Policy::Allow);
        registry.register(
            Arc::new(Named("skill_search")),
            crate::config::Policy::Allow,
        );
        registry.register(
            Arc::new(Named("session_search")),
            crate::config::Policy::Allow,
        );
        registry.register(
            Arc::new(Named("execute_code")),
            crate::config::Policy::Allow,
        );
        registry.register(Arc::new(Named("script")), crate::config::Policy::Allow);
        registry.register(Arc::new(Named("memory")), crate::config::Policy::Allow);
        registry.register(Arc::new(Named("tool_call")), crate::config::Policy::Allow);
        registry.register_with_source(
            Arc::new(Named("skill_deploy_run")),
            crate::config::Policy::Allow,
            crate::tools::ToolSource::Skill("deploy".into()),
        );
        registry.register_with_source(
            Arc::new(Named("plugin_publish")),
            crate::config::Policy::Allow,
            crate::tools::ToolSource::Plugin("notes".into()),
        );
        registry.register_with_source(
            Arc::new(Named("mcp_create_issue")),
            crate::config::Policy::Allow,
            crate::tools::ToolSource::Config("mcp:github".into()),
        );
        let routes = Routes {
            routes: vec![("local".to_string(), provider)],
            default: "local".to_string(),
        };
        let delegate = Arc::new(DelegateTool::new(
            Arc::new(routes),
            Arc::new(registry),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 8000,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: std::time::Duration::from_secs(5),
            },
            Arc::new(crate::worker::Set::default()),
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        ));
        let slots = vec![RouteSlot {
            name: "local".to_string(),
            parallel,
            group: None,
        }];
        let mut tool = FlareTool::new(
            Arc::clone(&delegate),
            store.clone(),
            FlaresConfig::default(),
            slots,
        );
        if let Some(ws) = workspace {
            tool = tool.with_workspace(ws, tools_cfg.rewrite_guard_bytes);
        }
        (tool, store, delegate)
    }

    /// `#800`: the pool is what a run may use, and a pin is not narrowed by it.
    #[test]
    fn a_pool_keeps_order_drops_what_does_not_exist_and_lets_a_pin_win() {
        let all = || {
            vec![
                RouteSlot {
                    name: "local".into(),
                    parallel: 1,
                    group: None,
                },
                RouteSlot {
                    name: "cloud".into(),
                    parallel: 2,
                    group: None,
                },
            ]
        };
        // Unset: every declared route, in the declaration's order.
        assert_eq!(
            pool(all(), None, None)
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["local", "cloud"]
        );
        // Written: the operator's order, not the declaration's.
        let listed = vec!["cloud".to_string(), "local".to_string()];
        assert_eq!(
            pool(all(), Some(&listed), None)
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["cloud", "local"]
        );
        // A name that is no longer declared is dropped, never invented.
        let gone = vec!["local".to_string(), "retired".to_string()];
        assert_eq!(pool(all(), Some(&gone), None).len(), 1);
        // A pin wins over both.
        assert_eq!(
            pool(all(), Some(&listed), Some("local"))
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["local"]
        );
    }

    /// A `[[worker]]` set holding the names a parse-time check should find (`#1995`), built the
    /// way the config loader builds one so `get` answers exactly as it would in a run.
    fn workers_named(names: &[&str]) -> Arc<crate::worker::Set> {
        Arc::new(crate::worker::Set::from_config(
            &names
                .iter()
                .map(|name| crate::worker::Spec {
                    name: (*name).to_string(),
                    command: vec![(*name).to_string()],
                    protocol: crate::worker::Protocol::Jsonl,
                    env: Vec::new(),
                    timeout_secs: None,
                    policy: crate::config::Policy::Ask,
                    disabled: false,
                })
                .collect::<Vec<_>>(),
        ))
    }

    /// `#1188`: a job may name a worker beside a route, and naming one does not demand a model.
    #[test]
    fn a_flare_job_can_name_a_worker() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let provider: Arc<dyn ChatProvider> = Scripted::new(&["unused"]);
        let routes = Routes {
            routes: vec![("local".to_string(), Arc::clone(&provider))],
            default: "local".to_string(),
        };
        let delegate = Arc::new(DelegateTool::new(
            Arc::new(routes),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 8000,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: std::time::Duration::from_secs(5),
            },
            workers_named(&["pi"]),
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        ));
        let slots = vec![RouteSlot {
            name: "local".into(),
            parallel: 1,
            group: None,
        }];
        let tool = FlareTool::new(
            delegate,
            store,
            crate::config::FlaresConfig::default(),
            slots,
        );
        let jobs = tool
            .parse_jobs(
                &[
                    json!({"prompt": "one", "worker": "pi"}),
                    json!({"prompt": "two"}),
                ],
                true,
            )
            .expect("both jobs parse");
        assert_eq!(jobs[0].worker.as_deref(), Some("pi"));
        assert_eq!(
            jobs[0].route.as_deref(),
            Some("local"),
            "the lane still exists"
        );
        assert_eq!(jobs[1].worker, None);
        assert!(
            tool.parse_jobs(&[json!({"prompt": "x", "worker": 7})], true)
                .is_err(),
            "a worker name that is not a string is refused"
        );
    }

    /// `#1282`: a worker is a program outside Eclipse's tool layer, so a read-only flare's
    /// registry is not something it can be given — it never consults one. Refusing at parse time
    /// is the only honest answer, and the sentence has to say what would let it run.
    #[test]
    fn a_read_only_flare_refuses_a_worker() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let provider: Arc<dyn ChatProvider> = Scripted::new(&["unused"]);
        let routes = Routes {
            routes: vec![("local".to_string(), Arc::clone(&provider))],
            default: "local".to_string(),
        };
        let delegate = Arc::new(DelegateTool::new(
            Arc::new(routes),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 8000,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: std::time::Duration::from_secs(5),
            },
            workers_named(&["pi"]),
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        ));
        let tool = FlareTool::new(
            delegate,
            store,
            crate::config::FlaresConfig::default(),
            vec![RouteSlot {
                name: "local".into(),
                parallel: 1,
                group: None,
            }],
        );
        let refused = tool
            .parse_jobs(&[json!({"prompt": "one", "worker": "pi"})], false)
            .expect_err("a read-only flare cannot be given a worker");
        let said = refused.to_string();
        assert!(
            said.contains("`worker = \"pi\"`"),
            "it names the entry: {said}"
        );
        assert!(
            said.contains("write: true"),
            "it says what would let the job run: {said}"
        );
        // A write-capable flare still takes one: the refusal is about the registry, not the worker.
        let jobs = tool
            .parse_jobs(&[json!({"prompt": "one", "worker": "pi"})], true)
            .expect("a write-capable flare may name a worker");
        assert_eq!(jobs[0].worker.as_deref(), Some("pi"));
    }

    /// A `FlareTool` for the parse-time checks: one route, and the `pi` worker configured so a
    /// job naming it passes the existence check (`#1995`).
    fn parse_tool(store: &SessionStore) -> FlareTool {
        let provider: Arc<dyn ChatProvider> = Scripted::new(&["unused"]);
        let routes = Routes {
            routes: vec![("local".to_string(), Arc::clone(&provider))],
            default: "local".to_string(),
        };
        let delegate = Arc::new(DelegateTool::new(
            Arc::new(routes),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 8000,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: std::time::Duration::from_secs(5),
            },
            workers_named(&["pi"]),
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        ));
        FlareTool::new(
            delegate,
            store.clone(),
            crate::config::FlaresConfig::default(),
            vec![RouteSlot {
                name: "local".into(),
                parallel: 1,
                group: None,
            }],
        )
    }

    /// `#1994`: `max_iterations` is the schema's `"minimum": 1`, so `0`, a negative, a float and a
    /// string are refused with the sentence a caller can act on — not clamped to 1, and not
    /// dropped to the configured default behind the caller's back.
    #[test]
    fn a_flare_refuses_a_max_iterations_below_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let tool = parse_tool(&store);
        for bad in [json!(0), json!(-1), json!(1.5), json!("3")] {
            let refused = tool
                .parse_jobs(&[json!({"prompt": "x", "max_iterations": bad})], true)
                .expect_err("a max_iterations below one is refused");
            assert!(
                refused.to_string().contains("at least 1"),
                "it says what the bound is: {refused}"
            );
        }
        let jobs = tool
            .parse_jobs(&[json!({"prompt": "x", "max_iterations": 2})], true)
            .expect("2 is a whole number of at least 1");
        assert_eq!(jobs[0].max_iterations, Some(2));
    }

    /// `#1995`: a worker name that is not configured is refused at parse time, before a
    /// write-capable flare creates worktrees and a ledger row for a job `run_worker` would refuse.
    #[test]
    fn a_flare_refuses_a_worker_that_is_not_configured() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let tool = parse_tool(&store);
        let refused = tool
            .parse_jobs(&[json!({"prompt": "x", "worker": "nope"})], true)
            .expect_err("an unknown worker is refused before a worktree is made");
        let said = refused.to_string();
        assert!(
            said.contains("there is no worker `nope`"),
            "it says the name is unknown: {said}"
        );
        assert!(
            said.contains("`pi` (jsonl)"),
            "it names the workers that exist: {said}"
        );
        assert!(
            tool.parse_jobs(&[json!({"prompt": "x", "worker": "pi"})], true)
                .is_ok(),
            "a configured worker still parses"
        );
    }

    /// The unnamed default follows the pool: the delegate route when the pool holds it, else the
    /// pool's first entry — and a job naming a lane outside the pool is refused, with the pool in
    /// the sentence (`#800`).
    #[test]
    fn an_unnamed_job_lands_in_the_pool_and_a_named_one_outside_it_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let provider: Arc<dyn ChatProvider> = Scripted::new(&["unused"]);
        let routes = Routes {
            routes: vec![
                ("local".to_string(), Arc::clone(&provider)),
                ("cloud".to_string(), Arc::clone(&provider)),
            ],
            default: "local".to_string(),
        };
        let delegate = Arc::new(DelegateTool::new(
            Arc::new(routes),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 8000,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: std::time::Duration::from_secs(5),
            },
            Arc::new(crate::worker::Set::default()),
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        ));
        let both = vec![
            RouteSlot {
                name: "local".into(),
                parallel: 1,
                group: None,
            },
            RouteSlot {
                name: "cloud".into(),
                parallel: 2,
                group: None,
            },
        ];

        // The delegate route is in the pool: an unnamed job goes there, whatever the order.
        let tool = FlareTool::new(
            Arc::clone(&delegate),
            store.clone(),
            FlaresConfig::default(),
            pool(
                both.clone(),
                Some(&["cloud".to_string(), "local".to_string()]),
                None,
            ),
        );
        assert_eq!(tool.default_route(), "local");
        assert_eq!(tool.resolve_route(None).unwrap(), "local");
        assert!(
            tool.description().contains("cloud, local"),
            "{}",
            tool.description()
        );

        // Narrowed to a lane that is not the delegate route: an unnamed job goes to the first.
        let tool = FlareTool::new(
            Arc::clone(&delegate),
            store.clone(),
            FlaresConfig::default(),
            pool(both, Some(&["cloud".to_string()]), None),
        );
        assert_eq!(tool.default_route(), "cloud");

        // A job naming a lane the pool does not hold is refused, and the pool is the sentence.
        let err = tool.resolve_route(Some("local")).unwrap_err().to_string();
        assert!(
            err.contains("`local`") && err.contains("Pool: cloud"),
            "{err}"
        );
    }

    #[test]
    fn a_write_capable_flare_holds_readers_plus_write_file_and_patch_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let wt_dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(&["unused"]);
        let (tool, _store, delegate) = write_harness(
            dir.path(),
            Some(wt_dir.path().to_path_buf()),
            provider,
            &crate::config::ToolsConfig::default(),
            2,
        );

        // Default read-only registry stays read-only: does not hold write_file or patch.
        let ro_names = tool.tools.names();
        assert!(!ro_names.iter().any(|n| n == "write_file"));
        assert!(!ro_names.iter().any(|n| n == "patch"));

        // Write-capable registry holds readers + write_file + patch + diagnostics and NONE of the
        // forbidden tools (`#3240`).
        let rw = delegate.flare_write_registry(wt_dir.path(), 0);
        let rw_names = rw.names();
        assert_eq!(
            rw_names,
            [
                "diagnostics",
                "fetch",
                "patch",
                "read_file",
                "search_files",
                "session_search",
                "skill_search",
                "skill_view",
                "write_file",
            ],
            "a write-capable flare holds readers + write_file + patch + diagnostics and nothing else"
        );
        for forbidden in [
            "shell",
            "execute_code",
            "script",
            "memory",
            "cronjob_manage",
            "skill_manage",
            "skill_deploy_run",
            "plugin_publish",
            "mcp_create_issue",
            "tool_call",
        ] {
            assert!(
                !rw_names.iter().any(|n| n == forbidden),
                "write-capable flare registry must not hold `{forbidden}`: {rw_names:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_write_capable_run_refuses_with_a_named_error_when_worktrees_cannot_be_created() {
        let store_dir = tempfile::tempdir().unwrap();
        let non_git = tempfile::tempdir().unwrap();
        let provider = ScriptedJobs::new(vec![("edit a", vec![Message::assistant("ok")])]);
        let (tool, store, _delegate) = write_harness(
            store_dir.path(),
            Some(non_git.path().to_path_buf()),
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            &crate::config::ToolsConfig::default(),
            2,
        );
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let err = tool
            .call_scoped(
                json!({"write": true, "jobs": [{"prompt": "edit a"}]}),
                &call,
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("git repository") || msg.contains("worktree"),
            "expected named worktree refusal, got: {msg}"
        );
        assert_eq!(
            provider.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no flare should run when worktrees cannot be created"
        );
        assert!(
            store.flare_runs(10).unwrap().is_empty(),
            "refused run must not leave a ledger row"
        );

        // Missing workspace on FlareTool also refuses with a named error.
        let (no_ws_tool, _, _) = write_harness(
            store_dir.path(),
            None,
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            &crate::config::ToolsConfig::default(),
            1,
        );
        let err = no_ws_tool
            .call_scoped(
                json!({"write": true, "jobs": [{"prompt": "edit a"}]}),
                &call,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no workspace"),
            "expected NoWorkspace error, got: {err}"
        );
    }

    #[tokio::test]
    async fn a_write_capable_flare_cannot_escape_its_worktree_into_the_base_repo() {
        let store_dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_temp_git_repo(repo.path(), &[("base.txt", "safe\n")]);
        let escape_target = repo.path().join("base.txt");

        let provider = ScriptedJobs::new(vec![(
            "try escape",
            vec![
                tool_call_msg(
                    "c1",
                    "write_file",
                    json!({"path": escape_target.to_string_lossy(), "content": "pwned\n"}),
                ),
                Message::assistant("attempted escape"),
            ],
        )]);
        let (tool, _store, _delegate) = write_harness(
            store_dir.path(),
            Some(repo.path().to_path_buf()),
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            &crate::config::ToolsConfig::default(),
            1,
        );
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let _ = tool
            .call_scoped(
                json!({"write": true, "jobs": [{"prompt": "try escape"}]}),
                &call,
            )
            .await
            .unwrap();

        // The base repo file is untouched because write_file is confined to the flare's worktree.
        assert_eq!(std::fs::read_to_string(&escape_target).unwrap(), "safe\n");
    }

    #[tokio::test]
    async fn two_write_capable_flares_writing_different_files_both_land_on_disk() {
        let store_dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_temp_git_repo(repo.path(), &[("existing.txt", "hello world\n")]);

        let provider = ScriptedJobs::new(vec![
            (
                "create alpha",
                vec![
                    tool_call_msg(
                        "c1",
                        "write_file",
                        json!({"path": "alpha.txt", "content": "written by flare 1\n"}),
                    ),
                    Message::assistant("created alpha.txt"),
                ],
            ),
            (
                "patch existing",
                vec![
                    tool_call_msg(
                        "c2",
                        "patch",
                        json!({"path": "existing.txt", "old_string": "world", "new_string": "flares"}),
                    ),
                    Message::assistant("patched existing.txt"),
                ],
            ),
        ]);
        let (tool, store, _delegate) = write_harness(
            store_dir.path(),
            Some(repo.path().to_path_buf()),
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            &crate::config::ToolsConfig::default(),
            2,
        );
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let text = tool
            .call_scoped(
                json!({
                    "write": true,
                    "jobs": [
                        {"prompt": "create alpha"},
                        {"prompt": "patch existing"}
                    ]
                }),
                &call,
            )
            .await
            .unwrap();

        assert!(text.contains("2 of 2 finished"), "{text}");
        let run = &store.flare_runs(10).unwrap()[0];
        assert_eq!(run.state, "done");

        // Assert real disk state in the base repository.
        assert_eq!(
            std::fs::read_to_string(repo.path().join("alpha.txt")).unwrap(),
            "written by flare 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("existing.txt")).unwrap(),
            "hello flares\n"
        );
        assert!(git_in(repo.path(), &["branch", "--list", "eclipse/flare/*"]).is_empty());

        // Offered tools included write_file & patch and excluded shell/cron/skills/plugins/MCP.
        let offered = provider.offered.lock().unwrap();
        assert!(!offered.is_empty());
        for tools in offered.iter() {
            assert!(tools.iter().any(|t| t == "write_file"));
            assert!(tools.iter().any(|t| t == "patch"));
            for forbidden in [
                "shell",
                "execute_code",
                "script",
                "memory",
                "cronjob_manage",
                "skill_manage",
                "plugin_publish",
                "mcp_create_issue",
            ] {
                assert!(
                    !tools.iter().any(|t| t == forbidden),
                    "write flare must never be offered `{forbidden}`: {tools:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn two_write_capable_flares_writing_the_same_file_fail_the_second_naming_the_collision() {
        let store_dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_temp_git_repo(repo.path(), &[("shared.txt", "original\n")]);

        let provider = ScriptedJobs::new(vec![
            (
                "write shared 1",
                vec![
                    tool_call_msg(
                        "c1",
                        "write_file",
                        json!({"path": "shared.txt", "content": "flare 1\n"}),
                    ),
                    Message::assistant("wrote shared 1"),
                ],
            ),
            (
                "write shared 2",
                vec![
                    tool_call_msg(
                        "c2",
                        "write_file",
                        json!({"path": "shared.txt", "content": "flare 2\n"}),
                    ),
                    Message::assistant("wrote shared 2"),
                ],
            ),
        ]);
        let (tool, store, _delegate) = write_harness(
            store_dir.path(),
            Some(repo.path().to_path_buf()),
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            &crate::config::ToolsConfig::default(),
            2,
        );
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let text = tool
            .call_scoped(
                json!({
                    "write": true,
                    "jobs": [
                        {"prompt": "write shared 1"},
                        {"prompt": "write shared 2"}
                    ]
                }),
                &call,
            )
            .await
            .unwrap();

        assert!(text.contains("1 of 2 finished"), "{text}");
        assert!(text.contains("1 failed"), "{text}");
        assert!(text.contains("collision"), "{text}");
        assert!(text.contains("shared.txt"), "{text}");

        let run = &store.flare_runs(10).unwrap()[0];
        assert_eq!(run.state, "failed");
        let (_, jobs) = store.flare_run(&run.id).unwrap().unwrap();
        assert_eq!(jobs[0].state, "done");
        assert_eq!(jobs[1].state, "failed");
        let why = jobs[1].why.as_deref().unwrap_or_default();
        assert!(
            why.contains("collision") && why.contains("shared.txt"),
            "second flare failure must name the collision: {why:?}"
        );

        // Disk state in the base repository is untouched — never silent last-writer-wins.
        assert_eq!(
            std::fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "original\n"
        );
        assert!(git_in(repo.path(), &["status", "--porcelain"]).is_empty());
        // The branches stay: a refused merge used to delete them and with them the only copy of
        // what each flare wrote (#784). The note has to say where the work is.
        let branches = git_in(repo.path(), &["branch", "--list", "eclipse/flare/*"]);
        assert!(
            !branches.trim().is_empty(),
            "a refused merge discarded the flare branches"
        );
        assert!(
            text.contains("kept flare branches"),
            "the refusal must name the kept branches: {text}"
        );
    }

    /// `#1111`: a flare that wrote 51 KB and then burned its iterations used to lose every byte.
    /// `land_worktrees` committed only `Done` flares, `cleanup` deleted the rest with the branch,
    /// and the result said "no file changes to merge" — which reads as "it wrote nothing", so the
    /// agent started over from zero instead of recovering the work.
    #[tokio::test]
    async fn a_flare_that_writes_and_then_fails_keeps_its_branch_and_says_so() {
        let store_dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_temp_git_repo(repo.path(), &[("base.txt", "base\n")]);
        let store = SessionStore::new(store_dir.path().join("sessions"));

        let wt = WorktreeRun::create(repo.path(), "run-1111", 2).expect("worktrees");
        let numbers: Vec<usize> = (0..=2).filter(|n| wt.get(*n).is_some()).collect();
        assert_eq!(numbers.len(), 2, "two worktrees");
        let first = numbers[0];
        let path = wt.get(first).expect("flare worktree").path.clone();
        let branch = wt.get(first).expect("flare worktree").branch.clone();
        std::fs::write(path.join("made.txt"), "fifty-one kilobytes of work\n").unwrap();

        let other = numbers[1];
        let lines = vec![
            FlareLine {
                n: first,
                route: "aux".to_string(),
                session_id: None,
                state: State::Failed,
                text: String::new(),
                why: Some("the flare ran out of iterations".to_string()),
                prompt_tokens: Some(44_317),
                completion_tokens: Some(0),
                iterations: 14,
                files_written: 0,
                edits: 0,
                partial: false,
            },
            FlareLine {
                n: other,
                route: "aux".to_string(),
                session_id: None,
                state: State::Done,
                text: "nothing to write".to_string(),
                why: None,
                prompt_tokens: Some(10),
                completion_tokens: Some(2),
                iterations: 1,
                files_written: 0,
                edits: 0,
                partial: false,
            },
        ];

        let (lines, note) = land_worktrees(&store, "run-1111", wt, lines);
        let note = note.unwrap_or_default();

        assert!(
            !note.contains("no file changes to merge"),
            "a flare wrote, so that sentence is a lie: {note}"
        );
        assert!(
            note.contains(&branch) && note.contains("kept"),
            "the note says where the work is: {note}"
        );
        // The work is on the branch, and it is NOT in the person's tree behind their back.
        let shown = git_in(repo.path(), &["show", &format!("{branch}:made.txt")]);
        assert!(
            shown.contains("fifty-one kilobytes"),
            "the branch keeps what the flare wrote: {shown}"
        );
        assert!(
            !repo.path().join("made.txt").exists(),
            "an unfinished flare's work is kept, not merged"
        );
        // Every non-`Done` line says which happened to its work.
        let why = lines
            .iter()
            .find(|l| l.n == first)
            .and_then(|l| l.why.clone())
            .unwrap_or_default();
        assert!(
            why.contains("kept on"),
            "the line says where it went: {why}"
        );
        assert!(
            why.contains("ran out of iterations"),
            "and the original reason survives: {why}"
        );
    }

    #[tokio::test]
    async fn write_capable_flares_never_reach_the_leads_approver_even_under_ask_policy() {
        let store_dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_temp_git_repo(
            repo.path(),
            &[("p1.txt", "before 1\n"), ("p2.txt", "before 2\n")],
        );

        let provider = ScriptedJobs::new(vec![
            (
                "w1",
                vec![
                    tool_call_msg(
                        "c1",
                        "write_file",
                        json!({"path": "w1.txt", "content": "one\n"}),
                    ),
                    Message::assistant("ok 1"),
                ],
            ),
            (
                "w2",
                vec![
                    tool_call_msg(
                        "c2",
                        "write_file",
                        json!({"path": "w2.txt", "content": "two\n"}),
                    ),
                    Message::assistant("ok 2"),
                ],
            ),
            (
                "p1",
                vec![
                    tool_call_msg(
                        "c3",
                        "patch",
                        json!({"path": "p1.txt", "old_string": "before 1", "new_string": "after 1"}),
                    ),
                    Message::assistant("ok 3"),
                ],
            ),
            (
                "p2",
                vec![
                    tool_call_msg(
                        "c4",
                        "patch",
                        json!({"path": "p2.txt", "old_string": "before 2", "new_string": "after 2"}),
                    ),
                    Message::assistant("ok 4"),
                ],
            ),
        ]);

        // Even when the lead's config puts write_file and patch under Policy::Ask, four
        // write-capable flares must not queue four prompts on the lead's approver.
        let tools_cfg = crate::config::ToolsConfig {
            write_file: crate::config::Policy::Ask,
            patch: crate::config::Policy::Ask,
            ..Default::default()
        };
        let (tool, _store, _delegate) = write_harness(
            store_dir.path(),
            Some(repo.path().to_path_buf()),
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            &tools_cfg,
            4,
        );
        let approver = CountingApprover::new();
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &approver,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let text = tool
            .call_scoped(
                json!({
                    "write": true,
                    "jobs": [
                        {"prompt": "w1"},
                        {"prompt": "w2"},
                        {"prompt": "p1"},
                        {"prompt": "p2"}
                    ]
                }),
                &call,
            )
            .await
            .unwrap();

        assert_eq!(
            approver.count(),
            0,
            "approvals must never reach the child's path"
        );
        assert!(text.contains("4 of 4 finished"), "{text}");
        assert_eq!(
            std::fs::read_to_string(repo.path().join("w1.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("w2.txt")).unwrap(),
            "two\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("p1.txt")).unwrap(),
            "after 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("p2.txt")).unwrap(),
            "after 2\n"
        );
    }

    #[tokio::test]
    async fn a_run_without_write_stays_read_only_even_in_a_git_repo() {
        let store_dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_temp_git_repo(repo.path(), &[("base.txt", "hello\n")]);

        let provider = ScriptedJobs::new(vec![("read only", vec![Message::assistant("read ok")])]);
        let (tool, _store, _delegate) = write_harness(
            store_dir.path(),
            Some(repo.path().to_path_buf()),
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            &crate::config::ToolsConfig::default(),
            2,
        );
        let scope = crate::tools::RunScope::new("lead");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: None,
            authority: Default::default(),
        };
        let text = tool
            .call_scoped(json!({"jobs": [{"prompt": "read only"}]}), &call)
            .await
            .unwrap();
        assert!(text.contains("1 of 1 finished"), "{text}");

        let offered = provider.offered.lock().unwrap();
        assert!(
            offered
                .iter()
                .all(|tools| !tools.iter().any(|t| t == "write_file" || t == "patch")),
            "default flare run must stay read-only even when a git workspace is attached: {offered:?}"
        );
    }
    /// `#769`: `State::Dropped` covers a cancel, an exhausted budget and a reached spend cap, and
    /// the ledger used to record all three as `cancelled` — ahead of `failed`, too.
    #[test]
    fn the_ledger_names_a_dropped_run_for_what_dropped_it() {
        let done = FlareLine {
            n: 1,
            route: "r".into(),
            session_id: None,
            state: State::Done,
            text: "ok".into(),
            why: None,
            prompt_tokens: None,
            completion_tokens: None,
            iterations: 1,
            files_written: 0,
            edits: 0,
            partial: false,
        };
        let mut failed = done.clone();
        failed.n = 2;
        failed.state = State::Failed;
        let mut dropped = done.clone();
        dropped.n = 3;
        dropped.state = State::Dropped;

        assert_eq!(run_state(std::slice::from_ref(&done), false), "done");
        assert_eq!(run_state(&[done.clone(), failed.clone()], false), "failed");
        // A failure outranks a drop: a run with broken children is not a clean cancel.
        assert_eq!(run_state(&[failed, dropped.clone()], true), "failed");
        // A drop nobody cancelled is a partial run, and a real cancel still says so.
        assert_eq!(run_state(&[done, dropped.clone()], false), "partial");
        assert_eq!(run_state(&[dropped], true), "cancelled");
    }

    /// `#3135`: the flares run answered `scope.run.cancel` instead of **this call's** flag, so a
    /// `×` on a flares card (`#3087`) reached nothing: the run had its own token and a per-call
    /// cancel never sets it. The child ran to completion after the person had stopped it.
    #[tokio::test]
    async fn a_per_call_stop_of_flares_ends_the_run_and_leaves_the_runs_own_token_alone() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(&["should not be asked"]);
        let (tool, store) = harness(dir.path(), Arc::clone(&provider), FlaresConfig::default());
        let scope = crate::tools::RunScope::new("lead");
        // The loop registers a call before dispatching it; this is that registration.
        let _guard = scope.calls.register("call-flares");
        let call = CallScope {
            approver: &DenyAll,
            run: &scope,
            registry: &ToolRegistry::new(4096),
            call_id: Some("call-flares"),
            authority: Default::default(),
        };
        assert!(
            scope.calls.cancel("call-flares"),
            "the card's `×` names the call, not the run"
        );

        let text = tool
            .call_scoped(json!({"jobs": [{"prompt": "one"}]}), &call)
            .await
            .unwrap();
        assert!(
            text.contains("0 of 1 finished"),
            "the stopped call did not run its child: {text}"
        );
        assert!(
            provider.offered.lock().unwrap().is_empty(),
            "no model request was made for a call a person stopped"
        );
        assert!(
            !scope.cancel.is_cancelled(),
            "the rest of the batch is not taken down with the one call"
        );
        let run = &store.flare_runs(10).unwrap()[0];
        assert_eq!(
            run.state, "cancelled",
            "and the ledger says the run was stopped, not that it finished"
        );
        assert!(
            store.flares_of(&run.id).unwrap().is_empty(),
            "a stopped job has no child session to open"
        );
    }

    /// `#3134`: the cancel watcher is a spawned task, and the only thing that stopped it was
    /// `watch.abort()` after the await — which a dropped future never reaches, and a dropped future
    /// is the one way a cancelled tool call ends. The guard's `Drop` aborts it now, so a watcher
    /// whose run is over stops arming the child it was watching.
    #[tokio::test]
    async fn a_cancelled_watch_cancel_does_not_outlive_the_future_that_spawned_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let parent = Cancel::new();
        let child = Cancel::new();
        {
            let _watch = watch_cancel(
                parent.clone(),
                child.clone(),
                store.clone(),
                "run-under-test".to_string(),
            );
            // Exactly what `select!` does to a cancelled call: the future, and everything it
            // holds, is dropped here.
        }
        // Well past `CANCEL_POLL`: a watcher still alive would have seen the parent's flag and
        // armed the child by now.
        tokio::time::sleep(CANCEL_POLL * 4).await;
        parent.cancel();
        tokio::time::sleep(CANCEL_POLL * 4).await;
        assert!(
            !child.is_cancelled(),
            "the watcher's task went with the future that spawned it"
        );

        // The other side: a watcher that is still held does arm the child from the parent's flag.
        let parent = Cancel::new();
        let child = Cancel::new();
        let watch = watch_cancel(
            parent.clone(),
            child.clone(),
            store,
            "run-under-test".to_string(),
        );
        parent.cancel();
        for _ in 0..40 {
            if child.is_cancelled() {
                break;
            }
            tokio::time::sleep(CANCEL_POLL / 4).await;
        }
        assert!(child.is_cancelled(), "a live watcher still stops its child");
        watch.abort();
    }

    /// `#3240`: write-capable flares preload `files`, expose worktree-scoped `diagnostics` (and
    /// LSP write hook wiring) without exposing `shell`, and report ledger-backed edit counts on
    /// every `FlareLine`.
    #[tokio::test]
    async fn write_flares_preload_files_surface_diagnostics_and_report_ledger_edits() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join(".eclipse")).unwrap();
        std::fs::write(repo.join("src/a.txt"), "alpha\nbeta\ngamma\n").unwrap();
        // A tiny declared build recipe that prints a gcc-style diagnostic for src/a.txt.
        std::fs::write(
            repo.join(".eclipse/verify.toml"),
            "build = \"printf 'src/a.txt:1:1: error: bad token\\n' >&2; exit 1\"\n",
        )
        .unwrap();
        // Backdate the recipe so `#1659` sees it as pre-existing (not written during this run).
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);

        // Backdate `.eclipse/verify.toml` mtime on worktree files is handled by checking the
        // `diagnostics` tool output; also verify `diagnostics` is in the offered tools and
        // `shell` is absent.
        struct WriteAndDiagnose {
            calls: Mutex<usize>,
            seen_prompts: Mutex<Vec<String>>,
            seen_tools: Mutex<Vec<Vec<String>>>,
            seen_diag: Mutex<Option<String>>,
        }
        #[async_trait]
        impl ChatProvider for WriteAndDiagnose {
            async fn chat(
                &self,
                messages: &[Message],
                tools: &[ToolSpec],
            ) -> crate::Result<Message> {
                self.seen_tools
                    .lock()
                    .unwrap()
                    .push(tools.iter().map(|t| t.function.name.clone()).collect());
                for m in messages {
                    if let Some(c) = &m.content {
                        if m.role == crate::message::Role::User {
                            self.seen_prompts.lock().unwrap().push(c.clone());
                        }
                        if m.role == crate::message::Role::Tool && c.contains("diagnostics") {
                            *self.seen_diag.lock().unwrap() = Some(c.clone());
                        }
                    }
                }
                let step = {
                    let mut n = self.calls.lock().unwrap();
                    let cur = *n;
                    *n += 1;
                    cur
                };
                match step {
                    0 => Ok(Message::assistant_tool_calls(
                        None,
                        vec![crate::message::ToolCall {
                            id: "w1".into(),
                            kind: "function".into(),
                            function: crate::message::FunctionCall {
                                name: "write_file".into(),
                                arguments: json!({
                                    "path": "src/a.txt",
                                    "content": "updated\n"
                                })
                                .to_string(),
                            },
                        }],
                    )),
                    1 => Ok(Message::assistant_tool_calls(
                        None,
                        vec![crate::message::ToolCall {
                            id: "d1".into(),
                            kind: "function".into(),
                            function: crate::message::FunctionCall {
                                name: "diagnostics".into(),
                                arguments: "{}".into(),
                            },
                        }],
                    )),
                    _ => Ok(Message::assistant("wrote and checked")),
                }
            }
        }

        let provider = Arc::new(WriteAndDiagnose {
            calls: Mutex::new(0),
            seen_prompts: Mutex::default(),
            seen_tools: Mutex::default(),
            seen_diag: Mutex::default(),
        });
        let tools_cfg = crate::config::ToolsConfig {
            shell: crate::config::Policy::Allow,
            diagnostics: crate::config::Policy::Allow,
            write_file: crate::config::Policy::Allow,
            patch: crate::config::Policy::Allow,
            ..crate::config::ToolsConfig::default()
        };
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut child_tools = crate::tools::ToolRegistry::from_config(&tools_cfg, repo.clone());
        child_tools.register(Arc::new(Named("fetch")), crate::config::Policy::Allow);
        let delegate = Arc::new(DelegateTool::new(
            Arc::new(Routes {
                routes: vec![("local".into(), provider.clone())],
                default: "local".into(),
            }),
            Arc::new(child_tools),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 8192,
                max_malformed_calls: 3,
                max_identical_calls: 3,
                tool_concurrency: 2,
                lock_wait: Duration::from_secs(1),
            },
            Arc::new(crate::worker::Set::default()),
            (crate::verify_gate::Gate::Off, repo.clone()),
            crate::config::ToolImages::Native,
        ));
        let cfg = FlaresConfig {
            max_iterations: 6,
            total_iterations: 16,
            ..FlaresConfig::default()
        };
        let flare = FlareTool::new(
            delegate,
            store,
            cfg,
            vec![RouteSlot {
                name: "local".into(),
                parallel: 1,
                group: None,
            }],
        )
        .with_workspace(repo.clone(), 0);
        let run = crate::tools::RunScope::new("lead-3240");
        let reg = crate::tools::ToolRegistry::new(4096);
        let scope = CallScope {
            approver: &crate::tools::AllowAll,
            run: &run,
            registry: &reg,
            call_id: None,
            authority: Default::default(),
        };

        // Escaping preloaded path is refused before any worktree runs.
        let escaped = flare
            .call_scoped(
                json!({
                    "write": true,
                    "jobs": [{"prompt": "x", "files": ["../escape.txt"]}]
                }),
                &scope,
            )
            .await;
        assert!(escaped.is_err(), "escaping file must be refused");

        // Valid write flare with preloaded slice + write + diagnostics call.
        let out = flare
            .call_scoped(
                json!({
                    "write": true,
                    "jobs": [{
                        "prompt": "update src/a.txt and run diagnostics",
                        "files": ["src/a.txt:1-2"]
                    }]
                }),
                &scope,
            )
            .await
            .unwrap();

        assert!(out.contains("1 edit in 1 file"), "{out}");
        let prompts = provider.seen_prompts.lock().unwrap().join("\n");
        assert!(
            prompts.contains("### Preloaded file: `src/a.txt` (lines 1-2)"),
            "{prompts}"
        );
        assert!(prompts.contains("alpha\nbeta\n"), "{prompts}");
        assert!(!prompts.contains("gamma"), "{prompts}");
        let offered = provider.seen_tools.lock().unwrap();
        assert!(offered[0].iter().any(|t| t == "diagnostics"), "{offered:?}");
        assert!(!offered[0].iter().any(|t| t == "shell"), "{offered:?}");
        assert!(
            provider.seen_diag.lock().unwrap().is_some(),
            "diagnostics tool result must be returned to the write flare"
        );
    }
}
