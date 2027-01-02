//! The `delegate` tool: hand one job to a child agent on a route of its own.
//!
//! A child is an [`Agent`], not a second loop. It has the provider of the route it was sent to,
//! a session of its own that the parent never sees, a preamble that says what it is, a small
//! iteration budget and the same tools as the parent minus this one. It runs to its final
//! answer, and that text is the tool's result; what it cost is reported beside it, separately,
//! so the parent's own usage line does not quietly absorb it.
//!
//! This is a cap, not a scheduler. A child cannot delegate (the tool is not in its registry), a
//! run may start at most [`MAX_CHILDREN_PER_RUN`], and there is no queue, no background run and
//! no write to the parent's session: the parent's transcript holds the call and the answer.
//! A child that fails is a tool result with the reason, which the model reads like any other.

use crate::config::NamedRoute;
use crate::error::Error;
use crate::hooks::LoopHooks;
use crate::provider::{ChatProvider, OpenAiProvider, ProviderProfile};
use crate::router::RouteInfo;
use crate::runtime::{Agent, AgentEvent};
use crate::session::SessionStore;
use crate::tools::{truncate, Approver, CallScope, Tool, ToolError, ToolRegistry};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most children one run may start. A child is a request to a possibly bigger model that
/// may run tools, so the bound is on spend, and four is room for a few independent jobs
/// without leaving a model free to fan out on every turn.
pub const MAX_CHILDREN_PER_RUN: usize = 4;

/// The budget a child gets when the call names none. Each iteration is a request to a
/// possibly big model; six is enough to look at a few things and answer, and short enough
/// that a child that is wandering is stopped before it is expensive.
pub const DEFAULT_CHILD_ITERATIONS: usize = 6;

/// The most a call may ask for. A job that needs more is a job to split.
pub const MAX_CHILD_ITERATIONS: usize = 20;

/// How much of a prompt's first line the approval summary shows, in characters.
const SUMMARY_PROMPT_CHARS: usize = 100;

/// What the child is told it is. The parent's own system prompt, context files, skills and
/// memory are deliberately not passed on: the child sees the job, not the conversation.
const PREAMBLE: &str = "You are a subagent. Another agent handed you one job and will read \
only your final message, so make that message the answer itself: no greeting, no recap of \
what you did unless it matters, no questions back. You cannot ask the user anything and you \
cannot delegate. Use the tools you have to do the job, and finish within your iteration \
budget.";

/// A route as a child needs it: a provider of its own and the per-agent settings that belong
/// to that route.
pub struct ChildRoute {
    pub name: String,
    pub provider: Arc<dyn ChatProvider>,
    pub context_budget_tokens: usize,
}

/// Where children get their providers. A trait so the tool can be tested without a server and
/// so it never holds the configuration itself.
pub trait ChildProviders: Send + Sync {
    /// The routes a call may name, in the order they are listed to the model.
    fn routes(&self) -> Vec<RouteInfo>;
    /// The route a call that names none goes to.
    fn default_route(&self) -> String;
    /// A provider for `route`, fresh for this child: a provider holds the usage of its last
    /// request, so two children sharing one would read each other's cost.
    fn provider(&self, route: &str) -> Result<ChildRoute, String>;
    /// Why `route` cannot be used here even though it exists. Only a pin has something to say:
    /// answering "unknown route" about a route the user did configure would send the model
    /// hunting for a name it already knows.
    fn refusal(&self, _route: &str) -> Option<String> {
        None
    }
}

/// [`ChildProviders`] over the configuration's routes.
pub struct ConfigRoutes {
    routes: Vec<NamedRoute>,
    profiles: Vec<ProviderProfile>,
    /// `[provider] delegate`: the route a call with no `route` goes to.
    delegate: Option<String>,
    /// The route the parent's run is on, which a call with no `route` goes to when the config
    /// names none.
    selected: String,
    /// `--route` / `ECLIPSE_ROUTE`, when the run is pinned: the one route text may go to. A pin
    /// bounds where the run's text may go, so under it only this route is offered to the model
    /// and naming another is refused — the pin would mean nothing if the model could ask for a
    /// subagent elsewhere.
    pinned: Option<String>,
    /// `--model` / `/model`, shared with the agent: it changes the selected route's model.
    model: Arc<Mutex<Option<String>>>,
    /// `/route`, shared with the agent for the same reason `model` is.
    ///
    /// `#1001`: a pin set at runtime lives in the agent, and this tool was built from the chain and
    /// the `--route` flag alone — so after `/route b` a child asked for no route still went to
    /// route 0, and a child naming `b` was refused by a pin nobody had dropped. The cell is the one
    /// `set_route_override` writes, so both see the same pin.
    route_override: Arc<Mutex<Option<String>>>,
}

impl ConfigRoutes {
    pub fn new(
        routes: Vec<NamedRoute>,
        profiles: Vec<ProviderProfile>,
        delegate: Option<String>,
        selected: String,
        pinned: Option<String>,
        model: Arc<Mutex<Option<String>>>,
        route_override: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self {
            routes,
            profiles,
            delegate,
            selected,
            pinned,
            model,
            route_override,
        }
    }

    /// The pin in force: `--route` until `/route` sets one, and `/route` after (`#1001`).
    fn pin(&self) -> Option<String> {
        self.route_override
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .or_else(|| self.pinned.clone())
    }
}

impl ChildProviders for ConfigRoutes {
    fn routes(&self) -> Vec<RouteInfo> {
        self.routes
            .iter()
            .filter(|r| match self.pin() {
                Some(pinned) => r.name == pinned,
                None => true,
            })
            .map(|r| RouteInfo {
                name: r.name.clone(),
                label: r.label.clone(),
                model: r.config.model.clone(),
                endpoint: r.config.base_url.clone(),
            })
            .collect()
    }

    fn default_route(&self) -> String {
        // A pin bounds where the run's text may go, so it goes above `[provider] delegate` the
        // same way it bounds an explicit `route` (`#1001`).
        self.pin()
            .or_else(|| self.delegate.clone())
            .unwrap_or_else(|| self.selected.clone())
    }

    fn refusal(&self, route: &str) -> Option<String> {
        let pinned = self.pin()?;
        if route == pinned || !self.routes.iter().any(|r| r.name == route) {
            return None;
        }
        Some(format!(
            "this run is pinned to `{pinned}`, so a subagent cannot be sent to `{route}`. Drop \
             `route`, or drop the pin."
        ))
    }

    fn provider(&self, route: &str) -> Result<ChildRoute, String> {
        if let Some(why) = self.refusal(route) {
            return Err(why);
        }
        let named = self
            .routes
            .iter()
            .find(|r| r.name == route)
            .ok_or_else(|| format!("route `{route}` is not configured"))?;
        let mut cfg = named.config.clone();
        if route == self.selected {
            if let Some(model) = self.model.lock().ok().and_then(|m| m.clone()) {
                cfg.model = model;
            }
        }
        if cfg.base_url.trim().is_empty() || cfg.model.trim().is_empty() {
            return Err(format!("route `{route}` has no base_url or no model"));
        }
        let provider = OpenAiProvider::with_profiles(&cfg, &self.profiles)
            .map_err(|e| format!("route `{route}`: {e}"))?;
        Ok(ChildRoute {
            name: route.to_string(),
            provider: Arc::new(provider),
            context_budget_tokens: cfg.context_budget_tokens,
        })
    }
}

#[cfg(test)]
mod pin_tests {
    use super::*;
    use crate::config::{NamedRoute, ProviderConfig};

    fn routes() -> Vec<NamedRoute> {
        ["a", "b"]
            .iter()
            .map(|name| NamedRoute {
                name: (*name).into(),
                label: (*name).into(),
                max_parallel: None,
                group: None,
                config: ProviderConfig {
                    base_url: format!("http://127.0.0.1:1/{name}/v1"),
                    model: "m".into(),
                    ..Default::default()
                },
            })
            .collect()
    }

    /// `#1001`: a pin set at runtime bounds the children the way `--route` does. Before, the tool
    /// was built from the flag alone, so after `/route b` a child asked for no route still went to
    /// `a` (and `b` was still refused by a pin nobody held).
    #[test]
    fn a_runtime_pin_bounds_the_children() {
        let cell: Arc<Mutex<Option<String>>> = Arc::default();
        let config = ConfigRoutes::new(
            routes(),
            Vec::new(),
            None,
            "a".into(),
            None,
            Arc::default(),
            Arc::clone(&cell),
        );
        assert_eq!(config.default_route(), "a", "no pin: the parent's route");
        assert_eq!(config.routes().len(), 2);

        *cell.lock().unwrap() = Some("b".into());
        assert_eq!(
            config.default_route(),
            "b",
            "the pin, over `[provider] delegate`"
        );
        assert_eq!(
            config
                .routes()
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["b"],
            "only the pinned route is offered"
        );
        let why = config.refusal("a").expect("a is ruled out by the pin");
        assert!(why.contains("`b`"), "{why}");
        assert!(config.refusal("b").is_none());

        // Dropping it puts the chain back.
        *cell.lock().unwrap() = None;
        assert_eq!(config.routes().len(), 2);
        assert_eq!(config.default_route(), "a");
    }

    /// The flag still works, and a runtime pin replaces it rather than fighting it.
    #[test]
    fn a_runtime_pin_replaces_the_flag() {
        let cell: Arc<Mutex<Option<String>>> = Arc::default();
        let config = ConfigRoutes::new(
            routes(),
            Vec::new(),
            Some("a".into()),
            "a".into(),
            Some("a".into()),
            Arc::default(),
            Arc::clone(&cell),
        );
        assert_eq!(config.default_route(), "a");
        *cell.lock().unwrap() = Some("b".into());
        assert_eq!(config.default_route(), "b");
    }
}

/// What one child cost and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRun {
    pub route: String,
    /// The child's own session, which `eclipse sessions list` shows as a subagent's.
    pub session_id: String,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    /// Requests the child made to its model.
    pub iterations: usize,
    pub failed: bool,
    /// `#2431`: whether the child stopped on its iteration budget with partial work rather than on
    /// a final answer. A partial child is not a failed one — its answer is a summary to judge.
    pub partial: bool,
}

/// The children one run has started: how many (the cap), and what each cost (the readout).
/// One per run, so two runs on one agent do not share a cap.
#[derive(Default)]
pub struct ChildLedger {
    started: Mutex<usize>,
    runs: Mutex<Vec<ChildRun>>,
}

impl ChildLedger {
    /// Claim a place for one more child, or `None` when the run is at the cap. Claimed before
    /// the child starts, so calls running at the same time cannot get past it together.
    fn reserve(&self) -> Option<()> {
        let mut started = self.started.lock().ok()?;
        (*started < MAX_CHILDREN_PER_RUN).then(|| *started += 1)
    }

    fn record(&self, run: ChildRun) {
        if let Ok(mut runs) = self.runs.lock() {
            runs.push(run);
        }
    }

    /// The children that have finished, in the order they finished.
    pub fn runs(&self) -> Vec<ChildRun> {
        self.runs.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

fn sum(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    values.flatten().reduce(|a, b| a.saturating_add(b))
}

fn count_tokens(n: Option<u64>) -> String {
    n.map_or_else(|| "?".to_string(), |n| n.to_string())
}

/// Maximum number of preloaded `files` entries on a single `delegate` or `flares` job (`#3240`).
pub(crate) const MAX_PRELOAD_FILES: usize = 16;

/// Maximum total bytes of preloaded `files` injected into a child's initial prompt (`#3240`).
pub(crate) const MAX_PRELOAD_BYTES: usize = 32 * 1024;

/// Format a child's ledger-backed edit summary (`#3240`).
pub(crate) fn edits_summary(edits: usize, files: usize) -> String {
    if edits == 0 {
        return "0 edits".to_string();
    }
    let edit_word = if edits == 1 { "edit" } else { "edits" };
    if files == 0 {
        return format!("{edits} {edit_word}");
    }
    let file_word = if files == 1 { "file" } else { "files" };
    format!("{edits} {edit_word} in {files} {file_word}")
}

type FileSlice<'a> = (&'a str, Option<(usize, usize)>);

/// Parse an optional `path` or `path:start-end` / `path:line` specifier (1-indexed inclusive).
fn parse_file_spec(spec: &str) -> Result<FileSlice<'_>, ToolError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArgs(
            "`files` entries must be non-empty paths".into(),
        ));
    }
    if let Some((path, suffix)) = trimmed.rsplit_once(':') {
        if !path.is_empty()
            && !suffix.is_empty()
            && suffix.chars().all(|c| c.is_ascii_digit() || c == '-')
        {
            if let Some((a, b)) = suffix.split_once('-') {
                let start: usize = a.parse().map_err(|_| {
                    ToolError::InvalidArgs(format!(
                        "invalid line range in `files` entry {spec:?} (expected `path:start-end`)"
                    ))
                })?;
                let end: usize = b.parse().map_err(|_| {
                    ToolError::InvalidArgs(format!(
                        "invalid line range in `files` entry {spec:?} (expected `path:start-end`)"
                    ))
                })?;
                if start == 0 || end < start {
                    return Err(ToolError::InvalidArgs(format!(
                        "invalid line range in `files` entry {spec:?}: start must be >= 1 and end >= start"
                    )));
                }
                return Ok((path, Some((start, end))));
            }
            let line: usize = suffix.parse().map_err(|_| {
                ToolError::InvalidArgs(format!("invalid line number in `files` entry {spec:?}"))
            })?;
            if line == 0 {
                return Err(ToolError::InvalidArgs(format!(
                    "invalid line number in `files` entry {spec:?}: line must be >= 1"
                )));
            }
            return Ok((path, Some((line, line))));
        }
    }
    Ok((trimmed, None))
}

/// Parse and validate the optional `files` array on a `delegate` or `flares` job (`#3240`).
pub(crate) fn parse_files_arg(args: &Value) -> Result<Vec<String>, ToolError> {
    let Some(raw) = args.get("files").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = raw.as_array() else {
        return Err(ToolError::InvalidArgs(
            "`files` must be a list of workspace-relative file paths".into(),
        ));
    };
    if items.len() > MAX_PRELOAD_FILES {
        return Err(ToolError::InvalidArgs(format!(
            "`files` has {} entries, which exceeds the limit of {MAX_PRELOAD_FILES}",
            items.len()
        )));
    }
    let mut specs = Vec::with_capacity(items.len());
    for item in items {
        let Some(s) = item.as_str() else {
            return Err(ToolError::InvalidArgs(
                "every entry in `files` must be a string".into(),
            ));
        };
        parse_file_spec(s)?;
        specs.push(s.trim().to_string());
    }
    Ok(specs)
}

/// Resolve and read workspace-confined file slices into a bounded prompt prefix (`#3240`).
pub(crate) fn preload_files(
    workspace: &Path,
    specs: &[String],
    max_bytes: usize,
) -> Result<String, ToolError> {
    if specs.is_empty() {
        return Ok(String::new());
    }
    let canon_root = std::fs::canonicalize(workspace).map_err(|e| {
        ToolError::Failed(format!(
            "cannot preload `files`: workspace directory is unavailable ({e})"
        ))
    })?;
    let budget = max_bytes.min(MAX_PRELOAD_BYTES);
    let mut out = String::new();
    let mut omitted = 0usize;
    for (idx, spec) in specs.iter().enumerate() {
        let (rel, range) = parse_file_spec(spec)?;
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(ToolError::InvalidArgs(format!(
                "refused `files` entry {spec:?}: path must stay inside the workspace"
            )));
        }
        let joined = canon_root.join(rel_path);
        let resolved = std::fs::canonicalize(&joined).map_err(|e| {
            ToolError::Failed(format!("cannot preload `files` entry {spec:?}: {e}"))
        })?;
        if !resolved.starts_with(&canon_root) {
            return Err(ToolError::InvalidArgs(format!(
                "refused `files` entry {spec:?}: path escapes the workspace"
            )));
        }
        let meta = std::fs::metadata(&resolved).map_err(|e| {
            ToolError::Failed(format!("cannot preload `files` entry {spec:?}: {e}"))
        })?;
        if !meta.is_file() {
            return Err(ToolError::InvalidArgs(format!(
                "refused `files` entry {spec:?}: not a regular file"
            )));
        }
        let bytes = std::fs::read(&resolved).map_err(|e| {
            ToolError::Failed(format!("cannot preload `files` entry {spec:?}: {e}"))
        })?;
        let text = String::from_utf8(bytes).map_err(|_| {
            ToolError::Failed(format!(
                "cannot preload `files` entry {spec:?}: file is not UTF-8 text"
            ))
        })?;

        let header = match range {
            Some((start, end)) => format!("### Preloaded file: `{rel}` (lines {start}-{end})\n"),
            None => format!("### Preloaded file: `{rel}`\n"),
        };
        let marker = "\n[preloaded file truncated at byte cap]\n";
        if out.len() + header.len() + marker.len() > budget {
            omitted = specs.len() - idx;
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&header);
        let mut truncated = false;
        for (line_idx, line) in text.split_inclusive('\n').enumerate() {
            let line_no = line_idx + 1;
            if let Some((start, end)) = range {
                if line_no < start {
                    continue;
                }
                if line_no > end {
                    break;
                }
            }
            if out.len() + line.len() + marker.len() > budget {
                out.push_str(marker);
                truncated = true;
                break;
            }
            out.push_str(line);
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if truncated {
            omitted = specs.len().saturating_sub(idx + 1);
            break;
        }
    }
    if omitted > 0 {
        let note = format!(
            "\n[preloaded files capped at {budget} bytes; {omitted} additional file{} omitted]\n",
            if omitted == 1 { "" } else { "s" }
        );
        if out.len() + note.len() <= budget + note.len() {
            out.push_str(&note);
        }
    }
    Ok(out)
}

/// Prepend a non-empty preloaded file block ahead of a child's job prompt (`#3240`).
pub(crate) fn prepend_preloaded(preloaded: &str, prompt: &str) -> String {
    if preloaded.is_empty() {
        prompt.to_string()
    } else {
        format!("{preloaded}\n---\n\n{prompt}")
    }
}

fn usage_line(prompt: Option<u64>, completion: Option<u64>, iterations: usize) -> String {
    let iterations = format!(
        "{iterations} iteration{}",
        if iterations == 1 { "" } else { "s" }
    );
    if prompt.is_none() && completion.is_none() {
        return format!("child usage: tokens not reported by the server, {iterations}");
    }
    format!(
        "child usage: {} prompt / {} completion tokens, {iterations}",
        count_tokens(prompt),
        count_tokens(completion)
    )
}

/// The line a run that delegated prints beside its own usage, or `None` when nothing was
/// delegated. The children's cost is summed here and nowhere else, so it is never merged into
/// the parent's token count.
pub fn describe_children(children: &[ChildRun]) -> Option<String> {
    if children.is_empty() {
        return None;
    }
    let routes: Vec<&str> = children.iter().map(|c| c.route.as_str()).collect();
    let failed = children.iter().filter(|c| c.failed).count();
    // `#2431`: a child that stopped on its budget is neither finished nor failed, and the count is
    // what says so: it answered with its own summary of what is left.
    let partial = children.iter().filter(|c| c.partial && !c.failed).count();
    let usage = usage_line(
        sum(children.iter().map(|c| c.prompt_tokens)),
        sum(children.iter().map(|c| c.completion_tokens)),
        children.iter().map(|c| c.iterations).sum(),
    );
    Some(format!(
        "delegated: {} subagent{} ({}{}{}) \u{2014} {usage}",
        children.len(),
        if children.len() == 1 { "" } else { "s" },
        routes.join(", "),
        if failed == 0 {
            String::new()
        } else {
            format!("; {failed} failed")
        },
        if partial == 0 {
            String::new()
        } else {
            format!("; {partial} at its budget")
        }
    ))
}

/// Puts the route in front of a child's approval requests, so a prompt for a child's `shell`
/// says whose it is. Approving `delegate` is not approving what the child then does.
struct ChildApprover<'a> {
    inner: &'a dyn Approver,
    route: &'a str,
}

impl ChildApprover<'_> {
    /// The call as the person sees it: whose subagent is asking, and (from the judge) why it was
    /// passed on. One construction, because two would drift (`#825`).
    fn marked(&self, call: &crate::approvals::Pending) -> crate::approvals::Pending {
        crate::approvals::Pending::new(
            call.call_id.clone(),
            call.tool.clone(),
            format!("[subagent on {}] {}", self.route, call.summary),
            call.args.clone(),
        )
        // `#1534`: `dispatch_scoped` resolves what the filesystem says about the paths a call
        // names (`#1112`) and the gate and the judge read it from here. Rebuilding the `Pending`
        // without them left a judge inside a subagent unable to contradict a refusal about a file
        // it knew nothing about.
        .with_facts(call.facts.clone())
    }

    /// `Defer` means "nobody has answered yet" and a child's call has nowhere to wait (#866): the
    /// parent is inside its own `delegate` call, so there is no boundary at which the run can stop
    /// and no process that could resume *this* child later. Recorded as deferred, it wrote a durable
    /// pending approval against the child's session, failed the child and left the row unreachable.
    /// A bridge call from inside a script is refused for the same reason (`#453`).
    fn no_waiting(decision: crate::approvals::Decision) -> crate::approvals::Decision {
        match decision {
            crate::approvals::Decision::Defer => crate::approvals::Decision::Deny(
                "nobody could answer this: a subagent's call cannot wait for an approval. Make it \
                 from your own turn, where the run can pause and ask"
                    .to_string(),
            ),
            other => other,
        }
    }
}

#[async_trait]
impl Approver for ChildApprover<'_> {
    async fn decide(&self, call: &crate::approvals::Pending) -> crate::approvals::Decision {
        Self::no_waiting(self.inner.decide(&self.marked(call)).await)
    }

    async fn answer(&self, call: &crate::approvals::Pending) -> crate::approvals::Answered {
        let mut answered = self.inner.answer(&self.marked(call)).await;
        answered.decision = Self::no_waiting(answered.decision);
        answered
    }

    fn can_ask(&self) -> bool {
        self.inner.can_ask()
    }

    /// `#962`: refused by name, because the reason is not "the run is unattended".
    ///
    /// A child's turn has nowhere to wait for an answer (§`no_waiting`): the parent is inside its
    /// own `delegate` call, so there is no boundary at which it could stop. The trait's default
    /// says the *run* has nobody to ask, which reads as a fact about the session and sends the
    /// model looking for a way round. The truth is that this question was raised one layer too
    /// deep, and the sentence says so.
    async fn ask(&self, _asked: &crate::question::Asked) -> crate::question::Answer {
        crate::question::Answer::Declined(format!(
            "a subagent on {} cannot put a question to a person: its turn has nowhere to wait for \
             an answer. Ask from your own turn, where the run can pause and a person can answer",
            self.route
        ))
    }
}

/// What a child is built with that does not depend on the call.
pub struct DelegateSettings {
    pub max_output_bytes: usize,
    pub max_malformed_calls: usize,
    /// `#1632`: a child that loops on one call burns its own budget exactly like a parent does.
    pub max_identical_calls: usize,
    pub tool_concurrency: usize,
    pub lock_wait: Duration,
}

pub struct DelegateTool {
    providers: Arc<dyn ChildProviders>,
    /// The registry every child gets: the parent's, built the same way, without this tool.
    tools: Arc<ToolRegistry>,
    store: SessionStore,
    settings: DelegateSettings,
    /// The loop hooks every child runs with: the parent's, so a child's tool output is
    /// redacted the same way, and into the child's own stored transcript.
    hooks: LoopHooks,
    /// `#1188`: the programs a job may name with `worker = "…"`.
    workers: Arc<crate::worker::Set>,
    /// `#1296`: the verify gate every child agent runs under, and the tree it gates. `None` keeps
    /// `Agent::new`'s own default, which is what a hand-built tool has always had.
    gate: (crate::verify_gate::Gate, std::path::PathBuf),
    /// `#1296`: where a child's tool pictures ride the wire (`[provider] tool_images`).
    tool_images: crate::config::ToolImages,
    description: String,
}

impl DelegateTool {
    pub fn new(
        providers: Arc<dyn ChildProviders>,
        tools: Arc<ToolRegistry>,
        store: SessionStore,
        settings: DelegateSettings,
        workers: Arc<crate::worker::Set>,
        gate: (crate::verify_gate::Gate, std::path::PathBuf),
        tool_images: crate::config::ToolImages,
    ) -> Self {
        let routes = providers.routes();
        let listed: Vec<String> = routes
            .iter()
            .map(|r| format!("`{}` ({})", r.name, r.model))
            .collect();
        let description = format!(
            "Hand one self-contained job to a subagent and get its final answer back as this \
             tool's result. The subagent sees only `prompt` (and `system`), not this \
             conversation, so put everything it needs in the prompt. It has the same tools as \
             you except `delegate`, a small iteration budget (default {DEFAULT_CHILD_ITERATIONS}, \
             at most {MAX_CHILD_ITERATIONS}), and a run may start at most \
             {MAX_CHILDREN_PER_RUN} of them. Worth it for a large, separable job that can be \
             stated completely, or one that suits a different model; not for a lookup you can do \
             yourself. `route` picks the model: {}. Default: `{}`.",
            if listed.is_empty() {
                "none configured".to_string()
            } else {
                listed.join(", ")
            },
            providers.default_route(),
        );
        // `#1188`: an outside agent is offered beside the routes, so "who does this job" is not
        // only a model choice.
        let description = match workers.described().is_empty() {
            true => description,
            false => format!(
                "{description} `worker` names an outside agent instead of a route: {}.",
                workers.described().join(", ")
            ),
        };
        Self {
            providers,
            tools,
            store,
            settings,
            workers,
            gate,
            tool_images,
            hooks: LoopHooks::default(),
            description,
        }
    }

    /// `#1296`: the verify gate every child runs under, and the tree it gates.
    ///
    /// A child built with bare `Agent::new` has the gate off, so a parent that only delegates never
    /// has its child's writes looked at — the parent's gate has to be the child's.
    pub fn with_verify_gate(
        mut self,
        gate: crate::verify_gate::Gate,
        workspace: std::path::PathBuf,
    ) -> Self {
        self.gate = (gate, workspace);
        self
    }

    /// `#1296`: what a child does with a tool's picture. Without this a child uses the wire shape a
    /// hand-built agent gets, not the operator's `[provider] tool_images`.
    pub fn with_tool_images(mut self, mode: crate::config::ToolImages) -> Self {
        self.tool_images = mode;
        self
    }

    /// Give every child these loop hooks. Without this a subagent would be the one place a
    /// tool result reaches a model unfiltered.
    pub fn with_hooks(mut self, hooks: LoopHooks) -> Self {
        self.hooks = hooks;
        self
    }

    fn known_routes(&self) -> String {
        let names: Vec<String> = self
            .providers
            .routes()
            .into_iter()
            .map(|r| r.name)
            .collect();
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    }

    /// The route a call goes to: the one it names, else the configured default.
    fn resolve_route(&self, args: &Value) -> Result<String, ToolError> {
        match args.get("route") {
            None | Some(Value::Null) => Ok(self.providers.default_route()),
            Some(Value::String(name)) => {
                if let Some(why) = self.providers.refusal(name) {
                    return Err(ToolError::Failed(why));
                }
                let known = self.providers.routes();
                if known.iter().any(|r| &r.name == name) {
                    Ok(name.clone())
                } else {
                    Err(ToolError::Failed(format!(
                        "unknown route `{name}`. Routes that exist: {}",
                        self.known_routes()
                    )))
                }
            }
            Some(_) => Err(ToolError::InvalidArgs("`route` must be a string".into())),
        }
    }
}

fn optional_string<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(ToolError::InvalidArgs(format!("`{key}` must be a string"))),
    }
}

fn budget_arg(args: &Value) -> Result<usize, ToolError> {
    match args.get("max_iterations") {
        None | Some(Value::Null) => Ok(DEFAULT_CHILD_ITERATIONS),
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_CHILD_ITERATIONS as u64).contains(&n) => Ok(n as usize),
            _ => Err(ToolError::InvalidArgs(format!(
                "`max_iterations` must be a whole number from 1 to {MAX_CHILD_ITERATIONS}"
            ))),
        },
    }
}

/// The first line of a prompt for a one-line summary: control characters removed and cut to
/// [`SUMMARY_PROMPT_CHARS`]; with how many further lines there are.
fn first_line(prompt: &str) -> (String, usize) {
    let mut lines = prompt.trim().lines();
    let first: String = lines
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let mut chars = first.chars();
    let mut out: String = chars.by_ref().take(SUMMARY_PROMPT_CHARS).collect();
    if chars.next().is_some() {
        out.push_str("...");
    }
    (out, lines.count())
}

/// Where a child's session says it came from (`#171`): `delegate` records a subagent of the
/// parent, and a flare records the run and its position in it.
pub(crate) enum ChildOrigin<'a> {
    Subagent { parent: &'a str, route: &'a str },
    Flare { run: &'a str, n: usize },
}

/// One child's job: the words it was given, the route it runs on, and what it may spend.
pub(crate) struct ChildJob<'a> {
    pub prompt: &'a str,
    pub system: Option<&'a str>,
    pub route: &'a str,
    /// `#1188`: a program that is not this one runs the job, instead of a child agent on `route`.
    pub worker: Option<&'a str>,
    /// Where a worker runs. `None` is this process's working directory.
    pub workspace: Option<&'a Path>,
    pub budget: usize,
    pub origin: ChildOrigin<'a>,
    /// Made by the caller, not here: a flare run's ledger names the child's session before the
    /// child exists, so a run that is cancelled mid-flight can still be listed.
    pub session_id: &'a str,
}

/// What a child cost and what it said — the one shape both surfaces report (`#171`).
///
/// A failure is a value rather than an `Err`, because `delegate` turns it into a tool result and a
/// flare run turns it into one line of its table: neither wants to lose the cost of a child that
/// tried.
pub struct ChildOutcome {
    pub route: String,
    /// `#1188`: the worker that ran it, when one did.
    pub worker: Option<String>,
    pub session_id: String,
    pub answer: std::result::Result<String, String>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub iterations: usize,
    /// `#1188`: how many calls a worker announced.
    pub calls: usize,
    /// `#2431`: whether the child stopped on its iteration budget with a summary rather than on a
    /// final answer. The parent then judges partial work instead of parsing an error string: the
    /// answer is the child's own account of what it did, where it stopped and what is left.
    pub partial: bool,
    /// `#3240`: distinct files written by this child, read from its write ledger.
    pub files_written: usize,
    /// `#3240`: total file edits recorded in this child's write ledger.
    pub edits: usize,
}

impl ChildOutcome {
    pub fn failed(&self) -> bool {
        self.answer.is_err()
    }

    /// What ran, for a sentence a model reads: a worker by its name, a subagent by its route.
    pub fn what(&self) -> String {
        match &self.worker {
            Some(name) => format!("the worker `{name}`"),
            None => format!("the subagent on route `{}`", self.route),
        }
    }
}

#[async_trait]
impl Tool for DelegateTool {
    fn name(&self) -> &str {
        "delegate"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "The whole job, stated so it makes sense with no other context."
                },
                "route": {
                    "type": "string",
                    "description": "Which route (model) the subagent runs on. Unset: the \
                                    configured delegate route, else the route this run is on."
                },
                "worker": {
                    "type": "string",
                    "description": format!(
                        "An outside agent to run this job instead of a subagent. {}",
                        if self.workers.described().is_empty() {
                            "None is configured (`[[worker]]`).".to_string()
                        } else {
                            format!("Configured: {}.", self.workers.described().join(", "))
                        }
                    )
                },
                "system": {
                    "type": "string",
                    "description": "Extra instructions for the subagent, added to its preamble."
                },
                "max_iterations": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_CHILD_ITERATIONS,
                    "description": format!(
                        "How many model requests the subagent may make (default {DEFAULT_CHILD_ITERATIONS})."
                    )
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional workspace-relative files or line ranges (`path` or `path:start-end`, 1-indexed inclusive) preloaded into the subagent's initial prompt."
                }
            },
            "required": ["prompt"]
        })
    }

    /// The route, the prompt's first line and the budget: enough to decide on. Written to
    /// survive arguments of the wrong type, because it runs before they are checked.
    fn describe_call(&self, args: &Value) -> String {
        let route = match args.get("route") {
            None | Some(Value::Null) => self.providers.default_route(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => "(invalid route)".to_string(),
        };
        let prompt = args.get("prompt").and_then(Value::as_str).unwrap_or("");
        let budget = match budget_arg(args) {
            Ok(n) => n.to_string(),
            Err(_) => "(invalid)".to_string(),
        };
        let custom = match args.get("system") {
            Some(Value::String(s)) if !s.trim().is_empty() => ", with its own system prompt",
            _ => "",
        };
        let (line, more) = first_line(prompt);
        let more = match more {
            0 => String::new(),
            1 => " (+1 more line)".to_string(),
            n => format!(" (+{n} more lines)"),
        };
        if let Some(worker) = args.get("worker").and_then(Value::as_str) {
            return format!("delegate to worker `{worker}`: \"{line}\"{more}");
        }
        format!(
            "delegate to a subagent on route `{route}`: \"{line}\"{more} \
             (up to {budget} iterations{custom})"
        )
    }

    async fn call(&self, _args: Value) -> Result<String, ToolError> {
        Err(ToolError::Failed(
            "`delegate` only runs inside an agent run".into(),
        ))
    }

    async fn call_scoped(&self, args: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
        let prompt = crate::tools::str_arg(&args, "prompt")?;
        if prompt.trim().is_empty() {
            return Err(ToolError::InvalidArgs("`prompt` is empty".into()));
        }
        let system = optional_string(&args, "system")?;
        let budget = budget_arg(&args)?;
        let files = parse_files_arg(&args)?;
        let preloaded = preload_files(&self.gate.1, &files, self.settings.max_output_bytes)?;
        let effective_prompt = prepend_preloaded(&preloaded, prompt);
        // `#1188`: a named worker answers instead of a route, so a route is neither resolved nor
        // required — resolving one first would refuse a job that never needed a model.
        let worker = match args.get("worker") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => {
                if self.workers.get(name).is_none() {
                    return Err(ToolError::InvalidArgs(self.unknown_worker(name)));
                }
                Some(name.clone())
            }
            Some(_) => return Err(ToolError::InvalidArgs("`worker` is not a string".into())),
        };
        let route_name = match &worker {
            Some(_) => String::new(),
            None => self.resolve_route(&args)?,
        };

        if scope.run.children.reserve().is_none() {
            return Err(ToolError::Failed(format!(
                "this run has already started {MAX_CHILDREN_PER_RUN} subagents, which is the \
                 most one run may start. Do the remaining work yourself, or put it in one \
                 prompt to a subagent you already have the answer from."
            )));
        }

        // The same child a flare is (`#171`), on the same code path: what differs is the origin
        // string, the budget and whether `delegate`'s cap counted it.
        let session_id = self.store.new_id();
        // `#3087`: the child stops with **this call**, not with the run. A `×` on a delegate card
        // has to end the child and leave the parent going with its remaining calls — handing the
        // child `scope.run.cancel` made the two one fact, and a `×` on one card would have taken
        // the whole turn down. The child cannot outlive a run-level stop either way: the run's own
        // `select!` drops the whole batch, which drops this future, which drops the child loop.
        //
        // Falls back to the run's flag when no per-call flag is registered (a direct `dispatch`, a
        // test), so nothing outside a run changes behaviour.
        let child_cancel = scope
            .call_id
            .and_then(|id| scope.run.calls.get(id))
            .unwrap_or_else(|| scope.run.cancel.clone());
        let outcome = self
            .run_child(
                Arc::clone(&self.tools),
                ChildJob {
                    session_id: &session_id,
                    prompt: &effective_prompt,
                    system,
                    route: &route_name,
                    worker: worker.as_deref(),
                    workspace: None,
                    budget,
                    origin: ChildOrigin::Subagent {
                        parent: &scope.run.session,
                        route: &route_name,
                    },
                },
                scope.approver,
                &child_cancel,
            )
            .await;
        let child = ChildRun {
            route: outcome.route.clone(),
            session_id: outcome.session_id.clone(),
            prompt_tokens: outcome.prompt_tokens,
            completion_tokens: outcome.completion_tokens,
            iterations: outcome.iterations,
            failed: outcome.failed(),
            partial: outcome.partial,
        };
        // `#723`: the same row goes to the store, so the panel above the composer can list it
        // after the run has ended — and so the dashboard's children route answers with the same
        // rows the terminal draws, rather than a second ledger that lives only as long as the
        // process. A store that refuses costs a note in the transcript, never the child's answer.
        if let Err(e) = self.store.record_child(&scope.run.session, &child) {
            tracing::debug!("child run not recorded: {e:#}");
        }
        scope.run.children.record(child);
        let footer = format!(
            "{}, {}",
            usage_line(
                outcome.prompt_tokens,
                outcome.completion_tokens,
                outcome.iterations,
            ),
            edits_summary(outcome.edits, outcome.files_written)
        );
        // Named before the answer is moved out of it.
        let what = outcome.what();
        match outcome.answer {
            Ok(reply) => {
                // `#2431`: a child that stopped on its budget hands back partial work, and says so
                // on its own line: a parent that read it as a finished answer would build on a
                // half-done job, and the account of what is left is the child's to give.
                let partial = if outcome.partial {
                    "\n\nthe subagent ran out of its iteration budget — this is its summary of \
what is done and what is left, not a finished answer"
                } else {
                    ""
                };
                // The answer is cut to leave room for the footer, which must survive.
                let note = "\n[output truncated]".len();
                let room = self
                    .settings
                    .max_output_bytes
                    .saturating_sub(footer.len() + 2 + note + partial.len());
                Ok(format!("{}\n\n{footer}{partial}", truncate(reply, room)))
            }
            Err(reason) => Err(ToolError::Failed(format!(
                "{what} failed: {reason}\n\n{footer}"
            ))),
        }
    }
}

impl DelegateTool {
    /// The registry a flare runs with: the child registry narrowed to the readers (`#171`,
    /// `#548`). Here rather than in `flares.rs` because this is the one place that knows what a
    /// child gets, so it is the one place that should know what a flare may hold.
    ///
    /// An allowlist, not a subtraction: `cronjob_manage`, `skill_manage` and every plugin and MCP
    /// tool were in the child registry and stayed in a flare's, so a read-only fan-out could
    /// schedule work and rewrite the skills directory.
    pub(crate) fn flare_registry(&self) -> ToolRegistry {
        self.tools.only(crate::flares::READ_TOOLS)
    }

    /// The workspace root this delegate tool is rooted at (`#3240`).
    pub(crate) fn workspace(&self) -> &Path {
        &self.gate.1
    }

    /// The registry a write-capable flare runs with (`#171` slice 3, `#3240`): the read-only
    /// allowlist ([`crate::flares::READ_TOOLS`]) plus worktree-confined `write_file`, `patch`,
    /// worktree-scoped LSP write diagnostics, and `diagnostics` (when enabled on the lead), with
    /// `read_file` and `search_files` re-rooted at `worktree_root`.
    ///
    /// Built from the same allowlist as [`Self::flare_registry`] — never a subtraction — so
    /// `shell`, `execute_code`, `script`, `memory`, `cronjob_manage`, `skill_manage`, every
    /// plugin tool, every MCP tool, and the `tool_call` bridge are absent from the registry.
    ///
    /// `write_file` and `patch` are registered with `scripts = None` (confined strictly to the
    /// flare's own git worktree) and `Policy::Allow` unless the operator explicitly denied or
    /// disabled them on the lead, so a write-capable flare never queues per-child approval prompts.
    pub(crate) fn flare_write_registry(
        &self,
        worktree_root: &std::path::Path,
        rewrite_guard_bytes: usize,
    ) -> ToolRegistry {
        let mut reg = self.tools.only(crate::flares::READ_TOOLS).with_lsp(
            self.tools.lsp_hook().for_workspace(
                std::fs::canonicalize(worktree_root)
                    .unwrap_or_else(|_| worktree_root.to_path_buf()),
            ),
        );
        let canon =
            std::fs::canonicalize(worktree_root).unwrap_or_else(|_| worktree_root.to_path_buf());
        let max_bytes = self.tools.max_output_bytes();
        // The lead's answer for `name`, and `None` unless the lead actually has the tool: `None` used
        // to read as "not denied", so a lead with `write_file` filtered out or never registered
        // handed the flare one anyway — with no prompt (#845).
        let lead_policy = |name: &str| match self.tools.policy_and_disabled(name) {
            Some((crate::config::Policy::Deny, _)) | Some((_, true)) | None => None,
            Some((policy, false)) => Some(policy),
        };
        // The readers are re-rooted at the worktree and keep the lead's policy. They were re-registered
        // `Allow`, so an operator who set `read_file = ask` had a flare reading files nobody approved
        // (#845).
        if let Some(policy) = lead_policy("read_file") {
            reg.register(
                Arc::new(crate::tools::ReadFile::new(
                    crate::tools::ReadRoots::new(&canon, []),
                    max_bytes,
                )),
                policy,
            );
        }
        if let Some(policy) = lead_policy("search_files") {
            reg.register(
                Arc::new(crate::tools_search::SearchFiles::new(
                    canon.clone(),
                    max_bytes,
                )),
                policy,
            );
        }
        let lsp_slot = reg.lsp_slot();
        // The write tools stay `Allow` — the run was approved once, on the `flares` call, and a prompt
        // per file would train the answer `y` — but only when the lead has them at all.
        if lead_policy("write_file").is_some() {
            reg.register(
                Arc::new(
                    crate::tools::WriteFile::new(canon.clone(), None)
                        .guard_bytes(rewrite_guard_bytes)
                        .with_lsp_slot(lsp_slot.clone()),
                ),
                crate::config::Policy::Allow,
            );
        }
        if lead_policy("patch").is_some() {
            reg.register(
                Arc::new(crate::tools_patch::Patch::new(
                    crate::tools::WriteFile::new(canon.clone(), None).with_lsp_slot(lsp_slot),
                )),
                crate::config::Policy::Allow,
            );
        }
        // `#3240`: surface bounded, project-declared build diagnostics inside the flare's own
        // worktree without exposing `shell`, `execute_code`, or `script`. Respects operator
        // `diagnostics` deny/disable and `shell = deny` / disabled.
        if lead_policy("diagnostics").is_some() {
            let diag_consent = match self.tools.policy_and_disabled("shell") {
                Some((crate::config::Policy::Deny, _)) | Some((_, true)) => {
                    crate::verify_gate::Consent::Refused
                }
                _ => crate::verify_gate::Consent::Granted,
            };
            reg.register(
                Arc::new(crate::diagnostics::Diagnostics::new(canon).with_consent(diag_consent)),
                crate::config::Policy::Allow,
            );
        }
        reg
    }

    /// The route a child goes to when the call names none — a flare run needs the same answer a
    /// `delegate` call gets, so it asks here rather than resolving it a second way.
    pub(crate) fn default_route(&self) -> String {
        self.providers.default_route()
    }

    /// The next child's session id, for a caller that has to name it before the child starts.
    pub(crate) fn new_session_id(&self) -> String {
        self.store.new_id()
    }

    /// Why a flare job naming this worker cannot run, if it cannot (`#1995`).
    ///
    /// `parse_jobs` has to refuse the name before a worktree is made for it, and the message has
    /// to be the one `delegate` would give, so it is built here rather than twice.
    pub(crate) fn worker_error(&self, name: &str) -> Option<String> {
        self.workers
            .get(name)
            .is_none()
            .then(|| self.unknown_worker(name))
    }

    /// What to say about a worker name that is not configured.
    fn unknown_worker(&self, name: &str) -> String {
        let known = self.workers.described();
        if known.is_empty() {
            format!("there is no worker `{name}`; no `[[worker]]` is configured")
        } else {
            format!(
                "there is no worker `{name}`; configured: {}",
                known.join(", ")
            )
        }
    }

    /// One job given to a program that is not this one (`#1188`).
    ///
    /// The worker's calls are written into its own session as the assistant-tool-call and
    /// tool-result rows a builtin's are, so `calls.rs` and the phrase table draw them with the same
    /// words — a worker's "edit src/main.rs" reads like `patch`'s. Its answer is the answer; a
    /// worker that exits non-zero is an error, which [`crate::worker::run`] is the only place
    /// deciding.
    async fn run_worker(
        &self,
        name: &str,
        job: &ChildJob<'_>,
        session_id: String,
        mut outcome: ChildOutcome,
        approver: &dyn Approver,
        cancel: &crate::cancel::Cancel,
    ) -> ChildOutcome {
        let Some(spec) = self.workers.get(name) else {
            outcome.answer = Err(self.unknown_worker(name));
            return outcome;
        };
        outcome.route = format!("worker:{name}");
        let begun = match job.origin {
            ChildOrigin::Subagent { parent, .. } => {
                self.store
                    .begin_subagent(&session_id, parent, &outcome.route)
            }
            ChildOrigin::Flare { run, n } => self.store.begin_flare(&session_id, run, n),
        };
        if let Err(e) = begun {
            outcome.answer = Err(format!("the worker could not start: {e}"));
            return outcome;
        }
        let store = self.store.clone();
        let rows_in = session_id.clone();
        let sink: crate::worker::Sink = std::sync::Arc::new(move |event| {
            let row = match event {
                AgentEvent::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => crate::message::Message::assistant_tool_calls(
                    None,
                    vec![crate::message::ToolCall {
                        id: call_id,
                        kind: "function".to_string(),
                        function: crate::message::FunctionCall { name, arguments },
                    }],
                ),
                AgentEvent::ToolResult {
                    call_id, output, ..
                } => crate::message::Message::tool_result(call_id, output),
                _ => return,
            };
            let _ = store.append(&rows_in, &row);
        });
        let workspace = job
            .workspace
            .map(std::path::Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        // `#1372`: the child's approval requests go through the same wrapper a subagent agent gets.
        // Handing `worker::run` the parent's raw approver let a worker's prompt reach a person with
        // no `[subagent on …]` prefix, and — worse — let a `Decision::Defer` stand, when a child's
        // turn has nowhere to wait for one.
        let marked = ChildApprover {
            inner: approver,
            route: &outcome.route,
        };
        // `#2781`: `job.system` was dropped here, so the `WORKTREE_SYSTEM_NOTE` a `write: true`
        // flare builds — edit only your own files, colliding writes are refused at merge — never
        // reached the worker. `worker::run` has no system-prompt parameter, so the text goes in
        // ahead of the prompt, where the child reads it as its instructions.
        let prompt = match job.system.filter(|s| !s.trim().is_empty()) {
            Some(system) => format!("{system}\n\n{}", job.prompt),
            None => job.prompt.to_string(),
        };
        let run = crate::worker::run(spec, &prompt, &workspace, &marked, cancel, Some(&sink)).await;
        outcome.calls = run.calls;
        // The worker's own sentence already names its exit status and says what was wrong; what
        // `what()` adds is *who* it was, in the sentence the caller writes about a failure.
        outcome.answer = run.answer;
        outcome
    }

    /// Run one child to its final answer, on `tools` rather than necessarily this tool's own
    /// registry (`#171`): a flare gets a registry with the write tools taken out.
    ///
    /// `delegate` and a flare run are the same engine with two callers — the child is an
    /// [`Agent`], it gets its own session, its own route, the same hooks and the same turn-results
    /// buffer, and only what it was told and what it may spend differ. Keeping that in one place
    /// is the whole reason a flare run is not a second runtime.
    pub(crate) async fn run_child(
        &self,
        tools: Arc<ToolRegistry>,
        job: ChildJob<'_>,
        approver: &dyn Approver,
        cancel: &crate::cancel::Cancel,
    ) -> ChildOutcome {
        let session_id = job.session_id.to_string();
        let mut outcome = ChildOutcome {
            route: job.route.to_string(),
            worker: job.worker.map(str::to_string),
            session_id: session_id.clone(),
            answer: Err("the subagent could not start".to_string()),
            prompt_tokens: None,
            completion_tokens: None,
            iterations: 0,
            calls: 0,
            partial: false,
            files_written: 0,
            edits: 0,
        };
        if let Some(name) = job.worker {
            return self
                .run_worker(name, &job, session_id, outcome, approver, cancel)
                .await;
        }
        let route = match self.providers.provider(job.route) {
            Ok(route) => route,
            Err(reason) => {
                outcome.answer = Err(format!("the subagent could not start: {reason}"));
                return outcome;
            }
        };
        outcome.route = route.name.clone();
        let begun = match job.origin {
            ChildOrigin::Subagent { parent, route } => {
                self.store.begin_subagent(&session_id, parent, route)
            }
            ChildOrigin::Flare { run, n } => self.store.begin_flare(&session_id, run, n),
        };
        if let Err(e) = begun {
            outcome.answer = Err(format!("the subagent could not start: {e}"));
            return outcome;
        }

        let mut preamble = PREAMBLE.to_string();
        if let Some(extra) = job.system.filter(|s| !s.trim().is_empty()) {
            preamble.push_str("\n\n");
            preamble.push_str(extra.trim());
        }
        let mut child = Agent::new(
            route.provider,
            tools,
            self.store.clone(),
            preamble,
            job.budget,
        )
        .with_context_budget(route.context_budget_tokens)
        .with_max_malformed_calls(self.settings.max_malformed_calls)
        .with_max_identical_calls(self.settings.max_identical_calls)
        .with_tool_concurrency(self.settings.tool_concurrency)
        .with_lock_wait(self.settings.lock_wait)
        .with_hooks(self.hooks.clone());
        // `#1296`: a child is not a second kind of run. `Agent::new` is what a hand-built agent
        // gets — `Gate::Off` and the default wire shape for a tool's picture — so a parent that
        // only delegates never had its child's writes looked at, and a child ignored
        // `[provider] tool_images = "native"`. Both come from the tool that built it.
        child = child
            // `#2257`: a flare with `write: true` gives its child a worktree under
            // `env::temp_dir`, and the gate was still pointed at the lead's tree — the review then
            // inspected a directory the child never wrote, dropped every edited path as outside it
            // and returned `Silent`. The tree that is gated is the tree the child edits.
            .with_verify_gate(
                self.gate.0,
                job.workspace
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(|| self.gate.1.clone()),
            )
            .with_tool_images(self.tool_images);

        let usage = Mutex::new(Usage::default());
        let marked = ChildApprover {
            inner: approver,
            route: &route.name,
        };
        // The parent's flag, not a fresh one: a cancelled run has to stop the work it started, and
        // a child agent keeps calling the model for minutes if nobody tells it.
        let run = child
            .run_cancellable(
                Some(&session_id),
                job.prompt,
                &marked,
                &|event| {
                    if let AgentEvent::TurnStats { usage: turn, .. } = event {
                        if let Ok(mut total) = usage.lock() {
                            total.add(&turn);
                        }
                    }
                },
                cancel,
            )
            .await;
        let usage = usage.into_inner().unwrap_or_default();
        outcome.prompt_tokens = usage.prompt;
        outcome.completion_tokens = usage.completion;
        outcome.iterations = usage.iterations;
        // `#2431`: a child that spends its budget answers with a summary of the work rather than
        // an error, and says so — the parent judges partial work instead of reading a count. The
        // `MaxIterations` arm is kept for a cap reached with nothing to say.
        outcome.partial = matches!(&run, Ok(done) if done.ended.budget_reached());
        if let Ok(done) = &run {
            outcome.files_written = done.files_written;
            outcome.edits = done.edits;
        }
        outcome.answer = match run {
            Ok(done) if !done.reply.trim().is_empty() => Ok(done.reply),
            Ok(_) => Err("it finished without any text to return".to_string()),
            Err(Error::MaxIterations(n)) => Err(format!(
                "it used all {n} of its iterations without a final answer; raise \
                 `max_iterations` or split the job"
            )),
            Err(e) => Err(e.to_string()),
        };
        outcome
    }
}

#[derive(Default)]
struct Usage {
    prompt: Option<u64>,
    completion: Option<u64>,
    iterations: usize,
}

impl Usage {
    fn add(&mut self, turn: &crate::usage::TurnUsage) {
        self.iterations += 1;
        self.prompt = sum([self.prompt, turn.prompt_tokens].into_iter());
        self.completion = sum([self.completion, turn.completion_tokens].into_iter());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Policy, ToolsConfig};
    use crate::message::Message;
    use crate::message::{FunctionCall, ToolCall};
    use crate::tools::{AllowAll, DenyAll, ToolSpec};
    use crate::usage::TurnUsage;

    /// Answers from a script and keeps what it was sent, and what tools it was offered.
    struct Recording {
        replies: Mutex<Vec<crate::error::Result<Message>>>,
        seen: Mutex<Vec<Vec<Message>>>,
        offered: Mutex<Vec<Vec<String>>>,
        usage: Mutex<Option<TurnUsage>>,
        reported: Option<(u64, u64)>,
    }

    impl Recording {
        fn new(
            mut replies: Vec<crate::error::Result<Message>>,
            reported: Option<(u64, u64)>,
        ) -> Arc<Self> {
            replies.reverse();
            Arc::new(Self {
                replies: Mutex::new(replies),
                seen: Mutex::default(),
                offered: Mutex::default(),
                usage: Mutex::default(),
                reported,
            })
        }
        fn texts(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .filter_map(|m| m.content.clone())
                .collect()
        }
    }

    #[async_trait]
    impl ChatProvider for Recording {
        async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> crate::Result<Message> {
            self.seen.lock().unwrap().push(messages.to_vec());
            self.offered
                .lock()
                .unwrap()
                .push(tools.iter().map(|t| t.function.name.clone()).collect());
            *self.usage.lock().unwrap() = self.reported.map(|(p, c)| TurnUsage {
                prompt_tokens: Some(p),
                completion_tokens: Some(c),
                ..TurnUsage::default()
            });
            self.replies
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Err(Error::Provider("script exhausted".into())))
        }
        fn take_usage(&self) -> Option<TurnUsage> {
            self.usage.lock().unwrap().take()
        }
    }

    /// The protocol the documented one-shot example speaks, and the same one a
    /// `protocol = "jsonl"` worker does: one prompt in, calls and an answer out (`#1188`).
    const ONE_SHOT_JSONL: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    sys.stdout.write(json.dumps({"type": "call", "id": "c1", "name": "read_file",
                                 "arguments": {"path": "Cargo.toml"}}) + "\n")
    sys.stdout.write(json.dumps({"type": "result", "id": "c1", "ok": True,
                                 "output": "[package]"}) + "\n")
    sys.stdout.write(json.dumps({"type": "done", "text": "one call, then done"}) + "\n")
    sys.stdout.flush()
"#;

    /// `#2781`: `run_worker` dropped `job.system`, so the `WORKTREE_SYSTEM_NOTE` a `write: true`
    /// flare builds — edit only the files your job owns, colliding writes are refused at merge —
    /// never reached the worker. The worker that answers this echoes the prompt it was handed, so
    /// the assertion is on what actually crossed the pipe.
    #[tokio::test]
    async fn a_workers_prompt_carries_the_system_text_it_was_given() {
        const ECHOES: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    sys.stdout.write(json.dumps({"type": "done", "text": msg.get("text", "")}) + "\n")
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
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("echoes.py");
        std::fs::write(&script, ECHOES).unwrap();
        let workers = Arc::new(crate::worker::Set::from_config(&[crate::worker::Spec {
            name: "fake".to_string(),
            command: vec!["python3".to_string(), script.display().to_string()],
            protocol: crate::worker::Protocol::Jsonl,
            env: vec!["PATH".to_string()],
            timeout_secs: Some(10),
            policy: Policy::Allow,
            disabled: false,
        }]));
        let providers = Fixed {
            routes: Vec::new(),
            default: "local".to_string(),
        };
        let tools = Arc::new(ToolRegistry::from_config(
            &ToolsConfig::default(),
            tmp.path().to_path_buf(),
        ));
        let store = SessionStore::new(tmp.path().join("sessions"));
        store.append("parent", &Message::user("go")).unwrap();
        let tool = DelegateTool::new(
            Arc::new(providers),
            Arc::clone(&tools),
            store,
            DelegateSettings {
                max_output_bytes: 4096,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: Duration::from_secs(1),
            },
            workers,
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        );
        let outcome = tool
            .run_child(
                Arc::clone(&tools),
                ChildJob {
                    session_id: "child-sys",
                    prompt: "the job's own prompt",
                    system: Some("EDIT ONLY YOUR OWN FILES"),
                    route: "",
                    worker: Some("fake"),
                    workspace: Some(tmp.path()),
                    budget: 2,
                    origin: ChildOrigin::Subagent {
                        parent: "parent",
                        route: "fake",
                    },
                },
                &AllowAll,
                &crate::cancel::Cancel::new(),
            )
            .await;
        let said = outcome.answer.as_deref().unwrap_or_else(|e| e);
        assert!(
            said.contains("EDIT ONLY YOUR OWN FILES"),
            "the worker never received the system text: {said}"
        );
        assert!(
            said.contains("the job's own prompt"),
            "the prompt itself must still be there: {said}"
        );
    }

    /// `#1188`: a job that names a worker runs that program instead of a child agent, and the rows
    /// it produced are in the child's session — the same assistant-tool-call and tool-result rows a
    /// builtin's call leaves, which is what lets every surface draw them with one table.
    #[tokio::test]
    async fn a_delegate_job_runs_on_a_worker_when_one_is_named() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("worker.py");
        std::fs::write(&script, ONE_SHOT_JSONL).unwrap();
        let workers = Arc::new(crate::worker::Set::from_config(&[crate::worker::Spec {
            name: "fake".to_string(),
            command: vec!["python3".to_string(), script.display().to_string()],
            protocol: crate::worker::Protocol::Jsonl,
            env: vec!["PATH".to_string()],
            timeout_secs: Some(10),
            policy: Policy::Allow,
            disabled: false,
        }]));
        let providers = Fixed {
            routes: Vec::new(),
            default: "local".to_string(),
        };
        let tools = Arc::new(ToolRegistry::from_config(
            &ToolsConfig::default(),
            tmp.path().to_path_buf(),
        ));
        let store = SessionStore::new(tmp.path().join("sessions"));
        store.append("parent", &Message::user("go")).unwrap();
        let tool = DelegateTool::new(
            Arc::new(providers),
            Arc::clone(&tools),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 4096,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: Duration::from_secs(1),
            },
            workers,
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        );
        let outcome = tool
            .run_child(
                Arc::clone(&tools),
                ChildJob {
                    session_id: "child-1",
                    prompt: "read the manifest",
                    system: None,
                    route: "",
                    worker: Some("fake"),
                    workspace: Some(tmp.path()),
                    budget: 2,
                    origin: ChildOrigin::Subagent {
                        parent: "parent",
                        route: "fake",
                    },
                },
                &AllowAll,
                &crate::cancel::Cancel::new(),
            )
            .await;
        assert_eq!(
            outcome.answer.as_deref(),
            Ok("one call, then done"),
            "{:?}",
            outcome.answer
        );
        assert_eq!(outcome.worker.as_deref(), Some("fake"));
        assert_eq!(outcome.calls, 1, "one call was announced");

        let rows = store.load_records("child-1").unwrap();
        let calls: Vec<&crate::message::Message> = rows
            .iter()
            .map(|r| &r.message)
            .filter(|m| !m.tool_calls.is_empty())
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "the worker's call is a stored row: {rows:#?}"
        );
        assert_eq!(calls[0].tool_calls[0].function.name, "read_file");
        assert_eq!(
            calls[0].tool_calls[0].function.arguments,
            "{\"path\":\"Cargo.toml\"}"
        );
        let results = rows
            .iter()
            .filter(|r| r.message.role == crate::message::Role::Tool)
            .count();
        assert_eq!(results, 1, "and its result is the row beside it: {rows:#?}");
    }

    /// `#1372`: a worker's approval request goes through the same wrapper a child agent's does.
    ///
    /// Two things have to be true and neither was. The person has to see whose subagent is asking —
    /// approving `delegate` is not approving what the program then does — and a `Defer`, which
    /// means "nobody has answered yet", has to become a refusal: a child's turn has nowhere to wait
    /// for an answer, so a deferred request wrote a pending approval nobody could ever reach.
    const ASKS_JSONL: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") == "prompt":
        sys.stdout.write(json.dumps({"type": "permission", "id": "p1", "tool": "shell",
                                     "summary": "run the tests",
                                     "arguments": {"command": "cargo test"}}) + "\n")
        sys.stdout.flush()
    elif msg.get("type") == "decision":
        sys.stdout.write(json.dumps({"type": "done",
            "text": ("allowed" if msg.get("allow")
                     else "refused: " + (msg.get("reason") or ""))}) + "\n")
        sys.stdout.flush()
"#;

    #[tokio::test]
    async fn a_workers_approval_names_the_child_and_is_never_deferred() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }

        /// Says "not yet" to everything, which is what a gate with a queue answers.
        #[derive(Default)]
        struct Deferring(Mutex<Vec<crate::approvals::Pending>>);

        #[async_trait::async_trait]
        impl crate::tools::Approver for Deferring {
            async fn decide(&self, call: &crate::approvals::Pending) -> crate::approvals::Decision {
                self.0.lock().unwrap().push(call.clone());
                crate::approvals::Decision::Defer
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("worker.py");
        std::fs::write(&script, ASKS_JSONL).unwrap();
        let workers = Arc::new(crate::worker::Set::from_config(&[crate::worker::Spec {
            name: "fake".to_string(),
            command: vec!["python3".to_string(), script.display().to_string()],
            protocol: crate::worker::Protocol::Jsonl,
            env: vec!["PATH".to_string()],
            timeout_secs: Some(10),
            policy: Policy::Ask,
            disabled: false,
        }]));
        let providers = Fixed {
            routes: Vec::new(),
            default: "local".to_string(),
        };
        let tools = Arc::new(ToolRegistry::from_config(
            &ToolsConfig::default(),
            tmp.path().to_path_buf(),
        ));
        let store = SessionStore::new(tmp.path().join("sessions"));
        store.append("parent", &Message::user("go")).unwrap();
        let tool = DelegateTool::new(
            Arc::new(providers),
            Arc::clone(&tools),
            store.clone(),
            DelegateSettings {
                max_output_bytes: 4096,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: Duration::from_secs(1),
            },
            workers,
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        );
        let front = Deferring::default();
        let outcome = tool
            .run_child(
                Arc::clone(&tools),
                ChildJob {
                    session_id: "child-1",
                    prompt: "run the tests",
                    system: None,
                    route: "",
                    worker: Some("fake"),
                    workspace: Some(tmp.path()),
                    budget: 2,
                    origin: ChildOrigin::Subagent {
                        parent: "parent",
                        route: "fake",
                    },
                },
                &front,
                &crate::cancel::Cancel::new(),
            )
            .await;

        let asked = front.0.lock().unwrap();
        assert_eq!(asked.len(), 1, "the worker's request reached the front");
        assert!(
            asked[0].summary.starts_with("[subagent on worker:fake] "),
            "the card says whose subagent is asking: {}",
            asked[0].summary
        );
        assert!(
            asked[0].summary.contains("run the tests"),
            "and what it is asking for: {}",
            asked[0].summary
        );

        let said = outcome.answer.expect("the worker answered");
        assert!(
            said.starts_with("refused:") && said.contains("cannot wait for an approval"),
            "a child has nowhere to wait, so a defer is a refusal: {said}"
        );
    }

    /// `#1188`: a worker name that is not configured is a refusal that says what is, before any
    /// route is looked up — a job handed to a program that does not exist must not be reported as a
    /// model that does not exist.
    #[tokio::test]
    async fn an_unknown_worker_is_refused_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = tool_with(
            vec![("local", Recording::new(Vec::new(), None))],
            "local",
            tmp.path(),
        );
        let run = crate::tools::RunScope::new("s1");
        let err = call(
            &tool,
            &run,
            &AllowAll,
            json!({"prompt": "hi", "worker": "nope"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("no worker `nope`"), "{err}");
        assert!(err.contains("[[worker]]"), "{err}");
        assert!(
            tool.parameters()["properties"]["worker"].is_object(),
            "the parameter is offered to the model"
        );
    }

    struct Fixed {
        routes: Vec<(String, Arc<dyn ChatProvider>)>,
        default: String,
    }

    impl ChildProviders for Fixed {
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
        fn provider(&self, route: &str) -> Result<ChildRoute, String> {
            let (name, provider) = self
                .routes
                .iter()
                .find(|(n, _)| n == route)
                .ok_or("no such route")?;
            Ok(ChildRoute {
                name: name.clone(),
                provider: provider.clone(),
                context_budget_tokens: 0,
            })
        }
    }

    fn tool_with(
        routes: Vec<(&str, Arc<Recording>)>,
        default: &str,
        dir: &std::path::Path,
    ) -> DelegateTool {
        let routes = routes
            .into_iter()
            .map(|(name, provider)| (name, provider as Arc<dyn ChatProvider>))
            .collect();
        tool_with_providers(routes, default, dir)
    }

    fn tool_with_providers(
        routes: Vec<(&str, Arc<dyn ChatProvider>)>,
        default: &str,
        dir: &std::path::Path,
    ) -> DelegateTool {
        let providers = Fixed {
            routes: routes
                .into_iter()
                .map(|(n, p)| (n.to_string(), p))
                .collect(),
            default: default.to_string(),
        };
        let tools = ToolRegistry::from_config(&ToolsConfig::default(), dir.to_path_buf());
        DelegateTool::new(
            Arc::new(providers),
            Arc::new(tools),
            SessionStore::new(dir.join("sessions")),
            DelegateSettings {
                max_output_bytes: 4096,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: Duration::from_secs(1),
            },
            Arc::new(crate::worker::Set::default()),
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        )
    }

    /// `#1296`: a delegated child runs under the gate its tool was built with. `Agent::new`'s own
    /// default is `Gate::Off`, so a parent that only delegates never had its child's writes looked
    /// at — the parent's gate has to be the child's.
    #[tokio::test]
    async fn a_delegated_child_runs_under_the_gate_it_was_given() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Recording::new(
            vec![
                Ok(assistant_calling(
                    "write_file",
                    &json!({"path": "notes.txt", "content": "the child wrote this"}).to_string(),
                )),
                Ok(Message::assistant("wrote notes.txt")),
            ],
            None,
        );
        let tool = tool_with(vec![("local", Arc::clone(&provider))], "local", tmp.path())
            .with_verify_gate(crate::verify_gate::Gate::Warn, tmp.path().to_path_buf());
        let run = crate::tools::RunScope::new("parent");
        let answer = call(&tool, &run, &AllowAll, json!({"prompt": "write the note"}))
            .await
            .unwrap();
        assert!(answer.contains("wrote notes.txt"), "{answer}");
        assert!(
            answer.contains("declares no way to build or test it"),
            "the child's write went unverified, so it did not inherit the gate: {answer}"
        );
    }

    /// `#2257`: a write-capable flare runs its child in a worktree beside the lead's tree, and the
    /// gate was anchored on the lead's workspace — so the child's paths fell outside it,
    /// `project_root` dropped them all and the gate returned `Silent` on every flare edit. The tree
    /// that is gated is the tree the child writes.
    #[tokio::test]
    async fn a_write_capable_child_is_gated_on_the_worktree_it_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let lead = tmp.path().join("lead");
        let worktree = tmp.path().join("flare-1");
        std::fs::create_dir_all(&lead).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let provider = Recording::new(
            vec![
                Ok(assistant_calling(
                    "write_file",
                    &json!({"path": "notes.txt", "content": "the child wrote this"}).to_string(),
                )),
                Ok(Message::assistant("wrote notes.txt")),
            ],
            None,
        );
        let tool = tool_with(vec![("local", Arc::clone(&provider))], "local", &lead)
            .with_verify_gate(crate::verify_gate::Gate::Warn, lead.clone());
        tool.store.append("parent", &Message::user("go")).unwrap();
        let child_tools = Arc::new(ToolRegistry::from_config(
            &ToolsConfig::default(),
            worktree.clone(),
        ));
        let outcome = tool
            .run_child(
                child_tools,
                ChildJob {
                    session_id: "flare-child",
                    prompt: "write the note",
                    system: None,
                    route: "local",
                    worker: None,
                    workspace: Some(worktree.as_path()),
                    budget: 4,
                    origin: ChildOrigin::Subagent {
                        parent: "parent",
                        route: "local",
                    },
                },
                &AllowAll,
                &crate::cancel::Cancel::new(),
            )
            .await;
        let answer = outcome.answer.unwrap_or_else(|why| panic!("{why}"));
        assert!(
            worktree.join("notes.txt").is_file(),
            "the child wrote inside its worktree"
        );
        assert!(
            answer.contains("declares no way to build or test it"),
            "the worktree it wrote is the tree the gate judged: {answer}"
        );
    }

    /// Runs `args` as the model of a parent run on session `parent` would.
    async fn call(
        tool: &DelegateTool,
        run: &crate::tools::RunScope,
        approver: &dyn Approver,
        args: Value,
    ) -> Result<String, ToolError> {
        // `delegate` reads the approver and the run, never the registry: the empty one here is
        // a placeholder for a tool that does not route.
        let registry = crate::tools::ToolRegistry::new(4096);
        tool.call_scoped(
            args,
            &CallScope {
                approver,
                run,
                registry: &registry,
                call_id: None,
                authority: Default::default(),
            },
        )
        .await
    }

    fn assistant_calling(tool: &str, args: &str) -> Message {
        Message::assistant_tool_calls(
            None,
            vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: tool.into(),
                    arguments: args.into(),
                },
            }],
        )
    }

    /// `#962`: a child's question is refused in a sentence that names the child.
    ///
    /// A subagent's turn has nowhere to wait for an answer, so the refusal is right — but the
    /// trait's default blames the *run* for being unattended, which sends the model looking for a
    /// way round a wall that is really one layer up. The sentence has to say which subagent, and
    /// the front must not be asked at all.
    #[tokio::test]
    async fn a_subagents_question_is_refused_in_a_sentence_that_names_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Front(AtomicUsize);

        #[async_trait::async_trait]
        impl crate::tools::Approver for Front {
            async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
                crate::approvals::Decision::Allow
            }

            async fn ask(&self, _: &crate::question::Asked) -> crate::question::Answer {
                self.0.fetch_add(1, Ordering::Relaxed);
                crate::question::Answer::answered(["yes".to_string()])
            }
        }

        let front = Front::default();
        let child = ChildApprover {
            inner: &front,
            route: "researcher",
        };
        let asked = crate::question::Asked {
            question: "Which file?".into(),
            options: vec![
                crate::question::Offered {
                    label: "a".into(),
                    description: None,
                },
                crate::question::Offered {
                    label: "b".into(),
                    description: None,
                },
            ],
            multi: false,
        };
        match crate::tools::Approver::ask(&child, &asked).await {
            crate::question::Answer::Declined(why) => {
                assert!(why.contains("researcher"), "names the child: {why}");
                assert!(why.contains("subagent"), "says what it is: {why}");
            }
            other => panic!("a child must not answer on its own: {other:?}"),
        }
        assert_eq!(
            front.0.load(Ordering::Relaxed),
            0,
            "the front was asked on the child's behalf"
        );
    }

    #[tokio::test]
    async fn the_childs_final_text_is_the_tool_result_with_its_own_usage_line() {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(vec![Ok(Message::assistant("the answer"))], Some((120, 7)));
        let tool = tool_with(vec![("big", big.clone())], "big", dir.path());
        let run = crate::tools::RunScope::new("parent1");
        let out = call(&tool, &run, &DenyAll, json!({"prompt": "work it out"}))
            .await
            .unwrap();
        assert_eq!(
            out,
            "the answer\n\nchild usage: 120 prompt / 7 completion tokens, 1 iteration, 0 edits"
        );
        let children = run.children.runs();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].route, "big");
        assert_eq!(
            (children[0].prompt_tokens, children[0].completion_tokens),
            (Some(120), Some(7))
        );
        assert!(!children[0].failed);
        // The child's own session holds its prompt and its answer, and says whose it is.
        let child = tool.store.load(&children[0].session_id).unwrap();
        assert_eq!(child.len(), 2);
        assert_eq!(child[0].content.as_deref(), Some("work it out"));
        let listed = tool.store.list().unwrap();
        let info = listed
            .iter()
            .find(|s| s.id == children[0].session_id)
            .unwrap();
        let origin = info.subagent().unwrap();
        assert_eq!((origin.parent, origin.route), ("parent1", "big"));
    }

    /// A provider that answers nothing until the process ends: the child is inside a model call
    /// when the parent is cancelled, which is the case the flag has to reach.
    #[derive(Default)]
    struct Hanging {
        asked: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ChatProvider for Hanging {
        async fn chat(&self, _messages: &[Message], _tools: &[ToolSpec]) -> crate::Result<Message> {
            // `notify_one`, not `notify_waiters`: a permit is then stored, so a watcher that
            // registers after the request was made still learns about it.
            self.asked.notify_one();
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(Message::assistant("too late"))
        }
    }

    #[tokio::test]
    async fn a_cancelled_parent_stops_the_child_run() {
        let dir = tempfile::tempdir().unwrap();
        let slow = Arc::new(Hanging::default());
        let tool = tool_with_providers(
            vec![("slow", Arc::clone(&slow) as Arc<dyn ChatProvider>)],
            "slow",
            dir.path(),
        );
        let cancel = crate::cancel::Cancel::new();
        let run = crate::tools::RunScope::new("p").cancellable(&cancel);

        // The child must be inside its request before the flag is set, or this proves nothing: the
        // flag would be seen at the run's first checkpoint and no request would be made at all.
        let flag = cancel.clone();
        let notifier = Arc::clone(&slow);
        let canceller = tokio::spawn(async move {
            notifier.asked.notified().await;
            flag.cancel();
        });
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            call(&tool, &run, &DenyAll, json!({"prompt": "work it out"})),
        )
        .await
        .expect("the child stopped at the cancel, not at its own timeout");
        canceller.abort();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the child kept working after the parent was cancelled"
        );
        // The failure is reported the way every child failure is, and it says which one.
        let err = outcome.expect_err("a cancelled child has no answer to give");
        assert!(
            err.to_string().contains("cancelled"),
            "the child's failure names the cancel: {err}"
        );
        // The child's session says it did not finish, so a later run resumes rather than trusts it.
        let children = run.children.runs();
        assert_eq!(children.len(), 1);
        assert!(children[0].failed);
    }

    /// `#3087` §9.4: a `×` on a delegate card stops the child and never the parent run. The child
    /// is handed the **call's** own flag, so the run's `Cancel` is still unset when the child has
    /// stopped — which is the whole point: the parent carries on with its remaining calls.
    #[tokio::test]
    async fn a_call_flag_stops_the_delegate_child_and_leaves_the_run_alone() {
        let dir = tempfile::tempdir().unwrap();
        let slow = Arc::new(Hanging::default());
        let tool = tool_with_providers(
            vec![("slow", Arc::clone(&slow) as Arc<dyn ChatProvider>)],
            "slow",
            dir.path(),
        );
        // No run-level cancel is ever set: only the call's own flag moves.
        let run_cancel = crate::cancel::Cancel::new();
        let calls = crate::cancel::CallCancels::new();
        let run = crate::tools::RunScope::new("p")
            .cancellable(&run_cancel)
            .with_calls(&calls);
        let guard = calls.register("call_delegate");

        // The child has to be inside its request before the flag moves, or this proves nothing.
        let flag = guard.flag();
        let notifier = Arc::clone(&slow);
        let canceller = tokio::spawn(async move {
            notifier.asked.notified().await;
            flag.cancel();
        });
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            // The call id has to be on the scope, because that is how the delegate finds the
            // flag a `×` on its own card flips.
            let registry = crate::tools::ToolRegistry::new(4096);
            tool.call_scoped(
                json!({"prompt": "work it out"}),
                &CallScope {
                    approver: &DenyAll,
                    run: &run,
                    registry: &registry,
                    call_id: Some("call_delegate"),
                    authority: Default::default(),
                },
            )
            .await
        })
        .await
        .expect("the child stopped at the call's flag, not at its own timeout");
        canceller.abort();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the child kept working after its own card was cancelled"
        );
        outcome.expect_err("a cancelled child has no answer to give");
        assert!(
            !run_cancel.is_cancelled(),
            "the run's own flag was never touched: the parent carries on"
        );
        assert!(
            run.children.runs()[0].failed,
            "the child's ledger row says it did not finish"
        );
        drop(guard);
        assert!(!calls.is_running("call_delegate"), "and the row is gone");
    }

    #[tokio::test]
    async fn a_subagents_answer_arrives_as_a_tool_result_with_its_own_usage() {
        let dir = tempfile::tempdir().unwrap();
        let child = Recording::new(vec![Ok(Message::assistant("CHILD ANSWER"))], Some((120, 7)));
        let tool = tool_with(vec![("big", child.clone())], "big", dir.path());
        let mut registry = ToolRegistry::new(4096);
        registry.register(Arc::new(tool), Policy::Ask);
        let parent_provider = Recording::new(
            vec![
                Ok(assistant_calling(
                    "delegate",
                    r#"{"prompt":"find the thing","route":"big"}"#,
                )),
                Ok(Message::assistant("PARENT FINAL")),
            ],
            Some((1000, 50)),
        );
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Agent::new(
            parent_provider.clone(),
            Arc::new(registry),
            store.clone(),
            "parent system".into(),
            5,
        );
        let events = Mutex::new(Vec::new());
        let run = agent
            .run(None, "PARENT USER PROMPT", &AllowAll, &|e| {
                events.lock().unwrap().push(e)
            })
            .await
            .unwrap();
        let events = events.into_inner().unwrap();

        // The child's final text is the tool result, with its usage beside it.
        let want =
            "CHILD ANSWER\n\nchild usage: 120 prompt / 7 completion tokens, 1 iteration, 0 edits";
        let result = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::ToolResult {
                    name,
                    output,
                    is_error,
                    ..
                } if name == "delegate" => Some((output.clone(), *is_error)),
                _ => None,
            })
            .unwrap();
        assert_eq!(result, (want.to_string(), false));
        assert_eq!(run.reply, "PARENT FINAL");

        // The usage is separate: the parent's own requests add up to the parent's numbers,
        // and the child's 120/7 are in `children`, in neither of them.
        let parent_prompt: u64 = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::TurnStats { usage, .. } => usage.prompt_tokens,
                _ => None,
            })
            .sum();
        assert_eq!(parent_prompt, 2000);
        assert_eq!(run.children.len(), 1);
        assert_eq!(
            (
                run.children[0].route.as_str(),
                run.children[0].prompt_tokens,
                run.children[0].completion_tokens,
                run.children[0].iterations,
            ),
            ("big", Some(120), Some(7), 1)
        );

        // The parent's session holds the call and the answer, and nothing of the child.
        let parent = store.load(&run.session_id).unwrap();
        let roles: Vec<_> = parent.iter().map(|m| m.role).collect();
        assert_eq!(parent.len(), 4, "{roles:?}");
        let parent_text: String = parent
            .iter()
            .map(|m| m.content.clone().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(parent_text.contains(want), "{parent_text}");
        assert!(!parent_text.contains("You are a subagent"), "{parent_text}");
        // ...and the child never saw the parent's conversation.
        assert!(!child.texts().iter().any(|t| t.contains("PARENT")));
        assert!(child.texts().iter().any(|t| t == "find the thing"));
        // The child's session is its own row, marked as a child of this one.
        let child_row = store
            .list()
            .unwrap()
            .into_iter()
            .find(|s| s.id == run.children[0].session_id)
            .unwrap();
        assert_ne!(child_row.id, run.session_id);
        assert_eq!(child_row.subagent().unwrap().parent, run.session_id);
    }

    /// A parent whose registry holds `tool`, asking `calls` of its own in the first turn.
    fn parent_calling(
        tool: DelegateTool,
        dir: &std::path::Path,
        calls: Vec<Message>,
        concurrency: usize,
    ) -> (Agent, Arc<Recording>) {
        let mut registry = ToolRegistry::new(4096);
        registry.register(Arc::new(tool), Policy::Ask);
        let mut replies = calls;
        replies.push(Message::assistant("PARENT FINAL"));
        let provider = Recording::new(replies.into_iter().map(Ok).collect(), None);
        let agent = Agent::new(
            provider.clone(),
            Arc::new(registry),
            SessionStore::new(dir.join("sessions")),
            "parent".into(),
            5,
        )
        .with_tool_concurrency(concurrency);
        (agent, provider)
    }

    #[tokio::test]
    async fn a_child_that_fails_is_a_tool_result_and_the_parent_run_carries_on() {
        let dir = tempfile::tempdir().unwrap();
        let broken = Recording::new(vec![Err(Error::Provider("HTTP 503".into()))], None);
        let tool = tool_with(vec![("big", broken)], "big", dir.path());
        let (agent, parent) = parent_calling(
            tool,
            dir.path(),
            vec![assistant_calling("delegate", r#"{"prompt":"x"}"#)],
            1,
        );
        let events = Mutex::new(Vec::new());
        let run = agent
            .run(None, "go", &AllowAll, &|e| events.lock().unwrap().push(e))
            .await
            .expect("the parent run does not fail with its child");
        assert_eq!(run.reply, "PARENT FINAL");
        let result = events
            .into_inner()
            .unwrap()
            .into_iter()
            .find_map(|e| match e {
                AgentEvent::ToolResult {
                    output, is_error, ..
                } => Some((output, is_error)),
                _ => None,
            })
            .unwrap();
        assert!(result.1, "a failed child is an error result");
        assert!(
            result.0.contains("failed") && result.0.contains("HTTP 503"),
            "{}",
            result.0
        );
        assert!(
            parent.texts().iter().any(|t| t.contains("HTTP 503")),
            "the model read the reason"
        );
        assert!(run.children[0].failed);
    }

    #[tokio::test]
    async fn a_parent_that_asks_for_more_children_than_the_cap_in_one_turn_gets_the_cap_not_a_fifth(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(
            (0..MAX_CHILDREN_PER_RUN)
                .map(|_| Ok(Message::assistant("ok")))
                .collect(),
            None,
        );
        let tool = tool_with(vec![("big", big.clone())], "big", dir.path());
        let many = Message::assistant_tool_calls(
            None,
            (0..MAX_CHILDREN_PER_RUN + 1)
                .map(|i| ToolCall {
                    id: format!("c{i}"),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "delegate".into(),
                        arguments: r#"{"prompt":"x"}"#.into(),
                    },
                })
                .collect(),
        );
        // Concurrent calls must not get past the cap together.
        let (agent, _) = parent_calling(tool, dir.path(), vec![many], MAX_CHILDREN_PER_RUN + 1);
        let events = Mutex::new(Vec::new());
        let run = agent
            .run(None, "go", &AllowAll, &|e| events.lock().unwrap().push(e))
            .await
            .unwrap();
        let results: Vec<bool> = events
            .into_inner()
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::ToolResult { is_error, .. } => Some(is_error),
                _ => None,
            })
            .collect();
        assert_eq!(results.iter().filter(|e| **e).count(), 1, "{results:?}");
        assert_eq!(run.children.len(), MAX_CHILDREN_PER_RUN);
        assert_eq!(big.seen.lock().unwrap().len(), MAX_CHILDREN_PER_RUN);
    }

    #[tokio::test]
    async fn a_child_is_told_what_it_is_and_given_only_the_job_and_the_callers_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(vec![Ok(Message::assistant("ok"))], None);
        let tool = tool_with(vec![("big", big.clone())], "big", dir.path());
        let run = crate::tools::RunScope::new("p");
        call(
            &tool,
            &run,
            &DenyAll,
            json!({"prompt": "JOB", "system": "ANSWER IN FRENCH"}),
        )
        .await
        .unwrap();
        let sent = big.seen.lock().unwrap()[0].clone();
        let system = sent[0].content.clone().unwrap();
        assert!(system.contains("You are a subagent"), "{system}");
        assert!(system.ends_with("ANSWER IN FRENCH"), "{system}");
        assert_eq!(
            sent.len(),
            2,
            "the preamble and the prompt, nothing of the parent"
        );
        assert_eq!(sent[1].content.as_deref(), Some("JOB"));
    }

    #[tokio::test]
    async fn a_child_that_reports_no_usage_says_so_instead_of_counting_zero() {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(vec![Ok(Message::assistant("ok"))], None);
        let tool = tool_with(vec![("big", big)], "big", dir.path());
        let out = call(
            &tool,
            &crate::tools::RunScope::new("p"),
            &DenyAll,
            json!({"prompt": "x"}),
        )
        .await
        .unwrap();
        assert!(
            out.ends_with("child usage: tokens not reported by the server, 1 iteration, 0 edits"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn an_unknown_route_is_a_tool_error_listing_the_routes_that_exist() {
        let dir = tempfile::tempdir().unwrap();
        let tool = tool_with(
            vec![
                ("big", Recording::new(vec![], None)),
                ("local", Recording::new(vec![], None)),
            ],
            "big",
            dir.path(),
        );
        let run = crate::tools::RunScope::new("p");
        let e = call(
            &tool,
            &run,
            &DenyAll,
            json!({"prompt": "x", "route": "ghost"}),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolError::Failed(_)), "{e:?}");
        let text = e.to_string();
        assert!(
            text.contains("unknown route `ghost`") && text.contains("big, local"),
            "{text}"
        );
        assert!(
            run.children.runs().is_empty(),
            "a refused call spends no place"
        );
    }

    #[tokio::test]
    async fn the_n_plus_first_child_is_refused_with_a_reason_the_model_can_act_on() {
        let dir = tempfile::tempdir().unwrap();
        let replies = (0..MAX_CHILDREN_PER_RUN + 1)
            .map(|_| Ok(Message::assistant("ok")))
            .collect();
        let tool = tool_with(
            vec![("big", Recording::new(replies, None))],
            "big",
            dir.path(),
        );
        let run = crate::tools::RunScope::new("p");
        for _ in 0..MAX_CHILDREN_PER_RUN {
            call(&tool, &run, &DenyAll, json!({"prompt": "x"}))
                .await
                .unwrap();
        }
        let e = call(&tool, &run, &DenyAll, json!({"prompt": "x"}))
            .await
            .unwrap_err();
        let text = e.to_string();
        assert!(
            text.contains(&format!("already started {MAX_CHILDREN_PER_RUN} subagents"))
                && text.contains("yourself"),
            "{text}"
        );
        assert_eq!(run.children.runs().len(), MAX_CHILDREN_PER_RUN);
        // Another run has a cap of its own.
        call(
            &tool,
            &crate::tools::RunScope::new("other"),
            &DenyAll,
            json!({"prompt": "x"}),
        )
        .await
        .unwrap();
    }

    /// `#2431` re-scoped this: a child that spends its budget is not a failure any more. It comes
    /// back as a *partial* answer — its own summary of what it did and what is left — with the
    /// cost beside it, and the parent judges the work instead of parsing an error string. A child
    /// that really failed still comes back as an error.
    #[tokio::test]
    async fn a_child_that_spends_its_budget_answers_with_a_partial_result_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(
            vec![
                Ok(assistant_calling("read_file", r#"{"path":"nope"}"#)),
                Ok(assistant_calling("read_file", r#"{"path":"nope"}"#)),
            ],
            Some((10, 1)),
        );
        let tool = tool_with(vec![("big", big)], "big", dir.path());
        let run = crate::tools::RunScope::new("p");
        let out = call(
            &tool,
            &run,
            &DenyAll,
            json!({"prompt": "x", "max_iterations": 2}),
        )
        .await
        .expect("a spent budget is partial work, not a failed child");
        assert!(
            out.contains("child usage: 20 prompt / 2 completion tokens, 2 iterations"),
            "{out}"
        );
        assert!(
            out.contains("ran out of its iteration budget"),
            "the parent is told the result is partial: {out}"
        );
        let rows = run.children.runs();
        assert!(!rows[0].failed, "a partial child did not fail");
        assert!(rows[0].partial, "and its row says it stopped at its budget");

        // The other half: a child that really failed is still an error carrying its reason.
        let broken = Recording::new(vec![Err(Error::Provider("HTTP 500".into()))], None);
        let tool = tool_with(vec![("big", broken)], "big", dir.path());
        let e = call(
            &tool,
            &crate::tools::RunScope::new("p"),
            &DenyAll,
            json!({"prompt": "x"}),
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("HTTP 500"), "{e}");
    }

    #[tokio::test]
    async fn a_child_is_offered_the_parents_tools_but_not_delegate() {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(vec![Ok(Message::assistant("ok"))], None);
        let tool = tool_with(vec![("big", big.clone())], "big", dir.path());
        call(
            &tool,
            &crate::tools::RunScope::new("p"),
            &DenyAll,
            json!({"prompt": "x"}),
        )
        .await
        .unwrap();
        let offered = big.offered.lock().unwrap()[0].clone();
        assert!(offered.contains(&"read_file".to_string()), "{offered:?}");
        assert!(!offered.contains(&"delegate".to_string()), "{offered:?}");
        assert!(!tool
            .tools
            .advertised_names()
            .contains(&"delegate".to_string()));
    }

    const FAKE_KEY: &str = "sk-proj-ZmFrZWtleWZvcnRlc3RzMDEyMzQ1Njc4OQ";

    /// A child that reads a file holding a key, run under `hooks`; returns what the child's
    /// model was sent on its second request and what its session stored.
    async fn child_reads_a_key(hooks: LoopHooks) -> (String, String, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("env.txt"),
            format!("key = {FAKE_KEY}\nplain\n"),
        )
        .unwrap();
        let big = Recording::new(
            vec![
                Ok(assistant_calling("read_file", r#"{"path":"env.txt"}"#)),
                Ok(Message::assistant("read it")),
            ],
            None,
        );
        let tool = tool_with(vec![("big", big.clone())], "big", dir.path()).with_hooks(hooks);
        let run = crate::tools::RunScope::new("parent");
        call(&tool, &run, &DenyAll, json!({"prompt": "read env.txt"}))
            .await
            .unwrap();
        let sent = big.seen.lock().unwrap()[1]
            .iter()
            .filter_map(|m| m.content.clone())
            .collect::<Vec<_>>()
            .join("\n");
        let id = run.children.runs()[0].session_id.clone();
        let stored = tool
            .store
            .load(&id)
            .unwrap()
            .iter()
            .filter_map(|m| m.content.clone())
            .collect::<Vec<_>>()
            .join("\n");
        (sent, stored, id)
    }

    #[tokio::test]
    async fn a_childs_tool_output_is_redacted_when_the_parent_has_the_redact_hook() {
        // One hook named, so this proves the child inherited `redact-secrets` rather than
        // counting whatever the default order happens to be.
        let cfg = crate::config::Config::from_toml_str("[hooks]\norder = [\"redact-secrets\"]\n")
            .unwrap();
        let hooks = crate::hooks::from_config_reporting(
            &cfg,
            &crate::session::SessionStore::new(
                std::env::temp_dir().join(format!("eclipse-delegate-{}", std::process::id())),
            ),
            crate::hooks::Reporting::to(Arc::new(|_| {})),
        )
        .unwrap();
        assert_eq!(hooks.len(), 1);
        let (sent, stored, _) = child_reads_a_key(hooks).await;
        assert!(sent.contains("key = [redacted:api-key]"), "{sent}");
        assert!(!sent.contains(FAKE_KEY), "the child's model read the key");
        assert!(stored.contains("[redacted:api-key]"), "{stored}");
        assert!(
            !stored.contains(FAKE_KEY),
            "the child's session stored the key"
        );
    }

    #[tokio::test]
    async fn a_child_with_no_hooks_reads_the_file_as_it_is() {
        let (sent, stored, _) = child_reads_a_key(LoopHooks::default()).await;
        assert!(sent.contains(FAKE_KEY), "{sent}");
        assert!(stored.contains(FAKE_KEY), "{stored}");
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<(String, String)>>);

    #[async_trait]
    impl Approver for Recorder {
        async fn decide(&self, call: &crate::approvals::Pending) -> crate::approvals::Decision {
            self.0
                .lock()
                .unwrap()
                .push((call.tool.clone(), call.summary.clone()));
            crate::approvals::Decision::Deny("no".to_string())
        }
    }

    #[tokio::test]
    async fn a_childs_own_approvals_reach_the_same_approver_marked_as_the_childs() {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(
            vec![
                // A command the shell is actually asked about: `echo hi` would simply run, and a
                // test that watched it reach the approver would be watching a prompt that no
                // longer exists.
                Ok(assistant_calling(
                    "shell",
                    r#"{"command":"rm -rf the-build"}"#,
                )),
                Ok(Message::assistant("it was declined")),
            ],
            None,
        );
        let tool = tool_with(vec![("big", big.clone())], "big", dir.path());
        let approver = Recorder::default();
        let out = call(
            &tool,
            &crate::tools::RunScope::new("p"),
            &approver,
            json!({"prompt": "x"}),
        )
        .await
        .unwrap();
        assert!(out.starts_with("it was declined"), "{out}");
        let asked = approver.0.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].0, "shell");
        assert!(
            asked[0].1.starts_with("[subagent on big] "),
            "{}",
            asked[0].1
        );
        assert!(
            big.texts().iter().any(|t| t.contains("declined")),
            "the child read the refusal as a tool result"
        );
    }

    /// A lead whose registry holds the readers and nothing else, so `policy_and_disabled` answers
    /// `None` for `write_file` and `patch` — the state the flare registry read as "allowed".
    fn readers_only(dir: &std::path::Path, policy: Policy) -> DelegateTool {
        let mut tools = crate::tools::ToolRegistry::new(4096);
        tools.register(
            Arc::new(crate::tools::ReadFile::new(
                crate::tools::ReadRoots::new(dir, []),
                4096,
            )),
            policy,
        );
        tools.register(
            Arc::new(crate::tools_search::SearchFiles::new(
                dir.to_path_buf(),
                4096,
            )),
            policy,
        );
        let providers = Fixed {
            routes: vec![(
                "big".to_string(),
                Recording::new(vec![], None) as Arc<dyn ChatProvider>,
            )],
            default: "big".to_string(),
        };
        DelegateTool::new(
            Arc::new(providers),
            Arc::new(tools),
            SessionStore::new(dir.join("sessions")),
            DelegateSettings {
                max_output_bytes: 4096,
                max_malformed_calls: 3,
                max_identical_calls: 0,
                tool_concurrency: 1,
                lock_wait: Duration::from_secs(1),
            },
            Arc::new(crate::worker::Set::default()),
            (crate::verify_gate::Gate::Off, std::path::PathBuf::from(".")),
            crate::config::ToolImages::default(),
        )
    }

    /// `#845`: `allowed_for_worktree` treated `None` — a tool the lead does not have at all — as
    /// allowed, so a lead registry without `write_file` and `patch` minted both for every flare, with
    /// no prompt and no way for the operator to have said no.
    #[test]
    fn a_flare_gets_no_write_tool_the_lead_does_not_have() {
        let dir = tempfile::tempdir().unwrap();
        let tool = readers_only(dir.path(), Policy::Allow);
        let reg = tool.flare_write_registry(dir.path(), 0);
        let names = reg.names();
        assert!(
            !names.iter().any(|n| n == "write_file"),
            "a lead without `write_file` cannot hand a flare one: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "patch"),
            "a lead without `patch` cannot hand a flare one: {names:?}"
        );
        // The readers it does have are still there.
        assert!(names.iter().any(|n| n == "read_file"), "{names:?}");
    }

    /// The other half of `#845`: a re-rooted reader was registered `Allow` whatever the lead said, so
    /// `read_file = ask` became a flare reading files with nobody asked.
    #[test]
    fn a_flare_reader_keeps_the_leads_policy() {
        let dir = tempfile::tempdir().unwrap();
        let tool = readers_only(dir.path(), Policy::Ask);
        let reg = tool.flare_write_registry(dir.path(), 0);
        assert_eq!(
            reg.policy_and_disabled("read_file"),
            Some((Policy::Ask, false))
        );
        assert_eq!(
            reg.policy_and_disabled("search_files"),
            Some((Policy::Ask, false))
        );
    }

    /// An approver that never answers, the way an unattended run or a closed dashboard does.
    struct Deferring;

    #[async_trait]
    impl Approver for Deferring {
        async fn decide(&self, _call: &crate::approvals::Pending) -> crate::approvals::Decision {
            crate::approvals::Decision::Defer
        }
    }

    /// `#866`: a deferred call inside a child recorded a durable approval against the child's session
    /// and failed the child, while the parent's `delegate` call had no way to resume either. The child
    /// is told no, in words it can act on, and nothing is left waiting.
    #[tokio::test]
    async fn a_childs_call_that_nobody_answers_is_refused_instead_of_left_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(
            vec![
                Ok(assistant_calling(
                    "shell",
                    r#"{"command":"rm -rf the-build"}"#,
                )),
                Ok(Message::assistant("it was declined")),
            ],
            None,
        );
        let tool = tool_with(vec![("big", big.clone())], "big", dir.path());
        let run = crate::tools::RunScope::new("p");
        let out = call(&tool, &run, &Deferring, json!({"prompt": "x"}))
            .await
            .expect("the parent's delegate call finishes");
        assert!(out.starts_with("it was declined"), "{out}");
        assert!(
            big.texts().iter().any(|t| t.contains("cannot wait")),
            "the child is told why: {:?}",
            big.texts()
        );
        let id = run.children.runs()[0].session_id.clone();
        let waiting = tool.store.pending_calls(&id).unwrap();
        assert_eq!(
            waiting.iter().filter(|row| row.is_waiting()).count(),
            0,
            "no approval row is left for a child nothing can resume"
        );
    }

    #[tokio::test]
    async fn wrong_typed_arguments_are_invalid_args_naming_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let tool = tool_with(
            vec![("big", Recording::new(vec![], None))],
            "big",
            dir.path(),
        );
        let run = crate::tools::RunScope::new("p");
        for (args, key) in [
            (json!({}), "prompt"),
            (json!({"prompt": 3}), "prompt"),
            (json!({"prompt": "  "}), "prompt"),
            (json!({"prompt": "x", "route": 3}), "route"),
            (json!({"prompt": "x", "system": []}), "system"),
            (
                json!({"prompt": "x", "max_iterations": "8"}),
                "max_iterations",
            ),
            (
                json!({"prompt": "x", "max_iterations": 0}),
                "max_iterations",
            ),
            (
                json!({"prompt": "x", "max_iterations": 21}),
                "max_iterations",
            ),
            (
                json!({"prompt": "x", "max_iterations": 1.5}),
                "max_iterations",
            ),
        ] {
            let e = call(&tool, &run, &DenyAll, args.clone()).await.unwrap_err();
            assert!(
                matches!(e, ToolError::InvalidArgs(_)) && e.to_string().contains(key),
                "{args}: {e}"
            );
        }
        assert!(run.children.runs().is_empty());
    }

    #[test]
    fn the_approval_summary_names_the_route_the_first_line_and_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let tool = tool_with(
            vec![
                ("big", Recording::new(vec![], None)),
                ("local", Recording::new(vec![], None)),
            ],
            "big",
            dir.path(),
        );
        let s =
            tool.describe_call(&json!({"prompt": "Audit the parser\nthen the lexer\nand more"}));
        assert_eq!(
            s,
            "delegate to a subagent on route `big`: \"Audit the parser\" (+2 more lines) \
             (up to 6 iterations)"
        );
        let s = tool.describe_call(
            &json!({"prompt": "x", "route": "local", "max_iterations": 3, "system": "be brief"}),
        );
        assert!(
            s.contains("route `local`")
                && s.contains("up to 3 iterations, with its own system prompt"),
            "{s}"
        );
        // It runs before the arguments are checked, so a bad one must not break it.
        let s = tool.describe_call(&json!({"prompt": 3, "route": 4, "max_iterations": "x"}));
        assert!(
            s.contains("(invalid route)") && s.contains("(invalid)"),
            "{s}"
        );
        let long = "x".repeat(500);
        assert!(tool.describe_call(&json!({ "prompt": long })).len() < 260);
    }

    #[test]
    fn the_delegate_policy_defaults_to_ask() {
        assert_eq!(ToolsConfig::default().delegate, Policy::Ask);
    }

    #[test]
    fn the_description_lists_the_routes_and_says_which_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let tool = tool_with(
            vec![
                ("big", Recording::new(vec![], None)),
                ("local", Recording::new(vec![], None)),
            ],
            "local",
            dir.path(),
        );
        let d = tool.description();
        assert!(
            d.contains("`big` (big-model)") && d.contains("Default: `local`"),
            "{d}"
        );
    }

    #[tokio::test]
    async fn an_answer_too_long_for_the_output_cap_is_cut_but_keeps_the_usage_line() {
        let dir = tempfile::tempdir().unwrap();
        let big = Recording::new(
            vec![Ok(Message::assistant("a".repeat(10_000)))],
            Some((5, 5)),
        );
        let tool = tool_with(vec![("big", big)], "big", dir.path());
        let out = call(
            &tool,
            &crate::tools::RunScope::new("p"),
            &AllowAll,
            json!({"prompt": "x"}),
        )
        .await
        .unwrap();
        assert!(out.len() <= 4096, "{}", out.len());
        assert!(out.contains("[output truncated]"));
        assert!(out.ends_with("child usage: 5 prompt / 5 completion tokens, 1 iteration, 0 edits"));
    }

    #[test]
    fn the_readout_sums_the_children_and_says_how_many_failed() {
        assert_eq!(describe_children(&[]), None);
        let run = |route: &str, p, c, i, failed| ChildRun {
            route: route.into(),
            session_id: "s".into(),
            prompt_tokens: p,
            completion_tokens: c,
            iterations: i,
            failed,
            partial: false,
        };
        let spent = ChildRun {
            route: "slow".into(),
            session_id: "s2".into(),
            prompt_tokens: Some(50),
            completion_tokens: Some(5),
            iterations: 4,
            failed: false,
            partial: true,
        };
        let one = describe_children(&[run("big", Some(100), Some(10), 2, false)]).unwrap();
        assert_eq!(
            one,
            "delegated: 1 subagent (big) \u{2014} child usage: 100 prompt / 10 completion tokens, 2 iterations"
        );
        let two = describe_children(&[
            run("big", Some(100), Some(10), 2, false),
            run("local", None, None, 1, true),
        ])
        .unwrap();
        assert_eq!(
            two,
            "delegated: 2 subagents (big, local; 1 failed) \u{2014} child usage: 100 prompt / 10 completion tokens, 3 iterations"
        );
        let none = describe_children(&[run("big", None, None, 1, false)]).unwrap();
        assert!(none.contains("tokens not reported by the server"), "{none}");
        // `#2431`: a child that stopped on its budget is said to be at its budget, not failed —
        // the parent reads the count before it reads the answer.
        let at_budget = describe_children(&[spent]).unwrap();
        assert!(
            at_budget.contains("1 at its budget") && !at_budget.contains("failed"),
            "{at_budget}"
        );
    }

    /// `#1534`: `dispatch_scoped` resolves what the filesystem says about the paths a call names
    /// and hands it to the gate and the judge in `Pending::facts`. The `Pending` rebuilt for a
    /// child dropped them, so inside a subagent a judge could not contradict a refusal about a
    /// file it had no facts for.
    #[test]
    fn a_childs_approval_request_keeps_the_facts_the_parent_resolved() {
        struct Allow;

        #[async_trait::async_trait]
        impl crate::tools::Approver for Allow {
            async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
                crate::approvals::Decision::Allow
            }
        }

        let inner = Allow;
        let child = ChildApprover {
            inner: &inner,
            route: "writer",
        };
        let parent = crate::approvals::Pending::new(
            "call-1",
            "write_file",
            "write notes.md".to_string(),
            "{}".to_string(),
        )
        .with_facts(vec![
            "notes.md: not there yet, inside the workspace".to_string()
        ]);
        let marked = child.marked(&parent);
        assert_eq!(marked.summary, "[subagent on writer] write notes.md");
        assert_eq!(
            marked.facts, parent.facts,
            "the facts travel with the request"
        );
    }

    /// `#3240`: `delegate` preloads workspace-confined `files` (`path` or `path:start-end`),
    /// enforces byte capping, and refuses escaping paths/symlinks and invalid ranges.
    #[tokio::test]
    async fn preloaded_files_confine_to_workspace_slice_line_ranges_and_enforce_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/a.rs"), "line1\nline2\nline3\nline4\n").unwrap();
        std::fs::write(ws.join("src/big.rs"), "long line of code\n".repeat(300)).unwrap();
        let outside = dir.path().join("secret.txt");
        std::fs::write(&outside, "top secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, ws.join("src/escape.txt")).unwrap();

        let big = Recording::new(vec![Ok(Message::assistant("patched"))], Some((40, 5)));
        let tools = Arc::new(ToolRegistry::from_config(
            &ToolsConfig::default(),
            ws.clone(),
        ));
        let tool = DelegateTool::new(
            Arc::new(Fixed {
                routes: vec![("big".into(), big.clone())],
                default: "big".into(),
            }),
            tools,
            SessionStore::new(dir.path().join("sessions")),
            DelegateSettings {
                max_output_bytes: 4096,
                max_malformed_calls: 3,
                max_identical_calls: 3,
                tool_concurrency: 2,
                lock_wait: Duration::from_secs(1),
            },
            Arc::new(crate::worker::Set::default()),
            (crate::verify_gate::Gate::Off, ws.clone()),
            crate::config::ToolImages::Native,
        );

        let run = crate::tools::RunScope::new("p-preload");
        let _ = call(
            &tool,
            &run,
            &AllowAll,
            json!({
                "prompt": "edit line2",
                "files": ["src/a.rs:2-3"]
            }),
        )
        .await
        .unwrap();
        let sent = big.texts().join("\n");
        assert!(
            sent.contains("### Preloaded file: `src/a.rs` (lines 2-3)"),
            "{sent}"
        );
        assert!(sent.contains("line2\nline3\n"), "{sent}");
        assert!(!sent.contains("line1"), "{sent}");
        assert!(!sent.contains("line4"), "{sent}");

        // Escaping paths, absolute paths, symlinks outside workspace, and bad ranges are refused.
        for bad in [
            "../secret.txt",
            "/etc/passwd",
            "src/a.rs:5-2",
            "src/a.rs:0-2",
            #[cfg(unix)]
            "src/escape.txt",
        ] {
            let err = call(
                &tool,
                &run,
                &AllowAll,
                json!({ "prompt": "x", "files": [bad] }),
            )
            .await
            .expect_err(&format!("expected refusal for {bad}"));
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "refusal for {bad}: {err:?}"
            );
        }

        // Byte cap truncates oversized preloaded files cleanly.
        let capped = preload_files(&ws, &["src/big.rs".to_string()], 256).unwrap();
        assert!(capped.len() <= 256, "len = {}", capped.len());
        assert!(
            capped.contains("[preloaded file truncated at byte cap]"),
            "{capped}"
        );
    }

    /// `#3240`: the `delegate` footer reports the child's actual edit/file count from its write
    /// ledger (never trusting prose claims) and injects a zero-edit budget nudge at 2 turns left.
    #[tokio::test]
    async fn delegate_footer_reports_ledger_edits_and_nudges_zero_edit_write_child() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("note.txt"), "hello\n").unwrap();

        let write_call = |id: &str, content: &str| {
            Message::assistant_tool_calls(
                None,
                vec![ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "write_file".into(),
                        arguments: json!({"path": "note.txt", "content": content}).to_string(),
                    },
                }],
            )
        };
        let read_call = |id: &str| {
            Message::assistant_tool_calls(
                None,
                vec![ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "read_file".into(),
                        arguments: json!({"path": "note.txt"}).to_string(),
                    },
                }],
            )
        };

        // Child 1 performs 2 writes to 1 file -> footer reports `2 edits in 1 file`.
        let writer = Recording::new(
            vec![
                Ok(write_call("w1", "v1\n")),
                Ok(write_call("w2", "v2\n")),
                Ok(Message::assistant("done writing")),
            ],
            Some((100, 20)),
        );
        // Child 2 reads for 2 turns (hitting turn 3 of 4 with 0 edits -> receives zero-edit nudge),
        // then lies in prose that it edited 5 files -> footer still reports `0 edits`.
        let wanderer = Recording::new(
            vec![
                Ok(read_call("r1")),
                Ok(read_call("r2")),
                Ok(Message::assistant("I edited 5 files!")),
            ],
            Some((50, 10)),
        );
        let tools_cfg = ToolsConfig {
            write_file: Policy::Allow,
            read_file: Policy::Allow,
            ..ToolsConfig::default()
        };
        let tools = Arc::new(ToolRegistry::from_config(&tools_cfg, ws.clone()));
        let tool = DelegateTool::new(
            Arc::new(Fixed {
                routes: vec![
                    ("writer".into(), writer.clone()),
                    ("wanderer".into(), wanderer.clone()),
                ],
                default: "writer".into(),
            }),
            tools,
            SessionStore::new(dir.path().join("sessions")),
            DelegateSettings {
                max_output_bytes: 4096,
                max_malformed_calls: 3,
                max_identical_calls: 3,
                tool_concurrency: 2,
                lock_wait: Duration::from_secs(1),
            },
            Arc::new(crate::worker::Set::default()),
            (crate::verify_gate::Gate::Off, ws),
            crate::config::ToolImages::Native,
        );
        let run = crate::tools::RunScope::new("p-edits");

        let out1 = call(
            &tool,
            &run,
            &AllowAll,
            json!({"prompt": "update note", "route": "writer", "max_iterations": 4}),
        )
        .await
        .unwrap();
        assert!(out1.contains("2 edits in 1 file"), "{out1}");

        let out2 = call(
            &tool,
            &run,
            &AllowAll,
            json!({"prompt": "update note", "route": "wanderer", "max_iterations": 4}),
        )
        .await
        .unwrap();
        assert!(out2.contains(", 0 edits"), "{out2}");
        let wanderer_prompts = wanderer.texts().join("\n");
        assert!(
            wanderer_prompts.contains("2 turns left and 0 edits made"),
            "write-capable child with 0 edits must receive zero-edit budget nudge: {wanderer_prompts}"
        );
    }
}
