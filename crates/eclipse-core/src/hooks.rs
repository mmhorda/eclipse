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
}

impl RequestPatch {
    pub fn is_empty(&self) -> bool {
        self.preamble.is_none()
            && self.temperature.is_none()
            && self.max_tokens.is_none()
            && self.tool_choice.is_none()
            && self.active_tools.is_none()
            && self.extra_params.is_empty()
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

    pub async fn dispatch(&self, session: &str, tool: &str, arguments: &str) -> Option<String> {
        for hook in &self.hooks {
            if let DispatchAction::Stop(reason) = hook
                .on_dispatch(Dispatch {
                    session,
                    tool,
                    arguments,
                })
                .await
            {
                return Some(reason);
            }
        }
        None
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
}
