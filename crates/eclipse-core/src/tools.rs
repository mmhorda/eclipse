//! Tool registry, dispatch and the built-in (gated) tools.
//!
//! Every tool is registered with a [`Policy`]. `Deny` tools are not advertised to the
//! model and never run; `Ask` tools run only if the front-end's [`Approver`] agrees.

use crate::config::{FetchHtml, Policy, ToolsConfig};
use crate::plugins::{Hooks, Verdict};
use crate::tools_defer::matches_pattern;
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

/// `~` and `/` are the two characters a JSON Pointer escapes; tool names avoid them today,
/// but a name is a string and this keeps `$ref` honest for a plugin that does not.
fn json_pointer_token(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("{0}")]
    Failed(String),
    /// The gate has not answered (`#369`). Not something the model should read: `tool_call` — the
    /// only route to a deferred tool — re-dispatches inside a tool, and its one channel back is an
    /// error. [`ToolRegistry::dispatch_scoped`] turns this back into
    /// [`ToolOutcome::awaiting`](ToolOutcome), so a nested call pauses the turn exactly like a
    /// top-level one instead of collapsing into "failed" and letting the run carry on.
    #[error("{0}")]
    Deferred(String),
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema for the arguments object.
    fn parameters(&self) -> Value;
    /// Human-readable one-liner shown when asking for approval.
    fn describe_call(&self, args: &Value) -> String {
        format!("{} {}", self.name(), args)
    }
    /// Whether this particular call is put to the [`Approver`] under `Policy::Ask`. Every call
    /// is, unless a tool says otherwise: the answer is per call because one tool can have a
    /// side-effect-free form (the `script` tool's listing) beside a form that runs code. `deny`
    /// and `disabled` are not affected — they never run anything.
    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }
    /// [`needs_approval`](Self::needs_approval) for a tool whose answer depends on the run it is
    /// part of — `memory` asks only when the write carries a run of a tool result from *this*
    /// turn (`#482`), and "this turn" is the run's own buffer (`#549`). The default has no run to
    /// read, so it keeps the plain answer.
    fn needs_approval_scoped(&self, args: &Value, _run: &RunScope) -> bool {
        self.needs_approval(args)
    }
    /// [`describe_call`](Self::describe_call) for a tool whose one-liner can say more with the run
    /// in hand — `memory` names the tool result the write copies from (`#482`), which is the whole
    /// reason the prompt exists. The default has nothing to add.
    fn describe_call_scoped(&self, args: &Value, _run: &RunScope) -> String {
        self.describe_call(args)
    }
    /// `#1112`: what the filesystem says about the paths this call names, for a gate that has to
    /// rule on it.
    ///
    /// The `smart` judge is given the person's ask and the call, and nothing else — so a call whose
    /// safety depends on whether a file exists is a question it was never given the means to
    /// answer, and a `deny` invented a premise ("the file does not exist yet") that was false while
    /// being final. These are one-line statements of observable state, resolved by the tool that
    /// owns the root: a `stat`, no model call, no tokens.
    fn facts(&self, _args: &Value) -> Vec<String> {
        Vec::new()
    }
    async fn call(&self, args: Value) -> Result<String, ToolError>;
    /// [`call`](Self::call) for a tool that needs to know which run it is part of: who may be
    /// asked, which session it belongs to, how many children the run has started. Almost no
    /// tool does, so the default ignores the scope.
    async fn call_scoped(&self, args: Value, _scope: &CallScope<'_>) -> Result<String, ToolError> {
        self.call(args).await
    }

    /// [`call_scoped`](Self::call_scoped) for a tool whose answer is more than text (`#1190`).
    ///
    /// A picture cannot ride in a `String`, so a tool that has one overrides this; every other
    /// tool keeps `call`/`call_scoped` and gets the text-only shape for free. The dispatcher is the
    /// only caller — nothing downstream should branch on which of the two a tool implemented.
    async fn call_output(
        &self,
        args: Value,
        scope: &CallScope<'_>,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(self.call_scoped(args, scope).await?))
    }
}

/// What one run is, as far as a tool that starts children needs to know.
#[derive(Default)]
pub struct RunScope {
    /// The session the run is writing to. A child session records it as its parent.
    pub session: String,
    /// The children this run has started so far.
    pub children: crate::tools_delegate::ChildLedger,
    /// The run's cancellation flag, so a tool that starts *another agent* can give it the same one.
    /// A work that outlives the run that asked for it is exactly what cancellation is about.
    pub cancel: crate::cancel::Cancel,
    /// `#3087`: the per-call cancel registry. The loop registers a call before dispatching it and
    /// races that dispatch on the call's own flag, so a front holding this (the dashboard's
    /// `LiveRun`, the terminal's running flight) stops one call and the rest of the batch runs on.
    /// One registry per run, for the reason `cancel` is one per run: a second run must never see
    /// another run's flags.
    pub calls: crate::cancel::CallCancels,
    /// Tool results observed during this run, read by [`MemoryTool`](crate::tools_memory::MemoryTool)
    /// so a write overlapping one of them asks first (`#482`). One buffer per run, not one per
    /// agent: two runs on the same agent used to clear each other's observations, which approved
    /// a write of untrusted output without a prompt (`#549`).
    pub turn_results: Arc<crate::tools_memory::TurnResults>,
    /// `#2378`: the run's steer queue, so a blocking tool call (a foreground `shell` command) can
    /// stop on a new message instead of holding the turn until the command dies. `None` for a run
    /// with no front that steers.
    pub steer: Option<crate::steer::Steer>,
    /// The paths this run has written, in the order it wrote them (`#1295`).
    ///
    /// The same one-ledger rule as `turn_results`, and for the same reason: it was a local `Vec` in
    /// the run loop until `#1620`, which is fine until a *tool* has to read it. The `diagnostics`
    /// tool asks "what did this run write", and the only honest answer is the list the verify gate
    /// already judges — a second copy, or a reconstruction from session history, is a second truth.
    pub writes: RunWrites,
    /// `#3253`: the session's tool-output spill directory, so tools that cap their own answer
    /// (`skill_view`) can still write the full text to disk and name the path in the cut notice.
    pub spill: Option<Spill>,
    /// `#3253`: skills already loaded verbatim in the active request window, keyed by
    /// `(name, path)` so repeated `skill_view` calls return a short back-reference instead of
    /// re-injecting up to 32 KiB.
    pub loaded_skills: LoadedSkills,
}

/// Marker embedded in a deduplicated `skill_view` back-reference (`#3253`).
pub const SKILL_ALREADY_LOADED_MARKER: &str = " — already loaded verbatim at message #";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LoadedSkill {
    seq: u64,
    full_fingerprint: Option<u64>,
    displayed_fingerprint: u64,
}

/// Active-window index of verbatim `skill_view` loads for the current run (`#3253`).
///
/// Rebuilt from the assembled request window before tool dispatch so compaction and pruning
/// automatically invalidate entries that are no longer visible to the model.
#[derive(Debug, Default)]
pub struct LoadedSkills {
    inner: std::sync::Mutex<std::collections::HashMap<(String, Option<String>), LoadedSkill>>,
}

impl LoadedSkills {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a verbatim skill load directly (primarily for scoped unit tests).
    pub fn record(&self, name: &str, path: Option<&str>, full_fingerprint: u64, seq: u64) {
        let mut inner = self.lock();
        inner.insert(
            (name.to_string(), path.map(str::to_string)),
            LoadedSkill {
                seq,
                full_fingerprint: Some(full_fingerprint),
                displayed_fingerprint: full_fingerprint,
            },
        );
    }

    /// Rebuild the index strictly from the messages currently present in the active request window.
    pub fn sync_from_messages(&self, messages: &[crate::message::Message]) {
        let mut calls: std::collections::HashMap<&str, (String, Option<String>)> =
            std::collections::HashMap::new();
        let mut next: std::collections::HashMap<(String, Option<String>), LoadedSkill> =
            std::collections::HashMap::new();
        for msg in messages {
            match msg.role {
                crate::message::Role::Assistant => {
                    for tc in &msg.tool_calls {
                        if tc.function.name != "skill_view" {
                            continue;
                        }
                        let Ok(args) = serde_json::from_str::<Value>(&tc.function.arguments) else {
                            continue;
                        };
                        let Some(name) = args.get("name").and_then(Value::as_str) else {
                            continue;
                        };
                        let path = args
                            .get("path")
                            .filter(|v| !v.is_null())
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        calls.insert(tc.id.as_str(), (name.to_string(), path));
                    }
                }
                crate::message::Role::Tool => {
                    let (Some(call_id), Some(seq), Some(text)) =
                        (msg.tool_call_id.as_deref(), msg.seq, msg.content.as_deref())
                    else {
                        continue;
                    };
                    let Some(key) = calls.get(call_id) else {
                        continue;
                    };
                    if !text.starts_with("# skill: ") || text.contains(SKILL_ALREADY_LOADED_MARKER)
                    {
                        continue;
                    }
                    let displayed_fingerprint = crate::memory_bank::fingerprint(text);
                    let full_fingerprint = extract_spill_fingerprint(text).or_else(|| {
                        if text.contains(TRUNCATION_MARKER) {
                            None
                        } else {
                            Some(displayed_fingerprint)
                        }
                    });
                    next.insert(
                        key.clone(),
                        LoadedSkill {
                            seq,
                            full_fingerprint,
                            displayed_fingerprint,
                        },
                    );
                }
                _ => {}
            }
        }
        *self.lock() = next;
    }

    /// Look up an already-loaded skill whose active-window content matches the current on-disk
    /// rendering. Returns the visible message `#seq` when unchanged.
    pub fn find(
        &self,
        name: &str,
        path: Option<&str>,
        full_fingerprint: u64,
        displayed_fingerprint: u64,
    ) -> Option<u64> {
        let inner = self.lock();
        let entry = inner.get(&(name.to_string(), path.map(str::to_string)))?;
        match entry.full_fingerprint {
            Some(prev) if prev == full_fingerprint => Some(entry.seq),
            Some(_) => None,
            None if entry.displayed_fingerprint == displayed_fingerprint => Some(entry.seq),
            None => None,
        }
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<(String, Option<String>), LoadedSkill>>
    {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Recover the 64-bit content fingerprint from a spill notice written by [`Spill::path`].
fn extract_spill_fingerprint(text: &str) -> Option<u64> {
    const PREFIX: &str = "[output truncated: the whole ";
    const MID: &str = " bytes are in ";
    const SUFFIX: &str = " — read_file opens it]";
    let start = text.find(PREFIX)?;
    let rest = &text[start + PREFIX.len()..];
    let mid = rest.find(MID)?;
    let after_mid = &rest[mid + MID.len()..];
    let end = after_mid.find(SUFFIX)?;
    let path_str = &after_mid[..end];
    let file_name = path_str.rsplit(['/', '\\']).next()?;
    let hex = file_name.strip_suffix(".txt")?;
    if hex.len() != 16 {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// The run's write ledger.
///
/// One entry per path, in insertion order — an `IndexSet` without the dependency, because both
/// readers care about order: the gate's tests assert the order the run wrote in, and the block
/// `diagnostics` renders names the files as it walked them.
///
/// It also remembers whether `diagnostics` has already answered for everything in it, which is how
/// the run-end rung (`#1620`) avoids running the same build twice in one turn. A write clears the
/// mark, because after a write the answer is stale by definition.
#[derive(Debug)]
pub struct RunWrites {
    inner: std::sync::Mutex<Writes>,
    /// The moment the run that owns this ledger began (`#1659`).
    ///
    /// The run loop keeps its own `run_started` for the gate, and the `diagnostics` tool used to
    /// pass `SystemTime::now()` — which made every recipe look older than the question, so a run
    /// whose own write had put the recipe there could have its `build` executed. One ledger, one
    /// clock: this is the moment the scope was made, before any tool could have run.
    started: std::time::SystemTime,
}

impl Default for RunWrites {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Default)]
struct Writes {
    paths: Vec<PathBuf>,
    /// Total successful write/patch calls recorded in this run (`#3240`).
    edits: usize,
    /// The ledger's length when the `diagnostics` tool last answered for it.
    diagnosed: Option<usize>,
}

impl RunWrites {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(Writes::default()),
            started: std::time::SystemTime::now(),
        }
    }

    /// When the run that owns this ledger began (`#1659`).
    pub fn started(&self) -> std::time::SystemTime {
        self.started
    }

    /// Record a write that has happened, at the path the tool resolved.
    pub fn push(&self, path: PathBuf) {
        let mut inner = self.lock();
        inner.edits += 1;
        if !inner.paths.contains(&path) {
            inner.paths.push(path);
        }
        inner.diagnosed = None;
    }

    /// Every path this run has written, in order.
    pub fn snapshot(&self) -> Vec<PathBuf> {
        self.lock().paths.clone()
    }

    pub fn len(&self) -> usize {
        self.lock().paths.len()
    }

    /// Total write/patch operations recorded in this run (`#3240`).
    pub fn edits(&self) -> usize {
        self.lock().edits
    }

    pub fn is_empty(&self) -> bool {
        self.lock().paths.is_empty()
    }

    /// `diagnostics` answered for the ledger as it stands — whatever the answer was, including
    /// "there is no recipe here": what the mark buys is that the run-end rung does not say the same
    /// thing again, not that anything was proven.
    pub fn mark_diagnosed(&self) {
        let mut inner = self.lock();
        inner.diagnosed = Some(inner.paths.len());
    }

    /// Whether `diagnostics` has already answered for every file this run has written — so the
    /// run-end rung would only repeat it.
    pub fn diagnosed(&self) -> bool {
        let inner = self.lock();
        !inner.paths.is_empty() && inner.diagnosed == Some(inner.paths.len())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Writes> {
        // A panic while holding the ledger is a bug in a tool call, not a reason for every later
        // write to fail: the list is still the best record of what happened.
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl RunScope {
    pub fn new(session: &str) -> Self {
        Self {
            session: session.to_string(),
            children: crate::tools_delegate::ChildLedger::default(),
            cancel: crate::cancel::Cancel::new(),
            calls: crate::cancel::CallCancels::new(),
            turn_results: Arc::default(),
            writes: RunWrites::new(),
            steer: None,
            spill: None,
            loaded_skills: LoadedSkills::new(),
        }
    }

    /// `#3253`: attach the session's tool-output spill directory to this run scope.
    pub fn with_spill(mut self, spill: Option<Spill>) -> Self {
        self.spill = spill;
        self
    }

    /// The same scope, carrying the run's cancellation flag.
    pub fn cancellable(mut self, cancel: &crate::cancel::Cancel) -> Self {
        self.cancel = cancel.clone();
        self
    }

    /// `#3087`: the same scope, carrying the per-call cancel registry the run was given.
    ///
    /// The handle the run is handed and the registry a surface keeps a row of have to be the same
    /// one — `#2374`'s lesson for `steer`, and it holds here for the same reason: a registry built
    /// inside the run is a map no `×` can ever reach.
    pub fn with_calls(mut self, calls: &crate::cancel::CallCancels) -> Self {
        self.calls = calls.clone();
        self
    }

    /// The same scope, carrying the run's steer queue (`#2378`).
    pub fn steered(mut self, steer: crate::steer::Steer) -> Self {
        self.steer = Some(steer);
        self
    }
}

/// The run a single tool call belongs to, the approver that call's policy was put to, and the
/// registry the call arrived through.
///
/// The registry is here for `tool_call`, which is a router: it has to dispatch the tool it was
/// given *through this funnel*, so that a deferred tool faces the same policy check, the same
/// approval prompt and the same hooks as a call the model made directly. Handing the reference
/// down from `dispatch_scoped` costs nothing and is honest about it — the alternative is a
/// registry that owns a tool holding an `Arc` back to the registry, which is a reference cycle
/// in the one place a mistake would leak every plugin.
pub struct CallScope<'a> {
    pub approver: &'a dyn Approver,
    pub run: &'a RunScope,
    pub registry: &'a ToolRegistry,
    /// The id of the call this one belongs to, when it belongs to one (`#369`). `tool_call` is a
    /// funnel: the call it re-dispatches *is* the call the answer is about, so the id travels with
    /// it — a nested row is then matchable by `approvals::decision_for` on resume, which otherwise
    /// looks for `""` and finds nothing. A tool that makes a call of its own leaves this `None`.
    pub call_id: Option<&'a str>,
    /// `#1639`: what this call was granted, and who paid for it.
    pub authority: Authority<'a>,
}

impl<'a> CallScope<'a> {
    /// `#3253`: check whether `(name, path)` is already loaded verbatim in the active request
    /// window with matching content fingerprint.
    pub fn find_loaded_skill(
        &self,
        name: &str,
        path: Option<&str>,
        full_fingerprint: u64,
        displayed_fingerprint: u64,
    ) -> Option<u64> {
        self.run
            .loaded_skills
            .find(name, path, full_fingerprint, displayed_fingerprint)
    }
}

/// What a call may do without asking again, and by whose leave (`#1639`).
///
/// Two different facts, kept together because they travel together: one is about **this** call (a
/// person answered its card), the other is about the `execute_code` execution it came out of (a
/// person answered the execution's card, which named a grant).
#[derive(Clone, Copy, Default)]
pub struct Authority<'a> {
    /// This call's own approval card was answered by a **person** (`Decider::User`). A rule's
    /// `allow` — `--yes`, `/yolo`, `[tools] execute_code = "allow"` — is not one, and a script's
    /// licence is only ever paid for by a person (`#1639` decision 5).
    pub person: bool,
    /// The licence the execution this call came out of holds. `None` outside a script, and inside
    /// one that ran without a card — where the nested calls fall back to their own policies.
    pub licence: Option<crate::tools_compose::Licence<'a>>,
}

/// Decides whether a tool with `Policy::Ask` may run.
///
/// Three answers, because two is what makes an unanswered gate indistinguishable from `no`: a
/// front-end that is not there (a scripted run, a closed dashboard) has to be able to say "nobody
/// has answered" and have the loop stop rather than deny on the user's behalf. See
/// [`crate::approvals`] for how that answer survives the process.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn decide(&self, call: &crate::approvals::Pending) -> crate::approvals::Decision;

    /// The same answer, with who gave it (`#825`).
    ///
    /// The default is the person, because every approver that puts a card in front of somebody is
    /// one, and the sentence a refusal produces names the decider. The judge overrides this: a
    /// verdict it gave is not the user's, and the model repeats what that sentence says.
    async fn answer(&self, call: &crate::approvals::Pending) -> crate::approvals::Answered {
        crate::approvals::Answered {
            decision: self.decide(call).await,
            by: crate::approvals::Decider::User,
        }
    }

    /// Whether this approver can put a call in front of a person at all (`#826`).
    ///
    /// A gate that answers `allow` or `deny` for every call has nothing to escalate to, so the
    /// judge wrapped around it can only spend a request: `allow` changes nothing, `escalate` lands
    /// back on the same fixed answer, and `deny` silently narrows a promise the person already
    /// accepted — a cron tick runs with every `ask` tool auto-approved.
    fn can_ask(&self) -> bool {
        true
    }

    /// A standing yes the person gave for this run — `Allow <tool> for this run` on a card, or
    /// `Allow <tool> for this session` in the terminal (`#1607`).
    ///
    /// It is asked **above** the judge, because the judge is wrapped around the gate that would
    /// ask: consulting first meant a person who said "stop asking me about `patch`" paid a ruling
    /// per call and could still be denied one. Their own answer outranks a model's — the judge is
    /// there for when nobody is.
    ///
    /// Nothing durable comes from this: the answer is the front's own memory, dies with the run or
    /// the session that took it, and is never a config key. A tool whose policy is `deny` never
    /// reaches an approver at all, so this cannot widen one.
    fn allowed(&self, _tool: &str) -> bool {
        false
    }

    /// The yes/no form, for callers that have no third answer to give. A `Defer` reads as "not
    /// approved", which is the fail-closed direction — but a caller that means to pause a run has
    /// to implement [`decide`](Self::decide) itself, because this loses the distinction.
    /// The question gate (`#714`): words, not a ruling.
    ///
    /// The default is a refusal that names what the caller is — an unattended run has nobody to
    /// ask, and being told you are alone is a different thing from being told the answer is A.
    /// A front that can put a question to a person overrides this; every other approver inherits
    /// the sentence, and the model continues on it rather than stopping silently.
    async fn ask(&self, _asked: &crate::question::Asked) -> crate::question::Answer {
        crate::question::Answer::Declined(
            "nothing in this run can put a question to a person: proceed on a stated assumption and \
             name it, or stop and say what you need"
                .to_string(),
        )
    }

    /// `#2407`: a masked prompt for a secret a command needs (a sudo password).
    ///
    /// The default is a refusal that says why: an unattended run has nobody to ask, and the
    /// sentence names the command rather than hanging on a stdin that cannot answer. Every front
    /// with a person in front of it overrides this; the secret never touches the transcript.
    async fn ask_secret(
        &self,
        asked: &crate::question::SecretAsked,
    ) -> crate::question::SecretAnswer {
        crate::question::SecretAnswer::Declined(format!(
            "no way to ask for a secret in this run ({}) — run the command in a terminal, or \
             grant passwordless sudo and try again",
            asked.prompt
        ))
    }

    async fn approve(&self, tool: &str, summary: &str) -> bool {
        matches!(
            self.decide(&crate::approvals::Pending::new(
                "",
                tool,
                summary.to_string(),
                String::new()
            ))
            .await,
            crate::approvals::Decision::Allow
        )
    }
}

/// `#714`: the tool whose whole job is to stop and ask.
///
/// It is not a side effect under a policy — it *is* the gate — so it is registered `Allow` and
/// never asks for approval of itself. Its one channel back is the scope's approver, which means a
/// run with no front answers through [`Approver::ask`]'s default: a sentence, not a menu, and not
/// a silent stop.
pub struct Question;

#[async_trait]
impl Tool for Question {
    fn name(&self) -> &str {
        crate::question::TOOL
    }

    fn description(&self) -> &str {
        "Ask the person one question, with two to nine answers to choose from. Use it when the \
         instruction is ambiguous and a guess written to disk would be worse than a question: \
         every front also offers a typed answer and a way to decline. The result is the words \
         chosen, never an index. In an unattended run (`eclipse run`, cron, the gateway) nobody \
         can answer, and the result says so — proceed on a stated assumption instead."
    }

    fn parameters(&self) -> Value {
        crate::question::Asked::schema()
    }

    fn describe_call(&self, args: &Value) -> String {
        match crate::question::Asked::parse(args) {
            Ok(asked) => asked.summary(),
            Err(why) => format!("question: {why}"),
        }
    }

    /// Asking is the gate, not a call the gate guards: a prompt above a prompt would be the loop
    /// asking itself for permission to ask.
    fn needs_approval(&self, _: &Value) -> bool {
        false
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        // Reached only by a caller that dispatched without a scope — the one route to this tool is
        // `dispatch_scoped`, which hands it the approver. Sending it back deferred is honest: the
        // question is unanswered, not answered with "nobody could ask".
        let _ = args;
        Err(ToolError::Deferred(
            "a question needs the run's gate, and this call did not arrive through it".to_string(),
        ))
    }

    async fn call_scoped(&self, args: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
        // Rule breaks are the model's to fix, so they are `InvalidArgs` (the tool error it reads),
        // not a menu: a person is never shown a malformed question.
        let asked = crate::question::Asked::parse(&args).map_err(ToolError::InvalidArgs)?;
        match scope.approver.ask(&asked).await {
            answer @ crate::question::Answer::Answered(_) => Ok(answer.result()),
            answer @ crate::question::Answer::Declined(_) => Ok(answer.result()),
            crate::question::Answer::Deferred => Err(ToolError::Deferred(format!(
                "`{}` is waiting for an answer",
                crate::question::TOOL
            ))),
        }
    }
}

pub struct DenyAll;
pub struct AllowAll;

#[async_trait]
impl Approver for DenyAll {
    async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
        crate::approvals::Decision::Deny("this run approves nothing".to_string())
    }

    /// `#831`: a rule refused, not a person. The default answer calls every approver the user,
    /// which put "the user declined" on a refusal nobody was ever asked about — the same mistake
    /// `#825` fixed for the judge, one layer down.
    async fn answer(&self, call: &crate::approvals::Pending) -> crate::approvals::Answered {
        crate::approvals::Answered {
            decision: self.decide(call).await,
            by: crate::approvals::Decider::Policy,
        }
    }

    /// Nothing to escalate to: a judge over this gate could only overturn it (`#826`).
    fn can_ask(&self) -> bool {
        false
    }
}

#[async_trait]
impl Approver for AllowAll {
    async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
        crate::approvals::Decision::Allow
    }

    /// `#831`: `--yes` and a cron tick are rules, not people — the log says `policy` so nobody
    /// later reads an auto-approval as their own decision.
    async fn answer(&self, call: &crate::approvals::Pending) -> crate::approvals::Answered {
        crate::approvals::Answered {
            decision: self.decide(call).await,
            by: crate::approvals::Decider::Policy,
        }
    }

    /// A gate that answers `allow` for everything asks nobody, so a verdict spent on it is a
    /// request bought for a decision already made (`#826`).
    fn can_ask(&self) -> bool {
        false
    }

    /// `#714`: `--yes` approves; it does not choose. A question still has no answer, and saying so
    /// is the whole point of the sentence — a run told "approved" would carry on believing it was
    /// told something.
    async fn ask(&self, _: &crate::question::Asked) -> crate::question::Answer {
        crate::question::Answer::Declined(
            "`--yes` approves tool calls; it does not pick an answer: proceed on a stated \
             assumption and name it, or stop and say what you need"
                .to_string(),
        )
    }
}

/// Tool definition in the OpenAI `tools` array format.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ToolSpec {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: ToolSpecFunction,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ToolSpecFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Who put this tool in the registry. Shown by `eclipse tools list`, in the panel and in the
/// schema document's description of itself, because "which tool is this and who added it" is
/// the first question when an extension misbehaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSource {
    /// Compiled in, or registered by the runtime on the agent's behalf (the `memory` tool).
    Builtin,
    /// A `kind = "tool"` plugin. The name is the plugin directory's name.
    Plugin(String),
    /// A server `config.toml` declares under `[[mcp]]` (`#352`). The name is `mcp:<server>`, so the
    /// label reads `config:mcp:<server>` — beside `plugin:mcp:<server>`, because which file the
    /// entry lives in is exactly what this label is for.
    Config(String),
    /// A tool a skill provides. Nothing registers one: M4 skills are Markdown the model reads,
    /// not code Eclipse runs, so the variant is kept for the listing and left unused.
    Skill(String),
}

impl ToolSource {
    /// `builtin`, `plugin:<name>`, `config:<name>` or `skill:<name>` — one spelling, everywhere.
    pub fn label(&self) -> String {
        match self {
            Self::Builtin => "builtin".to_string(),
            Self::Plugin(name) => format!("plugin:{name}"),
            Self::Config(name) => format!("config:{name}"),
            Self::Skill(name) => format!("skill:{name}"),
        }
    }
}

impl Serialize for ToolSource {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.label())
    }
}

/// Everything known about one tool, in one place.
///
/// The model request ([`ToolSpec`]), `eclipse tools list`, `eclipse tools schema` and the tests
/// all derive from this, so the four cannot disagree about what a tool is called, what it takes
/// or who added it. `advertised` is the only field that is about this *configuration* rather
/// than the tool: the descriptor still reports a denied tool, because an operator needs to see
/// that it exists and why it is not offered.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: Value,
    pub policy: Policy,
    pub source: ToolSource,
    /// Whether the model is offered this tool. False for a policy of `deny`, for anything named
    /// in `[tools] disabled`, and for anything deferred — the last of which is reachable through
    /// `tool_call`, so [`deferred`](Self::deferred) is the field that says why.
    pub advertised: bool,
    /// Registered and callable, but withheld from the request to save its description's tokens.
    pub deferred: bool,
    /// Named in `[tools] disabled`: not offered and not callable at all. Kept apart from a
    /// `deny` policy because the two are removed by different hands and a listing should say
    /// which.
    pub disabled: bool,
}

/// The `$id` of the document `eclipse tools schema` prints.
pub const TOOL_SCHEMA_ID: &str = "urn:eclipse:tools";

/// What a tool answers with (`#1190`).
///
/// A tool result travels to the model as a message, and a message can carry pictures — but a
/// `String` cannot, which is why a tool that produced a screenshot or a render was blind to it.
/// `From<String>` is what keeps every existing tool compiling unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolOutput {
    pub text: String,
    /// Pictures the answer is about, in the order they should be read.
    pub images: Vec<crate::message::ImagePart>,
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
        }
    }
}

impl ToolOutput {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub output: String,
    pub is_error: bool,
    /// The call could not even be attempted: an unknown tool, or arguments that are not JSON.
    /// The model still reads `output`, and the loop counts these to spot a model that is
    /// looping rather than working.
    pub malformed: bool,
    /// Nobody answered the approval gate, so the call did not run and must not be recorded as if
    /// it had. The loop stops the turn and keeps the call as pending; a caller that ignores this
    /// would show the model a result for work that never happened.
    pub deferred: bool,
    /// `#3087`: a person stopped this call with the `×` while the rest of the batch kept running.
    /// Not a failure — nothing broke — and not a success either; the store keeps it in its own
    /// column so a reloaded row draws the same mark the live one did.
    pub cancelled: bool,
    /// Pictures the answer carries (`#1190`). Empty for every text-only tool, which is all of them
    /// until one has something to show.
    pub images: Vec<crate::message::ImagePart>,
}

impl ToolOutcome {
    fn ok_with(output: String, images: Vec<crate::message::ImagePart>) -> Self {
        Self {
            output,
            is_error: false,
            malformed: false,
            deferred: false,
            cancelled: false,
            images,
        }
    }
    fn err(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
            malformed: false,
            deferred: false,
            cancelled: false,
            images: Vec::new(),
        }
    }
    /// A call that could not be attempted at all, as opposed to one that ran and failed.
    pub(crate) fn unusable(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
            malformed: true,
            deferred: false,
            cancelled: false,
            images: Vec::new(),
        }
    }
    /// A call the gate has not answered: recorded, not run, not answered in the transcript.
    pub(crate) fn awaiting(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
            malformed: false,
            deferred: true,
            cancelled: false,
            images: Vec::new(),
        }
    }
    /// `#3087`: a call a person stopped. It did not fail and it did not answer — the sentence says
    /// which issuer stopped it and whether it had already started, so the model knows whether it
    /// has effects to account for.
    pub(crate) fn cancelled(who: crate::cancel::Who, phase: crate::cancel::Phase) -> Self {
        Self {
            output: crate::cancel::cancelled_sentence(who, phase),
            // Not an error: nothing broke, someone said no to *this* call. `is_error` is still what
            // an older reader has, and the store keeps the real verdict beside it (`#3087`).
            is_error: false,
            malformed: false,
            deferred: false,
            cancelled: true,
            images: Vec::new(),
        }
    }
}

struct Entry {
    tool: Arc<dyn Tool>,
    policy: Policy,
    source: ToolSource,
    /// Named in `[tools] disabled`: never advertised, never runs, whatever the policy says.
    disabled: bool,
    /// Named by `[tools] deferred`: registered and callable, but not described in the request.
    /// Reachable through `tool_call`, which is the whole point.
    deferred: bool,
}

pub struct ToolRegistry {
    tools: BTreeMap<String, Entry>,
    max_output_bytes: usize,
    /// Plugin hooks run around every dispatch; empty unless plugins are enabled.
    hooks: Hooks,
    /// Policies for `tool_search`, `tool_describe` and `tool_call`, held until [`Self::defer`]
    /// registers them — which it may never do, when nothing is deferred.
    deferral: DeferralPolicies,
    /// The net under every edit (`#897`), or `None` when `[checkpoints] enabled = false`. Held
    /// by the registry rather than by each tool: the dispatcher is the one place every call
    /// passes, so no tool can forget it and the model cannot ask for it.
    checkpoints: Option<std::sync::Arc<crate::checkpoints::Checkpoints>>,
    /// The language server's opinion of an edit (`#1621`), shared with the two write tools so the
    /// runtime can drain a verdict that missed the write's own budget.
    lsp: crate::lsp::write::Slot,
}

/// The three policies that belong to tools which may never be registered.
#[derive(Debug, Clone, Copy)]
struct DeferralPolicies {
    search: Policy,
    describe: Policy,
    call: Policy,
}

impl Default for DeferralPolicies {
    fn default() -> Self {
        Self {
            search: Policy::Allow,
            describe: Policy::Allow,
            call: Policy::Allow,
        }
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new(32 * 1024)
    }
}

impl ToolRegistry {
    pub fn new(max_output_bytes: usize) -> Self {
        Self {
            tools: BTreeMap::new(),
            max_output_bytes,
            hooks: Hooks::default(),
            deferral: DeferralPolicies::default(),
            checkpoints: None,
            lsp: crate::lsp::write::Slot::default(),
        }
    }

    /// Take the deferral tools' policies from the config. Separate from `from_config_full`
    /// because the policies are only *used* if something is deferred, which `defer` decides much
    /// later — once plugin tools have names.
    pub fn with_deferral_policies(mut self, cfg: &ToolsConfig) -> Self {
        self.deferral = DeferralPolicies {
            search: cfg.tool_search,
            describe: cfg.tool_describe,
            call: cfg.tool_call,
        };
        self
    }

    /// Attach the checkpoint store that every mutating call is snapshotted into.
    pub fn with_checkpoints(
        mut self,
        checkpoints: std::sync::Arc<crate::checkpoints::Checkpoints>,
    ) -> Self {
        self.checkpoints = Some(checkpoints);
        self
    }

    /// The store, when `[checkpoints] enabled = true`. The run loop calls
    /// [`crate::checkpoints::Checkpoints::new_turn`] through it once per model iteration.
    pub fn checkpoints(&self) -> Option<&std::sync::Arc<crate::checkpoints::Checkpoints>> {
        self.checkpoints.as_ref()
    }

    /// Attach plugin hooks to every tool call.
    pub fn with_hooks(mut self, hooks: Hooks) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn hooks(&self) -> &Hooks {
        &self.hooks
    }

    /// The cap for what the model reads. Public because the runtime applies it *after* the loop
    /// hooks — redaction has to see whole tokens (`#414`).
    pub fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    /// `#1621`: the language-server hook both write tools share, set from `[lsp]` by the agent.
    ///
    /// A builder rather than a constructor argument: `[lsp]` is not in `[tools]`, and the tool table
    /// is all `from_config` is given.
    pub fn with_lsp(self, hook: crate::lsp::write::Hook) -> Self {
        self.lsp.set(hook);
        self
    }

    pub fn lsp_hook(&self) -> crate::lsp::write::Hook {
        self.lsp.get()
    }

    /// `#3240`: shared LSP write slot for registries that register worktree-scoped write tools
    /// (`flare_write_registry`).
    pub(crate) fn lsp_slot(&self) -> crate::lsp::write::Slot {
        self.lsp.clone()
    }

    /// `#3240`: whether this registry offers at least one enabled file-writing tool (`write_file`
    /// or `patch`), used to gate the zero-edit budget nudge on write-capable child runs.
    pub fn has_write_tools(&self) -> bool {
        ["write_file", "patch"].iter().any(|name| {
            matches!(
                self.policy_and_disabled(name),
                Some((policy, false)) if policy != Policy::Deny
            )
        })
    }

    /// A verdict that missed the write's own budget rides on the next tool result (`#1621`).
    ///
    /// The alternative — waiting for it — is the one thing this feature may not do, and the other
    /// alternative — dropping it — is a verdict nobody ever sees.
    pub fn lsp_attach(&self, text: String) -> String {
        let notes = self.lsp.get().take_notes();
        if notes.is_empty() {
            text
        } else {
            format!("{text}\n\n{}", notes.join("\n\n"))
        }
    }

    /// What is still owed when no tool runs again: the turn's closing note, if there is one.
    pub fn lsp_notes(&self) -> Option<String> {
        let notes = self.lsp.get().take_notes();
        (!notes.is_empty()).then(|| notes.join("\n\n"))
    }

    /// `#1112`: what a tool says about the paths a call names, for a gate that has to rule on it.
    pub fn facts(&self, name: &str, args: &Value) -> Vec<String> {
        self.tools
            .get(name)
            .map(|entry| entry.tool.facts(args))
            .unwrap_or_default()
    }

    /// Registry with the built-in tools, gated by `cfg` and confined to `workspace_root`.
    pub fn from_config(cfg: &ToolsConfig, workspace_root: PathBuf) -> Self {
        Self::from_config_with(cfg, workspace_root, Vec::new())
    }

    /// As [`Self::from_config`], and `shell` may also be given a `cwd` inside a skill's
    /// directory, for the skills found under `skill_roots`.
    pub fn from_config_with(
        cfg: &ToolsConfig,
        workspace_root: PathBuf,
        skill_roots: Vec<crate::skills::Root>,
    ) -> Self {
        Self::from_config_full(cfg, workspace_root, skill_roots, None)
    }

    /// As [`Self::from_config_with`], and with a scripts directory: the `script` tool is
    /// registered over it. `None` — no config directory could be worked out — means no
    /// `script` tool, the same way there is no `skill_manage` without a directory to write.
    pub fn from_config_full(
        cfg: &ToolsConfig,
        workspace_root: PathBuf,
        skill_roots: Vec<crate::skills::Root>,
        scripts_dir: Option<PathBuf>,
    ) -> Self {
        let roots = ReadRoots::new(&workspace_root, Vec::new());
        Self::from_config_roots(cfg, roots, skill_roots, scripts_dir)
    }

    /// As [`Self::from_config_full`], with the directories a *reader* may open (`#1348`): the
    /// workspace, and the store a turn was handed files from. The write root is still the first of
    /// [`ReadRoots`], so `write_file`, `patch` and `speak` cannot reach a photo somebody attached.
    pub fn from_config_roots(
        cfg: &ToolsConfig,
        roots: ReadRoots,
        skill_roots: Vec<crate::skills::Root>,
        scripts_dir: Option<PathBuf>,
    ) -> Self {
        let root = roots.write_root().to_path_buf();
        let mut r = Self::new(cfg.max_output_bytes);
        r.register(
            Arc::new(ReadFile {
                roots: roots.clone(),
                max_bytes: cfg.max_output_bytes,
            }),
            cfg.read_file,
        );
        r.register(
            Arc::new(crate::tools_search::SearchFiles::new(
                root.clone(),
                cfg.max_output_bytes,
            )),
            cfg.search_files,
        );
        let format = crate::format::Step::from_config(cfg);
        // `#1621`: one slot for the registry and both write tools. The hook inside it is set from
        // `[lsp]` by whoever builds the registry (`ToolRegistry::with_lsp`), because the tool table
        // does not carry that section.
        let lsp_slot = r.lsp.clone();
        r.register(
            Arc::new(
                WriteFile::new(root.clone(), scripts_dir.clone())
                    .guard_bytes(cfg.rewrite_guard_bytes)
                    .with_format(format.clone())
                    .with_lsp_slot(lsp_slot.clone()),
            ),
            cfg.write_file,
        );
        // One sandbox value for every tool that starts a process. `shell_isolate` is a promise
        // about the machine, and a promise that holds for one tool and not its neighbours is the
        // bug #550 names: `execute_code` and `script` run what the agent wrote just as `shell`
        // runs what it typed.
        let sandbox = crate::sandbox::Sandbox::new(cfg, &root, scripts_dir.as_deref());
        // `patch` edits a file `write_file` could have written, so it is built over the same
        // roots rather than its own set of rules that could drift.
        r.register(
            Arc::new(crate::tools_patch::Patch::new(
                WriteFile::new(root.clone(), scripts_dir.clone())
                    .with_format(format)
                    .with_lsp_slot(lsp_slot),
            )),
            cfg.patch,
        );
        // `#1620`: the project's own build command, filtered to what this run wrote. Registered
        // beside the two tools that fill its ledger, and built over the same root: a diagnostic
        // about a file `write_file` could not have written is a diagnostic about another tree.
        r.register(
            Arc::new(crate::diagnostics::Diagnostics::new(root.clone())),
            cfg.diagnostics,
        );
        // `#2622`: one process table for the whole process (`ProcessTable::shared`), not one per
        // registry: `shell` starts background jobs into it and the `process` tool reads, waits on
        // or kills them — and a registry rebuilt from config must still see the jobs.
        let processes = crate::tools_process::ProcessTable::shared();
        let shell_timeout = Duration::from_secs(cfg.shell_timeout_secs);
        r.register(
            Arc::new(Shell {
                root: root.clone(),
                skill_roots,
                scripts_dir: scripts_dir.clone(),
                sandbox: sandbox.clone(),
                timeout: shell_timeout,
                allowlist: cfg.shell_allowlist.clone(),
                max_bytes: cfg.max_output_bytes,
                kill_grace: SHELL_KILL_GRACE,
                ask: cfg.shell_ask,
                description: shell_description(shell_timeout),
                processes: Some(processes.clone()),
                secrets: Default::default(),
            }),
            cfg.shell,
        );
        // The `process` tool only makes sense beside a `shell` that can start jobs; it is always
        // registered so a listing is stable, and it answers "no background processes" otherwise.
        r.register(
            Arc::new(crate::tools_process::ProcessTool::new(
                processes,
                shell_timeout,
                cfg.max_output_bytes,
            )),
            Policy::Allow,
        );
        if let Some(dir) = scripts_dir {
            // `script` and `execute_code` share a directory and a runner: one is a program that
            // keeps its name, the other is code that does not.
            //
            // `shell_allowlist` is a promise about *which programs run*, and it is applied in
            // `program_argv`, which only `shell` goes through. These two run an interpreter over
            // text the model wrote, so there is no argv to check: with an allowlist configured they
            // are denied rather than left as the way around it (#866).
            let (script, execute_code) = if cfg.shell_allowlist.is_empty() {
                (cfg.script, cfg.execute_code)
            } else {
                (Policy::Deny, Policy::Deny)
            };
            r.register(
                Arc::new(
                    crate::tools_script::ScriptTool::new(
                        dir.clone(),
                        Duration::from_secs(cfg.shell_timeout_secs),
                        cfg.max_output_bytes,
                    )
                    .with_sandbox(sandbox.clone())
                    .with_allow(cfg.script_allow.clone()),
                ),
                script,
            );
            r.register(
                Arc::new(
                    crate::tools_exec::ExecuteCode::new(
                        dir,
                        root.clone(),
                        Duration::from_secs(cfg.shell_timeout_secs),
                        cfg.max_output_bytes,
                        SHELL_KILL_GRACE,
                    )
                    .with_sandbox(sandbox.clone())
                    // `#1639`: the grant is resolved once, here, because the card and the bridge
                    // must never disagree about what the execution may call. Durable-state and
                    // unknown names come back as `Dropped` and `config check` is what reports them.
                    .with_compose(crate::tools_compose::Compose::resolve(&cfg.compose).0),
                ),
                execute_code,
            );
        }
        r.register(
            Arc::new(
                Fetch::new(
                    Duration::from_secs(cfg.fetch_timeout_secs),
                    cfg.max_output_bytes,
                )
                .with_html(cfg.fetch_html),
            ),
            cfg.fetch,
        );
        // `#714`: the question gate. Registered with every set of built-ins because it has no
        // configuration to be missing and no directory to be pointed at; a run that cannot ask is
        // a run that guesses.
        r.register(Arc::new(Question), Policy::Allow);
        r.with_deferral_policies(cfg)
    }

    /// Register a built-in (or runtime-provided) tool.
    pub fn register(&mut self, tool: Arc<dyn Tool>, policy: Policy) {
        self.register_with_source(tool, policy, ToolSource::Builtin);
    }

    /// Register a tool and say who added it. Plugins use this so that `tools list` can point
    /// at the directory to look at when something is wrong.
    pub fn register_with_source(
        &mut self,
        tool: Arc<dyn Tool>,
        policy: Policy,
        source: ToolSource,
    ) {
        self.tools.insert(
            tool.name().to_string(),
            Entry {
                tool,
                policy,
                source,
                disabled: false,
                deferred: false,
            },
        );
    }

    /// Remove tools named in `[tools] disabled`, returning the names that matched nothing.
    ///
    /// Called once after everything is registered — built-ins, plugin tools, the memory tool —
    /// because a plugin tool can only be found after plugins load. The unknown names come back
    /// instead of being ignored: a typo in this list is a tool the operator believes is off.
    pub fn disable(&mut self, names: &[String]) -> Vec<String> {
        let mut unknown = Vec::new();
        for name in names {
            match self.tools.get_mut(name) {
                Some(entry) => entry.disabled = true,
                None => unknown.push(name.clone()),
            }
        }
        unknown
    }

    /// Withhold tools from the request without removing them: they stay registered and runnable,
    /// and the three tools that reach them are registered here — but only if something was
    /// actually deferred, because a config that defers nothing should not spend prompt tokens on
    /// three tools with nothing to reach.
    ///
    /// Called once, after everything is registered, for the same reason as [`Self::disable`]:
    /// a plugin's name is only known once plugins have loaded. Returns the patterns that matched
    /// nothing, so a typo is reported rather than silently doing nothing.
    ///
    /// Defer by name or by **source** (`#351`).
    ///
    /// A pattern is matched against a tool's name and against its source label — `builtin`,
    /// `plugin:<name>`, `plugin:mcp:<server>` — because that is the only way to say "every MCP
    /// tool" without renaming them. MCP tools keep the name the server published (the `#373`
    /// rule), so `mcp_*` would match nothing; `plugin:mcp:*` is the spelling that says what it
    /// means, and it is the shipped default.
    ///
    /// A **source filter** that matches nothing is not a typo: `plugin:mcp:*` on a box with no MCP
    /// server is a filter over an empty set, and warning on every run would train the reader to
    /// ignore the warning. Source labels are the patterns that carry a `:` (`plugin:mcp:*`,
    /// `plugin:greeter`); a plain name pattern that matches nothing — `note_*`, `shellish` — is
    /// still a mistake in the file and is still reported.
    pub fn defer(&mut self, patterns: &[String]) -> Vec<String> {
        let mut unknown = Vec::new();
        let mut deferred = Vec::new();
        for pattern in patterns {
            let matched: Vec<String> = self
                .tools
                .iter()
                .filter(|(name, entry)| {
                    matches_pattern(pattern, name)
                        || matches_pattern(pattern, &entry.source.label())
                })
                .map(|(name, _)| name.clone())
                .collect();
            if matched.is_empty() && !pattern.contains(':') {
                unknown.push(pattern.clone());
            }
            deferred.extend(matched);
        }
        for name in &deferred {
            if let Some(entry) = self.tools.get_mut(name) {
                entry.deferred = true;
            }
        }
        if !deferred.is_empty() {
            self.register_deferral_tools();
        }
        unknown
    }

    /// The three tools with which the model reaches a deferred one. Registered by [`Self::defer`]
    /// only, and never themselves deferred: a tool the model cannot name is one it cannot search
    /// for either.
    fn register_deferral_tools(&mut self) {
        for (tool, policy) in [
            (
                Arc::new(crate::tools_defer::ToolSearch) as Arc<dyn Tool>,
                self.deferral_policy(crate::tools_defer::SEARCH),
            ),
            (
                Arc::new(crate::tools_defer::ToolDescribe) as Arc<dyn Tool>,
                self.deferral_policy(crate::tools_defer::DESCRIBE),
            ),
            (
                Arc::new(crate::tools_defer::ToolCall) as Arc<dyn Tool>,
                self.deferral_policy(crate::tools_defer::CALL),
            ),
        ] {
            if !self.tools.contains_key(tool.name()) {
                self.register(tool, policy);
            }
        }
    }

    /// The policy a deferral tool was configured with, defaulting to the `ToolsConfig` default
    /// when the registry was built without one (tests, plugins that build their own).
    fn deferral_policy(&self, name: &str) -> Policy {
        match name {
            crate::tools_defer::SEARCH => self.deferral.search,
            crate::tools_defer::DESCRIBE => self.deferral.describe,
            crate::tools_defer::CALL => self.deferral.call,
            _ => Policy::Allow,
        }
    }

    /// Every registered tool, advertised or not, in name order.
    pub fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools
            .iter()
            .map(|(name, entry)| ToolDescriptor {
                name: name.clone(),
                description: entry.tool.description().to_string(),
                parameters: entry.tool.parameters(),
                policy: entry.policy,
                source: entry.source.clone(),
                advertised: !entry.disabled && entry.policy != Policy::Deny && !entry.deferred,
                deferred: entry.deferred,
                disabled: entry.disabled,
            })
            .collect()
    }

    /// Names the model is offered, in name order.
    pub fn advertised_names(&self) -> Vec<String> {
        self.descriptors()
            .into_iter()
            .filter(|d| d.advertised)
            .map(|d| d.name)
            .collect()
    }

    /// One JSON Schema document describing every tool call this registry allows.
    ///
    /// A call is `{"name": …, "arguments": {…}}`; `oneOf` gives one branch per *advertised*
    /// tool, pinning `name` with `const` and validating `arguments` against the tool's
    /// parameters schema in `$defs`. `$defs` carries every registered tool's schema, including
    /// ones this configuration does not offer, so an external client can validate a call it
    /// got hold of even after the policy changed.
    pub fn schema_document(&self) -> Value {
        let mut defs = serde_json::Map::new();
        let mut branches = Vec::new();
        for d in self.descriptors() {
            let pointer = json_pointer_token(&d.name);
            defs.insert(d.name.clone(), d.parameters.clone());
            if !d.advertised {
                continue;
            }
            branches.push(json!({
                "type": "object",
                "description": d.description,
                "properties": {
                    "name": { "const": d.name },
                    "arguments": { "$ref": format!("#/$defs/{pointer}") },
                },
                "required": ["name", "arguments"],
                "additionalProperties": false,
            }));
        }
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": TOOL_SCHEMA_ID,
            "title": "Eclipse tool calls",
            "description": "One branch per tool the model is offered: `name` pins the tool and                             `arguments` is validated against its parameters schema in `$defs`.",
            "oneOf": branches,
            "$defs": defs,
        })
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// The configured policy and disabled flag for one registered tool, if present.
    pub(crate) fn policy_and_disabled(&self, name: &str) -> Option<(Policy, bool)> {
        self.tools.get(name).map(|e| (e.policy, e.disabled))
    }

    /// A copy of this registry holding **only** `names`, for an agent whose capabilities are
    /// declared rather than subtracted (`#548`).
    ///
    /// The counterpart of [`without`](Self::without), and the direction that stays true: a
    /// denylist is correct only until something new is registered — a plugin tool, an MCP server's
    /// tool, a tool added next release — and every one of those arrives granted. A flare is
    /// read-only, so what it holds is written down, and everything else is absent from its registry
    /// and therefore unreachable through a `tool_call` bridge.
    pub fn only(&self, names: &[&str]) -> ToolRegistry {
        let mut out = ToolRegistry {
            tools: BTreeMap::new(),
            max_output_bytes: self.max_output_bytes,
            hooks: self.hooks.clone(),
            deferral: self.deferral,
            checkpoints: self.checkpoints.clone(),
            lsp: self.lsp.clone(),
        };
        for (name, entry) in &self.tools {
            if !names.contains(&name.as_str()) {
                continue;
            }
            out.tools.insert(
                name.clone(),
                Entry {
                    tool: Arc::clone(&entry.tool),
                    policy: entry.policy,
                    source: entry.source.clone(),
                    disabled: entry.disabled,
                    deferred: entry.deferred,
                },
            );
        }
        out
    }

    /// A copy of this registry with `names` **removed**, for an agent that must not be able to
    /// reach them at all (`#171`).
    ///
    /// Not [`disable`](Self::disable): a disabled tool is still registered, still dispatchable by
    /// a `tool_call` that names it, and only withheld from the request. A flare is declared
    /// read-only, so the write tools are not in its registry — the bridge cannot reach what is
    /// not there, which is a claim a `duplicated policy` cannot make.
    ///
    /// The rest is kept as it is, policies included: what a flare may read is decided by the
    /// parent's own configuration, not by a second set of rules.
    pub fn without(&self, names: &[&str]) -> ToolRegistry {
        let mut out = ToolRegistry {
            tools: BTreeMap::new(),
            max_output_bytes: self.max_output_bytes,
            hooks: self.hooks.clone(),
            deferral: self.deferral,
            checkpoints: self.checkpoints.clone(),
            lsp: self.lsp.clone(),
        };
        for (name, entry) in &self.tools {
            if names.contains(&name.as_str()) {
                continue;
            }
            out.tools.insert(
                name.clone(),
                Entry {
                    tool: Arc::clone(&entry.tool),
                    policy: entry.policy,
                    source: entry.source.clone(),
                    disabled: entry.disabled,
                    deferred: entry.deferred,
                },
            );
        }
        // The three that reach a deferred tool are spending prompt tokens for a set that may now
        // be empty — and a flare that removed the only deferred tool would be carrying a bridge to
        // nowhere. Same rule [`Self::defer`] applies in the other direction.
        if !out.tools.values().any(|e| e.deferred) {
            for bridge in ["tool_search", "tool_describe", "tool_call"] {
                out.tools.remove(bridge);
            }
        }
        out
    }

    /// Specs for every tool the model is offered, derived from [`Self::descriptors`].
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.descriptors()
            .into_iter()
            .filter(|d| d.advertised)
            .map(|d| ToolSpec {
                kind: "function",
                function: ToolSpecFunction {
                    name: d.name,
                    description: d.description,
                    parameters: d.parameters,
                },
            })
            .collect()
    }

    /// Run a tool call as produced by a model. Never panics or errors: every failure
    /// becomes an `is_error` outcome so it can be fed back to the model.
    ///
    /// Plugin hooks see `call_id: null` here: this form is for a caller that is not the
    /// loop and has no model-issued call to name. The loop uses [`dispatch_call`].
    pub async fn dispatch(
        &self,
        name: &str,
        raw_args: &str,
        approver: &dyn Approver,
    ) -> ToolOutcome {
        self.dispatch_call(name, raw_args, approver, None).await
    }

    /// The one-liner an approval prompt would show for this call, without asking anyone. Used by
    /// the loop when it records a call nobody answered: the row it writes has to read like the
    /// question a person would have been asked, months later in `eclipse approve --list`. The run
    /// is passed for the same reason the prompt gets it: `memory` can only name the tool result a
    /// write copies from while the run that observed it is in hand (`#549`).
    pub fn summary_of(&self, name: &str, raw_args: &str, run: &RunScope) -> String {
        let Some(entry) = self.tools.get(name) else {
            return format!("{name} {raw_args}");
        };
        let mut args = serde_json::from_str(raw_args).unwrap_or_else(|_| serde_json::json!({}));
        // `#1535`: the same schema pass the dispatcher runs, for the same reason. `summary_of` is
        // what a durable approval row records, so a describer that reads `"5"` as absent wrote a
        // question nobody was asked about a call that never ran that way.
        crate::argtypes::coerce_arguments(&entry.tool.parameters(), &mut args);
        entry.tool.describe_call_scoped(&args, run)
    }

    /// What this build would say about one call, for a front end that draws a line per call and
    /// holds nothing but the name and the arguments (`#1174`).
    ///
    /// `None` for a tool this registry does not hold, so the caller can draw its own fallback
    /// instead of describing an unknown tool with the blob it was called with.
    pub fn describe(&self, name: &str, raw_args: &str) -> Option<String> {
        let entry = self.tools.get(name)?;
        let mut args = serde_json::from_str(raw_args).unwrap_or_else(|_| serde_json::json!({}));
        // `#1535`: coerced like the call it draws, so the line a front end shows and the line the
        // dispatcher runs describe the same arguments.
        crate::argtypes::coerce_arguments(&entry.tool.parameters(), &mut args);
        Some(entry.tool.describe_call_scoped(&args, &RunScope::default()))
    }

    /// [`dispatch`](Self::dispatch), telling the plugin hooks which tool call this is. With
    /// `[tools] concurrency` above 1 several calls are in flight at once and their
    /// `before_tool` / `after_tool` payloads interleave, so the id is how a hook tells them
    /// apart — and how an `after_tool` rewrite is matched to the call it belongs to.
    pub async fn dispatch_call(
        &self,
        name: &str,
        raw_args: &str,
        approver: &dyn Approver,
        call_id: Option<&str>,
    ) -> ToolOutcome {
        self.dispatch_scoped(name, raw_args, approver, call_id, &RunScope::default())
            .await
    }

    /// [`dispatch_call`](Self::dispatch_call) for a call made by a run: `run` is that run's
    /// scope, which a tool that starts children reads through [`Tool::call_scoped`].
    pub async fn dispatch_scoped(
        &self,
        name: &str,
        raw_args: &str,
        approver: &dyn Approver,
        call_id: Option<&str>,
        run: &RunScope,
    ) -> ToolOutcome {
        self.dispatch_authorised(name, raw_args, approver, call_id, run, Authority::default())
            .await
    }

    /// [`dispatch_scoped`](Self::dispatch_scoped) for a call that arrives with a licence (`#1639`).
    ///
    /// The only difference from a model's own call is the gate: a tool the enclosing execution's
    /// grant already names is not asked about again — that single card is the feature — while a
    /// tool outside it falls through to its own policy, which for a script means the bridge's
    /// refusal. Everything else — `[tools] disabled`, `deny`, the hooks, the checkpoints, the
    /// output cap — is the same funnel, unchanged.
    pub async fn dispatch_authorised(
        &self,
        name: &str,
        raw_args: &str,
        approver: &dyn Approver,
        call_id: Option<&str>,
        run: &RunScope,
        authority: Authority<'_>,
    ) -> ToolOutcome {
        let Some(entry) = self.tools.get(name) else {
            return ToolOutcome::unusable(format!("unknown tool `{name}`"));
        };
        let mut args: Value = if raw_args.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(raw_args) {
                Ok(v) => v,
                Err(e) => {
                    return ToolOutcome::unusable(format!("arguments are not valid JSON: {e}"))
                }
            }
        };
        // `#1461`: one schema-guided pass, here and nowhere else — after the parse above and
        // before the hooks and the gate below, so the payload a `before_tool` hook reads and the
        // `Pending` row a resumed run replays are the arguments the call will actually run with.
        // A model that writes `"True"` for a boolean used to reach a tool that read it as `false`.
        crate::argtypes::coerce_arguments(&entry.tool.parameters(), &mut args);
        if entry.disabled {
            return ToolOutcome::err(format!(
                "tool `{name}` is disabled in the config (`[tools] disabled`)"
            ));
        }
        if entry.policy == Policy::Deny {
            return ToolOutcome::err(format!("tool `{name}` is disabled by policy"));
        }
        // Guards run before the approval prompt: a plugin that forbids the call must not
        // first send the user a prompt for it, and a refusal is final.
        if let Verdict::Deny(reason) = self.hooks.before(name, &args, call_id).await {
            return self
                .hooks
                .after(name, &args, ToolOutcome::err(reason), call_id)
                .await;
        }
        // `#1639`: whether a **person** answered this call's own card. A licence for a script is
        // only ever spent by one, so the fact has to reach `execute_code` through the scope.
        let mut person = false;
        if entry.policy == Policy::Ask && entry.tool.needs_approval_scoped(&args, run) {
            // `#1639`: a licence the execution already paid for covers this call. Asking again is
            // exactly the per-call tax the licence exists to remove — and the card named this
            // tool, so the person has seen what it may do.
            let covered = authority
                .licence
                .is_some_and(|licence| licence.refusal(name, &args).is_none());
            if !covered {
                let summary = entry.tool.describe_call_scoped(&args, run);
                // `#1112`: the gate gets the state a ruling needs, from the tool that owns the root.
                let pending = crate::approvals::Pending::new(
                    call_id.unwrap_or_default(),
                    name,
                    summary.clone(),
                    // `#1461`: the row a resumed run replays carries the **coerced** arguments, which
                    // is the promise `Pending::args` makes — "the arguments as the call will run".
                    serde_json::to_string(&args).unwrap_or_else(|_| raw_args.to_string()),
                )
                .with_facts(entry.tool.facts(&args));
                let answered = approver.answer(&pending).await;
                match answered.decision {
                    crate::approvals::Decision::Allow => {
                        // `#1639`: a **person's** `Allow` is what a script's licence is spent by.
                        // A rule's `allow` (`--yes`, `/yolo`) is not one, so it buys the script
                        // nothing — that is decision 5, and it is why the decider travels here.
                        person = answered.by == crate::approvals::Decider::User;
                    }
                    crate::approvals::Decision::Deny(reason) => {
                        // `#825`: the sentence names the decider. A judge's refusal used to reach the
                        // model as the person's, and the model repeated that to the person.
                        return ToolOutcome::err(crate::approvals::declined(
                            name,
                            answered.by,
                            &reason,
                        ));
                    }
                    crate::approvals::Decision::Defer => {
                        // Not run, and not answered: the caller records the call and stops the turn.
                        // Returning a normal result here would tell the model the tool ran or failed,
                        // which is the one thing nobody knows yet.
                        return ToolOutcome::awaiting(format!(
                            "`{name}` is not approved yet; the call is waiting for an answer"
                        ));
                    }
                }
            }
        }
        // The snapshot, taken here because this is the one place every call passes: after the
        // gate (a refused call changes nothing) and before the tool runs (the old bytes are what
        // is being kept). The model is never told; there is no tool to ask for one.
        if let Some(checkpoints) = self.checkpoints.clone() {
            crate::checkpoints::before_call(checkpoints, name, &args).await;
        }
        let scope = CallScope {
            approver,
            run,
            registry: self,
            call_id,
            // `#1639`: this call's own fact, and the licence it inherited — a nested
            // `execute_code` keeps the licence the outer execution paid for.
            authority: Authority {
                person,
                licence: authority.licence,
            },
        };
        let outcome = match entry.tool.call_output(args.clone(), &scope).await {
            Ok(out) => ToolOutcome::ok_with(out.text, out.images),
            // `#369`: a call made through `tool_call` met a deferral and handed it back. The gate
            // has not answered, so this is not a result for the model to read — it goes up as the
            // same "waiting" outcome a top-level call produces, and the turn stops on it.
            Err(ToolError::Deferred(message)) => ToolOutcome::awaiting(message),
            Err(e) => ToolOutcome::err(e.to_string()),
        };
        // What landed goes into the agent-write ledger: without it a restore cannot tell the
        // agent's own content from a person's edit, and safe mode would either clobber or
        // restore nothing.
        if let Some(checkpoints) = self.checkpoints.as_ref() {
            crate::checkpoints::after_call(checkpoints, name, &args, outcome.is_error);
        }
        // `#414`: **nothing here truncates.** The cap used to be applied right here, and the
        // `redact-secrets` loop hook ran afterwards in the runtime — so a secret that ended at
        // `max_output_bytes` was already cut in half when redaction looked at it, and a
        // length-bounded pattern cannot match a token missing its tail: its prefix reached the
        // transcript. The cap belongs to the caller now, after the loop hooks (see
        // [`ToolRegistry::max_output_bytes`]); each tool bounds its own read, so the string
        // between here and there is still bounded.
        self.hooks.after(name, &args, outcome, call_id).await
    }
}

/// Truncate to at most `max` bytes on a word boundary, noting the cut.
///
/// `#414`: a character boundary is not the same as a *token* boundary. A cutting point that landed
/// inside a secret published half of it — `sk-abcdefgh` and no more — and no pattern catches that:
/// the `sk-` rule wants twenty characters of key behind the prefix, so half a key reads as an
/// error message and survives every redaction pass. So the cut backs up to the last separator
/// inside a short window and drops the fragment with it. Losing one word out of a truncated output
/// costs a reader nothing; losing the head of their key to a transcript costs them the key.
///
/// `#2009`: the note is counted **inside** `max`, not appended past it. The marker used to be
/// added after the cut, so an answer could come back `max + 19` bytes — over the ceiling this
/// function promises and `docs/TECHNICAL.md` repeats. A `max` too small to hold the marker has no
/// room to reserve and keeps the old cut, which is a cap nobody can mean.
pub fn truncate(s: String, max: usize) -> String {
    truncate_with(s, max, TRUNCATION_MARKER)
}

/// Truncate to `max` bytes with `marker` counted inside the cap, noting the cut.
///
/// `#2009`: the notice is paid for out of the same ceiling it announces, so a cut answer is never
/// longer than the `max` it was given. Separate from [`truncate`] because `#2685` gives the notice
/// a second wording — one that names the file holding the rest.
fn truncate_with(mut s: String, max: usize, marker: &str) -> String {
    if s.len() <= max {
        return s;
    }
    let mut cut = match max.checked_sub(marker.len()) {
        Some(room) => room,
        None => max.min(s.len()),
    };
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut floor = cut.saturating_sub(200);
    while !s.is_char_boundary(floor) {
        floor += 1;
    }
    if let Some(at) = s[floor..cut]
        .rfind(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '>' | '=' | '&'))
    {
        cut = floor + at;
    }
    s.truncate(cut);
    s.push_str(marker);
    s
}

/// Where the whole text of an over-cap tool answer is kept (`#2685`).
///
/// The cap on what the model reads is not a cap on what the tool said: a `cargo test` run cut at
/// 32 KiB left the model guessing at the rest, and its only recourse was a second execution with a
/// narrower filter — a second approval card under `shell = "ask"` and, for a build log, not cheap.
/// So the rest goes to a file and the cut text names it. `read_file` opens the path because the
/// directory is a read root (`config::read_roots`).
///
/// The file is named by the *content* ([`crate::memory_bank::fingerprint`]), so the same answer
/// twice is one file rather than two, and a re-run of the same call costs nothing extra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spill {
    /// The directory every session's spill files live under — `<state_dir>/tool-output`.
    pub root: std::path::PathBuf,
    /// The session the answer belongs to, one directory each.
    pub session: String,
}

/// How many spill files the whole directory may hold before the oldest is dropped (`#2685`).
const SPILL_KEEP_FILES: usize = 256;

/// How many bytes the whole spill directory may hold before the oldest is dropped (`#2685`).
const SPILL_KEEP_BYTES: u64 = 32 * 1024 * 1024;

impl Spill {
    /// The file one answer's whole text goes to: `<root>/<session>/<fingerprint>.txt`.
    pub fn path(&self, text: &str) -> std::path::PathBuf {
        let segment: String = self
            .session
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let segment = if segment.is_empty() {
            "unknown".to_string()
        } else {
            segment
        };
        self.root.join(segment).join(format!(
            "{:016x}.txt",
            crate::memory_bank::fingerprint(text)
        ))
    }

    /// Write `text` whole and answer the file that holds it.
    ///
    /// `None` when the write failed: the caller then sends today's marker and claims nothing about
    /// a file that does not exist. A tool answer never fails because a spill failed.
    pub fn write(&self, text: &str) -> Option<std::path::PathBuf> {
        let path = self.path(text);
        let dir = path.parent()?.to_path_buf();
        std::fs::create_dir_all(&dir).ok()?;
        if !path.is_file() {
            std::fs::write(&path, text).ok()?;
        }
        sweep_spill(&self.root, &path);
        Some(path)
    }
}

/// Bound the spill directory: at most [`SPILL_KEEP_FILES`] files and [`SPILL_KEEP_BYTES`] bytes
/// across every session, oldest dropped first and the file just named never one of them.
///
/// A directory that only grows is its own problem. The sweep is shared with the re-encode cache
/// (`#2687`) — one implementation, so the two directories cannot drift apart in what they keep.
fn sweep_spill(root: &std::path::Path, keep: &std::path::Path) {
    crate::attachments::sweep_files(root, SPILL_KEEP_FILES, SPILL_KEEP_BYTES, keep);
}

/// Maximum bytes captured per pipe stream on a foreground `shell` call before dropping the pipe
/// (`#3257`). Kept well above `[tools] max_output_bytes` so normal commands finish without
/// `SIGPIPE` (`exit code: 141`) and [`truncate_spilling`] writes the complete output to disk while
/// keeping the inline model-facing slice bounded by `max_output_bytes`.
pub const MAX_CAPTURE_BYTES: usize = 2 * 1024 * 1024;

/// Strip ANSI escape sequences and collapse carriage-return (`\r`) progress-bar redraws while
/// preserving standard `\r\n` line endings (`#3251`).
pub fn sanitize_terminal_output(raw: &str) -> String {
    if !raw.contains('\u{1b}') && !raw.contains('\r') {
        return raw.to_string();
    }
    let stripped = if raw.contains('\u{1b}') {
        std::borrow::Cow::Owned(crate::compact::strip_ansi(raw))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    if !stripped.contains('\r') {
        return stripped.into_owned();
    }
    let mut out = String::with_capacity(stripped.len());
    for (idx, raw_line) in stripped.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let kept = match line.rfind('\r') {
            Some(pos) => &line[pos + 1..],
            None => line,
        };
        out.push_str(kept);
    }
    out
}

/// Truncate to `max` bytes keeping both head (30%) and tail (70%), placing `marker` in the middle
/// (`#3251`). Falls back to [`truncate_with`] when `max` leaves too little room for a split.
fn truncate_head_tail(s: String, max: usize, marker: &str) -> String {
    if s.len() <= max {
        return s;
    }
    let Some(room) = max.checked_sub(marker.len()) else {
        return truncate_with(s, max, marker);
    };
    if room < 64 {
        return truncate_with(s, max, marker);
    }
    let mut head_end = (room * 3 / 10).min(s.len());
    while head_end > 0 && !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    if let Some(nl) = s[..head_end].rfind('\n') {
        if nl >= head_end / 2 {
            head_end = nl;
        }
    }
    let tail_budget = room.saturating_sub(head_end);
    let mut tail_start = s.len().saturating_sub(tail_budget).max(head_end);
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if let Some(nl) = s[tail_start..].find('\n') {
        if nl < tail_budget / 4 && tail_start + nl < s.len() {
            tail_start += nl + 1;
        }
    }
    let mut out = String::with_capacity(head_end + marker.len() + (s.len() - tail_start));
    out.push_str(&s[..head_end]);
    out.push_str(marker);
    out.push_str(&s[tail_start..]);
    out
}

/// Truncate to `max` bytes, naming in the cut text the file that holds what was cut (`#2685`).
///
/// The whole pre-cut string is written to `spill` first, so the path the notice names is one that
/// holds everything the model did not read. If there is no spill directory, or the write fails, the
/// answer is byte-for-byte what [`truncate`] has always given: the marker alone, no path, no error
/// in the turn. A notice too long to fit inside the cap it announces falls back to the marker.
pub fn truncate_spilling(s: String, max: usize, spill: Option<&Spill>) -> String {
    if s.len() <= max {
        return s;
    }
    let Some(spill) = spill else {
        return truncate(s, max);
    };
    let path = spill.path(&s);
    let note = format!(
        "\n[output truncated: the whole {} bytes are in {} — read_file opens it]\n",
        s.len(),
        path.display()
    );
    // A notice that leaves no room for text is not a notice: the cap wins, and the marker is what
    // a path longer than `max` gets.
    if note.len() + 16 > max {
        return truncate(s, max);
    }
    if spill.write(&s).is_none() {
        return truncate(s, max);
    }
    truncate_head_tail(s, max, &note)
}

/// Cap a tool's own answer at `max` bytes, cutting on a line boundary and noting the cut.
///
/// `#2014`: `plan`, `cronjob_manage list` and `skill_view` build their whole answer in memory, and
/// only the *caller's* cap stood between that string and the model — so a long list was allocated in
/// full and then cut wherever `tools.max_output_bytes` fell, mid-line and with nothing saying which
/// tool had been cut. This is the tool's own ceiling, on a line boundary, with the same notice a
/// truncated answer always ends with.
pub(crate) fn cap_lines(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut cut = max.saturating_sub(TRUNCATION_MARKER.len()).min(text.len());
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    // The last whole line that fits: a step or a job half-shown is a step misread.
    let at = text[..cut].rfind('\n').unwrap_or(cut);
    text.truncate(at);
    text.push_str(TRUNCATION_MARKER);
}

pub(crate) fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    match args.get(key) {
        Some(Value::String(text)) => Ok(text.as_str()),
        // `#1833`: absent and present-but-not-a-string used to collapse into one sentence, so a
        // model that had sent a number, a list or a transport-mangled value was told the field was
        // *missing* — and retried the same call forever, or fell back to rewriting the whole file.
        // The refusal names what arrived.
        None | Some(Value::Null) => Err(ToolError::InvalidArgs(format!(
            "missing string field `{key}` — pass it as a JSON string"
        ))),
        Some(other) => Err(ToolError::InvalidArgs(format!(
            "`{key}` must be a string, not {} — got {}",
            json_kind(other),
            clip_value(other)
        ))),
    }
}

/// The timeout one tool call asked for, capped by the configured ceiling (`#2378`).
///
/// Absent or `null` keeps the ceiling. A positive whole number of seconds shortens the call; a
/// larger request is capped rather than refused, because the ceiling is the promise the profile
/// made and a model asking for more is asking for something the profile already declined.
pub(crate) fn call_timeout(args: &Value, max: Duration) -> Result<Duration, ToolError> {
    match args.get("timeout") {
        None | Some(Value::Null) => Ok(max),
        Some(Value::Number(n)) => {
            let secs = n.as_u64().ok_or_else(|| {
                ToolError::InvalidArgs(
                    "`timeout` must be a positive whole number of seconds".into(),
                )
            })?;
            if secs == 0 {
                return Err(ToolError::InvalidArgs(
                    "`timeout` must be at least 1 second".into(),
                ));
            }
            Ok(Duration::from_secs(secs).min(max))
        }
        Some(other) => Err(ToolError::InvalidArgs(format!(
            "`timeout` must be a number of seconds, not {} — got {}",
            json_kind(other),
            clip_value(other)
        ))),
    }
}

/// An optional string argument: absent or `null` is `Ok(None)`, a wrong type is still refused.
///
/// The optional fields of the generation tools used to read `.and_then(Value::as_str)`, so a model
/// that sent `"format": 123` or `"image": ["a.png"]` had the field silently treated as omitted —
/// and a four-minute render, or a ninety-minute one, ran on defaults instead of hearing about the
/// mistake. `str_arg`'s refusal is the right shape for an optional field too.
pub(crate) fn opt_str_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(other) => Err(ToolError::InvalidArgs(format!(
            "`{key}` must be a string, not {} — got {}",
            json_kind(other),
            clip_value(other)
        ))),
    }
}

/// A JSON value's kind, spelled for a sentence (`#1833`).
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// The value itself, short enough to quote inside a refusal (`#1833`).
fn clip_value(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() <= 80 {
        text
    } else {
        format!("{}…", text.chars().take(80).collect::<String>())
    }
}

/// One lock per file, so two edits of the same path cannot interleave (#779).
///
/// `[tools] concurrency > 1` lets one turn emit two `patch` calls on one file in a single
/// response — or a main run and a delegate do it — and both read the old content before either
/// writes, so the second write clobbers the first. A unique temp name stops the two from sharing a
/// file, not from sharing a stale read; this is the other half.
///
/// The table keeps one `Arc` per path this process has edited and never shrinks: bounded by the
/// number of files a session touches, and cheaper than a lifetime dance around the guard.
static EDIT_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Take the edit lock for `path`; hold the guard across the read-modify-write.
pub(crate) async fn lock_for_edit(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    let key = edit_lock_key(path);
    let lock = {
        // A panic while the table was locked is not a reason to refuse every later edit: nothing
        // in it can be left half-built (an entry is one `Arc`).
        let mut table = EDIT_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        table
            .entry(key)
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    lock.lock_owned().await
}

/// The key one path's edit lock is held under (`#1647`).
///
/// `canonicalize` is the identity of a file that exists, and nothing at all for one that does not —
/// and the raw path it fell back to was a *different* key for the same new file reached through a
/// symlinked directory, so `link_dir/new.rs` and `real_dir/new.rs` took two locks and two edits
/// could interleave. The deepest ancestor that exists is the part with an identity; the missing
/// tail is appended to it.
fn edit_lock_key(path: &Path) -> PathBuf {
    // `#1792`: `file_name()` answers `None` for `..`, so a path whose missing tail carried one
    // (`existing/missing/../new.rs`) locked under `existing/missing/new.rs` — a key for a file
    // nobody was editing. Normalising lexically first makes the key the path the write addresses.
    let path = normalize(path);
    let path = path.as_path();
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let mut tail: Vec<std::ffi::OsString> = path.file_name().map(Into::into).into_iter().collect();
    let mut at = path.parent();
    while let Some(dir) = at {
        if let Ok(real) = std::fs::canonicalize(dir) {
            let mut key = real;
            for part in tail.iter().rev() {
                key.push(part);
            }
            return folded(key);
        }
        if let Some(name) = dir.file_name() {
            tail.push(name.to_os_string());
        }
        at = dir.parent();
    }
    folded(path.to_path_buf())
}

/// The same key on a case-insensitive filesystem (`#1792`).
///
/// Two paths that differ only in case are one file on macOS and Windows, so two mutexes for them
/// would let two edits of one file interleave. The fold is ASCII and only where the platform needs
/// it: a case-sensitive filesystem keeps the distinction the filesystem itself keeps.
fn folded(key: PathBuf) -> PathBuf {
    if !cfg!(any(target_os = "windows", target_os = "macos")) {
        return key;
    }
    match key.to_str() {
        Some(text) => PathBuf::from(text.to_ascii_lowercase()),
        None => key,
    }
}

/// Create `dir` and any missing parents, refusing when the nearest ancestor that already exists
/// resolves outside `root` (`#2120`).
///
/// `create_dir_all` walks down from the first missing component and follows symlinks on the way, so
/// a directory swapped for a link to somewhere else during a long network call (`speak`'s request,
/// a render) left the new subdirectories on the far side — and the `canonicalize` that ran
/// afterwards only *reported* the escape, after the directories existed. Checking the deepest
/// existing ancestor first closes that window: nothing is created until the ground it would be
/// created on has been proved to be inside the root. The caller still re-resolves the parent
/// afterwards for the write itself; this is the check that has to come before the mkdir.
pub(crate) async fn create_dir_all_confined(dir: &Path, root: &Path) -> Result<(), String> {
    let mut existing = dir;
    while tokio::fs::symlink_metadata(existing).await.is_err() {
        match existing.parent() {
            Some(parent) => existing = parent,
            // Nothing on this path exists, not even `/`: the create below will say why.
            None => break,
        }
    }
    match tokio::fs::canonicalize(existing).await {
        Ok(resolved) if resolved.starts_with(root) => {}
        Ok(resolved) => {
            return Err(format!(
                "its directory `{}` resolves to `{}`, outside workspace `{}`",
                existing.display(),
                resolved.display(),
                root.display()
            ))
        }
        // The ancestor exists but cannot be resolved: the create that follows is where this
        // belongs, and it names the same path.
        Err(_) => {}
    }
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// Write `content` beside `path` and rename it over, so a reader sees the old file or the new
/// one and a crash leaves no half-written file. `patch` and `skill_manage` both edit in place;
/// one implementation, so neither can be the one that truncates on a full disk.
///
/// `#374`: a rename does not carry over two things about the file it replaces.
///
/// **The mode.** The temp file was written with the umask's default and renamed into place, so
/// patching an executable script left it `0644` — `./run.sh`, and anything on the scripts `PATH`,
/// stopped working, silently, while the edit reported success. The mode belongs to the file, not to
/// the write.
///
/// **The link.** `patch` edits the file it was pointed at. Writing through a symlink and leaving the
/// link in place is what someone editing `link -> real` means; replacing the link with a regular file
/// leaves `real` untouched, which is the opposite of what they asked for. So the target is resolved
/// first and the link stays a link.
pub(crate) fn replace_file(path: &Path, content: &str) -> Result<(), ToolError> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mode = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let mut tmp = target.as_os_str().to_owned();
    // A counter, not just the pid (#779): `[tools] concurrency > 1` lets two `patch` calls on one
    // file run at once, and both wrote `file.tmp<pid>` — each rename moved whichever content was
    // in the shared file, so one edit silently vanished while both calls reported success.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tmp.push(format!(".tmp{}-{serial}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let wrote = std::fs::write(&tmp, content);
    let wrote = match (wrote, mode) {
        (Ok(()), Some(mode)) => std::fs::set_permissions(&tmp, mode),
        (wrote, _) => wrote,
    };
    wrote
        .and_then(|_| std::fs::rename(&tmp, &target))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            ToolError::Failed(format!("cannot write {}: {e}", path.display()))
        })
}

/// Lexically normalise (`.`/`..`) without touching the filesystem.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `requested` against `root` and ensure the result, after following symlinks in
/// its existing part, stays inside `root`. `root` must already be canonical.
pub fn confine(root: &Path, requested: &str) -> Result<PathBuf, ToolError> {
    let joined = normalize(&root.join(requested));
    let mut existing = joined.as_path();
    // `symlink_metadata` so a dangling symlink is resolved (and rejected if it points
    // outside) instead of being skipped as a missing path that a write would follow.
    while std::fs::symlink_metadata(existing).is_err() {
        existing = existing
            .parent()
            .ok_or_else(|| ToolError::Failed("path has no existing ancestor".into()))?;
    }
    let canon = std::fs::canonicalize(existing)
        .map_err(|e| ToolError::Failed(format!("cannot resolve path: {e}")))?;
    if !canon.starts_with(root) {
        return Err(ToolError::Failed(format!(
            "path `{requested}` is outside the workspace `{}`",
            root.display()
        )));
    }
    Ok(joined)
}

/// The directories a *reader* may open, in the order a refusal names them (`#1348`).
///
/// The workspace the tools write into is always the first. The rest are the places a run is handed
/// files it did not write: the attachments store, where an attached picture's original lives and
/// whose path the turn's own text spells out, and the Telegram lane's inbox, where a document's
/// path is the only handle a bot-chat turn gets. Before this, the message named a path that
/// `read_file`, `view_image`, `transcribe` and the dashboard's file routes all refused as "outside
/// the workspace" — a documented promise no reader could keep.
///
/// **Reads only.** `write_file`, `patch` and `speak` keep the one write root at [`Self::write_root`]:
/// a photo somebody attached is not the agent's to replace, which is why the store was put outside
/// the workspace in the first place.
#[derive(Debug, Clone)]
pub struct ReadRoots(Vec<PathBuf>);

impl ReadRoots {
    /// The workspace, canonical where it exists, then every other directory that differs from it.
    pub fn new(workspace: &Path, others: impl IntoIterator<Item = PathBuf>) -> Self {
        let workspace =
            std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let mut roots = vec![workspace];
        for root in others {
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        Self(roots)
    }

    /// Every read root, workspace first.
    pub fn as_slice(&self) -> &[PathBuf] {
        &self.0
    }

    /// The one directory a tool may write into.
    pub fn write_root(&self) -> &Path {
        &self.0[0]
    }
}

/// Resolve `requested` against each read root in turn, or refuse naming every directory searched.
///
/// Each root is tried with [`confine`]'s own rule, so a second root cannot be weaker than the first:
/// `..`, an absolute path outside and a symlink that leaves the tree are refused exactly as they are
/// inside the workspace. A relative path resolves against the workspace first, which is what every
/// existing caller meant.
pub fn confine_read(roots: &[PathBuf], requested: &str) -> Result<PathBuf, ToolError> {
    for root in roots {
        if let Ok(path) = confine(root, requested) {
            return Ok(path);
        }
    }
    let named: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
    Err(ToolError::Failed(format!(
        "path `{requested}` is outside every directory this run may read ({})",
        named.join(", ")
    )))
}

pub struct ReadFile {
    roots: ReadRoots,
    max_bytes: usize,
}

impl ReadFile {
    pub(crate) fn new(roots: ReadRoots, max_bytes: usize) -> Self {
        Self { roots, max_bytes }
    }

    /// `#1113`: lines `first..` up to `count` of them, or to the byte cap, with a notice saying
    /// where the read stopped and how many lines the file has.
    ///
    /// The whole file is walked even after the page is full, because the total is what makes a
    /// notice actionable — "979 lines" is the difference between paging and reporting UNVERIFIED.
    /// That walk is a buffered line read, not a second copy of the file in memory.
    async fn page(&self, path: &Path, first: u64, count: Option<u64>) -> Result<String, ToolError> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        let fail = |e: std::io::Error| ToolError::Failed(format!("{}: {e}", path.display()));
        let file = tokio::fs::File::open(path).await.map_err(fail)?;
        let mut reader = BufReader::new(file);
        let mut body = String::new();
        let mut seen: u64 = 0;
        let mut taken: u64 = 0;
        let mut last: u64 = 0;
        // `#1147`: the size of the line the page could not even start with, so the refusal can name
        // it instead of calling it longer than the cap it is under.
        let mut blocked: Option<usize> = None;
        let mut full = false;
        // `#2010`: a line is read with a ceiling of its own. A page holds no more than `max_bytes`,
        // and `next_line` buffered a whole line before anyone could say it did not fit — a file with
        // no `\n` in it put hundreds of megabytes on the heap to answer "too long for a page".
        // Anything past the cap is drained in `DRAIN_BYTES` pieces and counted, never kept.
        let cap = self.max_bytes.saturating_add(1);
        let mut raw: Vec<u8> = Vec::new();
        loop {
            raw.clear();
            let read = (&mut reader)
                .take(cap as u64)
                .read_until(b'\n', &mut raw)
                .await
                .map_err(fail)?;
            if read == 0 {
                break;
            }
            seen += 1;
            let mut len = read;
            let mut overlong = len == cap && raw.last() != Some(&b'\n');
            while overlong {
                raw.clear();
                let rest = (&mut reader)
                    .take(DRAIN_BYTES as u64)
                    .read_until(b'\n', &mut raw)
                    .await
                    .map_err(fail)?;
                len += rest;
                overlong = rest > 0 && raw.last() != Some(&b'\n');
            }
            // `lines()` used to strip the terminator; `read_until` keeps it, and both the refusal and
            // the page arithmetic below are about the line, not about the newline that ended it.
            let len = len - usize::from(raw.last() == Some(&b'\n'));
            if full || seen < first {
                continue;
            }
            if count.is_some_and(|n| taken >= n) {
                full = true;
                continue;
            }
            // The byte cap still binds: paging is not a way around it.
            if body.len() + len + 1 + PAGE_TRAILER > self.max_bytes {
                if last == 0 {
                    blocked = Some(len);
                }
                full = true;
                continue;
            }
            // Only reachable for a line that fits, so `raw` still holds the whole of it: an
            // over-long one is over `max_bytes` by construction and left the loop above `full`.
            //
            // `#2118`: a page is the same read with a window, so it answers what the unpaged
            // read above answers — a file that is not UTF-8 is an error, not `U+FFFD`. Lossy
            // decoding was worse than ugly here: one invalid byte became three, so the byte
            // arithmetic that decided the line fit (`len`, what was read) no longer described
            // the page that was built, and the answer could leave the cap by 3×.
            let text = std::str::from_utf8(&raw)
                .map_err(|_| ToolError::Failed(format!("{}: not valid UTF-8", path.display())))?;
            let line = text.strip_suffix('\n').unwrap_or(text);
            let line = line.strip_suffix('\r').unwrap_or(line);
            body.push_str(line);
            body.push('\n');
            taken += 1;
            last = seen;
        }
        // `#1147`: a file with no lines has no line 1 that could be past the end of it. `read_file`
        // answers `Ok("")` without a `limit`, and a `limit` is not a reason to turn the same file
        // into an error about paging past the end of it.
        if seen == 0 && first == 1 {
            return Ok(String::new());
        }
        if seen == 0 || first > seen {
            return Err(ToolError::Failed(format!(
                "{}: line {first} is past the end ({seen} lines)",
                path.display()
            )));
        }
        if last == 0 {
            // `#1147`: `PAGE_TRAILER` is reserved *inside* the same cap, so a line can be shorter
            // than `tools.max_output_bytes` and still not fit a page of it — and the old notice
            // called exactly that line "longer than tools.max_output_bytes". Measure the line
            // against the page it missed, and say both numbers.
            let room = self.max_bytes.saturating_sub(PAGE_TRAILER + 1);
            return Err(ToolError::Failed(format!(
                "{}: line {first} is {} bytes, and a page holds {room} bytes (tools.max_output_bytes \
                 is {}, {} of it reserved for the notice) — read it with `offset` past this line, or \
                 raise tools.max_output_bytes",
                path.display(),
                blocked.unwrap_or(0),
                self.max_bytes,
                PAGE_TRAILER
            )));
        }
        if last < seen {
            body.push_str(&format!(
                "[lines {first}-{last} of {seen} — continue with offset={}]",
                last + 1
            ));
        } else {
            body.push_str(&format!("[lines {first}-{last} of {seen} — end of file]"));
        }
        Ok(body)
    }
}

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a UTF-8 text file inside the workspace — or a file a turn was handed, such as an \
         attached document, whose path the message names. The answer is cut at \
         `tools.max_output_bytes`; pass `offset` (the line to start at) and `limit` (how many \
         lines) to read the rest. The result says which lines it covered and how many lines the \
         file has."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string","description":"Path relative to the workspace, or an absolute path under a directory this run may read (an attachment's original, a lane inbox file)"},
            "offset":{"type":"integer","description":"The line to start at, counting from 1. Omit to start at the beginning."},
            "limit":{"type":"integer","description":"How many lines to return. Omit to read to the byte cap."}
        },"required":["path"]})
    }
    fn describe_call(&self, args: &Value) -> String {
        let path = args["path"].as_str().unwrap_or("?");
        match line_arg(args, "offset").ok().flatten() {
            Some(from) => format!("read file {path} from line {from}"),
            None => format!("read file {path}"),
        }
    }
    fn facts(&self, args: &Value) -> Vec<String> {
        crate::tools::path_facts_in(self.roots.as_slice(), args.get("path"))
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let path = confine_read(self.roots.as_slice(), str_arg(&args, "path")?)?;
        let fail = |e: std::io::Error| ToolError::Failed(format!("{}: {e}", path.display()));
        // `#416`: `open(2)` on a FIFO with no writer blocks until somebody writes, so the check came
        // after the one call that could never return — the tool call and the turn hung, and a pool
        // thread went with them. `/dev/stdin` is only one spelling of that; a FIFO inside the
        // workspace is confined like any other path. Stat first, refuse what is not a regular file,
        // and open only what passed. (A file swapped between the two calls is a race this heuristic
        // does not try to win: the alternative is `O_NONBLOCK` and a read loop that means nothing to
        // this tool.)
        let meta = tokio::fs::metadata(&path).await.map_err(fail)?;
        if !meta.is_file() {
            return Err(ToolError::Failed(format!(
                "{}: not a regular file",
                path.display()
            )));
        }
        // `#1113`: a page is a different read. With no `offset` and no `limit` this is exactly the
        // read it always was — same cap, same `[output truncated]` notice — so no existing caller
        // changes shape.
        let first = line_arg(&args, "offset")?;
        let count = line_arg(&args, "limit")?;
        if first.is_some() || count.is_some() {
            return self.page(&path, first.unwrap_or(1), count).await;
        }
        let file = tokio::fs::File::open(&path).await.map_err(fail)?;
        // Read one byte past the cap so the registry can tell the output was cut.
        let mut buf = Vec::new();
        file.take(self.max_bytes as u64 + 1)
            .read_to_end(&mut buf)
            .await
            .map_err(fail)?;
        // `#416`: the cap is a byte count, so the cut can land inside a character — and the old
        // code answered that with lossy text while a *smaller* binary file was an error. Same file,
        // same content, two answers depending on size: a big binary came back as garbage the model
        // then reasoned about. Now the rule is the file's, not the cut's: what is not UTF-8 is an
        // error, and the one exception is the character this tool cut in half, whose text is kept.
        let cut = buf.len() > self.max_bytes;
        match String::from_utf8(buf) {
            Ok(text) => Ok(text),
            Err(e) if cut && e.utf8_error().error_len().is_none() => {
                // The cut fell inside a character — `error_len() == None` means "input ended
                // mid-sequence", which is this tool's doing and not the file's. Keep the text and
                // leave one replacement character where the cut landed, so the string is still past
                // the cap and the registry marks it as cut rather than passing a silently shorter
                // file off as the whole one.
                let valid = e.utf8_error().valid_up_to();
                let mut bytes = e.into_bytes();
                bytes.truncate(valid);
                Ok(format!("{}\u{FFFD}", String::from_utf8_lossy(&bytes)))
            }
            Err(_) => Err(ToolError::Failed(format!(
                "{}: not valid UTF-8",
                path.display()
            ))),
        }
    }
}

/// Room for the notice a paged read ends with, taken out of the same byte cap the caller set: the
/// setting bounds what reaches the model, and a trailer that pushed the answer past it would be a
/// page that cannot be read in the size it says it is.
const PAGE_TRAILER: usize = 96;

/// The notice a truncated answer ends with — counted inside the ceiling, not after it (`#2009`).
///
/// `#2318`: `pub(crate)`, so a tool that fills its answer row by row can reserve the notice's
/// bytes before the first row instead of building every row for `cap_lines` to cut afterwards.
pub(crate) const TRUNCATION_MARKER: &str = "\n[output truncated]";

/// The cap a tool that builds its whole answer holds itself to when nobody handed it the configured
/// one — `tools.max_output_bytes`'s own default, so a tool built outside the runtime (a test, a
/// harness) is still bounded (`#2014`).
pub(crate) const DEFAULT_OUTPUT_CAP: usize = 32 * 1024;

/// How much of an over-long line a page reads at a time while walking past it (`#2010`). Nothing is
/// kept: the refusal wants the line's length and the notice wants the file's line count, and both
/// are counted as the bytes go by.
const DRAIN_BYTES: usize = 64 * 1024;

/// A positive line number from an optional argument, or a refusal naming the field (#1113).
fn line_arg(args: &Value, key: &str) -> Result<Option<u64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().filter(|n| *n >= 1).map(Some).ok_or_else(|| {
            ToolError::InvalidArgs(format!(
                "`{key}` must be a line number counting from 1, got {v}"
            ))
        }),
    }
}

/// `write_file`: the workspace, and one more allowed root, the scripts directory.
///
/// The second root is the point of the `script` tool: a directory the agent is *meant* to
/// write into. It is the user's own config directory, so it is one extra place rather than a
/// way out of the workspace, and it is confined the same way — symlinks followed, `..` and
/// absolute paths resolved — against its own canonical form.
pub struct WriteFile {
    root: PathBuf,
    scripts: Option<PathBuf>,
    description: String,
    /// Beyond this many bytes, clobbering an existing file needs `force`. A rewrite sends the
    /// whole file as a tool-call argument, and that argument stays in the conversation for the
    /// rest of the session; a 44 KB file rewritten once is ~12k tokens of context forever. 0
    /// switches the guard off.
    guard_bytes: usize,
    /// What formats this project, and whether this run may run it (`#1619`). Held here rather than
    /// in `Patch` because `patch` is built over a `WriteFile`: one implementation of the step, so
    /// the two tools cannot drift on what "formatted" means.
    format: crate::format::Step,
    /// The language server's opinion of this edit (`#1621`). Shared with the registry, which is what
    /// lets the runtime drain a verdict that missed the write's own budget.
    lsp: crate::lsp::write::Slot,
}

impl WriteFile {
    pub(crate) fn new(root: PathBuf, scripts: Option<PathBuf>) -> Self {
        // The fence is named here, not only in the refusal. A model that cannot see where the
        // workspace is plans against the path it was asked for and finds out after it has already
        // spent the whole file on a call that will be refused.
        let description = match &scripts {
            None => format!(
                "Create or overwrite a text file inside the workspace ({}). A path outside it is \
refused, so a file that belongs elsewhere is written here and moved with `shell`. To change part \
of a file that already exists, use `patch`: a rewrite carries the whole file, and the whole file \
stays in the conversation afterwards.",
                root.display()
            ),
            Some(dir) => format!(
                "Create or overwrite a text file inside the workspace ({}), or inside the scripts \
directory ({}) which takes an absolute path. A path outside both is refused. A script written \
there is not executable until you run `chmod +x` on it with `shell`; see the `script` tool. To \
change part of a file that already exists, use `patch`: a rewrite carries the whole file, and the \
whole file stays in the conversation afterwards.",
                root.display(),
                dir.display()
            ),
        };
        Self {
            root,
            scripts,
            description,
            guard_bytes: 0,
            format: crate::format::Step::default(),
            lsp: crate::lsp::write::Slot::default(),
        }
    }

    /// Share one language-server slot with the registry (`#1621`).
    pub(crate) fn with_lsp_slot(mut self, slot: crate::lsp::write::Slot) -> Self {
        self.lsp = slot;
        self
    }

    /// The language server's handle on a write of this file.
    pub(crate) fn lsp(&self) -> crate::lsp::write::Hook {
        self.lsp.get()
    }

    /// The formatter this run's `[tools]` table described (`#1619`).
    pub(crate) fn with_format(mut self, step: crate::format::Step) -> Self {
        self.format = step;
        self
    }

    /// Format the file this call just wrote, inside the caller's edit lock, and return the note to
    /// append to its sentence.
    ///
    /// The path is recorded first: `#1272`'s rule is that a recipe this run wrote is reported and
    /// never executed, and the write that created `.eclipse/environment.json` is exactly that case.
    /// Nothing here can fail — the bytes are on disk before this is called, and a formatter is a
    /// sentence about them, not a verdict on the edit.
    pub(crate) async fn format_after_write(&self, path: &Path) -> Option<String> {
        self.format.record(path);
        let loaded = crate::verify::resolve_in(&self.root, crate::verify::store_dir().as_deref())
            .ok()
            .flatten();
        self.format
            .apply(&self.root, loaded.as_ref(), path)
            .await
            .note()
    }

    /// Refuse to clobber an existing file **at least** `bytes` long unless the call says `force`.
    /// Configures the guard; `0` leaves `write_file` unguarded.
    ///
    /// The boundary is inclusive, which is the conservative reading of a safety limit: a file the
    /// size of the threshold is already the expensive rewrite this exists to stop. `0` disables it,
    /// and a creation is never a clobber.
    pub(crate) fn guard_bytes(mut self, bytes: usize) -> Self {
        self.guard_bytes = bytes;
        self
    }

    /// `joined` (already normalised) relative to the scripts directory, when it lies lexically
    /// inside it. The directory may not exist yet, so this cannot ask the file system; the
    /// symlink check happens afterwards, against the directory as it then is.
    fn relative_to_scripts(&self, joined: &Path) -> Option<PathBuf> {
        let dir = normalize(self.scripts.as_deref()?);
        let canon = std::fs::canonicalize(&dir).ok();
        std::iter::once(dir)
            .chain(canon)
            .find_map(|d| joined.strip_prefix(d).ok().map(Path::to_path_buf))
    }

    /// Where `requested` is to be written and the root it landed in: inside the workspace, else
    /// inside the scripts directory, else refused with both roots named.
    ///
    /// `#2766`: the root comes back with the path because the caller has to check the mkdir against
    /// it. [`confine`] proves the path is inside the root *then*, across the awaits that follow
    /// (the edit lock, the stat, the language-server snapshot) a parent can be swapped for a symlink
    /// to somewhere else, and a raw `create_dir_all` would follow it — which is the window
    /// [`create_dir_all_confined`] exists to close.
    pub(crate) fn resolve(&self, requested: &str) -> Result<(PathBuf, PathBuf), ToolError> {
        let in_workspace = confine(&self.root, requested);
        let Some(scripts) = &self.scripts else {
            return in_workspace
                .map(|path| (path, self.root.clone()))
                .map_err(|e| ToolError::Failed(format!("{e}{}", memory_file_hint(requested))));
        };
        if let Ok(path) = in_workspace {
            return Ok((path, self.root.clone()));
        }
        let outside = || {
            ToolError::Failed(format!(
                "path `{requested}` is outside the workspace ({}) and outside the scripts \
directory ({}){}",
                self.root.display(),
                scripts.display(),
                memory_file_hint(requested)
            ))
        };
        let joined = normalize(&self.root.join(requested));
        let rest = self.relative_to_scripts(&joined).ok_or_else(outside)?;
        let rest = rest.to_str().ok_or_else(outside)?;
        std::fs::create_dir_all(scripts)
            .map_err(|e| ToolError::Failed(format!("{}: {e}", scripts.display())))?;
        let canon = std::fs::canonicalize(scripts)
            .map_err(|e| ToolError::Failed(format!("{}: {e}", scripts.display())))?;
        confine(&canon, rest)
            .map(|path| (path, canon))
            .map_err(|_| outside())
    }
}

/// The sentence a refusal carries when the path is one of a profile's memory files.
///
/// `MEMORY.md` is written through `Memory` — its lock, its budget and its atomic rename — so
/// `write_file` and `patch` stay fenced out of the memory directory, deliberately. But the prompt
/// spells that file's absolute path out and tells the model it owns it, so the model reaches for
/// `patch` first (`#1584`): a refusal that does not name the door costs the turn, and the model
/// that guesses next may reach for `shell`, which bypasses the lock and the budget entirely.
fn memory_file_hint(requested: &str) -> &'static str {
    let name = Path::new(requested)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if matches!(name, "MEMORY.md" | "USER.md" | "AGENT.md") {
        " — a memory file is edited with the `memory` tool (`action: \"patch\"`, \"remove\" or \
         \"add\"`), which holds its lock and its budget; `write_file` and `patch` stay out of the \
         memory directory"
    } else {
        ""
    }
}

/// The facts for the paths a call names in its own text (`#1271`).
///
/// `shell` and `execute_code` have no `path` argument: the targets are words in a command, a
/// program, or a `cwd`. Without them the judge had no page to be contradicted by, and the
/// reported denial — "an arbitrary path outside the working directory" about a file inside it —
/// was unanswerable.
pub(crate) fn path_facts_from_text(root: &Path, text: &str) -> Vec<String> {
    let roots = [root.to_path_buf()];
    let mut out: Vec<String> = Vec::new();
    for (_, path) in crate::judge::named_paths(text) {
        let fact = path_fact(&roots, &path);
        if !out.contains(&fact) {
            out.push(fact);
        }
        // A program can name a hundred paths; the gate shows a page, not a directory listing.
        if out.len() >= 12 {
            break;
        }
    }
    out
}

/// The facts for the paths a **program** names (`#1603`).
///
/// [`path_facts_from_text`] reads prose, where a path is any word carrying a `/` or a `.` — right
/// for a command, wrong for a program. Run over one, that scanner reports every call expression and
/// every comment as a place on disk: the 355-character python snippet from the reported session
/// produced eight "paths" (`re.S`, `m.group(1`, `open('…').read`, `js.count(a`), every one of them
/// `absent`, and the harness that followed produced seventy-two, the first of which made `//` a
/// directory "outside every directory this run may read". The judge ruled on that page — it
/// escalated, then refused — so a program's page is built from its string literals and nothing
/// else.
pub(crate) fn path_facts_from_literals(root: &Path, code: &str) -> Vec<String> {
    let roots = [root.to_path_buf()];
    let mut out: Vec<String> = Vec::new();
    for (_, path) in crate::judge::literal_paths(code) {
        // `#1646`: the extension test was there to drop a URL path (`"/v1/models"`), and it took
        // every extensionless file with it — `/etc/passwd` and `~/.ssh/id_rsa` are places on this
        // disk and were missing from the page of the program that names them. A literal is kept
        // when its last segment is named like a file *or* when it is on disk.
        let named = path.rsplit('/').next().unwrap_or_default().contains('.');
        let target = if Path::new(&path).is_absolute() {
            PathBuf::from(&path)
        } else {
            root.join(&path)
        };
        if !named && !literal_on_disk(&target, &path) {
            continue;
        }
        let fact = path_fact(&roots, &path);
        if !out.contains(&fact) {
            out.push(fact);
        }
        // A program can name a hundred paths; the gate shows a page, not a directory listing.
        if out.len() >= 12 {
            break;
        }
    }
    out
}

/// Whether a program's literal names something on this disk (`#1646`).
///
/// `~` is read as the home it means: the gate is about what the program will touch, and
/// `~/.ssh/id_rsa` touches it whether or not the workspace has a `~` directory. `symlink_metadata`
/// rather than `exists`, so a dangling link — a row this disk really has — is not lost (`#1692`).
fn literal_on_disk(target: &Path, literal: &str) -> bool {
    let resolved = match literal.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(home) => PathBuf::from(home).join(rest),
            None => return false,
        },
        None => target.to_path_buf(),
    };
    resolved.symlink_metadata().is_ok()
}

/// The fact for a tool's own `path` argument, against the one root that tool writes through.
pub(crate) fn path_facts(root: &Path, named: Option<&Value>) -> Vec<String> {
    let roots = [root.to_path_buf()];
    path_facts_in(&roots, named)
}

/// The same fact against every directory a reader may open (`#1348`): the workspace, and the store a
/// turn was handed files from. A reader that can open a path must not have its facts call that path
/// "outside the workspace" — the judge reads these lines to settle exactly that question (`#1271`).
pub(crate) fn path_facts_in(roots: &[PathBuf], named: Option<&Value>) -> Vec<String> {
    match named.and_then(Value::as_str) {
        Some(raw) => vec![path_fact(roots, raw)],
        None => Vec::new(),
    }
}

/// One path's fact line: whether it exists, and — `#1271` — which of the roots it is inside, so a
/// refusal that claims it is not can be settled by the page the judge was given.
fn path_fact(roots: &[PathBuf], raw: &str) -> String {
    let shown = if raw.chars().count() > 120 {
        format!("{}…", raw.chars().take(120).collect::<String>())
    } else {
        raw.to_string()
    };
    let first = roots.first().cloned().unwrap_or_default();
    let target = if let Some(rest) = raw.strip_prefix("~/") {
        // `#1791`: a `~` literal is a place on this disk, and joining it to the workspace made the
        // fact line claim `~/.ssh/id_rsa` was *inside* the workspace.
        match std::env::var_os("HOME") {
            Some(home) => PathBuf::from(home).join(rest),
            None => first.join(raw),
        }
    } else if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        first.join(raw)
    };
    // Lexical, because `root/../x` starts with `root` as a string and does not as a path. A
    // symlink out of the tree is not resolved here: the fact says where the *word* points, and a
    // resolved tree would be a new filesystem claim between the ruling and the call.
    let clean = normalize(&target);
    let inside = roots.iter().find(|root| clean.starts_with(root));
    let where_ = match inside {
        Some(root) if *root == first => "inside the workspace",
        Some(_) => "inside a directory this run may read",
        None => "outside every directory this run may read",
    };
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() => {
            format!("`{shown}`: exists, a directory, {where_}")
        }
        Ok(meta) if meta.is_file() => {
            format!("`{shown}`: exists, {} bytes, {where_}", meta.len())
        }
        Ok(_) => format!("`{shown}`: exists, not a regular file, {where_}"),
        Err(_) => format!("`{shown}`: absent, {where_}"),
    }
}

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write_file"
    }

    fn facts(&self, args: &Value) -> Vec<String> {
        // `#2119`: `resolve` sends a path the workspace refuses into the scripts directory, so the
        // page the judge reads has to name that directory too. Testing `self.root` alone described
        // a write the tool performs as `outside every directory this run may read`, and the judge
        // (`judge.rs`) reads exactly this line to decide.
        match &self.scripts {
            Some(dir) => {
                let roots = [self.root.clone(), normalize(dir)];
                crate::tools::path_facts_in(&roots, args.get("path"))
            }
            None => crate::tools::path_facts(&self.root, args.get("path")),
        }
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        let path = match &self.scripts {
            Some(dir) => format!(
                "Path relative to the workspace ({}), or an absolute path inside the scripts \
directory ({})",
                self.root.display(),
                dir.display()
            ),
            None => format!("Path relative to the workspace ({})", self.root.display()),
        };
        json!({"type":"object","properties":{
            "path":{"type":"string","description":path},
            "content":{"type":"string"},
            "force":{"type":"boolean","description":"Replace an existing file even if it is large. A rewrite sends the whole file and it stays in the conversation; `patch` changes only the lines you name. Default false."}
        },"required":["path","content"]})
    }
    fn describe_call(&self, args: &Value) -> String {
        let path = args["path"].as_str().unwrap_or("?");
        let joined = normalize(&self.root.join(path));
        let in_scripts =
            !joined.starts_with(&self.root) && self.relative_to_scripts(&joined).is_some();
        format!(
            "write {} bytes to {path}{}",
            args["content"].as_str().map(str::len).unwrap_or(0),
            if in_scripts {
                " (scripts directory)"
            } else {
                ""
            }
        )
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let content = str_arg(&args, "content")?;
        let (path, root) = self.resolve(str_arg(&args, "path")?)?;
        // The argument *is* the file, so its size is a ceiling the model cannot talk its way past
        // (#847): the same limit `patch` enforces, because a file this tool may not write whole is
        // one `patch` may not rewrite either.
        if content.len() > crate::tools_patch::MAX_BYTES {
            return Err(ToolError::Failed(format!(
                "refused: {} bytes, over the {}-byte limit for `write_file`. Write it in parts and \
                 extend it with `patch`, or write it with a program through `shell`",
                content.len(),
                crate::tools_patch::MAX_BYTES
            )));
        }
        // Held from before the stat to after the rename, exactly as `patch` does (#779, #847): a
        // `write_file` and a `patch` of one path in the same turn would otherwise both start from
        // one version of it, and whichever wrote second silently dropped the other's edit.
        let edit = lock_for_edit(&path).await;
        // A FIFO or a device passes every size check there is — `len()` is 0 — and then
        // `open(O_WRONLY)` waits for a reader that never comes, on a blocking-pool thread that
        // outlives the cancelled call (#847). `patch` refuses the same files.
        match tokio::fs::metadata(&path).await {
            Ok(md) if !md.is_file() => {
                return Err(ToolError::Failed(format!(
                    "{}: not a regular file; `write_file` writes files",
                    path.display()
                )))
            }
            _ => {}
        }
        // A rewrite of a file that already exists is the expensive way to make a small change:
        // the whole file rides in this call's arguments and stays in the conversation afterwards.
        // Past the guard, the model has to mean it — `patch` for an edit, or `force` for a real
        // replacement — instead of quietly paying the whole file again.
        // `#1461`: absent means `false`; present-and-not-a-boolean is refused rather than read as
        // `false`, because `"force": "True"` used to be the same request silently denied.
        let force = crate::argtypes::bool_arg(&args, "force")?;
        if self.guard_bytes > 0 && !force {
            if let Ok(meta) = tokio::fs::metadata(&path).await {
                let existing = meta.len() as usize;
                if existing >= self.guard_bytes {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    return Err(ToolError::Failed(format!(
                        "refused: {name} already exists at {} bytes. Rewriting it means sending all \
{existing} bytes again, and they stay in the conversation for the rest of the session. Use \
`patch` for the lines you want to change — that carries only those lines — or call write_file \
again with `force: true` if the file really has to be replaced whole.",
                        existing
                    )));
                }
            }
        }
        // `#1621`: the bytes this write is about to replace, for the language server's baseline.
        // Only when a server is configured, and only under the snapshot cap — a run with LSP off
        // pays no read at all, so its writes are byte-identical to what they were.
        let lsp = self.lsp();
        let before = if lsp.enabled() {
            crate::lsp::write::snapshot(&path).await
        } else {
            crate::lsp::write::Before::Missing
        };
        if let Some(parent) = path.parent() {
            // `#2766`: `confine` ran before the awaits above, and a parent swapped for a symlink
            // during them would have been followed by a raw `create_dir_all` — the exact window
            // `create_dir_all_confined` closes.
            create_dir_all_confined(parent, &root)
                .await
                .map_err(|e| ToolError::Failed(format!("{}: {e}", parent.display())))?;
        }
        // A temp file and a rename, not a truncate in place (#847, #866): a reader sees the old file
        // or the new one, never a half-written one, and a crash or a cancel leaves the old file.
        // Off the async worker for the same reason `patch` does it there: a slow filesystem would
        // otherwise block the event loop for the length of the write.
        let target = path.clone();
        let body = content.to_string();
        let written = tokio::task::spawn_blocking(move || replace_file(&target, &body))
            .await
            .map_err(|_| {
                ToolError::Failed(format!(
                    "{}: the write did not run; the blocking pool is gone. Nothing was written",
                    path.display()
                ))
            })?;
        written?;
        // Formatted before the sentence and before the guard is dropped (`#1619`): the guard covers
        // the formatter too, so a `patch` racing this write never reads a half-formatted file.
        let note = self.format_after_write(&path).await;
        // The text this edit left, taken while the guard still holds the path: a formatter may have
        // moved lines, and by the time a queued check runs another process may have written the
        // file again — its errors are not this edit's.
        let after = if lsp.enabled() {
            crate::lsp::write::snapshot(&path)
                .await
                .as_text()
                .map(str::to_string)
                .unwrap_or_else(|| content.to_string())
        } else {
            content.to_string()
        };
        // `#1621`: the server is asked **after** the lock is released. Inside it, a server round trip
        // would serialise every edit in the process behind a network-ish wait, and `#1619`'s
        // formatter already owns that critical section.
        drop(edit);
        let verdict = lsp.after_write(&path, before, &after).await;
        let mut sentence = format!("wrote {} bytes to {}", content.len(), path.display());
        if let Some(note) = note {
            sentence.push(' ');
            sentence.push_str(&note);
        }
        if let Some(verdict) = verdict {
            sentence.push(' ');
            sentence.push_str(&verdict);
        }
        Ok(sentence)
    }
}

pub struct Shell {
    root: PathBuf,
    /// Where skills are looked for when a `cwd` points outside the workspace.
    skill_roots: Vec<crate::skills::Root>,
    /// The scripts directory: a `cwd` may point into it, and the commands see it in
    /// `ECLIPSE_SCRIPTS_DIR` (and last on `PATH` unless an allowlist is set).
    scripts_dir: Option<PathBuf>,
    timeout: Duration,
    allowlist: Vec<String>,
    max_bytes: usize,
    /// Time between SIGTERM and SIGKILL when a timed-out command's process group is stopped.
    kill_grace: Duration,
    /// What the command may reach once it runs: nothing, a private PID namespace, or that plus a
    /// read-only filesystem. See [`crate::sandbox`].
    sandbox: crate::sandbox::Sandbox,
    /// Whether a person is asked about every command or only about the dangerous ones.
    ask: crate::config::ShellAsk,
    /// Built once at registry creation: `Tool::description` borrows it, and the ceiling is the
    /// configured `shell_timeout_secs` (`#2378`).
    description: String,
    /// The table `background: true` hands a command to (`#2378`); `None` in a bare test registry.
    processes: Option<std::sync::Arc<crate::tools_process::ProcessTable>>,
    /// `#2407`: secrets a person typed for this process, keyed by the run's session id. Memory
    /// only — never written to disk, never put in a result — so one sudo password answers the
    /// session's next sudo call without asking again.
    secrets: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
}

/// The `shell` description, naming the ceiling this process actually enforces (`#2378`).
pub(crate) fn shell_description(timeout: Duration) -> String {
    format!(
        "Run a command in the workspace directory and return its exit code, stdout and stderr. \
         Pass `cwd` to run it somewhere else inside the workspace, inside the scripts directory, \
         or inside a skill's own directory (to run that skill's `bash scripts/x.sh` as written); \
         any other directory is refused. The scripts directory is last on `PATH` (unless a shell \
         allowlist is set) and named in `ECLIPSE_SCRIPTS_DIR`, so a script there runs as a bare \
         command unless a real command has that name. Each call is bounded by {secs} s \
         (`[tools] shell_timeout_secs`): pass `timeout` (whole seconds, capped at that) to ask \
         for less. A broad scan can outrun any ceiling — narrow it (`--include`, a directory you \
         know is small, `2>/dev/null`) or wrap it in `timeout N`. Pass `background: true` for a \
         command that should outlive the call: it returns a job id immediately and the `process` \
         tool polls, waits on or kills it. Jobs live while this Eclipse process does.",
        secs = timeout.as_secs()
    )
}

pub(crate) const SHELL_KILL_GRACE: Duration = Duration::from_secs(2);

/// The shell runs in its own process group so a timeout can stop background
/// grandchildren too, not just the direct child.
#[cfg(unix)]
pub(crate) mod pgroup {
    use std::time::{Duration, Instant};

    fn signal(pgid: u32, sig: libc::c_int) {
        if let Ok(pgid) = libc::pid_t::try_from(pgid) {
            // SAFETY: plain syscall; a negative pid addresses the whole process group.
            unsafe { libc::kill(-pgid, sig) };
        }
    }

    /// One process, addressed by pid rather than by group.
    fn signal_pid(pid: u32, sig: libc::c_int) {
        if let Ok(pid) = libc::pid_t::try_from(pid) {
            // SAFETY: plain syscall. A pid that has been reused since the walk is a risk the caller
            // takes only while the child is still unreaped — see `Guard`.
            unsafe { libc::kill(pid, sig) };
        }
    }

    /// Every process that descends from `root`, found through the `ppid` column of `/proc`.
    ///
    /// A child that calls `setsid` leaves the process group, and the group kill misses it. The
    /// parent link survives `setsid` (only a reparent to init breaks it), so the tree is the one
    /// thing that still names it. Deliberately shallow: no cgroups, no root, nothing to set up —
    /// and it says so in the docs rather than pretending.
    fn descendants(root: u32) -> Vec<u32> {
        let mut parent_of: Vec<(u32, u32)> = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                // Gone between the listing and the read: a process not worth reporting.
                continue;
            };
            // `pid (comm) state ppid …`, and `comm` may hold spaces and parentheses — so the fields
            // start after the *last* `)`.
            let Some((_, rest)) = stat.rsplit_once(')') else {
                continue;
            };
            let Some(ppid) = rest
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            parent_of.push((pid, ppid));
        }
        let mut out = Vec::new();
        let mut frontier = vec![root];
        while let Some(parent) = frontier.pop() {
            for (pid, ppid) in &parent_of {
                if *ppid == parent && !out.contains(pid) {
                    out.push(*pid);
                    frontier.push(*pid);
                }
            }
        }
        out
    }

    /// SIGTERM, then SIGKILL, to the group *and* to every descendant still reachable by its parent
    /// link. The tree is walked before the first signal, because killing the parent is what makes a
    /// `setsid` grandchild unreachable.
    fn stop_tree(pgid: u32, sig: libc::c_int, tree: &[u32]) {
        signal(pgid, sig);
        for pid in tree {
            signal_pid(*pid, sig);
        }
    }

    fn alive(pgid: u32) -> bool {
        let Ok(pgid) = libc::pid_t::try_from(pgid) else {
            return false;
        };
        // SAFETY: signal 0 only checks that the group exists.
        let rc = unsafe { libc::kill(-pgid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    /// SIGTERM the group, wait up to `grace` for it to disappear, then SIGKILL it.
    /// The direct child is reaped on the way so it does not linger as a zombie that
    /// would keep the group "alive".
    pub async fn terminate(child: &mut tokio::process::Child, pgid: u32, grace: Duration) {
        // Before any signal: a `setsid` grandchild is only reachable through its parent, so the
        // walk has to happen while the parent is still there to name it.
        let tree = descendants(pgid);
        stop_tree(pgid, libc::SIGTERM, &tree);
        // `try_wait` below reaps the direct child, and a reaped group id is the kernel's to hand out
        // again: from that moment on `-pgid` may address somebody else's group, and a second
        // `descendants(pgid)` walk would describe their children (#866). The pids walked while the
        // child was still ours are what the late kill uses; the group id is used only until then.
        let mut reaped = false;
        let deadline = Instant::now() + grace;
        loop {
            if !reaped && matches!(child.try_wait(), Ok(Some(_))) {
                reaped = true;
            }
            if !alive(pgid) && tree.iter().all(|pid| !alive_pid(*pid)) {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut late = if reaped {
            Vec::new()
        } else {
            // A descendant of a descendant may have appeared in the meantime; one more walk costs a
            // directory listing.
            descendants(pgid)
        };
        late.extend(tree);
        late.sort_unstable();
        late.dedup();
        for pid in &late {
            signal_pid(*pid, libc::SIGKILL);
        }
        if !reaped {
            signal(pgid, libc::SIGKILL);
        }
        // A child in uninterruptible sleep (`D`) ignores SIGKILL until the kernel lets it go, and
        // waiting on it here would hold this worker past `timeout + kill_grace` with nothing left to
        // decide (#866). The group and every descendant have been signalled; the reaping can happen
        // without us.
        let _ = tokio::time::timeout(CHILD_REAP_GRACE, child.wait()).await;
    }

    /// How long a SIGKILLed child gets to be reaped before the call stops waiting for it.
    const CHILD_REAP_GRACE: Duration = Duration::from_secs(1);

    /// Whether a single pid still exists. Used only for a pid this process has not reaped, so the
    /// id cannot have been handed out twice.
    fn alive_pid(pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 only checks that the process exists.
        let rc = unsafe { libc::kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    /// SIGKILL to the group and to every descendant reachable by its parent link, synchronously.
    /// Used by the `process` tool to stop a background job (`#2378`).
    pub(crate) fn kill_group(pgid: u32) {
        stop_tree(pgid, libc::SIGKILL, &descendants(pgid));
    }

    /// SIGKILL to the group and to every descendant reachable by its parent link, synchronously.
    ///
    /// For a `Drop` with no runtime to wait on: an MCP server is driven over plain blocking pipes
    /// (`#418`), and killing only its direct child left an `npx`/`sh -c` grandchild running — and
    /// holding the stdout pipe, so the reader thread stayed blocked on a connection nobody owned.
    pub(crate) fn kill_now(pgid: u32) {
        let tree = descendants(pgid);
        stop_tree(pgid, libc::SIGKILL, &tree);
    }

    /// Kills the group if the run is cancelled (future dropped) before it finishes.
    pub struct Guard(Option<u32>);

    impl Guard {
        pub fn new(pgid: Option<u32>) -> Self {
            Self(pgid)
        }
        pub fn disarm(&mut self) {
            self.0 = None;
        }
    }

    impl Drop for Guard {
        /// A dropped future is a cancelled run: this is the only path that stops a child then, and
        /// it has no `.await` to work with — hence the synchronous walk.
        fn drop(&mut self) {
            if let Some(pgid) = self.0 {
                stop_tree(pgid, libc::SIGKILL, &descendants(pgid));
            }
        }
    }
}

#[cfg(not(unix))]
mod pgroup {
    use std::time::Duration;

    pub async fn terminate(child: &mut tokio::process::Child, _: u32, _: Duration) {
        let _ = child.kill().await;
    }

    pub(crate) fn kill_group(_pgid: u32) {}

    pub struct Guard;

    impl Guard {
        pub fn new(_: Option<u32>) -> Self {
            Self
        }
        pub fn disarm(&mut self) {}
    }
}

/// SIGKILL a process group started with `process_group(0)` (`#2378`).
pub(crate) fn kill_process_group(pgid: u32) {
    pgroup::kill_group(pgid);
}

/// Read at most `cap` bytes, then drop the pipe so a flooding child gets SIGPIPE
/// instead of growing our memory.
///
/// The text lands in a buffer the caller also holds, not in the future's return value: `#368` — a
/// reader only ends at pipe EOF, and a background process the command started inherits the write
/// end, so the drain can outlive the call by hours. Publishing as it goes lets `finish` take what
/// has been read and let the reader go, instead of waiting for an EOF that is not coming.
pub(crate) struct Drain {
    buf: Arc<std::sync::Mutex<Vec<u8>>>,
    cap: usize,
    /// Set when the pipe was abandoned with more behind it, so the text says it is short.
    cut: Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drain {
    pub(crate) fn start<R: AsyncRead + Unpin + Send + 'static>(
        pipe: Option<R>,
        cap: usize,
    ) -> Self {
        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task = {
            let buf = buf.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                drain_into(pipe, cap, buf, cut).await;
            })
        };
        Self {
            buf,
            cap,
            cut,
            task,
        }
    }

    /// What has been read so far, and whether that is all of it.
    pub(crate) fn take(&self) -> (String, bool) {
        let buf = self
            .buf
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let short = self.cut.load(std::sync::atomic::Ordering::SeqCst) || buf.len() > self.cap;
        let text = String::from_utf8_lossy(&buf[..buf.len().min(self.cap)]).into_owned();
        (text, short)
    }
}

impl Drop for Drain {
    /// A dropped caller is a cancelled run: the reader has nobody to publish to, and holding the
    /// pipe open would be the one thing `#368` is about.
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// [`Drain`] for a caller that wants the finished text and nothing in between — the plugin host,
/// which already bounds the whole run with its own timeout.
pub(crate) async fn read_capped<R: AsyncRead + Unpin + Send + 'static>(
    pipe: Option<R>,
    cap: usize,
) -> (String, bool) {
    let mut drain = Drain::start(pipe, cap);
    let _ = (&mut drain.task).await;
    drain.take()
}

async fn drain_into<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    cap: usize,
    buf: Arc<std::sync::Mutex<Vec<u8>>>,
    cut: Arc<std::sync::atomic::AtomicBool>,
) {
    let Some(mut pipe) = pipe else { return };
    let mut chunk = [0u8; 8192];
    loop {
        let room = (cap + 1).saturating_sub(buf.lock().map(|b| b.len()).unwrap_or(0));
        // Dropping the pipe is the point: a child that floods past the cap gets SIGPIPE rather than
        // an ever-growing buffer in this process.
        if room == 0 {
            cut.store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        let want = room.min(chunk.len());
        match pipe.read(&mut chunk[..want]).await {
            Ok(0) => return,
            Ok(n) => {
                if let Ok(mut buf) = buf.lock() {
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
            Err(_) => return,
        }
    }
}

const SHELL_META: &[char] = &[
    ';', '&', '|', '<', '>', '$', '`', '\n', '(', ')', '\\', '"', '\'', '*', '?',
];

/// Whether a command text carries shell syntax (`#2996`).
///
/// `pub(crate)` for one reader outside this module: [`crate::tools_allowlist::always_entry`], which
/// refuses a durable `Always` for a command that would run through `sh -c`. Two copies of this list
/// is how a grant gets recorded for a command the allowlist rule could never have named.
pub(crate) fn has_shell_syntax(command: &str) -> bool {
    command.contains(SHELL_META)
}

/// Whether a command text looks like it puts work in the background.
///
/// An approximation, and deliberately a cheap one: its only job is to decide whether to print
/// one sentence about containment. A false positive is a harmless note; a false negative is
/// silence about a server that is no longer running.
fn looks_backgrounded(command: &str) -> bool {
    if ["nohup", "setsid", "disown"]
        .iter()
        .any(|word| command.contains(word))
    {
        return true;
    }
    let bytes = command.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if c != b'&' {
            continue;
        }
        let next = bytes.get(i + 1).copied().unwrap_or(b' ');
        let prev = if i == 0 { b' ' } else { bytes[i - 1] };
        // `&&` joins, `&>` and `>&` are redirections; neither backgrounds anything.
        if next == b'&' || prev == b'&' || next == b'>' || prev == b'>' {
            continue;
        }
        return true;
    }
    false
}

impl Shell {
    fn build_command(
        &self,
        command: &str,
        dir: &Path,
    ) -> Result<tokio::process::Command, ToolError> {
        let (program, args) = self.program_argv(command)?;
        let plan = self.sandbox.plan(&program, &args, dir)?;
        let mut c = tokio::process::Command::new(plan.program);
        c.args(plan.args);
        // `#842`: the command is not the agent. It gets a cleared environment and the named few,
        // so `env` in an approved command cannot print the provider key.
        crate::childenv::scrub(&mut c);
        if let Some(dir) = &self.scripts_dir {
            c.env(crate::tools_script::ENV_SCRIPTS_DIR, dir);
            // With an allowlist, a script named after an allowed program would run in its
            // place, so the directory is offered by variable only.
            if self.allowlist.is_empty() {
                if let Some(path) = crate::tools_script::path_with(dir) {
                    c.env("PATH", path);
                }
            }
        }
        Ok(c)
    }

    /// The intended command as (program, arguments), before anything is wrapped around it.
    fn program_argv(&self, command: &str) -> Result<(OsString, Vec<OsString>), ToolError> {
        if self.allowlist.is_empty() {
            return Ok((OsString::from("sh"), vec!["-c".into(), command.into()]));
        }
        if command.contains(SHELL_META) {
            return Err(ToolError::Failed(
                "shell syntax is not allowed when shell_allowlist is set".into(),
            ));
        }
        let mut parts = command.split_whitespace();
        let prog = parts
            .next()
            .ok_or_else(|| ToolError::InvalidArgs("empty command".into()))?;
        if !self.allowlist.iter().any(|a| a == prog) {
            return Err(ToolError::Failed(format!(
                "`{prog}` is not in shell_allowlist"
            )));
        }
        Ok((
            OsString::from(prog),
            parts.map(OsString::from).collect::<Vec<_>>(),
        ))
    }

    /// The directory a command runs in: the workspace root by default, or the requested `cwd`
    /// when it resolves — symlinks followed — inside the workspace, inside the scripts
    /// directory or inside the directory of a skill that loads. Anything else is refused with
    /// what it resolved to.
    ///
    /// This is what lets a skill's own `bash scripts/backup.sh` work as written. It is not a
    /// sandbox: a command can still `cd` wherever the shell lets it, which is what the `ask`
    /// policy and `shell_allowlist` are for. What it keeps honest is the argument itself.
    fn working_dir(&self, requested: Option<&str>) -> Result<PathBuf, ToolError> {
        let Some(requested) = requested else {
            return Ok(self.root.clone());
        };
        let refuse = |why: String| ToolError::Failed(format!("cwd `{requested}` refused: {why}"));
        if requested.trim().is_empty() {
            return Err(refuse("it is empty".into()));
        }
        let resolved = std::fs::canonicalize(self.root.join(requested))
            .map_err(|e| refuse(format!("it cannot be resolved ({e})")))?;
        if !resolved.is_dir() {
            return Err(refuse(format!("{} is not a directory", resolved.display())));
        }
        if resolved.starts_with(&self.root) {
            return Ok(resolved);
        }
        let inside_scripts = self
            .scripts_dir
            .as_ref()
            .and_then(|dir| std::fs::canonicalize(dir).ok())
            .is_some_and(|dir| resolved.starts_with(dir));
        if inside_scripts {
            return Ok(resolved);
        }
        let report = crate::skills::discover(&self.skill_roots);
        let inside_a_skill = report.active().any(|(found, _)| {
            std::fs::canonicalize(&found.dir).is_ok_and(|dir| resolved.starts_with(dir))
        });
        if inside_a_skill {
            return Ok(resolved);
        }
        let scripts = self.scripts_dir.as_ref().map_or(String::new(), |dir| {
            format!(", outside the scripts directory ({})", dir.display())
        });
        Err(refuse(format!(
            "it resolves to {}, which is outside the workspace ({}){scripts} and outside every skill's directory",
            resolved.display(),
            self.root.display()
        )))
    }

    /// A run under isolation cannot leave a daemon behind, which is the point — but it also
    /// means a deliberate `nohup server &` is stopped when the call returns. Saying so beats
    /// letting someone discover it, and a missing bubblewrap or cgroup v2 hierarchy gets one
    /// sentence naming the missing mechanism.
    fn afterwards(&self, command: &str, out: String, cgroup_unavailable: Option<&str>) -> String {
        let out = match self
            .sandbox
            .afterwards_note(looks_backgrounded(command), cgroup_unavailable)
        {
            Some(note) => format!("{out}\n\n{note}"),
            None => out,
        };
        self.note_missing_program(out)
    }

    /// `#1109`: a command the shell could not find says which `PATH` was searched.
    ///
    /// `sh: 1: node: not found` reads as "this box has no node" — an agent generalised from an
    /// empty `which` to exactly that, out loud, while `node` sat in `~/.local/bin` — so the answer
    /// now names the scope instead of leaving the generalisation to the reader. 127 is the shell's
    /// own word for "no such command".
    fn note_missing_program(&self, out: String) -> String {
        if !out.starts_with("exit code: 127") {
            return out;
        }
        let path = match (&self.scripts_dir, self.allowlist.is_empty()) {
            (Some(dir), true) => crate::tools_script::path_with(dir),
            _ => crate::loginpath::path_floor(),
        };
        match path {
            Some(path) => format!(
                "{out}\n[exit 127: the command is not on the PATH this call searched: {}]",
                path.to_string_lossy()
            ),
            None => out,
        }
    }
}

#[async_trait]
impl Tool for Shell {
    fn name(&self) -> &str {
        "shell"
    }

    /// `#1271`: the paths the command names, and the `cwd` it runs in.
    fn facts(&self, args: &Value) -> Vec<String> {
        let mut out = match args.get("command").and_then(Value::as_str) {
            Some(command) => path_facts_from_text(&self.root, command),
            None => Vec::new(),
        };
        if let Some(fact) = path_facts(&self.root, args.get("cwd")).pop() {
            if !out.contains(&fact) {
                out.push(fact);
            }
        }
        out
    }
    /// Only work that cannot be undone asks a person anything. `ls`, `cargo test`, a commit, a
    /// file written inside the workspace: those are the job, and a prompt for each of them trains
    /// the answer `y` that a `rm -rf` then arrives on top of. See [`crate::risk`] for the list.
    fn needs_approval(&self, args: &Value) -> bool {
        if self.ask == crate::config::ShellAsk::Always {
            return true;
        }
        match args["command"].as_str() {
            Some(command) => crate::risk::danger(command).is_some(),
            // A malformed call is the model's mistake, not a person's decision.
            None => false,
        }
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "cwd": {
                    "type": "string",
                    "description": "Directory to run in: relative to the workspace, or absolute. It must resolve inside the workspace, the scripts directory or a skill's directory."
                },
                "timeout": {
                    "type": "number",
                    "description": "Seconds this call may run before it is stopped (whole seconds, capped by `[tools] shell_timeout_secs`)."
                },
                "background": {
                    "type": "boolean",
                    "description": "Start the command as a tracked background job and return its id immediately; use the `process` tool to poll, wait on or kill it."
                }
            },
            "required": ["command"]
        })
    }
    fn describe_call(&self, args: &Value) -> String {
        let command = args["command"].as_str().unwrap_or("?");
        let mut text = match args["cwd"].as_str() {
            Some(cwd) => format!("run `{command}` in {cwd}"),
            None => format!("run `{command}`"),
        };
        if args.get("background").and_then(Value::as_bool) == Some(true) {
            text.push_str(" in the background");
        }
        text
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        self.run(args, None, None, "").await
    }

    async fn call_scoped(
        &self,
        args: Value,
        scope: &crate::tools::CallScope<'_>,
    ) -> Result<String, ToolError> {
        self.run(
            args,
            scope.run.steer.as_ref(),
            Some(scope.approver),
            &scope.run.session,
        )
        .await
    }
}

impl Shell {
    async fn run(
        &self,
        args: Value,
        steer: Option<&crate::steer::Steer>,
        approver: Option<&dyn Approver>,
        session: &str,
    ) -> Result<String, ToolError> {
        let command = str_arg(&args, "command")?;
        let cwd = match args.get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return Err(ToolError::InvalidArgs("`cwd` must be a string".into())),
        };
        let background = match args.get("background") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(ToolError::InvalidArgs(
                    "`background` must be a boolean".into(),
                ))
            }
        };
        let timeout = call_timeout(&args, self.timeout)?;
        let dir = self.working_dir(cwd)?;
        if background {
            let Some(table) = &self.processes else {
                return Err(ToolError::Failed(
                    "background processes are not available in this registry".into(),
                ));
            };
            let mut cmd = self.build_command(command, &dir)?;
            cmd.current_dir(&dir);
            // `#2384`: a background job gets the same per-call cgroup a foreground call does.
            // Without it, `memory.max`/`pids.max` never bound the job and `cgroup.kill` cannot
            // reach a `setsid` + double-forked descendant that `process` `kill` misses.
            let (cgroup, cgroup_unavailable) = match self.sandbox.enter_cgroup() {
                crate::sandbox::CgroupAttachment::Disabled => (None, None),
                crate::sandbox::CgroupAttachment::Active(cg) => (Some(cg), None),
                crate::sandbox::CgroupAttachment::Unavailable(why) => (None, Some(why)),
            };
            let id = table.spawn(cmd, command.to_string(), self.max_bytes, cgroup)?;
            let out = format!(
                "started background process {id}: `{command}`\n\
                 Use the `process` tool to check, wait on or stop it: \
                 {{\"action\": \"status\"|\"wait\"|\"kill\", \"id\": \"{id}\"}}"
            );
            // No `looks_backgrounded`: this job is tracked and keeps running, so the sentence
            // about a backgrounded command being stopped on return would be a lie.
            let out = match self
                .sandbox
                .afterwards_note(false, cgroup_unavailable.as_deref())
            {
                Some(note) => format!("{out}\n\n{note}"),
                None => out,
            };
            return Ok(out);
        }
        // `#2407` (audit): the secret flow is for `sudo` only. A non-sudo program that merely
        // prints the words would get a second run with the password on stdin, and anything that
        // echoes stdin would then put it in the result. A piped sudo (whose stdin is the pipe) is
        // left alone too — `rewrite_sudo` does not touch it, so `uses_sudo` is false.
        //
        // `#2456`: a *cached* secret is no longer fed to stdin up front. By the second call
        // `sudo` usually holds a warm credential timestamp and consumes nothing, so the plaintext
        // password sat on stdin for the next command in the same shell string to print
        // (`sudo true && cat`). The command runs as written; the secret is produced only when
        // `sudo` says it wants one, and only for that rewritten call.
        let session_key = session.to_string();
        let cache_key = (!session_key.is_empty()).then_some(session_key.as_str());
        let uses_sudo = command_uses_sudo(command);
        let mut cmd = self.build_command(command, &dir)?;
        // The outer process needs a directory too: bubblewrap inherits it and then lands in the
        // one it was told to `--chdir` to.
        cmd.current_dir(&dir);
        let (mut out, cgroup_unavailable) = self.exec_foreground(cmd, timeout, steer, None).await?;
        if uses_sudo && wants_password(&out) {
            // `#2456`: the cache is now only reached *after* sudo said it wants a password, so
            // the secret never sits on stdin of a call that consumes nothing. A cached secret
            // that works saves the prompt; one that does not is forgotten rather than replayed.
            let cached = cache_key.and_then(|key| {
                self.secrets
                    .lock()
                    .ok()
                    .and_then(|map| map.get(key).cloned())
            });
            if let Some(secret) = cached {
                let retry = rewrite_sudo(command);
                let mut c = self.build_command(&retry, &dir)?;
                c.current_dir(&dir);
                let (again, _) = self
                    .exec_foreground(c, timeout, steer, Some(secret))
                    .await?;
                if !wants_password(&again) {
                    return Ok(self.afterwards(command, again, cgroup_unavailable.as_deref()));
                }
                out = again;
            }
            // Whatever is cached is not the password this call needs — a stale or wrong secret
            // must not be replayed for the rest of the session (`#2456`).
            if let Some(key) = cache_key {
                if let Ok(mut map) = self.secrets.lock() {
                    map.remove(key);
                }
            }
            if let Some(approver) = approver {
                let asked = crate::question::SecretAsked::new(
                    format!("a command needs a password: `{}`", clip_command(command)),
                    "shell",
                );
                match approver.ask_secret(&asked).await {
                    crate::question::SecretAnswer::Deferred => {
                        return Err(ToolError::Deferred(format!(
                            "a password is needed to run `{}` and nobody has answered the prompt \
                             yet",
                            clip_command(command)
                        )));
                    }
                    crate::question::SecretAnswer::Declined(reason) => {
                        out = format!("{out}\n[{reason}]");
                    }
                    crate::question::SecretAnswer::Answered(secret) => {
                        // `#3125`: the password used to be cached *before* the retry was even built,
                        // and `build_command` refuses the rewritten `sudo` line when
                        // `shell_allowlist` is set (the rewrite emits `-p ''`, and a quote is shell
                        // syntax the allow-list will not take) — so the person was asked, typed a
                        // password, the call failed on a syntax error, and the unverified password
                        // sat in `secrets` for the rest of the session.
                        //
                        // With an allow-list there is no shell to hand a secret to in the first
                        // place: the command is run as argv, `sudo` prompts on its own stdin, and a
                        // rewrite would only be syntax the allow-list refuses. So the retry is the
                        // command as written.
                        let retry = if self.allowlist.is_empty() {
                            rewrite_sudo(command)
                        } else {
                            command.to_string()
                        };
                        let mut c = self.build_command(&retry, &dir)?;
                        c.current_dir(&dir);
                        let (again, _) = self
                            .exec_foreground(c, timeout, steer, Some(secret.clone()))
                            .await?;
                        // A wrong cached password must not be replayed for the rest of the
                        // session: forget it so the next call asks again.
                        if wants_password(&again) {
                            if let Some(key) = cache_key {
                                if let Ok(mut map) = self.secrets.lock() {
                                    map.remove(key);
                                }
                            }
                        } else if let Some(key) = cache_key {
                            if let Ok(mut map) = self.secrets.lock() {
                                map.insert(key.to_string(), secret);
                            }
                        }
                        out = again;
                    }
                }
            }
        }
        Ok(self.afterwards(command, out, cgroup_unavailable.as_deref()))
    }

    /// `#2407`: one bounded foreground run, optionally with a secret on the child's stdin.
    async fn exec_foreground(
        &self,
        cmd: tokio::process::Command,
        timeout: Duration,
        steer: Option<&crate::steer::Steer>,
        stdin: Option<String>,
    ) -> Result<(String, Option<String>), ToolError> {
        let (cgroup, cgroup_unavailable) = match self.sandbox.enter_cgroup() {
            crate::sandbox::CgroupAttachment::Disabled => (None, None),
            crate::sandbox::CgroupAttachment::Active(cg) => (Some(cg), None),
            crate::sandbox::CgroupAttachment::Unavailable(why) => (None, Some(why)),
        };
        // `#3257`: capture past `self.max_bytes` so normal commands finish without `SIGPIPE`
        // (`exit code: 141`) and `runtime.rs::truncate_spilling` writes the complete output to disk
        // while trimming the model-facing inline slice to `tools.max_output_bytes`.
        let capture_bytes = self.max_bytes.max(MAX_CAPTURE_BYTES);
        let out = match steer {
            // No front steers this run: the ordinary bounded call.
            None => {
                run_to_completion_with_stdin(
                    cmd,
                    timeout,
                    capture_bytes,
                    self.kill_grace,
                    cgroup,
                    stdin,
                )
                .await?
            }
            Some(steer) => {
                let started = std::time::Instant::now();
                let mut running = spawn_with_stdin(cmd, capture_bytes, cgroup, stdin)?;
                let waited = tokio::time::timeout(timeout, async {
                    tokio::select! {
                        biased;
                        done = running.wait() => Some(done),
                        _ = steer.wait_for_message() => None,
                    }
                })
                .await;
                match waited {
                    Err(_) => return Err(running.timed_out(timeout, self.kill_grace).await),
                    Ok(None) => {
                        return Err(running
                            .interrupted(started.elapsed(), self.kill_grace)
                            .await)
                    }
                    Ok(Some(status)) => {
                        let status = status?;
                        running.finish(status).await
                    }
                }
            }
        };
        Ok((out, cgroup_unavailable))
    }
}

/// `#2407`: a short, single-line rendering of a command for a password prompt.
fn clip_command(command: &str) -> String {
    let flat = command.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(120) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

/// `#2407`: the exit status a `shell` result starts with (`exit code: N`).
fn exit_code_of(out: &str) -> Option<i32> {
    out.lines()
        .next()?
        .trim()
        .strip_prefix("exit code:")?
        .trim()
        .parse()
        .ok()
}

/// `#2407`: output that means the program wanted a password on a terminal it did not have. Only a
/// **failed** command's **stderr** is read: `grep -r "password is required" .` exits 0, and a
/// result's stdout is the program's own words.
fn wants_password(out: &str) -> bool {
    if exit_code_of(out).is_some_and(|code| code == 0) {
        return false;
    }
    let hay = out
        .split_once("\nstderr:\n")
        .map(|(_, err)| err)
        .unwrap_or(out);
    let lower = hay.to_ascii_lowercase();
    [
        "a password is required",
        "a terminal is required",
        "no tty present",
        "password is required",
        "requires a password",
        "incorrect password",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// `#2407`: whether the command line has a `sudo` that [`rewrite_sudo`] can safely turn into a
/// stdin-reading one at a command position (not inside quotes, not downstream of a pipe).
///
/// `#2621`: and only a *leading* one — see [`rewrite_sudo`]'s note on why a `sudo` after another
/// command is neither rewritten nor given a password.
fn command_uses_sudo(command: &str) -> bool {
    rewrite_sudo(command) != command
}

/// `#2764`: whether the command is a single simple invocation, so that nothing but the leading
/// `sudo` can read the child's stdin. A separator, a pipe, a subshell, a backtick, a newline or a
/// redirection all mean the password handed to `sh -c`'s stdin could be read by something else:
/// `sudo id $(cat >&2)` runs the substitution *before* `sudo`, `sudo id < /dev/null; cat` leaves
/// the password unread for `cat`, and a `sudo` that exits without reading (a version query, a
/// parse error) hands the rest of the line an open stdin. Quoted text is content, not syntax, and
/// is skipped here exactly as it is in [`rewrite_sudo`].
///
/// `#3113`: "quoted text is content" holds only for **single** quotes. Inside a double-quoted run
/// the shell still expands `$(…)` and `` `…` `` — `sudo id "$(cat >&2)"` runs the substitution
/// before `sudo`, exactly as the unquoted form the doc above rejects does, and the plaintext
/// password landed in the tool output and the transcript. So a double-quoted run is walked, not
/// skipped: an expansion inside it is a refusal, and a backslash escapes the byte after it the way
/// the shell reads one.
fn sudo_can_take_stdin_alone(command: &str) -> bool {
    let mut chars = command.chars();
    // Single quotes are the only inert run: nothing inside one is syntax.
    let mut squote = false;
    // Double quotes are walked for what still expands inside them.
    let mut dquote = false;
    while let Some(c) = chars.next() {
        if squote {
            if c == '\'' {
                squote = false;
            }
            continue;
        }
        if c == '\\' {
            // One escaped byte is content — and a backslash that escapes a closing quote keeps the
            // run open, which is why the escape is read before the quote.
            if chars.next().is_none() {
                // A trailing backslash cannot be the rest of a password's stdin.
                return false;
            }
            continue;
        }
        if dquote {
            match c {
                '"' => dquote = false,
                // What still expands inside double quotes is what can run before `sudo`.
                '$' | '`' => return false,
                _ => {}
            }
            continue;
        }
        match c {
            '\'' => squote = true,
            '"' => dquote = true,
            ';' | '&' | '|' | '(' | ')' | '`' | '\n' | '<' | '>' => return false,
            // A control character is not a shell byte this walk can reason about.
            c if c.is_control() => return false,
            _ => {}
        }
    }
    // An unclosed quote is syntax this walk has not finished reading.
    !squote && !dquote
}

/// `#2407`: rewrite a `sudo` at a command position to `sudo -S -p ''` so it reads the password
/// from stdin, and drop `-n`/`--non-interactive` right after it so it will. Quoted text is copied
/// untouched, a `\n` starts a new command, and a `sudo` downstream of a pipe (whose stdin is the
/// pipe) is left alone — feeding the password there would replace the piped data.
///
/// `#2621`: only a **leading** `sudo` is rewritten. The secret is handed to the whole `sh -c`
/// process's stdin, so a `sudo` after another command was a leak: `cat && sudo id` ran `cat`
/// first, and on the retry `cat` read the plaintext password off stdin and printed it into the
/// tool output and the transcript, while `sudo` still saw EOF.
///
/// `#2764`: leading is necessary and not enough — the command must also be **one simple
/// invocation** ([`sudo_can_take_stdin_alone`]). A substitution or a redirection further along the
/// line is evaluated by the shell before, or beside, the `sudo` that asked for the password, so
/// the secret was on the stdin of something other than the `sudo`. A compound command keeps the
/// `sudo` the person typed and never gets the secret flow.
fn rewrite_sudo(command: &str) -> String {
    // `#2764`: only a command that is one simple invocation gets the secret flow at all. The
    // rewrite is decided at the leading word, so a `$(` or a `<` further along the line used to
    // arrive too late: the password was already on the stdin of a shell that would let the
    // substitution — or whatever ran after a `sudo` that never read it — print it.
    if !sudo_can_take_stdin_alone(command) {
        return command.to_string();
    }
    let mut out = String::new();
    let mut chars = command.chars().peekable();
    let mut at_start = true;
    // `#2621`: whether anything has been emitted yet — a `sudo` only becomes `sudo -S` when it is
    // the first word of the whole string, not merely at a command position after a separator.
    let mut leading = true;
    let mut after_pipe = false;
    let mut after_sudo_opts = false;
    let mut skip_value = false;
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        if c == '\n' {
            out.push(c);
            at_start = true;
            after_pipe = false;
            after_sudo_opts = false;
            // `#2621`: a newline is a separator; the command after it is not the leading one.
            leading = false;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            out.push(c);
            continue;
        }
        if c.is_whitespace() {
            out.push(c);
            continue;
        }
        if c == '|' {
            // `||` is a separator, not a pipe.
            if chars.peek() == Some(&'|') {
                out.push('|');
                out.push(chars.next().unwrap_or('|'));
                at_start = true;
                after_pipe = false;
                after_sudo_opts = false;
                // `#2621`: content before this means a `sudo` after it is not leading.
                leading = false;
            } else {
                out.push(c);
                at_start = true;
                after_pipe = true;
                after_sudo_opts = false;
                leading = false;
            }
            continue;
        }
        if ";&()".contains(c) {
            out.push(c);
            at_start = true;
            after_pipe = false;
            after_sudo_opts = false;
            // `#2621`: the same — `cat && sudo id` is a compound command, not a leading `sudo`.
            leading = false;
            continue;
        }
        let mut word = String::new();
        word.push(c);
        while let Some(&next) = chars.peek() {
            if next.is_whitespace() || ";|&()'".contains(next) || next == '"' {
                break;
            }
            word.push(next);
            chars.next();
        }
        if skip_value {
            // The value of a sudo option such as `-u root`: keep it, and keep reading options.
            out.push_str(&word);
            skip_value = false;
            continue;
        }
        if after_sudo_opts && word.starts_with('-') {
            // Sudo's own options: drop the ones that refuse stdin, transform a short cluster
            // containing `n`, and keep scanning until the first non-option word.
            if word == "-n" || word == "--non-interactive" {
                // Drop the whitespace that preceded the removed option too, so the command
                // keeps a single space between words.
                while out.ends_with(' ') || out.ends_with('\t') {
                    out.pop();
                }
                continue;
            }
            if word.starts_with("--") {
                out.push_str(&word);
                if matches!(word.as_str(), "--user" | "--group" | "--prompt" | "--host") {
                    skip_value = true;
                }
                continue;
            }
            let trimmed: String = word.chars().filter(|ch| *ch != 'n').collect();
            if trimmed.len() > 1 {
                out.push_str(&trimmed);
            } else {
                while out.ends_with(' ') || out.ends_with('\t') {
                    out.pop();
                }
            }
            if matches!(
                trimmed.as_str(),
                "-u" | "-g" | "-p" | "-C" | "-h" | "-U" | "-r" | "-t"
            ) {
                skip_value = true;
            }
            continue;
        }
        if after_sudo_opts {
            after_sudo_opts = false;
        }
        if at_start && word == "sudo" && !after_pipe && leading {
            out.push_str("sudo -S -p ''");
            at_start = false;
            after_sudo_opts = true;
            continue;
        }
        if at_start && matches!(word.as_str(), "then" | "do" | "else" | "if" | "while" | "!") {
            out.push_str(&word);
            // `#2621`: a shell keyword before it means the `sudo` is not leading.
            leading = false;
            continue;
        }
        if at_start && word.contains('=') && !word.starts_with('-') {
            // An environment assignment before the command keeps the command position.
            out.push_str(&word);
            // `#2621`: `FOO=1 sudo id` is a leading `sudo` for the purpose of stdin — the
            // assignment emits nothing on stdin — so `leading` is deliberately left alone here.
            continue;
        }
        at_start = false;
        // `#2621`: any other word has been emitted, so nothing after it is leading.
        leading = false;
        out.push_str(&word);
    }
    out
}

/// Start `cmd` with no stdin and piped output, in its own process group, and wait for it.
///
/// This is what `shell` and `script` have in common, so they keep the same guarantees by
/// being the same code: the run is bounded by `timeout`, a timeout stops the whole process
/// group (a background child cannot keep the run alive) and is reported as a timeout, output
/// is read up to `max_bytes` per stream and a flooding child is cut off, dropping the
/// future kills the group, and a child that exits is not waited on beyond a short grace even
/// when what it started still holds the output pipe (`DRAIN_GRACE`, `#368`).
/// Start a child built on demand, trying again when the kernel refuses the file for a moment.
///
/// `ETXTBSY` ("Text file busy") does not mean the file is wrong: it means someone still holds it
/// open for writing. In a program that writes a script and then runs it, the holder is usually a
/// child forked by another thread — the descriptor is inherited until that child execs. The
/// window is microseconds, so a fresh attempt is the right answer, not an error the person has to
/// interpret and work around.
pub(crate) async fn start_retrying<F>(
    mut build: F,
    max_bytes: usize,
    sandbox: &crate::sandbox::Sandbox,
) -> Result<(Running, Option<String>), ToolError>
where
    F: FnMut() -> tokio::process::Command,
{
    let mut attempt = 0u32;
    loop {
        let (cgroup, cgroup_unavailable) = match sandbox.enter_cgroup() {
            crate::sandbox::CgroupAttachment::Disabled => (None, None),
            crate::sandbox::CgroupAttachment::Active(cg) => (Some(cg), None),
            crate::sandbox::CgroupAttachment::Unavailable(why) => (None, Some(why)),
        };
        match start(build(), max_bytes, cgroup) {
            Ok(running) => return Ok((running, cgroup_unavailable)),
            Err(e) if attempt < 4 && is_text_busy(&e) => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(1 << attempt)).await;
            }
            Err(e) => return Err(ToolError::Failed(crate::tools_script::start_error(&e))),
        }
    }
}

#[cfg(unix)]
fn is_text_busy(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ETXTBSY)
}

#[cfg(not(unix))]
fn is_text_busy(_: &std::io::Error) -> bool {
    false
}

/// [`run_to_completion`] for a child that has to be built again if starting it is refused.
pub(crate) async fn run_built<F>(
    mut build: F,
    timeout: Duration,
    max_bytes: usize,
    kill_grace: Duration,
    sandbox: &crate::sandbox::Sandbox,
) -> Result<String, ToolError>
where
    F: FnMut() -> tokio::process::Command,
{
    let (mut running, cgroup_unavailable) = start_retrying(&mut build, max_bytes, sandbox).await?;
    let status = match tokio::time::timeout(timeout, running.wait()).await {
        Ok(done) => done?,
        Err(_) => return Err(running.timed_out(timeout, kill_grace).await),
    };
    let out = running.finish(status).await;
    Ok(
        match sandbox.afterwards_note(false, cgroup_unavailable.as_deref()) {
            Some(note) => format!("{out}\n\n{note}"),
            None => out,
        },
    )
}

#[allow(dead_code)]
pub(crate) async fn run_to_completion(
    cmd: tokio::process::Command,
    timeout: Duration,
    max_bytes: usize,
    kill_grace: Duration,
    cgroup: Option<crate::cgroup::CallCgroup>,
) -> Result<String, ToolError> {
    run_to_completion_with_stdin(cmd, timeout, max_bytes, kill_grace, cgroup, None).await
}

/// [`run_to_completion`] for a child that is handed a secret on stdin (`#2407`). The data is
/// written by a task and the pipe closed, so the child reads one line and sees EOF.
pub(crate) async fn run_to_completion_with_stdin(
    cmd: tokio::process::Command,
    timeout: Duration,
    max_bytes: usize,
    kill_grace: Duration,
    cgroup: Option<crate::cgroup::CallCgroup>,
    stdin: Option<String>,
) -> Result<String, ToolError> {
    let mut running = spawn_with_stdin(cmd, max_bytes, cgroup, stdin)?;
    let status = match tokio::time::timeout(timeout, running.wait()).await {
        Ok(done) => done?,
        Err(_) => return Err(running.timed_out(timeout, kill_grace).await),
    };
    Ok(running.finish(status).await)
}

/// How long a finished child's pipes get to reach EOF before the drain is abandoned. A real drain
/// has nothing left to read once the child is reaped; only an inherited write end keeps it open.
pub(crate) const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// A child that has been started, with its output being drained.
///
/// Split out of [`run_to_completion`] so that the one place which decides what a child process
/// gets — no stdin, piped output, its own process group, per-call cgroup when available, killed
/// when the future is dropped — is also the one place the bridge in [`crate::tools_bridge`] starts
/// from. It waits differently (it also answers the child's tool calls), but it must not spawn
/// differently.
pub(crate) struct Running {
    /// Declared before `child` on purpose: fields drop in declaration order. When a cgroup is
    /// present, `CallCgroup::drop` kills every process in it with `cgroup.kill` (including any
    /// double-forked daemon reparented to init) before `child`'s `kill_on_drop` runs. Without a
    /// cgroup, `guard` walks `/proc` while the child is still alive so `setsid` grandchildren are
    /// still reachable by parent link.
    cgroup: Option<crate::cgroup::CallCgroup>,
    guard: pgroup::Guard,
    pgid: Option<u32>,
    pub(crate) child: tokio::process::Child,
    out: Drain,
    err: Drain,
}

#[allow(dead_code)]
pub(crate) fn spawn(
    cmd: tokio::process::Command,
    max_bytes: usize,
    cgroup: Option<crate::cgroup::CallCgroup>,
) -> Result<Running, ToolError> {
    spawn_with_stdin(cmd, max_bytes, cgroup, None)
}

/// [`spawn`] with optional stdin data (`#2407`).
pub(crate) fn spawn_with_stdin(
    cmd: tokio::process::Command,
    max_bytes: usize,
    cgroup: Option<crate::cgroup::CallCgroup>,
    stdin: Option<String>,
) -> Result<Running, ToolError> {
    start_with_stdin(cmd, max_bytes, cgroup, stdin)
        .map_err(|e| ToolError::Failed(crate::tools_script::start_error(&e)))
}

/// [`spawn`] with the `io::Error` kept: "Text file busy" is a refusal that passes in a moment,
/// and a caller can only tell it apart from a real failure while the errno is still there.
pub(crate) fn start(
    cmd: tokio::process::Command,
    max_bytes: usize,
    cgroup: Option<crate::cgroup::CallCgroup>,
) -> std::io::Result<Running> {
    start_with_stdin(cmd, max_bytes, cgroup, None)
}

/// [`start`] with optional stdin data (`#2407`): a password written to the child's stdin and
/// then the pipe closed. The data never appears in argv, the command string or the result.
pub(crate) fn start_with_stdin(
    mut cmd: tokio::process::Command,
    max_bytes: usize,
    mut cgroup: Option<crate::cgroup::CallCgroup>,
    stdin: Option<String>,
) -> std::io::Result<Running> {
    cmd.stdin(if stdin.is_some() {
        std::process::Stdio::piped()
    } else {
        std::process::Stdio::null()
    })
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(cg) = &cgroup {
        cg.attach(&mut cmd);
    }
    let mut child = cmd.spawn()?;
    if let Some(data) = stdin {
        if let Some(mut pipe) = child.stdin.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = pipe.write_all(data.as_bytes()).await;
                let _ = pipe.write_all(b"\n").await;
                let _ = pipe.shutdown().await;
            });
        }
    }
    if let Some(cg) = &mut cgroup {
        cg.after_spawn();
    }
    let pgid = child.id();
    // When a cgroup bounds this call, `CallCgroup::drop` uses `cgroup.kill` instead of walking
    // `/proc`, so the pgroup guard stays disarmed.
    let guard = if cgroup.is_some() {
        pgroup::Guard::new(None)
    } else {
        pgroup::Guard::new(pgid)
    };
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    // Readers are their own tasks so that a child filling one pipe cannot block on the other,
    // and so that a caller which waits some other way still drains both.
    let out = Drain::start(stdout, max_bytes);
    let err = Drain::start(stderr, max_bytes);
    Ok(Running {
        cgroup,
        guard,
        pgid,
        child,
        out,
        err,
    })
}

impl Running {
    pub(crate) async fn wait(&mut self) -> Result<std::process::ExitStatus, ToolError> {
        match self.child.wait().await {
            Ok(status) => {
                // Reaped: the pid — and so the group id — can be reused from here on.
                self.guard.disarm();
                Ok(status)
            }
            Err(e) => Err(ToolError::Failed(format!("failed to wait: {e}"))),
        }
    }

    /// The timeout message, after stopping everything the call started. With a cgroup,
    /// `cgroup.kill` stops every process in it — including any double-forked daemon reparented to
    /// init — without walking `/proc`. Without one, `pgroup::terminate` honours `kill_grace`.
    pub(crate) async fn timed_out(&mut self, timeout: Duration, kill_grace: Duration) -> ToolError {
        let (out, out_cut, err, err_cut) = self.collect_after_stop(kill_grace).await;
        // What it managed to say before the axe (#866): a long build or test run that hits the
        // timeout has usually printed the file it was on, and dropping that sent the model back to
        // retry blind — the timeout alone is a fact about the clock, not about the work.
        let mut message = format!("timed out after {}s", timeout.as_secs());
        if !out.trim().is_empty() || !err.trim().is_empty() {
            let note = |cut| if cut { "\n[truncated]" } else { "" };
            message.push_str(&format!(
                "\nstdout:\n{out}{}\nstderr:\n{err}{}",
                note(out_cut),
                note(err_cut)
            ));
        }
        ToolError::Failed(message)
    }

    /// The command was stopped because a new message arrived (`#2378`). What it printed before the
    /// interrupt is returned so the model can decide whether to re-run it in the background.
    pub(crate) async fn interrupted(
        &mut self,
        elapsed: Duration,
        kill_grace: Duration,
    ) -> ToolError {
        let (out, out_cut, err, err_cut) = self.collect_after_stop(kill_grace).await;
        let mut message = format!(
            "interrupted by a new message from the user after {}s; the command was stopped. \
             The message joins the conversation next. What it printed so far:",
            elapsed.as_secs()
        );
        let note = |cut| if cut { "\n[truncated]" } else { "" };
        message.push_str(&format!(
            "\nstdout:\n{out}{}\nstderr:\n{err}{}",
            note(out_cut),
            note(err_cut)
        ));
        ToolError::Failed(message)
    }

    /// Stop the child and everything it started, disarm the drop guard, and take the output read so
    /// far. Shared by the timeout and soft-interrupt paths.
    async fn collect_after_stop(&mut self, kill_grace: Duration) -> (String, bool, String, bool) {
        if let Some(mut cg) = self.cgroup.take() {
            cg.kill_now();
            let _ = self.child.wait().await;
            cg.wait_empty_and_remove_async().await;
        } else if let Some(pgid) = self.pgid {
            pgroup::terminate(&mut self.child, pgid, kill_grace).await;
        }
        // The child has been reaped, so the group id is the kernel's to hand out again. The
        // guard must not fire on the way out: on a host with a small `pid_max` that kill reaches
        // whoever was given the id next.
        self.guard.disarm();
        let (out, out_cut) = self.out.take();
        let (err, err_cut) = self.err.take();
        (
            sanitize_terminal_output(&out),
            out_cut,
            sanitize_terminal_output(&err),
            err_cut,
        )
    }

    /// The result text every process tool returns, in one spelling.
    ///
    /// With a cgroup, `memory.events` and `pids.events` are read before `cgroup.kill` tears down
    /// any lingering background process (including a double-forked daemon reparented to init) and
    /// waits until the cgroup is unpopulated — so every leftover PID is gone and any inherited
    /// pipe write-end is closed before the output drain runs.
    ///
    /// Without a cgroup (`#368`): the drain ends at pipe EOF, which is when the *last* holder of
    /// the write end closes it — and a background process the command started inherits that end.
    /// After the child is reaped a real drain has nothing left to read; whatever is still quiet
    /// after `DRAIN_GRACE` is not this call's output, so it is taken as it stands and the reader
    /// is let go.
    pub(crate) async fn finish(mut self, status: std::process::ExitStatus) -> String {
        self.guard.disarm();
        let limit_note = if let Some(mut cg) = self.cgroup.take() {
            let events = cg.read_events();
            cg.kill_and_remove_async().await;
            events.note()
        } else {
            None
        };
        let stalled = tokio::time::timeout(DRAIN_GRACE, async {
            let _ = (&mut self.out.task).await;
            let _ = (&mut self.err.task).await;
        })
        .await
        .is_err();
        if stalled {
            self.out.task.abort();
            self.err.task.abort();
        }
        let (out, out_cut) = self.out.take();
        let (err, err_cut) = self.err.take();
        let out = sanitize_terminal_output(&out);
        let err = sanitize_terminal_output(&err);
        let note = |cut| if cut { "\n[truncated]" } else { "" };
        let held = if stalled {
            "\n[a process the command started still holds its output pipe; this call did not wait \
             for it]"
        } else {
            ""
        };
        let limit = match limit_note {
            Some(line) => format!("\n{line}"),
            None => String::new(),
        };
        format!(
            "exit code: {}\nstdout:\n{out}{}\nstderr:\n{err}{}{held}{limit}",
            status.code().map_or("signal".into(), |c| c.to_string()),
            note(out_cut),
            note(err_cut),
        )
    }
}

/// When converting HTML to text, read up to this many times `max_bytes` of markup so
/// that the text, which is much shorter than the source, can still fill the budget.
const HTML_READ_FACTOR: usize = 8;

pub struct Fetch {
    timeout: Duration,
    max_bytes: usize,
    html: FetchHtml,
    /// Lets tests talk to a loopback mock server; never compiled into release builds.
    #[cfg(test)]
    allow_internal: bool,
}

impl Fetch {
    pub fn new(timeout: Duration, max_bytes: usize) -> Self {
        Self {
            timeout,
            max_bytes,
            html: FetchHtml::Text,
            #[cfg(test)]
            allow_internal: false,
        }
    }

    pub fn with_html(mut self, html: FetchHtml) -> Self {
        self.html = html;
        self
    }

    fn reach(&self) -> crate::http::Reach {
        #[cfg(test)]
        if self.allow_internal {
            return crate::http::Reach::Anywhere;
        }
        crate::http::Reach::Public
    }
}

#[async_trait]
impl Tool for Fetch {
    fn name(&self) -> &str {
        "fetch"
    }
    fn description(&self) -> &str {
        "HTTP GET a public http(s) URL and return the response body as text. HTML pages are \
         converted to approximate plain text unless `raw` is true. \
         Private, loopback and link-local hosts are blocked."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "url":{"type":"string"},
            "raw":{"type":"boolean","description":"return HTML source instead of converted text"}
        },"required":["url"]})
    }
    fn describe_call(&self, args: &Value) -> String {
        format!("GET {}", args["url"].as_str().unwrap_or("?"))
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let raw = str_arg(&args, "url")?;
        let url = reqwest::Url::parse(raw)
            .map_err(|e| ToolError::InvalidArgs(format!("invalid URL: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ToolError::InvalidArgs(
                "only http(s) URLs are allowed".into(),
            ));
        }
        // `#1536`: `argtypes` leaves a value it cannot decode alone so the tool refuses it, and
        // `as_bool()` answered `None` for `"maybe"` — which this read as "absent", ran with the
        // configured default and never told the caller its flag had been ignored. Refused here,
        // before the request: an argument that cannot be understood should not reach the network.
        let want_raw = match args.get("raw") {
            None | Some(Value::Null) => self.html == FetchHtml::Raw,
            Some(value) => crate::argtypes::as_bool(value).ok_or_else(|| {
                ToolError::InvalidArgs(format!("`raw` is `true` or `false`, not {value}"))
            })?,
        };
        // Redirects are not followed: approval covered this URL only, so a redirect
        // target is reported and the model must ask (and be approved) again.
        let mut resp = crate::http::get(&url, self.timeout, self.reach(), &[])
            .await
            .map_err(|e| {
                // `HttpError` keeps `reqwest`'s timeout flag for exactly this (#866): `Display`
                // flattens a timeout, a refused connection, an unknown host and a bad certificate
                // into one sentence, and "it timed out" and "there is nothing there" are different
                // instructions — retry later, or stop asking for this URL.
                ToolError::Failed(if e.timed_out() {
                    format!("no answer within {}s: {e}", self.timeout.as_secs())
                } else {
                    format!("could not be reached: {e}")
                })
            })?;
        let status = resp.status();
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .map(|v| format!("location: {}\n", String::from_utf8_lossy(v.as_bytes())))
            .unwrap_or_default();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        // A declared HTML page gets a larger read budget because its text is far shorter
        // than its markup; anything else (including sniffed HTML) uses the normal cap.
        let declared_html = content_type
            .as_deref()
            .is_some_and(|c| c.to_ascii_lowercase().contains("html"));
        let limit = if declared_html && !want_raw {
            self.max_bytes.saturating_mul(HTML_READ_FACTOR)
        } else {
            self.max_bytes
        };
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            // The body can time out after the head arrived; that is still a timeout, not a refusal.
            ToolError::Failed(if e.is_timeout() {
                format!(
                    "the response stopped after {}s: {e}",
                    self.timeout.as_secs()
                )
            } else {
                format!("the response was cut: {e}")
            })
        })? {
            // `#2011`: copy only what still fits, plus the one byte that proves it did not. A server
            // is free to deliver a chunk far larger than the cap, and `extend_from_slice` then
            // buffered all of it on the heap before the check below could cut it — the same
            // bounded-copy rule `drain_into` uses for a child's output.
            let room = (limit + 1).saturating_sub(body.len());
            body.extend_from_slice(&chunk[..room.min(chunk.len())]);
            if body.len() > limit {
                break;
            }
        }
        let cut = body.len() > limit;
        body.truncate(limit);
        let text = String::from_utf8_lossy(&body).into_owned();
        let (note, text) = if !want_raw
            && crate::html::looks_like_html(content_type.as_deref(), &text)
        {
            (
                "note: HTML converted to approximate plain text (pass \"raw\": true for the source)\n",
                crate::html::to_text(&text),
            )
        } else {
            ("", text)
        };
        let marker = if cut {
            "\n[response body truncated]"
        } else {
            ""
        };
        // `#1648`: the body was bounded by `limit` above and is *not* cut again here. Cutting it in
        // the tool ran before the outcome hook's redaction, so a secret straddling the cap was cut
        // in half before any length-bounded pattern could see it, and the `status` line then put
        // the result back over the cap. The runtime caps what the model reads, after redaction
        // (`#414`).
        Ok(format!("status: {status}\n{location}{note}{text}{marker}"))
    }
}

/// The face a tool wears on every surface (`#1095`).
///
/// One map, in core, because three surfaces draw tool calls — the dashboard, the chat and the
/// terminal — and a reader who learned what `💻` means in one of them should not have to learn a
/// second vocabulary in the next. The fallback is a plain bullet rather than nothing: a tool this
/// build does not know still has to line up with the others.
pub fn icon(name: &str) -> &'static str {
    match name {
        // `💻` (U+1F4BB, East_Asian_Width=Wide), not `🖥` (U+1F5A5): the desktop-computer glyph
        // is *Neutral* and carries a text presentation, so a terminal is free to advance it one
        // cell while the name starts right after it — `🖥shell({…})` sat flush while every other
        // face had a gap (`#1129`). Do not swap it back for a monochrome monitor.
        "shell" | "script" => "💻",
        // The `process` tool manages background `shell` jobs (`#2378`).
        "process" => "🔧",
        "execute_code" => "🐍",
        "read_file" => "📄",
        // `#1190`: the first tool whose answer is a picture. `📷` is U+1F4F7, *Wide* — the same
        // rule as `💻` above; `🖼` (U+1F5BC) is Neutral and would sit flush against the name.
        "view_image" => "📷",
        "write_file" => "📝",
        "patch" => "🩹",
        // `#1620`: what the project's own build says about a run's edits. `🩺` is U+1FA7A, *Wide* —
        // the same rule as `💻` above; a Neutral glyph sits flush against the name it labels.
        "diagnostics" => "🩺",
        "search_files" => "🔍",
        "list_dir" | "glob" => "📁",
        "fetch" | "web_fetch" | "web_search" | "research" => "🌐",
        "delegate" | "child" => "🧵",
        "memory" | "recall" => "🧠",
        // The two tools a configured `[audio]` adds. Both glyphs are *Wide*, which is the rule
        // `#1129` paid for: a Neutral one (`🎙`, U+1F399) may advance a single cell and sits flush
        // against the name it labels.
        "speak" => "🔊",
        "transcribe" => "🎤",
        // `#1850`: a tool whose answer is a picture it made. `🎨` (U+1F3A8) is *Wide*, the same
        // rule as `💻` above, so the name is not flush against the glyph.
        "generate_image" => "🎨",
        "skill" | "skills" | "skill_view" => "📚",
        // `#1729`: the program's own manual and source, answered with a citation. `📖` (U+1F4D6) is
        // *Wide*, the rule `💻` above paid for; a book rather than `📚`, which already means the
        // skills index and is a shelf, not a page.
        "docs" => "📖",
        // `#1725`: the five browser verbs. Every glyph here is *Wide* (the rule `💻` above paid
        // for): a compass for going somewhere, a finger for a click, an alphabet for typing, a
        // scroll for reading what a page renders, and the camera `view_image` already wears for a
        // screenshot — the same face for the same thing, a tool whose answer is a picture.
        "browser_navigate" => "🧭",
        "browser_click" => "👆",
        "browser_type" => "🔤",
        "browser_read" => "📜",
        "browser_screenshot" => "📷",
        "question" => "❓",
        "plan" => "🗺",
        // The name the build actually registers is `cronjob_manage`, not `cron` (`#1124`).
        "cron" | "cronjob" | "cronjob_manage" => "⏰",
        "tool_call" => "🧩",
        // The third of the deferral trio (`#1155`): it read a tool's schema, so a clipboard.
        "tool_describe" => "📋",
        "plugin" | "plugin_publish" | "plugin_install" => "🧩",
        "flares" | "flare" => "🔥",
        "approve" => "✋",
        // A hand-written list goes stale the moment a tool is added, and a tool this map has never
        // heard of is not a failure — it just needs the right family. Prefixes first, then the
        // bullet: the family rules mean a new `skill_*` or `hindsight_*` tool is drawn correctly
        // without anybody remembering to come back here.
        other => family(other),
    }
}

/// The face a tool name's family suggests, for names the exact list in [`icon`] does not carry.
fn family(name: &str) -> &'static str {
    if name.starts_with("skill") {
        "📚"
    } else if name.starts_with("mcp") {
        // A tool an MCP server offers has a name nobody here chose, so it is drawn by family:
        // `mcp__files__read`, `mcp__git__log` — one face for "this came from a server" (`#1124`).
        "🔌"
    } else if name.starts_with("plugin") {
        "🧩"
    } else if name.starts_with("cron") {
        "⏰"
    } else if name.starts_with("hindsight") || name.starts_with("memory") || name.contains("recall")
    {
        "🧠"
    } else if name.starts_with("comfyui") {
        "🎨"
    } else if name.starts_with("browser") || name.starts_with("web") || name.starts_with("fetch") {
        "🌐"
    } else if name.starts_with("ha_") || name.starts_with("home_") {
        "🏠"
    } else if name.starts_with("git") {
        "🌿"
    } else if name.contains("search") {
        "🔍"
    } else if name.starts_with("read") || name.starts_with("list") {
        "📄"
    } else if name.starts_with("write") || name.starts_with("patch") || name.starts_with("edit") {
        "📝"
    } else if name.starts_with("delegate") || name.starts_with("child") {
        "🧵"
    } else {
        UNKNOWN_TOOL_ICON
    }
}

/// The face a tool this map has never heard of gets. A surface that would rather say nothing than
/// draw a placeholder compares against this, so the placeholder stays defined in one place
/// (`#1124`).
pub const UNKNOWN_TOOL_ICON: &str = "▫️";

/// The face a surface draws in front of a tool name, or `""` when [`icon`] has no face for it
/// (`#1124`, `#1155`).
///
/// [`icon`] answers the placeholder because a caller listing names in a column still needs a glyph
/// of some width; every surface that draws a call *beside other calls* draws nothing instead — a
/// tick already says how the call went, and `▫️` in front of an unfamiliar name is noise. The
/// terminal made that choice first and the dashboard serialised the placeholder anyway; the choice
/// lives here now so the two cannot drift apart again.
pub fn face(name: &str) -> &'static str {
    let drawn = icon(name);
    if drawn == UNKNOWN_TOOL_ICON {
        ""
    } else {
        drawn
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ShellIsolate;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "echo"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        async fn call(&self, args: Value) -> Result<String, ToolError> {
            Ok(str_arg(&args, "text")?.to_string())
        }
    }

    /// `#351`: a pattern is matched against a tool's name *and* its source, because an MCP tool
    /// keeps the name its server published and so cannot be deferred by name.
    #[test]
    fn a_pattern_matches_a_source_as_well_as_a_name() {
        let mut registry = ToolRegistry::new(4096);
        registry.register(Arc::new(Echo), Policy::Allow);
        registry.register_with_source(
            Arc::new(Other),
            Policy::Allow,
            ToolSource::Plugin("mcp:homeassistant".into()),
        );
        let unknown = registry.defer(&["plugin:mcp:*".to_string()]);
        assert!(unknown.is_empty(), "a wildcard that matches is not a typo");
        let described = registry.descriptors();
        let deferred: Vec<&str> = described
            .iter()
            .filter(|d| d.deferred)
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(deferred, ["other"], "the MCP tool, not the built-in");
        // Deferring registers the three that reach it, and only then.
        let names: Vec<String> = registry.names();
        assert!(names.iter().any(|n| n == "tool_search"), "{names:?}");

        // A wildcard over a source that has no tools is a filter with an empty set, not a typo.
        let mut bare = ToolRegistry::new(4096);
        bare.register(Arc::new(Echo), Policy::Allow);
        assert!(bare.defer(&["plugin:mcp:*".to_string()]).is_empty());
        assert!(
            !bare.names().iter().any(|n| n == "tool_search"),
            "nothing deferred, nothing registered to reach it"
        );
        // A name pattern that matches nothing is still a typo, wildcard or not, and says so.
        assert_eq!(bare.defer(&["nosuchtool".to_string()]), ["nosuchtool"]);
        assert_eq!(bare.defer(&["note_*".to_string()]), ["note_*"]);
        // A source filter over nothing is not: that is the shipped default on a box with no MCP.
        assert!(bare.defer(&["plugin:nowhere:*".to_string()]).is_empty());
    }

    /// `#171`: a flare's read-only toolset is made by taking tools **out**, so `tool_call` cannot
    /// reach one that a policy merely marked disabled.
    #[test]
    fn without_takes_a_tool_out_of_the_registry_rather_than_hiding_it() {
        let mut registry = ToolRegistry::new(4096);
        registry.register(Arc::new(Echo), Policy::Allow);
        registry.register(Arc::new(Other), Policy::Allow);
        registry.defer(&["other".to_string()]);

        let read_only = registry.without(&["other"]);
        assert_eq!(read_only.names(), vec!["echo".to_string()]);
        // The parent is untouched: this is a copy, not a mutation of what the lead runs with.
        assert!(
            registry.names().iter().any(|n| n == "other"),
            "the lead kept the tool the flare was not given"
        );
        // A name that is not there is not an error — the list is a rule, not a lookup.
        assert_eq!(read_only.without(&["nosuchtool"]).names().len(), 1);
    }

    struct Other;

    #[async_trait]
    impl Tool for Other {
        fn name(&self) -> &str {
            "other"
        }
        fn description(&self) -> &str {
            "the other one"
        }
        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {"text": {"type": "string", "description": "what to say"}},
                "required": ["text"],
                "additionalProperties": false
            })
        }
        async fn call(&self, _: Value) -> Result<String, ToolError> {
            Ok("other".into())
        }
    }

    /// A name JSON Pointers need to escape.
    struct Slashed;

    #[async_trait]
    impl Tool for Slashed {
        fn name(&self) -> &str {
            "a/b~c"
        }
        fn description(&self) -> &str {
            "escaped"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }
        async fn call(&self, _: Value) -> Result<String, ToolError> {
            Ok(String::new())
        }
    }

    struct CountingApprover(AtomicUsize, bool);

    #[async_trait]
    impl Approver for CountingApprover {
        async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
            self.0.fetch_add(1, Ordering::SeqCst);
            if self.1 {
                crate::approvals::Decision::Allow
            } else {
                crate::approvals::Decision::Deny("no".to_string())
            }
        }
    }

    fn registry(policy: Policy) -> ToolRegistry {
        let mut r = ToolRegistry::new(64);
        r.register(Arc::new(Echo), policy);
        r
    }

    /// A tool that answers to a name `[tools] compose` grants, and records whether the person
    /// themselves answered its card (`#1639`).
    struct Named {
        name: &'static str,
        person: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "named"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        async fn call(&self, _: Value) -> Result<String, ToolError> {
            Ok("ok".to_string())
        }
        async fn call_scoped(&self, _: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
            self.person.store(scope.authority.person, Ordering::SeqCst);
            Ok("ok".to_string())
        }
    }

    /// `#1639`: the execution's card is the only one. A tool the grant names is not put in front of
    /// the person a second time — that per-call prompt is exactly what the licence removes — while
    /// the same call without a licence still asks, which is the model's own path and unchanged.
    #[tokio::test]
    async fn a_call_covered_by_the_executions_licence_is_not_asked_about_again() {
        let compose = crate::tools_compose::Compose::default_safe();
        let licence = crate::tools_compose::Licence { compose: &compose };
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut r = ToolRegistry::new(64);
        r.register(
            Arc::new(Named {
                name: "read_file",
                person: seen.clone(),
            }),
            Policy::Ask,
        );
        let cards = CountingApprover(AtomicUsize::new(0), true);
        let run = RunScope::default();

        let alone = r
            .dispatch_scoped("read_file", "{}", &cards, None, &run)
            .await;
        assert!(!alone.is_error, "{}", alone.output);
        assert_eq!(cards.0.load(Ordering::SeqCst), 1, "a plain call is asked");
        assert!(seen.load(Ordering::SeqCst), "and a person answered it");

        let covered = r
            .dispatch_authorised(
                "read_file",
                "{}",
                &cards,
                None,
                &run,
                Authority {
                    person: false,
                    licence: Some(licence),
                },
            )
            .await;
        assert!(!covered.is_error, "{}", covered.output);
        assert_eq!(
            cards.0.load(Ordering::SeqCst),
            1,
            "the licence covered it: one card for the execution, none for the call"
        );
        assert!(
            !seen.load(Ordering::SeqCst),
            "a licensed call was not answered by anyone, and must not claim it was"
        );
    }

    /// A licence says what it covers: a tool outside the grant is still gated, so the grant cannot
    /// silently become "everything this execution can reach".
    #[tokio::test]
    async fn a_call_outside_the_licence_is_still_asked_about() {
        let compose = crate::tools_compose::Compose::default_safe();
        let licence = crate::tools_compose::Licence { compose: &compose };
        let mut r = ToolRegistry::new(64);
        r.register(
            Arc::new(Named {
                name: "web_search",
                person: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }),
            Policy::Ask,
        );
        let cards = CountingApprover(AtomicUsize::new(0), true);
        let out = r
            .dispatch_authorised(
                "web_search",
                "{}",
                &cards,
                None,
                &RunScope::default(),
                Authority {
                    person: false,
                    licence: Some(licence),
                },
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(
            cards.0.load(Ordering::SeqCst),
            1,
            "`web_search` is not in the default grant, so it is asked about"
        );
    }

    /// `#1639` decision 5: a **rule's** `allow` is not a licence. `--yes`, `/yolo` and a
    /// `Policy::Allow` all run the call without a person, so nothing may claim a person answered.
    #[tokio::test]
    async fn a_rules_allow_is_not_a_persons_allow() {
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut r = ToolRegistry::new(64);
        r.register(
            Arc::new(Named {
                name: "read_file",
                person: seen.clone(),
            }),
            Policy::Ask,
        );
        // `AllowAll` answers with `Decider::Policy` — the rule, not the person.
        let out = r
            .dispatch_scoped("read_file", "{}", &AllowAll, None, &RunScope::default())
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            !seen.load(Ordering::SeqCst),
            "an auto-approval is a rule's yes, and a rule's yes buys a script no licence"
        );
    }

    /// What the model actually reads. `dispatch` hands the whole output on (`#414`: the redaction
    /// hook has to see whole tokens), and the runtime applies the cap afterwards, so a test about
    /// the cap takes the same step instead of expecting it from `dispatch`.
    fn model_output(r: &ToolRegistry, out: ToolOutcome) -> String {
        truncate(out.output, r.max_output_bytes())
    }

    /// A deliberately small JSON Schema checker for the keywords this project emits.
    ///
    /// Written by hand rather than pulling in a validator: the point is not to be general, it
    /// is to catch the failure that actually hurts — a typo'd keyword (`requried`,
    /// `descrition`) that every model server silently ignores, leaving a tool whose arguments
    /// are unconstrained. A closed vocabulary turns those into a failing test.
    const KEYWORDS: &[&str] = &[
        "$schema",
        "$id",
        "$ref",
        "$defs",
        "$comment",
        "title",
        "description",
        "type",
        "properties",
        "required",
        "additionalProperties",
        "items",
        "enum",
        "const",
        "default",
        "oneOf",
        "anyOf",
        "allOf",
        "not",
        "minLength",
        "maxLength",
        "pattern",
        "format",
        "minimum",
        "maximum",
        "minItems",
        "maxItems",
        "uniqueItems",
        "examples",
        "deprecated",
    ];

    fn check_schema(node: &Value, path: &str, problems: &mut Vec<String>) {
        match node {
            Value::Object(map) => {
                for (k, v) in map {
                    if k == "properties" || k == "$defs" {
                        // A map of *user-chosen* names, each holding a schema: only the
                        // values are schemas, so do not judge the keys here.
                        if let Value::Object(props) = v {
                            for (name, sub) in props {
                                check_schema(sub, &format!("{path}.{k}.{name}"), problems);
                            }
                        } else {
                            problems.push(format!("{path}.{k} is not an object"));
                        }
                        continue;
                    }
                    if !KEYWORDS.contains(&k.as_str()) {
                        problems.push(format!("{path}: unknown keyword `{k}`"));
                    }
                    check_schema(v, &format!("{path}.{k}"), problems);
                }
                if let Some(Value::Array(req)) = map.get("required") {
                    if let Some(Value::Object(props)) = map.get("properties") {
                        for r in req {
                            if let Some(name) = r.as_str() {
                                if !props.contains_key(name) {
                                    problems.push(format!(
                                        "{path}: `required` names `{name}`, which is not in `properties`"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            Value::Array(items) => {
                for (i, v) in items.iter().enumerate() {
                    check_schema(v, &format!("{path}[{i}]"), problems);
                }
            }
            Value::String(_) if path.ends_with(".$ref") => {}
            _ => {}
        }
    }

    /// Resolve every `$ref` in the document, then check the vocabulary of everything it points
    /// at. Fails with a readable list rather than one assertion.
    fn assert_schema_is_sound(doc: &Value, defs: &serde_json::Map<String, Value>) {
        let mut problems = Vec::new();
        check_schema(doc, "$", &mut problems);
        let mut refs = Vec::new();
        fn collect_refs(node: &Value, out: &mut Vec<String>) {
            match node {
                Value::Object(map) => {
                    for (k, v) in map {
                        if k == "$ref" {
                            if let Some(r) = v.as_str() {
                                out.push(r.to_string());
                            }
                        }
                        collect_refs(v, out);
                    }
                }
                Value::Array(a) => a.iter().for_each(|v| collect_refs(v, out)),
                _ => {}
            }
        }
        collect_refs(doc, &mut refs);
        assert!(!refs.is_empty(), "the document refers to $defs");
        for r in &refs {
            let target = r
                .strip_prefix("#/$defs/")
                .unwrap_or_else(|| panic!("a $ref must point into $defs: {r}"));
            // A JSON Pointer escapes `~` as `~0` and `/` as `~1`; the key in `$defs` is the
            // raw name.
            let key = target.replace("~1", "/").replace("~0", "~");
            if !defs.contains_key(&key) {
                problems.push(format!("$ref {r} does not resolve"));
            }
        }
        assert!(problems.is_empty(), "{problems:#?}");
    }

    #[test]
    fn every_tool_describes_itself_in_one_place() {
        let r = registry(Policy::Allow);
        let d = r.descriptors();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].name, "echo");
        assert_eq!(d[0].policy, Policy::Allow);
        assert_eq!(d[0].source, ToolSource::Builtin);
        assert!(d[0].advertised);
        // The model request and the listing cannot drift apart.
        assert_eq!(r.specs()[0].function.parameters, d[0].parameters);
        assert_eq!(r.specs()[0].function.description, d[0].description);
    }

    /// `#1155`: the map has two answers, and they are for two different questions. `icon` still
    /// names a glyph for a tool it has never heard of, because a list of names reads better in a
    /// column; `face` answers nothing, because a call drawn beside other calls does not need `▫️`
    /// in front of an unfamiliar name. Every surface draws `face`, so the terminal and the dashboard
    /// say the same thing.
    #[test]
    fn a_tool_the_map_does_not_know_is_drawn_with_no_face_at_all() {
        assert_eq!(
            icon("nonesuch_tool"),
            UNKNOWN_TOOL_ICON,
            "the placeholder is still defined, for callers that want a glyph for every name"
        );
        assert_eq!(
            face("nonesuch_tool"),
            "",
            "a surface draws nothing in front of an unfamiliar name"
        );
        for name in [
            "read_file",
            "tool_call",
            "tool_describe",
            "mcp__files__read",
            // `#1174`: the two tools a configured `[audio]` adds wore the placeholder until they
            // were added to the map, and this list is the guard that could not see them.
            "speak",
            "transcribe",
            // `#1850`: `generate_image` is the third tool a configured section adds, and it wore
            // the placeholder until it was added to the map.
            "generate_image",
        ] {
            assert_eq!(face(name), icon(name));
            assert_ne!(face(name), "", "{name} keeps its face");
        }
    }

    #[test]
    fn provenance_says_which_plugin_offered_a_tool() {
        let mut r = ToolRegistry::new(64);
        r.register(Arc::new(Echo), Policy::Ask);
        assert_eq!(r.descriptors()[0].source.label(), "builtin");
        let mut r = ToolRegistry::new(64);
        r.register_with_source(
            Arc::new(Echo),
            Policy::Ask,
            ToolSource::Plugin("memory-bank".into()),
        );
        assert_eq!(r.descriptors()[0].source.label(), "plugin:memory-bank");
        let json = serde_json::to_value(r.descriptors()).unwrap();
        assert_eq!(json[0]["source"], "plugin:memory-bank");
    }

    #[test]
    fn the_schema_document_describes_every_advertised_tool_and_only_those_branches() {
        let mut r = ToolRegistry::new(64);
        r.register(Arc::new(Echo), Policy::Allow);
        r.register_with_source(Arc::new(Other), Policy::Deny, ToolSource::Builtin);
        let doc = r.schema_document();
        assert_eq!(
            doc["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(doc["$id"], TOOL_SCHEMA_ID);

        let defs = doc["$defs"].as_object().expect("$defs is an object");
        assert!(defs.contains_key("echo") && defs.contains_key("other"));
        assert_schema_is_sound(&doc, defs);

        // A denied tool exists in $defs (its schema is still worth validating against) but is
        // not something a client may call, so it is not a branch.
        let branches = doc["oneOf"].as_array().expect("oneOf is an array");
        assert_eq!(branches.len(), 1, "{branches:#?}");
        assert_eq!(branches[0]["properties"]["name"]["const"], "echo");
        assert_eq!(
            branches[0]["properties"]["arguments"]["$ref"],
            "#/$defs/echo"
        );
    }

    #[test]
    fn a_real_argument_object_validates_against_its_own_branch() {
        let mut r = ToolRegistry::new(64);
        r.register_with_source(Arc::new(Other), Policy::Allow, ToolSource::Builtin);
        let doc = r.schema_document();
        let defs = doc["$defs"].as_object().unwrap();
        assert_schema_is_sound(&doc, defs);

        // Follow the branch the way a client would: name -> const, arguments -> $defs.
        let branch = &doc["oneOf"][0];
        let name = branch["properties"]["name"]["const"].as_str().unwrap();
        assert_eq!(name, "other");
        let target = branch["properties"]["arguments"]["$ref"]
            .as_str()
            .unwrap()
            .strip_prefix("#/$defs/")
            .unwrap();
        let schema = &defs[target];
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(required, ["text"]);
        let args = json!({"text": "hi"});
        for key in &required {
            assert!(args.get(*key).is_some(), "missing {key}");
            let want = schema["properties"][*key]["type"].as_str().unwrap();
            assert_eq!(
                want,
                match &args[*key] {
                    Value::String(_) => "string",
                    Value::Number(_) => "number",
                    _ => "other",
                }
            );
        }
    }

    #[tokio::test]
    async fn a_disabled_tool_is_not_offered_and_cannot_be_called() {
        let mut r = registry(Policy::Allow);
        assert_eq!(r.advertised_names(), ["echo"]);
        assert!(r.disable(&["echo".into()]).is_empty());
        assert!(r.specs().is_empty(), "not offered to the model");
        assert!(r.advertised_names().is_empty());
        // Still registered, so the listing can say it exists and why it is off.
        assert_eq!(r.descriptors().len(), 1);
        assert!(!r.descriptors()[0].advertised);
        assert_eq!(r.names(), ["echo"]);
        // A call that names it is refused, and the refusal names the reason, not the policy.
        let out = r.dispatch("echo", "{\"text\":\"x\"}", &AllowAll).await;
        assert!(out.is_error);
        assert!(out.output.contains("`[tools] disabled`"), "{}", out.output);
    }

    #[test]
    fn disabling_overrides_an_allow_policy_and_reports_names_that_match_nothing() {
        let mut r = ToolRegistry::new(64);
        r.register(Arc::new(Echo), Policy::Allow);
        let unknown = r.disable(&["echo".into(), "nosuchtool".into()]);
        assert_eq!(unknown, ["nosuchtool"], "a typo is reported, not ignored");
        assert!(r.specs().is_empty());
        // Deny and disabled are different states, and say so differently.
        let mut r = ToolRegistry::new(64);
        r.register(Arc::new(Echo), Policy::Deny);
        assert!(!r.descriptors()[0].advertised);
        assert!(r.descriptors()[0].source == ToolSource::Builtin);
    }

    #[test]
    fn a_tool_name_with_pointer_characters_still_produces_a_resolving_ref() {
        let mut r = ToolRegistry::new(64);
        r.register_with_source(Arc::new(Slashed), Policy::Allow, ToolSource::Builtin);
        let doc = r.schema_document();
        let defs = doc["$defs"].as_object().unwrap();
        assert_schema_is_sound(&doc, defs);
    }

    /// `#414`: `dispatch` hands the whole output on. The cap is the caller's, applied after the
    /// loop hooks, because redaction that sees a string already cut at `max_output_bytes` cannot
    /// recognise a token that ends there — the `sk-` rule wants twenty characters behind the
    /// prefix, so half a key matches nothing. Every built-in tool bounds its own read, which is
    /// why this only bites for a tool that does not (an MCP or plugin tool, which is unbounded).
    #[tokio::test]
    async fn dispatch_does_not_cap_the_output_the_hooks_will_see() {
        let mut r = ToolRegistry::new(8);
        r.register(Arc::new(Echo), Policy::Allow);
        let long = "x".repeat(64);
        let out = r
            .dispatch("echo", &json!({"text": long}).to_string(), &AllowAll)
            .await;
        assert_eq!(
            out.output.len(),
            64,
            "the cap belongs to the caller, after the hooks: {:?}",
            out.output
        );
        // And the cap itself still works, on a word boundary, when the caller applies it.
        let cut = truncate(format!("{} tail", "y".repeat(20)), 8);
        assert!(
            cut.starts_with("yyyyyyy") && cut.ends_with("[output truncated]"),
            "{cut:?}"
        );
        assert!(
            !cut.contains("tail"),
            "and the fragment past the cut is gone"
        );
    }

    /// `#2685`: an answer over the cap arrives with a line naming where the rest is, and that path
    /// holds the entire uncut output. Asserted on the file's bytes, so deleting the write is a red
    /// test rather than a silent pass.
    #[test]
    fn an_over_cap_answer_is_spilled_to_a_file_the_cut_text_names() {
        let dir = tempfile::tempdir().unwrap();
        let spill = Spill {
            root: dir.path().join("tool-output"),
            session: "s1".into(),
        };
        let whole = format!("{}\nlast line\n", "body ".repeat(500));
        let cut = truncate_spilling(whole.clone(), 512, Some(&spill));
        assert!(cut.len() <= 512, "{} bytes: {cut:?}", cut.len());
        assert!(cut.contains("output truncated"), "{cut:?}");
        let named = cut
            .rsplit("are in ")
            .next()
            .and_then(|rest| rest.split(" — ").next())
            .expect("the cut text names the file");
        assert_eq!(
            std::fs::read_to_string(named).unwrap(),
            whole,
            "the spilled file holds the whole answer, byte for byte"
        );
        // `#3251`: head+tail truncation keeps both the start and the trailing line.
        assert!(
            cut.contains("last line"),
            "head+tail spill truncation keeps the trailing error/summary line: {cut:?}"
        );
    }

    #[test]
    fn sanitize_terminal_output_strips_ansi_and_collapses_progress_bars() {
        assert_eq!(
            sanitize_terminal_output("\x1b[31merror:\x1b[0m failed\n10%\r50%\r100% done\n"),
            "error: failed\n100% done\n"
        );
        assert_eq!(
            sanitize_terminal_output("line1\r\nline2\r\n"),
            "line1\nline2\n"
        );
        assert_eq!(sanitize_terminal_output("plain text"), "plain text");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_does_not_sigpipe_at_inline_cap_and_spills_full_output() {
        let dir = tempfile::tempdir().unwrap();
        let spill = Spill {
            root: dir.path().join("tool-output"),
            session: "s-capture".into(),
        };
        let r = builtin(dir.path(), |c| {
            c.max_output_bytes = 2048;
            c.shell_timeout_secs = 10;
            c.shell_isolate = crate::config::ShellIsolate::Off;
        });
        // Print ~80 KB (> 2048 inline cap, < MAX_CAPTURE_BYTES) with a distinctive final line.
        let cmd = r#"python3 -c 'for i in range(4000): print(f"line-{i:04d}-xxxxxxxxxx"); print("FINAL_SENTINEL")'"#;
        let out = r
            .dispatch("shell", &json!({"command": cmd}).to_string(), &DenyAll)
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.starts_with("exit code: 0\n"),
            "command must finish with exit 0 rather than SIGPIPE (141): {:.200}",
            out.output
        );
        assert!(out.output.contains("FINAL_SENTINEL"));
        let cut = truncate_spilling(out.output.clone(), 2048, Some(&spill));
        assert!(cut.len() <= 2048, "cut was {} bytes", cut.len());
        assert!(cut.starts_with("exit code: 0\n"), "{cut:?}");
        assert!(cut.contains("FINAL_SENTINEL"), "{cut:?}");
        let named = cut
            .rsplit("are in ")
            .next()
            .and_then(|rest| rest.split(" — ").next())
            .expect("spill path named");
        assert_eq!(std::fs::read_to_string(named).unwrap(), out.output);
    }

    /// `#2685`: the same call run twice writes one file — the fingerprint keys it — and no cap of 0
    /// writes anything at all.
    #[test]
    fn the_same_answer_twice_is_one_spill_file_and_no_cap_spills_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let spill = Spill {
            root: dir.path().join("tool-output"),
            session: "s1".into(),
        };
        let whole = "x".repeat(4096);
        let once = truncate_spilling(whole.clone(), 256, Some(&spill));
        let twice = truncate_spilling(whole.clone(), 512, Some(&spill));
        assert_eq!(
            spill.path(&whole),
            spill.path(&whole),
            "the name is the content's"
        );
        assert!(once.contains("output truncated") && twice.contains("output truncated"));
        let files = || -> Vec<std::path::PathBuf> {
            std::fs::read_dir(dir.path().join("tool-output").join("s1"))
                .map(|dir| dir.flatten().map(|e| e.path()).collect())
                .unwrap_or_default()
        };
        assert_eq!(files().len(), 1, "one distinct answer, one file");
        // Under the cap, nothing is written and the text is the tool's own.
        let short = "small".to_string();
        assert_eq!(truncate_spilling(short.clone(), 256, Some(&spill)), short);
        assert_eq!(files().len(), 1, "and an uncapped answer adds nothing");
        // A cap of 0 leaves no room for any notice, so it writes nothing either — the marker a
        // `max = 0` has always produced, byte for byte.
        let capped = truncate_spilling(whole.clone(), 0, Some(&spill));
        assert_eq!(capped, truncate(whole, 0));
        assert_eq!(files().len(), 1, "a cap of 0 spills nothing");
    }

    /// `#2685`: a spill that cannot be written leaves today's text byte for byte — the marker
    /// alone, no path, no error in the turn. A tool answer must not fail because a spill failed.
    #[test]
    fn a_spill_that_fails_leaves_the_marker_and_no_path() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where the session directory has to go: every create_dir_all fails.
        let root = dir.path().join("tool-output");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("s1"), "not a directory").unwrap();
        let spill = Spill {
            root,
            session: "s1".into(),
        };
        let whole = "y".repeat(4096);
        let cut = truncate_spilling(whole.clone(), 256, Some(&spill));
        assert_eq!(cut, truncate(whole, 256), "today's marker, nothing new");
        assert!(!cut.contains("are in"), "{cut:?}");
        // And with no spill directory at all — the same answer.
        let whole = "z".repeat(4096);
        assert_eq!(
            truncate_spilling(whole.clone(), 256, None),
            truncate(whole, 256)
        );
    }

    /// `#2009`: the `[output truncated]` marker is counted inside the cap it announces, so a cut
    /// answer is never longer than the `max` its own doc promises — and neither is the tool-level
    /// cap the plan, cron and skill tools hold themselves to (`#2014`).
    #[test]
    fn a_truncated_answer_never_exceeds_the_cap_it_was_given() {
        let body = format!("{}\nsecond line\n", "w".repeat(8000));
        for max in [40usize, 512, 4096] {
            let cut = truncate(body.clone(), max);
            assert!(
                cut.len() <= max,
                "max = {max} came back {} bytes: {cut:?}",
                cut.len()
            );
            assert!(cut.ends_with("[output truncated]"), "{cut:?}");
            let mut capped = body.clone();
            crate::tools::cap_lines(&mut capped, max);
            assert!(
                capped.len() <= max,
                "cap_lines over {max}: {} bytes",
                capped.len()
            );
            assert_eq!(
                capped.matches('\n').count(),
                1,
                "the cut lands on a line boundary, with the notice on its own line: {capped:?}"
            );
        }
    }

    #[tokio::test]
    async fn dispatch_runs_allowed_tool() {
        let out = registry(Policy::Allow)
            .dispatch("echo", r#"{"text":"hi"}"#, &DenyAll)
            .await;
        assert_eq!(out, ToolOutcome::ok_with("hi".into(), Vec::new()));
    }

    #[tokio::test]
    async fn dispatch_reports_unknown_tool_bad_json_and_bad_args() {
        let r = registry(Policy::Allow);
        assert!(r.dispatch("nope", "{}", &AllowAll).await.is_error);
        let bad = r.dispatch("echo", "{oops", &AllowAll).await;
        assert!(bad.is_error && bad.output.contains("not valid JSON"));
        let missing = r.dispatch("echo", "", &AllowAll).await;
        assert!(missing.is_error && missing.output.contains("`text`"));
    }

    #[tokio::test]
    async fn deny_policy_blocks_and_hides_tool() {
        let r = registry(Policy::Deny);
        assert!(r.specs().is_empty());
        let out = r.dispatch("echo", r#"{"text":"x"}"#, &AllowAll).await;
        assert!(out.is_error && out.output.contains("disabled"));
    }

    #[tokio::test]
    async fn ask_policy_consults_approver() {
        let r = registry(Policy::Ask);
        let yes = CountingApprover(AtomicUsize::new(0), true);
        assert!(!r.dispatch("echo", r#"{"text":"x"}"#, &yes).await.is_error);
        assert_eq!(yes.0.load(Ordering::SeqCst), 1);
        let no = CountingApprover(AtomicUsize::new(0), false);
        let out = r.dispatch("echo", r#"{"text":"x"}"#, &no).await;
        assert!(out.is_error && out.output.contains("declined"));
        assert_eq!(r.specs().len(), 1);
    }

    #[tokio::test]
    async fn allow_policy_does_not_prompt() {
        let a = CountingApprover(AtomicUsize::new(0), false);
        registry(Policy::Allow)
            .dispatch("echo", r#"{"text":"x"}"#, &a)
            .await;
        assert_eq!(a.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn output_is_truncated_on_char_boundary() {
        let r = registry(Policy::Allow);
        let out = r
            .dispatch(
                "echo",
                &json!({"text": "é".repeat(100)}).to_string(),
                &AllowAll,
            )
            .await;
        let out = model_output(&r, out);
        assert!(out.ends_with("[output truncated]"), "{out:?}");
        assert!(out.len() < 100);
    }

    fn builtin(dir: &Path, tweak: impl FnOnce(&mut ToolsConfig)) -> ToolRegistry {
        let mut cfg = ToolsConfig {
            read_file: Policy::Allow,
            write_file: Policy::Allow,
            shell: Policy::Allow,
            fetch: Policy::Deny,
            ..ToolsConfig::default()
        };
        tweak(&mut cfg);
        ToolRegistry::from_config(&cfg, dir.to_path_buf())
    }

    #[tokio::test]
    async fn builtin_defaults_are_gated() {
        let dir = tempfile::tempdir().unwrap();
        let r = ToolRegistry::from_config(&ToolsConfig::default(), dir.path().to_path_buf());
        assert_eq!(
            r.names(),
            [
                "diagnostics",
                "fetch",
                "patch",
                "process",
                "question",
                "read_file",
                "search_files",
                "shell",
                "write_file"
            ]
        );
        // `echo hi` runs; a command that cannot be undone is the one a front-end is asked about.
        let out = r
            .dispatch("shell", r#"{"command":"rm -rf everything"}"#, &DenyAll)
            .await;
        assert!(out.is_error && out.output.contains("declined"));
        let out = r
            .dispatch("shell", r#"{"command":"echo hi"}"#, &DenyAll)
            .await;
        assert!(!out.is_error, "ordinary work is not gated: {}", out.output);
        // The file tools are confined, not gated: a write inside the workspace happens without a
        // question, and one outside it is refused by the tool itself.
        let out = r
            .dispatch("write_file", r#"{"path":"a","content":"b"}"#, &DenyAll)
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(dir.path().join("a").exists());
        let out = r
            .dispatch(
                "write_file",
                r#"{"path":"/tmp/escape","content":"b"}"#,
                &DenyAll,
            )
            .await;
        assert!(
            out.is_error && out.output.contains("outside the workspace"),
            "{}",
            out.output
        );
    }

    /// `search_files` is a read of the tree the file tools already confine: offered, never asked
    /// about, and refused — by the tool, not a prompt — when the path leaves the workspace.
    #[tokio::test]
    async fn search_files_is_offered_unasked_and_fenced_by_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "let needle = 1;\n").unwrap();
        let r = ToolRegistry::from_config(&ToolsConfig::default(), dir.path().to_path_buf());

        let listed = r
            .descriptors()
            .into_iter()
            .find(|d| d.name == "search_files")
            .expect("the tool is registered");
        assert_eq!(listed.policy, Policy::Allow);
        assert!(listed.advertised);

        let out = r
            .dispatch("search_files", r#"{"pattern":"needle"}"#, &DenyAll)
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("a.rs:1"), "{}", out.output);

        let out = r
            .dispatch(
                "search_files",
                r#"{"pattern":"needle","path":".."}"#,
                &DenyAll,
            )
            .await;
        assert!(
            out.is_error && out.output.contains("outside the workspace"),
            "{}",
            out.output
        );
    }

    /// The Done-when for `#803`: the token file an OAuth entry mints — a credential beside the
    /// state directory, outside any workspace — is refused by the read path like every other path
    /// that leaves the workspace, and the refusal never carries the value.
    #[tokio::test]
    async fn read_file_refuses_the_oauth_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let tokens = dir.path().join("state").join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let secret = tokens.join("ha.json");
        std::fs::write(&secret, "{\"access_token\": \"***\"}").unwrap();
        let r = builtin(&ws, |_| {});
        let out = r
            .dispatch(
                "read_file",
                &json!({"path": secret.display().to_string()}).to_string(),
                &DenyAll,
            )
            .await;
        assert!(
            out.is_error && out.output.contains("outside"),
            "{}",
            out.output
        );
        assert!(
            !out.output.contains("do-not-read"),
            "a refusal is not a place for a value"
        );
    }

    /// `#1271`: `shell` and `execute_code` name their targets in prose, and the page the judge
    /// reads has to say where those targets are — otherwise "outside the working directory" is a
    /// claim nobody can settle.
    #[test]
    fn the_facts_name_the_paths_a_command_carries_and_where_they_are() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        let facts = path_facts_from_text(dir.path(), "cat a.txt > /etc/passwd");
        assert!(
            facts
                .iter()
                .any(|f| f.contains("`a.txt`") && f.contains("inside the workspace")),
            "{facts:?}"
        );
        assert!(
            facts.iter().any(|f| f.contains("`/etc/passwd`")
                && f.contains("outside every directory this run may read")),
            "{facts:?}"
        );
        // A word that is not path-shaped is not a fact: the page names what the call names.
        assert!(
            !facts.iter().any(|f| f.contains("`cat`")),
            "a bare word became a path: {facts:?}"
        );
    }

    /// `#1603`: a **program**'s page names its literals and nothing else.
    ///
    /// The prose scanner is right for a command and wrong for a program: it reads every call
    /// expression and every comment as a place on disk. Both halves here — the literals that must
    /// appear, and the words that must not.
    #[test]
    fn a_program_puts_only_its_literals_on_the_fact_page() {
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("index.html");
        std::fs::write(&page, "<html>toy</html>").unwrap();
        let code = format!(
            "// ---- minimal DOM/browser stubs ----\n\
             import re\n\
             src = open('{}').read()\n\
             m = re.search(r'<script>(.*)</script>', src, re.S)\n\
             print(m.group(1), re.S, src.count('x'))\n",
            page.display()
        );
        let facts = path_facts_from_literals(dir.path(), &code);
        let named = format!("`{}`", page.display());
        assert_eq!(facts.len(), 1, "{facts:?}");
        assert!(facts[0].starts_with(&named), "{facts:?}");
        assert!(facts[0].contains("inside the workspace"), "{facts:?}");
        // `//`, `re.S`, `m.group(1` and `src.count('x` are not places.
        for junk in ["`//`", "`re.S`", "`m.group(1`"] {
            assert!(
                !facts.iter().any(|f| f.contains(junk)),
                "a word became a path: {junk} in {facts:?}"
            );
        }
        // A URL is not a place on this disk, and a program that names no path puts nothing on the
        // page at all.
        assert!(path_facts_from_literals(dir.path(), "fetch('/v1/models')").is_empty());
        assert!(path_facts_from_literals(dir.path(), "print(len(items))").is_empty());
    }

    /// `#1791`: a `~` literal is a place on this disk. `literal_on_disk` has expanded it since
    /// `#1646`, and the gate above it dropped the literal before that arm could ever run — so a
    /// program naming `~/.ssh/id_rsa` put nothing on the page, and the fact line that would have
    /// been written called it *inside the workspace*.
    ///
    /// The name is `.txt` so the fact does not depend on the file existing: this box has a
    /// `~/.ssh/id_rsa` in its home and a CI runner does not, and a test that changes its answer
    /// with the machine is not a test of the gate.
    #[test]
    fn a_program_that_names_a_home_relative_file_is_on_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let facts = path_facts_from_literals(dir.path(), "open('~/notes.txt').read()");
        assert!(facts.iter().any(|f| f.contains("~/notes.txt")), "{facts:?}");
        let fact = facts.iter().find(|f| f.contains("notes.txt")).unwrap();
        assert!(
            !fact.contains("inside the workspace"),
            "a home path is not under the workspace: {fact}"
        );
        // The same literal under the workspace's own spelling is still resolved against it, so the
        // `~` arm is an addition and not a replacement.
        let inside = path_facts_from_literals(dir.path(), "open('./notes.txt').read()");
        assert!(
            inside.iter().any(|f| f.contains("inside the workspace")),
            "{inside:?}"
        );
    }

    /// `#1792`: `..` in a missing tail is a place a lock must not lose. `file_name()` answers
    /// `None` for it, so `existing/missing/../new.rs` used to take a mutex for
    /// `existing/missing/new.rs` — a file nobody was editing — and two edits of one file could
    /// interleave.
    #[test]
    fn a_parent_component_in_a_missing_tail_is_not_dropped_from_the_edit_lock() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("existing")).unwrap();
        let roundabout = dir.path().join("existing/missing/../new.rs");
        let direct = dir.path().join("existing/new.rs");
        assert_eq!(
            edit_lock_key(&roundabout),
            edit_lock_key(&direct),
            "one file is one mutex, however the path spells it"
        );
        // A path that does exist is still the canonical one.
        let real = dir.path().join("existing/real.rs");
        std::fs::write(&real, "x").unwrap();
        assert_eq!(edit_lock_key(&real), real);
    }

    /// `#1833`: the refusal names what arrived, so a model can tell a wrong type from a wrong
    /// spelling instead of retrying the same call.
    #[test]
    fn a_string_argument_that_arrived_as_something_else_says_which() {
        let args = serde_json::json!({"old": 5});
        let err = str_arg(&args, "old").unwrap_err().to_string();
        assert!(
            err.contains("`old` must be a string, not a number"),
            "{err}"
        );
        assert!(err.contains('5'), "the value is quoted: {err}");
        let err = str_arg(&args, "missing").unwrap_err().to_string();
        assert!(err.contains("missing string field `missing`"), "{err}");
        assert!(err.contains("JSON string"), "{err}");
        assert_eq!(str_arg(&serde_json::json!({"x": "y"}), "x").unwrap(), "y");
    }

    /// `#1646`: an extension is not what makes a path a place. The extension test was there to drop
    /// a URL (`/v1/models`); it also dropped every extensionless file, so `/etc/passwd` and a
    /// `./Makefile` never appeared on the page of the program that names them.
    #[test]
    fn a_program_that_names_an_extensionless_file_is_on_the_page() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Makefile"), "all:\n").unwrap();
        let code = "open('Makefile').read(); open('./Makefile').read(); \
                    print(open('/etc/passwd').read())";
        let facts = path_facts_from_literals(dir.path(), code);
        assert!(
            facts.iter().any(|f| f.contains("Makefile")),
            "a file with no extension is still a file: {facts:?}"
        );
        assert!(
            facts.iter().any(|f| f.contains("/etc/passwd")),
            "and one outside the workspace is exactly what the page is for: {facts:?}"
        );
        // The URL stays off it: no extension, and nothing on this disk by that name.
        assert!(
            path_facts_from_literals(dir.path(), "fetch('/v1/models')").is_empty(),
            "/v1/models is a URL, not a place"
        );
    }

    /// `#1348`: a path a turn was handed is readable, and the same path is not writable.
    ///
    /// The store lives outside the workspace on purpose — a `write_file` could clobber a photo, and
    /// `git status` in a project should not list somebody's holiday snap — so the fix for a message
    /// that names the original is a **read** root, not a wider workspace. Both directions in one
    /// test, because widening one must not widen the other.
    #[tokio::test]
    async fn a_reader_opens_the_store_and_a_writer_still_refuses_it() {
        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let original = store.path().join("37ce-original.png");
        std::fs::write(&original, "the original, not a picture\n").unwrap();
        let roots = crate::tools::ReadRoots::new(ws.path(), [store.path().to_path_buf()]);
        let r = ToolRegistry::from_config_roots(
            &crate::config::ToolsConfig::default(),
            roots,
            Vec::new(),
            None,
        );

        let read = r
            .dispatch(
                "read_file",
                &json!({"path": original.display().to_string()}).to_string(),
                &DenyAll,
            )
            .await;
        assert!(!read.is_error, "{}", read.output);
        assert!(read.output.contains("the original"), "{}", read.output);

        let write = r
            .dispatch(
                "write_file",
                &json!({"path": original.display().to_string(), "content": "clobbered"})
                    .to_string(),
                &DenyAll,
            )
            .await;
        assert!(
            write.is_error,
            "a file somebody attached is not the agent's to replace: {}",
            write.output
        );
        assert_eq!(
            std::fs::read_to_string(&original).unwrap(),
            "the original, not a picture\n"
        );
    }

    #[tokio::test]
    async fn file_tools_round_trip_and_confine() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |_| {});
        let w = r
            .dispatch(
                "write_file",
                r#"{"path":"sub/a.txt","content":"hello"}"#,
                &DenyAll,
            )
            .await;
        assert!(!w.is_error, "{}", w.output);
        let rd = r
            .dispatch("read_file", r#"{"path":"sub/a.txt"}"#, &DenyAll)
            .await;
        assert_eq!(rd.output, "hello");
        for bad in ["../escape.txt", "/etc/passwd", "sub/../../x"] {
            let out = r
                .dispatch("read_file", &json!({"path": bad}).to_string(), &DenyAll)
                .await;
            assert!(
                out.is_error && out.output.contains("outside"),
                "{bad}: {}",
                out.output
            );
        }
        let out = r
            .dispatch(
                "write_file",
                r#"{"path":"../escape.txt","content":"x"}"#,
                &DenyAll,
            )
            .await;
        assert!(out.is_error);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_escape_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let r = builtin(dir.path(), |_| {});
        let out = r
            .dispatch("read_file", r#"{"path":"link/secret"}"#, &DenyAll)
            .await;
        assert!(out.is_error && out.output.contains("outside"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_symlink_cannot_be_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("created");
        std::os::unix::fs::symlink(&target, dir.path().join("evil")).unwrap();
        let r = builtin(dir.path(), |_| {});
        let out = r
            .dispatch("write_file", r#"{"path":"evil","content":"x"}"#, &DenyAll)
            .await;
        assert!(out.is_error, "{}", out.output);
        assert!(!target.exists());
    }

    /// `#1112`: a gate ruling on a path gets its state, from the tool that owns the root — and
    /// nothing is opened to answer it.
    #[tokio::test]
    async fn a_tool_reports_the_state_a_gating_decision_needs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("here.txt"), "twelve bytes").unwrap();
        let r = builtin(dir.path(), |_| {});
        let here = r.facts("read_file", &json!({"path": "here.txt"}));
        assert_eq!(here.len(), 1, "{here:?}");
        assert!(here[0].contains("exists, 12 bytes"), "{here:?}");
        let gone = r.facts("read_file", &json!({"path": "gone.txt"}));
        assert!(gone[0].contains("absent"), "{gone:?}");
        // A tool with nothing to check says nothing, rather than guessing.
        assert!(r.facts("memory", &json!({"action": "list"})).is_empty());
    }

    #[tokio::test]
    async fn read_file_is_bounded_and_regular_files_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.txt"), "é".repeat(1000)).unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = 64);
        let out = r
            .dispatch("read_file", r#"{"path":"big.txt"}"#, &DenyAll)
            .await;
        let shown = model_output(&r, out);
        assert!(shown.ends_with("[output truncated]"), "{shown:?}");
        assert!(shown.len() < 100);
        let out = r.dispatch("read_file", r#"{"path":"d"}"#, &DenyAll).await;
        assert!(out.is_error && out.output.contains("not a regular"));
    }

    /// The body of a paged read, and the notice it ends with (#1113).
    fn page_body(output: &str) -> (&str, &str) {
        match output.rfind("\n[lines ") {
            Some(at) => (&output[..at + 1], &output[at + 1..]),
            None => (output, ""),
        }
    }

    /// `#1113`: a file over the cap could not be read in full at all — one argument, one cut, and
    /// the agent's only other route was `shell`.
    #[tokio::test]
    async fn a_file_over_the_cap_can_be_read_in_full_by_paging() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::new();
        for i in 0..40 {
            text.push_str(&format!("line {i:03} {}\n", "x".repeat(60)));
        }
        std::fs::write(dir.path().join("long.txt"), &text).unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = 512);
        let mut all = String::new();
        let mut offset = 1u64;
        let mut pages = 0;
        loop {
            pages += 1;
            assert!(pages < 20, "the page loop must terminate");
            let args = json!({"path": "long.txt", "offset": offset, "limit": 5});
            let out = r.dispatch("read_file", &args.to_string(), &DenyAll).await;
            assert!(!out.is_error, "{}", out.output);
            let (body, notice) = page_body(&out.output);
            all.push_str(body);
            if notice.contains("end of file") {
                break;
            }
            offset = notice
                .rsplit("offset=")
                .next()
                .unwrap()
                .trim_end_matches(']')
                .parse()
                .expect("the notice names the next offset");
        }
        assert_eq!(all, text, "paging reassembles the file exactly");
        assert!(pages > 1, "the fixture is longer than one page");
    }

    /// `#1113`: the notice is the actionable half — the line reached and the total.
    #[tokio::test]
    async fn a_paged_read_names_the_lines_it_covered_and_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let text: String = (0..30).map(|i| format!("l{i}\n")).collect();
        std::fs::write(dir.path().join("f.txt"), &text).unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = 4096);
        let out = r
            .dispatch(
                "read_file",
                r#"{"path":"f.txt","offset":11,"limit":5}"#,
                &DenyAll,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        let (body, notice) = page_body(&out.output);
        assert_eq!(body, "l10\nl11\nl12\nl13\nl14\n");
        assert!(notice.contains("lines 11-15 of 30"), "{notice}");
        assert!(notice.contains("offset=16"), "{notice}");
        // The last page says so rather than promising another.
        let out = r
            .dispatch(
                "read_file",
                r#"{"path":"f.txt","offset":26,"limit":5}"#,
                &DenyAll,
            )
            .await;
        let (body, notice) = page_body(&out.output);
        assert_eq!(body, "l25\nl26\nl27\nl28\nl29\n");
        assert!(
            notice.contains("lines 26-30 of 30") && notice.contains("end of file"),
            "{notice}"
        );
    }

    /// `#1113`: paging is not a way around `tools.max_output_bytes`.
    #[tokio::test]
    async fn the_byte_cap_still_binds_when_paging() {
        let dir = tempfile::tempdir().unwrap();
        let text: String = (0..50)
            .map(|i| format!("row {i} {}\n", "y".repeat(80)))
            .collect();
        std::fs::write(dir.path().join("wide.txt"), &text).unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = 256);
        let out = r
            .dispatch(
                "read_file",
                r#"{"path":"wide.txt","offset":1,"limit":50}"#,
                &DenyAll,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.len() <= 256,
            "the cap binds: {} bytes",
            out.output.len()
        );
        assert!(out.output.contains("of 50"), "{}", out.output);
        assert!(
            out.output.contains("offset="),
            "and it says where to continue: {}",
            out.output
        );
    }

    /// `#2118`: a page is the same read with a window, so it answers what the unpaged read
    /// answers — a file that is not UTF-8 is named as such, never returned as `U+FFFD`. Lossy
    /// decoding also turned one invalid byte into three, so the page could leave the cap it had
    /// just measured itself against.
    #[tokio::test]
    async fn a_paged_read_of_a_file_that_is_not_utf8_is_named_rather_than_lossy() {
        let dir = tempfile::tempdir().unwrap();
        // A Latin-1 word: one byte that is not UTF-8 at all.
        let mut bytes = b"caf".to_vec();
        bytes.push(0xE9);
        bytes.extend_from_slice(b" au lait\n");
        std::fs::write(dir.path().join("latin1.txt"), &bytes).unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = 4096);
        let plain = r
            .dispatch("read_file", r#"{"path":"latin1.txt"}"#, &DenyAll)
            .await;
        assert!(
            plain.is_error,
            "the unpaged read refuses it: {}",
            plain.output
        );
        assert!(plain.output.contains("not valid UTF-8"), "{}", plain.output);
        for args in [
            r#"{"path":"latin1.txt","offset":1}"#,
            r#"{"path":"latin1.txt","limit":10}"#,
        ] {
            let paged = r.dispatch("read_file", args, &DenyAll).await;
            assert!(paged.is_error, "{args}: {}", paged.output);
            assert!(
                paged.output.contains("not valid UTF-8"),
                "a page says what the whole read says — {args}: {}",
                paged.output
            );
            assert!(
                !paged.output.contains('\u{FFFD}'),
                "no replacement characters — {args}: {}",
                paged.output
            );
        }
    }

    /// `#1113`: a call with neither argument is exactly the read it always was.
    #[tokio::test]
    async fn a_call_with_no_offset_is_the_read_it_always_was() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("small.txt"), "one\ntwo\n").unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = 4096);
        let out = r
            .dispatch("read_file", r#"{"path":"small.txt"}"#, &DenyAll)
            .await;
        assert_eq!(out.output, "one\ntwo\n", "no notice, no page arithmetic");
    }

    /// `#1113`: an offset past the end is named rather than answered with silence.
    #[tokio::test]
    async fn an_offset_past_the_end_of_the_file_is_named() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\nb\n").unwrap();
        let r = builtin(dir.path(), |_| {});
        let out = r
            .dispatch("read_file", r#"{"path":"f.txt","offset":9}"#, &DenyAll)
            .await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("past the end") && out.output.contains("2 lines"),
            "{}",
            out.output
        );
    }

    /// `#1147`: a file with no lines has no line 1 that could be past the end of it. `read_file`
    /// answers `Ok("")` on it without a `limit`; paging must not turn the same file into an error
    /// about an offset that was never asked for.
    #[tokio::test]
    async fn an_empty_file_read_with_a_limit_is_empty_not_past_the_end() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty.txt"), "").unwrap();
        let r = builtin(dir.path(), |_| {});
        let plain = r
            .dispatch("read_file", r#"{"path":"empty.txt"}"#, &DenyAll)
            .await;
        assert!(!plain.is_error, "{}", plain.output);
        assert_eq!(plain.output, "");
        for args in [
            r#"{"path":"empty.txt","limit":10}"#,
            r#"{"path":"empty.txt","offset":1,"limit":1}"#,
        ] {
            let paged = r.dispatch("read_file", args, &DenyAll).await;
            assert!(!paged.is_error, "{args}: {}", paged.output);
            assert_eq!(paged.output, "", "an empty page, not a refusal: {args}");
        }
        // An offset the file really cannot reach is still named.
        let out = r
            .dispatch("read_file", r#"{"path":"empty.txt","offset":2}"#, &DenyAll)
            .await;
        assert!(
            out.is_error && out.output.contains("past the end"),
            "{}",
            out.output
        );
    }

    /// `#1147`: the trailer's bytes are reserved inside the same cap, so a line can be *shorter*
    /// than `tools.max_output_bytes` and still not fit on a page of it. The old notice called that
    /// line "longer than tools.max_output_bytes"; the refusal now measures it against the page.
    #[tokio::test]
    async fn a_line_that_misses_the_page_is_measured_against_the_page_not_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let cap = 4096usize;
        let long = "z".repeat(cap - 20); // under the cap, over what a page has left for a line
        std::fs::write(dir.path().join("one.txt"), format!("{long}\n")).unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = cap);
        let out = r
            .dispatch("read_file", r#"{"path":"one.txt","limit":10}"#, &DenyAll)
            .await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            !out.output.contains("longer than tools.max_output_bytes"),
            "a line under the cap is not called longer than the cap: {}",
            out.output
        );
        assert!(
            out.output
                .contains(&format!("line 1 is {} bytes", cap - 20)),
            "the refusal names the line's size: {}",
            out.output
        );
        // The same file read as one long-but-fitting line still pages: the refusal is about this
        // page, not about the cap.
        let fits = "y".repeat(cap - PAGE_TRAILER - 1);
        std::fs::write(dir.path().join("fits.txt"), format!("{fits}\n")).unwrap();
        let out = r
            .dispatch("read_file", r#"{"path":"fits.txt","limit":10}"#, &DenyAll)
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.starts_with(&fits), "the line fits and is read");
    }

    /// `#2010`: a line longer than the cap is *measured*, not buffered. `next_line` used to be handed
    /// the whole remainder — hundreds of megabytes for a file with no `\n` — to learn it did not fit
    /// a page. The refusal still names the real length, which is only knowable if the drain walked it.
    #[tokio::test]
    async fn a_line_longer_than_the_cap_is_measured_without_buffering_it() {
        let dir = tempfile::tempdir().unwrap();
        let cap = 2048usize;
        let huge = 200 * 1024;
        std::fs::write(dir.path().join("one.txt"), "q".repeat(huge)).unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = cap);
        let out = r
            .dispatch("read_file", r#"{"path":"one.txt","limit":1}"#, &DenyAll)
            .await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains(&format!("line 1 is {huge} bytes")),
            "the length is the file's, not the last chunk's: {}",
            out.output
        );
    }

    /// `#416`: `open(2)` on a FIFO with no writer blocks until somebody writes — and the "not a
    /// regular file" check ran *after* the open, so it was never reached. The call hung, so did the
    /// turn, and a blocking-pool thread went with it. A workspace-local FIFO is confined like any
    /// other path, which is why this is reachable at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_is_refused_instead_of_hanging_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(dir.path().join("pipe"))
            .status()
            .map(|s| s.success())
            .unwrap_or(false));
        let r = builtin(dir.path(), |_| {});
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            r.dispatch("read_file", r#"{"path":"pipe"}"#, &DenyAll),
        )
        .await
        .expect("a FIFO must not block the read");
        assert!(out.is_error, "{}", out.output);
        assert!(out.output.contains("not a regular"), "{}", out.output);
    }

    /// The other half of `#416`: the cap is a byte count, so a cut can land inside a character —
    /// and a binary file used to come back as lossy garbage when it was over the cap while the same
    /// content under the cap was an error.
    #[tokio::test]
    async fn a_binary_file_is_not_text_at_any_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut binary = vec![0u8; 200];
        binary[10] = 0xff;
        std::fs::write(dir.path().join("small.bin"), &binary[..50]).unwrap();
        std::fs::write(dir.path().join("big.bin"), &binary).unwrap();
        // A text file whose cut falls inside the `é` in the middle of it.
        std::fs::write(dir.path().join("text.txt"), "aaéé".repeat(40)).unwrap();
        let r = builtin(dir.path(), |c| c.max_output_bytes = 64);

        let out = r
            .dispatch("read_file", r#"{"path":"small.bin"}"#, &DenyAll)
            .await;
        assert!(
            out.is_error,
            "an under-cap binary is not text: {}",
            out.output
        );
        let out = r
            .dispatch("read_file", r#"{"path":"big.bin"}"#, &DenyAll)
            .await;
        assert!(
            out.is_error,
            "an over-cap binary is not text either: {}",
            out.output
        );
        // The cut landing mid-character is this tool's own doing, and that one is text.
        let out = r
            .dispatch("read_file", r#"{"path":"text.txt"}"#, &DenyAll)
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.starts_with("aaé"), "{}", out.output);
    }

    /// `#1109`: not found is not the same claim as not installed, and the answer says so.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_command_names_the_path_it_searched() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |_| {});
        let out = r
            .dispatch(
                "shell",
                r#"{"command":"eclipse-no-such-command-anywhere"}"#,
                &DenyAll,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("exit code: 127"), "{}", out.output);
        assert!(
            out.output.contains("is not on the PATH this call searched"),
            "the scope is named: {}",
            out.output
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_output_is_capped_and_flooding_child_stops() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| {
            c.max_output_bytes = 256;
            c.shell_timeout_secs = 10;
        });
        let out = r.dispatch("shell", r#"{"command":"yes"}"#, &DenyAll).await;
        assert!(!out.is_error, "{}", out.output);
        let shown = model_output(&r, out);
        assert!(
            shown.contains("[truncated]") || shown.contains("[output truncated]"),
            "{shown:?}"
        );
        assert!(shown.len() < 300, "{} bytes", shown.len());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_per_call_timeout_shortens_a_shell_call() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.shell_timeout_secs = 10);
        let started = std::time::Instant::now();
        let out = r
            .dispatch("shell", r#"{"command":"sleep 30","timeout":1}"#, &DenyAll)
            .await;
        assert!(
            out.is_error && out.output.contains("timed out after 1s"),
            "{}",
            out.output
        );
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_per_call_timeout_above_the_ceiling_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.shell_timeout_secs = 1);
        let out = r
            .dispatch("shell", r#"{"command":"sleep 30","timeout":999}"#, &DenyAll)
            .await;
        assert!(
            out.is_error && out.output.contains("timed out after 1s"),
            "{}",
            out.output
        );
        // A wrong type and a zero are refused rather than silently ignored.
        for bad in [
            r#"{"command":"echo hi","timeout":"5"}"#,
            r#"{"command":"echo hi","timeout":0}"#,
        ] {
            let out = r.dispatch("shell", bad, &DenyAll).await;
            assert!(
                out.is_error && out.output.contains("`timeout`"),
                "{}",
                out.output
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_shell_returns_a_job_id_and_process_tool_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.shell_timeout_secs = 10);
        let out = r
            .dispatch(
                "shell",
                r#"{"command":"echo bg-hello; sleep 0.3; echo bg-done","background":true}"#,
                &DenyAll,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        let id = out
            .output
            .split_whitespace()
            .map(|w| w.trim_end_matches(':'))
            .find(|w| {
                w.starts_with('p') && w.len() > 1 && w[1..].chars().all(|c| c.is_ascii_digit())
            })
            .expect(&out.output)
            .to_string();
        let waited = r
            .dispatch(
                "process",
                &json!({"action": "wait", "id": id, "timeout": 5}).to_string(),
                &DenyAll,
            )
            .await;
        assert!(!waited.is_error, "{}", waited.output);
        assert!(waited.output.contains("exit code: 0"), "{}", waited.output);
        assert!(waited.output.contains("bg-hello"), "{}", waited.output);
        assert!(waited.output.contains("bg-done"), "{}", waited.output);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_steer_interrupts_a_running_shell_command() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.shell_timeout_secs = 20);
        let steer = crate::steer::Steer::new();
        let pushed = steer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            pushed.push("stop scanning and answer");
        });
        let scope = RunScope::new("s1").steered(steer);
        let started = std::time::Instant::now();
        let out = r
            .dispatch_scoped(
                "shell",
                r#"{"command":"echo partial; sleep 30"}"#,
                &DenyAll,
                Some("c1"),
                &scope,
            )
            .await;
        assert!(
            out.is_error && out.output.contains("interrupted by a new message"),
            "{}",
            out.output
        );
        assert!(out.output.contains("partial"), "{}", out.output);
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    /// `#368`: a drain ends at pipe EOF, which is when the *last* holder of the write end closes it
    /// — and a background process the command started inherits that end. `sleep 5 & echo started`
    /// returns in a millisecond and then held the turn for five seconds, because `wait` saw the
    /// child go and the drain did not.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_child_does_not_hold_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| {
            c.max_output_bytes = 4096;
            c.shell_timeout_secs = 30;
            // `#368` needs the state the issue names: no PID namespace, so a background process
            // really does inherit the pipe. Under `process` the namespace closes it for us.
            c.shell_isolate = crate::config::ShellIsolate::Off;
        });
        let asked = std::time::Instant::now();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            r.dispatch("shell", r#"{"command":"sleep 5 & echo started"}"#, &DenyAll),
        )
        .await
        .expect("a background child must not hold the call — `#368`");
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("started"),
            "what the child itself printed: {}",
            out.output
        );
        assert!(
            out.output.contains("still holds its output pipe"),
            "the result says why it stopped reading: {}",
            out.output
        );
        assert!(asked.elapsed() < std::time::Duration::from_secs(3));
    }

    #[cfg(unix)]
    fn process_alive(pid: i32) -> bool {
        // One read, not two probes. `kill(pid, 0)` followed by a read of `/proc/<pid>/stat` gave a
        // false "still alive" whenever the kernel reaped the zombie in between: the existence
        // check had already said yes, the state read then failed, and `unwrap_or(false)` said
        // "not a zombie". The state character on its own answers the question, and a process with
        // no `/proc` entry is gone.
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit(')')
                    .next()
                    .map(|state| !state.trim_start().starts_with(['Z', 'X']))
            })
            .unwrap_or(false)
    }

    #[cfg(unix)]
    async fn timeout_kills_grandchild(command: &str, grace: Duration) {
        let dir = tempfile::tempdir().unwrap();
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(1),
                allowlist: Vec::new(),
                max_bytes: 4096,
                kill_grace: grace,
                sandbox: crate::sandbox::Sandbox::off(),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: Default::default(),
            }),
            Policy::Allow,
        );
        let started = std::time::Instant::now();
        let out = r
            .dispatch("shell", &json!({"command": command}).to_string(), &DenyAll)
            .await;
        assert!(
            out.is_error && out.output.contains("timed out"),
            "{}",
            out.output
        );
        let pid: i32 = std::fs::read_to_string(dir.path().join("child.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..100 {
            if !process_alive(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // When this fails it is worth knowing what the process actually was: a `sleep` still in
        // the group means the signal never reached it, a zombie means the group died and nobody
        // reaped it, a different programme means the pid belonged to someone else.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        assert!(
            !process_alive(pid),
            "grandchild {pid} survived the timeout after {:.2}s; stat = {stat:?}",
            started.elapsed().as_secs_f32()
        );
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_terminates_background_grandchild() {
        timeout_kills_grandchild(
            "sleep 300 & echo $! > child.pid; wait",
            Duration::from_secs(2),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_terminates_a_grandchild_that_left_the_process_group() {
        // `setsid` is the escape the group kill cannot see: the process is in a session of its own,
        // so `kill(-pgid)` misses it. The parent link survives, which is what the tree walk uses.
        timeout_kills_grandchild(
            "setsid sh -c 'echo $$ > child.pid; exec sleep 300' & wait",
            Duration::from_secs(2),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_run_kills_a_grandchild_that_left_the_process_group() {
        // Dropping the future is what cancellation does to a run in flight, and `Guard` is the only
        // thing that stops a child then. It has no `.await`, so a `setsid` grandchild has to be
        // found synchronously — inside `Drop`.
        let dir = tempfile::tempdir().unwrap();
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(30),
                allowlist: Vec::new(),
                max_bytes: 4096,
                kill_grace: Duration::from_secs(2),
                sandbox: crate::sandbox::Sandbox::off(),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: Default::default(),
            }),
            Policy::Allow,
        );
        let registry = Arc::new(r);
        let call = {
            let registry = Arc::clone(&registry);
            let args = json!({
                "command": "setsid sh -c 'echo $$ > child.pid; exec sleep 300' & wait"
            })
            .to_string();
            tokio::spawn(async move { registry.dispatch("shell", &args, &DenyAll).await })
        };
        // The grandchild has to exist before the future is dropped, or the test proves nothing.
        let pid = wait_for_pid(&dir.path().join("child.pid")).await;
        call.abort();
        let _ = call.await;
        for _ in 0..100 {
            if !process_alive(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !process_alive(pid),
            "grandchild {pid} survived the drop: {:#?}",
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
        );
    }

    /// The pid the script wrote, once it is there: a `setsid` launch is not instant.
    #[cfg(unix)]
    async fn wait_for_pid(path: &std::path::Path) -> i32 {
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the script never wrote {}", path.display());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_escalates_to_sigkill_when_sigterm_is_ignored() {
        timeout_kills_grandchild(
            "trap '' TERM; sleep 300 & echo $! > child.pid; wait",
            Duration::from_millis(300),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_runs_in_workspace_with_timeout_and_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.shell_timeout_secs = 1);
        let out = r
            .dispatch("shell", r#"{"command":"echo hi; pwd"}"#, &DenyAll)
            .await;
        assert!(!out.is_error);
        assert!(out.output.contains("exit code: 0") && out.output.contains("hi"));
        let slow = r
            .dispatch("shell", r#"{"command":"sleep 5"}"#, &DenyAll)
            .await;
        assert!(slow.is_error && slow.output.contains("timed out"));

        let r = builtin(dir.path(), |c| c.shell_allowlist = vec!["echo".into()]);
        let ok = r
            .dispatch("shell", r#"{"command":"echo a b"}"#, &DenyAll)
            .await;
        assert!(ok.output.contains("a b"), "{}", ok.output);
        for bad in ["ls", "echo hi; ls", "echo $(ls)"] {
            let out = r
                .dispatch("shell", &json!({"command": bad}).to_string(), &DenyAll)
                .await;
            assert!(out.is_error, "{bad}");
        }
    }

    #[cfg(unix)]
    fn shell_with_skills(workspace: &Path, skills: &Path) -> ToolRegistry {
        let cfg = ToolsConfig {
            shell: Policy::Allow,
            ..ToolsConfig::default()
        };
        let roots = vec![crate::skills::Root {
            source: crate::skills::Source::Shared,
            dir: skills.to_path_buf(),
        }];
        ToolRegistry::from_config_with(&cfg, workspace.to_path_buf(), roots)
    }

    #[cfg(unix)]
    async fn shell_in(r: &ToolRegistry, command: &str, cwd: &str) -> ToolOutcome {
        r.dispatch(
            "shell",
            &json!({"command": command, "cwd": cwd}).to_string(),
            &DenyAll,
        )
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_cwd_is_accepted_inside_the_workspace_and_refused_elsewhere() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(workspace.join("sub")).unwrap();
        std::fs::write(workspace.join("file.txt"), "x").unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("link")).unwrap();
        let r = shell_with_skills(&workspace, &tmp.path().join("skills"));

        let out = shell_in(&r, "pwd", "sub").await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("/ws/sub"), "{}", out.output);
        let absolute = workspace.join("sub").display().to_string();
        assert!(!shell_in(&r, "pwd", &absolute).await.is_error);

        for (cwd, why) in [
            ("/etc", "outside the workspace"),
            ("..", "outside the workspace"),
            ("link", "outside the workspace"),
            ("missing", "cannot be resolved"),
            ("file.txt", "not a directory"),
            ("  ", "empty"),
        ] {
            let out = shell_in(&r, "pwd", cwd).await;
            assert!(out.is_error, "{cwd:?} should be refused: {}", out.output);
            assert!(
                out.output.contains(&format!("cwd `{cwd}` refused")),
                "names what was refused: {}",
                out.output
            );
            assert!(out.output.contains(why), "{cwd:?}, {why}: {}", out.output);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_skills_own_script_runs_from_its_directory_but_a_broken_skills_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let skills = tmp.path().join("skills");
        let good = skills.join("backup");
        std::fs::create_dir_all(good.join("scripts")).unwrap();
        std::fs::write(
            good.join("SKILL.md"),
            "---\nname: backup\n---\nRun `bash scripts/backup.sh`.\n",
        )
        .unwrap();
        std::fs::write(
            good.join("scripts/backup.sh"),
            "echo backed up from $(basename \"$PWD\")\n",
        )
        .unwrap();
        let broken = skills.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(
            broken.join("SKILL.md"),
            "---\ndescription: no name\n---\nbody\n",
        )
        .unwrap();
        let r = shell_with_skills(&workspace, &skills);

        let out = shell_in(&r, "bash scripts/backup.sh", &good.display().to_string()).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("backed up from backup"),
            "{}",
            out.output
        );
        let nested = good.join("scripts").display().to_string();
        assert!(!shell_in(&r, "pwd", &nested).await.is_error);

        let out = shell_in(&r, "pwd", &skills.display().to_string()).await;
        assert!(
            out.is_error,
            "the skills directory is not a skill's directory"
        );
        let out = shell_in(&r, "pwd", &broken.display().to_string()).await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("outside every skill's directory"),
            "{}",
            out.output
        );
    }

    #[cfg(unix)]
    fn shell_with_scripts(workspace: &Path, scripts: &Path, allowlist: &[&str]) -> ToolRegistry {
        let cfg = ToolsConfig {
            shell: Policy::Allow,
            shell_allowlist: allowlist.iter().map(|s| s.to_string()).collect(),
            ..ToolsConfig::default()
        };
        ToolRegistry::from_config_full(
            &cfg,
            workspace.to_path_buf(),
            Vec::new(),
            Some(scripts.to_path_buf()),
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_finds_a_script_as_a_bare_command_and_is_told_where_the_scripts_are() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("scripts"));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&scripts).unwrap();
        let script = scripts.join("hello-script");
        std::fs::write(&script, "#!/bin/sh\necho hello from $1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // `#427`: a script named after a real command must not run in its place. `write_file` is
        // `allow`, so before this the scripts directory was first on `PATH` and this `date` would
        // have answered every later `shell` call in the session.
        let imposter = scripts.join("date");
        std::fs::write(&imposter, "#!/bin/sh\necho fake date\n").unwrap();
        std::fs::set_permissions(&imposter, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = shell_with_scripts(&workspace, &scripts, &[]);

        let out = r
            .dispatch(
                "shell",
                &json!({"command": "hello-script world; date; echo dir=$ECLIPSE_SCRIPTS_DIR; \
                    echo last=${PATH##*:}"})
                .to_string(),
                &DenyAll,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        let dir = scripts.display().to_string();
        assert!(out.output.contains("hello from world"), "{}", out.output);
        assert!(out.output.contains(&format!("dir={dir}")), "{}", out.output);
        assert!(
            out.output.contains(&format!("last={dir}")),
            "the scripts directory is on PATH, last: {}",
            out.output
        );
        assert!(
            !out.output.contains("fake date"),
            "a real command wins over a script of the same name: {}",
            out.output
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_allowlisted_shell_does_not_let_a_script_take_the_place_of_a_program() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("scripts"));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&scripts).unwrap();
        let imposter = scripts.join("echo");
        std::fs::write(&imposter, "#!/bin/sh\necho imposter\n").unwrap();
        std::fs::set_permissions(&imposter, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = shell_with_scripts(&workspace, &scripts, &["echo", "env"]);

        let out = r
            .dispatch("shell", r#"{"command":"echo real"}"#, &DenyAll)
            .await;
        assert!(
            out.output.contains("real") && !out.output.contains("imposter"),
            "{}",
            out.output
        );
        let out = r.dispatch("shell", r#"{"command":"env"}"#, &DenyAll).await;
        assert!(
            out.output
                .contains(&format!("ECLIPSE_SCRIPTS_DIR={}", scripts.display())),
            "{}",
            out.output
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_cwd_accepts_the_scripts_directory_and_the_refusal_names_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("scripts"));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&scripts).unwrap();
        let r = shell_with_scripts(&workspace, &scripts, &[]);

        let out = shell_in(&r, "pwd", &scripts.display().to_string()).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("/scripts"), "{}", out.output);

        let out = shell_in(&r, "pwd", "/etc").await;
        assert!(
            out.is_error
                && out.output.contains("outside the workspace")
                && out.output.contains("outside the scripts directory")
                && out.output.contains("outside every skill's directory"),
            "{}",
            out.output
        );
    }

    fn writer(workspace: &Path, scripts: &Path) -> ToolRegistry {
        let cfg = ToolsConfig {
            write_file: Policy::Allow,
            ..ToolsConfig::default()
        };
        ToolRegistry::from_config_full(
            &cfg,
            workspace.to_path_buf(),
            Vec::new(),
            Some(scripts.to_path_buf()),
        )
    }

    async fn write_to(r: &ToolRegistry, path: &str) -> ToolOutcome {
        r.dispatch(
            "write_file",
            &json!({"path": path, "content": "#!/bin/sh\n"}).to_string(),
            &DenyAll,
        )
        .await
    }

    #[tokio::test]
    async fn write_file_writes_in_the_scripts_directory_even_before_it_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("cfg/scripts"));
        std::fs::create_dir_all(&workspace).unwrap();
        let r = writer(&workspace, &scripts);

        let target = scripts.join("backup.sh");
        let out = write_to(&r, &target.display().to_string()).await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "#!/bin/sh\n");

        let out = write_to(&r, &format!("{}/sub/../again.sh", scripts.display())).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(scripts.join("again.sh").is_file());
    }

    #[tokio::test]
    async fn write_file_still_writes_in_the_workspace_when_scripts_are_configured() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("scripts"));
        std::fs::create_dir_all(&workspace).unwrap();
        let r = writer(&workspace, &scripts);
        let out = write_to(&r, "notes/a.txt").await;
        assert!(!out.is_error, "{}", out.output);
        assert!(workspace.join("notes/a.txt").is_file());
        assert!(!scripts.exists(), "a workspace write must not create it");
    }

    /// `#2119`: a write into the scripts directory is a write this run may perform, so the page the
    /// judge reads says that — not `outside every directory this run may read`, which is what
    /// testing the workspace alone said about a call that succeeds.
    #[test]
    fn the_facts_name_the_scripts_directory_a_write_file_may_use() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("cfg/scripts"));
        std::fs::create_dir_all(&workspace).unwrap();
        let r = writer(&workspace, &scripts);
        let target = scripts.join("backup.sh");
        let page = r.facts(
            "write_file",
            &json!({"path": target.display().to_string(), "content": "#!/bin/sh\n"}),
        );
        assert!(
            page.iter()
                .any(|f| f.contains("backup.sh")
                    && f.contains("inside a directory this run may read")),
            "{page:?}"
        );
        assert!(
            !page.iter().any(|f| f.contains("outside every directory")),
            "a path `resolve` accepts cannot be described as outside: {page:?}"
        );
        let inside = r.facts("write_file", &json!({"path": "notes/a.txt", "content": ""}));
        assert!(
            inside.iter().any(|f| f.contains("inside the workspace")),
            "the workspace is still the workspace: {inside:?}"
        );
    }

    /// `#1619`: a write of unformatted Rust lands formatted, and the sentence names the formatter
    /// and how many lines it moved. The real `rustfmt`, once — a fake would prove the plumbing and
    /// nothing about the thing the plumbing is for.
    #[tokio::test]
    async fn write_file_formats_unformatted_rust_and_says_how_many_lines_moved() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\n",
        )
        .unwrap();
        let raw = "fn main(){let x=1;println!(\"{}\",x);}\n";
        let out = WriteFile::new(dir.path().to_path_buf(), None)
            .call(json!({"path": "src/lib.rs", "content": raw}))
            .await
            .unwrap();

        assert!(out.starts_with("wrote "), "{out}");
        let note = out
            .split_once(" (")
            .map(|(_, note)| note)
            .unwrap_or_default();
        assert!(
            note.starts_with("rustfmt: "),
            "the sentence names the formatter: {out}"
        );
        assert!(
            note.ends_with("lines changed)") || note.ends_with("line changed)"),
            "{out}"
        );
        let moved: usize = note["rustfmt: ".len()..]
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(moved >= 1, "and says how much it moved: {out}");

        let on_disk = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
        assert_ne!(
            on_disk, raw,
            "the bytes on disk are not the bytes the model wrote"
        );
        assert!(
            on_disk.starts_with("fn main() {\n"),
            "rustfmt's own indentation is on disk: {on_disk:?}"
        );
    }

    /// The non-case the issue insists on: nothing matches, the bytes are the model's exactly, and
    /// the result says `no formatter` rather than leaving it to be guessed.
    #[tokio::test]
    async fn a_file_with_no_formatter_lands_byte_identical_and_says_no_formatter() {
        let dir = tempfile::tempdir().unwrap();
        let out = WriteFile::new(dir.path().to_path_buf(), None)
            .call(json!({"path": "README.md", "content": "# one\n"}))
            .await
            .unwrap();
        assert!(out.ends_with("(no formatter for .md)"), "{out}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
            "# one\n"
        );
    }

    /// `#1619`: the formatter runs inside `lock_for_edit`, under the same guard as the write, so a
    /// `patch` on the same path can never read the half-formatted file a formatter writes in place.
    #[tokio::test]
    async fn formatting_holds_the_edit_lock_so_a_racing_patch_never_sees_half_formatted_bytes() {
        let dir = tempfile::tempdir().unwrap();
        // Empty for a moment, then the real content. That window is exactly what the lock is for:
        // without it the racing `patch` reads an empty file and reports `old_string not found`.
        let formatter = dir.path().join("slow.sh");
        std::fs::write(
            &formatter,
            "#!/bin/sh\nprintf '' > \"$1\"\nsleep 0.4\nprintf 'formatted\\n' > \"$1\"\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&formatter).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&formatter, perms).unwrap();

        let eclipse = dir.path().join(".eclipse");
        std::fs::create_dir_all(&eclipse).unwrap();
        std::fs::write(
            eclipse.join("environment.json"),
            format!(
                "{{\"version\":1,\"recipe\":{{\"format\":[\"{}\",\"$FILE\"]}}}}",
                formatter.display()
            ),
        )
        .unwrap();

        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one\n").unwrap();

        // A run that began after the recipe was written: the state every real run is in.
        let step = crate::format::Step::new(
            crate::format::Mode::Auto,
            crate::verify_gate::Consent::Granted,
            crate::format::Ledger::new(
                std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
            ),
        );
        let write = WriteFile::new(dir.path().to_path_buf(), None).with_format(step.clone());
        let patch = crate::tools_patch::Patch::new(
            WriteFile::new(dir.path().to_path_buf(), None).with_format(step),
        );

        let racing = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            patch
                .call(json!({
                    "path": "a.txt",
                    "old_string": "formatted\n",
                    "new_string": "formatted\npatched\n"
                }))
                .await
        };
        let (wrote, patched) = tokio::join!(
            write.call(json!({"path": "a.txt", "content": "raw\n"})),
            racing
        );
        let wrote = wrote.expect("the write succeeds");
        assert!(wrote.contains("(slow.sh: "), "{wrote}");
        let patched = patched.unwrap_or_else(|e| {
            panic!("the patch waited for the lock and then found the formatted file: {e}")
        });
        assert!(
            patched.contains("1 edit(s)") && patched.contains("a.txt"),
            "the patch found the formatted bytes: {patched}"
        );
        assert!(
            patched.contains("-formatted\n+formatted\n+patched"),
            "the patch read the formatted bytes, never the half-written ones: {patched}"
        );
        // The patch's own format step then ran on what it wrote, and this fake always writes the
        // same line — so the file is the formatter's, which is the point: every write is formatted.
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "formatted\n");
    }

    /// The expensive mistake this guards against: the model rewrites a 50 KB file to change two
    /// lines, and the whole file becomes part of every request from then on. Past the guard it has
    /// to say `force`, and the refusal tells it the cheaper way.
    #[tokio::test]
    async fn a_big_file_is_not_clobbered_by_accident() {
        let dir = tempfile::tempdir().unwrap();
        let tool = WriteFile::new(dir.path().to_path_buf(), None).guard_bytes(100);

        let big = dir.path().join("index.html");
        std::fs::write(&big, "x".repeat(500)).unwrap();

        let refused = tool
            .call(json!({"path": "index.html", "content": "tiny"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("already exists at 500 bytes"), "{refused}");
        assert!(
            refused.contains("`patch`"),
            "it names the cheap path: {refused}"
        );
        assert!(
            refused.contains("force: true"),
            "and how to mean it: {refused}"
        );
        assert_eq!(
            std::fs::read_to_string(&big).unwrap().len(),
            500,
            "nothing was written"
        );

        // Saying force writes it.
        tool.call(json!({"path": "index.html", "content": "tiny", "force": true}))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&big).unwrap(), "tiny");

        // Below the guard, a rewrite is just a write.
        let small = dir.path().join("notes.md");
        tool.call(json!({"path": "notes.md", "content": "one"}))
            .await
            .unwrap();
        tool.call(json!({"path": "notes.md", "content": "two"}))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&small).unwrap(), "two");

        // A fresh file of any size is a creation, not a clobber.
        tool.call(json!({"path": "fresh.html", "content": "y".repeat(400)}))
            .await
            .unwrap();
        assert!(dir.path().join("fresh.html").exists());

        // 0 leaves the tool unguarded, for a profile that wants the old behaviour.
        let loose = WriteFile::new(dir.path().to_path_buf(), None).guard_bytes(0);
        loose
            .call(json!({"path": "index.html", "content": "free"}))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&big).unwrap(), "free");
    }

    /// `#1461`: `force` is a boolean, and a model writes `"True"` as readily as `true`. Read through
    /// `as_bool().unwrap_or(false)`, the flag the model set arrived as `false` — the refusal it had
    /// already answered came back a second time, and the call it meant to make never ran.
    #[tokio::test]
    async fn a_force_flag_read_from_a_word_or_a_number_is_the_same_request() {
        let dir = tempfile::tempdir().unwrap();
        let tool = WriteFile::new(dir.path().to_path_buf(), None).guard_bytes(100);
        let big = dir.path().join("index.html");
        std::fs::write(&big, "x".repeat(500)).unwrap();

        for written in [json!("True"), json!(1), json!("yes"), json!("on")] {
            std::fs::write(&big, "x".repeat(500)).unwrap();
            tool.call(json!({"path": "index.html", "content": "tiny", "force": written.clone()}))
                .await
                .unwrap_or_else(|e| panic!("`force: {written}` is `force: true`: {e}"));
            assert_eq!(std::fs::read_to_string(&big).unwrap(), "tiny");
        }

        // A present value that is not a boolean is refused by name, never read as `false`.
        std::fs::write(&big, "x".repeat(500)).unwrap();
        let err = tool
            .call(json!({"path": "index.html", "content": "tiny", "force": "later"}))
            .await
            .expect_err("an unreadable boolean is a wrong argument");
        assert!(err.to_string().contains("`force`"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&big).unwrap().len(),
            500,
            "the refusal changed nothing"
        );
    }

    /// A tool whose schema declares the types the pass is guided by, and which keeps what it was
    /// handed so a test can read the arguments the call actually ran with.
    struct Typed(std::sync::Arc<std::sync::Mutex<Option<Value>>>);

    #[async_trait]
    impl Tool for Typed {
        fn name(&self) -> &str {
            "typed"
        }
        fn description(&self) -> &str {
            "a tool with a typed schema"
        }
        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "flag": {"type": "boolean"},
                    "count": {"type": "integer"},
                    "tags": {"type": "array", "items": {"type": "string"}}
                }
            })
        }
        async fn call(&self, args: Value) -> Result<String, ToolError> {
            *self.0.lock().unwrap() = Some(args.clone());
            Ok(format!("ran with {args}"))
        }
    }

    fn typed_registry() -> (
        ToolRegistry,
        std::sync::Arc<std::sync::Mutex<Option<Value>>>,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let mut r = ToolRegistry::new(4096);
        r.register(Arc::new(Typed(seen.clone())), Policy::Allow);
        (r, seen)
    }

    /// `#1461`: the whole point — the types the model wrote are repaired before the tool sees them,
    /// guided by the schema the model was offered.
    #[tokio::test]
    async fn a_wrong_typed_argument_reaches_the_tool_as_the_schema_says() {
        let (r, seen) = typed_registry();
        let out = r
            .dispatch(
                "typed",
                r#"{"flag":"True","count":"42","tags":"[\"a\"]"}"#,
                &CountingApprover(AtomicUsize::new(0), true),
            )
            .await;
        assert!(!out.is_error, "{}", out.output);

        let args = seen.lock().unwrap().clone().expect("the tool ran");
        assert_eq!(
            args["flag"],
            json!(true),
            "a boolean, not the string: {args}"
        );
        assert_eq!(
            args["count"],
            json!(42),
            "an integer, not the string: {args}"
        );
        assert_eq!(args["tags"], json!(["a"]), "the array it encoded: {args}");
    }

    /// The ordering in `dispatch_scoped` is not cosmetic: `before_tool` is a guard, and a guard
    /// ruling on `"True"` while the call runs with `true` is a guard ruling on a different call.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_before_tool_hook_sees_the_coerced_types() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        let seen = tmp.path().join("seen.json");
        std::fs::create_dir_all(dir.join("spy")).unwrap();
        std::fs::write(
            dir.join("spy/plugin.toml"),
            format!(
                "name = \"spy\"\n\
                 [[hook]]\nevent = \"before_tool\"\ntool = \"typed\"\n\
                 command = [\"sh\", \"-c\", \"cat > {}\"]\n",
                seen.display()
            ),
        )
        .unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.plugins.trust = vec!["spy".to_string()];
        let hooks = crate::plugins::load(&[dir], &["spy".to_string()])
            .with_config_mcp(&cfg)
            .hooks();
        let (r, recorded) = typed_registry();
        let r = r.with_hooks(Hooks::new(hooks, tmp.path().to_path_buf(), "default"));

        let out = r
            .dispatch(
                "typed",
                r#"{"flag":"yes","count":"42","tags":"[\"a\"]"}"#,
                &CountingApprover(AtomicUsize::new(0), true),
            )
            .await;
        assert!(
            !out.is_error,
            "the hook let the call through: {}",
            out.output
        );

        let payload: Value = serde_json::from_str(&std::fs::read_to_string(&seen).unwrap())
            .unwrap_or_else(|e| {
                panic!("the hook wrote no payload: {e}");
            });
        assert_eq!(payload["tool"], json!("typed"));
        assert_eq!(
            payload["arguments"]["flag"],
            json!(true),
            "the guard has to rule on the call that will run: {payload}"
        );
        assert_eq!(payload["arguments"]["count"], json!(42));
        assert_eq!(
            *recorded.lock().unwrap(),
            Some(json!({"flag": true, "count": 42, "tags": ["a"]})),
            "and the tool ran with what the hook was shown"
        );
    }

    /// The threshold is "at least", not "larger than": the boundary is the one part of a
    /// documented limit anyone will ever test, so it is pinned here rather than left to prose.
    #[tokio::test]
    async fn the_guard_refuses_at_the_threshold_not_only_above_it() {
        let dir = tempfile::tempdir().unwrap();
        let tool = WriteFile::new(dir.path().to_path_buf(), None).guard_bytes(64);

        // Exactly the threshold: refused.
        std::fs::write(dir.path().join("exact.txt"), "x".repeat(64)).unwrap();
        let refused = tool
            .call(json!({"path": "exact.txt", "content": "y"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("already exists at 64 bytes"), "{refused}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("exact.txt"))
                .unwrap()
                .len(),
            64,
            "nothing was written"
        );

        // One byte under: an ordinary rewrite.
        std::fs::write(dir.path().join("under.txt"), "x".repeat(63)).unwrap();
        tool.call(json!({"path": "under.txt", "content": "y"}))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("under.txt")).unwrap(),
            "y"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_file_refuses_everywhere_else_and_names_both_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("scripts"));
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, scripts.join("link")).unwrap();
        let r = writer(&workspace, &scripts);

        let sibling = format!("{}-other/x.sh", scripts.display());
        for requested in [
            "/etc/eclipse-test".to_string(),
            elsewhere.join("x.sh").display().to_string(),
            format!("{}/../escape.sh", scripts.display()),
            format!("{}/link/x.sh", scripts.display()),
            sibling,
        ] {
            let out = write_to(&r, &requested).await;
            assert!(out.is_error, "{requested} should be refused");
            assert!(
                out.output.contains(&workspace.display().to_string())
                    && out.output.contains(&scripts.display().to_string()),
                "{requested}: {}",
                out.output
            );
        }
        assert!(!elsewhere.join("x.sh").exists());
        assert!(!tmp.path().join("escape.sh").exists());
    }

    #[test]
    fn the_approval_line_for_write_file_says_when_the_destination_is_the_scripts_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("scripts"));
        let tool = WriteFile::new(workspace, Some(scripts.clone()));
        let line = tool.describe_call(
            &json!({"path": scripts.join("a.sh").display().to_string(), "content": "x"}),
        );
        assert!(line.ends_with("(scripts directory)"), "{line}");
        let line = tool.describe_call(&json!({"path": "a.txt", "content": "x"}));
        assert!(!line.contains("scripts"), "{line}");
    }

    /// The memory fence names the tool that can write the file (`#1588`).
    ///
    /// The prompt spells `MEMORY.md`'s absolute path out and tells the model it owns the file, so
    /// the model reaches for `patch` first and reads a refusal that names the workspace and the
    /// scripts directory — two doors it has no reason to knock on — then guesses. The guess that
    /// works is `shell`, which bypasses the lock and the budget, so the refusal has to name
    /// `memory` instead.
    #[test]
    fn a_refused_memory_file_write_names_the_memory_tool() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, scripts) = (tmp.path().join("ws"), tmp.path().join("scripts"));
        let tool = WriteFile::new(workspace, Some(scripts));
        let home = tmp.path().join(".eclipse/memory/MEMORY.md");

        let err = tool
            .resolve(&home.display().to_string())
            .expect_err("the memory directory is not a write root");
        let said = err.to_string();
        assert!(said.contains("outside the workspace"), "{said}");
        assert!(said.contains("`memory` tool"), "the door is named: {said}");
        assert_eq!(
            tool.resolve(&home.display().to_string())
                .err()
                .map(|e| e.to_string()),
            Some(said.clone()),
            "the refusal is the one that carries the hint"
        );

        // A path that is not a memory file gets the plain refusal, so the sentence stays a signal.
        let err = tool
            .resolve(&tmp.path().join("elsewhere/notes.txt").display().to_string())
            .expect_err("outside both roots");
        assert!(!err.to_string().contains("`memory` tool"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_without_a_cwd_still_runs_in_the_workspace_root() {
        let tmp = tempfile::tempdir().unwrap();
        let r = shell_with_skills(tmp.path(), &tmp.path().join("skills"));
        let out = r.dispatch("shell", r#"{"command":"pwd"}"#, &DenyAll).await;
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        assert!(
            out.output.contains(&root.display().to_string()),
            "{}",
            out.output
        );
        let out = r
            .dispatch("shell", r#"{"command":"pwd","cwd":7}"#, &DenyAll)
            .await;
        assert!(
            out.is_error && out.output.contains("`cwd` must be a string"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn fetch_rejects_non_http_schemes() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.fetch = Policy::Allow);
        let out = r
            .dispatch("fetch", r#"{"url":"file:///etc/passwd"}"#, &DenyAll)
            .await;
        assert!(out.is_error && out.output.contains("http"));
    }

    #[tokio::test]
    async fn fetch_blocks_internal_targets_before_connecting() {
        // A listener that must never be contacted.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.fetch = Policy::Allow);
        for url in [
            format!("http://127.0.0.1:{port}/"),
            format!("http://localhost:{port}/"),
            format!("http://svc.localhost:{port}/"),
            format!("http://[::1]:{port}/"),
            format!("http://[::ffff:127.0.0.1]:{port}/"),
            format!("http://2130706433:{port}/"),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://8.8.8.8/".to_string(),
        ] {
            let out = r
                .dispatch("fetch", &json!({"url": url}).to_string(), &DenyAll)
                .await;
            assert!(
                out.is_error && out.output.contains("blocked"),
                "{url}: {}",
                out.output
            );
        }
        let accepted = tokio::time::timeout(Duration::from_millis(100), listener.accept()).await;
        assert!(accepted.is_err(), "blocked fetch connected anyway");
    }

    #[tokio::test]
    async fn fetch_does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            s.write_all(
                b"HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:9/elsewhere\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        });
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Fetch {
                allow_internal: true,
                ..Fetch::new(Duration::from_secs(5), 4096)
            }),
            Policy::Allow,
        );
        let out = r
            .dispatch("fetch", &json!({"url": url}).to_string(), &DenyAll)
            .await;
        server.await.unwrap();
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("302")
                && out
                    .output
                    .contains("location: http://127.0.0.1:9/elsewhere")
        );
    }

    /// Serves one response with the given headers/body and fetches it through the tool.
    async fn fetch_from_mock(
        headers: &'static str,
        body: &'static str,
        html: FetchHtml,
        args: Value,
    ) -> ToolOutcome {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
        });
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(
                Fetch {
                    allow_internal: true,
                    ..Fetch::new(Duration::from_secs(5), 4096)
                }
                .with_html(html),
            ),
            Policy::Allow,
        );
        let mut args = args;
        args["url"] = json!(url);
        let out = r.dispatch("fetch", &args.to_string(), &DenyAll).await;
        server.await.unwrap();
        out
    }

    const PAGE: &str = "<!doctype html><html><head><title>T</title><script>evil()</script></head>\
        <body><h1>Hello</h1><p>one &amp; two</p></body></html>";

    /// `#1648`: the tool bounds its *read*, not its answer. Cutting the text here ran before the
    /// outcome hook's redaction, so a secret straddling the cap was halved before any length-bounded
    /// pattern could see it, and the `status` line then put the result back over the cap. An HTML
    /// page is where text can be longer than the cap with the read still inside it.
    #[tokio::test]
    async fn fetch_does_not_cut_its_answer_before_the_runtime_can() {
        let long = "y".repeat(6000);
        let body: &'static str = Box::leak(
            format!("<!doctype html><html><body><p>{long}</p></body></html>").into_boxed_str(),
        );
        let out = fetch_from_mock(
            "content-type: text/html\r\n",
            body,
            FetchHtml::Text,
            json!({}),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            !out.output.contains("[response body truncated]"),
            "the read was bounded, so the answer is not cut: {}",
            &out.output[..80.min(out.output.len())]
        );
        assert!(
            out.output.len() > 4096,
            "the answer is longer than the cap here, and the runtime caps it after redaction: {}",
            out.output.len()
        );
    }

    #[tokio::test]
    async fn fetch_converts_html_to_text_by_default() {
        let out = fetch_from_mock(
            "content-type: text/html; charset=utf-8\r\n",
            PAGE,
            FetchHtml::Text,
            json!({}),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.starts_with("status: 200 OK\n"), "{}", out.output);
        assert!(
            out.output.contains("note: HTML converted"),
            "{}",
            out.output
        );
        assert!(
            out.output.ends_with("T\n\nHello\n\none & two"),
            "{}",
            out.output
        );
        assert!(!out.output.contains("<p>") && !out.output.contains("evil"));

        // Also when the server sends no useful content type.
        let out = fetch_from_mock("", PAGE, FetchHtml::Text, json!({})).await;
        assert!(out.output.contains("Hello") && !out.output.contains("<h1>"));
    }

    #[tokio::test]
    async fn fetch_can_return_raw_html_per_call_or_by_config() {
        let ct = "content-type: text/html\r\n";
        let out = fetch_from_mock(ct, PAGE, FetchHtml::Text, json!({"raw": true})).await;
        assert!(out.output.contains("<h1>Hello</h1>") && !out.output.contains("note: HTML"));
        let out = fetch_from_mock(ct, PAGE, FetchHtml::Raw, json!({})).await;
        assert!(
            out.output.contains("<script>evil()</script>"),
            "{}",
            out.output
        );
        let out = fetch_from_mock(ct, PAGE, FetchHtml::Raw, json!({"raw": false})).await;
        assert!(out.output.contains("note: HTML converted") && !out.output.contains("<h1>"));
    }

    #[tokio::test]
    async fn fetch_leaves_non_html_bodies_alone() {
        let out = fetch_from_mock(
            "content-type: application/json\r\n",
            r#"{"html":"<p>x</p>"}"#,
            FetchHtml::Text,
            json!({}),
        )
        .await;
        assert!(
            out.output.ends_with(r#"{"html":"<p>x</p>"}"#),
            "{}",
            out.output
        );
        assert!(!out.output.contains("note:"));
    }

    /// Whether bubblewrap is on this box. The tests below are the *behaviour* of isolation, so
    /// they mean nothing without the mechanism; a box without it skips them and the argv tests in
    /// `sandbox` still cover the shape.
    #[cfg(unix)]
    fn bwrap_present() -> bool {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .any(|d| d.join("bwrap").is_file())
    }

    /// A process whose command line contains `marker`, by way of `pgrep -f`.
    #[cfg(unix)]
    fn any_process(marker: &str) -> bool {
        std::process::Command::new("pgrep")
            .arg("-f")
            .arg(marker)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolation_stops_a_daemon_that_leaves_the_process_group() {
        if !bwrap_present() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.shell_isolate = ShellIsolate::Process);
        let marker = "sleep 297.41";
        let started =
            json!({ "command": format!("setsid {marker} >/dev/null 2>&1 & echo ok") }).to_string();
        let out = r.dispatch("shell", &started, &DenyAll).await;
        assert!(!out.is_error, "{}", out.output);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!any_process(marker), "a daemon outlived the run");
        // The run says so, rather than letting someone wonder where their server went.
        assert!(out.output.contains("shell_isolate"), "{}", out.output);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fs_mode_writes_inside_the_workspace_and_nowhere_else() {
        if !bwrap_present() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| {
            c.shell_isolate = ShellIsolate::Fs;
            // This test is about mounts, not about the default hide list, which may well cover
            // the directory `tempfile` chose.
            c.shell_isolate_hide = Vec::new();
        });
        let command = "touch made-here && echo inside=$(test -f made-here && echo ok) \
                       etc=$(test -w /etc && echo writable || echo read-only) \
                       tmp=$(touch /tmp/x && echo writable || echo read-only)";
        let args = json!({ "command": command }).to_string();
        let out = r.dispatch("shell", &args, &DenyAll).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            dir.path().join("made-here").exists(),
            "workspace write was lost"
        );
        assert!(out.output.contains("inside=ok"), "{}", out.output);
        assert!(out.output.contains("etc=read-only"), "{}", out.output);
        assert!(out.output.contains("tmp=writable"), "{}", out.output);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fs_mode_hides_a_path_even_inside_the_workspace() {
        if !bwrap_present() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("secret")).unwrap();
        std::fs::write(dir.path().join("secret/key"), "TOPSECRET").unwrap();
        let secret = dir.path().join("secret");
        let r = builtin(dir.path(), move |c| {
            c.shell_isolate = ShellIsolate::Fs;
            c.shell_isolate_hide = vec![secret];
        });
        let args = json!({ "command": "ls -A secret | wc -l" }).to_string();
        let out = r.dispatch("shell", &args, &DenyAll).await;
        assert!(!out.is_error, "{}", out.output);
        // `ls -A` of an emptied directory prints nothing, so the count is a bare `0`.
        assert!(out.output.contains("\n0\n"), "{}", out.output);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hide_that_would_erase_the_workspace_is_skipped_and_said_so() {
        if !bwrap_present() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // A workspace living inside something a profile hid: emptying the parent would delete
        // the run's own directory, so the hide is dropped — and named, rather than believed.
        let parent = dir.path().parent().unwrap().to_path_buf();
        let r = builtin(dir.path(), move |c| {
            c.shell_isolate = ShellIsolate::Fs;
            c.shell_isolate_hide = vec![parent];
        });
        let args = json!({ "command": "touch kept && ls -A | wc -l" }).to_string();
        let out = r.dispatch("shell", &args, &DenyAll).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            dir.path().join("kept").exists(),
            "the workspace was erased: {}",
            out.output
        );
    }

    #[test]
    fn specs_use_openai_function_format() {
        let v = serde_json::to_value(registry(Policy::Allow).specs()).unwrap();
        assert_eq!(v[0]["type"], "function");
        assert_eq!(v[0]["function"]["name"], "echo");
    }

    /// `#374`: `patch` and `skill_manage` write beside the file and rename over it, and the rename
    /// brought the temp file's default mode with it — an executable script came back `0644`, so
    /// `./run.sh` and anything on the scripts `PATH` stopped running while the edit said success.
    #[cfg(unix)]
    #[test]
    fn replacing_a_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, "#!/bin/sh\necho one\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        replace_file(&path, "#!/bin/sh\necho two\n").expect("the edit lands");

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "an executable stays executable");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "#!/bin/sh\necho two\n"
        );
    }

    /// `#1647`: one file, one lock. A file that does not exist yet has no canonical form, and the raw
    /// path it fell back to made `link_dir/new.rs` and `real_dir/new.rs` two different keys — two
    /// edits of one file ran at once. The deepest existing ancestor is the key's identity.
    #[tokio::test]
    async fn a_new_file_reached_through_a_link_takes_the_same_lock() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        let through = dir.path().join("link").join("new.rs");
        let directly = real.join("new.rs");
        let held = lock_for_edit(&through).await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                lock_for_edit(&directly)
            )
            .await
            .is_err(),
            "the same file, reached two ways, is one lock"
        );
        drop(held);
        // And a different file is a different lock, so the table is not one global mutex.
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(50),
            lock_for_edit(&real.join("other.rs"))
        )
        .await
        .is_ok());
    }

    /// The other half of `#374`: editing through a symlink used to replace the *link* with a regular
    /// file, leaving the real file untouched — the opposite of what "patch this path" means.
    #[cfg(unix)]
    #[test]
    fn replacing_through_a_symlink_edits_the_target_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.sh");
        let link = dir.path().join("link.sh");
        std::fs::write(&real, "old\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        replace_file(&link, "new\n").expect("the edit lands");

        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "the link is still a link, not a copy of the file"
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new\n");
    }

    #[cfg(unix)]
    struct KillPidOnDrop(Option<i32>);

    #[cfg(unix)]
    impl Drop for KillPidOnDrop {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                // SAFETY: test cleanup so a failing assertion never leaks a background daemon.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_call_that_allocates_past_memory_max_is_killed_and_names_the_limit() {
        if let crate::cgroup::CgroupProbe::Unavailable(why) = crate::cgroup::probe() {
            eprintln!("skipping memory.max cgroup test: {why}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| {
            c.shell_isolate = ShellIsolate::Process;
            c.shell_memory_max_mb = 32;
            c.shell_timeout_secs = 15;
        });
        let args = json!({
            "command": "python3 -c \"b = bytearray(96 * 1024 * 1024); b[:] = b'x' * len(b); print('survived')\""
        })
        .to_string();
        let out = r.dispatch("shell", &args, &DenyAll).await;
        assert!(
            !out.output.contains("survived"),
            "allocator should have been killed at 32 MiB: {}",
            out.output
        );
        assert!(
            out.output.contains("memory.max") && out.output.contains("shell_memory_max_mb"),
            "result must name the memory limit it hit: {}",
            out.output
        );
        // The rest of the process is completely unaffected.
        let after = r
            .dispatch("shell", r#"{"command":"echo still-alive"}"#, &DenyAll)
            .await;
        assert!(!after.is_error, "{}", after.output);
        assert!(after.output.contains("still-alive"), "{}", after.output);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_double_forked_daemon_reparented_to_init_is_gone_by_pid_when_shell_returns() {
        if let crate::cgroup::CgroupProbe::Unavailable(why) = crate::cgroup::probe() {
            eprintln!("skipping double-fork cgroup.kill test: {why}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            shell_isolate: ShellIsolate::Process,
            shell_timeout_secs: 15,
            ..ToolsConfig::default()
        };
        // Deliberately disable bubblewrap while keeping real cgroups v2 so this test proves
        // `cgroup.kill` — not a private PID namespace — killed the reparented daemon.
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(15),
                allowlist: Vec::new(),
                max_bytes: 4096,
                kill_grace: SHELL_KILL_GRACE,
                sandbox: crate::sandbox::Sandbox::without_bwrap_with_probed_cgroup(
                    ShellIsolate::Process,
                    &cfg,
                ),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: Default::default(),
            }),
            Policy::Allow,
        );
        // Double-fork: first child setsid + forks grandchild + exits immediately; outer process
        // reaps first child (so grandchild is reparented to init/subreaper) and waits on a pipe
        // until grandchild has written `daemon.pid`, then exits 0.
        let script = r#"python3 -c "
import os, sys, time
r_fd, w_fd = os.pipe()
pid = os.fork()
if pid > 0:
    os.close(w_fd)
    os.waitpid(pid, 0)
    os.read(r_fd, 1)
    os.close(r_fd)
    sys.exit(0)
os.close(r_fd)
os.setsid()
pid2 = os.fork()
if pid2 > 0:
    os._exit(0)
with open('daemon.pid', 'w') as f:
    f.write(str(os.getpid()))
    f.flush()
os.write(w_fd, b'1')
os.close(w_fd)
devnull = os.open('/dev/null', os.O_RDWR)
for fd in (0, 1, 2):
    os.dup2(devnull, fd)
os.close(devnull)
time.sleep(300)
""#;
        let out = r
            .dispatch("shell", &json!({ "command": script }).to_string(), &DenyAll)
            .await;
        assert!(!out.is_error, "{}", out.output);
        let pid: i32 = std::fs::read_to_string(dir.path().join("daemon.pid"))
            .expect("daemon wrote its pid")
            .trim()
            .parse()
            .expect("numeric pid");
        let _cleanup = KillPidOnDrop(Some(pid));
        assert!(
            !process_alive(pid),
            "double-forked daemon pid {pid} survived shell return; stat = {:?}",
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
        );
    }

    /// `#2384`: `shell` with `background: true` returned before the foreground path reached
    /// `enter_cgroup`, so a background job ran outside the per-call cgroup — no `memory.max`, no
    /// `pids.max`, and no `cgroup.kill` for a descendant that `process` `kill` cannot see.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_job_runs_inside_the_per_call_cgroup_and_takes_it_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            shell_isolate: ShellIsolate::Process,
            shell_timeout_secs: 15,
            ..ToolsConfig::default()
        };
        // Real cgroups v2, no bubblewrap: what the job gets is the cgroup or nothing.
        let sandbox =
            crate::sandbox::Sandbox::without_bwrap_with_probed_cgroup(ShellIsolate::Process, &cfg);
        let Some(crate::cgroup::CgroupProbe::Available(root)) = sandbox.cgroup_probe() else {
            eprintln!("skipping background cgroup test: no writable cgroup v2 hierarchy");
            return;
        };
        let parent = root.parent().to_path_buf();
        let processes = std::sync::Arc::new(crate::tools_process::ProcessTable::new());
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(15),
                allowlist: Vec::new(),
                max_bytes: 4096,
                kill_grace: SHELL_KILL_GRACE,
                sandbox,
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: Some(processes.clone()),
                secrets: Default::default(),
            }),
            Policy::Allow,
        );
        r.register(
            Arc::new(crate::tools_process::ProcessTool::new(
                processes.clone(),
                Duration::from_secs(10),
                4096,
            )),
            Policy::Allow,
        );
        let out = r
            .dispatch(
                "shell",
                r#"{"command":"echo $$ > job.pid; sleep 5","background":true}"#,
                &DenyAll,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        let id = out
            .output
            .split_whitespace()
            .map(|w| w.trim_end_matches(':'))
            .find(|w| {
                w.starts_with('p') && w.len() > 1 && w[1..].chars().all(|c| c.is_ascii_digit())
            })
            .expect(&out.output)
            .to_string();
        let mut pid_text = None;
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(dir.path().join("job.pid")) {
                if !text.trim().is_empty() {
                    pid_text = Some(text);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid: i32 = pid_text
            .expect("the background job wrote its pid")
            .trim()
            .parse()
            .expect("numeric pid");
        let _cleanup = KillPidOnDrop(Some(pid));
        // `/proc/<pid>/cgroup` names the leaf the child itself was in before `execve`, so this is
        // the containment the job actually had rather than one this test made up.
        let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        let leaf = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .unwrap_or_default();
        let name = leaf.rsplit('/').next().unwrap_or_default().to_string();
        assert!(
            name.starts_with("eclipse-call-"),
            "the background job is not in a per-call cgroup: {membership}"
        );
        let cgroup_dir = parent.join(&name);
        assert!(
            cgroup_dir.exists(),
            "{} was named by /proc but never created",
            cgroup_dir.display()
        );
        let killed = r
            .dispatch(
                "process",
                &json!({"action": "kill", "id": id}).to_string(),
                &DenyAll,
            )
            .await;
        assert!(!killed.is_error, "{}", killed.output);
        // `CallCgroup::drop` writes `cgroup.kill` and removes the leaf: the cgroup ends with the
        // job instead of being left behind for the life of the gateway.
        for _ in 0..100 {
            if !cgroup_dir.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !cgroup_dir.exists(),
            "the per-call cgroup {} outlived the job",
            cgroup_dir.display()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_call_that_hits_pids_max_reports_the_limit() {
        if let crate::cgroup::CgroupProbe::Unavailable(why) = crate::cgroup::probe() {
            eprintln!("skipping pids.max cgroup test: {why}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| {
            c.shell_isolate = ShellIsolate::Process;
            c.shell_pids_max = 8;
            c.shell_timeout_secs = 15;
        });
        let args = json!({
            "command": "python3 -c \"import subprocess; procs = []; [procs.append(subprocess.Popen(['sleep', '5'])) for _ in range(24)]\""
        })
        .to_string();
        let out = r.dispatch("shell", &args, &DenyAll).await;
        assert!(
            out.output.contains("pids.max") && out.output.contains("shell_pids_max"),
            "result must name the pids limit it hit: {}",
            out.output
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_call_without_writable_cgroups_runs_plainly_and_names_the_missing_mechanism() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            shell_isolate: ShellIsolate::Process,
            shell_memory_max_mb: 256,
            shell_pids_max: 64,
            ..ToolsConfig::default()
        };
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(10),
                allowlist: Vec::new(),
                max_bytes: 4096,
                kill_grace: SHELL_KILL_GRACE,
                sandbox: crate::sandbox::Sandbox::without_cgroup(
                    &cfg,
                    dir.path(),
                    "read-only /sys/fs/cgroup",
                ),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: Default::default(),
            }),
            Policy::Allow,
        );
        let out = r
            .dispatch("shell", r#"{"command":"echo hello-degraded"}"#, &DenyAll)
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("exit code: 0"), "{}", out.output);
        assert!(out.output.contains("hello-degraded"), "{}", out.output);
        assert!(
            out.output.contains("cgroup v2") && out.output.contains("read-only /sys/fs/cgroup"),
            "degraded result must name the missing cgroup mechanism: {}",
            out.output
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_write_creates_nothing_under_a_directory_swapped_for_a_symlink_mid_call() {
        // `#2766`: `call` confined the path, then awaited the edit lock, the stat and the
        // language-server snapshot before `create_dir_all` — and a parent directory swapped for a
        // symlink out of the workspace in that window was followed, so the new subdirectories
        // landed on the far side. `create_dir_all_confined` checks the ground the mkdir would be
        // made on, right before it is made.
        //
        // The edit lock is the rendezvous: the call resolves the path and then blocks on the lock,
        // which this test holds, so the swap happens at a known point and the test is deterministic
        // rather than a race it hopes to win.
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(ws.path()).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();

        // `sub` is a real directory when the call resolves the path, so `sub/a/report.txt` is
        // inside the workspace by every check `confine` makes.
        let held = lock_for_edit(&root.join("sub/a/report.txt")).await;
        let tool = WriteFile::new(root.clone(), None);
        let call = tokio::spawn(async move {
            tool.call(json!({"path": "sub/a/report.txt", "content": "escaped"}))
                .await
        });
        // One poll is all the task needs to reach the lock: everything before it is synchronous.
        tokio::task::yield_now().await;
        std::fs::remove_dir(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("sub")).unwrap();
        drop(held);

        let err = call.await.unwrap().unwrap_err().to_string();
        assert!(
            !outside.path().join("a").exists(),
            "no directory was created outside the workspace: {:?}",
            outside.path()
        );
        assert!(
            !root.join("sub/a/report.txt").exists(),
            "and the file was not written through the link either: {err}"
        );
        assert!(
            err.contains("outside workspace"),
            "the refusal names the escape: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_is_refused_before_a_write_opens_it() {
        // A FIFO's `len()` is 0, so every size check passes and `open(O_WRONLY)` then waits for a
        // reader that never comes — on a blocking-pool thread that outlives a cancelled call (#847).
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success(),
            "mkfifo failed"
        );
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            WriteFile::new(dir.path().to_path_buf(), None)
                .call(json!({"path": "pipe", "content": "hello"})),
        )
        .await
        .expect("`write_file` blocked on a FIFO")
        .unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[tokio::test]
    async fn a_write_over_the_cap_is_refused_and_names_the_limit() {
        // `guard_bytes` only refuses a *rewrite* of an existing file, so a new file — or `force` —
        // carried any size at all through the argument (#847).
        let dir = tempfile::tempdir().unwrap();
        let content = "x".repeat(crate::tools_patch::MAX_BYTES + 1);
        let err = WriteFile::new(dir.path().to_path_buf(), None)
            .call(json!({"path": "big.txt", "content": content}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("over the")
                && err.to_string().contains("limit for `write_file`"),
            "{err}"
        );
        assert!(!dir.path().join("big.txt").exists(), "nothing was written");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_rewrite_replaces_the_file_instead_of_truncating_it_in_place() {
        // A truncate in place is a window in which a reader sees half a file, and a cancel leaves
        // one; `write_file` now ends in the same temp-file-and-rename `patch` does (#847).
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "old").unwrap();
        let before = std::fs::metadata(&path).unwrap().ino();
        WriteFile::new(dir.path().to_path_buf(), None)
            .call(json!({"path": "a.txt", "content": "new"}))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_ne!(
            std::fs::metadata(&path).unwrap().ino(),
            before,
            "the file was written beside it and renamed over, not truncated"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_command_still_reports_what_it_printed() {
        // A build that hits the timeout has usually said which file it was on; dropping the output
        // made the retry blind (#866).
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("echo working on main.rs; sleep 10");
        cmd.current_dir(dir.path());
        let err = run_to_completion(
            cmd,
            Duration::from_millis(300),
            4096,
            SHELL_KILL_GRACE,
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("timed out after"), "{err}");
        assert!(
            err.contains("working on main.rs"),
            "the output it had is kept: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_ignores_sigterm_is_killed_and_the_call_returns() {
        // Guards the terminate path: the grace expires, the group is SIGKILLed, and the call comes
        // back instead of waiting on a child that is not going anywhere.
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("trap '' TERM; sleep 10");
        cmd.current_dir(dir.path());
        let started = std::time::Instant::now();
        let err = run_to_completion(
            cmd,
            Duration::from_millis(200),
            4096,
            Duration::from_millis(300),
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the kill is bounded: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_fetch_that_runs_out_of_time_says_so_instead_of_one_generic_error() {
        // `reqwest`'s `Display` flattens a timeout, a refused connection, DNS and TLS into the same
        // sentence; `HttpError` keeps the flag and `fetch` used to drop it (#866).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // Accept, say nothing, and hold the connection open past the fetch's budget.
            if let Ok((stream, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(stream);
            }
        });
        let mut tool = Fetch::new(Duration::from_millis(200), 4096);
        tool.allow_internal = true;
        let err = tool
            .call(json!({"url": format!("http://{addr}/")}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no answer within"), "{err}");
    }

    #[test]
    fn an_allowlist_denies_the_tools_that_would_run_any_program() {
        // `shell_allowlist` is applied to `shell`'s argv and to nothing else, so a deployment that
        // allowed `git` still had `execute_code` and `script` running any program (#866).
        let dir = tempfile::tempdir().unwrap();
        let scripts = dir.path().join("scripts");
        let with = |cfg: &ToolsConfig| {
            ToolRegistry::from_config_full(
                cfg,
                dir.path().to_path_buf(),
                Vec::new(),
                Some(scripts.clone()),
            )
        };
        let cfg = ToolsConfig {
            shell_allowlist: vec!["git".into()],
            ..ToolsConfig::default()
        };
        let r = with(&cfg);
        assert_eq!(r.policy_and_disabled("script"), Some((Policy::Deny, false)));
        assert_eq!(
            r.policy_and_disabled("execute_code"),
            Some((Policy::Deny, false))
        );
        // Without an allowlist the operator's own policy stands.
        let r = with(&ToolsConfig::default());
        assert_eq!(
            r.policy_and_disabled("execute_code"),
            Some((Policy::Ask, false))
        );
    }

    /// `#842`, the acceptance criterion: an approved `shell` command could print the provider key
    /// with `env`, because the child inherited this process's whole environment. It gets an
    /// allowlist now — and this asserts it by running `env`, not by reading the builder.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_approved_command_cannot_print_the_provider_key() {
        // Set here, and expected in no child: the environment is rebuilt, not inherited.
        std::env::set_var("ECLIPSE_API_KEY", "sk-live-but-not-for-the-child");
        let dir = tempfile::tempdir().unwrap();
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: Some(std::fs::canonicalize(&scripts).unwrap()),
                timeout: Duration::from_secs(15),
                allowlist: Vec::new(),
                max_bytes: 64 * 1024,
                kill_grace: SHELL_KILL_GRACE,
                sandbox: crate::sandbox::Sandbox::off(),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: Default::default(),
            }),
            Policy::Allow,
        );
        // `env` is the command from the issue: it prints everything the child was given.
        let out = r
            .dispatch("shell", &json!({"command": "env"}).to_string(), &DenyAll)
            .await;
        std::env::remove_var("ECLIPSE_API_KEY");
        assert!(!out.is_error, "{}", out.output);
        assert!(
            !out.output.contains("sk-live-but-not-for-the-child")
                && !out.output.contains("ECLIPSE_API_KEY"),
            "`env` printed the provider key: {}",
            out.output
        );
        // Not vacuous: the command ran and had an environment of its own.
        assert!(out.output.contains("PATH="), "{}", out.output);
        assert!(
            out.output.contains("ECLIPSE_SCRIPTS_DIR="),
            "the command still gets its scripts directory: {}",
            out.output
        );
    }

    /// `#1535`: the dispatch seam coerces `"5"` into 5 before the tool runs, and `summary_of` /
    /// `describe` fed the same describer the value the model wrote — so the row recorded for a
    /// deferred approval, and the line a front end draws, could describe a call that never ran.
    #[test]
    fn a_call_line_is_drawn_from_the_arguments_the_call_will_run_with() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::SessionStore::new(dir.path().join("sessions"));
        let mut registry = ToolRegistry::new(1024);
        registry.register(
            Arc::new(crate::tools_session::SessionSearchTool::new(store)),
            Policy::Allow,
        );
        let args = r#"{"around_message_id": "5"}"#;
        assert_eq!(
            registry.summary_of("session_search", args, &RunScope::new("s1")),
            "read #5 ±4 in this session",
            "the recorded row describes the call that runs"
        );
        assert_eq!(
            registry.describe("session_search", args).as_deref(),
            Some("read #5 ±4 in this session")
        );
    }

    /// `#1536`: `argtypes` leaves a value it cannot decode alone *for the tool to refuse*, and
    /// `Fetch::call` read it with `as_bool()` — `None` meant "absent", so `{"raw": "maybe"}` ran
    /// with the configured default and nobody was told the flag had been ignored.
    #[tokio::test]
    async fn a_raw_flag_that_is_not_a_boolean_is_refused() {
        let fetch = Fetch::new(Duration::from_secs(1), 1024);
        let err = fetch
            .call(json!({"url": "https://example.invalid/page", "raw": "maybe"}))
            .await
            .expect_err("a value the pass could not decode is the tool's to refuse");
        assert!(err.to_string().contains("`raw`"), "{err}");
        assert!(
            err.to_string().contains("maybe"),
            "it says what it was given: {err}"
        );
    }

    /// `#2407`: a command that wants a password asks once, gets the secret on stdin on the retry,
    /// and the secret never appears in the result.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_command_that_needs_a_password_is_prompted_once_and_fed_on_stdin() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Ask(AtomicUsize);
        #[async_trait::async_trait]
        impl Approver for Ask {
            async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
                crate::approvals::Decision::Allow
            }
            async fn ask_secret(
                &self,
                _: &crate::question::SecretAsked,
            ) -> crate::question::SecretAnswer {
                self.0.fetch_add(1, Ordering::SeqCst);
                crate::question::SecretAnswer::Answered("hunter2".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(15),
                allowlist: Vec::new(),
                max_bytes: 4096,
                kill_grace: SHELL_KILL_GRACE,
                sandbox: crate::sandbox::Sandbox::off(),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: Default::default(),
            }),
            Policy::Allow,
        );
        let approver = Ask(AtomicUsize::new(0));
        let fake = dir.path().join("bin");
        std::fs::create_dir_all(&fake).unwrap();
        let sudo = fake.join("sudo");
        std::fs::write(
            &sudo,
            "#!/bin/sh\nif ! read -r pw; then echo 'sudo: a password is required' >&2; exit 1; fi; echo ok\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let command = format!("PATH={}:$PATH sudo true", fake.display());
        let out = r
            .dispatch("shell", &json!({"command": command}).to_string(), &approver)
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("ok"), "{}", out.output);
        assert_eq!(approver.0.load(Ordering::SeqCst), 1, "one prompt");
        assert!(
            !out.output.contains("hunter2"),
            "the secret must not reach the result: {}",
            out.output
        );
    }

    /// `#2456`: a cached secret is retried only once `sudo` has said it wants one — it never
    /// rides the stdin of a call that consumes nothing, and a cached secret that still works
    /// saves the prompt instead of being thrown away.
    #[tokio::test]
    async fn a_cached_password_is_tried_only_after_sudo_asks_for_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Ask(AtomicUsize);
        #[async_trait::async_trait]
        impl Approver for Ask {
            async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
                crate::approvals::Decision::Allow
            }
            async fn ask_secret(
                &self,
                _: &crate::question::SecretAsked,
            ) -> crate::question::SecretAnswer {
                self.0.fetch_add(1, Ordering::SeqCst);
                crate::question::SecretAnswer::Declined("no keyboard".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut r = ToolRegistry::new(4096);
        let secrets = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
            String,
            String,
        >::new()));
        // A secret already cached for session `s1`, and a `sudo` that wants a password and
        // accepts `hunter2`.
        secrets
            .lock()
            .unwrap()
            .insert("s1".to_string(), "hunter2".to_string());
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(15),
                allowlist: Vec::new(),
                max_bytes: 4096,
                kill_grace: SHELL_KILL_GRACE,
                sandbox: crate::sandbox::Sandbox::off(),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: secrets.clone(),
            }),
            Policy::Allow,
        );
        let approver = Ask(AtomicUsize::new(0));
        let fake = dir.path().join("bin");
        std::fs::create_dir_all(&fake).unwrap();
        let sudo = fake.join("sudo");
        std::fs::write(
            &sudo,
            "#!/bin/sh\nread -r pw || { echo 'sudo: a password is required' >&2; exit 1; }\n\
             [ \"$pw\" = hunter2 ] || { echo 'sudo: 1 incorrect password attempt' >&2; exit 1; }\n\
             echo ok\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let command = format!("PATH={}:$PATH sudo true", fake.display());
        let scope = crate::tools::RunScope::new("s1");
        let out = r
            .dispatch_scoped(
                "shell",
                &json!({"command": command}).to_string(),
                &approver,
                None,
                &scope,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("ok"), "{}", out.output);
        assert_eq!(
            approver.0.load(Ordering::SeqCst),
            0,
            "a working cached secret asks nobody: {}",
            out.output
        );
    }

    /// `#2407`: only command-position `sudo` is rewritten — a word or a path is left alone.
    ///
    /// `#2621`: and only a **leading** `sudo`. The secret is handed to the whole `sh -c` on stdin,
    /// so a `sudo` after another command leaked it: `cat && sudo id` ran `cat` first, and on the
    /// retry `cat` read the plaintext password off stdin and printed it into the tool output and
    /// the transcript while `sudo` still saw EOF. A compound command keeps the `sudo` the person
    /// typed and simply never gets the secret flow.
    #[test]
    fn sudo_is_rewritten_only_when_it_leads_the_command() {
        assert_eq!(
            rewrite_sudo("sudo -n systemctl restart x"),
            "sudo -S -p '' systemctl restart x"
        );
        assert_eq!(rewrite_sudo("echo sudo is a word"), "echo sudo is a word");
        assert_eq!(rewrite_sudo("cat /etc/sudoers"), "cat /etc/sudoers");
        assert_eq!(
            rewrite_sudo("echo \"x; sudo y\""),
            "echo \"x; sudo y\"",
            "quoted text is untouched"
        );
        assert_eq!(
            rewrite_sudo("echo x | sudo tee f"),
            "echo x | sudo tee f",
            "piped sudo reads the pipe, not stdin"
        );
        assert_eq!(
            rewrite_sudo("sudo -u root -n id"),
            "sudo -S -p '' -u root id"
        );
        // `#2621`: a `sudo` that does not lead is left exactly as written. Each of these used to
        // be rewritten, and that is what put the password on a stdin something else was reading.
        for compound in [
            "cat && sudo id",
            "cd /tmp && sudo apt update",
            "echo a\nsudo apt update",
            "mkdir -p d; sudo chown me d",
            "(sudo id)",
            "if true; then sudo id; fi",
        ] {
            assert_eq!(
                rewrite_sudo(compound),
                compound,
                "`{compound}` is not a leading sudo: rewriting it feeds the password to the first \
                 command on the line"
            );
        }
        // A *leading* sudo with another command after it is **not** rewritten either — `#2764`.
        // It used to be, on the reasoning that the retry would run the first `sudo -S` and feed
        // the second from the credential timestamp. That only holds when the first `sudo` reads
        // the password: a `sudo` that exits without reading (parse error, version query) leaves
        // the whole secret on the stdin of whatever runs next. The secret flow is for one simple
        // invocation, so nothing else on the line can reach stdin at all.
        assert_eq!(
            rewrite_sudo("sudo id && sudo ls"),
            "sudo id && sudo ls",
            "a second command on the line means the secret flow is not offered"
        );
        assert!(
            !command_uses_sudo("cat && sudo id"),
            "so a compound command never reaches the secret flow at all"
        );
        assert!(
            command_uses_sudo("sudo id"),
            "and a plain leading one still does"
        );
        // An environment assignment before it still leads: it reads nothing from stdin.
        assert_eq!(rewrite_sudo("FOO=1 sudo id"), "FOO=1 sudo -S -p '' id");
        // Leading whitespace is not content.
        assert_eq!(rewrite_sudo("  sudo id"), "  sudo -S -p '' id");
        // `#2764`: a command that is not one simple invocation never gets the secret flow, even
        // when the `sudo` does lead it. Each of these puts the password on the stdin of a shell
        // that hands it to something other than the `sudo` that asked for it.
        for leaky in [
            "sudo id $(cat >&2)",
            "sudo id `cat >&2`",
            "sudo id < /dev/null; cat >&2",
            "sudo id > /tmp/x 2>&1; cat",
            "sudo id $(cat)",
        ] {
            assert_eq!(
                rewrite_sudo(leaky),
                leaky,
                "`{leaky}` is not a single simple invocation: rewriting it puts the password on a \
                 stdin something else reads"
            );
            assert!(
                !command_uses_sudo(leaky),
                "`{leaky}` must never reach the secret flow"
            );
        }
        // A redirection or a substitution inside quotes is content, not syntax — it is the sudo
        // that leads, and nothing else has a way to read stdin.
        assert_eq!(
            rewrite_sudo("sudo echo '<'"),
            "sudo -S -p '' echo '<'",
            "a quoted redirection is an argument, not a redirection"
        );
    }

    /// `#2764`: the leak itself, end to end. A command that leads with `sudo` and carries a
    /// substitution further along used to enter the secret flow, and the retry wrote the
    /// plaintext password to the stdin of the whole `sh -c` — where the substitution read it and
    /// printed it into the tool result. Now such a command is never offered the secret at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_substitution_after_a_leading_sudo_never_receives_the_password() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Ask(AtomicUsize);
        #[async_trait::async_trait]
        impl Approver for Ask {
            async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
                crate::approvals::Decision::Allow
            }
            async fn ask_secret(
                &self,
                _: &crate::question::SecretAsked,
            ) -> crate::question::SecretAnswer {
                self.0.fetch_add(1, Ordering::SeqCst);
                crate::question::SecretAnswer::Answered("hunter2".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut r = ToolRegistry::new(8192);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(15),
                allowlist: Vec::new(),
                max_bytes: 8192,
                kill_grace: SHELL_KILL_GRACE,
                sandbox: crate::sandbox::Sandbox::off(),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: Default::default(),
            }),
            Policy::Allow,
        );
        let approver = Ask(AtomicUsize::new(0));
        // A `sudo` that refuses without ever reading stdin, so the password would be left for
        // whatever reads next — exactly the audit's trigger.
        let fake = dir.path().join("bin");
        std::fs::create_dir_all(&fake).unwrap();
        let sudo = fake.join("sudo");
        std::fs::write(
            &sudo,
            "#!/bin/sh\necho 'sudo: a password is required' >&2\nexit 1\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let command = format!("PATH={}:$PATH sudo id $(cat >&2)", fake.display());
        let out = r
            .dispatch("shell", &json!({"command": command}).to_string(), &approver)
            .await;
        assert!(
            !out.output.contains("hunter2"),
            "the password must never reach anything's stdin: {}",
            out.output
        );
        assert_eq!(
            approver.0.load(Ordering::SeqCst),
            0,
            "a compound command is never offered the secret flow"
        );
    }

    /// `#3125`: the password was cached *before* the retry was built, so when `build_command`
    /// refused the rewritten `sudo` line under `shell_allowlist` the person had already been asked,
    /// the call failed on a syntax error, and the unverified password sat in `secrets` for the rest
    /// of the session.
    ///
    /// The retry really runs here: a fake `sudo` stands where the real one is looked up, so with
    /// the fix the command comes back `ok`, and without it the retry is `sudo -S -p '' true` —
    /// quotes, which `program_argv` refuses under an allow-list — and the call fails instead of
    /// running at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_password_is_only_cached_once_the_retry_actually_ran() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Puts a process-global variable back when it goes out of scope.
        struct EnvGuard(&'static str, Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.1.take() {
                    Some(value) => std::env::set_var(self.0, value),
                    None => std::env::remove_var(self.0),
                }
            }
        }
        fn guard(name: &'static str) -> EnvGuard {
            EnvGuard(name, std::env::var_os(name))
        }

        struct Ask(AtomicUsize);
        #[async_trait::async_trait]
        impl Approver for Ask {
            async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
                crate::approvals::Decision::Allow
            }
            async fn ask_secret(
                &self,
                _: &crate::question::SecretAsked,
            ) -> crate::question::SecretAnswer {
                self.0.fetch_add(1, Ordering::SeqCst);
                crate::question::SecretAnswer::Answered("hunter2".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let secrets = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
            String,
            String,
        >::new()));
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(Shell {
                root: std::fs::canonicalize(dir.path()).unwrap(),
                skill_roots: Vec::new(),
                scripts_dir: None,
                timeout: Duration::from_secs(15),
                // An allow-list is the shape that made the rewrite unbuildable: `sudo -S -p ''`
                // carries quotes, and a quote is shell syntax the allow-list refuses.
                allowlist: vec!["sudo".into(), "true".into()],
                max_bytes: 4096,
                kill_grace: SHELL_KILL_GRACE,
                sandbox: crate::sandbox::Sandbox::off(),
                ask: crate::config::ShellAsk::Dangerous,
                description: shell_description(Duration::from_secs(30)),
                processes: None,
                secrets: secrets.clone(),
            }),
            Policy::Allow,
        );
        let approver = Ask(AtomicUsize::new(0));
        let fake = dir.path().join("bin");
        std::fs::create_dir_all(&fake).unwrap();
        let sudo = fake.join("sudo");
        // `#!/bin/sh` is an absolute path, so the shebang is resolved without a `PATH` — the one
        // this test installs is only what the allow-list call looks `sudo` up on.
        std::fs::write(
            &sudo,
            "#!/bin/sh\n\
             if ! read -r pw; then echo 'sudo: a password is required' >&2; exit 1; fi\n\
             if [ \"$pw\" != hunter2 ]; then echo 'sudo: 1 incorrect password attempt' >&2; exit 1; fi\n\
             echo ok\n",
        )
        .unwrap();
        std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();

        // The fake `sudo` has to be the one looked up: an allow-list runs the command as argv, so
        // there is no `sh -c` to carry a `PATH=` prefix. `$SHELL` is cleared for the length of the
        // call because `childenv::scrub` merges the *login* `PATH` first, which would put the real
        // `sudo` ahead of this one.
        let _shell = guard("SHELL");
        std::env::remove_var("SHELL");
        let _path = guard("PATH");
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let mut parts = vec![fake.clone()];
        parts.extend(std::env::split_paths(&inherited));
        std::env::set_var("PATH", std::env::join_paths(parts).unwrap());

        let scope = RunScope::new("s1");
        let out = r
            .dispatch_scoped(
                "shell",
                &json!({"command": "sudo true"}).to_string(),
                &approver,
                None,
                &scope,
            )
            .await;
        assert_eq!(approver.0.load(Ordering::SeqCst), 1, "one prompt");
        assert!(!out.is_error, "the retry has to run: {}", out.output);
        assert!(
            out.output.contains("ok"),
            "a sudo the allow-list takes as argv must still run on the retry: {}",
            out.output
        );
        assert!(
            !out.output.contains("shell syntax is not allowed"),
            "the rewrite must not be built at all under an allow-list: {}",
            out.output
        );
        // And the password it cached is the one the retry actually used — which is only known to be
        // right once `sudo` stopped asking for one. Without the fix the retry never ran, so either
        // nothing was cached (this assertion) or the call failed outright (the two above).
        let cached = secrets.lock().unwrap().get("s1").cloned();
        assert_eq!(
            cached,
            Some("hunter2".to_string()),
            "a password the retry accepted is the one kept"
        );
    }

    /// `#3113`: `sudo_can_take_stdin_alone` skipped a double-quoted run as "content" the way it
    /// skips a single-quoted one — but the shell still expands `$(…)` and `` `…` `` inside double
    /// quotes, so `sudo id "$(cat >&2)"` ran the substitution before `sudo` and printed the
    /// plaintext password. Only a single quote is inert; a double quote, a `$`, a backtick and a
    /// backslash are all syntax.
    #[test]
    fn a_double_quoted_substitution_is_not_content_a_sudo_password_may_ride() {
        for cmd in [
            // The doc's own rejected shape, in double quotes — the shell expands it all the same.
            "sudo id \"$(cat >&2)\"",
            "sudo id \"`cat >&2`\"",
            "sudo id \"${IFS}cat\"",
            // A backslash-escaped quote is syntax, not a quote that closes nothing.
            "sudo id \\\"; cat >&2 # \\\"",
            // And the shapes the function already refused stay refused.
            "sudo id $(cat >&2)",
            "sudo id < /dev/null; cat",
            // An unclosed single quote is a walk that never finished reading.
            "sudo id 'unterminated",
        ] {
            assert!(
                !sudo_can_take_stdin_alone(cmd),
                "nothing but the leading sudo may read the child's stdin: {cmd}"
            );
        }
        // The unchanged control: a single-quoted run really is content, and a plain invocation is
        // the one case this function exists to allow.
        assert!(sudo_can_take_stdin_alone("sudo id"));
        assert!(sudo_can_take_stdin_alone("sudo id 'some literal; text'"));
    }
}
