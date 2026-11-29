//! In-process hooks into the agent loop: the extension point the loop did not have.
//!
//! The loop has exactly one turn shape and six places where policy could differ: the start of
//! a run, the request for a turn, the model's answer, a tool about to run, a tool's result,
//! and the end of a run. A [`LoopHook`] sees all six and may change what happens next.
//!
//! ```text
//! run_start ─▶ [ completion_call ─▶ model ─▶ model_turn_finished ─▶ dispatch ─▶ tool ─▶ outcome ]* ─▶ run_settled
//! ```
//!
//! # Three rules, because a hook is control flow and control flow is easy to regret
//!
//! **Actions, not booleans.** Every method returns an action enum whose default is "carry on",
//! so a hook that wants to observe can say nothing, and adding an event later cannot break a
//! hook written today.
//!
//! **Hooks are awaited inline, so they must be cheap.** A hook runs inside the loop, in the
//! way of the next model call: anything that blocks here is latency on every turn. A hook that
//! needs to shell out, call a network service, or take its time is a *plugin*
//! ([`crate::plugins`]), which runs in its own process with its own timeouts. That boundary is
//! deliberate and it is the only reason the loop stays predictable.
//!
//! **A patch is not sticky.** [`hooks::RequestPatch`] affects the one turn its event belonged
//! to; the event fires again next turn and produces a fresh answer. A hook that sets
//! `tool_choice: required` every turn has built an infinite loop, and it will look like a bug
//! in the model.
//!
//! # What a hook is not for
//!
//! Not for anything that must survive a restart (that is M13), not for anything that must run
//! out of process (plugins), and not for replacing the loop's own guarantees — cancellation,
//! the iteration cap and the dangling-call repair stay where they are, because a hook cannot
//! be trusted to preserve them.
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;

use crate::config::{Config, HooksConfig};
use crate::error::Error;
use crate::message::Message;
use crate::tools::ToolSpec;

/// How a turn's request differs from the agent's defaults.
///
/// Every field is optional and every field is a *this turn only* decision. Providers that
/// cannot express a field must say so rather than drop it silently: a patch nobody applied is
/// worse than an error, because the model then looks irrational for reasons nothing records.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestPatch {
    /// An extra system message, sent ahead of the conversation. Use it for a per-turn
    /// reminder; the agent's own system prompt stays where it is.
    pub preamble: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    /// What the model may do with tools on this turn.
    pub tool_choice: Option<ToolChoice>,
    /// An allow-list of tool names to advertise. Unknown names are dropped, so a hook that
    /// names a tool this build does not have narrows the list to what exists rather than
    /// failing the turn.
    pub active_tools: Option<Vec<String>>,
    /// Merged into the request body, shallow: a key here replaces the same key from the config
    /// profile. This is the escape hatch for provider-specific knobs (`top_p`, `min_p`,
    /// `repeat_penalty`) without teaching Eclipse every vendor's spelling.
    pub extra_params: BTreeMap<String, serde_json::Value>,
    /// Extra messages inserted after the system prompt and ahead of the conversation. They are
    /// *this turn only* — they are never stored, so the session reads as if they were not there.
    /// Use for a per-turn reference document or a fetched excerpt.
    pub documents: Vec<Message>,
    /// Replaces the assembled conversation (everything after the system prompt) for this turn.
    /// The agent's own system prompt is preserved; the history the loop would have sent is not.
    /// Last writer wins, like `preamble`.
    pub history: Option<Vec<Message>>,
}

impl RequestPatch {
    pub fn is_empty(&self) -> bool {
        self.preamble.is_none()
            && self.temperature.is_none()
            && self.max_tokens.is_none()
            && self.tool_choice.is_none()
            && self.active_tools.is_none()
            && self.extra_params.is_empty()
            && self.documents.is_empty()
            && self.history.is_none()
    }

    /// Names of the fields this patch sets, for an error or a log line.
    pub fn describe(&self) -> String {
        let mut set = Vec::new();
        if self.preamble.is_some() {
            set.push("preamble");
        }
        if self.temperature.is_some() {
            set.push("temperature");
        }
        if self.max_tokens.is_some() {
            set.push("max_tokens");
        }
        if self.tool_choice.is_some() {
            set.push("tool_choice");
        }
        if self.active_tools.is_some() {
            set.push("active_tools");
        }
        if !self.extra_params.is_empty() {
            set.push("extra_params");
        }
        if !self.documents.is_empty() {
            set.push("documents");
        }
        if self.history.is_some() {
            set.push("history");
        }
        set.join(", ")
    }

    /// Fold a later hook's patch into this one: scalars are last-writer-wins, `extra_params`
    /// merge key by key, and two allow-lists intersect.
    ///
    /// Intersecting is the only composition that cannot widen what a hook meant to narrow: if
    /// hook A permits three tools and hook B permits two, the turn gets the two. Union would
    /// let a later hook quietly re-enable what an earlier one forbade.
    pub fn merge(&mut self, later: RequestPatch) {
        if later.preamble.is_some() {
            self.preamble = later.preamble;
        }
        if later.temperature.is_some() {
            self.temperature = later.temperature;
        }
        if later.max_tokens.is_some() {
            self.max_tokens = later.max_tokens;
        }
        if later.tool_choice.is_some() {
            self.tool_choice = later.tool_choice;
        }
        if let Some(names) = later.active_tools {
            self.active_tools = Some(match self.active_tools.take() {
                Some(mine) => mine.into_iter().filter(|n| names.contains(n)).collect(),
                None => names,
            });
        }
        self.extra_params.extend(later.extra_params);
        self.documents.extend(later.documents);
        if later.history.is_some() {
            self.history = later.history;
        }
    }
}

/// The `tool_choice` values an OpenAI-compatible endpoint understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    /// Force one named tool.
    Function(String),
}

impl ToolChoice {
    /// The wire form: a bare string, or the function object.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            ToolChoice::Auto => serde_json::json!("auto"),
            ToolChoice::None => serde_json::json!("none"),
            ToolChoice::Required => serde_json::json!("required"),
            ToolChoice::Function(name) => serde_json::json!({
                "type": "function",
                "function": { "name": name }
            }),
        }
    }

    /// The config form: one string. The three keywords mean what OpenAI means by them;
    /// anything else is a tool name, which is why `tool_choice = "read_file"` reads the way
    /// a person writes it.
    pub fn as_config_str(&self) -> &str {
        match self {
            ToolChoice::Auto => "auto",
            ToolChoice::None => "none",
            ToolChoice::Required => "required",
            ToolChoice::Function(name) => name,
        }
    }

    pub fn from_config_str(value: &str) -> ToolChoice {
        match value.trim() {
            "auto" => ToolChoice::Auto,
            "none" => ToolChoice::None,
            "required" => ToolChoice::Required,
            other => ToolChoice::Function(other.to_string()),
        }
    }
}

impl serde::Serialize for ToolChoice {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_config_str())
    }
}

impl<'de> serde::Deserialize<'de> for ToolChoice {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        if text.trim().is_empty() {
            return Err(serde::de::Error::custom(
                "tool_choice must be `auto`, `none`, `required`, or a tool name",
            ));
        }
        Ok(ToolChoice::from_config_str(&text))
    }
}

/// A run beginning. `prompt` is what the user asked for, after the CLI resolved it.
pub struct RunStart<'a> {
    pub session: &'a str,
    pub prompt: &'a str,
}

/// A turn about to request the model.
pub struct CallEvent<'a> {
    pub session: &'a str,
    /// 1 for the first model call of the run.
    pub turn: usize,
    /// What the request will carry. The assembled system prompt and trimmed history are the
    /// first two entries; a hook reads them, it does not edit them in place — it returns a
    /// [`RequestPatch`].
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
}

/// The model's answer to a turn, before it is stored.
pub struct Turn<'a> {
    pub session: &'a str,
    pub turn: usize,
    pub reply: &'a Message,
}

/// What a hook asked to do with a malformed call: the name and the argument string the call
/// should run with instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRepair {
    pub name: String,
    pub arguments: String,
}

/// A tool call about to run.
pub struct Dispatch<'a> {
    pub session: &'a str,
    pub tool: &'a str,
    pub arguments: &'a str,
}

/// A tool result, before the model sees it.
pub struct Outcome<'a> {
    pub session: &'a str,
    pub tool: &'a str,
    pub output: &'a str,
    pub is_error: bool,
    /// The call could not even be attempted: unknown tool, or arguments that are not JSON.
    pub malformed: bool,
}

/// How a run ended, for hooks that audit or clean up.
pub struct Settled<'a> {
    pub session: &'a str,
    pub turns: usize,
    pub ending: Ending<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ending<'a> {
    /// The model answered.
    Answered,
    /// A hook said stop, or the loop gave up. The run's history is on disk either way.
    Stopped(&'a str),
    Cancelled,
    Failed(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStartAction {
    Proceed,
    Stop(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum CallAction {
    Proceed,
    Patch(RequestPatch),
    Stop(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnAction {
    Proceed,
    /// Ask again with the same context. Counts as a turn, so the iteration cap still bounds a
    /// hook that repeats forever.
    Repeat,
    /// Discard this answer and ask again with a note added as a user message. The reply is not
    /// stored, so the session reads as if the retry were the first attempt.
    RetryWithFeedback(String),
    Stop(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchAction {
    Proceed,
    /// Rewrite the call before it runs: a malformed name or JSON arguments become something
    /// the tool can actually use. Only the first hook that answers non-Proceed wins, so two
    /// hooks repairing different calls in the same turn cannot fight over one call.
    Repair {
        name: String,
        arguments: String,
    },
    Stop(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeAction {
    Proceed,
    /// Replace what the model will read. The original is gone: this is for redaction as much
    /// as for repair, and a hook that wants both must include what it wants to keep.
    ReplaceOutput(String),
    Stop(String),
}

/// One place to intervene in the loop. Every method has a "carry on" default, so implement
/// only what you need.
#[async_trait]
pub trait LoopHook: Send + Sync {
    async fn on_run_start(&self, _ev: RunStart<'_>) -> RunStartAction {
        RunStartAction::Proceed
    }

    async fn on_completion_call(&self, _ev: CallEvent<'_>) -> CallAction {
        CallAction::Proceed
    }

    async fn on_model_turn_finished(&self, _ev: Turn<'_>) -> TurnAction {
        TurnAction::Proceed
    }

    async fn on_dispatch(&self, _ev: Dispatch<'_>) -> DispatchAction {
        DispatchAction::Proceed
    }

    async fn on_outcome(&self, _ev: Outcome<'_>) -> OutcomeAction {
        OutcomeAction::Proceed
    }

    async fn on_run_settled(&self, _ev: Settled<'_>) {}
}

/// The hooks a runtime runs, in registration order.
///
/// Empty by default: an agent with no hooks behaves exactly as it did before this module
/// existed, which is what makes the surface safe to add.
#[derive(Default, Clone)]
pub struct LoopHooks {
    hooks: Vec<Arc<dyn LoopHook>>,
}

impl std::fmt::Debug for LoopHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopHooks")
            .field("count", &self.hooks.len())
            .finish()
    }
}

impl LoopHooks {
    pub fn new(hooks: Vec<Arc<dyn LoopHook>>) -> Self {
        Self { hooks }
    }

    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// `Some(reason)` when a hook stopped the run before it started.
    pub async fn run_start(&self, ev: RunStart<'_>) -> Option<String> {
        for hook in &self.hooks {
            if let RunStartAction::Stop(reason) = hook.on_run_start(ev_clone(&ev)).await {
                return Some(reason);
            }
        }
        None
    }

    /// The merged patch for this turn, or the reason the run stopped.
    ///
    /// Stops end the chain: a later hook is not consulted about a turn that will not happen.
    pub async fn completion_call(
        &self,
        session: &str,
        turn: usize,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<RequestPatch, String> {
        let mut merged = RequestPatch::default();
        for hook in &self.hooks {
            match hook
                .on_completion_call(CallEvent {
                    session,
                    turn,
                    messages,
                    tools,
                })
                .await
            {
                CallAction::Proceed => {}
                CallAction::Patch(p) => merged.merge(p),
                CallAction::Stop(reason) => return Err(reason),
            }
        }
        Ok(merged)
    }

    pub async fn model_turn_finished(
        &self,
        session: &str,
        turn: usize,
        reply: &Message,
    ) -> TurnAction {
        for hook in &self.hooks {
            let action = hook
                .on_model_turn_finished(Turn {
                    session,
                    turn,
                    reply,
                })
                .await;
            match action {
                TurnAction::Proceed => {}
                // First real instruction wins: two hooks telling the loop to do different
                // things is a bug in the hooks, and the earliest is the most specific.
                other => return other,
            }
        }
        TurnAction::Proceed
    }

    /// `Ok(Some(repair))` when a hook rewrote the call, `Ok(None)` to let it go as-is,
    /// `Err(reason)` to stop the run. The first real instruction wins, like the other events.
    pub async fn dispatch(
        &self,
        session: &str,
        tool: &str,
        arguments: &str,
    ) -> Result<Option<DispatchRepair>, String> {
        for hook in &self.hooks {
            match hook
                .on_dispatch(Dispatch {
                    session,
                    tool,
                    arguments,
                })
                .await
            {
                DispatchAction::Proceed => {}
                DispatchAction::Repair { name, arguments } => {
                    return Ok(Some(DispatchRepair { name, arguments }))
                }
                DispatchAction::Stop(reason) => return Err(reason),
            }
        }
        Ok(None)
    }

    pub async fn outcome(
        &self,
        session: &str,
        tool: &str,
        output: &str,
        is_error: bool,
        malformed: bool,
    ) -> OutcomeAction {
        let mut current: Option<String> = None;
        for hook in &self.hooks {
            let shown = current.as_deref().unwrap_or(output);
            match hook
                .on_outcome(Outcome {
                    session,
                    tool,
                    output: shown,
                    is_error,
                    malformed,
                })
                .await
            {
                OutcomeAction::Proceed => {}
                OutcomeAction::ReplaceOutput(text) => current = Some(text),
                OutcomeAction::Stop(reason) => return OutcomeAction::Stop(reason),
            }
        }
        match current {
            Some(text) => OutcomeAction::ReplaceOutput(text),
            None => OutcomeAction::Proceed,
        }
    }

    pub async fn run_settled(&self, ev: Settled<'_>) {
        for hook in &self.hooks {
            hook.on_run_settled(ev_clone_settled(&ev)).await;
        }
    }
}

/// Re-borrow an event for the next hook. The structs hold references, so they are rebuilt
/// rather than cloned; this keeps the event types allocation-free.
fn ev_clone<'a>(ev: &RunStart<'a>) -> RunStart<'a> {
    RunStart {
        session: ev.session,
        prompt: ev.prompt,
    }
}

fn ev_clone_settled<'a>(ev: &Settled<'a>) -> Settled<'a> {
    Settled {
        session: ev.session,
        turns: ev.turns,
        ending: match ev.ending {
            Ending::Answered => Ending::Answered,
            Ending::Stopped(r) => Ending::Stopped(r),
            Ending::Cancelled => Ending::Cancelled,
            Ending::Failed(r) => Ending::Failed(r),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// What a build ships, and the one place that turns `[hooks]` into hooks.
// ---------------------------------------------------------------------------------------------

/// A hook this build knows by name.
pub struct HookInfo {
    pub name: &'static str,
    /// The loop point it is wired at, as `config show` prints it.
    pub point: &'static str,
    /// The keys its `[hooks.<name>]` table accepts. Empty: it takes no settings.
    pub settings: &'static [&'static str],
    /// Checks the *values* of a settings table whose keys are already known to be valid.
    pub check: fn(&toml::value::Table) -> Result<(), String>,
}

/// The hooks this build ships. A name in `[hooks] order` must be one of these.
pub const SHIPPED: &[HookInfo] = &[HookInfo {
    name: "redact-secrets",
    point: "on_outcome",
    settings: &["allow"],
    check: check_redact_settings,
}];

/// What `[hooks] order` is when the section is absent.
pub const DEFAULT_ORDER: &[&str] = &["redact-secrets"];

/// The `allow` list of `[hooks.redact-secrets]`, validated.
fn redact_allow(table: &toml::value::Table) -> Result<Vec<String>, String> {
    let Some(value) = table.get("allow") else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("[hooks.redact-secrets] `allow` must be a list of strings, \
             e.g. allow = [\"my-fixture-key\"]"
            .into());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some("") => {
                return Err(
                    "[hooks.redact-secrets] `allow` holds an empty string, which would \
                     exempt nothing and read like it exempts everything; remove it"
                        .into(),
                )
            }
            Some(text) => out.push(text.to_string()),
            None => {
                return Err("[hooks.redact-secrets] `allow` must hold only strings, \
                     e.g. allow = [\"my-fixture-key\"]"
                    .into())
            }
        }
    }
    Ok(out)
}

fn check_redact_settings(table: &toml::value::Table) -> Result<(), String> {
    redact_allow(table).map(|_| ())
}

fn names(known: &[HookInfo]) -> String {
    known.iter().map(|h| h.name).collect::<Vec<_>>().join(", ")
}

/// Check `[hooks]` against the hooks `known`, saying what is wrong and what to do about it.
///
/// This is the whole of the "no silent ignoring" rule for hooks: the section is read with
/// `flatten` so that nothing in it is dropped by the parser, and every key is accounted for
/// here instead.
pub fn validate_with(section: &HooksConfig, known: &[HookInfo]) -> Result<(), String> {
    let mut seen: Vec<&str> = Vec::new();
    for name in &section.order {
        if !known.iter().any(|h| h.name == name) {
            return Err(format!(
                "[hooks] order names `{name}`, which this build does not have. \
                 Hooks that exist: {}. Fix the name, or remove it from order.",
                names(known)
            ));
        }
        if seen.contains(&name.as_str()) {
            return Err(format!(
                "[hooks] order lists `{name}` twice; a hook runs once per event, so the \
                 second entry would do nothing. Remove one."
            ));
        }
        seen.push(name);
    }
    for (key, value) in &section.settings {
        let Some(table) = value.as_table() else {
            return Err(format!(
                "[hooks] has a key `{key}` that is not a hook table. The only key directly \
                 under [hooks] is `order`; a hook's settings go in [hooks.<name>]."
            ));
        };
        let Some(info) = known.iter().find(|h| h.name == key) else {
            return Err(format!(
                "[hooks.{key}] configures a hook this build does not have. \
                 Hooks that exist: {}. Fix the name, or delete the table.",
                names(known)
            ));
        };
        if !seen.contains(&key.as_str()) {
            return Err(format!(
                "[hooks.{key}] is configured but `{key}` is not in [hooks] order, so it would \
                 never run. Add \"{key}\" to order, or delete the table."
            ));
        }
        if info.settings.is_empty() {
            return Err(format!(
                "[hooks.{key}] is a settings table, but the `{key}` hook takes no settings. \
                 Delete the table."
            ));
        }
        if let Some(unknown) = table.keys().find(|k| !info.settings.contains(&k.as_str())) {
            return Err(format!(
                "[hooks.{key}] has an unknown key `{unknown}`; this hook accepts: {}. \
                 Fix the spelling, or delete the key.",
                info.settings.join(", ")
            ));
        }
        (info.check)(table)?;
    }
    Ok(())
}

/// [`validate_with`] against what this build ships.
pub fn validate(section: &HooksConfig) -> Result<(), String> {
    validate_with(section, SHIPPED)
}

/// The `# hooks:` lines `eclipse config show` prints above the section: the order that is in
/// effect, and for each hook the loop point it is wired at.
pub fn describe(section: &HooksConfig) -> Vec<String> {
    if section.order.is_empty() {
        return vec![format!(
            "# hooks: none (order = []; the default is {:?})",
            DEFAULT_ORDER
        )];
    }
    let mut lines = vec![
        "# hooks, in run order (redact-secrets is on by default; `order = []` turns every hook off):"
            .to_string(),
    ];
    for (n, name) in section.order.iter().enumerate() {
        let point = SHIPPED
            .iter()
            .find(|h| h.name == name)
            .map_or("(unknown)", |h| h.point);
        lines.push(format!("#   {}. {name} @ {point}", n + 1));
    }
    lines
}

/// Where a hook's one-line report goes, and how often.
///
/// A filter that rewrites what the model reads without saying so is worse than no filter, so
/// `redact-secrets` reports. Where that report is *shown* is the front end's business: the CLI
/// has a stderr, the full-screen UI would lose it to the alternate screen, and the dashboard
/// is one process serving many runs.
#[derive(Clone)]
pub struct Reporting {
    sink: Arc<dyn Fn(&str) + Send + Sync>,
    once_per_process: bool,
}

impl std::fmt::Debug for Reporting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reporting")
            .field("once_per_process", &self.once_per_process)
            .finish()
    }
}

impl Default for Reporting {
    fn default() -> Self {
        Self::stderr()
    }
}

impl Reporting {
    /// One line on stderr for every run that had something to report.
    pub fn stderr() -> Self {
        Self::to(Arc::new(|line| eprintln!("{line}")))
    }

    /// One line on stderr for the whole process: a dashboard serves runs for days, and the
    /// same sentence for every one of them would teach its reader to stop reading it.
    pub fn stderr_once_per_process() -> Self {
        Self {
            once_per_process: true,
            ..Self::stderr()
        }
    }

    /// Hand each line to `sink`, once per run.
    pub fn to(sink: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        Self {
            sink,
            once_per_process: false,
        }
    }
}

/// Build the hooks `[hooks]` names, in the order it names them.
///
/// The one place a config section becomes hooks, so `run`, the REPL, the full-screen UI, every
/// dashboard path and a `delegate` child all get the same ones.
pub fn from_config(cfg: &Config) -> Result<LoopHooks, Error> {
    from_config_reporting(cfg, Reporting::default())
}

/// [`from_config`], with the report going where the caller says.
pub fn from_config_reporting(cfg: &Config, reporting: Reporting) -> Result<LoopHooks, Error> {
    validate(&cfg.hooks).map_err(Error::Config)?;
    let mut built: Vec<Arc<dyn LoopHook>> = Vec::new();
    for name in &cfg.hooks.order {
        match name.as_str() {
            "redact-secrets" => {
                let allow = match cfg.hooks.settings.get("redact-secrets") {
                    Some(toml::Value::Table(t)) => redact_allow(t).map_err(Error::Config)?,
                    _ => Vec::new(),
                };
                built.push(Arc::new(RedactSecrets::new(allow, reporting.clone())));
            }
            // `validate` proved every name is one this build ships; a name added to SHIPPED
            // without an arm here is caught by the test that builds every shipped hook.
            other => {
                return Err(Error::Config(format!(
                    "[hooks] order names `{other}`, which this build lists but cannot build. \
                     This is a bug in Eclipse; remove it from order and report it."
                )))
            }
        }
    }
    Ok(LoopHooks::new(built))
}

/// Replaces secrets in tool results before the model reads them, and before they are stored.
///
/// It sits at `on_outcome` because that is the one place a secret enters the conversation that
/// a hook can still stop: the request patch cannot edit messages, and a dispatch hook cannot
/// rewrite arguments, so what the user types and what the model writes in a call are not
/// scanned.
pub struct RedactSecrets {
    allow: Vec<String>,
    reporting: Reporting,
    /// Secrets replaced so far in each run that has not settled yet.
    counts: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    announced: std::sync::atomic::AtomicBool,
}

impl RedactSecrets {
    pub fn new(allow: Vec<String>, reporting: Reporting) -> Self {
        Self {
            allow,
            reporting,
            counts: Default::default(),
            announced: Default::default(),
        }
    }

    fn counts(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, usize>> {
        self.counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl LoopHook for RedactSecrets {
    async fn on_outcome(&self, ev: Outcome<'_>) -> OutcomeAction {
        let found = crate::redact::redact(ev.output, &self.allow);
        if found.count == 0 {
            return OutcomeAction::Proceed;
        }
        *self.counts().entry(ev.session.to_string()).or_insert(0) += found.count;
        OutcomeAction::ReplaceOutput(found.text)
    }

    async fn on_run_settled(&self, ev: Settled<'_>) {
        let Some(count) = self.counts().remove(ev.session) else {
            return;
        };
        if count == 0 {
            return;
        }
        if self.reporting.once_per_process
            && self
                .announced
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let noun = if count == 1 { "secret" } else { "secrets" };
        let tail = if self.reporting.once_per_process {
            "; said once per process, later runs are not reported"
        } else {
            ""
        };
        (self.reporting.sink)(&format!(
            "note: redact-secrets replaced {count} {noun} in tool output; \
             [hooks] order turns it off{tail}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_patch_says_so_and_claims_nothing() {
        let p = RequestPatch::default();
        assert!(p.is_empty());
        assert_eq!(p.describe(), "");
        let mut q = RequestPatch::default();
        q.extra_params
            .insert("top_p".into(), serde_json::json!(0.9));
        assert!(!q.is_empty());
        assert_eq!(q.describe(), "extra_params");
    }

    #[test]
    fn a_later_patch_wins_on_scalars_and_merges_extra_params() {
        let mut a = RequestPatch {
            temperature: Some(0.2),
            max_tokens: Some(100),
            extra_params: [("top_p".to_string(), serde_json::json!(0.5))]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let b = RequestPatch {
            temperature: Some(0.9),
            extra_params: [
                ("top_p".to_string(), serde_json::json!(0.95)),
                ("min_p".to_string(), serde_json::json!(0.05)),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        a.merge(b);
        assert_eq!(a.temperature, Some(0.9), "later wins");
        assert_eq!(a.max_tokens, Some(100), "untouched fields survive");
        assert_eq!(a.extra_params["top_p"], serde_json::json!(0.95));
        assert_eq!(a.extra_params["min_p"], serde_json::json!(0.05));
    }

    /// Union would let a later hook quietly re-enable what an earlier one forbade, so two
    /// allow-lists can only ever narrow each other.
    #[test]
    fn two_allow_lists_compose_as_an_intersection() {
        let mut a = RequestPatch {
            active_tools: Some(vec!["read_file".into(), "shell".into(), "fetch".into()]),
            ..Default::default()
        };
        a.merge(RequestPatch {
            active_tools: Some(vec!["shell".into(), "write_file".into()]),
            ..Default::default()
        });
        assert_eq!(a.active_tools, Some(vec!["shell".to_string()]));
    }

    #[test]
    fn a_tool_choice_reads_from_config_as_one_string() {
        use ToolChoice::*;
        assert_eq!(ToolChoice::from_config_str("auto"), Auto);
        assert_eq!(ToolChoice::from_config_str(" none "), None);
        assert_eq!(ToolChoice::from_config_str("required"), Required);
        assert_eq!(
            ToolChoice::from_config_str("read_file"),
            Function("read_file".into()),
            "anything that is not a keyword is a tool name"
        );
        for choice in [Auto, None, Required, Function("read_file".into())] {
            assert_eq!(ToolChoice::from_config_str(choice.as_config_str()), choice);
        }
    }

    #[test]
    fn a_tool_choice_reaches_the_wire_in_the_shape_servers_expect() {
        assert_eq!(ToolChoice::Auto.to_json(), serde_json::json!("auto"));
        assert_eq!(ToolChoice::None.to_json(), serde_json::json!("none"));
        assert_eq!(
            ToolChoice::Required.to_json(),
            serde_json::json!("required")
        );
        assert_eq!(
            ToolChoice::Function("read_file".into()).to_json(),
            serde_json::json!({"type": "function", "function": {"name": "read_file"}})
        );
    }

    #[test]
    fn documents_concatenate_and_history_is_last_writer_wins() {
        let mut a = RequestPatch {
            documents: vec![Message::user("first")],
            history: Some(vec![Message::user("h1")]),
            ..Default::default()
        };
        a.merge(RequestPatch {
            documents: vec![Message::user("second")],
            history: Some(vec![Message::user("h2")]),
            ..Default::default()
        });
        assert_eq!(a.documents.len(), 2);
        assert_eq!(a.documents[0].content.as_deref(), Some("first"));
        assert_eq!(
            a.history.as_ref().unwrap()[0].content.as_deref(),
            Some("h2")
        );

        let mut b = RequestPatch::default();
        b.merge(RequestPatch {
            documents: vec![Message::user("only")],
            ..Default::default()
        });
        assert_eq!(b.documents.len(), 1);
        assert!(
            b.history.is_none(),
            "an absent history leaves the earlier one"
        );
    }

    #[test]
    fn documents_and_history_are_described() {
        let p = RequestPatch {
            documents: vec![Message::user("d")],
            history: Some(vec![Message::user("h")]),
            ..Default::default()
        };
        assert!(!p.is_empty());
        assert_eq!(p.describe(), "documents, history");
    }

    #[tokio::test]
    async fn a_dispatch_repair_is_returned_and_stop_still_ends_the_chain() {
        struct Repair;
        #[async_trait]
        impl LoopHook for Repair {
            async fn on_dispatch(&self, _ev: Dispatch<'_>) -> DispatchAction {
                DispatchAction::Repair {
                    name: "echo".into(),
                    arguments: r#"{"text":"fixed"}"#.into(),
                }
            }
        }
        let hooks = LoopHooks::new(vec![Arc::new(Repair) as Arc<dyn LoopHook>]);
        let got = hooks.dispatch("s", "broken", "not json").await.unwrap();
        assert_eq!(got.as_ref().unwrap().name, "echo");
        assert_eq!(got.as_ref().unwrap().arguments, r#"{"text":"fixed"}"#);

        struct Stop;
        #[async_trait]
        impl LoopHook for Stop {
            async fn on_dispatch(&self, _ev: Dispatch<'_>) -> DispatchAction {
                DispatchAction::Stop("no".into())
            }
        }
        let hooks = LoopHooks::new(vec![Arc::new(Stop) as Arc<dyn LoopHook>]);
        let err = hooks.dispatch("s", "t", "{}").await.unwrap_err();
        assert_eq!(err, "no");
    }

    #[tokio::test]
    async fn an_agent_with_no_hooks_asks_nothing_of_the_loop() {
        let hooks = LoopHooks::default();
        assert!(hooks.is_empty());
        let merged = hooks.completion_call("s", 1, &[], &[]).await.unwrap();
        assert!(merged.is_empty());
        assert_eq!(
            hooks
                .run_start(RunStart {
                    session: "s",
                    prompt: "p"
                })
                .await,
            None
        );
    }

    #[tokio::test]
    async fn a_stop_ends_the_chain_so_later_hooks_are_not_consulted() {
        struct Stopper;
        #[async_trait]
        impl LoopHook for Stopper {
            async fn on_completion_call(&self, _ev: CallEvent<'_>) -> CallAction {
                CallAction::Stop("no more turns".into())
            }
        }
        struct NeverReached(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait]
        impl LoopHook for NeverReached {
            async fn on_completion_call(&self, _ev: CallEvent<'_>) -> CallAction {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                CallAction::Proceed
            }
        }
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hooks = LoopHooks::new(vec![
            Arc::new(Stopper) as Arc<dyn LoopHook>,
            Arc::new(NeverReached(counter.clone())),
        ]);
        let err = hooks.completion_call("s", 1, &[], &[]).await.unwrap_err();
        assert_eq!(err, "no more turns");
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    fn config(text: &str) -> Config {
        Config::from_toml_str(text).unwrap()
    }

    fn collecting() -> (Reporting, Arc<std::sync::Mutex<Vec<String>>>) {
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = lines.clone();
        (
            Reporting::to(Arc::new(move |l: &str| {
                sink.lock().unwrap().push(l.to_string())
            })),
            lines,
        )
    }

    async fn run_with_secret(hooks: &LoopHooks, session: &str, output: &str) -> String {
        let shown = match hooks.outcome(session, "read", output, false, false).await {
            OutcomeAction::ReplaceOutput(t) => t,
            OutcomeAction::Proceed => output.to_string(),
            OutcomeAction::Stop(r) => panic!("unexpected stop: {r}"),
        };
        hooks
            .run_settled(Settled {
                session,
                turns: 1,
                ending: Ending::Answered,
            })
            .await;
        shown
    }

    const KEY: &str = "sk-abcdefghijklmnopqrstuvwxyz0123";

    #[test]
    fn an_order_of_nothing_builds_no_hooks_and_the_default_builds_one() {
        assert!(from_config(&config("[hooks]\norder = []\n"))
            .unwrap()
            .is_empty());
        assert_eq!(from_config(&config("")).unwrap().len(), 1);
        assert_eq!(from_config(&Config::default()).unwrap().len(), 1);
    }

    #[test]
    fn building_hooks_from_a_config_that_was_never_validated_still_refuses_it() {
        let err = from_config(&config("[hooks]\norder = [\"nope\"]\n")).unwrap_err();
        assert!(err.to_string().contains("`nope`"), "{err}");
        let err =
            from_config(&config("[hooks]\norder = []\n[hooks.redact-secrets]\n")).unwrap_err();
        assert!(err.to_string().contains("never run"), "{err}");
    }

    #[test]
    fn every_hook_this_build_ships_can_be_built_and_names_a_point() {
        for info in SHIPPED {
            let cfg = config(&format!("[hooks]\norder = [\"{}\"]\n", info.name));
            assert_eq!(from_config(&cfg).unwrap().len(), 1, "{}", info.name);
            assert!(info.point.starts_with("on_"), "{}", info.name);
        }
    }

    #[test]
    fn a_hook_that_takes_no_settings_refuses_a_settings_table() {
        fn accept_anything(_: &toml::value::Table) -> Result<(), String> {
            Ok(())
        }
        let known = [HookInfo {
            name: "plain",
            point: "on_outcome",
            settings: &[],
            check: accept_anything,
        }];
        let ok = config("[hooks]\norder = [\"plain\"]\n");
        assert!(validate_with(&ok.hooks, &known).is_ok());
        let bad = config("[hooks]\norder = [\"plain\"]\n[hooks.plain]\nallow = []\n");
        let err = validate_with(&bad.hooks, &known).unwrap_err();
        assert!(err.contains("takes no settings"), "{err}");
        assert!(err.contains("Delete the table"), "{err}");
    }

    #[test]
    fn config_show_names_the_order_and_the_point_each_hook_is_wired_at() {
        let on = describe(&Config::default().hooks);
        assert!(on[0].contains("redact-secrets is on by default"), "{on:?}");
        assert_eq!(on[1], "#   1. redact-secrets @ on_outcome");
        let off = describe(&config("[hooks]\norder = []\n").hooks);
        assert_eq!(off.len(), 1);
        assert!(off[0].starts_with("# hooks: none"), "{off:?}");
        assert!(off[0].contains("[\"redact-secrets\"]"), "{off:?}");
    }

    #[tokio::test]
    async fn redact_secrets_replaces_a_secret_in_a_tool_result_and_leaves_the_rest() {
        let hooks = from_config_reporting(&config(""), collecting().0).unwrap();
        let shown = run_with_secret(&hooks, "s", &format!("key is {KEY} ok")).await;
        assert_eq!(shown, "key is [redacted:api-key] ok");
    }

    #[tokio::test]
    async fn a_result_with_nothing_to_redact_is_not_replaced_at_all() {
        let hooks = from_config_reporting(&config(""), collecting().0).unwrap();
        let action = hooks
            .outcome(
                "s",
                "read",
                "2024-01-01 INFO listening on :8080",
                false,
                false,
            )
            .await;
        assert_eq!(action, OutcomeAction::Proceed);
    }

    #[tokio::test]
    async fn an_allowed_literal_is_not_redacted_and_not_reported() {
        let cfg = config(&format!("[hooks.redact-secrets]\nallow = [\"{KEY}\"]\n"));
        let (reporting, lines) = collecting();
        let hooks = from_config_reporting(&cfg, reporting).unwrap();
        let text = format!("fixture {KEY}");
        assert_eq!(run_with_secret(&hooks, "s", &text).await, text);
        assert!(lines.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_report_comes_once_per_run_and_counts_every_secret_in_it() {
        let (reporting, lines) = collecting();
        let hooks = from_config_reporting(&config(""), reporting).unwrap();
        // Two results in one run, then settle: one line.
        let first = hooks
            .outcome("s", "read", &format!("a {KEY}"), false, false)
            .await;
        assert!(matches!(first, OutcomeAction::ReplaceOutput(_)));
        run_with_secret(&hooks, "s", &format!("b {KEY} and password=hunter2hunter2")).await;
        assert_eq!(
            lines.lock().unwrap().as_slice(),
            ["note: redact-secrets replaced 3 secrets in tool output; [hooks] order turns it off"]
        );
        // A clean run says nothing; the next run with a secret says it again.
        run_with_secret(&hooks, "t", "nothing here").await;
        assert_eq!(lines.lock().unwrap().len(), 1);
        run_with_secret(&hooks, "u", KEY).await;
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("replaced 1 secret in"), "{}", lines[1]);
    }

    #[tokio::test]
    async fn the_report_of_a_long_lived_process_comes_once_not_once_per_run() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = lines.clone();
        let mut reporting = Reporting::to(Arc::new(move |l: &str| {
            sink.lock().unwrap().push(l.to_string())
        }));
        reporting.once_per_process = true;
        let hooks = from_config_reporting(&config(""), reporting).unwrap();
        for session in ["a", "b", "c"] {
            run_with_secret(&hooks, session, KEY).await;
        }
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("said once per process"), "{}", lines[0]);
    }

    #[tokio::test]
    async fn two_runs_at_once_are_counted_apart() {
        let (reporting, lines) = collecting();
        let hooks = from_config_reporting(&config(""), reporting).unwrap();
        let _ = hooks.outcome("a", "read", KEY, false, false).await;
        run_with_secret(&hooks, "b", "clean").await;
        assert!(
            lines.lock().unwrap().is_empty(),
            "b must not report a's secret"
        );
        run_with_secret(&hooks, "a", "clean").await;
        assert_eq!(lines.lock().unwrap().len(), 1);
    }
}
