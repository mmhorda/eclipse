//! The agent runtime: model <-> tool loop with session persistence.

use crate::config::{process_env, Config, EnvFn};
use crate::error::{Error, Result};
use crate::hooks::LoopHooks;
use crate::message::Message;
use crate::plugins::{self, Hooks, Plugins};
use crate::provider::{ChatProvider, OpenAiProvider};
use crate::session::SessionStore;
use crate::tools::{Approver, ToolRegistry, ToolSource};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::Instrument;

/// Progress notifications emitted while a prompt is being processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    ToolCall {
        name: String,
        arguments: String,
    },
    ToolResult {
        name: String,
        output: String,
        is_error: bool,
    },
    /// A piece of assistant text, as generated. Only sent by streaming providers; may be
    /// followed by tool calls instead of a final [`Message`](Self::Message).
    Delta(String),
    /// A piece of reasoning/thinking text, as generated.
    ReasoningDelta(String),
    /// A fragment of a tool call's JSON arguments, as generated.
    ToolCallDelta {
        index: u64,
        json: String,
    },
    /// Complete assistant text for this turn (always sent, streamed or not).
    Message(String),
    /// Older turns were left out of the request to respect
    /// `provider.context_budget_tokens`. Sent when the amount changes, not on every call.
    /// `summarized` is true when the system prompt carries a model-written (approximate)
    /// summary of them; otherwise it carries the plain trim note, and `summary_error` says
    /// why a summary attempt failed (it is `None` if none was attempted, e.g. disabled).
    ContextTrimmed {
        turns: usize,
        messages: usize,
        summarized: bool,
        summary_error: Option<String>,
        /// What happened with the session's stored memory (`<id>.memory.json`).
        memory: MemoryStatus,
        /// What the bounded judgement pass did, when the config asked for it.
        judgement: JudgementStatus,
    },
    /// What one provider request cost, sent once per request (so a turn with tool calls
    /// reports each request, which is what the numbers are actually about).
    TurnStats {
        usage: crate::usage::TurnUsage,
        /// Estimated size of the prompt that was assembled: the conversation, the system
        /// prompt and any trim note. Compare with [`Self::TurnStats::budget_tokens`].
        context_tokens: usize,
        /// The configured budget; 0 when no budget is set.
        budget_tokens: usize,
    },
}

/// How a run used the session's long-term memory sidecar when it had to trim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryStatus {
    /// Memory was not involved: no summary attempted, or the attempt failed (nothing is
    /// ever stored then).
    NotUsed,
    /// A stored summary covering the dropped turns was reused: no provider request.
    Reused,
    /// A fresh summary was generated and written to the sidecar.
    Saved,
    /// A fresh summary was generated and used, but writing the sidecar failed (the run
    /// is unaffected); carries the reason.
    SaveFailed(String),
}

/// What the bounded judgement pass did on this request.
///
/// It is the only part of compaction that can spend a provider request and the only part that can
/// put a sentence into the handoff that the transcript did not write, so what it did — and what
/// disqualified it — is reported rather than silent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgementStatus {
    /// The config did not ask for it.
    Off,
    /// Grounded bullets went into the handoff.
    Used { bullets: usize },
    /// The model answered and the validator refused the answer (a loop, an ungrounded name, or
    /// nothing usable); carries the reason.
    Rejected(String),
    /// The call itself did not produce an answer (timeout, provider error).
    Failed(String),
}

/// How much of the dropped turns the judgement pass reads: a digest of about this many
/// characters, never the transcript.
pub const JUDGEMENT_DIGEST_CHARS: usize = 7_000;

/// The one summarisation attempt a run may make.
enum Summary {
    Untried,
    Done {
        /// What the summary covers.
        covered: crate::context::Trimmed,
        input_cut: bool,
        text: String,
        memory: MemoryStatus,
    },
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub session_id: String,
    pub reply: String,
    /// The route hops made to get this answer, oldest first. Empty when the first route
    /// answered, and always empty without a `fallback` chain: nothing hopped, so nothing is said.
    pub hops: Vec<crate::router::Hop>,
    /// The subagents this run started through `delegate`, in the order they finished, with
    /// what each cost. Kept apart from the run's own usage on purpose: a child's tokens are not
    /// the parent's. Empty when nothing was delegated.
    pub children: Vec<crate::tools_delegate::ChildRun>,
}

/// One route as the agent holds it: the name it answers to, the settings it was built from and
/// the provider that talks to it. Routes are built once, when the agent is.
#[derive(Clone)]
pub struct AgentRoute {
    pub name: String,
    pub config: crate::config::ProviderConfig,
    pub provider: Arc<dyn ChatProvider>,
}

/// What a run talks to: the provider, plus the router behind it when there is one, so the
/// hops can be read after the run.
struct RunProvider {
    provider: Arc<dyn ChatProvider>,
    router: Option<Arc<crate::router::Router>>,
}

/// What one run may differ in from the agent and the config. `Default` means "nothing
/// differs" — the agent's own budget and gate.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Stop after this many model <-> tool round-trips. `None` uses the agent's own budget
    /// (which comes from `[agent] max_iterations`). 0 is read as 1: a run allowed no request
    /// is not a run, and a silent no-op is the worst way to say that.
    pub max_iterations: Option<usize>,
}

impl RunOptions {
    /// The budget a run actually gets.
    fn budget(&self, configured: usize) -> usize {
        self.max_iterations.unwrap_or(configured).max(1)
    }
}

/// The configured system prompt followed by each plugin's prompt fragments, separated by a
/// blank line. Fragments are additive only: a plugin cannot rewrite or drop the prompt.
pub struct Agent {
    provider: Arc<dyn ChatProvider>,
    /// The provider configuration this agent was built from, kept only so that a model chosen
    /// at runtime can be turned into a provider again. `None` for an agent built around a
    /// provider it cannot rebuild (tests, embedders), which is why `set_model` can refuse.
    provider_cfg: Option<crate::config::ProviderConfig>,
    /// The chain behind `provider`, in try order. Empty unless a `fallback` chain or a pinned
    /// route is in use, which is how "no routes configured" stays exactly the old behaviour:
    /// no router is built and the one provider is called directly.
    routes: Vec<AgentRoute>,
    /// Where `routes` came from, for the readout ("pinned" is not "fell back").
    chain_source: crate::config::ChainSource,
    /// A model chosen for this agent after construction: `--model`, or `/model` in an
    /// interface. `None` means "whatever the configuration says".
    /// Shared with the `delegate` tool, so a child sent to the selected route uses the model
    /// the user switched to as well.
    model_override: Arc<Mutex<Option<String>>>,
    /// A route chosen at runtime, by `/model`'s provider step: the next run starts from it and
    /// the rest of the chain follows in configured order. `None` means the first route, which is
    /// what a chain is without anyone choosing.
    route_override: Arc<Mutex<Option<String>>>,
    /// The provider for auxiliary work the agent does on its own behalf — the summary of
    /// trimmed turns today. A separate slot rather than a second `Agent`, because an aux task
    /// is one request with its own model, not a run: it has no tools, no session and no
    /// approval. Defaults to the main provider, so nothing changes until something sets it.
    /// `[provider] aux = "cheap"` fills it from a route by name ([`Agent::with_aux_route`]).
    aux: Arc<dyn ChatProvider>,
    /// The route `aux` came from; `None` when it is the selected route's own provider.
    aux_name: Option<String>,
    /// `[provider] delegate`, for the role table; the tool itself holds the routes.
    delegate_name: Option<String>,
    /// Include prompts/arguments/results in spans. Off by default.
    trace_content: bool,
    /// A cassette to record or replay, per run. None = a live run.
    cassette: Option<crate::cassette::CassetteTarget>,
    /// The recorder built for the run in flight; read after the run to save.
    last_recorder: Mutex<Option<Arc<crate::cassette::RecordingProvider>>>,
    tools: Arc<ToolRegistry>,
    store: SessionStore,
    system_prompt: String,
    max_iterations: usize,
    context_budget_tokens: usize,
    context_summarize: bool,
    /// Ask one model one bounded question about *why* the dropped turns went the way they did,
    /// and keep the answer only if it survives [`crate::compact::clean_judgement`].
    judge: bool,
    /// How long that one call may take. Its *length* is bounded by the validator
    /// ([`crate::compact::JUDGEMENT_MAX_BULLETS`] bullets of
    /// [`crate::compact::JUDGEMENT_BULLET_CHARS`] characters), not by a token knob: the provider
    /// trait has no per-call cap, and a fake one in the config would be a lie.
    judge_timeout: std::time::Duration,
    /// Turns kept verbatim at the tail when a request no longer fits; the first turn is kept
    /// whole as well when what is left can pay for it.
    protect_last_n: usize,
    /// Share of the window at which a request is compacted when no explicit budget is set.
    /// 0 turns the threshold off.
    compact_at: f64,
    /// A window to assume when the endpoint advertises none (0 = assume nothing).
    window_tokens: usize,
    /// Hard cap on the compiled handoff that stands in for the dropped middle.
    handoff_chars: usize,
    /// What the endpoint said it can hold, or 0 for "it did not say". Written by whoever
    /// probed it — at startup, and again after a `/model` switch — and read by the loop, so
    /// the rail and the readout can never disagree.
    advertised_window: std::sync::atomic::AtomicUsize,
    lock_wait: std::time::Duration,
    /// What loaded for this configuration; empty unless `[plugins] enabled` names some.
    plugins: Plugins,
    /// In-process hooks; empty by default, which is why adding the surface changed nothing.
    hooks: Arc<crate::hooks::LoopHooks>,
    /// Stop the run after this many consecutive tool calls that could not be used (0 = off).
    max_malformed_calls: usize,
    /// How many of one turn's tool calls may be in flight at once (1 = one at a time).
    tool_concurrency: usize,
    /// The context files this agent was built with: kept so `eclipse context show` can print
    /// exactly what went into the prompt, paths and byte counts included.
    context: crate::context_files::Context,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Wraps the run's approver so that concurrent tool calls still ask one at a time, in the
/// order they reached the prompt. Without it, two `ask` tools in one turn would race for the
/// terminal or the dashboard dialog — and the second answer would resolve the first prompt.
struct SerialApprover<'a> {
    inner: &'a dyn Approver,
    gate: tokio::sync::Mutex<()>,
}

/// What one run is, apart from what it has already done. Bundled because `drive` taking
/// nine loose arguments would be a signature nobody reads.
struct RunCtx<'a> {
    session: &'a str,
    /// The provider this run talks to. Resolved per run rather than read off the agent, so a
    /// model chosen at runtime takes effect on the next run without rebuilding the agent —
    /// and so M12 can put a route table here instead of one provider.
    provider: &'a dyn ChatProvider,
    prompt: &'a str,
    approver: &'a dyn Approver,
    on_event: &'a (dyn Fn(AgentEvent) + Send + Sync),
    cancel: &'a crate::cancel::Cancel,
    opts: &'a RunOptions,
    /// What tools that start children need to know about this run.
    scope: &'a crate::tools::RunScope,
    /// Which route this run is talking through (for the chat span).
    route_name: &'a str,
}

#[async_trait::async_trait]
impl Approver for SerialApprover<'_> {
    async fn approve(&self, tool: &str, summary: &str) -> bool {
        let _held = self.gate.lock().await;
        self.inner.approve(tool, summary).await
    }
}

/// The tool registry a configuration produces: built-ins with their policies, the tools of
/// any enabled plugin, the `memory` tool, the two skill tools, `delegate` (policy
/// `[tools] delegate`) and, when a scripts directory can be worked out, `script` (policy
/// `[tools] script`), minus everything named in `[tools] disabled`.
///
/// [`Agent::from_config_with_env`] and `eclipse tools list` both call this. That is the whole
/// point of it: a listing built by a second code path would eventually describe a registry the
/// agent does not have.
pub fn registry_for(
    cfg: &Config,
    loaded: &Plugins,
    workspace: &Path,
    env: EnvFn,
    problems: &mut Vec<String>,
) -> ToolRegistry {
    // A listing is never run, so there is nothing for hooks to act on.
    registry_sharing_model(
        cfg,
        loaded,
        workspace,
        env,
        problems,
        Arc::default(),
        LoopHooks::default(),
    )
}

/// [`registry_for`], with the cell a `--model` choice is written to, so the `delegate` tool
/// sees a model switched after the registry was built, and the loop hooks its children run
/// with (the parent's, so a subagent's tool output is not the one place a secret gets by).
fn registry_sharing_model(
    cfg: &Config,
    loaded: &Plugins,
    workspace: &Path,
    env: EnvFn,
    problems: &mut Vec<String>,
    model: Arc<Mutex<Option<String>>>,
    hooks: LoopHooks,
) -> ToolRegistry {
    // What a child gets is this registry built the same way without `delegate`: same policies,
    // same `[tools] disabled`, same plugin tools and hooks, same workspace. Built here, once,
    // so a child is made without the configuration or the environment at hand.
    let child_tools = base_registry(cfg, loaded, workspace, env, &mut Vec::new(), None).with_hooks(
        Hooks::new(loaded.hooks(), workspace.to_path_buf(), cfg.profile_name()),
    );
    let delegate = cfg.sessions_dir(env).ok().map(|dir| {
        // `chain.delegate`, not `cfg.provider.delegate`: the chain applies the rule that a pin
        // wins, so a child asked for no route goes where the run itself is allowed to go. The
        // pin is passed too, so a call cannot name a route the pin ruled out.
        let pinned_route = |source: crate::config::ChainSource, selected: &Option<String>| {
            (source == crate::config::ChainSource::Pinned)
                .then(|| selected.clone())
                .flatten()
        };
        let (routes, selected, delegate, pinned) = match cfg.chain() {
            Ok(chain) => {
                let selected = chain.routes.first().map(|r| r.name.clone());
                let pinned = pinned_route(chain.source, &selected);
                (
                    cfg.declared_routes(),
                    selected,
                    chain.delegate.as_ref().map(|r| r.name.clone()),
                    pinned,
                )
            }
            Err(_) => (
                cfg.declared_routes(),
                None,
                cfg.provider.delegate.clone(),
                None,
            ),
        };
        crate::tools_delegate::DelegateTool::new(
            Arc::new(crate::tools_delegate::ConfigRoutes::new(
                routes,
                loaded.provider_profiles(),
                delegate,
                selected.unwrap_or_else(|| crate::config::DEFAULT_ROUTE.to_string()),
                pinned,
                model,
            )),
            Arc::new(child_tools),
            SessionStore::new(dir),
            crate::tools_delegate::DelegateSettings {
                max_output_bytes: cfg.tools.max_output_bytes,
                max_malformed_calls: cfg.agent.max_consecutive_malformed_tool_calls,
                tool_concurrency: cfg.tools.concurrency,
                lock_wait: std::time::Duration::from_secs(cfg.sessions.lock_wait_secs),
            },
        )
        .with_hooks(hooks)
    });
    base_registry(cfg, loaded, workspace, env, problems, delegate)
}

fn base_registry(
    cfg: &Config,
    loaded: &Plugins,
    workspace: &Path,
    env: EnvFn,
    problems: &mut Vec<String>,
    delegate: Option<crate::tools_delegate::DelegateTool>,
) -> ToolRegistry {
    let roots = crate::skills::roots_for(cfg, env, loaded, workspace);
    let mut registry = ToolRegistry::from_config_full(
        &cfg.tools,
        workspace.to_path_buf(),
        roots.clone(),
        cfg.scripts_dir(env),
    );
    // Before the plugin tools are matched against the built-in names, so a plugin that
    // claims `delegate` is refused like one that claims `shell`.
    if let Some(delegate) = delegate {
        registry.register(Arc::new(delegate), cfg.tools.delegate);
    }
    let builtin = registry.names();
    let (plugin_tools, plugin_problems) =
        loaded.tools(workspace, cfg.tools.max_output_bytes, &builtin);
    problems.extend(plugin_problems);
    for offered in plugin_tools {
        registry.register_with_source(
            offered.tool,
            offered.policy,
            ToolSource::Plugin(offered.plugin),
        );
    }

    // The memory tool writes MEMORY.md, which is the agent's own file rather than the user's
    // data: it is registered as `allow` so remembering a fact does not turn every turn into an
    // approval prompt. Every change is reported in the transcript anyway.
    if let Some(dir) = cfg.memory_dir(env) {
        let memory = crate::memory::Memory::new(
            dir.join(&cfg.user.memory_file),
            cfg.user.memory_budget_chars,
        );
        registry.register(
            Arc::new(crate::tools_memory::MemoryTool::new(memory)),
            crate::config::Policy::Allow,
        );
    }

    // `session_search` reads the session archive this run is already writing: a compiled
    // handoff cites rows as `[#N]`, and a citation nobody can follow is worse than no citation.
    // Reading is `allow`; it writes nothing and shows the model nothing it was not just given.
    if let Ok(dir) = cfg.sessions_dir(env) {
        registry.register(
            Arc::new(crate::tools_session::SessionSearchTool::new(
                SessionStore::new(dir),
            )),
            crate::config::Policy::Allow,
        );
    }

    // `cronjob_manage` writes `cron/jobs.toml`, the same file `eclipse cron` reads and the timer
    // executes. Scheduling work is not the agent's own file the way MEMORY.md is: it is the
    // user's time and the user's model budget, spent later without them there to say no. `ask`.
    if let Some(root) = crate::config::home_root(env) {
        registry.register(
            Arc::new(crate::tools_cron::CronTool::new(root)),
            crate::config::Policy::Ask,
        );
    }

    // `skill_view` only reads a file inside a skill the agent was invited to read, so it is
    // `allow`. `skill_manage` writes the user's skills directory, which is not the agent's own
    // file the way MEMORY.md is, so it is `ask`. Skills do not contribute tools of their own:
    // `ToolSource::Skill` stays unused until there is an honest way for one to.
    registry.register(
        Arc::new(crate::tools_skills::SkillViewTool::new(roots.clone())),
        crate::config::Policy::Allow,
    );
    if crate::skills::user_root(&roots).is_some() {
        registry.register(
            Arc::new(crate::tools_skills::SkillManageTool::new(roots)),
            crate::config::Policy::Ask,
        );
    }

    // `[tools] disabled` is applied last: a plugin tool's name is only known once plugins have
    // loaded, and the list must be able to name any of them.
    let unknown = registry.disable(&cfg.tools.disabled);
    if !unknown.is_empty() {
        problems.push(format!(
            "`[tools] disabled` names no registered tool: {}. Available: {}",
            unknown.join(", "),
            registry.names().join(", ")
        ));
    }

    // `[tools] deferred` is applied at the same point and for the same reason: a plugin tool has
    // no name until plugins have loaded. This also registers `tool_search` / `tool_describe` /
    // `tool_call` — but only if something was actually deferred, so a config that defers nothing
    // does not carry three tools with nothing to reach.
    let unmatched = registry.defer(&cfg.tools.deferred);
    if !unmatched.is_empty() {
        problems.push(format!(
            "`[tools] deferred` matches no registered tool: {}. Available: {}",
            unmatched.join(", "),
            registry.names().join(", ")
        ));
    }
    registry
}

impl Agent {
    pub fn new(
        provider: Arc<dyn ChatProvider>,
        tools: Arc<ToolRegistry>,
        store: SessionStore,
        system_prompt: String,
        max_iterations: usize,
    ) -> Self {
        Self {
            provider_cfg: None,
            routes: Vec::new(),
            chain_source: crate::config::ChainSource::Default,
            model_override: Arc::default(),
            route_override: Arc::default(),
            aux: Arc::clone(&provider),
            aux_name: None,
            delegate_name: None,
            provider,
            tools,
            store,
            system_prompt,
            max_iterations: max_iterations.max(1),
            context_budget_tokens: 0,
            protect_last_n: crate::context::DEFAULT_PROTECT_LAST_N,
            compact_at: crate::config::ContextPolicyConfig::default().compact_at,
            window_tokens: 0,
            handoff_chars: 6_000,
            advertised_window: std::sync::atomic::AtomicUsize::new(0),
            context_summarize: false,
            judge: false,
            judge_timeout: std::time::Duration::from_secs(20),
            lock_wait: crate::session::LOCK_WAIT,
            plugins: Plugins::default(),
            hooks: Arc::new(crate::hooks::LoopHooks::default()),
            max_malformed_calls: 0,
            tool_concurrency: 1,
            context: crate::context_files::Context::default(),
            trace_content: false,
            cassette: None,
            last_recorder: Mutex::default(),
            locks: Mutex::default(),
        }
    }

    /// Stop a run after `iterations` model <-> tool round-trips. This is the agent's own
    /// budget (`[agent] max_iterations`); a single run overrides it with
    /// [`RunOptions::max_iterations`]. 0 is read as 1.
    pub fn with_max_iterations(mut self, iterations: usize) -> Self {
        self.max_iterations = iterations.max(1);
        self
    }

    /// The budget this agent gives a run that asks for none.
    pub fn max_iterations(&self) -> usize {
        self.max_iterations
    }

    /// How many of one turn's tool calls may be in flight at once. 0 is read as 1; results
    /// are committed in the order the model emitted the calls either way.
    pub fn with_tool_concurrency(mut self, n: usize) -> Self {
        self.tool_concurrency = n.max(1);
        self
    }

    /// Include prompts, arguments and results in tracing spans. Off by default: the transcript
    /// already shows them, and the spans exist for timing and routing.
    pub fn with_trace_content(mut self, on: bool) -> Self {
        self.trace_content = on;
        self
    }

    pub fn trace_content(&self) -> bool {
        self.trace_content
    }

    /// Record every request and reply of this agent's next run to a cassette file.
    /// The cassette is taken as `<state>/cassettes/<name>.json`.
    pub fn with_cassette_recording(mut self, name: &str, path: std::path::PathBuf) -> Self {
        self.cassette = Some(crate::cassette::CassetteTarget::Recording {
            name: name.to_string(),
            path,
        });
        self
    }

    /// Replay every request of this agent's next run from a cassette file, failing at the
    /// first divergence. The cassette is loaded here, so an unreadable one is a build error,
    /// not a runtime surprise.
    pub fn with_cassette_replay(mut self, path: std::path::PathBuf) -> Result<Self> {
        let cassette = crate::cassette::Cassette::load(&path)?;
        self.cassette = Some(crate::cassette::CassetteTarget::Replay(cassette));
        Ok(self)
    }

    /// The recorder for the run just finished, if this agent recorded one — with its name
    /// and path, for the caller to save. Consumed.
    pub fn take_cassette_recording(
        &self,
    ) -> Option<(
        Arc<crate::cassette::RecordingProvider>,
        String,
        std::path::PathBuf,
    )> {
        let recorder = self.last_recorder.lock().ok()?.take()?;
        match self.cassette.as_ref()? {
            crate::cassette::CassetteTarget::Recording { name, path } => {
                Some((recorder, name.clone(), path.clone()))
            }
            _ => None,
        }
    }

    /// The tool gate this agent runs with.
    pub fn tool_concurrency(&self) -> usize {
        self.tool_concurrency
    }

    /// Register the loop hooks this agent runs. Hooks run in the order given; see
    /// [`crate::hooks`] for what they may do and why they must be cheap.
    pub fn with_hooks(mut self, hooks: crate::hooks::LoopHooks) -> Self {
        self.hooks = Arc::new(hooks);
        self
    }

    /// How many loop hooks are registered.
    pub fn hook_count(&self) -> usize {
        self.hooks.len()
    }

    /// Stop the run after `n` consecutive unusable tool calls. 0 leaves it off.
    pub fn with_max_malformed_calls(mut self, n: usize) -> Self {
        self.max_malformed_calls = n;
        self
    }

    /// The plugins this agent loaded, including any that failed to load and why.
    pub fn plugins(&self) -> &Plugins {
        &self.plugins
    }

    /// Every tool the model can call, in registry order — what the CLI banner lists.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.advertised_names()
    }

    /// The context budget this agent trims to (0 = no budget set).
    ///
    /// An explicit `provider.context_budget_tokens` wins, because a person who wrote a number
    /// meant it. Otherwise it is `[context] compact_at` of the model's window — advertised by
    /// the endpoint, else `window_tokens`, else nothing. A window nobody stated is never
    /// guessed at: a request is not shortened on a fiction.
    pub fn context_budget(&self) -> usize {
        if self.context_budget_tokens > 0 {
            return self.context_budget_tokens;
        }
        let policy = crate::config::ContextPolicyConfig {
            compact_at: self.compact_at,
            protect_last_n: self.protect_last_n,
            judge: self.judge,
            judge_timeout_secs: self.judge_timeout.as_secs(),
            window_tokens: self.window_tokens,
            handoff_chars: self.handoff_chars,
        };
        policy.budget_for(self.context_window())
    }

    /// True when a number was written in `provider.context_budget_tokens`, which wins over
    /// anything a window implies — a person who wrote a rail meant that rail.
    pub fn context_budget_is_configured(&self) -> bool {
        self.context_budget_tokens > 0
    }

    /// The model's window as this process understands it: what the endpoint advertised, else
    /// what `[context] window_tokens` says, else 0 = unknown.
    pub fn context_window(&self) -> usize {
        if self.window_tokens > 0 {
            return self.window_tokens;
        }
        self.advertised_window
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Estimated tokens the tool definitions cost in every request. The loop charges this to
    /// the budget before it plans the windows, and `eclipse context` prints it, so the two
    /// numbers cannot drift apart.
    pub fn tool_spec_tokens(&self) -> usize {
        let specs = serde_json::to_string(&self.tools.specs()).unwrap_or_default();
        crate::context::estimate_text_tokens(&specs)
    }

    /// Record what the endpoint says it can hold. Called by whoever probes it — startup, and
    /// again after a model switch — so a rail derived from a window follows the model.
    pub fn set_advertised_window(&self, tokens: usize) {
        self.advertised_window
            .store(tokens, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record the plugin set this agent was built with (used by
    /// [`from_config_with_env`](Self::from_config_with_env) and by tests).
    pub fn with_plugins(mut self, loaded: Plugins) -> Self {
        self.plugins = loaded;
        self
    }

    /// How long a run waits for another process holding the same session. 0 = fail on the
    /// first refusal.
    pub fn with_lock_wait(mut self, wait: std::time::Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    /// Bound each request to roughly this many estimated tokens (0 = no limit); see
    /// [`crate::context`].
    pub fn with_context_budget(mut self, tokens: usize) -> Self {
        self.context_budget_tokens = tokens;
        self
    }

    /// `[context]`: the share of the model's window at which a request is compacted, the
    /// turns kept verbatim at the tail, and a window to assume when nobody advertises one.
    pub fn with_context_policy(
        mut self,
        compact_at: f64,
        protect_last_n: usize,
        window_tokens: usize,
        handoff_chars: usize,
    ) -> Self {
        self.compact_at = compact_at;
        self.protect_last_n = protect_last_n;
        self.window_tokens = window_tokens;
        self.handoff_chars = handoff_chars;
        self
    }

    /// The character budget for a compiled handoff: `[context] handoff_chars`, but never more
    /// than a quarter of the request's own rail. A handoff that competes with the protected tail
    /// for the same window is a second context problem rather than a fix for the first.
    pub fn handoff_budget(&self) -> usize {
        let rail_chars = self.context_budget().saturating_mul(4);
        let share = if rail_chars == 0 {
            self.handoff_chars
        } else {
            rail_chars / 4
        };
        self.handoff_chars.min(share).max(200)
    }

    /// How many turns stay verbatim at the tail when the budget is exceeded (0 is read as 1:
    /// the newest turn is never dropped).
    pub fn with_protect_last_n(mut self, turns: usize) -> Self {
        self.protect_last_n = turns;
        self
    }

    /// When trimming happens, summarise the dropped turns instead of only noting that they
    /// are gone: reuse the session's stored memory (`<id>.memory.json`) if it still covers
    /// them, otherwise make one extra provider request per run and store the result.
    /// Off by default here;
    /// [`from_config`](Self::from_config) takes it from `provider.context_summarize`.
    pub fn with_context_summary(mut self, on: bool) -> Self {
        self.context_summarize = on;
        self
    }

    /// Ask one small model one bounded question about the dropped turns, and let its answer into
    /// the handoff when it survives the validator. Off by default: it is the only part of
    /// compaction that spends a provider request, so it is opt-in the same way the summary is.
    pub fn with_judgement(mut self, on: bool, timeout: std::time::Duration) -> Self {
        self.judge = on;
        self.judge_timeout = timeout;
        self
    }

    /// Remember the provider configuration, so a model chosen at runtime can become a
    /// provider again. Called by [`Agent::from_config_with_env`]; an agent built any other way
    /// has no configuration to rebuild from and says so if asked to switch model.
    pub fn with_provider_config(mut self, cfg: crate::config::ProviderConfig) -> Self {
        self.provider_cfg = Some(cfg);
        self
    }

    /// Use a chain of routes. The first is the route this agent's model, `/model` and `models`
    /// listing refer to; with `Fallback` or `Pinned` a [`Router`](crate::router::Router) is
    /// built over the chain for each run. Called by [`Agent::from_config_with_env`].
    pub fn with_routes(
        mut self,
        routes: Vec<AgentRoute>,
        source: crate::config::ChainSource,
    ) -> Self {
        if let Some(first) = routes.first() {
            self.provider = Arc::clone(&first.provider);
            self.aux = Arc::clone(&first.provider);
            self.aux_name = None;
            self.provider_cfg = Some(first.config.clone());
        }
        if source != crate::config::ChainSource::Default {
            self.routes = routes;
        }
        self.chain_source = source;
        self
    }

    /// The settings of the selected route: `[provider]` unless a pin or a chain says otherwise.
    pub fn selected_config(&self) -> Option<&crate::config::ProviderConfig> {
        self.provider_cfg.as_ref()
    }

    /// What the selected route says the model that will answer next can hold. `None` when it
    /// says nothing usable, which is not an error: the caller keeps whatever budget it had.
    /// Asked after a model switch, because the window belongs to the model, not to the process.
    pub async fn advertised_context_window(&self, timeout: std::time::Duration) -> Option<usize> {
        let cfg = self.selected_config()?;
        let model = self.model().unwrap_or_else(|| cfg.model.clone());
        crate::provider::advertised_context_window(
            &cfg.base_url,
            cfg.api_key.as_deref(),
            &model,
            timeout,
        )
        .await
    }

    /// Where the route chain came from.
    pub fn chain_source(&self) -> crate::config::ChainSource {
        self.chain_source
    }

    /// The routes a run will try, in order, with the model each serves. A single entry named
    /// `default` when no chain is configured; empty for an agent built around a bare provider.
    pub fn route_infos(&self) -> Vec<crate::router::RouteInfo> {
        let selected_model = self.model();
        let info = |name: &str, cfg: &crate::config::ProviderConfig, first: bool| {
            crate::router::RouteInfo {
                name: name.to_string(),
                model: match (&selected_model, first) {
                    (Some(m), true) => m.clone(),
                    _ => cfg.model.clone(),
                },
                endpoint: cfg.base_url.clone(),
            }
        };
        if self.routes.is_empty() {
            return self
                .provider_cfg
                .iter()
                .map(|c| info(crate::config::DEFAULT_ROUTE, c, true))
                .collect();
        }
        // Chosen route first, then the rest in configured order: the same order a run tries
        // them in, so the list cannot disagree with what the next run does.
        let chosen = self.selected_index();
        (0..self.routes.len())
            .map(|k| {
                let i = (chosen + k) % self.routes.len();
                let r = &self.routes[i];
                info(&r.name, &r.config, i == chosen)
            })
            .collect()
    }

    /// Send the agent's own auxiliary requests (the trimmed-turn summary) to a different
    /// provider. The agent does the rest of the work with the main one.
    pub fn with_aux_provider(mut self, aux: Arc<dyn ChatProvider>) -> Self {
        self.aux = aux;
        self.aux_name = None;
        self
    }

    /// Send auxiliary work to the route `[provider] aux` names. The route's own settings
    /// (timeout, retries) govern the request: a dead aux route spends its own `max_retries`,
    /// and the summary then falls back to the plain trim note. It has no router and no chain,
    /// because a summary is not worth walking one.
    pub fn with_aux_route(self, route: AgentRoute) -> Self {
        let name = route.name;
        let mut agent = self.with_aux_provider(route.provider);
        agent.aux_name = Some(name);
        agent
    }

    /// Which route each role uses: [`crate::router::role_table`] over what this agent holds.
    pub fn roles(&self) -> Vec<crate::router::RoleRoute> {
        let selected = self
            .routes
            .first()
            .map(|r| r.name.as_str())
            .unwrap_or(crate::config::DEFAULT_ROUTE);
        crate::router::role_table(
            self.aux_name.as_deref(),
            self.delegate_name.as_deref(),
            selected,
            self.chain_source == crate::config::ChainSource::Pinned,
        )
    }

    /// Record the route `[provider] delegate` names, for the role table. The `delegate` tool
    /// is what uses it; this only lets the readouts say so.
    pub fn with_delegate_route(mut self, name: Option<String>) -> Self {
        self.delegate_name = name;
        self
    }

    /// Share the cell `--model` / `/model` writes with whoever else needs to see it. The
    /// `delegate` tool reads the same cell, built before the agent exists.
    pub fn with_model_cell(mut self, cell: Arc<Mutex<Option<String>>>) -> Self {
        self.model_override = cell;
        self
    }

    pub fn aux_provider(&self) -> &Arc<dyn ChatProvider> {
        &self.aux
    }

    /// The model this agent will use next: the one chosen at runtime, else the one the selected
    /// route is configured with.
    pub fn model(&self) -> Option<String> {
        if let Some(model) = self.model_override.lock().ok().and_then(|m| m.clone()) {
            return Some(model);
        }
        self.effective_cfg().map(|c| c.model.clone())
    }

    /// Which route a run starts from: the one `/model` chose, or the first.
    fn selected_index(&self) -> usize {
        self.route_override
            .lock()
            .ok()
            .and_then(|name| {
                name.as_ref()
                    .and_then(|n| self.routes.iter().position(|r| &r.name == n))
            })
            .unwrap_or(0)
    }

    /// The settings of the route a run will start from. `provider_cfg` when no chain is in use,
    /// which is every agent that has one provider.
    fn effective_cfg(&self) -> Option<crate::config::ProviderConfig> {
        match self.routes.get(self.selected_index()) {
            Some(route) => Some(route.config.clone()),
            None => self.provider_cfg.clone(),
        }
    }

    /// Choose the route the next runs start from, by name. `None` goes back to the first.
    ///
    /// The model chosen for the previous route is cleared with it: a model is a name one endpoint
    /// serves, and carrying it to another endpoint is how a run fails with a 404 halfway through.
    /// The name is checked here, where the person is, so a typo does not wait for a turn to fail.
    pub fn set_route(&self, name: Option<&str>) -> Result<()> {
        if let Some(name) = name {
            if !self.routes.iter().any(|r| r.name == name) {
                let known: Vec<&str> = self.routes.iter().map(|r| r.name.as_str()).collect();
                return Err(Error::Config(if known.is_empty() {
                    format!("no route `{name}`: this agent has no route chain")
                } else {
                    format!("no route `{name}`; configured: {}", known.join(", "))
                }));
            }
            if let Ok(mut slot) = self.model_override.lock() {
                *slot = None;
            }
        }
        if let Ok(mut slot) = self.route_override.lock() {
            *slot = name.map(str::to_string);
        }
        Ok(())
    }

    /// What the endpoint behind `route` says it serves, or the selected one when `None`. This is
    /// the provider step of `/model`: choosing where to look comes before choosing what.
    pub async fn list_models_for(&self, route: Option<&str>) -> Result<Vec<String>> {
        let cfg = match route {
            Some(name) => self
                .routes
                .iter()
                .find(|r| r.name == name)
                .map(|r| r.config.clone())
                .ok_or_else(|| Error::Config(format!("no route `{name}`")))?,
            None => self.effective_cfg().ok_or_else(|| {
                Error::Config("this agent was not built from a provider configuration".into())
            })?,
        };
        crate::provider::list_models(
            &cfg.base_url,
            cfg.api_key.as_deref(),
            std::time::Duration::from_secs(4),
        )
        .await
    }

    /// Use `model` from the next run on, leaving the configuration file alone. `None` clears
    /// the choice and goes back to whatever the configuration says.
    ///
    /// The provider is built here rather than at the start of the run so that a model the
    /// server cannot actually be asked for fails now, where the person is, instead of in the
    /// middle of a turn. It does not touch a run already in flight: that one keeps the
    /// provider it started with.
    pub fn set_model(&self, model: Option<String>) -> Result<()> {
        if let Some(name) = &model {
            let Some(cfg) = self.effective_cfg() else {
                return Err(Error::Config(format!(
                    "cannot switch to `{name}`: this agent was not built from a provider \
                     configuration"
                )));
            };
            let mut cfg = cfg;
            cfg.model = name.clone();
            // Build it once to prove the name is acceptable; the result is dropped and the run
            // will build its own.
            OpenAiProvider::with_profiles(&cfg, &self.plugins.provider_profiles())?;
        }
        if let Ok(mut slot) = self.model_override.lock() {
            *slot = model;
        }
        Ok(())
    }

    /// What the configured server says it serves. Empty when it answers with nothing usable;
    /// an error when it cannot be reached, because "no models" and "wrong address" are
    /// different problems and deserve different words.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        self.list_models_for(None).await
    }

    /// The provider for the next run: the override applied to the stored configuration, or the
    /// one this agent was built with, behind a fresh [`Router`](crate::router::Router) when a
    /// chain is in use. Fresh per run, because the router's state is the run's record of which
    /// routes have already failed.
    fn provider_for_run(&self) -> Result<RunProvider> {
        let chosen = self.selected_index();
        let first = match (
            self.model_override.lock().ok().and_then(|m| m.clone()),
            self.effective_cfg(),
        ) {
            (Some(model), Some(cfg)) => {
                let mut cfg = cfg;
                cfg.model = model;
                let provider: Arc<dyn ChatProvider> = Arc::new(
                    OpenAiProvider::with_profiles(&cfg, &self.plugins.provider_profiles())
                        .map_err(|e| self.name_route(chosen, e))?,
                );
                provider
            }
            // No model chosen: the provider as it was built — the agent's own for the first
            // route, that route's for any other.
            _ => match self.routes.get(chosen) {
                Some(route) => Arc::clone(&route.provider),
                None => Arc::clone(&self.provider),
            },
        };
        if self.routes.is_empty() {
            let run_provider = RunProvider {
                provider: first,
                router: None,
            };
            return self.wrap_with_cassette(run_provider);
        }
        // The chosen route first, the rest of the chain behind it in configured order: a chain
        // is a list of places to try, and choosing one says where to try first, not that the
        // others stopped existing.
        let entries = (0..self.routes.len())
            .map(|k| {
                let i = (chosen + k) % self.routes.len();
                let r = &self.routes[i];
                crate::router::RouterEntry {
                    name: r.name.clone(),
                    provider: if i == chosen {
                        Arc::clone(&first)
                    } else {
                        Arc::clone(&r.provider)
                    },
                }
            })
            .collect();
        let router = Arc::new(crate::router::Router::new(entries)?);
        let run_provider = RunProvider {
            provider: router.clone(),
            router: Some(router),
        };
        self.wrap_with_cassette(run_provider)
    }

    /// Wrap the run's provider in the cassette target, if one is set. The recorder is kept on
    /// the agent so the caller can save it after the run; the replay provider is built fresh
    /// per run because a cassette answers from its own state.
    fn wrap_with_cassette(&self, run_provider: RunProvider) -> Result<RunProvider> {
        let Some(target) = &self.cassette else {
            return Ok(run_provider);
        };
        match target {
            crate::cassette::CassetteTarget::Recording { .. } => {
                let recorder = Arc::new(crate::cassette::RecordingProvider::new(Arc::clone(
                    &run_provider.provider,
                )));
                *self.last_recorder.lock().unwrap() = Some(Arc::clone(&recorder));
                Ok(RunProvider {
                    provider: recorder,
                    router: run_provider.router.clone(),
                })
            }
            crate::cassette::CassetteTarget::Replay(cassette) => Ok(RunProvider {
                provider: Arc::new(crate::cassette::ReplayProvider::new(cassette.clone())),
                router: None,
            }),
        }
    }

    /// Say which route a construction error belongs to, once there is more than one to confuse.
    fn name_route(&self, index: usize, e: Error) -> Error {
        match (self.routes.get(index), e) {
            (Some(route), Error::Config(m)) => {
                Error::Config(format!("route `{}`: {m}", route.name))
            }
            (_, e) => e,
        }
    }

    /// The main provider, for callers that compare it with [`Self::aux_provider`].
    pub fn provider_ref(&self) -> &Arc<dyn ChatProvider> {
        &self.provider
    }

    /// The context files gathered for this agent (`AGENT.md`, `USER.md`, `MEMORY.md`) and the skills index, in
    /// injection order, with what was truncated or dropped.
    pub fn context(&self) -> &crate::context_files::Context {
        &self.context
    }

    pub fn with_context(mut self, ctx: crate::context_files::Context) -> Self {
        self.context = ctx;
        self
    }

    pub fn from_config(cfg: &Config) -> Result<Self> {
        Self::from_config_with_env(cfg, &process_env)
    }

    /// Build the whole agent from config: the provider (with its wire profile), the tool
    /// registry (built-ins plus any enabled plugin tools), the plugin hooks, the system
    /// prompt (with any plugin prompt fragments) and the session store for this profile.
    pub fn from_config_with_env(cfg: &Config, env: EnvFn) -> Result<Self> {
        Self::from_config_reporting(cfg, env, crate::hooks::Reporting::default())
    }

    /// [`Agent::from_config_with_env`], with the loop hooks of `[hooks]` reporting where
    /// `reporting` says rather than on stderr for every run. The one hook set built here goes
    /// to the agent and to every subagent it starts.
    pub fn from_config_reporting(
        cfg: &Config,
        env: EnvFn,
        reporting: crate::hooks::Reporting,
    ) -> Result<Self> {
        let chain = cfg.chain()?;
        let mut loaded = plugins::load(&cfg.plugins_dirs(env), &cfg.plugins.enabled)
            .with_scripts_dir(cfg.scripts_dir(env));
        let mut routes = Vec::with_capacity(chain.routes.len());
        for route in &chain.routes {
            let provider = OpenAiProvider::with_profiles(
                &route.config,
                &loaded.provider_profiles(),
            )
            .map_err(|e| match (chain.source, e) {
                (crate::config::ChainSource::Default, e) => e,
                (_, Error::Config(m)) => Error::Config(format!("route `{}`: {m}", route.name)),
                (_, e) => e,
            })?;
            routes.push(AgentRoute {
                name: route.name.clone(),
                config: route.config.clone(),
                provider: Arc::new(provider),
            });
        }
        // The first route's settings govern what is per-agent rather than per-request: the
        // context budget and whether trimmed turns are summarised.
        let selected = chain
            .routes
            .first()
            .map(|r| r.config.clone())
            .unwrap_or_default();

        let workspace = cfg.workspace_root(env);
        let mut problems = std::mem::take(&mut loaded.problems);
        let model_cell: Arc<Mutex<Option<String>>> = Arc::default();
        let loop_hooks = crate::hooks::from_config_reporting(cfg, reporting)?;
        let mut registry = registry_sharing_model(
            cfg,
            &loaded,
            &workspace,
            env,
            &mut problems,
            Arc::clone(&model_cell),
            loop_hooks.clone(),
        );
        loaded.problems = problems;
        let hooks = Hooks::new(loaded.hooks(), workspace, cfg.profile_name());
        registry = registry.with_hooks(hooks);

        let store = SessionStore::new(cfg.sessions_dir(env)?);
        // The layered context: the configured prompt, the AGENT.md files found from the
        // workspace, plugin fragments, then USER.md, MEMORY.md and the skills index.
        let ctx = crate::context_files::for_config(cfg, env, &loaded);
        let prompt =
            crate::context_files::assemble(&cfg.agent.system_prompt, &ctx, &loaded.prompts());
        let first_provider = routes
            .first()
            .map(|r| Arc::clone(&r.provider))
            .ok_or_else(|| Error::Config("no provider route is configured".into()))?;
        // A provider of its own, so the aux request never shares a usage slot with the turn.
        let aux = match &chain.aux {
            Some(route) => {
                let provider =
                    OpenAiProvider::with_profiles(&route.config, &loaded.provider_profiles())
                        .map_err(|e| match e {
                            Error::Config(m) => {
                                Error::Config(format!("aux route `{}`: {m}", route.name))
                            }
                            e => e,
                        })?;
                Some(AgentRoute {
                    name: route.name.clone(),
                    config: route.config.clone(),
                    provider: Arc::new(provider),
                })
            }
            None => None,
        };
        let agent = Self::new(
            first_provider,
            Arc::new(registry),
            store,
            prompt,
            cfg.agent.max_iterations,
        )
        .with_context(ctx)
        .with_max_malformed_calls(cfg.agent.max_consecutive_malformed_tool_calls)
        .with_tool_concurrency(cfg.tools.concurrency)
        .with_context_budget(selected.context_budget_tokens)
        .with_context_summary(selected.context_summarize)
        .with_judgement(
            cfg.context.judge,
            std::time::Duration::from_secs(cfg.context.judge_timeout_secs.max(1)),
        )
        .with_context_policy(
            cfg.context.compact_at,
            cfg.context.protect_last_n,
            cfg.context.window_tokens,
            cfg.context.handoff_chars,
        )
        .with_lock_wait(std::time::Duration::from_secs(cfg.sessions.lock_wait_secs))
        .with_routes(routes, chain.source)
        .with_model_cell(model_cell)
        .with_delegate_route(chain.delegate.as_ref().map(|r| r.name.clone()))
        .with_hooks(loop_hooks)
        .with_plugins(loaded)
        .with_trace_content(cfg.agent.trace_content);
        Ok(match aux {
            Some(aux) => agent.with_aux_route(aux),
            None => agent,
        })
    }

    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// Serialises runs on the same session so concurrent prompts cannot interleave
    /// their messages (which would break tool-call/result pairing in the history).
    async fn lock_session(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, l| Arc::strong_count(l) > 1);
            locks.entry(id.to_string()).or_default().clone()
        };
        lock.lock_owned().await
    }

    /// If a previous run was interrupted between a tool-call message and its results,
    /// answer the unanswered calls so the provider accepts the history again.
    fn repair_dangling_tool_calls(&self, id: &str, history: &mut Vec<Message>) -> Result<()> {
        let Some(last_call) = history.iter().rposition(|m| !m.tool_calls.is_empty()) else {
            return Ok(());
        };
        let missing: Vec<String> = history[last_call]
            .tool_calls
            .iter()
            .filter(|c| {
                !history[last_call + 1..]
                    .iter()
                    .any(|m| m.tool_call_id.as_deref() == Some(c.id.as_str()))
            })
            .map(|c| c.id.clone())
            .collect();
        for call_id in missing {
            let msg = Message::tool_result(call_id, "interrupted before the tool finished");
            self.store.append(id, &msg)?;
            history.push(msg);
        }
        Ok(())
    }

    /// Compile the dropped middle into the note that replaces it.
    ///
    /// The one question the judgement pass asks. Bounded on purpose: the answer may carry
    /// *reasons*, not facts — the digest already carries those, and the validator throws away
    /// anything that names something the digest does not contain.
    const JUDGEMENT_PROMPT: &'static str = "\
You are compacting a long conversation for another agent. Below is a deterministic digest of the \
turns being dropped from its context: the user's own asks and the assistant lines that already \
carried decision language.

Write at most 8 bullets, each on its own line starting with `- `, saying WHY the work went the way \
it did: the reasoning that settled something, the constraint that decided it, the option that was \
ruled out and why. Not which files were touched and not which commands ran; the digest already \
carries those.

Rules, and an answer that breaks them is thrown away whole:
- every path, port, dotted name, version, hex id or ENV_NAME you write must appear in the digest;
- no preamble, no headings, no description of your own task;
- if the digest does not support a reason, do not write it.
";

    /// Ask one model one bounded question about the dropped turns, and keep only what survives
    /// [`crate::compact::clean_judgement`].
    ///
    /// The digest is redacted before it leaves (`redact::redact`), so turning the pass on cannot
    /// leak a key that happened to sit in a tool result. A timeout, a provider error, an empty
    /// answer or a rejected answer are all `Err` with the reason: the deterministic handoff ships
    /// either way and says nothing about the failure, which is reported on the event instead.
    async fn judge(&self, dropped: &[Message]) -> std::result::Result<String, String> {
        let raw = crate::compact::compile_digest(
            dropped,
            &crate::compact::Limits::default(),
            JUDGEMENT_DIGEST_CHARS,
        );
        let digest = crate::redact::redact(&raw, &[]).text;
        if digest.trim().is_empty() {
            return Err("nothing in the dropped turns to judge".to_string());
        }
        let request = [
            Message::system(Self::JUDGEMENT_PROMPT),
            Message::user(format!("DIGEST:\n{digest}")),
        ];
        let reply =
            match tokio::time::timeout(self.judge_timeout, self.aux.chat(&request, &[])).await {
                Err(_) => {
                    return Err(format!(
                        "the judgement call did not answer within {}s",
                        self.judge_timeout.as_secs()
                    ))
                }
                Ok(Err(e)) => return Err(format!("the judgement call failed: {e}")),
                Ok(Ok(reply)) => reply,
            };
        crate::compact::clean_judgement(reply.content.as_deref().unwrap_or_default(), &digest)
    }

    /// Deterministic and local: the same dropped turns produce the same bytes, so this can run
    /// on every request without costing a token or a round trip. `handoff_chars` bounds it, and
    /// the trim note stays underneath so the count of turns left out is still stated in the same
    /// words it always was.
    ///
    /// A handoff already stored for *exactly* this range is reused rather than recompiled, and a
    /// fresh one is stored on the way out. Failing to store it is not worth a warning or an
    /// event: it is a cache of a computation that costs milliseconds, and the note ships either
    /// way.
    ///
    /// The judgement pass is the only part of this that can reach a provider, it is opt-in, and
    /// its answer goes in as a section the compute half owns — the compiled body is written the
    /// same way with or without it.
    async fn compiled_note(
        &self,
        session_id: Option<&str>,
        history: &[Message],
        dropped: std::ops::Range<usize>,
        trimmed: crate::context::Trimmed,
    ) -> (String, JudgementStatus) {
        let stored = session_id
            .and_then(|id| self.store.readable_memory(id))
            .and_then(|m| m.usable_handoff().cloned())
            .filter(|h| h.covers(trimmed.turns, trimmed.messages));
        if let Some(h) = stored {
            let status = match &h.judgement {
                Some(j) => JudgementStatus::Used {
                    bullets: j.text.lines().count(),
                },
                None => JudgementStatus::Off,
            };
            return (
                format!("{}\n\n{}", h.text, crate::context::compiled_tail(trimmed)),
                status,
            );
        }
        let turns = &history[dropped];
        let (status, judgement) = if self.judge {
            match self.judge(turns).await {
                Ok(text) => (
                    JudgementStatus::Used {
                        bullets: text.lines().count(),
                    },
                    Some(text),
                ),
                Err(why) => {
                    let status = match why.starts_with("the judgement call") {
                        true => JudgementStatus::Failed(why),
                        false => JudgementStatus::Rejected(why),
                    };
                    (status, None)
                }
            }
        } else {
            (JudgementStatus::Off, None)
        };
        let options = crate::compact::Options {
            verbatim_users: None,
            judgement: judgement.as_deref(),
            ..crate::compact::Options::new(session_id.unwrap_or_default(), self.handoff_budget())
        };
        let handoff = crate::compact::compile(turns, &options);
        if handoff.trim().is_empty() {
            return (crate::context::trim_note(trimmed), status);
        }
        if let Some(id) = session_id {
            let kept = judgement.map(|text| crate::session::Judgement {
                text,
                model: self.aux_name.clone().unwrap_or_else(|| "aux".to_string()),
                generated_at_ms: crate::session::now_ms(),
            });
            let _ = self.store.save_handoff(id, trimmed, &handoff, kept);
        }
        (
            format!("{handoff}\n\n{}", crate::context::compiled_tail(trimmed)),
            status,
        )
    }

    /// Ask the auxiliary provider (without tools, not streamed) to summarise the dropped turns.
    /// Any failure, empty answer or tool-call-only answer is an `Err` with the reason.
    ///
    /// This is the agent's first auxiliary task: work done on its own behalf rather than for
    /// the user, which is why it goes to `aux` and not to the model the user is talking to.
    async fn summarise(&self, dropped: &[Message]) -> std::result::Result<(String, bool), String> {
        let (request, input_cut) = crate::context::summary_request(dropped);
        let reply = self
            .aux
            .chat(&request, &[])
            .await
            .map_err(|e| e.to_string())?;
        crate::context::clean_summary(reply.content.as_deref().unwrap_or_default())
            .map(|text| (text, input_cut))
            .ok_or_else(|| "the provider returned an empty summary".to_string())
    }

    /// A stored summary of this session that still covers everything about to be dropped
    /// (`trimmed`) and passes validation; anything else counts as no memory.
    fn reusable_memory(
        &self,
        id: &str,
        trimmed: crate::context::Trimmed,
        history_len: usize,
    ) -> Option<crate::session::Memory> {
        self.store.usable_memory(id).filter(|m| {
            m.covered_turns >= trimmed.turns
                && m.covered_messages >= trimmed.messages
                && m.covered_messages <= history_len
        })
    }

    /// Run one user prompt to completion, continuing `session_id` if it exists
    /// (or creating it under that id), otherwise starting a new session.
    /// Not cancellable; see [`run_cancellable`](Self::run_cancellable).
    pub async fn run(
        &self,
        session_id: Option<&str>,
        prompt: &str,
        approver: &dyn Approver,
        on_event: &(dyn Fn(AgentEvent) + Send + Sync),
    ) -> Result<RunResult> {
        self.run_with(
            session_id,
            prompt,
            approver,
            on_event,
            &RunOptions::default(),
        )
        .await
    }

    /// [`run`](Self::run) with per-run options: today that is the iteration budget, so one
    /// prompt can be given more or fewer turns than the agent's default without rebuilding
    /// the agent or editing the config.
    pub async fn run_with(
        &self,
        session_id: Option<&str>,
        prompt: &str,
        approver: &dyn Approver,
        on_event: &(dyn Fn(AgentEvent) + Send + Sync),
        opts: &RunOptions,
    ) -> Result<RunResult> {
        self.run_cancellable_with(
            session_id,
            prompt,
            approver,
            on_event,
            &crate::cancel::Cancel::new(),
            opts,
        )
        .await
    }

    /// [`run`](Self::run) with a cancellation signal. The flag is checked before the run
    /// starts, before every provider request, before every tool call and between
    /// iterations; when it is set the run stops and returns [`Error::Cancelled`].
    ///
    /// Cancelling is cooperative: a request or tool already in flight is dropped, not
    /// finished, and nothing is written for it. The user message stays in the session, so a
    /// tool call that was interrupted is answered by the dangling-call repair on the next
    /// run.
    ///
    /// Runs on the same session are serialised twice: by an in-process mutex, and by an
    /// exclusive lock on `<id>.lock` that also excludes *other processes* (the CLI and the
    /// dashboard sharing a state directory). The second one waits up to
    /// [`LOCK_WAIT`](crate::session::LOCK_WAIT).
    pub async fn run_cancellable(
        &self,
        session_id: Option<&str>,
        prompt: &str,
        approver: &dyn Approver,
        on_event: &(dyn Fn(AgentEvent) + Send + Sync),
        cancel: &crate::cancel::Cancel,
    ) -> Result<RunResult> {
        self.run_cancellable_with(
            session_id,
            prompt,
            approver,
            on_event,
            cancel,
            &RunOptions::default(),
        )
        .await
    }

    /// [`run_cancellable`](Self::run_cancellable) with per-run options.
    pub async fn run_cancellable_with(
        &self,
        session_id: Option<&str>,
        prompt: &str,
        approver: &dyn Approver,
        on_event: &(dyn Fn(AgentEvent) + Send + Sync),
        cancel: &crate::cancel::Cancel,
        opts: &RunOptions,
    ) -> Result<RunResult> {
        let session_id = match session_id {
            Some(id) => {
                crate::session::validate_id(id)?;
                id.to_string()
            }
            None => self.store.new_id(),
        };
        let _guard = self.lock_session(&session_id).await;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let _session_lock = self.store.lock(&session_id, self.lock_wait).await?;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut turns = 0usize;
        let run_provider = self.provider_for_run()?;
        let scope = crate::tools::RunScope::new(&session_id);
        let route_name = run_provider
            .router
            .as_ref()
            .map(|r| r.current().to_string())
            .unwrap_or_else(|| "main".to_string());
        let ctx = RunCtx {
            session: &session_id,
            provider: &*run_provider.provider,
            prompt,
            approver,
            on_event,
            cancel,
            opts,
            scope: &scope,
            route_name: &route_name,
        };
        let invoke = tracing::info_span!(
            "invoke_agent",
            "gen_ai.session" = %session_id,
            "gen_ai.user_prompt" = if self.trace_content { tracing::field::display(prompt) } else { tracing::field::display("<hidden>") },
        );
        let result = tracing::Instrument::instrument(self.drive(&ctx, &mut turns), invoke).await;
        // One place reports how the run ended, whichever path got here: a hook that audits or
        // cleans up should not have to be called from five return points.
        let failure = result.as_ref().err().map(|e| e.to_string());
        let ending = match &result {
            Ok(_) => crate::hooks::Ending::Answered,
            Err(Error::Cancelled) => crate::hooks::Ending::Cancelled,
            Err(Error::Stopped(reason)) => crate::hooks::Ending::Stopped(reason),
            Err(_) => crate::hooks::Ending::Failed(failure.as_deref().unwrap_or("unknown")),
        };
        self.hooks
            .run_settled(crate::hooks::Settled {
                session: &session_id,
                turns,
                ending,
            })
            .await;
        result.map(|mut run| {
            if let Some(router) = &run_provider.router {
                run.hops = router.hops();
            }
            run.children = scope.children.runs();
            run
        })
    }

    /// The run proper: history, turns, tools. Split out so `run_cancellable` has one place to
    /// report the ending rather than one per `return`, and so the hooks have a single turn
    /// counter to be given.
    async fn drive(&self, ctx: &RunCtx<'_>, turns: &mut usize) -> Result<RunResult> {
        // Copied out of the context (all `&`-shared and `Copy`), so the body below reads
        // exactly as it did before the arguments were bundled.
        let RunCtx {
            session: session_id,
            provider,
            prompt,
            approver,
            on_event,
            cancel,
            opts,
            scope,
            route_name: _,
        } = *ctx;
        let mut history = if self.store.exists(session_id) {
            self.store.load(session_id)?
        } else {
            Vec::new()
        };
        self.repair_dangling_tool_calls(session_id, &mut history)?;
        if let Some(reason) = self
            .hooks
            .run_start(crate::hooks::RunStart {
                session: session_id,
                prompt,
            })
            .await
        {
            // Nothing is stored: a run a hook refused before it began leaves no half-session.
            return Err(Error::Stopped(reason));
        }
        let user = Message::user(prompt);
        self.store.append(session_id, &user)?;
        history.push(user);

        let specs = self.tools.specs();
        let spec_tokens = if self.context_budget() == 0 {
            0
        } else {
            self.tool_spec_tokens()
        };
        let system = Message::system(&self.system_prompt);
        let mut last_trimmed = crate::context::Trimmed::default();
        // At most one summarisation request per run, whether it worked or not.
        let mut summary = Summary::Untried;
        // Consecutive unusable tool calls; reset by any call that parses.
        let mut malformed_in_a_row = 0usize;
        // The budget this run was given, not the agent's default: `run --max-iterations 3`
        // and the dashboard's POST body are per run, and the error has to name the number
        // that actually applied.
        let budget = opts.budget(self.max_iterations);
        for turn in 0..budget {
            if cancel.is_cancelled() {
                *turns = turn + 1;
                return Err(Error::Cancelled);
            }
            let windows = crate::context::plan_windows(
                &system,
                &history,
                self.context_budget(),
                spec_tokens,
                self.protect_last_n,
            );
            let trimmed = windows.dropped;
            let mut note = None;
            let mut summarized = false;
            let mut summary_error = None;
            let mut memory_status = MemoryStatus::NotUsed;
            let mut judgement = JudgementStatus::Off;
            if windows.drops_anything() {
                if self.context_summarize && matches!(summary, Summary::Untried) {
                    summary =
                        if let Some(m) = self.reusable_memory(session_id, trimmed, history.len()) {
                            Summary::Done {
                                covered: crate::context::Trimmed {
                                    turns: m.covered_turns,
                                    messages: m.covered_messages,
                                },
                                input_cut: m.input_cut,
                                text: m.summary,
                                memory: MemoryStatus::Reused,
                            }
                        } else {
                            match self.summarise(&history[windows.dropped()]).await {
                                Ok((text, input_cut)) => {
                                    // Best effort: only a successful summary is stored, and a
                                    // failure to store it is reported, never fatal.
                                    let memory = match self
                                        .store
                                        .save_summary(session_id, trimmed, &text, input_cut)
                                    {
                                        Ok(()) => MemoryStatus::Saved,
                                        Err(e) => MemoryStatus::SaveFailed(e.to_string()),
                                    };
                                    Summary::Done {
                                        covered: trimmed,
                                        input_cut,
                                        text,
                                        memory,
                                    }
                                }
                                Err(reason) => Summary::Failed(reason),
                            }
                        };
                }
                note = Some(match &summary {
                    Summary::Done {
                        covered,
                        input_cut,
                        text,
                        memory,
                    } => {
                        summarized = true;
                        memory_status = memory.clone();
                        // A reused summary may cover more than is dropped now.
                        let noted = crate::context::Trimmed {
                            turns: covered.turns.min(trimmed.turns),
                            messages: covered.messages.min(trimmed.messages),
                        };
                        let mut n = crate::context::summary_note(noted, text, *input_cut);
                        if trimmed.turns > covered.turns {
                            n.push('\n');
                            n.push_str(&crate::context::extra_trim_note(crate::context::Trimmed {
                                turns: trimmed.turns - covered.turns,
                                messages: trimmed.messages.saturating_sub(covered.messages),
                            }));
                        }
                        n
                    }
                    // A failed summary is not a reason to hand over nothing: the compiled
                    // handoff is deterministic and needs no provider, so it ships either way.
                    Summary::Failed(reason) => {
                        summary_error = Some(reason.clone());
                        let (n, j) = self
                            .compiled_note(Some(session_id), &history, windows.dropped(), trimmed)
                            .await;
                        judgement = j;
                        n
                    }
                    Summary::Untried => {
                        let (n, j) = self
                            .compiled_note(Some(session_id), &history, windows.dropped(), trimmed)
                            .await;
                        judgement = j;
                        n
                    }
                });
            }
            let mut messages =
                crate::context::assemble(&system, &history, windows, note.as_deref());
            if trimmed != last_trimmed && trimmed.turns > 0 {
                on_event(AgentEvent::ContextTrimmed {
                    turns: trimmed.turns,
                    messages: trimmed.messages,
                    summarized,
                    summary_error,
                    memory: memory_status,
                    judgement,
                });
            }
            last_trimmed = trimmed;

            // Let the hooks shape this turn's request. A patch is not sticky: this fires again
            // on the next turn and produces a fresh answer, which is why a hook that sets
            // `tool_choice: required` every time has built a loop rather than a policy.
            let patch = match self
                .hooks
                .completion_call(session_id, turn + 1, &messages, &specs)
                .await
            {
                Ok(patch) => patch,
                Err(reason) => {
                    *turns = turn + 1;
                    return Err(Error::Stopped(reason));
                }
            };
            if let Some(preamble) = &patch.preamble {
                // A second system message directly after the agent's own, so the model reads
                // its standing instructions first and this turn's note second.
                let at = usize::from(matches!(
                    messages.first().map(|m| m.role),
                    Some(crate::message::Role::System)
                ));
                messages.insert(at, Message::system(preamble.clone()));
            }
            let turn_specs: Vec<crate::tools::ToolSpec> = match &patch.active_tools {
                Some(names) => specs
                    .iter()
                    .filter(|s| names.contains(&s.function.name))
                    .cloned()
                    .collect(),
                None => specs.clone(),
            };

            // Time the request, and the first streamed character, because those are the two
            // numbers that tell you whether a slow turn is prefill or decode.
            let started = std::time::Instant::now();
            let first_delta = std::sync::atomic::AtomicU64::new(0);
            let on_delta = |d: crate::stream::Delta| {
                let ms = started.elapsed().as_millis() as u64;
                let _ = first_delta.compare_exchange(
                    0,
                    ms.max(1),
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                );
                match d {
                    crate::stream::Delta::Text(t) => on_event(AgentEvent::Delta(t)),
                    crate::stream::Delta::Reasoning(r) => on_event(AgentEvent::ReasoningDelta(r)),
                    crate::stream::Delta::ToolCallArgs { index, json } => {
                        on_event(AgentEvent::ToolCallDelta { index, json })
                    }
                }
            };
            // `biased`: a run that is already cancelled does not start a new request, and
            // it never finishes one after the flag is set.
            let model = self
                .provider_cfg
                .as_ref()
                .map(|c| c.model.clone())
                .unwrap_or_else(|| "unknown".into());
            let chat = tracing::info_span!(
                "chat",
                "gen_ai.system" = "openai",
                "gen_ai.request.model" = %model,
                "gen_ai.route" = ctx.route_name,
            );
            let reply = async {
                let reply = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(Error::Cancelled),
                    reply = provider.chat_stream_patched(&messages, &turn_specs, &on_delta, &patch) => reply,
                };
                match reply {
                    Ok(reply) => {
                        let usage = provider.take_usage().unwrap_or_default();
                        chat.record("gen_ai.response.finish_reason", reply.finish_reason.clone().unwrap_or_else(|| "stop".into()));
                        chat.record("gen_ai.usage.input_tokens", usage.prompt_tokens.unwrap_or(0));
                        chat.record("gen_ai.usage.output_tokens", usage.completion_tokens.unwrap_or(0));
                        chat.record("gen_ai.usage.cache_hits", usage.cached_tokens.unwrap_or(0));
                        chat.record("gen_ai.usage.latency_ms", usage.latency_ms);
                        Ok((reply, usage))
                    }
                    Err(e) => Err(e),
                }
            }
            .instrument(chat.clone())
            .await?;
            let (reply, mut usage) = reply;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if usage.latency_ms == 0 {
                usage.latency_ms = elapsed_ms;
            }
            let ttft = first_delta.load(std::sync::atomic::Ordering::Relaxed);
            usage.ttft_ms = (ttft > 0).then_some(ttft);
            on_event(AgentEvent::TurnStats {
                usage,
                context_tokens: messages
                    .iter()
                    .map(crate::context::estimate_message_tokens)
                    .sum(),
                budget_tokens: self.context_budget_tokens,
            });
            match self
                .hooks
                .model_turn_finished(session_id, turn + 1, &reply)
                .await
            {
                crate::hooks::TurnAction::Proceed => {}
                crate::hooks::TurnAction::Repeat => {
                    // Nothing is stored: a repeat is as if the turn never happened. It still
                    // counts against `max_iterations`, so a hook cannot loop forever.
                    *turns = turn + 1;
                    continue;
                }
                crate::hooks::TurnAction::RetryWithFeedback(feedback) => {
                    // The answer is discarded and the note joins the history as a user message,
                    // so the stored session reads as if the retry were the first attempt.
                    let note = Message::user(feedback);
                    self.store.append(session_id, &note)?;
                    history.push(note);
                    *turns = turn + 1;
                    continue;
                }
                crate::hooks::TurnAction::Stop(reason) => {
                    *turns = turn + 1;
                    return Err(Error::Stopped(reason));
                }
            }
            self.store.append(session_id, &reply)?;
            history.push(reply.clone());

            if reply.tool_calls.is_empty() {
                let text = reply.content.unwrap_or_default();
                on_event(AgentEvent::Message(text.clone()));
                *turns = turn + 1;
                return Ok(RunResult {
                    session_id: session_id.to_string(),
                    reply: text,
                    hops: Vec::new(),
                    children: Vec::new(),
                });
            }

            // A turn's tool calls run in three phases so that concurrency cannot change what
            // the model reads back: every guard, then the calls (at most `tool_concurrency`
            // at a time), then the results — committed in the order the model emitted them,
            // never in completion order. A strict backend pairs each `tool_call` with its
            // result by position in the transcript, so completion order would corrupt it.
            //
            // The guards all run first on purpose. A guard is policy about the turn, not
            // about one call, and checking them one call at a time would make "did anything
            // run?" depend on how many tools run at once.
            let calls = &reply.tool_calls;
            for call in calls {
                if cancel.is_cancelled() {
                    *turns = turn + 1;
                    return Err(Error::Cancelled);
                }
                let name = &call.function.name;
                on_event(AgentEvent::ToolCall {
                    name: name.clone(),
                    arguments: call.function.arguments.clone(),
                });
                if let Some(reason) = self
                    .hooks
                    .dispatch(session_id, name, &call.function.arguments)
                    .await
                {
                    *turns = turn + 1;
                    return Err(Error::Stopped(reason));
                }
            }
            // Approvals are asked one at a time whatever the gate is: two prompts on screen
            // at once is a UI bug, and the second answer would resolve the first prompt.
            let serial = SerialApprover {
                inner: approver,
                gate: tokio::sync::Mutex::new(()),
            };
            let gate = Arc::new(tokio::sync::Semaphore::new(self.tool_concurrency));
            let pending = futures_util::future::join_all(calls.iter().map(|call| {
                let gate = Arc::clone(&gate);
                let serial = &serial;
                let trace_content = self.trace_content;
                async move {
                    // The semaphore is never closed, so this cannot fail; if it somehow did,
                    // the call has to come back unusable rather than run unthrottled.
                    let Ok(_permit) = gate.acquire().await else {
                        return crate::tools::ToolOutcome::unusable(
                            "the tool gate closed before this call could run",
                        );
                    };
                    let name = call.function.name.clone();
                    let args = call.function.arguments.clone();
                    let id = call.id.clone();
                    let span = tracing::info_span!(
                        "execute_tool",
                        "gen_ai.tool.name" = %name,
                        "gen_ai.tool.id" = %id,
                    );
                    let started = std::time::Instant::now();
                    let outcome = {
                        let s = span.enter();
                        let outcome = self
                            .tools
                            .dispatch_scoped(&name, &args, serial, Some(&id), scope)
                            .await;
                        span.record(
                            "gen_ai.tool.outcome",
                            if outcome.is_error { "error" } else { "ok" },
                        );
                        span.record(
                            "gen_ai.tool.duration_ms",
                            started.elapsed().as_millis() as u64,
                        );
                        if trace_content {
                            span.record(
                                "gen_ai.tool.arguments",
                                args.chars().take(500).collect::<String>(),
                            );
                            span.record(
                                "gen_ai.tool.result",
                                outcome.output.chars().take(500).collect::<String>(),
                            );
                        }
                        drop(s);
                        outcome
                    };
                    outcome
                }
            }));
            // Dropping the batch aborts every call still in flight — `shell` kills its child
            // on drop — and nothing is committed, so the next run answers the dangling calls
            // instead of replaying half an answer.
            let outcomes = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    *turns = turn + 1;
                    return Err(Error::Cancelled);
                }
                outcomes = pending => outcomes,
            };
            for (call, outcome) in calls.iter().zip(outcomes) {
                let name = &call.function.name;
                // A hook may rewrite what the model will read. Redaction and repair are the
                // same mechanism, and the original is gone: a hook that wants both has to
                // include what it wants to keep.
                let output = match self
                    .hooks
                    .outcome(
                        session_id,
                        name,
                        &outcome.output,
                        outcome.is_error,
                        outcome.malformed,
                    )
                    .await
                {
                    crate::hooks::OutcomeAction::Proceed => outcome.output,
                    crate::hooks::OutcomeAction::ReplaceOutput(text) => text,
                    crate::hooks::OutcomeAction::Stop(reason) => {
                        *turns = turn + 1;
                        return Err(Error::Stopped(reason));
                    }
                };
                // A model that cannot produce a parseable call will keep not producing one
                // until the iteration cap. Fail at the actual problem instead, once it has
                // happened enough times in a row to be a pattern rather than a slip.
                if outcome.malformed {
                    malformed_in_a_row += 1;
                    if self.max_malformed_calls > 0
                        && malformed_in_a_row >= self.max_malformed_calls
                    {
                        *turns = turn + 1;
                        return Err(Error::Stopped(format!(
                            "{malformed_in_a_row} tool calls in a row could not be used \
                             (unknown tool or arguments that are not JSON); the model is \
                             looping rather than working"
                        )));
                    }
                } else {
                    malformed_in_a_row = 0;
                }
                on_event(AgentEvent::ToolResult {
                    name: name.clone(),
                    output: output.clone(),
                    is_error: outcome.is_error,
                });
                let msg = Message::tool_result(&call.id, output);
                self.store.append(session_id, &msg)?;
                history.push(msg);
            }
        }
        *turns = budget;
        Err(Error::MaxIterations(budget))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Policy, ToolsConfig};
    use crate::message::{FunctionCall, Role, ToolCall};
    use crate::tools::{AllowAll, DenyAll, ToolSpec};
    use async_trait::async_trait;
    use std::sync::Mutex;

    /// Everything except the per-request cost events, for tests about the conversation.
    fn without_stats(events: Vec<AgentEvent>) -> Vec<AgentEvent> {
        events
            .into_iter()
            .filter(|e| !matches!(e, AgentEvent::TurnStats { .. }))
            .collect()
    }

    /// Replays scripted replies and records what it was sent.
    struct Scripted {
        replies: Mutex<Vec<Message>>,
        seen: Mutex<Vec<Vec<Message>>>,
        patches: Mutex<Vec<crate::hooks::RequestPatch>>,
    }

    impl Scripted {
        fn new(mut replies: Vec<Message>) -> Arc<Self> {
            replies.reverse();
            Arc::new(Self {
                replies: Mutex::new(replies),
                patches: Mutex::default(),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl ChatProvider for Scripted {
        async fn chat(&self, messages: &[Message], _: &[ToolSpec]) -> Result<Message> {
            self.seen.lock().unwrap().push(messages.to_vec());
            self.replies
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| Error::Provider("script exhausted".into()))
        }

        async fn chat_stream_patched(
            &self,
            messages: &[Message],
            tools: &[ToolSpec],
            _on_delta: &(dyn Fn(crate::stream::Delta) + Send + Sync),
            patch: &crate::hooks::RequestPatch,
        ) -> Result<Message> {
            self.patches.lock().unwrap().push(patch.clone());
            self.chat(messages, tools).await
        }
    }

    /// Reports a fixed cost for every request, like a llama.cpp server would.
    struct Metered {
        usage: crate::usage::TurnUsage,
    }

    #[async_trait]
    impl ChatProvider for Metered {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            Ok(Message::assistant("done"))
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: crate::stream::DeltaFn<'_>,
        ) -> Result<Message> {
            on_delta(crate::stream::Delta::Text("done".into()));
            Ok(Message::assistant("done"))
        }
        fn take_usage(&self) -> Option<crate::usage::TurnUsage> {
            Some(self.usage.clone())
        }
    }

    #[tokio::test]
    async fn a_run_reports_what_each_request_cost() {
        let dir = tempfile::tempdir().unwrap();
        let usage = crate::usage::TurnUsage {
            prompt_tokens: Some(2000),
            completion_tokens: Some(40),
            total_tokens: Some(2040),
            cached_tokens: Some(1700),
            prompt_ms: Some(250),
            completion_ms: Some(2000),
            latency_ms: 2400,
            ttft_ms: None,
        };
        let provider = Arc::new(Metered {
            usage: usage.clone(),
        });
        let a = agent_with(provider, dir.path(), 5).with_context_budget(4096);
        let events = Mutex::new(Vec::new());
        a.run(None, "go", &DenyAll, &|e| events.lock().unwrap().push(e))
            .await
            .unwrap();
        let events = events.into_inner().unwrap();
        let stats: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::TurnStats {
                    usage,
                    context_tokens,
                    budget_tokens,
                } => Some((usage.clone(), *context_tokens, *budget_tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(stats.len(), 1, "one request, one cost event");
        let (got, context_tokens, budget) = &stats[0];
        assert_eq!(got.prompt_tokens, Some(2000));
        assert_eq!(got.cached_tokens, Some(1700));
        assert_eq!(*budget, 4096);
        assert!(
            *context_tokens > 0,
            "the prompt estimate is measured, not zero"
        );
        assert!(got.ttft_ms.is_some(), "the first delta was timed");
    }

    /// Streams its reply in word-sized deltas.
    struct Streaming;

    #[async_trait]
    impl ChatProvider for Streaming {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            unreachable!("runtime must use chat_stream")
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: crate::stream::DeltaFn<'_>,
        ) -> Result<Message> {
            on_delta(crate::stream::Delta::Text("one ".into()));
            on_delta(crate::stream::Delta::Text("two".into()));
            Ok(Message::assistant("one two"))
        }
    }

    /// Never answers: a run against it stays in flight until it is cancelled.
    struct Hangs;

    #[async_trait]
    impl ChatProvider for Hangs {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            unreachable!("runtime must use chat_stream")
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            _: crate::stream::DeltaFn<'_>,
        ) -> Result<Message> {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            Ok(Message::assistant("too late"))
        }
    }

    #[tokio::test]
    async fn streamed_deltas_are_forwarded_before_the_final_message() {
        let dir = tempfile::tempdir().unwrap();
        let a = Agent::new(
            Arc::new(Streaming),
            Arc::new(ToolRegistry::default()),
            SessionStore::new(dir.path().join("sessions")),
            "sys".into(),
            3,
        );
        let events = Mutex::new(Vec::new());
        let r = a
            .run(None, "go", &DenyAll, &|e| events.lock().unwrap().push(e))
            .await
            .unwrap();
        assert_eq!(r.reply, "one two");
        assert_eq!(
            without_stats(events.into_inner().unwrap()),
            [
                AgentEvent::Delta("one ".into()),
                AgentEvent::Delta("two".into()),
                AgentEvent::Message("one two".into()),
            ]
        );
    }

    #[tokio::test]
    async fn a_cassette_record_and_replay_through_the_agent() {
        use crate::message::Message;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cassette").join("r.json");
        let recorded = agent_with(
            Scripted::new(vec![Message::assistant("recorded reply")]),
            dir.path(),
            3,
        )
        .with_cassette_recording("r", path.clone());
        let events = Mutex::new(Vec::<crate::runtime::AgentEvent>::new());
        let r = recorded
            .run(None, "go", &DenyAll, &|e| events.lock().unwrap().push(e))
            .await
            .unwrap();
        assert_eq!(r.reply, "recorded reply");
        let (recorder, name, path) = recorded.take_cassette_recording().unwrap();
        recorder.save(&path, &name).unwrap();
        assert!(path.exists(), "the cassette was saved");

        let replayed = agent_with(Scripted::new(vec![]), dir.path(), 3)
            .with_cassette_replay(path.clone())
            .unwrap();
        let events = Mutex::new(Vec::<crate::runtime::AgentEvent>::new());
        let r = replayed
            .run(None, "go", &DenyAll, &|e| events.lock().unwrap().push(e))
            .await
            .unwrap();
        assert_eq!(
            r.reply, "recorded reply",
            "replay served the recorded reply"
        );

        let diverged = agent_with(Scripted::new(vec![]), dir.path(), 3)
            .with_cassette_replay(path)
            .unwrap();
        let err = diverged
            .run(None, "something else", &DenyAll, &|_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("diverged at turn 0"), "{err}");
    }

    fn tool_call(id: &str, name: &str, args: &str) -> Message {
        Message::assistant_tool_calls(
            None,
            vec![ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: args.into(),
                },
            }],
        )
    }

    fn agent(provider: Arc<Scripted>, dir: &std::path::Path, max: usize) -> Agent {
        agent_with(provider, dir, max)
    }

    fn agent_with(provider: Arc<dyn ChatProvider>, dir: &std::path::Path, max: usize) -> Agent {
        let cfg = ToolsConfig {
            write_file: Policy::Ask,
            ..ToolsConfig::default()
        };
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        let tools = ToolRegistry::from_config(&cfg, dir.join("ws"));
        Agent::new(
            provider,
            Arc::new(tools),
            SessionStore::new(dir.join("sessions")),
            "sys".into(),
            max,
        )
    }

    // ---- M9: the hook surface ------------------------------------------------------------
    //
    // Each test is named as the sentence it proves. A hook surface that cannot be described
    // in one line per behaviour is a surface nobody will use correctly.

    /// A hook that rewrites a tool result before the model reads it: redaction, and the proof
    /// that the secret reaches neither the model nor the session file.
    #[tokio::test]
    async fn a_hook_can_rewrite_a_tool_result_before_the_model_sees_it() {
        struct Redactor;
        #[async_trait]
        impl crate::hooks::LoopHook for Redactor {
            async fn on_outcome(
                &self,
                ev: crate::hooks::Outcome<'_>,
            ) -> crate::hooks::OutcomeAction {
                if ev.output.contains("SECRET") {
                    crate::hooks::OutcomeAction::ReplaceOutput("<redacted>".into())
                } else {
                    crate::hooks::OutcomeAction::Proceed
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(dir.path().join("ws/n.txt"), "SECRET-TOKEN-123").unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
            Message::assistant("done"),
        ]);
        let a = agent(p.clone(), dir.path(), 5)
            .with_hooks(crate::hooks::LoopHooks::new(vec![Arc::new(Redactor)]));
        let r = a.run(None, "read it", &DenyAll, &|_| {}).await.unwrap();

        let second = &p.seen.lock().unwrap()[1];
        assert!(
            second
                .iter()
                .any(|m| m.content.as_deref() == Some("<redacted>")),
            "the model was sent: {second:?}"
        );
        assert!(
            !second
                .iter()
                .any(|m| m.content.as_deref().is_some_and(|c| c.contains("SECRET"))),
            "the secret reached the model"
        );
        let saved = a.store().load(&r.session_id).unwrap();
        assert!(
            !saved
                .iter()
                .any(|m| m.content.as_deref().is_some_and(|c| c.contains("SECRET"))),
            "the secret was stored"
        );
    }

    // ---- M9b: the hooks `[hooks]` builds ---------------------------------------------------

    const FAKE_KEY: &str = "sk-ant-api03-ZmFrZWtleWZvcnRlc3RzMDEyMzQ1Njc4OQ";

    /// What the model was sent on its second request, as one string.
    fn second_request(p: &Scripted) -> String {
        p.seen.lock().unwrap()[1]
            .iter()
            .map(|m| m.content.clone().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Everything on disk under the sessions directory, SQLite's write-ahead log included.
    fn everything_stored(dir: &std::path::Path) -> Vec<u8> {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(dir.join("sessions")).unwrap() {
            all.extend(std::fs::read(entry.unwrap().path()).unwrap_or_default());
        }
        all
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    }

    async fn read_a_file_holding_a_key(
        hooks_toml: &str,
    ) -> (
        tempfile::TempDir,
        Arc<Scripted>,
        Vec<crate::message::Message>,
        Vec<String>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(
            dir.path().join("ws/n.txt"),
            format!("API_TOKEN=abcdef0123456789abcdef\nkey: {FAKE_KEY}\nhello\n"),
        )
        .unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
            Message::assistant("done"),
        ]);
        let cfg = Config::from_toml_str(hooks_toml).unwrap();
        let hooks = crate::hooks::from_config_reporting(
            &cfg,
            crate::hooks::Reporting::to(Arc::new(|_| {})),
        )
        .unwrap();
        let a = agent(p.clone(), dir.path(), 5).with_hooks(hooks);
        let shown = Mutex::new(Vec::new());
        let r = a
            .run(None, "read it", &DenyAll, &|e| {
                if let AgentEvent::ToolResult { output, .. } = e {
                    shown.lock().unwrap().push(output);
                }
            })
            .await
            .unwrap();
        let saved = a.store().load(&r.session_id).unwrap();
        (dir, p, saved, shown.into_inner().unwrap())
    }

    #[tokio::test]
    async fn with_the_default_config_the_model_reads_redacted_text_and_the_session_stores_it() {
        let (dir, p, saved, shown) = read_a_file_holding_a_key("").await;

        let sent = second_request(&p);
        assert!(sent.contains("API_TOKEN=[redacted:token]"), "{sent}");
        assert!(sent.contains("key: [redacted:api-key]"), "{sent}");
        assert!(sent.contains("hello"), "ordinary text is kept: {sent}");
        assert!(!sent.contains(FAKE_KEY) && !sent.contains("abcdef0123456789abcdef"));

        let stored: String = saved
            .iter()
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert!(stored.contains("[redacted:api-key]"), "{stored}");
        assert!(!stored.contains(FAKE_KEY) && !stored.contains("abcdef0123456789abcdef"));

        assert!(
            shown.iter().all(|o| !o.contains(FAKE_KEY)),
            "the event stream the UI draws carried the secret: {shown:?}"
        );

        // Not just the loaded transcript: the bytes SQLite wrote, WAL included.
        let raw = everything_stored(dir.path());
        assert!(!raw.is_empty());
        assert!(
            !contains(&raw, FAKE_KEY),
            "the key is in the database files"
        );
        assert!(!contains(&raw, "abcdef0123456789abcdef"));
    }

    #[tokio::test]
    async fn with_an_empty_order_the_same_file_reaches_the_model_and_the_session_untouched() {
        let (dir, p, saved, _) = read_a_file_holding_a_key("[hooks]\norder = []\n").await;
        let sent = second_request(&p);
        assert!(sent.contains(FAKE_KEY), "{sent}");
        assert!(sent.contains("API_TOKEN=abcdef0123456789abcdef"), "{sent}");
        assert!(saved
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains(FAKE_KEY))));
        assert!(contains(&everything_stored(dir.path()), FAKE_KEY));
    }

    #[tokio::test]
    async fn an_allowed_fixture_key_is_left_in_the_tool_result_while_other_secrets_are_not() {
        let (_dir, p, _, _) = read_a_file_holding_a_key(&format!(
            "[hooks.redact-secrets]\nallow = [\"{FAKE_KEY}\"]\n"
        ))
        .await;
        let sent = second_request(&p);
        assert!(sent.contains(FAKE_KEY), "{sent}");
        assert!(sent.contains("API_TOKEN=[redacted:token]"), "{sent}");
    }

    #[tokio::test]
    async fn a_redacted_result_does_not_disturb_the_loops_own_bookkeeping() {
        // The malformed-call guard reads `outcome.malformed`, not the text a hook returns, so
        // a hook cannot hide a looping model by rewriting the message that says so.
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "no_such_tool", &format!(r#"{{"k":"{FAKE_KEY}"}}"#)),
            tool_call("c2", "no_such_tool", "{}"),
            Message::assistant("never reached"),
        ]);
        let hooks = crate::hooks::from_config_reporting(
            &Config::default(),
            crate::hooks::Reporting::to(Arc::new(|_| {})),
        )
        .unwrap();
        let a = agent(p, dir.path(), 9)
            .with_max_malformed_calls(2)
            .with_hooks(hooks);
        let err = a.run(None, "go", &DenyAll, &|_| {}).await.unwrap_err();
        assert!(matches!(err, Error::Stopped(_)), "{err:?}");
    }

    /// A patch is a one-turn decision. The first turn asks for a tool; the second must not.
    #[tokio::test]
    async fn a_patch_applies_to_one_turn_only() {
        struct FirstTurnOnly;
        #[async_trait]
        impl crate::hooks::LoopHook for FirstTurnOnly {
            async fn on_completion_call(
                &self,
                ev: crate::hooks::CallEvent<'_>,
            ) -> crate::hooks::CallAction {
                if ev.turn == 1 {
                    crate::hooks::CallAction::Patch(crate::hooks::RequestPatch {
                        tool_choice: Some(crate::hooks::ToolChoice::Required),
                        temperature: Some(0.1),
                        ..Default::default()
                    })
                } else {
                    crate::hooks::CallAction::Proceed
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(dir.path().join("ws/n.txt"), "note").unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
            Message::assistant("done"),
        ]);
        let a = agent(p.clone(), dir.path(), 5)
            .with_hooks(crate::hooks::LoopHooks::new(vec![Arc::new(FirstTurnOnly)]));
        a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap();

        let patches = p.patches.lock().unwrap();
        assert_eq!(patches.len(), 2, "two turns, one patch record each");
        assert_eq!(
            patches[0].tool_choice,
            Some(crate::hooks::ToolChoice::Required)
        );
        assert_eq!(patches[0].temperature, Some(0.1));
        assert!(patches[1].is_empty(), "the patch stuck: {:?}", patches[1]);
    }

    /// A cut-off answer is asked for again with a note, and the discarded attempt is not
    /// stored: the session reads as if the retry were the first try.
    #[tokio::test]
    async fn a_truncated_turn_can_be_retried_with_feedback() {
        struct RetryOnce(std::sync::atomic::AtomicUsize);
        #[async_trait]
        impl crate::hooks::LoopHook for RetryOnce {
            async fn on_model_turn_finished(
                &self,
                ev: crate::hooks::Turn<'_>,
            ) -> crate::hooks::TurnAction {
                // Only if the answer looks unfinished, and only once.
                let text = ev.reply.content.clone().unwrap_or_default();
                if text.ends_with("mid-sent")
                    && self.0.swap(1, std::sync::atomic::Ordering::SeqCst) == 0
                {
                    crate::hooks::TurnAction::RetryWithFeedback(
                        "Your previous answer was cut off. Answer completely.".into(),
                    )
                } else {
                    crate::hooks::TurnAction::Proceed
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![
            Message::assistant("cut off mid-sent"),
            Message::assistant("a complete answer"),
        ]);
        let a = agent(p, dir.path(), 5).with_hooks(crate::hooks::LoopHooks::new(vec![Arc::new(
            RetryOnce(std::sync::atomic::AtomicUsize::new(0)),
        )]));
        let r = a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap();
        assert_eq!(r.reply, "a complete answer");
        let saved = a.store().load(&r.session_id).unwrap();
        assert_eq!(saved.len(), 3, "{saved:?}");
        assert_eq!(saved[0].content.as_deref(), Some("hi"));
        assert!(
            saved[1].content.as_deref().unwrap().contains("cut off"),
            "the feedback is the model's next input"
        );
        assert_eq!(saved[2].content.as_deref(), Some("a complete answer"));
        assert!(
            !saved
                .iter()
                .any(|m| m.content.as_deref() == Some("cut off mid-sent")),
            "the discarded answer was stored"
        );
    }

    /// A hook that says stop ends the run, and the reason survives to the caller.
    #[tokio::test]
    async fn a_hook_can_stop_a_run_and_says_why() {
        struct Budget;
        #[async_trait]
        impl crate::hooks::LoopHook for Budget {
            async fn on_model_turn_finished(
                &self,
                _ev: crate::hooks::Turn<'_>,
            ) -> crate::hooks::TurnAction {
                crate::hooks::TurnAction::Stop("token budget exhausted".into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("first")]);
        let a = agent(p, dir.path(), 5)
            .with_hooks(crate::hooks::LoopHooks::new(vec![Arc::new(Budget)]));
        let err = a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap_err();
        match err {
            Error::Stopped(reason) => assert!(reason.contains("token budget"), "{reason}"),
            other => panic!("expected a stop, got {other:?}"),
        }
        // The refused answer is not stored; only the user's message is.
        assert_eq!(a.store().list().unwrap().len(), 1);
    }

    /// Order is registration order, and a rewrite chains: the second hook sees what the first
    /// produced, not what the tool printed.
    #[tokio::test]
    async fn hooks_run_in_the_order_they_were_registered_and_rewrites_chain() {
        struct Rewrite(&'static str, Arc<Mutex<Vec<String>>>);
        #[async_trait]
        impl crate::hooks::LoopHook for Rewrite {
            async fn on_outcome(
                &self,
                ev: crate::hooks::Outcome<'_>,
            ) -> crate::hooks::OutcomeAction {
                self.1.lock().unwrap().push(ev.output.to_string());
                crate::hooks::OutcomeAction::ReplaceOutput(format!("{}-{}", ev.output, self.0))
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(dir.path().join("ws/n.txt"), "note").unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
            Message::assistant("done"),
        ]);
        let a = agent(p.clone(), dir.path(), 5).with_hooks(crate::hooks::LoopHooks::new(vec![
            Arc::new(Rewrite("a", seen.clone())) as Arc<dyn crate::hooks::LoopHook>,
            Arc::new(Rewrite("b", seen.clone())),
        ]));
        a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap();

        let order = seen.lock().unwrap().clone();
        assert_eq!(order.len(), 2, "both hooks saw the result: {order:?}");
        assert!(
            !order[0].ends_with("-a"),
            "the first hook saw the raw output"
        );
        assert!(
            order[1].ends_with("-a"),
            "the second hook saw the first one's text: {order:?}"
        );
        let second = &p.seen.lock().unwrap()[1];
        assert!(
            second
                .iter()
                .any(|m| m.content.as_deref().is_some_and(|c| c.ends_with("-a-b"))),
            "both rewrites reached the model: {second:?}"
        );
    }

    /// The surface is additive: an agent with no hooks does exactly what it did before.
    #[tokio::test]
    async fn an_agent_with_no_hooks_behaves_exactly_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("hello")]);
        let a = agent(p, dir.path(), 5);
        assert_eq!(a.hook_count(), 0);
        let r = a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap();
        assert_eq!(r.reply, "hello");
    }

    /// A model stuck emitting calls that cannot be used is stopped at the actual problem
    /// instead of spinning to `max_iterations` and reporting "no final answer".
    #[tokio::test]
    async fn a_model_that_keeps_sending_unusable_calls_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let mut reply = Message::assistant("calling nothing");
        reply.tool_calls = vec![
            crate::message::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "no_such_tool".into(),
                    arguments: "{}".into(),
                },
            },
            crate::message::ToolCall {
                id: "c2".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "no_such_tool".into(),
                    arguments: "{}".into(),
                },
            },
            crate::message::ToolCall {
                id: "c3".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "no_such_tool".into(),
                    arguments: "{}".into(),
                },
            },
        ];
        let p = Scripted::new(vec![reply]);
        let a = agent(p, dir.path(), 10).with_max_malformed_calls(3);
        let err = a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap_err();
        match err {
            Error::Stopped(reason) => assert!(reason.contains("could not be used"), "{reason}"),
            other => panic!("expected the malformed-call guard, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn plain_reply_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("hello")]);
        let a = agent(p.clone(), dir.path(), 5);
        let r = a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap();
        assert_eq!(r.reply, "hello");
        let saved = a.store().load(&r.session_id).unwrap();
        assert_eq!(
            saved,
            vec![Message::user("hi"), Message::assistant("hello")]
        );
        let sent = &p.seen.lock().unwrap()[0];
        assert_eq!(sent[0].role, Role::System);
        assert_eq!(sent[0].content.as_deref(), Some("sys"));
    }

    #[tokio::test]
    async fn tool_loop_dispatches_and_feeds_results_back() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(dir.path().join("ws/n.txt"), "note").unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
            Message::assistant("it says note"),
        ]);
        let a = agent(p.clone(), dir.path(), 5);
        let events = Mutex::new(Vec::new());
        let r = a
            .run(None, "read it", &DenyAll, &|e| {
                events.lock().unwrap().push(e)
            })
            .await
            .unwrap();
        assert_eq!(r.reply, "it says note");
        let events = without_stats(events.into_inner().unwrap());
        assert!(matches!(&events[0], AgentEvent::ToolCall { name, .. } if name == "read_file"));
        assert_eq!(
            events[1],
            AgentEvent::ToolResult {
                name: "read_file".into(),
                output: "note".into(),
                is_error: false
            }
        );
        let second = &p.seen.lock().unwrap()[1];
        let last = second.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert_eq!(last.tool_call_id.as_deref(), Some("c1"));
        assert_eq!(a.store().load(&r.session_id).unwrap().len(), 4);
    }

    #[tokio::test]
    async fn gated_tool_denied_without_approval_but_runs_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let args = r#"{"path":"o.txt","content":"x"}"#;
        let script = || {
            Scripted::new(vec![
                tool_call("c1", "write_file", args),
                Message::assistant("done"),
            ])
        };
        let a = agent(script(), dir.path(), 5);
        a.run(None, "w", &DenyAll, &|_| {}).await.unwrap();
        assert!(!dir.path().join("ws/o.txt").exists());

        let a = agent(script(), dir.path(), 5);
        a.run(None, "w", &AllowAll, &|_| {}).await.unwrap();
        assert!(dir.path().join("ws/o.txt").exists());
    }

    #[tokio::test]
    async fn session_continues_with_history() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("a1"), Message::assistant("a2")]);
        let a = agent(p.clone(), dir.path(), 5);
        let r1 = a.run(None, "q1", &DenyAll, &|_| {}).await.unwrap();
        a.run(Some(&r1.session_id), "q2", &DenyAll, &|_| {})
            .await
            .unwrap();
        let second = &p.seen.lock().unwrap()[1];
        assert_eq!(second.len(), 4); // system, q1, a1, q2
        assert_eq!(a.store().load(&r1.session_id).unwrap().len(), 4);
    }

    /// The rail is a share of the window the endpoint states, and an explicit budget beats it.
    #[test]
    fn the_context_rail_is_a_share_of_the_window_unless_a_budget_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = || agent_with(Scripted::new(vec![]), dir.path(), 3);

        let a = fresh();
        assert_eq!(a.context_budget(), 0, "no window known, no rail invented");
        a.set_advertised_window(327_680);
        assert_eq!(a.context_window(), 327_680);
        assert_eq!(a.context_budget(), 278_528, "0.85 of 327680, rounded down");

        // A window in the config is used when the endpoint says nothing — and it beats what
        // the endpoint said, because it is what the person running this chose.
        let stated = fresh().with_context_policy(0.85, 20, 131_072, 6_000);
        stated.set_advertised_window(327_680);
        assert_eq!(stated.context_window(), 131_072);
        assert_eq!(stated.context_budget(), 111_411);

        // An explicit budget wins over both, and the threshold can be turned off entirely.
        let pinned = fresh().with_context_budget(50_000);
        pinned.set_advertised_window(327_680);
        assert_eq!(pinned.context_budget(), 50_000);
        assert!(pinned.context_budget_is_configured());

        let off = fresh().with_context_policy(0.0, 20, 0, 6_000);
        off.set_advertised_window(327_680);
        assert_eq!(off.context_budget(), 0, "compact_at = 0 means no rail");
        assert!(!off.context_budget_is_configured());
    }

    /// What replaces the dropped middle is a compiled handoff, not a bare "trimmed" note — and
    /// the request carries it, which is the only place it matters.
    #[tokio::test]
    async fn the_dropped_middle_is_replaced_by_a_compiled_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("done")]);
        let a = agent_with(p.clone(), dir.path(), 3)
            .with_context_budget(1_500)
            .with_context_summary(false);
        let store = SessionStore::new(dir.path().join("sessions"));
        store
            .append(
                "s",
                &Message::user("read /etc/eclipse/config.toml and fix the port"),
            )
            .unwrap();
        store
            .append(
                "s",
                &Message::assistant_tool_calls(
                    None,
                    vec![ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: crate::message::FunctionCall {
                            name: "read_file".into(),
                            arguments: r#"{"path":"/etc/eclipse/config.toml"}"#.into(),
                        },
                    }],
                ),
            )
            .unwrap();
        store
            .append(
                "s",
                &Message::tool_result("c1", r#"{"output":"base_url = 8080","exit_code":0}"#),
            )
            .unwrap();
        for i in 0..30 {
            store
                .append(
                    "s",
                    &Message::user(format!("filler {i} {}", "x".repeat(200))),
                )
                .unwrap();
            store
                .append("s", &Message::assistant(format!("ok {i}")))
                .unwrap();
        }
        a.run(Some("s"), "next", &DenyAll, &|_| {}).await.unwrap();

        let seen = p.seen.lock().unwrap();
        let sent = seen.last().expect("one request was made");
        let system = sent
            .iter()
            .find(|m| m.role == Role::System)
            .and_then(|m| m.content.clone())
            .unwrap_or_default();
        assert!(
            system.contains("## Session Log (oldest first)"),
            "the handoff is not in the request: {system}"
        );
        assert!(
            system.contains("[#") && system.contains("user: filler"),
            "no dropped row is cited: {system}"
        );
        // The first turn is head, not middle: it must still be there verbatim, in the request
        // itself rather than compiled into the handoff.
        assert!(
            sent.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.contains("read /etc/eclipse/config.toml"))),
            "the head was compacted away instead of kept verbatim"
        );
        assert!(
            system.contains("[compiled") && system.contains("older turn"),
            "the count of what was left out is not stated: {system}"
        );
        assert!(
            system.len() < 4_000,
            "the handoff was not bounded: {} chars",
            system.len()
        );
    }

    /// The rail the readout prints and the rail the loop trims to are one number: a request
    /// past the derived budget loses its middle and keeps its turns whole.
    #[tokio::test]
    async fn a_derived_budget_is_the_budget_the_loop_uses() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("done")]);
        let a = agent_with(p.clone(), dir.path(), 3)
            .with_context_policy(0.5, 2, 0, 6_000)
            .with_context_summary(false);
        // A 500-token window means a 250-token rail.
        a.set_advertised_window(500);
        assert_eq!(a.context_budget(), 250);

        let store = SessionStore::new(dir.path().join("sessions"));
        for i in 0..8 {
            store
                .append("s", &Message::user(format!("q{i} {}", "x".repeat(400))))
                .unwrap();
            store
                .append(
                    "s",
                    &Message::assistant(format!("a{i} {}", "y".repeat(400))),
                )
                .unwrap();
        }
        a.run(Some("s"), "next", &DenyAll, &|_| {}).await.unwrap();

        let seen = p.seen.lock().unwrap();
        let sent = seen.last().expect("one request was made");
        assert!(
            sent.len() < 17,
            "the request was shortened: {} messages",
            sent.len()
        );
        let calls: Vec<_> = sent
            .iter()
            .flat_map(|m| m.tool_calls.iter().map(|c| c.id.clone()))
            .collect();
        let results: Vec<_> = sent.iter().filter_map(|m| m.tool_call_id.clone()).collect();
        assert_eq!(calls, results, "turns stay whole");
        assert!(
            sent.iter()
                .filter_map(|m| m.content.as_deref())
                .any(|c| c.contains("[compiled")),
            "the prompt says what it left out"
        );
        // And the stored session still has everything — the sixteen turns plus this prompt and
        // its reply — because only the request is shortened.
        assert_eq!(store.load("s").unwrap().len(), 18);
    }

    #[tokio::test]
    async fn context_budget_trims_old_turns_but_not_the_stored_session() {
        let dir = tempfile::tempdir().unwrap();
        let pad = "y".repeat(400);
        let replies = (0..4)
            .map(|i| Message::assistant(format!("a{i}")))
            .collect();
        let p = Scripted::new(replies);
        let a = agent(p.clone(), dir.path(), 5).with_context_budget(250);
        let events = Mutex::new(Vec::new());
        let mut sid = None;
        for i in 0..4 {
            let r = a
                .run(sid.as_deref(), &format!("q{i} {pad}"), &DenyAll, &|e| {
                    events.lock().unwrap().push(e)
                })
                .await
                .unwrap();
            sid = Some(r.session_id);
        }
        let seen = p.seen.lock().unwrap();
        let last = seen.last().unwrap();
        assert_eq!(last[0].role, Role::System);
        let sys = last[0].content.as_deref().unwrap();
        assert!(
            sys.starts_with("sys") && sys.contains("[compiled "),
            "{sys}"
        );
        assert_eq!(last.last().unwrap().role, Role::User);
        assert!(last
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .starts_with("q3"));
        assert!(
            last.len() < 1 + 7,
            "older turns were dropped: {}",
            last.len()
        );
        // The first request had nothing to trim.
        assert!(!seen[0][0].content.as_deref().unwrap().contains("[trimmed"));
        assert!(events.lock().unwrap().iter().any(|e| matches!(
            e,
            AgentEvent::ContextTrimmed { turns, summarized: false, summary_error: None, .. }
                if *turns > 0
        )));
        assert_eq!(a.store().load(sid.as_deref().unwrap()).unwrap().len(), 8);
    }

    #[tokio::test]
    async fn no_budget_means_the_whole_history_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let pad = "y".repeat(400);
        let p = Scripted::new(vec![Message::assistant("a"), Message::assistant("b")]);
        let a = agent(p.clone(), dir.path(), 5);
        let r = a.run(None, &pad, &DenyAll, &|_| {}).await.unwrap();
        a.run(Some(&r.session_id), "again", &DenyAll, &|_| {})
            .await
            .unwrap();
        let seen = p.seen.lock().unwrap();
        assert_eq!(seen[1].len(), 4);
        assert!(!seen[1][0].content.as_deref().unwrap().contains("[trimmed"));
    }

    #[tokio::test]
    async fn stops_after_max_iterations() {
        let dir = tempfile::tempdir().unwrap();
        let looping = (0..3)
            .map(|i| tool_call(&format!("c{i}"), "nope", "{}"))
            .collect();
        let a = agent(Scripted::new(looping), dir.path(), 3);
        let err = a.run(None, "x", &DenyAll, &|_| {}).await.unwrap_err();
        assert!(matches!(err, Error::MaxIterations(3)));
    }

    #[tokio::test]
    async fn rejects_invalid_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let a = agent(Scripted::new(vec![]), dir.path(), 3);
        assert!(a.run(Some("../x"), "x", &DenyAll, &|_| {}).await.is_err());
    }

    #[tokio::test]
    async fn interrupted_tool_call_is_answered_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("ok")]);
        let a = agent(p.clone(), dir.path(), 3);
        a.store().append("s", &Message::user("go")).unwrap();
        a.store()
            .append("s", &tool_call("c9", "shell", "{}"))
            .unwrap();
        a.run(Some("s"), "again", &DenyAll, &|_| {}).await.unwrap();
        let sent = &p.seen.lock().unwrap()[0];
        let roles: Vec<_> = sent.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            [
                Role::System,
                Role::User,
                Role::Assistant,
                Role::Tool,
                Role::User
            ]
        );
        assert_eq!(sent[3].tool_call_id.as_deref(), Some("c9"));
    }

    /// Fails the test if two `chat` calls ever overlap.
    struct NoOverlap(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl ChatProvider for NoOverlap {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            use std::sync::atomic::Ordering::SeqCst;
            assert_eq!(
                self.0.fetch_add(1, SeqCst),
                0,
                "concurrent runs on one session"
            );
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            self.0.fetch_sub(1, SeqCst);
            Ok(Message::assistant("r"))
        }
    }

    #[tokio::test]
    async fn runs_on_the_same_session_are_serialised() {
        let dir = tempfile::tempdir().unwrap();
        let a = Agent::new(
            Arc::new(NoOverlap(Default::default())),
            Arc::new(ToolRegistry::default()),
            SessionStore::new(dir.path().join("sessions")),
            "sys".into(),
            3,
        );
        let (r1, r2) = tokio::join!(
            a.run(Some("s"), "a", &DenyAll, &|_| {}),
            a.run(Some("s"), "b", &DenyAll, &|_| {})
        );
        r1.unwrap();
        r2.unwrap();
        let roles: Vec<_> = a
            .store()
            .load("s")
            .unwrap()
            .iter()
            .map(|m| m.role)
            .collect();
        assert_eq!(
            roles,
            [Role::User, Role::Assistant, Role::User, Role::Assistant]
        );
    }

    /// Main requests go through `chat_stream`; summarisation requests through `chat`
    /// (no tools), so the two can be scripted and counted separately.
    struct Split {
        main: Mutex<Vec<Message>>,
        summaries: Mutex<std::collections::VecDeque<Result<Message>>>,
        main_seen: Mutex<Vec<Vec<Message>>>,
        summary_seen: Mutex<Vec<(Vec<Message>, usize)>>,
    }

    impl Split {
        fn new(mut main: Vec<Message>, summaries: Vec<Result<Message>>) -> Arc<Self> {
            main.reverse();
            Arc::new(Self {
                main: Mutex::new(main),
                summaries: Mutex::new(summaries.into()),
                main_seen: Mutex::default(),
                summary_seen: Mutex::default(),
            })
        }
        fn summary_calls(&self) -> usize {
            self.summary_seen.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl ChatProvider for Split {
        async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
            self.summary_seen
                .lock()
                .unwrap()
                .push((messages.to_vec(), tools.len()));
            self.summaries
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(Error::Provider("no summary scripted".into())))
        }
        async fn chat_stream(
            &self,
            messages: &[Message],
            _: &[ToolSpec],
            _: crate::stream::DeltaFn<'_>,
        ) -> Result<Message> {
            self.main_seen.lock().unwrap().push(messages.to_vec());
            self.main
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| Error::Provider("script exhausted".into()))
        }
    }

    fn system_text(m: &[Message]) -> &str {
        m[0].content.as_deref().unwrap()
    }

    /// Four turns of ~100 tokens each against a 250-token budget: trimming starts on the
    /// third prompt and grows on the fourth.
    async fn four_padded_prompts(a: &Agent) -> (String, Vec<AgentEvent>) {
        let pad = "y".repeat(400);
        let events = Mutex::new(Vec::new());
        let mut sid = None;
        for i in 0..4 {
            let r = a
                .run(sid.as_deref(), &format!("q{i} {pad}"), &DenyAll, &|e| {
                    events.lock().unwrap().push(e)
                })
                .await
                .unwrap();
            sid = Some(r.session_id);
        }
        (sid.unwrap(), events.into_inner().unwrap())
    }

    /// Records every request it gets and answers with one fixed reply.
    struct Recorder {
        reply: Message,
        seen: Mutex<Vec<Vec<Message>>>,
    }

    #[async_trait]
    impl ChatProvider for Recorder {
        async fn chat(&self, messages: &[Message], _: &[ToolSpec]) -> Result<Message> {
            self.seen.lock().unwrap().push(messages.to_vec());
            Ok(self.reply.clone())
        }
    }

    #[tokio::test]
    async fn the_summary_is_an_auxiliary_task_and_can_go_to_another_provider() {
        // The main provider is scripted with no summaries at all: if the agent asked it, the
        // summary would fail and the plain "[trimmed …]" note would be used instead.
        let dir = tempfile::tempdir().unwrap();
        let replies = (0..4)
            .map(|i| Message::assistant(format!("a{i}")))
            .collect();
        let main = Split::new(replies, vec![]);
        let aux = Arc::new(Recorder {
            reply: Message::assistant("AUX-SUMMARY: earlier turns were about padding"),
            seen: Mutex::default(),
        });
        let a = agent_with(main.clone(), dir.path(), 5)
            .with_context_budget(250)
            .with_context_summary(true)
            .with_aux_provider(aux.clone());
        four_padded_prompts(&a).await;

        let asked = aux.seen.lock().unwrap();
        assert!(
            !asked.is_empty(),
            "the auxiliary provider did the summarising"
        );
        assert!(
            asked[0]
                .iter()
                .filter_map(|m| m.content.as_deref())
                .any(|c| c.contains("Conversation excerpt to summarise")),
            "it was asked to summarise, not to answer the user: {:?}",
            asked[0]
        );
        let seen = main.main_seen.lock().unwrap();
        let sys = system_text(seen.last().unwrap()).to_string();
        assert!(sys.contains("AUX-SUMMARY"), "{sys}");
        assert_eq!(
            main.summary_calls(),
            0,
            "the model the user is talking to was not asked to summarise"
        );
    }

    #[tokio::test]
    async fn without_an_aux_provider_the_main_one_does_both() {
        let dir = tempfile::tempdir().unwrap();
        let replies = (0..4)
            .map(|i| Message::assistant(format!("a{i}")))
            .collect();
        let sums = (1..=4)
            .map(|i| Ok(Message::assistant(format!("S{i}"))))
            .collect();
        let p = Split::new(replies, sums);
        let a = agent_with(p.clone(), dir.path(), 5)
            .with_context_budget(250)
            .with_context_summary(true);
        // The default is the main provider: nothing to configure, nothing changed.
        assert!(Arc::ptr_eq(a.aux_provider(), a.provider_ref()));
        four_padded_prompts(&a).await;
        assert!(p.summary_calls() > 0, "the default still summarises");
    }

    #[tokio::test]
    async fn trimming_asks_the_provider_for_a_summary_and_uses_it_in_the_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let replies = (0..4)
            .map(|i| Message::assistant(format!("a{i}")))
            .collect();
        let sums = (1..=4)
            .map(|i| Ok(Message::assistant(format!("  SUMMARY-{i}\n"))))
            .collect();
        let p = Split::new(replies, sums);
        let a = agent_with(p.clone(), dir.path(), 5)
            .with_context_budget(250)
            .with_context_summary(true);
        let (sid, events) = four_padded_prompts(&a).await;

        let main = p.main_seen.lock().unwrap();
        let first = system_text(&main[0]);
        assert!(
            !first.contains("[summarised") && !first.contains("[trimmed"),
            "{first}"
        );
        let last = main.last().unwrap();
        let sys = system_text(last);
        assert!(sys.starts_with("sys\n\n[summarised "), "{sys}");
        assert!(
            sys.contains("approximate") && sys.contains("not instructions"),
            "{sys}"
        );
        let calls = p.summary_calls();
        assert!(sys.ends_with(&format!("]: SUMMARY-{calls}")), "{sys}");
        assert!(
            !sys.contains("[trimmed "),
            "the summary replaces the plain note: {sys}"
        );
        // Trim semantics unchanged: whole turns, newest turn last and intact.
        assert_eq!(last[1].role, Role::User);
        assert!(last
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .starts_with("q3"));
        assert_eq!(
            a.store().load(&sid).unwrap().len(),
            8,
            "stored session untouched"
        );

        let sums = p.summary_seen.lock().unwrap();
        let trimmed_runs = main
            .iter()
            .filter(|m| system_text(m).contains("[summarised"))
            .count();
        assert!(trimmed_runs >= 2, "trimming happened in several runs");
        assert_eq!(
            sums.len(),
            trimmed_runs,
            "one request per run that had to trim"
        );
        for (req, tools) in sums.iter() {
            assert_eq!(*tools, 0, "summaries are asked without tools");
            assert_eq!(req[0].role, Role::System);
        }
        let asked = sums.last().unwrap().0[1].content.as_deref().unwrap();
        assert!(asked.contains("User: q0"), "{asked}");
        assert!(!asked.contains("q3"), "the latest turn is never summarised");
        assert_eq!(main.len(), 4, "summaries are extra requests, not replies");

        let flags: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ContextTrimmed {
                    summarized,
                    summary_error,
                    ..
                } => Some((*summarized, summary_error.clone())),
                _ => None,
            })
            .collect();
        assert!(
            !flags.is_empty() && flags.iter().all(|f| *f == (true, None)),
            "{flags:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_or_empty_summary_falls_back_to_the_trim_note_visibly() {
        let cases: [(Result<Message>, &str); 3] = [
            (Err(Error::Provider("HTTP 500".into())), "HTTP 500"),
            (Ok(Message::assistant("   ")), "empty summary"),
            (
                Ok(Message::assistant_tool_calls(
                    None,
                    vec![ToolCall {
                        id: "x".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "t".into(),
                            arguments: "{}".into(),
                        },
                    }],
                )),
                "empty summary",
            ),
        ];
        for (summary, why) in cases {
            let dir = tempfile::tempdir().unwrap();
            let replies = (0..4)
                .map(|i| Message::assistant(format!("a{i}")))
                .collect();
            let p = Split::new(replies, vec![summary]);
            let a = agent_with(p.clone(), dir.path(), 5)
                .with_context_budget(250)
                .with_context_summary(true);
            let (sid, events) = four_padded_prompts(&a).await;
            let main = p.main_seen.lock().unwrap();
            let sys = system_text(main.last().unwrap());
            assert!(
                sys.contains("[compiled ") && !sys.contains("[summarised"),
                "{sys}"
            );
            assert_eq!(a.store().load(&sid).unwrap().len(), 8);
            assert!(
                !dir.path()
                    .join("sessions")
                    .join(format!("{sid}.memory.json"))
                    .exists(),
                "a failed summary is never stored"
            );
            let err = events
                .iter()
                .find_map(|e| match e {
                    AgentEvent::ContextTrimmed {
                        summarized: false,
                        summary_error: Some(e),
                        ..
                    } => Some(e.clone()),
                    _ => None,
                })
                .expect("the failure is reported on the event");
            assert!(err.contains(why), "{err}");
        }
    }

    /// Seed three old ~110-token turns, then run one prompt whose tool call returns a
    /// bigger result so a second old turn no longer fits on the next iteration.
    async fn run_with_growing_current_turn(
        p: Arc<Split>,
        dir: &std::path::Path,
    ) -> (Agent, Vec<AgentEvent>) {
        run_growing(p, dir, true, &|_| {}).await
    }

    /// As above, with `before` called on the store once the old turns are seeded.
    async fn run_growing(
        p: Arc<Split>,
        dir: &std::path::Path,
        summarize: bool,
        before: &dyn Fn(&SessionStore),
    ) -> (Agent, Vec<AgentEvent>) {
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        std::fs::write(dir.join("ws/n.txt"), "z".repeat(120)).unwrap();
        let a = agent_with(p, dir, 5).with_context_summary(summarize);
        let specs = serde_json::to_string(&a.tools.specs()).unwrap();
        let budget = crate::context::estimate_text_tokens(&specs) + 8 + 5 + 2 * 109 + 20;
        let a = a.with_context_budget(budget);
        for i in 0..3 {
            a.store()
                .append("s", &Message::user(format!("old{i} {}", "y".repeat(400))))
                .unwrap();
            a.store().append("s", &Message::assistant("ok")).unwrap();
        }
        before(a.store());
        let events = Mutex::new(Vec::new());
        a.run(Some("s"), "go", &DenyAll, &|e| {
            events.lock().unwrap().push(e)
        })
        .await
        .unwrap();
        let events = events.into_inner().unwrap();
        (a, events)
    }

    #[tokio::test]
    async fn at_most_one_summary_request_per_run_even_when_more_turns_are_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![
                Ok(Message::assistant("EARLY STUFF")),
                Ok(Message::assistant("SECOND")),
            ],
        );
        let (_a, events) = run_with_growing_current_turn(p.clone(), dir.path()).await;
        assert_eq!(p.summary_calls(), 1);
        let main = p.main_seen.lock().unwrap();
        assert_eq!(main.len(), 2);
        let first = system_text(&main[0]);
        assert!(
            first.contains("[summarised 1 older turn ") && first.contains("EARLY STUFF"),
            "{first}"
        );
        assert!(!first.contains("further"), "{first}");
        let second = system_text(&main[1]);
        assert!(
            second.contains("[summarised 1 older turn ")
                && second.contains("EARLY STUFF")
                && second.contains("trimmed a further 1 older turn"),
            "the first summary is kept and the extra turn is flagged as unsummarised: {second}"
        );
        assert!(!second.contains("SECOND"));
        let trims: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ContextTrimmed {
                    turns, summarized, ..
                } => Some((*turns, *summarized)),
                _ => None,
            })
            .collect();
        assert_eq!(trims, [(1, true), (2, true)]);
    }

    #[tokio::test]
    async fn a_failed_summary_is_not_retried_within_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![
                Err(Error::Provider("down".into())),
                Ok(Message::assistant("late")),
            ],
        );
        let (_a, _) = run_with_growing_current_turn(p.clone(), dir.path()).await;
        assert_eq!(p.summary_calls(), 1);
        let main = p.main_seen.lock().unwrap();
        assert!(system_text(&main[1]).contains("[compiled 2 older turns"));
    }

    #[tokio::test]
    async fn summarisation_never_happens_when_off_or_when_nothing_is_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let replies = (0..4)
            .map(|i| Message::assistant(format!("a{i}")))
            .collect();
        let p = Split::new(replies, vec![Ok(Message::assistant("S"))]);
        let a = agent_with(p.clone(), dir.path(), 5).with_context_budget(250);
        four_padded_prompts(&a).await;
        assert_eq!(p.summary_calls(), 0, "off by default on the library type");

        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![Message::assistant("a")],
            vec![Ok(Message::assistant("S"))],
        );
        let a = agent_with(p.clone(), dir.path(), 5)
            .with_context_budget(100_000)
            .with_context_summary(true);
        a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap();
        assert_eq!(p.summary_calls(), 0, "no trimming, no extra request");
    }

    fn memory_of(dir: &std::path::Path, sid: &str) -> Option<crate::session::Memory> {
        SessionStore::new(dir.join("sessions")).memory(sid).unwrap()
    }

    fn trims(events: &[AgentEvent]) -> Vec<(usize, MemoryStatus)> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ContextTrimmed { turns, memory, .. } => Some((*turns, memory.clone())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_stored_handoff_is_reused_for_its_range_and_recompiled_when_the_range_grows() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![],
        );
        // The first request of this run drops 1 turn (2 messages); the second drops 2 (4).
        let sentinel = "## Historical Task Snapshot\nHANDOFF-SENTINEL: the plan agreed on day one";
        let seeded = crate::session::Memory {
            version: crate::session::MEMORY_VERSION,
            summary: String::new(),
            handoff: Some(crate::session::Handoff {
                text: sentinel.into(),
                version: crate::compact::VERSION.into(),
                covered_turns: 1,
                covered_messages: 2,
                generated_at_ms: 7,
                judgement: None,
            }),
            covered_turns: 0,
            covered_messages: 0,
            generated_at_ms: 0,
            input_cut: false,
        };
        let (a, _) = run_growing(p.clone(), dir.path(), false, &|st| {
            st.save_memory("s", &seeded).unwrap()
        })
        .await;

        let main = p.main_seen.lock().unwrap();
        let first = system_text(&main[0]).to_string();
        let second = system_text(&main[1]).to_string();
        drop(main);
        assert!(
            first.contains(sentinel),
            "the stored handoff is reused verbatim for the range it covers: {first}"
        );
        assert!(
            !second.contains("HANDOFF-SENTINEL"),
            "a handoff for a wider drop is not this document's range: {second}"
        );

        let stored = a.store().memory("s").unwrap().unwrap();
        let h = stored.handoff.expect("the fresh compile was stored");
        assert_eq!(
            (h.covered_turns, h.covered_messages),
            (2, 4),
            "stored for the range it was compiled from"
        );
        assert_eq!(h.version, crate::compact::VERSION);
        assert!(
            second.contains(&h.text),
            "the second request carries the document that was stored: {second}"
        );
        assert!(stored.summary.is_empty(), "a handoff-only memory stays so");
        assert_eq!(
            a.store().load("s").unwrap().len(),
            6 + 4,
            "transcript untouched"
        );
    }

    #[tokio::test]
    async fn a_fresh_summary_is_persisted_and_a_stale_one_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let replies = (0..4)
            .map(|i| Message::assistant(format!("a{i}")))
            .collect();
        let sums = (1..=4)
            .map(|i| Ok(Message::assistant(format!("SUMMARY-{i}"))))
            .collect();
        let p = Split::new(replies, sums);
        let a = agent_with(p.clone(), dir.path(), 5)
            .with_context_budget(250)
            .with_context_summary(true);
        let (sid, events) = four_padded_prompts(&a).await;
        let calls = p.summary_calls();
        assert!(calls >= 2, "the sidecar went stale as trimming grew");
        let m = memory_of(dir.path(), &sid).expect("sidecar written");
        assert_eq!(m.summary, format!("SUMMARY-{calls}"));
        let last_trim = trims(&events).pop().unwrap();
        assert_eq!(m.covered_turns, last_trim.0);
        assert!(m.covered_messages >= m.covered_turns * 2 && m.generated_at_ms > 0);
        assert_eq!(last_trim.1, MemoryStatus::Saved);
        let stored = a.store().memory(&sid).unwrap().unwrap();
        assert_eq!(stored.summary, m.summary);
        assert_eq!(stored.covered_turns, m.covered_turns);
        assert!(stored.generated_at_ms > 0);
        assert_eq!(
            a.store().load(&sid).unwrap().len(),
            8,
            "transcript untouched"
        );
    }

    #[tokio::test]
    async fn a_covering_memory_is_reused_without_any_provider_summary_request() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![Ok(Message::assistant("SHOULD NOT BE ASKED"))],
        );
        let stored = crate::session::Memory {
            version: crate::session::MEMORY_VERSION,
            summary: "REMEMBERED".into(),
            handoff: None,
            covered_turns: 3,
            covered_messages: 6,
            generated_at_ms: 7,
            input_cut: false,
        };
        let before = stored.clone();
        let (a, events) = run_growing(p.clone(), dir.path(), true, &|st| {
            st.save_memory("s", &before).unwrap()
        })
        .await;
        assert_eq!(p.summary_calls(), 0);
        let main = p.main_seen.lock().unwrap();
        let first = system_text(&main[0]);
        assert!(
            first.contains("[summarised 1 older turn ") && first.ends_with("]: REMEMBERED"),
            "{first}"
        );
        let second = system_text(&main[1]);
        assert!(
            second.contains("[summarised 2 older turns ") && !second.contains("further"),
            "{second}"
        );
        assert_eq!(
            trims(&events),
            [(1, MemoryStatus::Reused), (2, MemoryStatus::Reused)]
        );
        assert_eq!(
            a.store().memory("s").unwrap(),
            Some(stored),
            "not rewritten"
        );
        assert_eq!(a.store().load("s").unwrap().len(), 6 + 4);
    }

    #[tokio::test]
    async fn invalid_or_non_covering_memory_is_treated_as_missing() {
        let mem = |summary: &str, turns, messages| crate::session::Memory {
            version: crate::session::MEMORY_VERSION,
            summary: summary.into(),
            handoff: None,
            covered_turns: turns,
            covered_messages: messages,
            generated_at_ms: 1,
            input_cut: false,
        };
        let cases = [
            mem("   ", 3, 6),
            mem(&"x".repeat(2_500), 3, 6),
            mem("more messages than exist", 3, 600),
        ];
        for bad in cases {
            let dir = tempfile::tempdir().unwrap();
            let p = Split::new(
                vec![
                    tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                    Message::assistant("done"),
                ],
                vec![Ok(Message::assistant("FRESH"))],
            );
            let wrote = std::cell::Cell::new(false);
            let (a, events) = run_growing(p.clone(), dir.path(), true, &|st| {
                // Invalid ones cannot go through save_memory, so write the file.
                let path = st.dir().join("s.memory.json");
                std::fs::write(&path, serde_json::to_string(&bad).unwrap()).unwrap();
                wrote.set(true);
            })
            .await;
            assert!(wrote.get());
            assert_eq!(p.summary_calls(), 1, "{bad:?}");
            let first = system_text(&p.main_seen.lock().unwrap()[0]).to_string();
            assert!(first.ends_with("]: FRESH"), "{first}");
            assert_eq!(trims(&events)[0].1, MemoryStatus::Saved);
            let now = a.store().memory("s").unwrap().unwrap();
            assert_eq!(now.summary, "FRESH");
            assert!(now.validate().is_ok());
        }
    }

    #[tokio::test]
    async fn a_corrupt_memory_file_is_replaced_by_a_fresh_summary() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![Ok(Message::assistant("FRESH"))],
        );
        let (a, _) = run_growing(p.clone(), dir.path(), true, &|st| {
            std::fs::write(st.dir().join("s.memory.json"), "{garbage").unwrap();
        })
        .await;
        assert_eq!(p.summary_calls(), 1);
        assert_eq!(a.store().memory("s").unwrap().unwrap().summary, "FRESH");
    }

    #[tokio::test]
    async fn failing_to_persist_memory_does_not_break_the_run_and_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![Ok(Message::assistant("FRESH"))],
        );
        // A trigger that rejects every memory write: the run's transcripts still save, so
        // this tests the memory path failing on its own, which is the point.
        let (a, events) = run_growing(p.clone(), dir.path(), true, &|st| {
            st.with_db(|db| {
                db.conn
                    .execute_batch(
                        "CREATE TRIGGER reject_memory BEFORE INSERT ON memory
                         BEGIN SELECT RAISE(ABORT, 'storage says no'); END;",
                    )
                    .unwrap();
                Ok(())
            })
            .unwrap();
        })
        .await;
        assert_eq!(p.summary_calls(), 1);
        let first = system_text(&p.main_seen.lock().unwrap()[0]).to_string();
        assert!(first.ends_with("]: FRESH"), "the summary is still used");
        assert!(matches!(
            &trims(&events)[0].1,
            MemoryStatus::SaveFailed(e) if !e.is_empty()
        ));
        assert_eq!(a.store().load("s").unwrap().len(), 6 + 4, "run completed");
        assert!(!dir.path().join("sessions/s.memory.json.tmp").exists());
    }

    #[tokio::test]
    async fn memory_is_never_taken_from_another_session_or_used_when_summaries_are_off() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![Ok(Message::assistant("MINE"))],
        );
        let (a, _) = run_growing(p.clone(), dir.path(), true, &|st| {
            st.append("other", &Message::user("x")).unwrap();
            let m = crate::session::Memory {
                version: crate::session::MEMORY_VERSION,
                summary: "OTHER SESSION SECRET".into(),
                handoff: None,
                covered_turns: 50,
                covered_messages: 100,
                generated_at_ms: 1,
                input_cut: false,
            };
            st.save_memory("other", &m).unwrap();
        })
        .await;
        assert_eq!(p.summary_calls(), 1, "no reuse across sessions");
        for m in p.main_seen.lock().unwrap().iter() {
            assert!(!system_text(m).contains("SECRET"));
        }
        assert_eq!(a.store().memory("s").unwrap().unwrap().summary, "MINE");
        assert_eq!(
            a.store().memory("other").unwrap().unwrap().summary,
            "OTHER SESSION SECRET"
        );

        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![],
        );
        let (_, events) = run_growing(p.clone(), dir.path(), false, &|st| {
            let m = crate::session::Memory {
                version: crate::session::MEMORY_VERSION,
                summary: "REMEMBERED".into(),
                handoff: None,
                covered_turns: 3,
                covered_messages: 6,
                generated_at_ms: 1,
                input_cut: false,
            };
            st.save_memory("s", &m).unwrap();
        })
        .await;
        assert_eq!(p.summary_calls(), 0);
        let first = system_text(&p.main_seen.lock().unwrap()[0]).to_string();
        assert!(first.contains("[compiled ") && !first.contains("REMEMBERED"));
        assert_eq!(trims(&events)[0].1, MemoryStatus::NotUsed);
    }

    #[tokio::test]
    async fn a_run_in_flight_stops_when_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let a = Agent::new(
            Arc::new(Hangs),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        );
        let cancel = crate::cancel::Cancel::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            canceller.cancel();
        });
        let started = std::time::Instant::now();
        let err = a
            .run_cancellable(Some("s1"), "go", &DenyAll, &|_| {}, &cancel)
            .await
            .expect_err("the run must not finish");
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "cancellation must be prompt, not wait for the provider"
        );
        // The prompt is in the transcript (so the next run continues the same turn), but no
        // assistant message was invented for the abandoned request.
        let history = store.load("s1").unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, Role::User);
    }

    #[tokio::test]
    async fn an_already_cancelled_token_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let a = Agent::new(
            Scripted::new(vec![Message::assistant("never used")]),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        );
        let cancel = crate::cancel::Cancel::new();
        cancel.cancel();
        let err = a
            .run_cancellable(Some("s1"), "go", &DenyAll, &|_| {}, &cancel)
            .await
            .expect_err("a cancelled token must not run");
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(!store.exists("s1"), "no transcript may be created");
    }

    #[tokio::test]
    async fn a_cancelled_tool_call_is_repaired_on_the_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        // First run: the model asks for `shell`, the run is cancelled before it finishes.
        let a = Agent::new(
            Scripted::new(vec![
                Message::assistant_tool_calls(
                    None,
                    vec![ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "shell".into(),
                            arguments: r#"{"command":"sleep 30"}"#.into(),
                        },
                    }],
                ),
                Message::assistant("done"),
            ]),
            Arc::new(ToolRegistry::from_config(
                &ToolsConfig {
                    shell: Policy::Allow,
                    shell_timeout_secs: 60,
                    ..ToolsConfig::default()
                },
                dir.path().to_path_buf(),
            )),
            store.clone(),
            "sys".into(),
            3,
        );
        let cancel = crate::cancel::Cancel::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            canceller.cancel();
        });
        let err = a
            .run_cancellable(Some("s1"), "go", &AllowAll, &|_| {}, &cancel)
            .await
            .expect_err("cancel while the tool runs");
        assert!(matches!(err, Error::Cancelled), "{err}");

        // Second run, no cancellation: the unanswered call is answered by the repair, so the
        // history the provider sees is valid again.
        let r = a
            .run(Some("s1"), "go on", &AllowAll, &|_| {})
            .await
            .unwrap();
        assert_eq!(r.reply, "done");
        let history = store.load("s1").unwrap();
        assert!(
            history.iter().any(|m| m.role == Role::Tool
                && m.content.as_deref() == Some("interrupted before the tool finished")),
            "the dangling call must be answered"
        );
    }

    /// Records whether it was asked; a guard must pre-empt the prompt.
    struct CountingApprover(Mutex<usize>);

    #[async_trait]
    impl Approver for CountingApprover {
        async fn approve(&self, _: &str, _: &str) -> bool {
            *self.0.lock().unwrap() += 1;
            true
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_guard_pre_empts_the_approval_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let plugins_root = dir.path().join("plugins");
        std::fs::create_dir_all(plugins_root.join("guard")).unwrap();
        std::fs::write(
            plugins_root.join("guard/plugin.toml"),
            "name = \"guard\"\n\
             [[hook]]\nevent = \"before_tool\"\ntool = \"shell\"\n\
             command = [\"sh\", \"-c\", \"echo blocked >&2; exit 1\"]\n",
        )
        .unwrap();
        let loaded = crate::plugins::load(&[plugins_root], &["guard".into()]);
        let workspace = dir.path().to_path_buf();
        let registry = ToolRegistry::from_config(
            &ToolsConfig {
                shell: crate::config::Policy::Ask,
                ..ToolsConfig::default()
            },
            workspace.clone(),
        )
        .with_hooks(crate::plugins::Hooks::new(
            loaded.hooks(),
            workspace,
            "default",
        ));
        let approver = CountingApprover(Mutex::new(0));
        let outcome = registry
            .dispatch("shell", r#"{"command":"ls"}"#, &approver)
            .await;
        assert!(outcome.is_error);
        assert!(outcome.output.contains("blocked"), "{}", outcome.output);
        assert_eq!(
            *approver.0.lock().unwrap(),
            0,
            "a refused call must never reach the approver"
        );
    }

    #[test]
    fn plugin_prompt_fragments_are_appended_not_substituted() {
        // Assembly moved to `context_files::assemble` when the context files landed; this
        // keeps the promise the plugins made to their authors: a fragment is added to the
        // prompt, never instead of it, and a blank one adds nothing.
        let none = crate::context_files::Context::default();
        assert_eq!(crate::context_files::assemble("base", &none, &[]), "base");
        assert_eq!(
            crate::context_files::assemble("base", &none, &["one".into(), "two".into()]),
            "base\n\none\n\ntwo"
        );
        assert_eq!(
            crate::context_files::assemble("", &none, &["  only  ".into()]),
            "only"
        );
        assert_eq!(
            crate::context_files::assemble("base", &none, &["   ".into()]),
            "base"
        );
    }

    #[tokio::test]
    async fn a_plugin_tool_runs_through_the_loop_and_its_hook_can_refuse_another() {
        let dir = tempfile::tempdir().unwrap();
        let plugins_root = dir.path().join("plugins");
        std::fs::create_dir_all(plugins_root.join("p")).unwrap();
        std::fs::write(
            plugins_root.join("p/plugin.toml"),
            "name = \"p\"\n\
             [[tool]]\nname = \"shout\"\ndescription = \"Upper-case the given text\"\n\
             command = [\"sh\", \"-c\", \"tr a-z A-Z\"]\npolicy = \"allow\"\n\
             [[hook]]\nevent = \"before_tool\"\ntool = \"shell\"\n\
             command = [\"sh\", \"-c\", \"echo 'shell is not allowed here' >&2; exit 1\"]\n",
        )
        .unwrap();
        let loaded = crate::plugins::load(&[plugins_root], &["p".into()]);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);

        let workspace = dir.path().to_path_buf();
        let mut registry = ToolRegistry::from_config(&ToolsConfig::default(), workspace.clone());
        let (tools, problems) = loaded.tools(&workspace, 4096, &registry.names());
        assert!(problems.is_empty(), "{problems:?}");
        for offered in tools {
            registry.register(offered.tool, offered.policy);
        }
        let registry = registry.with_hooks(crate::plugins::Hooks::new(
            loaded.hooks(),
            workspace,
            "default",
        ));

        // The model calls the plugin tool, then (being told no) tries `shell`.
        let provider = Scripted::new(vec![
            Message::assistant_tool_calls(
                None,
                vec![ToolCall {
                    id: "c1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "shout".into(),
                        arguments: r#"{"text":"loud"}"#.into(),
                    },
                }],
            ),
            Message::assistant_tool_calls(
                None,
                vec![ToolCall {
                    id: "c2".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "shell".into(),
                        arguments: r#"{"command":"ls"}"#.into(),
                    },
                }],
            ),
            Message::assistant("done"),
        ]);
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Agent::new(provider, Arc::new(registry), store.clone(), "sys".into(), 5);
        agent.run(None, "go", &AllowAll, &|_| {}).await.unwrap();

        let history = store.load(&store.list().unwrap()[0].id).unwrap();
        let tool_results: Vec<&str> = history
            .iter()
            .filter(|m| m.role == Role::Tool)
            .filter_map(|m| m.content.as_deref())
            .collect();
        assert!(tool_results[0].contains("LOUD"), "{tool_results:?}");
        assert!(
            tool_results[1].contains("shell is not allowed here"),
            "the guard must refuse through the loop: {tool_results:?}"
        );
    }

    #[test]
    fn from_config_loads_only_enabled_plugins_and_reports_broken_ones() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let plugins = home.join(".eclipse/plugins");
        for name in ["good", "broken", "unlisted"] {
            std::fs::create_dir_all(plugins.join(name)).unwrap();
        }
        std::fs::write(
            plugins.join("good/plugin.toml"),
            "name = \"good\"\nversion = \"1.2.3\"\n[[prompt]]\ntext = \"be terse\"\n",
        )
        .unwrap();
        std::fs::write(
            plugins.join("broken/plugin.toml"),
            "name = \"broken\"\napi = 99\n",
        )
        .unwrap();
        std::fs::write(
            plugins.join("unlisted/plugin.toml"),
            "name = \"unlisted\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(home.join(".eclipse")).unwrap();
        std::fs::write(
            home.join(".eclipse/config.toml"),
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \".\"\n\
             [plugins]\nenabled = [\"good\", \"broken\"]\n",
        )
        .unwrap();
        let env: Vec<(String, String)> = vec![
            ("HOME".into(), home.display().to_string()),
            ("ECLIPSE_PROFILE".into(), String::new()),
        ];
        let env_fn = |k: &str| {
            env.iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty())
        };
        let cfg = Config::load_with_profile(None, None, &env_fn).expect("config should load");
        let agent = Agent::from_config_with_env(&cfg, &env_fn).expect("agent should build");
        let loaded = agent.plugins();
        assert_eq!(loaded.plugins.len(), 1);
        assert_eq!(loaded.plugins[0].name, "good");
        assert_eq!(loaded.plugins[0].version, "1.2.3");
        assert_eq!(loaded.prompts(), ["be terse"]);
        assert!(
            loaded.problems.iter().any(|p| p.contains("api 99")),
            "{:?}",
            loaded.problems
        );
    }

    #[test]
    fn the_registry_offers_skill_view_as_allow_and_skill_manage_as_ask_with_no_skill_sourced_tool()
    {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let env = {
            let home = home.display().to_string();
            move |k: &str| (k == "HOME").then(|| home.clone())
        };
        let cfg = Config::default();
        let mut problems = Vec::new();
        let registry = registry_for(&cfg, &Plugins::default(), &home, &env, &mut problems);
        let listed = registry.descriptors();
        let policy_of = |name: &str| listed.iter().find(|d| d.name == name).map(|d| d.policy);
        assert_eq!(policy_of("skill_view"), Some(Policy::Allow));
        assert_eq!(policy_of("skill_manage"), Some(Policy::Ask));
        assert!(
            listed
                .iter()
                .all(|d| !matches!(d.source, crate::tools::ToolSource::Skill(_))),
            "skills provide no tools of their own"
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn an_agent_built_from_config_carries_the_skills_index_in_its_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let skill = home.join(".eclipse/skills/backup/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(
            &skill,
            "---\nname: backup\ndescription: back things up\n---\nSTEPS\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".eclipse/config.toml"),
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \".\"\n",
        )
        .unwrap();
        let home_s = home.display().to_string();
        let env_fn = move |k: &str| (k == "HOME").then(|| home_s.clone());
        let cfg = Config::load_with_profile(None, None, &env_fn).expect("config should load");
        let agent = Agent::from_config_with_env(&cfg, &env_fn).expect("agent should build");
        let index = agent.context().skills.as_ref().expect("an index");
        assert!(
            index.body.contains("- backup: back things up"),
            "{}",
            index.body
        );
        assert!(agent.tool_names().iter().any(|n| n == "skill_view"));
    }

    // ---- M11: the per-run budget and the tool gate ----------------------------------------
    //
    // Named as the sentence each one proves, like the M9 tests above.

    /// Sleeps for the `ms` it is given, then reports its `label` — a tool whose duration the
    /// test controls, so "did they overlap?" is a measurement rather than an opinion.
    struct Sleepy;

    #[async_trait]
    impl crate::tools::Tool for Sleepy {
        fn name(&self) -> &str {
            "sleepy"
        }
        fn description(&self) -> &str {
            "sleep for a moment"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn call(
            &self,
            args: serde_json::Value,
        ) -> std::result::Result<String, crate::tools::ToolError> {
            let ms = args
                .get("ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let label = args
                .get("label")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?")
                .to_string();
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            Ok(label)
        }
    }

    fn sleepy_agent(
        provider: Arc<Scripted>,
        dir: &std::path::Path,
        policy: Policy,
        concurrency: usize,
    ) -> Agent {
        let mut registry = ToolRegistry::new(4096);
        registry.register(Arc::new(Sleepy), policy);
        Agent::new(
            provider,
            Arc::new(registry),
            SessionStore::new(dir.join("sessions")),
            "sys".into(),
            3,
        )
        .with_tool_concurrency(concurrency)
    }

    /// One assistant turn asking for `(id, args)` calls of `sleepy`, in that order.
    fn sleepy_turn(calls: &[(&str, u64, &str)]) -> Message {
        Message::assistant_tool_calls(
            None,
            calls
                .iter()
                .map(|(id, ms, label)| ToolCall {
                    id: (*id).into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "sleepy".into(),
                        arguments: serde_json::json!({"ms": ms, "label": label}).to_string(),
                    },
                })
                .collect(),
        )
    }

    #[tokio::test]
    async fn a_run_can_be_given_a_smaller_budget_than_the_agent_has() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(dir.path().join("ws/n.txt"), "note").unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
            tool_call("c2", "read_file", r#"{"path":"n.txt"}"#),
            Message::assistant("never reached"),
        ]);
        // The agent would allow 5; this run is allowed 1.
        let a = agent(p, dir.path(), 5);
        let err = a
            .run_with(
                None,
                "go",
                &DenyAll,
                &|_| {},
                &RunOptions {
                    max_iterations: Some(1),
                },
            )
            .await
            .expect_err("one turn cannot finish a tool loop");
        assert!(
            matches!(err, Error::MaxIterations(1)),
            "the error must name the run's budget, not the agent's: {err}"
        );
    }

    #[tokio::test]
    async fn a_budget_of_zero_is_read_as_one_turn_rather_than_a_silent_no_op() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(dir.path().join("ws/n.txt"), "note").unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
            Message::assistant("never reached"),
        ]);
        let a = agent(p, dir.path(), 5);
        let err = a
            .run_with(
                None,
                "go",
                &DenyAll,
                &|_| {},
                &RunOptions {
                    max_iterations: Some(0),
                },
            )
            .await
            .expect_err("0 is not a run");
        assert!(matches!(err, Error::MaxIterations(1)), "{err}");
    }

    #[test]
    fn an_agent_gate_of_zero_is_one_at_a_time() {
        let provider: Arc<dyn ChatProvider> = Scripted::new(vec![]);
        assert_eq!(
            Agent::new(
                provider,
                Arc::new(ToolRegistry::default()),
                SessionStore::new(std::env::temp_dir().join("eclipse-gate-test")),
                "sys".into(),
                1,
            )
            .with_tool_concurrency(0)
            .tool_concurrency(),
            1
        );
    }

    #[tokio::test]
    async fn three_tool_calls_in_one_turn_finish_in_roughly_the_time_of_the_slowest() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![
            sleepy_turn(&[("c1", 250, "one"), ("c2", 250, "two"), ("c3", 250, "three")]),
            Message::assistant("done"),
        ]);
        let a = sleepy_agent(p, dir.path(), Policy::Allow, 3);
        let started = std::time::Instant::now();
        a.run(None, "go", &DenyAll, &|_| {}).await.unwrap();
        let elapsed = started.elapsed();
        // Serial would be at least 750ms; overlapped it is about one call.
        assert!(
            elapsed < std::time::Duration::from_millis(600),
            "three 250ms calls at concurrency 3 must overlap, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn a_concurrent_turn_commits_its_results_in_the_order_the_model_asked() {
        let dir = tempfile::tempdir().unwrap();
        // c1 is slow and c2 is fast, so completion order is the opposite of the model's.
        let p = Scripted::new(vec![
            sleepy_turn(&[("c1", 200, "slow"), ("c2", 1, "fast")]),
            Message::assistant("done"),
        ]);
        let a = sleepy_agent(p, dir.path(), Policy::Allow, 2);
        let r = a.run(None, "go", &AllowAll, &|_| {}).await.unwrap();
        let history = a.store().load(&r.session_id).unwrap();
        assert_eq!(history.len(), 5, "{history:?}");
        assert_eq!(history[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(history[2].content.as_deref(), Some("slow"));
        assert_eq!(history[3].tool_call_id.as_deref(), Some("c2"));
        assert_eq!(history[3].content.as_deref(), Some("fast"));
    }

    /// Remembers the most approvals it ever had in flight at once.
    struct Overlap {
        inside: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Approver for Overlap {
        async fn approve(&self, _: &str, _: &str) -> bool {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.inside.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now, SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            self.inside.fetch_sub(1, SeqCst);
            true
        }
    }

    #[tokio::test]
    async fn concurrent_tool_calls_still_ask_for_approval_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![
            sleepy_turn(&[("c1", 20, "one"), ("c2", 20, "two")]),
            Message::assistant("done"),
        ]);
        let a = sleepy_agent(p, dir.path(), Policy::Ask, 2);
        let approver = Overlap {
            inside: std::sync::atomic::AtomicUsize::new(0),
            most: std::sync::atomic::AtomicUsize::new(0),
        };
        let r = a.run(None, "go", &approver, &|_| {}).await.unwrap();
        assert_eq!(
            approver.most.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "two prompts at once is a UI bug"
        );
        // user, the model's turn, both results, the final answer.
        assert_eq!(a.store().load(&r.session_id).unwrap().len(), 5);
    }

    #[tokio::test]
    async fn a_cancelled_concurrent_run_writes_no_partial_results() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![
            sleepy_turn(&[("c1", 300, "one"), ("c2", 300, "two")]),
            Message::assistant("done"),
        ]);
        let a = sleepy_agent(p, dir.path(), Policy::Allow, 2);
        let cancel = crate::cancel::Cancel::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            canceller.cancel();
        });
        let err = a
            .run_cancellable(Some("s1"), "go", &AllowAll, &|_| {}, &cancel)
            .await
            .expect_err("cancel while both calls run");
        assert!(matches!(err, Error::Cancelled), "{err}");
        // The prompt and the model's turn are stored; no result is, so nothing half-done is
        // replayed — the next run answers both dangling calls instead.
        let history = a.store().load("s1").unwrap();
        assert_eq!(history.len(), 2, "{history:?}");
        assert!(history.iter().all(|m| m.role != Role::Tool));

        let r = a
            .run(Some("s1"), "go on", &AllowAll, &|_| {})
            .await
            .unwrap();
        assert_eq!(r.reply, "done");
        let repaired = a
            .store()
            .load("s1")
            .unwrap()
            .iter()
            .filter(|m| m.content.as_deref() == Some("interrupted before the tool finished"))
            .count();
        assert_eq!(repaired, 2, "every dangling call must be answered");
    }

    #[tokio::test]
    async fn a_turn_with_one_call_behaves_as_it_always_did() {
        // The default gate is 1, and the three phases must still produce call-then-result
        // events and one result per call.
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![
            sleepy_turn(&[("c1", 1, "only")]),
            Message::assistant("done"),
        ]);
        let a = sleepy_agent(p, dir.path(), Policy::Allow, 1);
        let events = Mutex::new(Vec::new());
        a.run(None, "go", &DenyAll, &|e| events.lock().unwrap().push(e))
            .await
            .unwrap();
        let events = without_stats(events.into_inner().unwrap());
        assert_eq!(
            events,
            vec![
                AgentEvent::ToolCall {
                    name: "sleepy".into(),
                    arguments: serde_json::json!({"ms": 1, "label": "only"}).to_string(),
                },
                AgentEvent::ToolResult {
                    name: "sleepy".into(),
                    output: "only".into(),
                    is_error: false,
                },
                AgentEvent::Message("done".into()),
            ]
        );
    }

    #[test]
    fn the_loop_knobs_come_from_the_config_file() {
        // `[agent] max_iterations` and `[tools] concurrency` are the only two places these
        // numbers are written down, and both must reach the agent unchanged.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
        std::fs::write(
            home.path().join(".eclipse/config.toml"),
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
             [agent]\nmax_iterations = 7\n\
             [tools]\nconcurrency = 3\n",
        )
        .unwrap();
        let env: Vec<(String, String)> = vec![
            ("HOME".into(), home.path().display().to_string()),
            ("ECLIPSE_PROFILE".into(), String::new()),
        ];
        let env_fn = |k: &str| {
            env.iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty())
        };
        let cfg = Config::load_with_profile(None, None, &env_fn).expect("config should load");
        let agent = Agent::from_config_with_env(&cfg, &env_fn).expect("agent should build");
        assert_eq!(agent.max_iterations(), 7);
        assert_eq!(agent.tool_concurrency(), 3);
    }
    // ---- 22c: the bounded judgement pass ------------------------------------------------
    //
    // One call, one bounded question, one validator. What these prove is the shape of the
    // trade: the pass may add *reasons*, it may not add facts, and when it fails the
    // deterministic handoff is exactly what it would have been.

    fn judgements(events: &[AgentEvent]) -> Vec<JudgementStatus> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ContextTrimmed { judgement, .. } => Some(judgement.clone()),
                _ => None,
            })
            .collect()
    }

    /// The same session `run_growing` builds, with the judgement pass wired to `aux`.
    async fn run_growing_judged(
        p: Arc<Split>,
        dir: &std::path::Path,
        aux: Arc<dyn ChatProvider>,
    ) -> (Agent, Vec<AgentEvent>) {
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        std::fs::write(dir.join("ws/n.txt"), "z".repeat(120)).unwrap();
        let a = agent_with(p, dir, 5)
            .with_context_summary(false)
            .with_judgement(true, std::time::Duration::from_secs(10))
            .with_aux_provider(aux);
        let specs = serde_json::to_string(&a.tools.specs()).unwrap();
        let budget = crate::context::estimate_text_tokens(&specs) + 8 + 5 + 2 * 109 + 20;
        let a = a.with_context_budget(budget);
        for i in 0..3 {
            a.store()
                .append("s", &Message::user(format!("old{i} {}", "y".repeat(400))))
                .unwrap();
            a.store().append("s", &Message::assistant("ok")).unwrap();
        }
        let events = Mutex::new(Vec::new());
        a.run(Some("s"), "go", &DenyAll, &|e| {
            events.lock().unwrap().push(e)
        })
        .await
        .unwrap();
        let events = events.into_inner().unwrap();
        (a, events)
    }

    #[tokio::test]
    async fn the_judgement_pass_lands_grounded_bullets_in_the_handoff_and_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![],
        );
        let aux = Arc::new(Recorder {
            reply: Message::assistant(
                "- the work continued because the earlier turns were already settled",
            ),
            seen: Mutex::default(),
        });
        let (a, events) = run_growing_judged(p.clone(), dir.path(), aux.clone()).await;

        // One call per distinct dropped range: 1 turn, then 2.
        let asked = aux.seen.lock().unwrap();
        assert_eq!(
            asked.len(),
            2,
            "one bounded call per range, not per request"
        );
        let digest_asked = asked[0][1].content.clone().unwrap_or_default();
        assert!(digest_asked.starts_with("DIGEST:"), "{digest_asked}");
        assert!(
            digest_asked.contains("old1"),
            "the pass reads a digest of the dropped turn, not the transcript: {digest_asked}"
        );
        assert!(
            !digest_asked.contains("ok"),
            "an assistant 'ok' carries no decision language, so it is not in the digest"
        );
        assert!(
            digest_asked.chars().count() <= JUDGEMENT_DIGEST_CHARS + 40,
            "the digest is capped at {JUDGEMENT_DIGEST_CHARS} chars: {}",
            digest_asked.chars().count()
        );
        drop(asked);

        let main = p.main_seen.lock().unwrap();
        let first = system_text(&main[0]).to_string();
        drop(main);
        assert!(
            first.contains(crate::compact::JUDGEMENT_HEADING),
            "the grounded answer is a section of the handoff: {first}"
        );
        assert!(
            first.contains("earlier turns were already settled"),
            "{first}"
        );

        let stored = a.store().memory("s").unwrap().unwrap();
        let j = stored
            .handoff
            .and_then(|h| h.judgement)
            .expect("the accepted judgement is stored beside the document");
        assert!(j.text.starts_with("- "), "{}", j.text);
        assert_eq!(
            judgements(&events),
            [
                JudgementStatus::Used { bullets: 1 },
                JudgementStatus::Used { bullets: 1 }
            ]
        );
    }

    #[tokio::test]
    async fn a_judgement_that_names_something_unknown_is_thrown_away_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![],
        );
        let aux = Arc::new(Recorder {
            reply: Message::assistant("- `/etc/kubernetes/admin.conf` was rewritten to settle it"),
            seen: Mutex::default(),
        });
        let (a, events) = run_growing_judged(p.clone(), dir.path(), aux.clone()).await;
        assert_eq!(aux.seen.lock().unwrap().len(), 2, "the call still happens");

        let main = p.main_seen.lock().unwrap();
        let first = system_text(&main[0]).to_string();
        drop(main);
        assert!(
            !first.contains(crate::compact::JUDGEMENT_HEADING),
            "an ungrounded answer never reaches the handoff: {first}"
        );
        assert!(!first.contains("kubernetes"), "{first}");
        assert!(
            first.contains("[compiled "),
            "the deterministic body ships alone: {first}"
        );
        match &judgements(&events)[0] {
            JudgementStatus::Rejected(why) => assert!(why.contains("does not contain"), "{why}"),
            other => panic!("expected a rejection, got {other:?}"),
        }
        assert!(
            a.store()
                .memory("s")
                .unwrap()
                .unwrap()
                .handoff
                .unwrap()
                .judgement
                .is_none(),
            "a rejected answer is not stored as if it had been used"
        );
    }

    #[tokio::test]
    async fn with_the_pass_off_no_aux_request_is_made_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let p = Split::new(
            vec![
                tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
                Message::assistant("done"),
            ],
            vec![],
        );
        let aux = Arc::new(Recorder {
            reply: Message::assistant("- should never be asked"),
            seen: Mutex::default(),
        });
        let a = agent_with(p.clone(), dir.path(), 5)
            .with_aux_provider(aux.clone())
            .with_context_summary(false);
        let specs = serde_json::to_string(&a.tools.specs()).unwrap();
        let budget = crate::context::estimate_text_tokens(&specs) + 8 + 5 + 2 * 109 + 20;
        let a = a.with_context_budget(budget);
        for i in 0..3 {
            a.store()
                .append("s", &Message::user(format!("old{i} {}", "y".repeat(400))))
                .unwrap();
            a.store().append("s", &Message::assistant("ok")).unwrap();
        }
        let events = Mutex::new(Vec::new());
        a.run(Some("s"), "go", &DenyAll, &|e| {
            events.lock().unwrap().push(e)
        })
        .await
        .unwrap();
        assert!(
            aux.seen.lock().unwrap().is_empty(),
            "off means no request, not a request whose answer is ignored"
        );
        let events = events.into_inner().unwrap();
        assert!(
            judgements(&events)
                .iter()
                .all(|j| *j == JudgementStatus::Off),
            "{:?}",
            judgements(&events)
        );
    }
}
