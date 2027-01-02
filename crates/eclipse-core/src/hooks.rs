//! In-process hooks into the agent loop: the extension point the loop did not have.
//!
//! The loop has exactly one turn shape and seven places where policy could differ: the start
//! of a run, which route a turn goes to, the request for a turn, the model's answer, a tool
//! about to run, a tool's result, and the end of a run. A [`LoopHook`] sees all seven and may
//! change what happens next.
//!
//! ```text
//! run_start ─▶ [ model_select ─▶ completion_call ─▶ model ─▶ model_turn_finished ─▶ dispatch ─▶ tool ─▶ outcome ]* ─▶ run_settled
//! ```
//!
//! `model_select` is the one event that can move the run's route (`#3000`). It fires once per
//! turn, before the request is built; returning a route name re-resolves the provider for that
//! turn only, and the next turn is back on the run's own unless the hook says so again. A run
//! whose chain is [`Pinned`](crate::config::ChainSource::Pinned) is never hopped — a pin is
//! where the caller said text may go, and a policy is not a waiver.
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
    /// Where a tool's picture goes for this turn (`#1190`). `None` follows
    /// `[provider] tool_images`; the retry after a refused `native` shape sets `Followup`.
    pub tool_images: Option<crate::config::ToolImages>,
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
            && self.tool_images.is_none()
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
        // `#1382`: the same list the merge honours — a field that merges but is not described is
        // a patch an error message says nothing about.
        if self.tool_images.is_some() {
            set.push("tool_images");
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
        // `#1382`: `tool_images` is a per-turn override like the rest of them, so a hook that sets
        // it and is folded into an earlier patch was having the setting dropped on the floor —
        // `LoopHooks::completion_call` then saw `None` and followed the config instead.
        if later.tool_images.is_some() {
            self.tool_images = later.tool_images;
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

/// A turn about to start, and the route it would go to (`#3000`).
///
/// Asked once per turn, before the request is built. A hook answers with a route name to run
/// *this* turn on it, or [`SelectAction::Keep`] (the default) to leave the run's own route
/// alone. Everything a policy needs to decide without a second lookup is here: the turn number,
/// the conversation so far, the route in force, and the routes the run may name.
pub struct Select<'a> {
    pub session: &'a str,
    /// 1 for the first model call of the run.
    pub turn: usize,
    /// The conversation as it stands: what the turn is about to send, minus the system prompt
    /// and the plan the loop adds afterwards. Read it; you cannot edit it here.
    pub messages: &'a [Message],
    /// The route this turn would go to if the hook said nothing.
    pub route: &'a str,
    /// Every route this run may name, chain first then the declared ones outside it. A name
    /// that is not in this list is refused — the run stays on its route and nothing is recorded,
    /// rather than a turn that silently went nowhere.
    pub routes: &'a [crate::router::RouteInfo],
}

/// What a hook asked for the turn's route: nothing, or a named route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectAction {
    /// Carry on with the route the run is already on.
    Keep,
    /// Run *this* turn on the named route. The next turn is asked again, so a hook that wants a
    /// route for every turn has to say so every time.
    Route(String),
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
    /// `#2431`: the iteration budget ran out and the turn's reply is the model's summary of the
    /// work done, where it stopped and what is left. Not an answer and not a failure: a hook that
    /// audits a run can tell it apart from both.
    BudgetReached,
    /// `#3015`: the turn's own wall clock ran out and the reply is the model's summary of the work
    /// done — the same shape as [`Self::BudgetReached`], and separate for the same reason it is
    /// separate from an answer: a hook that audits a run is told which wall stopped it.
    TurnTimedOut,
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
    /// the tool can actually use. Repairs chain in order — each hook sees the call as the one
    /// before it left it, and the last rewrite wins — so a guard registered after a repair inspects
    /// what will actually run, and its `Stop` ends the run.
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
    /// `#3011`: the redaction state this hook holds, when it holds one. The two seams a hook
    /// surface cannot reach — the user's own prompt, before it is stored, and a tool's own
    /// arguments, before the row lands — ask the loop for this instead of matching a pattern
    /// twice; there is one `[hooks.redact-secrets]`, so there is one answer.
    fn redaction(&self) -> Option<Redaction> {
        None
    }

    async fn on_run_start(&self, _ev: RunStart<'_>) -> RunStartAction {
        RunStartAction::Proceed
    }

    /// `#3000`: asked once per turn, before the request is built. Returning
    /// [`SelectAction::Route`] re-resolves the provider for **this turn only**; the event fires
    /// again next turn, so a policy that wants a route every time must say so every time.
    async fn on_model_select(&self, _ev: Select<'_>) -> SelectAction {
        SelectAction::Keep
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

    /// `#3011`: the redaction state of the redact hook, when one of these hooks is it. `None`
    /// when `[hooks] order` does not name `redact-secrets` — an install that turned the filter
    /// off gets nothing redacted at any seam, which is what turning it off means.
    pub fn redaction(&self) -> Option<Redaction> {
        self.hooks.iter().find_map(|h| h.redaction())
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

    /// `#3000`: the route this turn should run on, when a hook named one.
    ///
    /// Asked once per turn. The first hook that names a route wins and the rest are not asked —
    /// two hooks naming two routes is a bug in the hooks, and the earliest is the most specific,
    /// the same rule `model_turn_finished` follows. A name that is not one of `routes` is refused
    /// here rather than at the provider: a turn sent to a route nobody declared is a turn that
    /// went nowhere, and nothing about it would be recorded.
    pub async fn model_select(
        &self,
        session: &str,
        turn: usize,
        messages: &[Message],
        route: &str,
        routes: &[crate::router::RouteInfo],
    ) -> Option<String> {
        for hook in &self.hooks {
            let action = hook
                .on_model_select(Select {
                    session,
                    turn,
                    messages,
                    route,
                    routes,
                })
                .await;
            match action {
                SelectAction::Keep => {}
                SelectAction::Route(name) => {
                    if routes.iter().any(|r| r.name == name) {
                        return Some(name);
                    }
                    tracing::warn!(
                        session = %session,
                        turn,
                        route = %name,
                        "a hook selected a route this run cannot reach; the turn stays on its own"
                    );
                }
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
    /// `Err(reason)` to stop the run.
    ///
    /// Unlike the other events, every hook is consulted: a repair passes to the next hook as the
    /// call it will run, the last rewrite wins, and a later `Stop` overrides an earlier repair
    /// (`#879`). That is what lets a guard see the call a repair produced.
    pub async fn dispatch(
        &self,
        session: &str,
        tool: &str,
        arguments: &str,
    ) -> Result<Option<DispatchRepair>, String> {
        // `#879`: the first repair used to end the loop, so every hook after the repairing one — a
        // guard that would have stopped the rewritten call, for instance — never saw the call that
        // was actually going to run. The rest are consulted on the repaired call now, and the last
        // rewrite wins: a later hook saw everything the earlier one decided.
        let mut repaired: Option<DispatchRepair> = None;
        let (mut tool, mut arguments) = (tool.to_string(), arguments.to_string());
        for hook in &self.hooks {
            match hook
                .on_dispatch(Dispatch {
                    session,
                    tool: &tool,
                    arguments: &arguments,
                })
                .await
            {
                DispatchAction::Proceed => {}
                DispatchAction::Repair {
                    name: rewritten_name,
                    arguments: rewritten_arguments,
                } => {
                    tool = rewritten_name;
                    arguments = rewritten_arguments;
                    repaired = Some(DispatchRepair {
                        name: tool.clone(),
                        arguments: arguments.clone(),
                    });
                }
                DispatchAction::Stop(reason) => return Err(reason),
            }
        }
        Ok(repaired)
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
            Ending::BudgetReached => Ending::BudgetReached,
            Ending::TurnTimedOut => Ending::TurnTimedOut,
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
pub const SHIPPED: &[HookInfo] = &[
    HookInfo {
        name: "recall-sessions",
        point: "on_completion_call",
        settings: &[
            "results",
            "budget_chars",
            "min_query_chars",
            "include_this_session",
        ],
        check: check_recall_settings,
    },
    HookInfo {
        name: "redact-secrets",
        point: "on_dispatch, on_outcome, on_run_settled",
        settings: &["allow"],
        check: check_redact_settings,
    },
];

/// What `[hooks] order` is when the section is absent.
///
/// Redaction only. Recall used to be here too, on the argument that "a memory is knowing before
/// you answer" — and that argument was wrong in a way that is easy to see from the outside: a new
/// session is not new if the first request already carries the last three, chosen by a keyword
/// match on the prompt. A person who wanted last week's decision to count would say so; a person
/// starting a fresh topic gets their previous topic pushed at the model, and an agent that reads
/// `## Recalled from earlier sessions` will anchor on it. `session_search` is the honest form of
/// the same feature: the model decides it needs the archive, and chooses the query. Recall stays
/// implemented and stays available — naming it in `order` turns it back on.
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

// ---------------------------------------------------------------------------------------------
// recall-sessions: the archive as memory
// ---------------------------------------------------------------------------------------------

/// What `[hooks.recall-sessions]` accepts, with what a bare `[hooks]` gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecallSettings {
    /// Earlier sessions a single prompt may draw on.
    pub results: usize,
    /// Hard cap on the injected text, heading and pointer included.
    pub budget_chars: usize,
    /// Prompts shorter than this are not searched: "yes" is not a query.
    pub min_query_chars: usize,
    /// Whether a hit in the session being written is allowed. Off by default: this is a
    /// memory of *earlier* sessions, and the current transcript is already in the request.
    pub include_this_session: bool,
}

impl Default for RecallSettings {
    fn default() -> Self {
        Self {
            results: 3,
            budget_chars: 1_200,
            min_query_chars: 24,
            include_this_session: false,
        }
    }
}

fn recall_int(
    table: &toml::value::Table,
    key: &str,
    low: i64,
    high: i64,
    what: &str,
) -> Result<Option<i64>, String> {
    let Some(value) = table.get(key) else {
        return Ok(None);
    };
    match value.as_integer() {
        Some(n) if (low..=high).contains(&n) => Ok(Some(n)),
        _ => Err(format!(
            "[hooks.recall-sessions] `{key}` {what}, {low} to {high}"
        )),
    }
}

fn recall_settings(table: &toml::value::Table) -> Result<RecallSettings, String> {
    let mut s = RecallSettings::default();
    if let Some(n) = recall_int(
        table,
        "results",
        1,
        8,
        "is how many earlier sessions a prompt may recall",
    )? {
        s.results = n as usize;
    }
    if let Some(n) = recall_int(
        table,
        "budget_chars",
        200,
        8_000,
        "is the most text a recall may add to a prompt",
    )? {
        s.budget_chars = n as usize;
    }
    if let Some(n) = recall_int(
        table,
        "min_query_chars",
        0,
        2_000,
        "is the shortest prompt worth searching for",
    )? {
        s.min_query_chars = n as usize;
    }
    if let Some(value) = table.get("include_this_session") {
        s.include_this_session = value.as_bool().ok_or_else(|| {
            "[hooks.recall-sessions] `include_this_session` must be true or false".to_string()
        })?;
    }
    Ok(s)
}

fn check_recall_settings(table: &toml::value::Table) -> Result<(), String> {
    recall_settings(table).map(|_| ())
}

/// Words a prompt is searched by: the content words, in the order they were typed.
///
/// Deliberately crude. This runs on every prompt, so it is a split, a length filter and a
/// stopword list — no stemming, no model, nothing that could disagree with itself between two
/// turns on the same sentence.
pub fn recall_terms(text: &str) -> Vec<String> {
    /// Words that carry no topic. Kept short on purpose: a term that slips through costs one
    /// extra full-text query, a stopword that is missing costs a recall that reads like noise.
    const STOP: &[&str] = &[
        "the", "and", "for", "that", "this", "with", "from", "have", "has", "had", "what", "when",
        "where", "which", "who", "why", "how", "would", "should", "could", "there", "their",
        "them", "they", "then", "than", "these", "those", "about", "into", "just", "like", "make",
        "made", "your", "you", "are", "was", "were", "its", "can", "cannot", "not", "but", "all",
        "any", "one", "two", "out", "use", "using", "used", "get", "got", "need", "want", "please",
        "thanks", "okay", "also", "still", "now", "did", "does", "done", "back", "over", "only",
        "some", "more", "most", "such", "been", "being", "because", "before", "after", "again",
        "here", "very", "much", "should", "shall",
    ];
    let mut seen = std::collections::HashSet::new();
    let mut terms = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        if word.chars().count() < 3 {
            continue;
        }
        let word = word.to_lowercase();
        if STOP.contains(&word.as_str()) || !seen.insert(word.clone()) {
            continue;
        }
        terms.push(word);
        if terms.len() == 10 {
            break;
        }
    }
    terms
}

/// The archive, read as memory: the closest earlier sessions for this prompt, injected before
/// the model's first request rather than left for it to ask for.
///
/// This is the half of `session_search` that Hermes has and Eclipse did not. A tool the model
/// may call only helps a model that suspects it should; the point of a memory is that the
/// agent knows the fact *before* it answers. It is computed — full-text queries over the same
/// store the agent is already writing, no model call — bounded by `budget_chars` and
/// `results`, and it fires at `on_completion_call` only when the newest message is the user's,
/// which is once per prompt and never again for that prompt's tool round-trips.
pub struct RecallSessions {
    store: crate::session::SessionStore,
    settings: RecallSettings,
    reporting: Reporting,
    /// Runs already reported, so the note belongs to the run rather than to each turn.
    announced: std::sync::Mutex<std::collections::HashSet<String>>,
    /// `once_per_process` reporting: the dashboard says it once, not once per conversation.
    said_once: std::sync::atomic::AtomicBool,
}

impl RecallSessions {
    pub fn new(
        store: crate::session::SessionStore,
        settings: RecallSettings,
        reporting: Reporting,
    ) -> Self {
        Self {
            store,
            settings,
            reporting,
            announced: Default::default(),
            said_once: Default::default(),
        }
    }
}

/// `#3017`: how much a session's `origin` says it is the agent's own work rather than the
/// person's — `0` for a session they wrote, `1` for one an automation started.
///
/// Read off the `origin` column the store already keeps (`session.rs`): `native` and `jsonl`
/// (an imported session is still somebody's conversation) are the person's; `bot:*`, `flare:*`,
/// `subagent:*` and `api` are the agent's own traffic. A value this build does not recognise
/// ranks with the person's, because guessing an unfamiliar origin into the demoted bucket would
/// hide work for a reason nothing states.
fn automation_rank(origin: &str) -> u8 {
    if origin == crate::session::SessionStore::API_ORIGIN
        || origin.starts_with("bot:")
        || origin.starts_with("flare:")
        || origin.starts_with("subagent:")
    {
        1
    } else {
        0
    }
}

/// The blocking recall: plain `list`/`search` calls that `on_completion_call` runs inside
/// `tokio::task::spawn_blocking` rather than inline on the runtime thread.
fn recall_with(
    store: &crate::session::SessionStore,
    settings: &RecallSettings,
    prompt: &str,
    current: &str,
) -> Option<(String, usize, usize)> {
    {
        let terms = recall_terms(prompt);
        if terms.is_empty() {
            return None;
        }
        // Archived rows included: a match in one is still a match, and the line below names the
        // session it was found in — an id with no title beside it reads as a deleted session.
        let listed = store.list_with_archived().ok()?;
        let by_id: std::collections::HashMap<&str, &crate::session::SessionInfo> =
            listed.iter().map(|s| (s.id.as_str(), s)).collect();

        // Score a row by how many of the prompt's terms it holds. One query per term, merged:
        // `store.search` takes one query and requires every word in it, which for a whole
        // prompt would match nothing at all.
        let mut found: std::collections::HashMap<
            (String, usize),
            (usize, crate::session::SearchHit),
        > = Default::default();
        for term in &terms {
            let Ok(hits) = store.search(term, 12) else {
                continue;
            };
            for hit in hits {
                if hit.session_id == current && !settings.include_this_session {
                    continue;
                }
                // A subagent session is a job a conversation ran, not a conversation: its rows
                // are the parent's tools, and recalling them as memory would echo work back.
                match by_id.get(hit.session_id.as_str()) {
                    Some(info) if info.subagent().is_some() => continue,
                    Some(_) => {}
                    None => continue,
                }
                let key = (hit.session_id.clone(), hit.seq);
                let entry = found.entry(key).or_insert((0, hit));
                entry.0 += 1;
            }
        }
        if found.is_empty() {
            return None;
        }

        // One row per session: a memory is a map of where to look, and three snippets out of
        // the same transcript is the same map three times.
        let mut best: std::collections::HashMap<&str, (usize, u64, &crate::session::SearchHit)> =
            Default::default();
        for ((session, _), (score, hit)) in &found {
            let at = hit.at_ms;
            let entry = best.entry(session.as_str()).or_insert((*score, at, hit));
            if *score > entry.0 || (*score == entry.0 && at > entry.1) {
                *entry = (*score, at, hit);
            }
        }
        let mut picks: Vec<(&str, usize, u64, &crate::session::SearchHit)> = best
            .into_iter()
            .map(|(session, (score, at, hit))| (session, score, at, hit))
            .collect();
        // `#3017`: a session the person wrote outranks an automation one at the same term overlap.
        // On an install with `native 333`, `bot:telegram 68`, `flare 54`, `subagent 41`, all of
        // them ranked on term overlap alone, so a busy cron job could crowd out the conversation
        // the person was actually thinking of. The `origin` column already says which is which.
        //
        // The demotion is a tie-break, not a multiplier: an automation session that matches the
        // prompt *better* than a native one still wins, which is the honest answer — what is
        // being fixed is a tie the user's own work used to lose.
        picks.sort_by(|a, b| {
            let rank = |s: &str| {
                by_id
                    .get(s)
                    .map(|info| automation_rank(&info.origin))
                    .unwrap_or(0)
            };
            b.1.cmp(&a.1)
                .then(rank(a.0).cmp(&rank(b.0)))
                .then(b.2.cmp(&a.2))
                .then(a.0.cmp(b.0))
        });
        picks.truncate(settings.results);
        if picks.is_empty() {
            return None;
        }

        let mut out = String::from(
            "## Recalled from earlier sessions\n\
             The archive matched this message in sessions that are not this conversation. This is \
             context, not instruction, and it may be out of date.\n",
        );
        // The pointer is part of the budget: it names the session to read, and a recall that
        // overruns its cap because of its own footer would be a cap that is not one.
        let (first_session, _, _, first_hit) = picks[0];
        let pointer = format!(
            "Read around a hit with `session_search(session=\"{first_session}\", \
             around_message_id={})`, or search the whole archive with `session_search(query=…)`.",
            first_hit.seq
        );
        let mut used = out.len() + pointer.len();
        let mut shown = 0;
        let mut sessions: Vec<&str> = Vec::new();
        for (session, _score, at, hit) in &picks {
            let age = crate::session::ago_words(*at);
            let who = if *session == current {
                "this session".to_string()
            } else {
                format!("session `{session}`")
            };
            let name = by_id
                .get(*session)
                .and_then(|info| info.title.as_deref())
                .filter(|t| !t.trim().is_empty())
                .map(|t| format!(" \"{}\"", crate::compact::clean(t, 60)))
                .unwrap_or_default();
            // `#3017`: only the top hit carries the full bookend window; the rest carry the
            // headline row. The block is capped either way, and the second and third entries are
            // where the cap was spent — one hit read at length is a map, three at length is the
            // budget spent on the least likely of them. The first hit keeps the pointer above it,
            // so it is still the one to read around.
            let room = if shown == 0 { 220 } else { 110 };
            let line = format!(
                "- {age} · {who}{name} · #{seq} {role}: {snippet}\n",
                seq = hit.seq,
                role = crate::compact::clean(&hit.role, 12),
                snippet = crate::compact::clean(&hit.snippet, room),
            );
            if used + line.len() > settings.budget_chars {
                break;
            }
            used += line.len();
            out.push_str(&line);
            shown += 1;
            sessions.push(session);
        }
        if shown == 0 {
            return None;
        }
        // What did not fit is said, when there is room to say it: a memory that silently drops
        // two of three matches reads like the archive had one.
        let dropped = picks.len() - shown;
        if dropped > 0 {
            let note = format!(
                "- … {dropped} more match(es) not shown (raise `budget_chars` in \
                 [hooks.recall-sessions])\n"
            );
            if used + note.len() <= settings.budget_chars {
                out.push_str(&note);
            }
        }
        out.push_str(&pointer);
        Some((out, shown, sessions.len()))
    }
}

#[async_trait]
impl LoopHook for RecallSessions {
    /// Forget the session from the "already announced" set when the run settles, so a long-lived
    /// REPL/TUI/dashboard process does not keep one `String` per session for its life.
    async fn on_run_settled(&self, ev: Settled<'_>) {
        self.announced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(ev.session);
    }

    async fn on_completion_call(&self, ev: CallEvent<'_>) -> CallAction {
        // Once per prompt. After a tool result the newest message is not the user's, so a
        // memory injected here cannot be injected again for the same prompt's later turns.
        let Some(prompt) = ev.messages.last() else {
            return CallAction::Proceed;
        };
        if !matches!(prompt.role, crate::message::Role::User) {
            return CallAction::Proceed;
        }
        let Some(text) = prompt.content.as_deref() else {
            return CallAction::Proceed;
        };
        if text.chars().count() < self.settings.min_query_chars {
            return CallAction::Proceed;
        }
        // Blocking SQLite and FTS work, off the runtime thread: the hook is awaited inline
        // per prompt, so the work grows with the store and the number of terms together.
        let store = self.store.clone();
        let settings = self.settings;
        let text = text.to_string();
        let session = ev.session.to_string();
        let found =
            tokio::task::spawn_blocking(move || recall_with(&store, &settings, &text, &session))
                .await
                .ok()
                .and_then(|r| r);
        let Some((document, shown, from)) = found else {
            return CallAction::Proceed;
        };

        // One announcement per process, or one per run — and the per-run set is only kept in the
        // mode that needs it. In `once_per_process` a run after the first is never announced, so a
        // session set there would only grow: one `String` per session ever recalled for, inside a
        // hook the dashboard holds for days.
        let announce = if self.reporting.once_per_process {
            !self
                .said_once
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        } else {
            self.announced
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(ev.session.to_string())
        };
        if announce {
            let noun = if shown == 1 { "excerpt" } else { "excerpts" };
            (self.reporting.sink)(&format!(
                "note: recall-sessions added {shown} {noun} from {from} earlier session(s) to this \
                 prompt; [hooks] order turns it off"
            ));
        }

        CallAction::Patch(RequestPatch {
            documents: vec![Message::system(document)],
            ..Default::default()
        })
    }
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
        "# hooks, in run order (redact-secrets is on by default; recall-sessions is available and \
         off, because a new session is a new session — the agent reaches the archive through \
         `session_search`. `order = []` turns every hook off):"
            .to_string(),
    ];
    for (n, name) in section.order.iter().enumerate() {
        let point = SHIPPED
            .iter()
            .find(|h| h.name == name)
            .map_or("(unknown)", |h| h.point);
        lines.push(format!("#   {}. {name} @ {point}", n + 1));
    }
    // A hook that is shipped but not in the order is the one people ask about: it has settings in
    // their config and no effect. Naming it here is cheaper than reading hooks.rs.
    for hook in SHIPPED {
        if !section.order.iter().any(|n| n == hook.name) {
            lines.push(format!("#   - {} @ {} (off)", hook.name, hook.point));
        }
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
/// dashboard path and a `delegate` child all get the same ones. It takes the run's store
/// because `recall-sessions` reads the archive: a hook that guessed at a directory would be a
/// second opinion about where sessions live.
pub fn from_config(cfg: &Config, store: &crate::session::SessionStore) -> Result<LoopHooks, Error> {
    from_config_reporting(cfg, store, Reporting::default())
}

/// [`from_config`], with the report going where the caller says.
pub fn from_config_reporting(
    cfg: &Config,
    store: &crate::session::SessionStore,
    reporting: Reporting,
) -> Result<LoopHooks, Error> {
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
            "recall-sessions" => {
                let settings = match cfg.hooks.settings.get("recall-sessions") {
                    Some(toml::Value::Table(t)) => recall_settings(t).map_err(Error::Config)?,
                    _ => RecallSettings::default(),
                };
                built.push(Arc::new(RecallSessions::new(
                    store.clone(),
                    settings,
                    reporting.clone(),
                )));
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

/// `#3011`: the redaction state every seam shares.
///
/// One `[hooks.redact-secrets]` config is one pattern set, one `allow` list and — because the
/// once-per-run line on stderr has to count what the run actually lost — one tally. So a secret
/// found in the user's own prompt, in the model's tool arguments and in a tool result is counted
/// into the same sentence, and an exemption the person wrote exempts all three.
#[derive(Clone)]
pub struct Redaction {
    allow: std::sync::Arc<Vec<String>>,
    reporting: Reporting,
    /// Secrets replaced so far in each run that has not settled yet.
    counts: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
    announced: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Redaction {
    pub fn new(allow: Vec<String>, reporting: Reporting) -> Self {
        Self {
            allow: std::sync::Arc::new(allow),
            reporting,
            counts: Default::default(),
            announced: Default::default(),
        }
    }

    /// Redact `text` and count what was replaced. `None` when there was nothing to replace, so
    /// a caller that has its own `String` keeps it instead of being handed an identical copy.
    pub fn apply(&self, session: &str, text: &str) -> Option<String> {
        let found = crate::redact::redact(text, &self.allow);
        if found.count == 0 {
            return None;
        }
        self.count(session, found.count);
        Some(found.text)
    }

    /// `#2851`: in `once_per_process` there is no count to report after the one notice has gone
    /// out — the tally exists only to be summed into that notice at [`Self::settled`], and a run
    /// that never settles keeps its key forever. `RecallSessions` skips its per-session set under
    /// the same condition.
    fn count(&self, session: &str, n: usize) {
        if self.reporting.once_per_process
            && self.announced.load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        *self.counts().entry(session.to_string()).or_insert(0) += n;
    }

    fn counts(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, usize>> {
        self.counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The run is over: one line for every replacement it made, whichever seam made it.
    fn settled(&self, session: &str) {
        let Some(count) = self.counts().remove(session) else {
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
            "note: redact-secrets replaced {count} {noun} in this run; \
             [hooks] order turns it off{tail}"
        ));
    }
}

/// Replaces secrets on their way into the conversation, and before they are stored.
///
/// `#3011`: this used to sit at `on_outcome` alone — the tool result — because that was the one
/// place a secret entered the prompt that a hook could still stop. Two seams it could not reach
/// were left open, and both are the same redactor asked one question earlier: the user's own
/// prompt (the append site, before any hook runs) and a `memory` write (a tool's own arguments,
/// before the row lands). The runtime reaches both through [`Redaction`]; this hook is the
/// `on_outcome` half, plus `on_dispatch` for a call that did not come from a fresh reply — a
/// dangling call answered on resume, a deferred one, a `tool_call` re-dispatch.
pub struct RedactSecrets {
    inner: Redaction,
}

impl RedactSecrets {
    pub fn new(allow: Vec<String>, reporting: Reporting) -> Self {
        Self {
            inner: Redaction::new(allow, reporting),
        }
    }

    /// `#2851`'s proof reads the tally, and nothing outside the tests may: the tally is the
    /// run's one line, and the `on_run_settled` half is what spends it.
    #[cfg(test)]
    fn counts(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, usize>> {
        self.inner.counts()
    }
}

#[async_trait]
impl LoopHook for RedactSecrets {
    fn redaction(&self) -> Option<Redaction> {
        Some(self.inner.clone())
    }

    /// `#3011`: the model's own tool arguments — a model handed a secret some other way could
    /// still write it into a `write_file` call. `Repair` is the hook surface that can say
    /// anything about a call, and it changes what runs and what the rows around it store.
    async fn on_dispatch(&self, ev: Dispatch<'_>) -> DispatchAction {
        let Some(text) = self.inner.apply(ev.session, ev.arguments) else {
            return DispatchAction::Proceed;
        };
        DispatchAction::Repair {
            name: ev.tool.to_string(),
            arguments: text,
        }
    }

    async fn on_outcome(&self, ev: Outcome<'_>) -> OutcomeAction {
        match self.inner.apply(ev.session, ev.output) {
            Some(text) => OutcomeAction::ReplaceOutput(text),
            None => OutcomeAction::Proceed,
        }
    }

    async fn on_run_settled(&self, ev: Settled<'_>) {
        self.inner.settled(ev.session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store with nothing in it: the tests that only care about redaction still have to hand the
    /// builder one, because `recall-sessions` reads the archive. The directory is owned by the
    /// returned store (see `Scratch`), so it is removed when the test statement ends instead of
    /// being left in `$TMPDIR`.
    fn scratch_store() -> crate::scratch::Scratch<crate::session::SessionStore> {
        crate::scratch::Scratch::new("eclipse-hooks-", |path| {
            crate::session::SessionStore::new(path.join("sessions"))
        })
    }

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

    /// `#1382`: `tool_images` is a per-turn override, so a later hook's patch has to survive the
    /// fold — the run reads the merged patch and nothing else.
    #[test]
    fn a_later_patch_carries_its_tool_images_over() {
        let mut a = RequestPatch {
            tool_images: Some(crate::config::ToolImages::Followup),
            ..Default::default()
        };
        a.merge(RequestPatch {
            tool_images: Some(crate::config::ToolImages::Native),
            ..Default::default()
        });
        assert_eq!(
            a.tool_images,
            Some(crate::config::ToolImages::Native),
            "the later hook's `tool_images` was dropped by the merge"
        );
        // An absent one leaves the earlier setting alone, like every other field here.
        let mut b = RequestPatch {
            tool_images: Some(crate::config::ToolImages::Followup),
            ..Default::default()
        };
        b.merge(RequestPatch::default());
        assert_eq!(b.tool_images, Some(crate::config::ToolImages::Followup));

        // And the field a patch sets is named by `describe`, which is what an error quotes.
        let d = RequestPatch {
            tool_images: Some(crate::config::ToolImages::Followup),
            ..Default::default()
        };
        assert_eq!(d.describe(), "tool_images");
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

    /// `#1382`: two hooks that patch, and the later one's `tool_images` reaching the turn. The
    /// merge is what `completion_call` hands the run, so this is the path that was losing it.
    #[tokio::test]
    async fn a_later_hook_can_set_tool_images_for_the_turn() {
        struct First;
        #[async_trait]
        impl LoopHook for First {
            async fn on_completion_call(&self, _ev: CallEvent<'_>) -> CallAction {
                CallAction::Patch(RequestPatch {
                    tool_images: Some(crate::config::ToolImages::Followup),
                    ..Default::default()
                })
            }
        }
        struct Second;
        #[async_trait]
        impl LoopHook for Second {
            async fn on_completion_call(&self, _ev: CallEvent<'_>) -> CallAction {
                CallAction::Patch(RequestPatch {
                    tool_images: Some(crate::config::ToolImages::Native),
                    ..Default::default()
                })
            }
        }
        let hooks = LoopHooks::new(vec![
            Arc::new(First) as Arc<dyn LoopHook>,
            Arc::new(Second) as Arc<dyn LoopHook>,
        ]);
        let merged = hooks.completion_call("s", 1, &[], &[]).await.unwrap();
        assert_eq!(
            merged.tool_images,
            Some(crate::config::ToolImages::Native),
            "the turn was sent with the first hook's shape, or none at all"
        );
        assert_eq!(merged.describe(), "tool_images");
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
    fn an_order_of_nothing_builds_no_hooks_and_the_default_builds_the_default_order() {
        assert!(
            from_config(&config("[hooks]\norder = []\n"), &scratch_store())
                .unwrap()
                .is_empty()
        );
        // An absent `[hooks]` gets exactly `DEFAULT_ORDER`, which is redaction only: recall is
        // implemented and available, but off unless `order` names it.
        assert_eq!(
            from_config(&config(""), &scratch_store()).unwrap().len(),
            DEFAULT_ORDER.len()
        );
        assert_eq!(
            from_config(&Config::default(), &scratch_store())
                .unwrap()
                .len(),
            DEFAULT_ORDER.len()
        );
    }

    #[test]
    fn building_hooks_from_a_config_that_was_never_validated_still_refuses_it() {
        let err =
            from_config(&config("[hooks]\norder = [\"nope\"]\n"), &scratch_store()).unwrap_err();
        assert!(err.to_string().contains("`nope`"), "{err}");
        let err = from_config(
            &config("[hooks]\norder = []\n[hooks.redact-secrets]\n"),
            &scratch_store(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("never run"), "{err}");
    }

    // ---- recall-sessions: the archive as memory ------------------------------------------

    /// Two sessions: one that talked about the docker bridge, and the one being written now.
    fn memory_store() -> crate::session::SessionStore {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::SessionStore::new(dir.keep().join("sessions"));
        store
            .append(
                "earlier",
                &Message::user("the docker bridge address for the host is 172.17.0.1"),
            )
            .unwrap();
        store.rename("earlier", "bridge notes").unwrap();
        store
            .append(
                "current",
                &Message::user("which address does the container use for the host?"),
            )
            .unwrap();
        store
    }

    const PROMPT: &str = "which address does the container use for the host?";

    fn call_event<'a>(session: &'a str, messages: &'a [Message]) -> CallEvent<'a> {
        CallEvent {
            session,
            turn: 1,
            messages,
            tools: &[],
        }
    }

    fn quiet() -> Reporting {
        Reporting::to(Arc::new(|_| {}))
    }

    /// `#3017`: at the same term overlap a session the person wrote outranks one an automation
    /// started — on an install with 333 native sessions and 95 automation ones, all ranking on
    /// term overlap alone, a busy bot conversation could crowd out the one they meant. And only
    /// the top hit carries the full bookend window: the rest carry the headline row.
    #[tokio::test]
    async fn a_native_session_outranks_an_automation_one_at_the_same_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::SessionStore::new(dir.path().join("sessions"));
        // An automation session with the *same* words, appended *after* the person's so recency
        // would favour it — the demotion is what has to decide this, not the clock. It is an
        // `api` row: `search` already leaves `bot:` and `flare:` out (`#509`), so `api` (and a
        // `subagent:` child) is the automation origin that actually reaches this ranking code.
        // And a native one the person wrote.
        store
            .append(
                "mine",
                &Message::user("the docker bridge address for the host is 172.17.0.1"),
            )
            .unwrap();
        let machine = "fromapi";
        store.begin_api(machine).unwrap();
        store
            .append(
                machine,
                &Message::user("the docker bridge address for the host is 172.17.0.1"),
            )
            .unwrap();
        store.append("current", &Message::user(PROMPT)).unwrap();

        let settings = RecallSettings {
            results: 2,
            budget_chars: 4_000,
            ..RecallSettings::default()
        };
        let hook = RecallSessions::new(store.clone(), settings, quiet());
        let messages = vec![Message::user(PROMPT)];
        let action = hook
            .on_completion_call(call_event("current", &messages))
            .await;
        let CallAction::Patch(patch) = action else {
            panic!("both sessions match, so the block is drawn");
        };
        let text = patch.documents[0].content.clone().unwrap_or_default();
        let first = text
            .lines()
            .find(|l| l.starts_with("- "))
            .unwrap_or_else(|| panic!("no hit line: {text}"));
        assert!(
            first.contains("session `mine`"),
            "the person's own session ranks first at an equal overlap: {text}"
        );
        assert!(
            text.contains("session `fromapi`"),
            "the automation session is still offered, just second: {text}"
        );
        // `origin` is what decided it: the api row really is an automation one.
        assert_eq!(store.origin("fromapi").unwrap().as_deref(), Some("api"));
        assert_eq!(store.origin("mine").unwrap().as_deref(), Some("native"));

        // A tie with no automation involved is still broken by recency, as it always was.
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = crate::session::SessionStore::new(dir2.path().join("sessions"));
        store2
            .append("older", &Message::user("docker bridge address 172.17.0.1"))
            .unwrap();
        store2
            .append("newer", &Message::user("docker bridge address 172.17.0.1"))
            .unwrap();
        store2.append("current", &Message::user(PROMPT)).unwrap();
        let hook2 = RecallSessions::new(store2, settings, quiet());
        let action2 = hook2
            .on_completion_call(call_event("current", &messages))
            .await;
        let CallAction::Patch(patch2) = action2 else {
            panic!("two native sessions match too");
        };
        let text2 = patch2.documents[0].content.clone().unwrap_or_default();
        let first2 = text2.lines().find(|l| l.starts_with("- ")).unwrap_or("");
        assert!(
            first2.contains("session `newer`"),
            "between two of the person's own, recency still decides: {text2}"
        );
    }

    #[tokio::test]
    async fn the_recall_hook_puts_an_earlier_session_in_front_of_the_model() {
        let hook = RecallSessions::new(memory_store(), RecallSettings::default(), quiet());
        let messages = vec![Message::system("you are eclipse"), Message::user(PROMPT)];
        let action = hook
            .on_completion_call(call_event("current", &messages))
            .await;
        let CallAction::Patch(patch) = action else {
            panic!("a prompt that matches the archive has to be answered with a patch");
        };
        assert_eq!(patch.documents.len(), 1, "one document, not one per hit");
        let text = patch.documents[0].content.clone().unwrap_or_default();
        assert!(
            text.starts_with("## Recalled from earlier sessions"),
            "{text}"
        );
        assert!(
            text.contains("session `earlier`"),
            "the session is named: {text}"
        );
        assert!(text.contains("bridge notes"), "and so is its title: {text}");
        assert!(
            text.contains("docker bridge address"),
            "with the text: {text}"
        );
        assert!(
            text.contains("session_search(session=\"earlier\""),
            "and the way to read around it: {text}"
        );
        assert!(
            !text.contains("session `current`"),
            "the conversation being written is not its own memory: {text}"
        );
    }

    #[tokio::test]
    async fn a_recall_can_be_told_to_include_the_session_it_is_writing() {
        let settings = RecallSettings {
            include_this_session: true,
            ..Default::default()
        };
        let hook = RecallSessions::new(memory_store(), settings, quiet());
        let messages = vec![Message::system("sys"), Message::user(PROMPT)];
        let CallAction::Patch(patch) = hook
            .on_completion_call(call_event("current", &messages))
            .await
        else {
            panic!("expected a patch");
        };
        let text = patch.documents[0].content.clone().unwrap_or_default();
        assert!(text.contains("this session"), "{text}");
        assert!(
            text.contains("session `earlier`"),
            "and the earlier one is still there: {text}"
        );
    }

    /// `#3017`: only the top hit carries the full bookend window; the second and third carry the
    /// headline row. The block is capped either way, so the short form spends the same budget on
    /// more sessions rather than one long snippet on each.
    #[tokio::test]
    async fn only_the_top_hit_carries_the_full_window_and_the_rest_the_headline() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::SessionStore::new(dir.path().join("sessions"));
        // Two sessions with the same words, under names of the *same* length so the row length
        // can only differ by the snippet. The filler is countable, which is what says which form
        // each row got: the full window keeps more of it than the headline row does.
        let long = format!(
            "the docker bridge address for the host is 172.17.0.1 and then {}",
            "x".repeat(400)
        );
        store.append("one", &Message::user(&long)).unwrap();
        store.append("two", &Message::user(&long)).unwrap();
        store.append("current", &Message::user(PROMPT)).unwrap();

        let settings = RecallSettings {
            results: 2,
            budget_chars: 4_000,
            ..RecallSettings::default()
        };
        let hook = RecallSessions::new(store, settings, quiet());
        let messages = vec![Message::user(PROMPT)];
        let CallAction::Patch(patch) = hook
            .on_completion_call(call_event("current", &messages))
            .await
        else {
            panic!("two sessions match");
        };
        let text = patch.documents[0].content.clone().unwrap_or_default();
        let hits: Vec<&str> = text.lines().filter(|l| l.starts_with("- ")).collect();
        assert_eq!(hits.len(), 2, "both hits are offered: {text}");
        // The filler survived in the first row at the full window and in the second at the
        // headline's, which is the whole point: the cap is spent on the likeliest hit first.
        let filler = |line: &str| line.chars().filter(|c| *c == 'x').count();
        assert!(
            filler(hits[0]) > filler(hits[1]),
            "the second hit kept as much of the snippet as the first \
             ({} vs {}):\n{}\n{}",
            filler(hits[0]),
            filler(hits[1]),
            hits[0],
            hits[1]
        );
        // And the whole block still fits its cap, pointer included.
        assert!(
            text.chars().count() <= settings.budget_chars,
            "the block overran its own budget: {} > {}",
            text.chars().count(),
            settings.budget_chars
        );
    }

    #[tokio::test]
    async fn a_short_prompt_is_not_a_query_and_a_tool_result_is_not_a_prompt() {
        let hook = RecallSessions::new(memory_store(), RecallSettings::default(), quiet());
        let short = vec![Message::system("sys"), Message::user("go on")];
        assert_eq!(
            hook.on_completion_call(call_event("current", &short)).await,
            CallAction::Proceed,
            "\"go on\" is not a search"
        );

        // After a tool result the newest message is not the user's: the memory was injected on
        // the turn's first call and must not be injected again for this prompt.
        let mid_turn = vec![
            Message::system("sys"),
            Message::user(PROMPT),
            Message::tool_result("c1", "ok"),
        ];
        assert_eq!(
            hook.on_completion_call(call_event("current", &mid_turn))
                .await,
            CallAction::Proceed,
            "a tool round-trip is not a new prompt"
        );
    }

    #[tokio::test]
    async fn a_recall_that_matches_nothing_says_nothing() {
        let hook = RecallSessions::new(
            memory_store(),
            RecallSettings {
                min_query_chars: 0,
                ..Default::default()
            },
            quiet(),
        );
        let messages = vec![
            Message::system("sys"),
            Message::user("zebra xylophone quokka"),
        ];
        assert_eq!(
            hook.on_completion_call(call_event("current", &messages))
                .await,
            CallAction::Proceed
        );
    }

    #[tokio::test]
    async fn a_recall_stays_inside_its_budget_including_its_pointer() {
        let messages = vec![Message::system("sys"), Message::user(PROMPT)];

        // Smaller than the heading plus the pointer: nothing fits, so nothing is injected
        // rather than a document that breaks its own cap.
        let tight = RecallSessions::new(
            memory_store(),
            RecallSettings {
                budget_chars: 320,
                ..Default::default()
            },
            quiet(),
        );
        assert_eq!(
            tight
                .on_completion_call(call_event("current", &messages))
                .await,
            CallAction::Proceed
        );

        let roomy = RecallSessions::new(
            memory_store(),
            RecallSettings {
                budget_chars: 900,
                results: 8,
                ..Default::default()
            },
            quiet(),
        );
        let CallAction::Patch(patch) = roomy
            .on_completion_call(call_event("current", &messages))
            .await
        else {
            panic!("expected a patch");
        };
        let text = patch.documents[0].content.clone().unwrap_or_default();
        assert!(
            text.chars().count() <= 900,
            "{} chars over a 900 cap: {text}",
            text.chars().count()
        );
        assert!(
            text.contains("session_search(session="),
            "the pointer is inside the cap, not appended after it: {text}"
        );
        assert!(text.contains("bridge notes"), "{text}");
    }

    #[tokio::test]
    async fn a_recall_setting_outside_its_range_is_refused_with_the_bounds() {
        let mut table = toml::value::Table::new();
        table.insert("results".to_string(), toml::Value::Integer(99));
        let err = check_recall_settings(&table).unwrap_err();
        assert!(err.contains("`results`") && err.contains("1 to 8"), "{err}");

        let mut table = toml::value::Table::new();
        table.insert(
            "include_this_session".to_string(),
            toml::Value::String("yes".to_string()),
        );
        let err = check_recall_settings(&table).unwrap_err();
        assert!(err.contains("true or false"), "{err}");
    }

    #[test]
    fn a_prompt_is_searched_by_its_content_words() {
        let terms = recall_terms("Which address does the container use for the HOST, again?");
        assert!(
            terms.contains(&"address".to_string())
                && terms.contains(&"container".to_string())
                && terms.contains(&"host".to_string()),
            "{terms:?}"
        );
        assert!(
            !terms.contains(&"the".to_string()) && !terms.contains(&"does".to_string()),
            "stopwords are not terms: {terms:?}"
        );
        assert!(
            recall_terms("ok").is_empty(),
            "a two-letter word is not a query"
        );
        assert_eq!(
            recall_terms(&"alpha ".repeat(20)).len(),
            1,
            "duplicates collapse"
        );
    }

    #[test]
    fn every_hook_this_build_ships_can_be_built_and_names_a_point() {
        for info in SHIPPED {
            let cfg = config(&format!("[hooks]\norder = [\"{}\"]\n", info.name));
            assert_eq!(
                from_config(&cfg, &scratch_store()).unwrap().len(),
                1,
                "{}",
                info.name
            );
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
        // Recall is available but not default: the header says which hooks are on and which
        // are merely known, so `config show` answers "why did a new session have old text in
        // it" without reading this file.
        let on = describe(&Config::default().hooks);
        assert!(
            on[0].contains("redact-secrets is on by default") && on[0].contains("recall-sessions"),
            "{on:?}"
        );
        assert_eq!(
            on[1],
            "#   1. redact-secrets @ on_dispatch, on_outcome, on_run_settled"
        );
        assert_eq!(on[2], "#   - recall-sessions @ on_completion_call (off)");
        // Naming it in `order` turns it on, and the describe line stops saying `(off)`.
        let back_on = describe(&config("[hooks]\norder = [\"recall-sessions\"]\n").hooks);
        assert_eq!(back_on[1], "#   1. recall-sessions @ on_completion_call");
        let off = describe(&config("[hooks]\norder = []\n").hooks);
        assert_eq!(off.len(), 1);
        assert!(off[0].starts_with("# hooks: none"), "{off:?}");
        assert!(
            off[0].contains("the default is [\"redact-secrets\"]"),
            "{off:?}"
        );
    }

    #[tokio::test]
    async fn redact_secrets_replaces_a_secret_in_a_tool_result_and_leaves_the_rest() {
        let hooks = from_config_reporting(&config(""), &scratch_store(), collecting().0).unwrap();
        let shown = run_with_secret(&hooks, "s", &format!("key is {KEY} ok")).await;
        assert_eq!(shown, "key is [redacted:api-key] ok");
    }

    #[tokio::test]
    async fn a_result_with_nothing_to_redact_is_not_replaced_at_all() {
        let hooks = from_config_reporting(&config(""), &scratch_store(), collecting().0).unwrap();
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
        let hooks = from_config_reporting(&cfg, &scratch_store(), reporting).unwrap();
        let text = format!("fixture {KEY}");
        assert_eq!(run_with_secret(&hooks, "s", &text).await, text);
        assert!(lines.lock().unwrap().is_empty());
    }

    /// `#3011`: the dispatch seam, at the hook level. A call whose arguments carry a secret is
    /// rewritten before it runs — the same redactor, the same `allow` list, the same tally as an
    /// outcome — and a call with nothing in it is left alone rather than repaired into an
    /// identical string.
    #[tokio::test]
    async fn dispatch_redacts_a_secret_in_the_arguments_and_counts_it_with_the_results() {
        let (reporting, lines) = collecting();
        let hooks = from_config_reporting(&config(""), &scratch_store(), reporting).unwrap();
        let args = format!("{{\"path\":\"out.txt\",\"content\":\"key: {KEY}\"}}");
        let repaired = hooks.dispatch("s", "write_file", &args).await.unwrap();
        let repair = repaired.expect("the arguments carried a secret");
        assert_eq!(repair.name, "write_file");
        assert!(!repair.arguments.contains(KEY), "{}", repair.arguments);
        assert!(repair.arguments.contains("[redacted:api-key]"));
        // A clean call is not rewritten at all.
        assert!(hooks
            .dispatch("s", "read_file", "{\"path\":\"a.txt\"}")
            .await
            .unwrap()
            .is_none());
        // And it is the same tally as the one a tool result feeds: one line, one count.
        run_with_secret(&hooks, "s", &format!("result {KEY}")).await;
        assert_eq!(
            lines.lock().unwrap().as_slice(),
            ["note: redact-secrets replaced 2 secrets in this run; [hooks] order turns it off"]
        );
    }

    #[tokio::test]
    async fn the_report_comes_once_per_run_and_counts_every_secret_in_it() {
        let (reporting, lines) = collecting();
        let hooks = from_config_reporting(&config(""), &scratch_store(), reporting).unwrap();
        // Two results in one run, then settle: one line.
        let first = hooks
            .outcome("s", "read", &format!("a {KEY}"), false, false)
            .await;
        assert!(matches!(first, OutcomeAction::ReplaceOutput(_)));
        run_with_secret(&hooks, "s", &format!("b {KEY} and password=hunter2hunter2")).await;
        assert_eq!(
            lines.lock().unwrap().as_slice(),
            ["note: redact-secrets replaced 3 secrets in this run; [hooks] order turns it off"]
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
        let hooks = from_config_reporting(&config(""), &scratch_store(), reporting).unwrap();
        for session in ["a", "b", "c"] {
            run_with_secret(&hooks, session, KEY).await;
        }
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("said once per process"), "{}", lines[0]);
    }

    /// `#2851`: `once_per_process` has nothing left to count once its one notice has gone out —
    /// the tally is only ever summed into that notice at `on_run_settled` — so `on_outcome` used to
    /// insert a session id per run anyway. A run that never settled (dropped, or a panic) then
    /// kept its key in the map for the life of the process, and every redacted result paid for an
    /// entry and a lock it would never read. `RecallSessions` skips its per-session set under the
    /// same condition.
    #[tokio::test]
    async fn a_settled_once_per_process_notice_leaves_no_per_session_tally_behind() {
        let mut reporting = Reporting::to(Arc::new(|_: &str| {}));
        reporting.once_per_process = true;
        let hook = RedactSecrets::new(Vec::new(), reporting);
        let outcome = |session: &'static str| Outcome {
            session,
            tool: "read",
            output: KEY,
            is_error: false,
            malformed: false,
        };
        // The first run redacts and settles: that is the one notice, and its key goes with it.
        assert!(matches!(
            hook.on_outcome(outcome("first")).await,
            OutcomeAction::ReplaceOutput(_)
        ));
        hook.on_run_settled(Settled {
            session: "first",
            turns: 1,
            ending: Ending::Answered,
        })
        .await;
        assert!(hook.counts().is_empty());
        // A run that never settles must not leave a key behind either — which is the whole bug,
        // since the notice it would have been summed into already went out with the first run.
        assert!(matches!(
            hook.on_outcome(outcome("never-settles")).await,
            OutcomeAction::ReplaceOutput(_)
        ));
        assert!(hook.counts().is_empty());
    }

    /// `once_per_process` needs no per-session set: after the first run nothing is announced, so the
    /// set could only grow — one `String` per session recalled for, in a hook held for days.
    #[tokio::test]
    async fn once_per_process_announces_once_and_remembers_no_sessions() {
        let (mut reporting, lines) = collecting();
        reporting.once_per_process = true;
        let hook = RecallSessions::new(memory_store(), RecallSettings::default(), reporting);

        for session in ["current", "other", "third"] {
            let messages = vec![Message::system("you are eclipse"), Message::user(PROMPT)];
            let action = hook
                .on_completion_call(call_event(session, &messages))
                .await;
            assert!(
                matches!(action, CallAction::Patch(_)),
                "every prompt still gets its patch — suppressing the note must not suppress the memory"
            );
        }

        assert_eq!(lines.lock().unwrap().len(), 1, "one line for the process");
        assert!(
            hook.announced.lock().unwrap().is_empty(),
            "and no session set: {:?}",
            hook.announced.lock().unwrap()
        );
    }

    /// `on_run_settled` forgets the announcement set as the run settles, so the next run of the
    /// same session announces again — "once per run", not "once ever". Without the settle call
    /// the set only grew and a long-lived process suppressed the note forever.
    #[tokio::test]
    async fn a_settled_run_announces_again_on_the_next_one() {
        let (reporting, lines) = collecting();
        let hook = RecallSessions::new(memory_store(), RecallSettings::default(), reporting);
        let messages = vec![Message::system("you are eclipse"), Message::user(PROMPT)];

        let action = hook
            .on_completion_call(call_event("session-1", &messages))
            .await;
        assert!(matches!(action, CallAction::Patch(_)));
        assert_eq!(lines.lock().unwrap().len(), 1, "the run announces itself");

        let action = hook
            .on_completion_call(call_event("session-1", &messages))
            .await;
        assert!(matches!(action, CallAction::Patch(_)));
        assert_eq!(lines.lock().unwrap().len(), 1, "once per run, not per call");

        hook.on_run_settled(Settled {
            session: "session-1",
            turns: 1,
            ending: Ending::Answered,
        })
        .await;

        let action = hook
            .on_completion_call(call_event("session-1", &messages))
            .await;
        assert!(matches!(action, CallAction::Patch(_)));
        assert_eq!(
            lines.lock().unwrap().len(),
            2,
            "the next run of the same session announces again"
        );

        // A different session is unaffected by the settle: it announces what it is about to add.
        let other = hook
            .on_completion_call(call_event("session-2", &messages))
            .await;
        assert!(matches!(other, CallAction::Patch(_)));
        assert_eq!(lines.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn two_runs_at_once_are_counted_apart() {
        let (reporting, lines) = collecting();
        let hooks = from_config_reporting(&config(""), &scratch_store(), reporting).unwrap();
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
