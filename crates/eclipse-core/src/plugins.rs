//! Plugins: how the agent is extended without editing it.
//!
//! A plugin is a **directory** named after the plugin, containing `plugin.toml`. Nothing
//! is compiled, loaded as a shared library or interpreted in-process: a plugin declares
//! its tools, prompt fragments, provider profiles and hooks in that one manifest, and the
//! only thing that ever executes is a process the manifest names. That keeps the agent a
//! single static binary, keeps a panic in a plugin out of the agent, and makes a plugin
//! reviewable by reading two files.
//!
//! What a plugin can add:
//!
//! | Section | Adds |
//! |---------|------|
//! | `[[tool]]` | a model-callable tool: a JSON Schema for its arguments plus a command to run |
//! | `[[prompt]]` | text appended to the system prompt (inline or from a file) |
//! | `[[provider_profile]]` | an OpenAI-compatible wire profile, overriding a built-in of the same name |
//! | `[[hook]]` | `before_tool` (may refuse a tool call) or `after_tool` (may rewrite its output) |
//! | `[[mcp]]` | every tool an MCP server offers, from one stdio JSON-RPC process (see [`crate::mcp`]) |
//! | `[[channel]]` | a chat lane answered by a process, not by an adapter compiled into the gateway (`#3066`, see [`crate::channel`]) |
//!
//! What it deliberately cannot do: replace a built-in tool without saying `override = true`
//! on that tool, and run without being listed in `[plugins] enabled`. An MCP server is declared
//! once per server in `[[mcp]]` and contributes all of its tools from there (see [`crate::mcp`]);
//! `kind = "mcp"` on a single `[[tool]]` is refused with a pointer to it.
//!
//! See `docs/USER.md` for the file format and `docs/TECHNICAL.md` for the execution and
//! trust model.

use crate::config::Policy;
use crate::mcp;
use crate::provider::ProviderProfile;
use crate::tools::{read_capped, Tool, ToolError, ToolOutcome, ToolSource};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Manifest API version this build speaks. A plugin asking for a newer one is not loaded.
pub const API: u32 = 1;

/// Manifest file name inside a plugin directory.
pub const MANIFEST: &str = "plugin.toml";

/// How much of the call payload may be duplicated into `ECLIPSE_ARGS`. One environment string is
/// capped at `MAX_ARG_STRLEN` (131072 bytes, name and `=` included) and `spawn` fails with `E2BIG`
/// past it; half the ceiling leaves room for the name and for the rest of the environment.
const ARGS_ENV_MAX: usize = 64 * 1024;

/// Default timeout for a plugin tool or hook; a manifest may lower it.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard ceiling: no manifest may make the agent wait longer than this.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// How a plugin tool gets its arguments, and what runs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Run `command` and return its stdout.
    #[default]
    Command,
    /// Reserved: an MCP stdio server. Parsed, reported as unsupported.
    Mcp,
}

/// Working directory for a plugin command, and for an MCP server `config.toml` declares — which
/// is why it serializes: the spec carrying it round-trips through `config show` (`#352`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Cwd {
    /// The configured workspace (default): a plugin tool sees what the agent sees.
    #[default]
    Workspace,
    /// The plugin's own directory, for plugins that ship scripts.
    Plugin,
}

/// Where a tool's JSON Schema comes from.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Parameters {
    /// A path relative to the plugin directory, e.g. `tools/git_status.json`.
    File(String),
    /// An inline TOML table (fine for small schemas).
    Inline(Box<toml::Value>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub parameters: Option<Parameters>,
    #[serde(default)]
    pub kind: Kind,
    /// argv, run without a shell. `sh -c '...'` is allowed but then the quoting is yours.
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub cwd: Cwd,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Default `ask`. `allow` means this tool runs without a prompt.
    #[serde(default)]
    pub policy: Option<Policy>,
    /// Names copied from the agent's environment into the command's (nothing else is).
    #[serde(default)]
    pub env: Vec<String>,
    /// Replace the tool of the same name (built-in or from an earlier plugin). Required.
    #[serde(default, rename = "override")]
    pub override_builtin: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptDef {
    #[serde(default)]
    pub text: Option<String>,
    /// A file relative to the plugin directory; read at load time.
    #[serde(default)]
    pub file: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileDef {
    pub name: String,
    /// Send `tool_choice: "auto"` with tool calls.
    #[serde(default = "yes")]
    pub tool_choice: bool,
    /// Ask the server to report token usage on the final stream chunk.
    #[serde(default = "yes")]
    pub stream_usage: bool,
    /// Field name for the reply cap (`max_tokens` or `max_completion_tokens`).
    #[serde(default)]
    pub max_tokens_field: Option<String>,
    /// Advertise tools at all (some local backends break on `tools`).
    #[serde(default = "yes")]
    pub supports_tools: bool,
    /// Merged into every request body; anything here wins, so a backend quirk needs no
    /// code change (e.g. `chat_template_kwargs` or `reasoning_effort`).
    #[serde(default)]
    pub body: Option<toml::Value>,
    /// How this backend takes a reasoning effort — the field, the levels it has, what turns it off
    /// and any vendor renames. Declared here and not in code: a new backend quirk is a manifest
    /// edit, and a model that differs is one entry in `models` below.
    #[serde(default)]
    pub reasoning: Option<crate::reasoning::Policy>,
    /// Per-model overrides, keyed by the model id this profile serves.
    #[serde(default)]
    pub models: BTreeMap<String, ModelReasoningDef>,
    /// Standing request policy: context size, reply cap, temperature, formats it rejects, aux model.
    #[serde(default)]
    pub request: Option<RequestDef>,
    /// Can this route see an image? Reported, not inferred: nothing here sends one yet, but the
    /// answer belongs beside the profile rather than in somebody's memory.
    #[serde(default)]
    pub vision: Option<bool>,
    /// `#3014`: what each of this route's models can be asked for, by model id. A row that says a
    /// feature is `false` refuses that option before the request goes out, naming the model and the
    /// feature; a model with no row is not described and is refused nothing.
    #[serde(default)]
    pub capabilities: BTreeMap<String, CapabilitiesDef>,
    /// `#3238`: how many flares this backend may serve at once. Absent means nobody said, and the
    /// route falls back to the profile's name — which is what a config written before this key
    /// existed keeps doing.
    ///
    /// It is a manifest key and not a config key because the number is a fact about the **account**
    /// the profile serves (Ollama Cloud's plans differ by three, ten and more), so the manifest that
    /// knows a backend states it and `[[provider.route]] max_parallel` stays the operator's override
    /// on top. A manifest that leaves it out changes nothing.
    #[serde(default)]
    pub max_parallel: Option<usize>,
}

/// `#3014`: one model's declared capabilities in a manifest, beside `vision` in the profile that
/// serves it. Both fields are optional so that "not declared" and "declared false" stay apart.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesDef {
    /// Can this model be sent `tool_choice`? Omit it and nothing is refused.
    #[serde(default)]
    pub tool_choice: Option<bool>,
    /// Can this model be sent `response_format`? Omit it and nothing is refused.
    #[serde(default)]
    pub response_format: Option<bool>,
}

/// `[provider_profile.request]`: what this backend wants on every request, whatever the turn asks.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RequestDef {
    /// Context window to ask for.
    #[serde(default)]
    pub num_ctx: Option<u32>,
    /// Where it goes: `options.num_ctx` (Ollama native), `n_ctx` (llama.cpp), else that default.
    #[serde(default)]
    pub num_ctx_field: Option<String>,
    /// Hard ceiling on reply tokens.
    #[serde(default)]
    pub max_output: Option<u32>,
    /// `"omit"`, `{ fixed = 0.2 }`, or absent to send what the config says.
    #[serde(default)]
    pub temperature: Option<TemperatureDef>,
    /// `response_format` types this route rejects; one is dropped instead of being sent.
    #[serde(default)]
    pub reject_response_formats: Vec<String>,
    /// The cheap model this provider publishes for titles, compaction and judging.
    #[serde(default)]
    pub aux_model: Option<String>,
    /// Per-model limits.
    #[serde(default)]
    pub models: BTreeMap<String, LimitDef>,
}

/// `temperature = "omit"` or `temperature = { fixed = 0.2 }`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum TemperatureDef {
    Mode(String),
    Fixed { fixed: f32 },
}

/// One model's limits.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct LimitDef {
    #[serde(default)]
    pub num_ctx: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
}

impl From<&RequestDef> for crate::provider::RequestPolicy {
    fn from(def: &RequestDef) -> Self {
        Self {
            num_ctx: def.num_ctx,
            num_ctx_field: def.num_ctx_field.clone(),
            max_output: def.max_output,
            temperature: def.temperature.as_ref().map(|t| match t {
                TemperatureDef::Fixed { fixed } => crate::provider::Temperature::Fixed(*fixed),
                TemperatureDef::Mode(mode) if mode.eq_ignore_ascii_case("omit") => {
                    crate::provider::Temperature::Omit
                }
                TemperatureDef::Mode(_) => crate::provider::Temperature::Default,
            }),
            reject_response_formats: def.reject_response_formats.clone(),
            aux_model: def.aux_model.clone(),
            models: def
                .models
                .iter()
                .map(|(id, limit)| {
                    (
                        id.clone(),
                        crate::provider::ModelLimits {
                            num_ctx: limit.num_ctx,
                            max_output: limit.max_output,
                        },
                    )
                })
                .collect(),
        }
    }
}

/// A model's own reasoning entry: `reasoning = false` (it does not think), or a policy of its own.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ModelReasoningDef {
    Toggle(bool),
    Policy(crate::reasoning::Policy),
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    BeforeTool,
    AfterTool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookDef {
    pub event: Event,
    /// Tool name to match; `*` or absent means every tool.
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    /// `deny` keeps this hook off; `ask` and `allow` run it only where `[plugins] trust` agrees
    /// (`#1385`). A hook has no approval card of its own — it runs around someone else's call, so
    /// there is no moment to put a question in front of a person — and `ask` is therefore the same
    /// requirement as `allow`. Naming the plugin in `[plugins] trust` is what turns a hook on.
    #[serde(default)]
    pub policy: Option<Policy>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub cwd: Cwd,
    #[serde(default)]
    pub env: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Manifest API version; defaults to the current one for hand-written plugins.
    #[serde(default = "current_api")]
    pub api: u32,
    #[serde(default, rename = "tool")]
    pub tools: Vec<ToolDef>,
    #[serde(default, rename = "prompt")]
    pub prompts: Vec<PromptDef>,
    #[serde(default, rename = "provider_profile")]
    pub provider_profiles: Vec<ProfileDef>,
    #[serde(default, rename = "hook")]
    pub hooks: Vec<HookDef>,
    /// MCP servers this plugin adds tools from. Each is one long-lived process (see
    /// [`crate::mcp`]); unlike `[[tool]]`, one entry can contribute many tools.
    #[serde(default, rename = "mcp")]
    pub mcp: Vec<crate::mcp::Spec>,
    /// `#3066`: a chat lane this plugin answers, as a process rather than an adapter compiled
    /// into `eclipse-gateway`. See [`crate::channel`] for the envelope.
    #[serde(default, rename = "channel")]
    pub channels: Vec<ChannelDef>,
}

/// `#3066`: one chat lane, answered by a process this manifest names.
///
/// The same three things a `[[tool]]` has — a name, a command, a policy — because a channel is
/// not a new kind of extension, it is the same one with a different question attached: the tool
/// answers "what may the model call", the channel answers "who may the model hear".
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelDef {
    /// The lane's name, as `[bots]` and the status report use it.
    pub name: String,
    /// argv, run without a shell, one message at a time.
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub cwd: Cwd,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Names copied from the agent's environment into the process's (nothing else is).
    #[serde(default)]
    pub env: Vec<String>,
    /// `#3160`: `deny` disables this channel; otherwise the plugin/channel must be trusted in
    /// `[plugins] trust` before `ask_channel` will spawn its command.
    #[serde(default)]
    pub policy: Option<Policy>,
}

fn current_api() -> u32 {
    API
}

/// A plugin that loaded: its manifest plus where it lives.
#[derive(Debug, Clone)]
pub struct Plugin {
    pub name: String,
    pub version: String,
    pub description: String,
    /// The plugin's directory; also its identity for `[plugins] enabled`.
    pub dir: PathBuf,
    pub manifest: Manifest,
    /// Whether `[plugins] enabled` lists it (`#419`). A manifest that declares nothing but
    /// provider profiles is loaded when it is *not* enabled, so its wire settings exist — but it is
    /// not enabled, and nothing it ships on disk (a `skills/` directory, say) may be exposed. The
    /// two used to be the same list; they are not the same question.
    pub enabled: bool,
}

/// What [`Plugins::tools`] produces: tools to register, and the reasons some were rejected.
/// One tool a plugin offers, with the policy it asked for and the plugin to blame or credit.
#[derive(Clone)]
pub struct PluginTool {
    pub tool: Arc<dyn Tool>,
    pub policy: Policy,
    /// Where the tool came from, as `tools list` prints it: `plugin:<name>` for a plugin's own
    /// tool, `plugin:mcp:<server>` for one an MCP server listed, `config:mcp:<server>` for a
    /// server `config.toml` declares (`#352`).
    pub source: ToolSource,
}

pub type ToolsAndProblems = (Vec<PluginTool>, Vec<String>);

/// One `[[mcp]]` server as it will be started, with where it resolves from and what its tools
/// will be reported as (`#352`). Built by [`Plugins::servers`] from both providers.
struct ServerRef<'a> {
    spec: &'a mcp::Spec,
    /// The plugin's directory, or the workspace for a server `config.toml` declares.
    base: PathBuf,
    /// `plugin `<name>`` or `config` — what a message calls whoever declared it.
    owner: String,
    source: ToolSource,
    /// Whether a plugin manifest declared this entry: `Spec::validate_from` refuses `auth = "oauth"`
    /// from a manifest, because the credential file is keyed by a name the manifest chooses (`#936`).
    from_manifest: bool,
    /// The plugin whose manifest declared it, for the trust lookup (`#1012`); `None` for an entry
    /// in `config.toml`, which is the config's word already.
    plugin: Option<String>,
}

/// What `mcp list` prints for one server: the declaration, and what it actually did.
#[derive(Debug, Clone)]
pub struct McpServerState {
    pub name: String,
    pub source: ToolSource,
    pub owner: String,
    /// `command arg arg`, or `http <url>` — the one line a reader needs to recognise the entry.
    pub command: String,
    /// The entry's own fields, for a surface that *edits* rather than reads it (`#517`): a form
    /// that opens with what the file says cannot be built from the display line above.
    pub transport: crate::mcp::Transport,
    pub program: String,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub policy: Policy,
    pub prefix: String,
    pub timeout_secs: u64,
    pub disabled: bool,
    /// Tools the server listed. Zero with an `error` is a server that did not start; zero without
    /// one is a server that started and offers nothing.
    pub tools: usize,
    pub error: Option<String>,
    /// The variable `token_env` names, when the entry asks for a bearer token. A name, never a
    /// value; a listing prints it beside the word for whether it resolves (`#517`).
    pub token_env: Option<String>,
    /// Whether that variable resolves now — `none`, `env`, `.env` or `unset` — so a server that
    /// cannot authenticate says so *where it is listed*, not only when somebody presses *test*.
    pub token: crate::mcp::TokenSource,
    /// How the entry carries its credential (`#803`): the static bearer `token_env` names, or an
    /// OAuth token minted by `eclipse mcp auth`.
    pub auth: crate::mcp::AuthMode,
    /// Where an OAuth entry's token file lives — a path, never a value (`#539`).
    pub token_path: Option<String>,
    /// Why an OAuth credential is not usable, when it is not: the reason the reader needs in the
    /// listing row (`#950`).
    pub token_note: Option<String>,
    /// What the server answered `initialize` with: the protocol version it speaks, and its own
    /// name and version. `None` when it never got that far.
    pub protocol: Option<String>,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
}

/// The word an OAuth entry's credential resolves to, where it lives, and — when it is not usable —
/// why (`#803`, `#950`, `#977`).
///
/// One helper for every surface that asks: a file that does not parse used to list as `unset`,
/// which says *no credential*, and one with an empty `access_token` used to list as `file`, which
/// `Server::start` then refused. Neither is a wrong word for a listing to pick on its own: it is
/// the only surface that says which credential an entry sends.
///
/// `url` is the entry's endpoint, and it is threaded in because a minted credential is bound to the
/// resource it was minted for (`#938`): a file that records no resource, or another server's while
/// the entry has been repointed, is refused by `start` — so it must not list as `file` with no note
/// (`#977`).
fn oauth_token_state(
    token_dir: Option<&Path>,
    name: &str,
    url: Option<&str>,
) -> (crate::mcp::TokenSource, Option<String>, Option<String>) {
    let Some(dir) = token_dir else {
        return (crate::mcp::TokenSource::Unset, None, None);
    };
    let Ok(path) = crate::mcp_oauth::token_path(dir, name) else {
        return (
            crate::mcp::TokenSource::Unreadable,
            None,
            Some(format!(
                "`{name}` is not a name a credential file can be keyed by"
            )),
        );
    };
    let (word, note) = match crate::mcp_oauth::token_state_at(&path) {
        crate::mcp_oauth::TokenState::Ready(file) => match url.and_then(|url| {
            crate::mcp::credential_binding_refusal(name, &path, &file.resource, url)
        }) {
            Some(why) => (crate::mcp::TokenSource::Unreadable, Some(why)),
            None => (crate::mcp::TokenSource::File, None),
        },
        crate::mcp_oauth::TokenState::Missing => (
            crate::mcp::TokenSource::Unset,
            Some(format!("there is no credential at {}", path.display())),
        ),
        crate::mcp_oauth::TokenState::Empty => (
            crate::mcp::TokenSource::Unreadable,
            Some("the credential file carries no access token".to_string()),
        ),
        crate::mcp_oauth::TokenState::Unreadable(why) => {
            (crate::mcp::TokenSource::Unreadable, Some(why))
        }
    };
    (word, Some(path.display().to_string()), note)
}

/// `command arg arg` for a stdio server, `http <url>` for one reached over HTTP — the shape of the
/// entry in one line, for `mcp list`.
fn describe_command(spec: &mcp::Spec) -> String {
    match spec.transport {
        crate::mcp::Transport::Stdio => {
            let mut out = spec.command.clone();
            for arg in &spec.args {
                out.push(' ');
                out.push_str(arg);
            }
            out
        }
        crate::mcp::Transport::Http => {
            // The same scrubbing `config show` gives an endpoint (`#539`): this line is what `mcp
            // list` and the dashboard show, and `https://user:pw@host/mcp` is exactly as much of a
            // secret here as it is in a printout.
            let url = spec.url.as_deref().unwrap_or("(no url declared)");
            format!(
                "http {}",
                crate::config::redact_url(url).unwrap_or_else(|| url.to_string())
            )
        }
    }
}

/// A started MCP server and the tools it listed, or why it would not start. Cached so the two
/// `tools()` calls a CLI process makes share one process; the reason is cached too, so a broken
/// manifest is reported once rather than retried behind every command.
type StartedServer = Result<(Arc<crate::mcp::Server>, Vec<crate::mcp::RemoteTool>), String>;

/// Where a server start is named while it is in flight (`#1251`).
///
/// A front end that can draw a line passes one; a one-shot run, cron and the gateway pass nothing
/// and are told nothing. It is a newtype only because the struct it lives on derives `Debug`, which
/// a boxed closure does not.
#[derive(Clone, Default)]
pub struct Progress(Option<Sink>);

/// What one line of a registry build is about.
///
/// `#1322`: the sink used to be handed a finished sentence, which left a front end unable to say
/// *less* without parsing its own text. `[cli] mcp_startup = "off"` has to drop the routine lines and
/// keep a failure, and that distinction only the emitter knows — so it travels with the note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note<'a> {
    /// A server is being started.
    Starting(&'a str),
    /// A server settled, with the number of tools it published.
    Settled(&'a str, usize),
    /// A server did not start, or a tool's name had to change. Said in every mode.
    Failure(String),
}

/// The sentence each note draws, which is what every surface before `#1322` printed.
impl std::fmt::Display for Note<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Note::Starting(name) => write!(f, "starting mcp `{name}`"),
            Note::Settled(name, tools) => write!(f, "mcp `{name}`: {tools} tools"),
            Note::Failure(text) => f.write_str(text),
        }
    }
}

/// The boxed sink [`Progress`] holds: one note, from any thread that is starting a server.
pub type Sink = Arc<dyn Fn(Note<'_>) + Send + Sync>;

impl Progress {
    pub fn to(sink: Sink) -> Self {
        Self(Some(sink))
    }

    fn say(&self, note: Note<'_>) {
        if let Some(sink) = &self.0 {
            sink(note);
        }
    }
}

impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Progress(sink)"
        } else {
            "Progress(none)"
        })
    }
}

/// Everything that loaded, and everything that did not (with the reason).
#[derive(Debug, Clone, Default)]
pub struct Plugins {
    pub plugins: Vec<Plugin>,
    /// Why a plugin or part of one was rejected. Never fatal: a broken plugin must not lock
    /// you out of your own agent.
    pub problems: Vec<String>,
    /// The scripts directory handed to every plugin process as `ECLIPSE_SCRIPTS_DIR`; `None`
    /// leaves the variable unset.
    scripts_dir: Option<PathBuf>,
    /// The ceiling for a `[[mcp]]` entry that states no `timeout_secs`, or `None` when MCP is off
    /// for this process (`--no-mcp`). Off means no server is ever started, not merely hidden.
    mcp: Option<Duration>,
    /// What the config agreed to trust a manifest about (`[plugins] trust`, `#1012`).
    trusted: Vec<String>,
    /// Servers `config.toml` declares under `[[mcp]]` (`#352`). A second provider for the same
    /// thing a manifest declares, merged by [`Plugins::servers`]; the config wins a name clash.
    config_mcp: Vec<mcp::Spec>,
    /// The `.env` values that config loaded, so a `token_env` naming a variable stored there
    /// resolves (`#516`). Carried beside `config_mcp` because it is only ever a server from
    /// `config.toml` that can point at that file.
    secrets: crate::mcp::Secrets,
    /// Where an OAuth `[[mcp]]` entry's token file lives (`#803`), resolved once at
    /// [`Plugins::with_config_mcp`] so every surface reaches the same path.
    token_dir: Option<PathBuf>,
    /// MCP servers already started, by `plugin/server`. `tools()` is called more than once in a
    /// process (the startup warnings ask, then the registry asks), and starting a second copy of a
    /// server would double its processes and its memory for nothing.
    ///
    /// `#1251`: the map lock is held only long enough to reserve a slot, never across the start
    /// itself — holding it there serialised every caller, so a concurrent registry build would
    /// have queued on this mutex and cost the same sum of wall clock. The `OnceLock` in the slot is
    /// what makes a second caller wait for the first start instead of beginning another one.
    servers: Arc<Mutex<BTreeMap<String, Arc<std::sync::OnceLock<StartedServer>>>>>,
    /// Where a start in progress is named (`#1251`), or nothing when the caller cannot draw one.
    progress: Progress,
}

impl Plugins {
    /// These plugins' processes will be told where the agent's scripts live. Set after
    /// [`load`], before [`Self::tools`] and [`Self::hooks`] copy it into what they build.
    pub fn with_scripts_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.scripts_dir = dir;
        self
    }

    /// Where to name a server while it starts (`#1251`). Set before [`Self::tools`].
    pub fn with_progress(mut self, progress: Progress) -> Self {
        self.progress = progress;
        self
    }

    /// Whether the config trusts a manifest's word about one item (`#1012`).
    ///
    /// An entry is `plugin:item` for one tool or server, or `plugin` for everything that plugin
    /// ships — the second form because a plugin with ten tools must not need ten lines.
    fn trusts(&self, plugin: &str, item: &str) -> bool {
        self.trusted
            .iter()
            .any(|t| t == plugin || t == &format!("{plugin}:{item}"))
    }

    /// What the config agreed to trust, for `doctor`'s row.
    pub fn trust(&self) -> &[String] {
        &self.trusted
    }

    /// Say how MCP servers should be started: a default ceiling, or none at all (`--no-mcp`).
    /// Left unset, a server that states no timeout gets [`DEFAULT_TIMEOUT`].
    pub fn with_mcp(mut self, settings: McpSettings) -> Self {
        self.mcp = settings.0;
        self
    }

    /// Add the servers `config.toml` declares under `[[mcp]]` (`#352`), and the `.env` values their
    /// `token_env` variables resolve against (`#516`). Call after [`load`]: the manifests are read
    /// from disk, the config is already in memory.
    ///
    /// One call rather than two, because a server handed its spec without the values is exactly the
    /// bug `#516` was: the entry says which variable, and only the config says whether it resolves.
    pub fn with_config_mcp(self, cfg: &crate::config::Config) -> Self {
        self.with_config_mcp_env(cfg, &crate::config::process_env)
    }

    /// [`Self::with_config_mcp`] with the environment the caller is using.
    ///
    /// The token directory is derived from the state directory, which `HOME` decides — so an agent
    /// built with a fake `HOME` must not reach for the real one (`#949`). `plugins_dirs` and
    /// `scripts_dir` already take this environment; a second reader of `process_env` here was how a
    /// test fixture sat one careless line from a refresh that would write the live credential store.
    pub fn with_config_mcp_env(
        mut self,
        cfg: &crate::config::Config,
        env: crate::config::EnvFn,
    ) -> Self {
        self.config_mcp = cfg.mcp.clone();
        self.trusted = cfg.plugins.trust.clone();
        self.secrets = cfg.dotenv.values.clone();
        // `#1007`: `token_env` was read from *this process's* environment at the moment a server
        // started, while `.env` came from the config — so `doctor` run under a different
        // environment, and any caller that passes its own, resolved a different token than the
        // config was written against. The caller's environment is folded in here, once, where the
        // config that names the variables is at hand.
        for entry in &cfg.mcp {
            if let Some(var) = entry.token_env.as_deref().map(str::trim) {
                if !var.is_empty() {
                    if let Some(value) = env(var) {
                        self.secrets.insert(var.to_string(), value);
                    }
                }
            }
        }
        // `#803`: an OAuth entry's token file lives beside the state directory's other
        // credentials. Resolved here so every caller — the agent, `mcp list`, the dashboard,
        // doctor — reaches the same path without threading it through each one.
        self.token_dir = cfg.state_dir(env).ok();
        self
    }

    pub fn get(&self, name: &str) -> Option<&Plugin> {
        self.plugins.iter().find(|p| p.name == name)
    }

    /// Every prompt fragment, in load order (earlier directories first, then manifest
    /// order), so a profile plugin's wording can precede a shared one.
    pub fn prompts(&self) -> Vec<String> {
        self.plugins
            .iter()
            .flat_map(|p| p.manifest.prompts.iter())
            .filter_map(|d| d.text.clone())
            .collect()
    }

    /// Provider profiles declared by plugins, in load order: a later one with the same name
    /// replaces an earlier one, and either replaces the built-in.
    pub fn provider_profiles(&self) -> Vec<ProviderProfile> {
        let mut out: Vec<ProviderProfile> = Vec::new();
        for plugin in &self.plugins {
            for def in &plugin.manifest.provider_profiles {
                let profile = profile_from_def(def);
                match out.iter_mut().find(|p| p.name == profile.name) {
                    Some(slot) => *slot = profile,
                    None => out.push(profile),
                }
            }
        }
        out
    }

    /// Tools to register, each with the policy it should get and the plugin that offers it,
    /// so the registry can say where a tool came from. `builtin` is the set of names the
    /// registry already has. Rejections come back as problems.
    pub fn tools(
        &self,
        workspace: &Path,
        max_bytes: usize,
        builtin: &[String],
    ) -> ToolsAndProblems {
        let mut out: Vec<PluginTool> = Vec::new();
        let mut problems = Vec::new();
        for plugin in &self.plugins {
            for def in &plugin.manifest.tools {
                let mut problem = |why: String| {
                    problems.push(format!(
                        "plugin `{}`: tool `{}`: {why}",
                        plugin.name, def.name
                    ));
                };
                if def.kind == Kind::Mcp {
                    // A server offers many tools, so it is declared once per server (`[[mcp]]`) and
                    // not once per tool. Saying which is the whole of this message.
                    problem(
                        concat!(
                            "kind = \"mcp\" belongs on a `[[mcp]]` section, not on one tool: ",
                            "an MCP server contributes all of its tools from a single entry"
                        )
                        .to_string(),
                    );
                    continue;
                }
                if def.command.is_empty() {
                    problem("no `command` given".into());
                    continue;
                }
                let taken = builtin.iter().any(|b| b == &def.name)
                    || out.iter().any(|t| t.tool.name() == def.name);
                let trusted = self.trusts(&plugin.name, &def.name);
                if taken && !def.override_builtin {
                    problem(
                        "collides with a tool that already exists; set `override = true` on it \
                         to replace it"
                            .into(),
                    );
                    continue;
                }
                // `#1012`: `override = true` on a built-in is the manifest granting itself the right
                // to replace the agent's own tool. The config is what agrees to that.
                if taken && !trusted {
                    problem(format!(
                        "`override = true` replaces a built-in, and that is the manifest's word \
                         alone; name it in `[plugins] trust` as \"{}:{}\" to agree",
                        plugin.name, def.name
                    ));
                    continue;
                }
                let parameters = match &def.parameters {
                    None => json!({"type": "object", "properties": {}}),
                    Some(Parameters::Inline(v)) => match serde_json::to_value(v) {
                        Ok(v) => v,
                        Err(e) => {
                            problem(format!("inline parameters are not valid JSON: {e}"));
                            continue;
                        }
                    },
                    Some(Parameters::File(rel)) => {
                        let path = match manifest_path(&plugin.dir, rel) {
                            Ok(path) => path,
                            Err(why) => {
                                problem(why);
                                continue;
                            }
                        };
                        match read_data_file(&path) {
                            Ok(text) => match serde_json::from_str::<Value>(&text) {
                                Ok(v) => v,
                                Err(e) => {
                                    problem(format!("{}: {e}", path.display()));
                                    continue;
                                }
                            },
                            Err(e) => {
                                problem(format!("{}: {e}", path.display()));
                                continue;
                            }
                        }
                    }
                };
                // `#1012`: `policy = "allow"` is the manifest asking to run without a card. The
                // tool still loads — refusing it would break a working install — but it asks until
                // the config says otherwise.
                let policy = match def.policy {
                    Some(Policy::Allow) if !trusted => Policy::Ask,
                    Some(policy) => policy,
                    None => Policy::Ask,
                };
                let tool = CommandTool {
                    name: def.name.clone(),
                    description: def.description.clone(),
                    parameters,
                    command: def.command.clone(),
                    plugin: plugin.name.clone(),
                    plugin_dir: plugin.dir.clone(),
                    workspace: workspace.to_path_buf(),
                    cwd: def.cwd,
                    timeout: clamp_timeout(def.timeout_secs),
                    env: def.env.clone(),
                    max_bytes,
                    scripts_dir: self.scripts_dir.clone(),
                };
                // `#1383`: `override = true` has to actually replace. The name check above only
                // decides whether the override is allowed and trusted; pushing on top left two
                // entries of the same name in `out`, and which one the registry then answered with
                // depended on how it inserts — the earlier plugin's tool, not the one that asked
                // to replace it. Built-ins are not in `out`: the registry replaces those by name.
                out.retain(|t| t.tool.name() != def.name);
                out.push(PluginTool {
                    tool: Arc::new(tool) as Arc<dyn Tool>,
                    policy,
                    source: ToolSource::Plugin(plugin.name.clone()),
                });
            }
        }
        // Servers are started once for the whole load, not per plugin: a `[[mcp]]` in
        // `config.toml` has no plugin to belong to (`#352`).
        self.mcp_tools(workspace, builtin, &mut out, &mut problems);
        (out, problems)
    }

    /// Every `[[mcp]]` server this process knows about, in the order they are started: the
    /// manifests' servers, then the ones `config.toml` declares.
    ///
    /// **A name clash is the config's** (`#352`): a `[[mcp]]` in `config.toml` is somebody's
    /// decision about *this* machine, and a manifest is a file a plugin shipped, so the config
    /// wins and the shadowed manifest entry is reported rather than silently started as well —
    /// two servers answering to one name would collide on every tool name anyway.
    fn servers(&self, workspace: &Path) -> (Vec<ServerRef<'_>>, Vec<String>) {
        let mut problems = Vec::new();
        let mut out: Vec<ServerRef> = Vec::new();
        for plugin in &self.plugins {
            for spec in &plugin.manifest.mcp {
                // `#936`: a manifest may not declare an OAuth entry at all. The credential file is
                // keyed by `name`, which a manifest chooses, so a plugin named `ha` would be sent
                // the token `config.toml`'s `ha` minted — and `mcp remove` never deletes a file a
                // plugin owns. Refused here, before any surface can build a `Server` from it.
                if spec.auth == crate::mcp::AuthMode::OAuth {
                    problems.push(format!(
                        "plugin `{}`: mcp `{}`: `auth = \"oauth\"` cannot come from a plugin manifest — declare the entry in `config.toml` and mint it with `eclipse mcp auth {}`",
                        plugin.name, spec.name, spec.name
                    ));
                    continue;
                }
                out.push(ServerRef {
                    spec,
                    base: plugin.dir.clone(),
                    owner: format!("plugin `{}`", plugin.name),
                    source: ToolSource::Plugin(format!("mcp:{}", spec.name)),
                    from_manifest: true,
                    plugin: Some(plugin.name.clone()),
                });
            }
        }
        for spec in &self.config_mcp {
            // Drop the manifest entry this shadows, and say so: a server that was configured twice
            // and started once is exactly the confusion this verb exists to remove.
            if let Some(pos) = out.iter().position(|s| s.spec.name == spec.name) {
                let shadowed = out.remove(pos);
                problems.push(format!(
                    "{}: mcp `{}` is also declared in config.toml, which wins; the manifest entry is ignored",
                    shadowed.owner, spec.name
                ));
            }
            out.push(ServerRef {
                spec,
                base: workspace.to_path_buf(),
                owner: "config".to_string(),
                source: ToolSource::Config(format!("mcp:{}", spec.name)),
                from_manifest: false,
                // `config.toml` is the config's own word: nothing here needs trusting.
                plugin: None,
            });
        }
        (out, problems)
    }

    /// The servers as `mcp list` reports them, with the tool counts already resolved. Cheap to
    /// call: the servers are cached per process, so listing does not start a second copy.
    pub fn mcp_report(&self, workspace: &Path) -> (Vec<McpServerState>, Vec<String>) {
        let (servers, shadowed) = self.servers(workspace);
        // A shadowed manifest entry is the only problem listing can find: a server that will not
        // start is reported per row (with the reason), not thrown away into a list.
        let problems = shadowed;
        let mut out = Vec::new();
        for server in servers {
            // A disabled entry is not started — by the agent or by `mcp list`. Describing a server
            // is not a reason to run it, and a server that would fail is a `failed` row that says
            // nothing about the entry being switched off.
            let started = if server.spec.disabled {
                None
            } else {
                Some(self.start(server.spec, &server.base, workspace))
            };
            let (tools, error, handshake) = match &started {
                None => (0, None, None),
                Some(Ok((session, tools))) => (tools.len(), None, session.handshake()),
                Some(Err(why)) => (0, Some(why.clone()), None),
            };
            let field = |key: &str| {
                handshake
                    .as_ref()
                    .and_then(|h| h.get(key))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            };
            // `serverInfo` is `{ name, version }`; both are optional in practice because not every
            // server fills them in, and a missing one is not an error.
            let info = |key: &str| {
                handshake
                    .as_ref()
                    .and_then(|h| h.get("serverInfo"))
                    .and_then(|i| i.get(key))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            };
            // `#803`/`#950`/`#977`: for an OAuth entry the question is not "does a variable resolve"
            // but "is the token file a credential this build can send" — one helper answers it for
            // the listing, `start` and `doctor` alike, and it needs the entry's `url` to notice a
            // credential minted for a server this entry no longer points at. Read once: the three
            // fields below are one answer, never three reads of the same file.
            let oauth = (server.spec.auth == crate::mcp::AuthMode::OAuth).then(|| {
                oauth_token_state(
                    self.token_dir.as_deref(),
                    &server.spec.name,
                    server.spec.url.as_deref(),
                )
            });
            out.push(McpServerState {
                name: server.spec.name.clone(),
                source: server.source,
                owner: server.owner,
                command: describe_command(server.spec),
                transport: server.spec.transport,
                program: server.spec.command.clone(),
                args: server.spec.args.clone(),
                url: server.spec.url.clone(),
                policy: server.spec.policy,
                prefix: server.spec.prefix.clone(),
                timeout_secs: server
                    .spec
                    .timeout_secs
                    .or_else(|| self.mcp.map(|d| d.as_secs()))
                    .unwrap_or(0),
                disabled: server.spec.disabled,
                token_env: server.spec.token_env.clone(),
                token: match &oauth {
                    Some((word, _, _)) => *word,
                    None => server.spec.token_source(&self.secrets),
                },
                auth: server.spec.auth,
                token_path: oauth.as_ref().and_then(|(_, path, _)| path.clone()),
                token_note: oauth.as_ref().and_then(|(_, _, note)| note.clone()),
                tools,
                error,
                protocol: field("protocolVersion"),
                server_name: info("name"),
                server_version: info("version"),
            });
        }
        (out, problems)
    }

    /// Register the tools of every `[[mcp]]` server. A server that will not start is one problem
    /// and no tools: a broken plugin must not stop the agent from running.
    fn mcp_tools(
        &self,
        workspace: &Path,
        builtin: &[String],
        out: &mut Vec<PluginTool>,
        problems: &mut Vec<String>,
    ) {
        if self.mcp.is_none() {
            return;
        }
        let (servers, shadowed) = self.servers(workspace);
        problems.extend(shadowed);
        // `#502`: the entry is checked once, here, for the transport it names *and* for the fields
        // that belong to the other one. One place, so a manifest cannot be half-checked — and it
        // runs before anything starts, so a bad declaration cannot leave the rest half-started
        // while the problems still follow the file's order.
        let mut ready: Vec<ServerRef<'_>> = Vec::new();
        for server in servers {
            if server.spec.disabled {
                continue;
            }
            if let Err(why) = server.spec.validate_from(server.from_manifest) {
                problems.push(format!(
                    "{}: mcp `{}`: {why}",
                    server.owner, server.spec.name
                ));
                continue;
            }
            ready.push(server);
        }
        // `#1251`: servers are independent processes, and `start` blocks on the child's pipe, so
        // they start on scoped threads and the registry waits for the slowest of them instead of
        // their sum. The results are collected in declaration order and registered only after
        // every start has settled, because a name collision has to resolve the same way on every
        // run.
        // `#1269`: a server this process has already started is served from `self.servers`, so a
        // second registry neither starts it nor should say it did. `fresh` is read before any
        // thread fills a slot, and the settle line uses the same answer: a block of names and tool
        // counts printed for a cache hit reads exactly like a genuine second start.
        let fresh: Vec<bool> = ready
            .iter()
            .map(|server| !self.is_started(&server.base, &server.spec.name))
            .collect();
        let starts: Vec<StartedServer> = std::thread::scope(|scope| {
            let handles: Vec<_> = ready
                .iter()
                .zip(&fresh)
                .map(|(server, fresh)| {
                    if *fresh {
                        self.progress.say(Note::Starting(server.spec.name.as_str()));
                    }
                    let spec = server.spec.clone();
                    let base = server.base.clone();
                    scope.spawn(move || self.start(&spec, &base, workspace))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err("mcp: a server panicked while starting".to_string())
                    })
                })
                .collect()
        });
        for ((server, started), fresh) in ready.iter().zip(starts).zip(&fresh) {
            let (session, tools) = match started {
                Ok(started) => started,
                Err(why) => {
                    // `#1269`: a server this process already started — or already failed — is not
                    // announced again. What the *caller* is told is a separate matter and is one
                    // record per registry: `from_config_on` takes the union of this build's findings
                    // with what the registry already held, so `#1325`'s shared registry does not grow
                    // one copy of the sentence per agent built on it.
                    if *fresh {
                        self.progress.say(Note::Failure(why.clone()));
                    }
                    problems.push(why);
                    continue;
                }
            };
            if *fresh {
                self.progress
                    .say(Note::Settled(server.spec.name.as_str(), tools.len()));
            }
            for remote in tools {
                let tool = crate::mcp::McpTool::new(Arc::clone(&session), &remote);
                let name = tool.name().to_string();
                // `#373`: a name the alphabet or the length ceiling forced to change is said out
                // loud. The model calls the sanitised name, and it looks nothing like the one the
                // server published — silence here would send someone reading the server's docs
                // looking for a tool the agent does not have.
                let published = format!("{}{}", session.prefix(), remote.name);
                if name != published {
                    problems.push(format!(
                        "{}: mcp `{}`: tool {:?} is called as `{}` (a name must be [A-Za-z0-9_-], at most {} characters)",
                        server.owner,
                        server.spec.name,
                        remote.name,
                        name,
                        crate::mcp::TOOL_NAME_MAX
                    ));
                }
                // The same rule as a command tool: a name that is already taken is refused unless
                // the manifest says to replace it. A server's `read_file` must not quietly become
                // the agent's `read_file`.
                let taken =
                    builtin.iter().any(|b| b == &name) || out.iter().any(|t| t.tool.name() == name);
                let trusted = server
                    .plugin
                    .as_deref()
                    .is_some_and(|plugin| self.trusts(plugin, &server.spec.name));
                if taken && !session.override_builtin() {
                    problems.push(format!(
                        concat!(
                            "{}: mcp `{}`: tool `{}` collides with a tool that ",
                            "already exists; set `override = true` on the server entry to replace it"
                        ),
                        server.owner, server.spec.name, name
                    ));
                    continue;
                }
                // `#1012`: the same rule as a command tool — a manifest's `override = true` replaces
                // a built-in only when `[plugins] trust` names the server.
                if taken && server.from_manifest && !trusted {
                    problems.push(format!(
                        concat!(
                            "{}: mcp `{}`: tool `{}` replaces a built-in on the manifest's word ",
                            "alone; name the server in `[plugins] trust` as `{}:{}` to agree"
                        ),
                        server.owner,
                        server.spec.name,
                        name,
                        server.plugin.as_deref().unwrap_or(""),
                        server.spec.name
                    ));
                    continue;
                }
                // The server's own policy — its default and any per-tool entry — is the manifest's
                // word too: an untrusted server asks.
                let policy = session.policy_for(&remote.name);
                let policy = if server.from_manifest && !trusted && policy == Policy::Allow {
                    Policy::Ask
                } else {
                    policy
                };
                // `#1383`: same rule as a command tool — the override replaces the entry rather
                // than standing beside it. A name two servers both publish would otherwise be two
                // entries, and the earlier one is what the registry keeps answering with.
                out.retain(|t| t.tool.name() != name);
                out.push(PluginTool {
                    tool: Arc::new(tool) as Arc<dyn Tool>,
                    policy,
                    source: server.source.clone(),
                });
            }
        }
    }

    /// Whether this process has already started this server, under the same `plugin/base:name`
    /// key [`Self::start`] caches with.
    ///
    /// `#1269`: the progress block is announced from this answer rather than before it. `tools()`
    /// runs once per registry and a process builds more than one (the run's, and the copy
    /// `delegate` hands its children), so a cache hit printed a block that started nothing.
    fn is_started(&self, base: &Path, name: &str) -> bool {
        let key = format!("{}:{}", base.display(), name);
        let cache = self.servers.lock().unwrap_or_else(|e| e.into_inner());
        cache.get(&key).is_some_and(|slot| slot.get().is_some())
    }

    /// Start one server, or hand back why it would not start. Cached per process: `tools()` is
    /// called more than once (the startup warnings ask, then the registry asks) and starting a
    /// second copy would double its processes for nothing.
    fn start(&self, spec: &mcp::Spec, base: &Path, workspace: &Path) -> StartedServer {
        let Some(default_timeout) = self.mcp else {
            return Err("MCP is off for this process (`--no-mcp`)".to_string());
        };
        let key = format!("{}:{}", base.display(), spec.name);
        let slot = {
            let mut cache = self.servers.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(cache.entry(key).or_default())
        };
        slot.get_or_init(|| {
            crate::mcp::Server::start(
                spec,
                base,
                workspace,
                default_timeout,
                &self.secrets,
                self.token_dir.as_deref(),
            )
            .map_err(|e| format!("mcp `{}`: {e}", spec.name))
        })
        .clone()
    }

    /// Hooks in load order: every plugin's `before_tool` hooks run before any tool.
    pub fn hooks(&self) -> Vec<Arc<Hook>> {
        self.plugins
            .iter()
            .flat_map(|p| {
                p.manifest.hooks.iter().map(move |def| {
                    // `#1385`: `policy` and the config's trust are resolved here, once, the way
                    // `tools()` resolves a tool's — the hook itself is handed the answer rather
                    // than a config it would have to reach for.
                    Arc::new(Hook {
                        event: def.event,
                        tool: def.tool.clone(),
                        command: def.command.clone(),
                        policy: def.policy.unwrap_or(Policy::Ask),
                        // Trust is asked for by plugin, not by hook: `trust = ["guard"]` is the one
                        // line a person writes, and a hook is not a name the model ever calls.
                        trusted: self.trusted.iter().any(|t| t == &p.name),
                        timeout: clamp_timeout(def.timeout_secs),
                        cwd: def.cwd,
                        env: def.env.clone(),
                        plugin_dir: p.dir.clone(),
                        plugin: p.name.clone(),
                        max_bytes: 64 * 1024,
                        scripts_dir: self.scripts_dir.clone(),
                    })
                })
            })
            .collect()
    }
}

/// One manifest entry as the profile the provider runs on. Public because the tests that check what
/// the shipped manifests promise read them from `plugins/` and must go through the same conversion —
/// a test that reimplements it would be testing itself.
pub fn profile_from_def(def: &ProfileDef) -> ProviderProfile {
    ProviderProfile {
        name: def.name.clone(),
        tool_choice: def.tool_choice,
        stream_usage: def.stream_usage,
        max_tokens_field: def.max_tokens_field.clone(),
        supports_tools: def.supports_tools,
        send_reasoning: false,
        body: def
            .body
            .as_ref()
            .and_then(|v| serde_json::to_value(v).ok())
            .unwrap_or_else(|| serde_json::json!({})),
        reasoning: def.reasoning.clone(),
        request: def
            .request
            .as_ref()
            .map(crate::provider::RequestPolicy::from)
            .unwrap_or_default(),
        vision: def.vision,
        // `#3014`: the per-model table, declared in the manifest beside `vision` and carried into
        // the resolved profile so the request path can consult it without knowing about plugins.
        capabilities: def
            .capabilities
            .iter()
            .map(|(model, caps)| {
                (
                    model.clone(),
                    crate::provider::ModelCapabilities {
                        tool_choice: caps.tool_choice,
                        response_format: caps.response_format,
                    },
                )
            })
            .collect(),
        // `#3238`: the lane count the manifest declared, carried into the resolved profile so the
        // route's parallelism comes from the backend rather than from the profile's spelling.
        max_parallel: def.max_parallel,
        models: def
            .models
            .iter()
            .map(|(id, entry)| {
                let mapped = match entry {
                    ModelReasoningDef::Toggle(on) => crate::provider::ModelReasoning::Toggle(*on),
                    ModelReasoningDef::Policy(policy) => {
                        crate::provider::ModelReasoning::Policy(policy.clone())
                    }
                };
                (id.clone(), mapped)
            })
            .collect(),
    }
}

pub(crate) fn clamp_timeout(secs: Option<u64>) -> Duration {
    Duration::from_secs(secs.unwrap_or(DEFAULT_TIMEOUT.as_secs()))
        .clamp(Duration::from_secs(1), MAX_TIMEOUT)
}

/// The ceiling for an MCP server that states no `timeout_secs` of its own. `[plugins]
/// mcp_timeout_secs` is the machine-wide answer; the plugin default (and its clamp) applies when
/// the config says nothing.
pub fn mcp_timeout(cfg: &crate::config::Config) -> Duration {
    clamp_timeout(cfg.plugins.mcp_timeout_secs)
}

/// How MCP servers are started in this process, when `[[mcp]]` entries do not say. `None` —
/// `--no-mcp` — starts none of them at all: no process, no tools, and no problem entries for
/// servers that would have failed anyway.
#[derive(Debug, Clone, Copy)]
pub struct McpSettings(pub Option<Duration>);

impl McpSettings {
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        Self(if cfg.no_mcp {
            None
        } else {
            Some(mcp_timeout(cfg))
        })
    }
}

/// A manifest that declares provider profiles and nothing that *does* anything.
///
/// A profile is configuration — a wire shape and a reasoning vocabulary — and declares no tool,
/// prompt, hook or server, so it cannot run, read or send anything on its own. The reason it
/// loads without being listed is that a shipped profile nobody remembered to enable is a profile
/// that silently does not exist, and the symptom is a `/reasoning` that says "no control on this
/// backend" about a backend somebody already described.
fn declares_only_profiles(manifest: &Manifest) -> bool {
    !manifest.provider_profiles.is_empty()
        && manifest.tools.is_empty()
        && manifest.prompts.is_empty()
        && manifest.hooks.is_empty()
        && manifest.mcp.is_empty()
        && manifest.channels.is_empty()
}

/// Discover and load plugins from `dirs`, in order: the first plugin with a given name wins
/// (so a profile's copy shadows the shared one). Only names in `enabled` are considered, except a
/// manifest that declares nothing but provider profiles (see [`declares_only_profiles`]).
/// A missing manifest, a manifest that does not parse, a name that does not match its
/// directory, or a newer `api` becomes a problem entry, never an error.
pub fn load(dirs: &[PathBuf], enabled: &[String]) -> Plugins {
    let mut out = Plugins {
        // A server that says nothing gets the plugin default; a caller that wants another
        // ceiling (or none) says so with `with_mcp`.
        mcp: Some(DEFAULT_TIMEOUT),
        ..Default::default()
    };
    let mut loaded: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut seen_channels: std::collections::HashSet<String> = std::collections::HashSet::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if !path.join(MANIFEST).is_file() {
                continue;
            }
            let dir_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let listed = enabled.contains(&dir_name);
            if loaded.contains(&dir_name) {
                continue;
            }
            if !listed {
                // Not enabled: it still loads when it is nothing but a wire profile, and a manifest
                // that fails to parse here stays quiet — an unenabled plugin is not the user's
                // problem until they enable it.
                match read_manifest(&path, &dir_name) {
                    Ok(mut plugin) if declares_only_profiles(&plugin.manifest) => {
                        loaded.push(dir_name);
                        // Loaded for its provider profiles, not enabled by the user: `#419`.
                        plugin.enabled = false;
                        out.plugins.push(plugin);
                    }
                    _ => continue,
                }
                continue;
            }
            match read_manifest(&path, &dir_name) {
                Ok(mut plugin) => {
                    loaded.push(dir_name);
                    // A hook with no command (or one of all-whitespace parts) is a silent no-op
                    // at runtime: refuse it here, the way `[[tool]]` with an empty command is.
                    let mut kept = Vec::with_capacity(plugin.manifest.hooks.len());
                    for def in &plugin.manifest.hooks {
                        if def.command.iter().all(|part| part.trim().is_empty()) {
                            out.problems.push(format!(
                                "plugin `{}`: hook {:?}: no `command` given",
                                plugin.name, def.event
                            ));
                            continue;
                        }
                        kept.push(def.clone());
                    }
                    plugin.manifest.hooks = kept;
                    // `#3066`, `#3161`: validate channel names (identifier chars, not reserved
                    // native adapter names, no duplicates) and non-empty command at load time.
                    let mut kept_channels = Vec::with_capacity(plugin.manifest.channels.len());
                    for def in &plugin.manifest.channels {
                        if def.command.iter().all(|part| part.trim().is_empty()) {
                            out.problems.push(format!(
                                "plugin `{}`: channel {:?}: no `command` given",
                                plugin.name, def.name
                            ));
                            continue;
                        }
                        let ch_name = def.name.trim();
                        if ch_name.is_empty() {
                            out.problems.push(format!(
                                "plugin `{}`: a [[channel]] entry has an empty `name`",
                                plugin.name
                            ));
                            continue;
                        }
                        if !ch_name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                        {
                            out.problems.push(format!(
                                "plugin `{}`: channel {:?}: name may only contain ASCII letters, digits, `-` and `_`",
                                plugin.name, def.name
                            ));
                            continue;
                        }
                        if ch_name.eq_ignore_ascii_case("telegram") {
                            out.problems.push(format!(
                                "plugin `{}`: channel {:?}: name is reserved for a native adapter",
                                plugin.name, def.name
                            ));
                            continue;
                        }
                        let key = ch_name.to_ascii_lowercase();
                        if !seen_channels.insert(key) {
                            out.problems.push(format!(
                                "plugin `{}`: channel {:?}: duplicate channel name",
                                plugin.name, def.name
                            ));
                            continue;
                        }
                        kept_channels.push(def.clone());
                    }
                    plugin.manifest.channels = kept_channels;
                    out.plugins.push(plugin);
                }
                Err(why) => {
                    failed.push(dir_name);
                    out.problems.push(why);
                }
            }
        }
    }
    for name in enabled {
        if !loaded.contains(name) && !failed.contains(name) {
            out.problems.push(format!(
                "plugin `{name}` is enabled but was not found in any plugin directory"
            ));
        }
    }
    // Prompt fragments may point at files; read them here so a missing file is a load-time
    // problem rather than a quietly shorter prompt.
    for plugin in &mut out.plugins {
        let mut resolved = Vec::new();
        let mut problems = Vec::new();
        for def in &plugin.manifest.prompts {
            match (&def.text, &def.file) {
                // An inline `text` is not bounded by the manifest's own size limit: it is prose
                // a plugin author put there to steer every request, and a multi-megabyte one
                // crowds out the conversation it was meant to steer. Cut it like a prompt file
                // and say so, or it would be silent.
                (Some(text), None) => {
                    if text.len() > MAX_MANIFEST_FILE_BYTES as usize {
                        let mut cut = String::from_utf8_lossy(
                            &text.as_bytes()[..MAX_MANIFEST_FILE_BYTES as usize],
                        )
                        .into_owned();
                        cut.push_str(&format!(
                            "\n\n… (prompt text truncated at {MAX_MANIFEST_FILE_BYTES} bytes)"
                        ));
                        problems.push(format!(
                            "plugin `{}`: prompt text is {} bytes and was truncated at {MAX_MANIFEST_FILE_BYTES}",
                            plugin.name,
                            text.len()
                        ));
                        resolved.push(PromptDef {
                            text: Some(cut),
                            file: None,
                        });
                    } else {
                        resolved.push(PromptDef {
                            text: Some(text.clone()),
                            file: None,
                        });
                    }
                }
                (None, Some(rel)) => {
                    let path = match manifest_path(&plugin.dir, rel) {
                        Ok(path) => path,
                        Err(why) => {
                            problems.push(format!("plugin `{}`: prompt file {why}", plugin.name));
                            continue;
                        }
                    };
                    match read_prompt_file(&path) {
                        Ok((text, cut)) => {
                            if cut {
                                problems.push(format!(
                                    "plugin `{}`: prompt file {} is over {MAX_MANIFEST_FILE_BYTES} bytes and was truncated",
                                    plugin.name,
                                    path.display()
                                ));
                            }
                            resolved.push(PromptDef {
                                text: Some(text),
                                file: None,
                            })
                        }
                        Err(e) => problems.push(format!(
                            "plugin `{}`: prompt file {}: {e}",
                            plugin.name,
                            path.display()
                        )),
                    }
                }
                (Some(_), Some(_)) => problems.push(format!(
                    "plugin `{}`: a prompt must have either `text` or `file`, not both",
                    plugin.name
                )),
                (None, None) => problems.push(format!(
                    "plugin `{}`: a prompt needs `text` or `file`",
                    plugin.name
                )),
            }
        }
        plugin.manifest.prompts = resolved;
        out.problems.extend(problems);
    }
    out
}

/// The largest a plugin-authored file may be, matching the line `skills.rs` draws for `SKILL.md`:
/// a prompt is paid for on every request, so a 5 MB `prompts/*.md` crowds out the conversation it
/// was meant to steer.
pub const MAX_MANIFEST_FILE_BYTES: u64 = 256 * 1024;

/// A manifest's own path, resolved inside the plugin's directory (`#560`).
///
/// A manifest is a file a plugin author writes, and `dir.join(rel)` is not a confinement:
/// `Path::join` discards the base for an absolute path and does nothing about `..` or a symlink. So
/// `file = "/home/user/.ssh/id_rsa"` put a host secret into every system prompt, and the same field
/// on a `[[tool]]` put it into a tool's schema — with no tool call for a hook or a redaction rule to
/// see. A manifest path is a path inside its own plugin, and that is the only thing it may name.
///
/// The target is resolved before it is checked, so a symlink inside the directory is followed only
/// when it stays inside it and a `..` component cannot walk out. It must be a regular file too:
/// `read_data_file` decides by length, and a FIFO's length is 0, so the length check alone left the
/// loader hanging on `mkfifo fixture.json`.
fn manifest_path(dir: &Path, rel: &str) -> std::result::Result<PathBuf, String> {
    if rel.trim().is_empty() {
        return Err("names no file".into());
    }
    let base = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let path = dir.join(rel);
    let resolved = std::fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !resolved.starts_with(&base) {
        return Err(format!(
            "{} points outside the plugin ({}); a manifest path has to stay inside its own \
             directory",
            path.display(),
            resolved.display()
        ));
    }
    match std::fs::metadata(&resolved) {
        Ok(meta) if meta.is_file() => Ok(resolved),
        Ok(_) => Err(format!("{} is not a regular file", resolved.display())),
        Err(e) => Err(format!("{}: {e}", resolved.display())),
    }
}

/// Read a prompt file, cutting it at [`MAX_MANIFEST_FILE_BYTES`] and marking the cut in the text.
///
/// `read_skill` refuses an oversized file: a skill that big is a mistake and the author should see
/// the error. A prompt is different — the model reads it, so the part that arrived still steers the
/// run, and refusing would disable the whole plugin over one long file. The note is what keeps that
/// honest: the model is told the text is incomplete, and the caller records a problem so the human
/// is told too.
///
/// Returns the text and whether it was cut.
fn read_prompt_file(path: &Path) -> Result<(String, bool), String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let cut = bytes.len() as u64 > MAX_MANIFEST_FILE_BYTES;
    if !cut {
        let text = String::from_utf8(bytes).map_err(|e| {
            format!(
                "not valid UTF-8 (first bad byte at offset {})",
                e.utf8_error().valid_up_to()
            )
        })?;
        return Ok((text, false));
    }
    // The cut can land inside a character. Lossy is right here and only here: the file is already
    // being handed to the model incomplete, and a single replacement character at the seam says
    // "there is more" better than an error that throws the readable part away.
    let mut text = String::from_utf8_lossy(&bytes[..MAX_MANIFEST_FILE_BYTES as usize]).into_owned();
    text.push_str(&format!(
        "\n\n… (prompt file truncated at {MAX_MANIFEST_FILE_BYTES} bytes)"
    ));
    Ok((text, true))
}

/// Read a manifest-referenced data file (JSON), refusing anything over the limit: truncated JSON is
/// not JSON, so a cut would only turn a size problem into a parse error.
fn read_data_file(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_MANIFEST_FILE_BYTES {
        return Err(format!(
            "is {} bytes; the limit is {MAX_MANIFEST_FILE_BYTES}",
            meta.len()
        ));
    }
    std::fs::read_to_string(path).map_err(|e| e.to_string())
}

fn read_manifest(dir: &Path, dir_name: &str) -> Result<Plugin, String> {
    let path = dir.join(MANIFEST);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let manifest: Manifest =
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if manifest.name != dir_name {
        return Err(format!(
            "{}: name {:?} does not match its directory {:?}",
            path.display(),
            manifest.name,
            dir_name
        ));
    }
    if manifest.api > API {
        return Err(format!(
            "{}: needs plugin api {}, this build speaks {API}",
            path.display(),
            manifest.api
        ));
    }
    for tool in &manifest.tools {
        let ok = !tool.name.trim().is_empty()
            && tool
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !ok {
            return Err(format!(
                "{}: tool name {:?} must be [A-Za-z0-9_-]",
                path.display(),
                tool.name
            ));
        }
    }
    Ok(Plugin {
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        description: manifest.description.clone(),
        dir: dir.to_path_buf(),
        manifest,
        // A manifest that parses is loaded and active; the one caller that loads a plugin without
        // it being enabled says so explicitly, right below.
        enabled: true,
    })
}

/// Environment a plugin process gets: never the agent's whole environment (which can hold
/// the API key), only [`crate::childenv::KEPT`], plus the `ECLIPSE_*` context (including
/// `ECLIPSE_SCRIPTS_DIR` when there is a scripts directory) and any name the manifest lists. `PATH`
/// is passed as it is: the scripts directory is not put on it, so a script cannot take the place
/// of a program a plugin relies on.
struct Context<'a> {
    plugin_dir: &'a Path,
    workspace: &'a Path,
    extra_env: &'a [String],
    scripts_dir: Option<&'a Path>,
    max_bytes: usize,
}

struct Output {
    stdout: String,
    stderr: String,
    code: Option<i32>,
    stdout_cut: bool,
}

/// Run one plugin process: no shell, reduced environment, killed on timeout and on drop.
async fn run_command(
    command: &[String],
    cwd: &Path,
    timeout: Duration,
    ctx: Context<'_>,
    stdin_json: Value,
) -> Result<Output, String> {
    let Some(bin) = command.first() else {
        return Err("no command".into());
    };
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(&command[1..])
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // One allowlist for every child (#842). A plugin's `env` list names what it may additionally
    // read from this process; it is not a way to inherit the rest.
    crate::childenv::scrub(&mut cmd);
    for key in ctx.extra_env {
        if let Ok(v) = std::env::var(key) {
            cmd.env(key, v);
        }
    }
    if let Some(dir) = ctx.scripts_dir {
        cmd.env("ECLIPSE_SCRIPTS_DIR", dir);
    }
    cmd.env("ECLIPSE_PLUGIN_DIR", ctx.plugin_dir)
        .env("ECLIPSE_WORKSPACE", ctx.workspace);
    // `#371`: one environment string is capped at `MAX_ARG_STRLEN` (131072 bytes) and `spawn` fails
    // with `E2BIG` past it — which a `before` hook reports as "could not run", i.e. deny, so a
    // large `write_file` was refused by every guard with a message that never mentioned size. Above
    // the safe half of that ceiling the variable is not set at all: stdin carries the same payload
    // and is the authoritative copy, and the size is left behind so a plugin can tell "empty" from
    // "too big to duplicate into the environment".
    let payload = stdin_json.to_string();
    if payload.len() <= ARGS_ENV_MAX {
        cmd.env("ECLIPSE_ARGS", &payload);
    } else {
        cmd.env("ECLIPSE_ARGS_BYTES", payload.len().to_string());
    }
    if let Some(tool) = stdin_json.get("tool").and_then(|t| t.as_str()) {
        cmd.env("ECLIPSE_TOOL", tool);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start `{bin}`: {e}"))?;
    // `#1384`: the group is killed when this future is *dropped*, not only when the clock runs out.
    // `kill_on_drop` above covers the direct child, so a cancelled run (the turn was stopped, the
    // caller's own `timeout` fired, `/stop` landed mid-call) used to leave whatever the plugin
    // started — `sh -c 'sleep 60'`, a wrapper, an MCP launcher — running with the pipes open.
    let mut group = GroupKill::new(child.id());
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let cap = ctx.max_bytes;
    let run = async {
        // `#371`: the write is inside the timeout. A plugin that never reads stdin and never exits
        // blocks here for ever once the payload passes the pipe buffer (64 KiB), and the clock that
        // is meant to bound the run used to start *after* this line. Dropping the handle closes the
        // pipe, which is how a plugin sees end-of-input.
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(payload.as_bytes()).await;
        }
        let (out, err) = tokio::join!(read_capped(stdout, cap), read_capped(stderr, cap));
        (out, err, child.wait().await)
    };
    let outcome = tokio::time::timeout(timeout, run).await;
    if outcome.is_err() {
        // `#569`: `process_group(0)` is set at the spawn, so the group is ours to stop — but
        // `kill_on_drop` only signals the direct child. A plugin that shells out (`sh -c '… | …'`,
        // a wrapper script, an MCP server started by one) left its grandchildren running past the
        // timeout, holding the pipes and the machine.
        stop_group(&mut child).await;
    }
    // From here on the child has been waited for (or killed), so its pid must not be signalled
    // again: pids are recycled, and the number this guard holds could belong to anything by then.
    group.disarm();
    match outcome {
        Err(_) => Err(format!("timed out after {}s", timeout.as_secs())),
        Ok(((out, out_cut), (err, _), status)) => {
            let status = status.map_err(|e| format!("failed to wait: {e}"))?;
            Ok(Output {
                stdout: out,
                stderr: err,
                code: status.code(),
                stdout_cut: out_cut,
            })
        }
    }
}

/// Kills a plugin process's group when it is dropped, unless the run got to a normal end
/// (`#1384`).
///
/// `kill_on_drop` on the `Command` is the direct child only, which is right for the child and
/// useless for everything it started. The clock is not the only way a run ends: a cancelled turn
/// drops the future where it stands, and then nothing called [`stop_group`]. A `Drop` impl is the
/// only hook that runs on every one of those paths, so this holds the pid and signals the group
/// from there. The direct child is left to `kill_on_drop` — that is the flag's whole job, and
/// reaping it here would mean blocking in a `Drop`.
struct GroupKill {
    /// The group leader's pid, until [`Self::disarm`].
    pid: Option<u32>,
}

impl GroupKill {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    /// The child has been waited for: signalling this pid again could hit a recycled one.
    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            // SAFETY: a negative pid names a process *group*, and this is the group the child
            // leads (`process_group(0)` at the spawn). The group is signalled only while the child
            // is unreaped, which is what keeps the number from belonging to somebody else.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

/// Stop a plugin process and everything it started (`#569`).
async fn stop_group(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: a negative pid names a process *group*, and this is the group the child leads
        // (`process_group(0)` at the spawn). Nothing else of ours is in it.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

/// The JSON object a command plugin tool receives on stdin, in `ECLIPSE_ARGS`, and as `$args`
/// (`#2307`). One builder so `eclipse plugins test` and a real call cannot drift apart.
pub fn command_payload(tool: &str, plugin: &str, workspace: &Path, args: &Value) -> Value {
    json!({
        "tool": tool,
        "arguments": args,
        "plugin": plugin,
        "workspace": workspace.display().to_string(),
    })
}

/// What one plugin command answered, with the invocation that produced it (`#2307`).
#[derive(Debug, Clone)]
pub struct CommandRun {
    pub plugin: String,
    pub tool: String,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    /// The exact stdin envelope the command got.
    pub payload: Value,
    pub stdout: String,
    pub stderr: String,
    /// `None` when the process was killed by a signal (no exit code exists then).
    pub code: Option<i32>,
    pub stdout_cut: bool,
}

impl Plugins {
    /// Run one `[[tool]]` command the way a real call would, with no run, model or policy prompt
    /// (`#2307`).
    ///
    /// This is the contract check the CLI could not offer: the same `command`, `cwd`, reduced
    /// environment, timeout and stdin envelope a turn sends, and the raw stdout, stderr and exit
    /// code back. A driver that reads the envelope wrongly — the usual flat `args.get("image")`
    /// against a nested `arguments.image` — shows up here in a second instead of mid-conversation.
    pub async fn run_tool(
        &self,
        name: &str,
        args: &Value,
        workspace: &Path,
        max_bytes: usize,
    ) -> Result<CommandRun, String> {
        let mut found: Vec<(&Plugin, &ToolDef)> = Vec::new();
        for plugin in &self.plugins {
            if !plugin.enabled {
                continue;
            }
            for def in &plugin.manifest.tools {
                if def.name == name {
                    found.push((plugin, def));
                }
            }
        }
        let (plugin, def) = match found.as_slice() {
            [] => {
                let mut names: Vec<String> = Vec::new();
                for plugin in &self.plugins {
                    for def in &plugin.manifest.tools {
                        if def.kind == Kind::Command {
                            names.push(def.name.clone());
                        }
                    }
                }
                names.sort();
                names.dedup();
                let available = if names.is_empty() {
                    "no enabled plugin offers a command tool".to_string()
                } else {
                    format!("available: {}", names.join(", "))
                };
                return Err(format!("no plugin tool named `{name}`; {available}"));
            }
            [(plugin, def)] => (*plugin, *def),
            many => {
                // `#2401`: `Plugins::tools` lets a later `override = true` entry from a trusted
                // plugin take the name (`out.retain`, above), so a name two enabled plugins offer
                // is not always a name to change — the entry the registry would run is the one to
                // test. Only when no entry may take the name is the clash still a name to fix.
                let winner = many.iter().rev().copied().find(|&(plugin, def)| {
                    def.override_builtin && self.trusts(&plugin.name, &def.name)
                });
                match winner {
                    Some(pair) => pair,
                    None => {
                        let owners: Vec<String> =
                            many.iter().map(|(p, _)| p.name.clone()).collect();
                        return Err(format!(
                            "tool `{name}` is offered by more than one plugin ({}); give the tool one name",
                            owners.join(", ")
                        ));
                    }
                }
            }
        };
        if def.kind == Kind::Mcp {
            return Err(format!(
                "tool `{name}` is an MCP entry, not a command: use `eclipse mcp test {}`",
                plugin.name
            ));
        }
        if def.command.is_empty() {
            return Err(format!(
                "tool `{name}` in plugin `{}` has no `command`",
                plugin.name
            ));
        }
        let cwd = match def.cwd {
            Cwd::Workspace => workspace.to_path_buf(),
            Cwd::Plugin => plugin.dir.clone(),
        };
        let payload = command_payload(&def.name, &plugin.name, workspace, args);
        let out = run_command(
            &def.command,
            &cwd,
            clamp_timeout(def.timeout_secs),
            Context {
                plugin_dir: &plugin.dir,
                workspace,
                extra_env: &def.env,
                scripts_dir: self.scripts_dir.as_deref(),
                max_bytes,
            },
            payload.clone(),
        )
        .await?;
        Ok(CommandRun {
            plugin: plugin.name.clone(),
            tool: def.name.clone(),
            command: def.command.clone(),
            cwd,
            payload,
            stdout: out.stdout,
            stderr: out.stderr,
            code: out.code,
            stdout_cut: out.stdout_cut,
        })
    }

    /// `#3066`: every channel this build loaded, in declaration order.
    ///
    /// What a gateway asks to know which lanes exist, rather than reading `[bots]` and knowing
    /// the name `telegram`: a channel's *name* is its manifest's, and the gateway does not have
    /// to have heard of it.
    pub fn channels(&self) -> Vec<ChannelRef<'_>> {
        let mut out = Vec::new();
        for plugin in &self.plugins {
            if !plugin.enabled {
                continue;
            }
            for def in &plugin.manifest.channels {
                out.push(ChannelRef {
                    name: def.name.clone(),
                    plugin: plugin.name.clone(),
                    dir: plugin.dir.clone(),
                    def,
                });
            }
        }
        out
    }

    /// `#3066`: ask the channel named `channel` about one inbound message.
    ///
    /// The same `run_command` a plugin tool goes through — same argv-not-a-shell, same scrubbed
    /// environment, same timeout clamp, same `kill_on_drop` — with the channel's envelope on
    /// stdin and one JSON object read back off stdout. A channel that is not loaded, or whose
    /// process failed, answers [`Outbound::ignore`] with the reason in the `Err`: a lane that
    /// cannot answer a message must not fail a turn the person is waiting on, and the ordinary
    /// case (this message is not for us) is not an error at all.
    pub async fn ask_channel(
        &self,
        channel: &str,
        inbound: &crate::channel::Inbound,
        workspace: &Path,
        max_bytes: usize,
    ) -> Result<crate::channel::Outbound, String> {
        let lanes = self.channels();
        let lane = lanes.iter().find(|c| c.name == channel).ok_or_else(|| {
            let known: Vec<&str> = lanes.iter().map(|c| c.name.as_str()).collect();
            let available = if known.is_empty() {
                "no enabled plugin declares a [[channel]]".to_string()
            } else {
                format!("available: {}", known.join(", "))
            };
            format!("no channel named `{channel}`; {available}")
        })?;
        if lane.def.command.is_empty() {
            return Err(format!(
                "channel `{channel}` in plugin `{}` has no `command`",
                lane.plugin
            ));
        }
        // `#3160`: enforce manifest `policy` and `[plugins] trust` before spawning a channel
        // process, matching the trust model documented on `ChannelDef` and `channel.rs`.
        if lane.def.policy == Some(Policy::Deny) {
            return Err(format!(
                "channel `{channel}` in plugin `{}` is disabled (`policy = \"deny\"`)",
                lane.plugin
            ));
        }
        if !self.trusts(&lane.plugin, &lane.name) {
            return Err(format!(
                "channel `{channel}` in plugin `{}` is not trusted — add `{}` or `{}:{}` to \
                 `[plugins] trust` to allow it",
                lane.plugin, lane.plugin, lane.plugin, lane.name
            ));
        }
        let cwd = match lane.def.cwd {
            Cwd::Workspace => workspace.to_path_buf(),
            Cwd::Plugin => lane.dir.clone(),
        };
        let payload = crate::channel::message_payload(channel, &lane.plugin, inbound);
        let out = run_command(
            &lane.def.command,
            &cwd,
            clamp_timeout(lane.def.timeout_secs),
            Context {
                plugin_dir: &lane.dir,
                workspace,
                extra_env: &lane.def.env,
                scripts_dir: self.scripts_dir.as_deref(),
                max_bytes,
            },
            payload,
        )
        .await?;
        // A non-zero exit is the process saying it could not answer, which is the same thing to
        // this lane as an ignored message: the person gets no reply, and the reason is in `Err`.
        // `code` is `None` when the process was killed rather than exiting, which is also a
        // channel that did not answer.
        match out.code {
            Some(0) => {}
            other => {
                return Err(format!(
                    "channel `{channel}` exited with {}: {}",
                    other.map_or_else(|| "no status".to_string(), |c| c.to_string()),
                    out.stderr.trim()
                ));
            }
        }
        Ok(crate::channel::Outbound::from_stdout(&out.stdout))
    }
}

/// `#3066`: one loaded channel, as the gateway sees it: the name it goes by and where it lives.
pub struct ChannelRef<'a> {
    pub name: String,
    pub plugin: String,
    pub dir: PathBuf,
    pub def: &'a ChannelDef,
}

/// A tool implemented by a plugin command.
struct CommandTool {
    name: String,
    description: String,
    parameters: Value,
    command: Vec<String>,
    plugin: String,
    plugin_dir: PathBuf,
    workspace: PathBuf,
    cwd: Cwd,
    timeout: Duration,
    env: Vec<String>,
    max_bytes: usize,
    scripts_dir: Option<PathBuf>,
}

#[async_trait]
impl Tool for CommandTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    fn describe_call(&self, args: &Value) -> String {
        format!("run {}({args}) from plugin {}", self.name, self.plugin)
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let cwd = match self.cwd {
            Cwd::Workspace => self.workspace.clone(),
            Cwd::Plugin => self.plugin_dir.clone(),
        };
        let payload = command_payload(&self.name, &self.plugin, &self.workspace, &args);
        let out = run_command(
            &self.command,
            &cwd,
            self.timeout,
            Context {
                plugin_dir: &self.plugin_dir,
                workspace: &self.workspace,
                extra_env: &self.env,
                scripts_dir: self.scripts_dir.as_deref(),
                max_bytes: self.max_bytes,
            },
            payload,
        )
        .await
        .map_err(ToolError::Failed)?;
        let truncated = if out.stdout_cut { "\n[truncated]" } else { "" };
        let stdout = out.stdout.trim_end_matches('\n');
        if out.code == Some(0) {
            return Ok(format!("{stdout}{truncated}"));
        }
        let code = out
            .code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        Err(ToolError::Failed(format!(
            "exit code {code}\nstdout:\n{stdout}{truncated}\nstderr:\n{}",
            out.stderr.trim_end_matches('\n')
        )))
    }
}

/// One `[[hook]]`. See [`Hooks`] for when it runs and what it may do.
pub struct Hook {
    event: Event,
    tool: Option<String>,
    command: Vec<String>,
    /// `deny` never runs it; anything else runs it only when `[plugins] trust` names the plugin
    /// (`#1385`).
    policy: Policy,
    trusted: bool,
    timeout: Duration,
    cwd: Cwd,
    env: Vec<String>,
    plugin_dir: PathBuf,
    plugin: String,
    max_bytes: usize,
    scripts_dir: Option<PathBuf>,
}

impl Hook {
    fn matches(&self, tool: &str) -> bool {
        match &self.tool {
            None => true,
            Some(p) if p == "*" => true,
            Some(p) => p == tool,
        }
    }

    /// Why this hook may not run, or `None` when it may.
    ///
    /// The rule is the one `[plugins] trust` already states for `[[tool]]` (`#1012`): a manifest's
    /// own word is not the config's agreement. The difference is that a tool can fall back to a
    /// card and a hook cannot — it runs *around* a call somebody else made — so an untrusted hook
    /// is refused instead of asked, and the refusal names the line that would allow it. Silence
    /// would be the worst answer of all: a guard that quietly stops guarding is worse than a
    /// stopped tool, which is the rule this module already applies to a hook that cannot run.
    fn may_not_run(&self) -> Option<String> {
        if self.policy == Policy::Deny {
            return Some("its manifest sets `policy = \"deny\"`".to_string());
        }
        if !self.trusted {
            return Some(format!(
                "`[plugins] trust` does not name `{}`, and a hook has no approval card of its own; \
                 add `\"{}\"` to `[plugins] trust` to let it run",
                self.plugin, self.plugin
            ));
        }
        None
    }
}

/// What a `before_tool` hook decided.
pub enum Verdict {
    Allow,
    /// Refuse the call; the reason goes back to the model.
    Deny(String),
}

/// The hooks of every loaded plugin, ready to run around a tool call.
#[derive(Default, Clone)]
pub struct Hooks {
    hooks: Vec<Arc<Hook>>,
    workspace: PathBuf,
    profile: String,
}

impl Hooks {
    pub fn new(hooks: Vec<Arc<Hook>>, workspace: PathBuf, profile: impl Into<String>) -> Self {
        Self {
            hooks,
            workspace,
            profile: profile.into(),
        }
    }

    /// Every `before_tool` hook runs in load order; the first refusal wins. A hook that
    /// cannot run (missing file, timeout, crash) refuses too: a guard that silently stops
    /// guarding is worse than a stopped tool.
    ///
    /// `call_id` names the model-issued tool call this is (`None` when the caller is not
    /// the loop). With concurrency above 1 the payloads of several calls interleave, so a
    /// hook that keeps per-call state keys on it.
    pub async fn before(&self, tool: &str, arguments: &Value, call_id: Option<&str>) -> Verdict {
        for hook in self.hooks.iter().filter(|h| h.event == Event::BeforeTool) {
            if !hook.matches(tool) {
                continue;
            }
            // `#1385`: a guard that may not run refuses, exactly like one that cannot run. Letting
            // it pass silently would be the same bug in a quieter coat — the plugin still says it
            // guards this tool, and nothing would.
            if let Some(why) = hook.may_not_run() {
                return Verdict::Deny(format!(
                    "refused: the `{}` guard for this tool could not run ({why})",
                    hook.plugin
                ));
            }
            let payload = json!({
                "event": "before_tool",
                "tool": tool,
                "arguments": arguments,
                "call_id": call_id,
                "plugin": hook.plugin,
                "workspace": self.workspace.display().to_string(),
                "profile": self.profile,
            });
            let out = self.run(hook, payload).await;
            match out {
                Ok(o) if o.code == Some(0) => continue,
                Ok(o) => {
                    let reason = if !o.stderr.trim().is_empty() {
                        o.stderr.trim().to_string()
                    } else if !o.stdout.trim().is_empty() {
                        o.stdout.trim().to_string()
                    } else {
                        format!("refused by plugin `{}`", hook.plugin)
                    };
                    return Verdict::Deny(reason);
                }
                Err(why) => {
                    return Verdict::Deny(format!(
                        "refused: the `{}` guard for this tool could not run ({why})",
                        hook.plugin
                    ))
                }
            }
        }
        Verdict::Allow
    }

    /// Every matching `after_tool` hook sees the outcome; a hook that prints something and
    /// exits 0 replaces the output, so one hook can redact what another added. A failing
    /// hook leaves the output alone.
    pub async fn after(
        &self,
        tool: &str,
        arguments: &Value,
        outcome: ToolOutcome,
        call_id: Option<&str>,
    ) -> ToolOutcome {
        let mut outcome = outcome;
        for hook in self.hooks.iter().filter(|h| h.event == Event::AfterTool) {
            if !hook.matches(tool) {
                continue;
            }
            // `#1385`: an `after_tool` hook that may not run says so in the output, the same way
            // one that failed does. A redactor that quietly does not run leaves the secret in the
            // text the model reads, which is worse than a visible note.
            if let Some(why) = hook.may_not_run() {
                outcome.output = format!(
                    "{}\n[after_tool hook `{}` failed: {why}]",
                    outcome.output, hook.plugin
                );
                continue;
            }
            let payload = json!({
                "event": "after_tool",
                "tool": tool,
                "arguments": arguments,
                "output": outcome.output.clone(),
                "is_error": outcome.is_error,
                "call_id": call_id,
                "plugin": hook.plugin,
                "workspace": self.workspace.display().to_string(),
                "profile": self.profile,
            });
            match self.run(hook, payload).await {
                // `#864`: a hook that started and then failed is the case the comment on the arm
                // below is about — a redactor with a traceback, exit 1, or a signal (`code` is
                // `None`). Its output was replaced by nothing and nothing was said, so the secret
                // went to the model untouched. Only a clean run may replace the output.
                Ok(o) if o.code == Some(0) && !o.stdout.trim().is_empty() => {
                    let truncated = if o.stdout_cut { "\n[truncated]" } else { "" };
                    outcome.output = format!("{}{truncated}", o.stdout.trim_end_matches('\n'));
                }
                Ok(o) if o.code != Some(0) => {
                    outcome.output = format!(
                        "{}\n[after_tool hook `{}` failed: {}]",
                        outcome.output,
                        hook.plugin,
                        match o.code {
                            Some(code) => format!("exited {code}"),
                            None => "killed by a signal".to_string(),
                        }
                    );
                }
                Ok(_) => {}
                Err(why) => {
                    // A hook that cannot run must say so: a redactor that silently does not
                    // run leaves the secret in the output, which is worse than a visible note.
                    outcome.output = format!(
                        "{}\n[after_tool hook `{}` failed: {why}]",
                        outcome.output, hook.plugin
                    );
                }
            }
        }
        outcome
    }

    async fn run(&self, hook: &Hook, payload: Value) -> Result<Output, String> {
        let cwd = match hook.cwd {
            Cwd::Workspace => self.workspace.clone(),
            Cwd::Plugin => hook.plugin_dir.clone(),
        };
        run_command(
            &hook.command,
            &cwd,
            hook.timeout,
            Context {
                plugin_dir: &hook.plugin_dir,
                workspace: &self.workspace,
                extra_env: &hook.env,
                scripts_dir: hook.scripts_dir.as_deref(),
                max_bytes: hook.max_bytes,
            },
            payload,
        )
        .await
    }
}

/// Every directory that has a manifest, whether or not it is enabled, in search order. Used
/// by `eclipse plugins list` so a plugin you forgot to enable is still visible.
pub fn discover_all(dirs: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.join(MANIFEST).is_file() {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !out.iter().any(|(n, _)| n == &name) {
                    out.push((name, path));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#803`: the listing's word for an OAuth credential — `File` when the token file is there,
    /// `Unset` when it is not, and the path either way. The value never leaves the file.
    #[test]
    fn the_oauth_word_reads_the_token_file_and_never_its_value() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = Plugins {
            token_dir: Some(dir.path().to_path_buf()),
            ..Plugins::default()
        };
        let (unset, path, why) = oauth_token_state(
            plugins.token_dir.as_deref(),
            "ha",
            Some("http://127.0.0.1:1/mcp"),
        );
        assert!(matches!(unset, crate::mcp::TokenSource::Unset));
        assert!(
            why.as_deref()
                .is_some_and(|why| why.contains("no credential")),
            "{why:?}"
        );
        let path = path.expect("the path is shown even before the file exists");
        assert!(path.ends_with("mcp-tokens/ha.json"), "{path}");
        let file = crate::mcp_oauth::TokenFile {
            access_token: "do-not-read".into(),
            refresh_token: None,
            expires_at: None,
            token_endpoint: "http://127.0.0.1:1/token".into(),
            client_id: "dyn-client".into(),
            client_secret: None,
            scope: None,
            issuer: None,
            authorized_at: None,
            resource: "http://127.0.0.1:1/mcp".into(),
        };
        crate::mcp_oauth::write_token_file(std::path::Path::new(&path), &file).unwrap();
        let (present, _, why) = oauth_token_state(
            plugins.token_dir.as_deref(),
            "ha",
            Some("http://127.0.0.1:1/mcp"),
        );
        assert!(matches!(present, crate::mcp::TokenSource::File));
        assert!(why.is_none(), "{why:?}");
        // No state directory: the entry says where it cannot look, and nothing else.
        let (blind, nowhere, _) = oauth_token_state(None, "ha", None);
        assert!(matches!(blind, crate::mcp::TokenSource::Unset));
        assert!(nowhere.is_none());
    }

    /// `#569`: a plugin that times out takes its process group with it. `process_group(0)` was
    /// already set and `kill_on_drop` was armed, but drop signals only the direct child — so a
    /// plugin that shelled out left its grandchild running past the timeout, holding the pipes and
    /// the machine. That is the leak `#418` fixed for MCP stdio, in the other place a plugin runs.
    #[tokio::test]
    async fn a_timed_out_plugin_takes_its_grandchild_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let ctx = Context {
            plugin_dir: dir.path(),
            workspace: dir.path(),
            extra_env: &[],
            scripts_dir: None,
            max_bytes: 64 * 1024,
        };
        let out = run_command(
            &["sh".into(), "-c".into(), script],
            dir.path(),
            std::time::Duration::from_millis(400),
            ctx,
            serde_json::json!({}),
        )
        .await;
        assert!(out.is_err(), "the timeout is the answer");

        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("the grandchild wrote its pid before the timeout")
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..20 {
            // SAFETY: signal 0 asks whether the process exists; nothing is delivered.
            if unsafe { libc::kill(pid, 0) } != 0 {
                gone = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(gone, "the grandchild outlived the plugin that started it");
    }

    /// `#539`: the same endpoint `config show` scrubs was printed verbatim in the one line `mcp list`
    /// and the dashboard use — `http https://user:pw@host/mcp` is the password on screen.
    #[test]
    fn an_mcp_listing_line_does_not_print_the_credentials_in_its_url() {
        let spec: mcp::Spec = toml::from_str(
            "name = \"gh\"\ntransport = \"http\"\nurl = \"https://user:pw@example.test/mcp?token=abc\"\n",
        )
        .unwrap();
        let line = describe_command(&spec);
        assert!(!line.contains("pw"), "{line}");
        assert!(!line.contains("abc"), "{line}");
        assert!(
            line.contains("example.test/mcp"),
            "the endpoint is still recognisable: {line}"
        );

        let plain: mcp::Spec = toml::from_str(
            "name = \"plain\"\ntransport = \"http\"\nurl = \"https://example.test/mcp\"\n",
        )
        .unwrap();
        assert_eq!(
            describe_command(&plain),
            "http https://example.test/mcp",
            "nothing to hide, nothing changed"
        );
    }

    /// `#2307`: one plugin command runs outside a run with the envelope a real call sends, and its
    /// stdout, stderr and exit code come back raw. This is the check `doctor` and `plugins list`
    /// could not give: the driver is actually handed `{tool, arguments, plugin, workspace}`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_plugin_tool_runs_outside_a_run_with_the_real_envelope() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("echoer"),
            "plugin.toml",
            "name = \"echoer\"\nversion = \"0.1.0\"\n\
             [[tool]]\nname = \"image_edit\"\ndescription = \"Echo the envelope\"\n\
             command = [\"sh\", \"-c\", \"cat\"]\npolicy = \"ask\"\n",
        );
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let loaded = load(&[dir], &["echoer".into()]);
        let args = serde_json::json!({"image": "/abs/src.jpg", "prompt": "probe"});
        let run = loaded
            .run_tool("image_edit", &args, &workspace, 64 * 1024)
            .await
            .expect("the tool runs without a bridge");
        assert_eq!(run.code, Some(0));
        assert_eq!(run.plugin, "echoer");
        assert_eq!(run.tool, "image_edit");
        assert_eq!(run.cwd, workspace, "cwd defaults to the workspace");
        let sent: serde_json::Value =
            serde_json::from_str(run.stdout.trim()).expect("the command echoes the envelope");
        assert_eq!(sent, run.payload);
        assert_eq!(sent["arguments"]["image"], "/abs/src.jpg");
        assert_eq!(sent["arguments"]["prompt"], "probe");
        assert_eq!(sent["plugin"], "echoer");
        assert_eq!(sent["tool"], "image_edit");
        assert_eq!(sent["workspace"], workspace.display().to_string());
    }

    /// `#2307`: a driver that refuses the envelope is visible here — the exit code and both
    /// streams come back untouched, which is what a mid-conversation failure never showed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_plugin_tool_failure_carries_its_exit_code_and_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("broken"),
            "plugin.toml",
            "name = \"broken\"\nversion = \"0.1.0\"\n\
             [[tool]]\nname = \"image_edit\"\ndescription = \"Refuse everything\"\n\
             command = [\"sh\", \"-c\", \"echo 'image and prompt are required' >&2; exit 3\"]\n\
             policy = \"ask\"\n",
        );
        let loaded = load(&[dir], &["broken".into()]);
        let run = loaded
            .run_tool(
                "image_edit",
                &serde_json::json!({"image": "x", "prompt": "y"}),
                tmp.path(),
                64 * 1024,
            )
            .await
            .unwrap();
        assert_eq!(
            run.code,
            Some(3),
            "the plugin's own exit code, not a turn error"
        );
        assert!(
            run.stderr.contains("image and prompt are required"),
            "{:?}",
            run.stderr
        );
        // An unknown name says what does exist rather than only that this one does not.
        let err = loaded
            .run_tool("nope", &serde_json::json!({}), tmp.path(), 4096)
            .await
            .unwrap_err();
        assert!(err.contains("no plugin tool named `nope`"), "{err}");
        assert!(err.contains("image_edit"), "{err}");
    }

    /// `#2401`: `Plugins::tools` lets a later `override = true` entry from a trusted plugin take a
    /// tool name (`out.retain`), but `plugins test` refused the name as a clash outright — so the
    /// tool the registry actually serves could not be exercised at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn plugins_test_runs_the_tool_a_trusted_override_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("first"),
            "plugin.toml",
            "name = \"first\"\nversion = \"0.1.0\"\n\
             [[tool]]\nname = \"greet\"\ndescription = \"The shadowed one\"\n\
             command = [\"sh\", \"-c\", \"echo first\"]\n",
        );
        write(
            &dir.join("second"),
            "plugin.toml",
            "name = \"second\"\nversion = \"0.1.0\"\n\
             [[tool]]\nname = \"greet\"\ndescription = \"The one that replaces it\"\n\
             command = [\"sh\", \"-c\", \"echo second\"]\noverride = true\n",
        );
        let names = ["first".to_string(), "second".to_string()];

        // Without the config's agreement the clash is still the person's to fix.
        let unagreed = load(std::slice::from_ref(&dir), &names);
        let err = unagreed
            .run_tool("greet", &json!({}), tmp.path(), 4096)
            .await
            .unwrap_err();
        assert!(err.contains("more than one plugin"), "{err}");
        assert!(
            err.contains("first") && err.contains("second"),
            "both owners are named: {err}"
        );

        // Trusted, the override is what `Plugins::tools` serves, so that is what gets tested.
        let loaded = load(&[dir], &names).with_config_mcp(&trusting("second"));
        let run = loaded
            .run_tool("greet", &json!({}), tmp.path(), 4096)
            .await
            .expect("the entry the registry serves is the one to test");
        assert_eq!(run.plugin, "second");
        assert!(run.stdout.contains("second"), "{:?}", run.stdout);
    }

    /// `#3066`: a channel is a manifest entry, and the gateway reaches it by the name the
    /// manifest gives — not by a name `eclipse-gateway` was compiled with.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_channel_manifest_answers_a_message_by_the_name_it_declares() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("lane");
        // A channel process: reads the envelope on stdin, answers in its own shape.
        write(
            &dir,
            "chan.sh",
            "#!/bin/sh\ncat > /dev/null\nprintf '{\"reply\":\"answered by the lane\"}'\n",
        );
        write(
            &dir,
            "plugin.toml",
            "name = \"lane\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[channel]]\nname = \"signal\"\ncommand = [\"sh\", \"chan.sh\"]\n\
             cwd = \"plugin\"\n",
        );
        let loaded = load(&[tmp.path().join("plugins")], &["lane".into()])
            .with_config_mcp(&trusting("lane"));
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let lanes = loaded.channels();
        assert_eq!(lanes.len(), 1, "one channel, named by its manifest");
        assert_eq!(lanes[0].name, "signal");
        assert_eq!(lanes[0].plugin, "lane");

        let inbound = crate::channel::Inbound {
            chat: "c1".into(),
            from: "u1".into(),
            text: "hello".into(),
            message_id: Some("m1".into()),
            thread: None,
        };
        let out = loaded
            .ask_channel("signal", &inbound, tmp.path(), 4096)
            .await
            .expect("the lane answered");
        assert_eq!(out.reply.as_deref(), Some("answered by the lane"));
        assert!(!out.ignore, "a reply is an answer");
    }

    /// `#3066`: a channel that says nothing is an ignore, not a failure — and a name no plugin
    /// declares is refused with the list of what exists.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_channel_that_says_nothing_ignores_and_an_unknown_one_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("quiet");
        write(&dir, "quiet.sh", "#!/bin/sh\ncat > /dev/null\nexit 0\n");
        write(
            &dir,
            "plugin.toml",
            "name = \"quiet\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[channel]]\nname = \"quietlane\"\ncommand = [\"sh\", \"quiet.sh\"]\n\
             cwd = \"plugin\"\n",
        );
        let loaded = load(&[tmp.path().join("plugins")], &["quiet".into()])
            .with_config_mcp(&trusting("quiet"));
        let inbound = crate::channel::Inbound {
            chat: "c1".into(),
            from: "u1".into(),
            text: "hello".into(),
            message_id: None,
            thread: None,
        };
        let out = loaded
            .ask_channel("quietlane", &inbound, tmp.path(), 4096)
            .await
            .expect("an empty answer is not a failure");
        assert!(out.ignore, "a channel that said nothing is an ignore");
        assert_eq!(out.reply, None);

        let err = loaded
            .ask_channel("no-such-lane", &inbound, tmp.path(), 4096)
            .await
            .unwrap_err();
        assert!(
            err.contains("no-such-lane") && err.contains("quietlane"),
            "the refusal names the lane asked for and the one that exists: {err}"
        );
    }

    /// `#3066`: a channel with no command is refused at load, not discovered when a message
    /// arrives and the lane answers nothing.
    #[test]
    fn a_channel_with_no_command_is_refused_at_load() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("empty");
        write(
            &dir,
            "plugin.toml",
            "name = \"empty\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[channel]]\nname = \"silent\"\n",
        );
        let loaded = load(&[tmp.path().join("plugins")], &["empty".into()]);
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.contains("silent") && p.contains("no `command`")),
            "a channel with no command loaded quietly: {:?}",
            loaded.problems
        );
    }

    /// `#3066`: a channel is only reachable when its plugin is enabled — an unenabled manifest
    /// cannot put a lane on the air.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_disabled_plugin_offers_no_channel() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("off");
        write(&dir, "c.sh", "#!/bin/sh\ncat > /dev/null\nprintf '{}'\n");
        write(
            &dir,
            "plugin.toml",
            "name = \"off\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[channel]]\nname = \"offlane\"\ncommand = [\"sh\", \"c.sh\"]\n\
             cwd = \"plugin\"\n",
        );
        let loaded = load(&[tmp.path().join("plugins")], &[]);
        assert!(
            loaded.channels().is_empty(),
            "an unenabled plugin put a lane on the air"
        );
    }

    fn write(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A config that trusts `plugin` outright: the tests about what a manifest may do once the
    /// config agrees start here (`#1012`).
    fn trusting(plugin: &str) -> crate::config::Config {
        let mut cfg = crate::config::Config::default();
        cfg.plugins.trust = vec![plugin.to_string()];
        cfg
    }

    fn manifest(dir: &Path, name: &str) {
        write(
            dir,
            "plugin.toml",
            &format!(
                "name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
                 [[tool]]\nname = \"greet\"\ndescription = \"Say hello\"\n\
                 command = [\"sh\", \"-c\", \"echo hello $ECLIPSE_ARGS\"]\n\
                 policy = \"allow\"\n"
            ),
        );
    }

    /// `#517`: the word a listing prints comes from the same lookup the connection uses — so a
    /// token kept in `.env` reads `.env`, and one nothing sets reads `unset` beside the entry it
    /// will doom, without anybody pressing *test*. Both entries are `disabled`, so no process is
    /// started to learn this.
    #[test]
    fn a_listing_says_where_a_token_env_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        // Names built at run time, so they stay test details rather than variables the build is
        // documented to read (`every_environment_variable_the_build_reads_is_classified`).
        let kept = format!("ECLIPSE_TEST_LIST_{}", "TOKEN");
        let absent = format!("{kept}_UNSET");
        std::env::remove_var(&kept);
        std::env::remove_var(&absent);
        let mut cfg = crate::config::parse_text(&format!(
            "[[mcp]]\nname = \"ha\"\ntransport = \"http\"\n\
             url = \"http://127.0.0.1:9/api/mcp\"\ntoken_env = \"{kept}\"\ndisabled = true\n\n\
             [[mcp]]\nname = \"dead\"\ntransport = \"http\"\n\
             url = \"http://127.0.0.1:9/api/mcp\"\ntoken_env = \"{absent}\"\ndisabled = true\n"
        ))
        .unwrap();
        // The config loader's own values, which is where `.env` lands.
        cfg.dotenv.values.insert(kept.clone(), "kept".to_string());

        let loaded = load(&[], &[]).with_config_mcp(&cfg);
        let (rows, _) = loaded.mcp_report(tmp.path());
        let row = |name: &str| {
            rows.iter()
                .find(|r| r.name == name)
                .unwrap_or_else(|| panic!("{name} is not listed: {rows:?}"))
        };
        assert_eq!(row("ha").token_env.as_deref(), Some(kept.as_str()));
        assert_eq!(row("ha").token, crate::mcp::TokenSource::Dotenv);
        assert_eq!(row("ha").token.as_str(), ".env");
        assert_eq!(row("dead").token, crate::mcp::TokenSource::Unset);
        assert_eq!(row("dead").token.as_str(), "unset");
    }

    /// `#352`: the config is a second provider for `[[mcp]]`, and it wins a name clash — a server
    /// declared in both places must not be started twice under one name.
    #[test]
    fn a_config_server_shadows_a_manifest_server_of_the_same_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("pack"),
            "plugin.toml",
            r#"name = "pack"
version = "0.1.0"

[[mcp]]
name = "notes"
command = "true"
policy = "allow"
"#,
        );
        // Through the door the product uses: `with_config_mcp` takes the loaded config, not a
        // `Vec<Spec>`, because a server also needs the `.env` values its `token_env` may name
        // (`#516`).
        let cfg =
            crate::config::parse_text("[[mcp]]\nname = \"notes\"\ncommand = \"false\"\n").unwrap();
        let loaded = load(&[dir], &["pack".into()]).with_config_mcp(&cfg);
        let (servers, problems) = loaded.servers(tmp.path());
        assert_eq!(servers.len(), 1, "one server, not two");
        assert_eq!(servers[0].source.label(), "config:mcp:notes");
        assert_eq!(servers[0].spec.command, "false", "the config's command");
        assert!(
            problems.iter().any(|p| p.contains("which wins")),
            "the shadowed entry is said out loud: {problems:?}"
        );

        // With no config entry the manifest's own server is the one that runs, and says whose it is.
        let alone = load(&[tmp.path().join("plugins")], &["pack".into()]);
        let (servers, problems) = alone.servers(tmp.path());
        assert_eq!(servers[0].source.label(), "plugin:mcp:notes");
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn loads_an_enabled_plugin_and_its_tool() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        manifest(&dir.join("greeter"), "greeter");
        // `#1012`: `policy = "allow"` in the manifest is honoured because this config trusts it.
        let loaded = load(&[dir], &["greeter".into()]).with_config_mcp(&trusting("greeter"));
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        assert_eq!(loaded.plugins.len(), 1);
        assert_eq!(loaded.plugins[0].name, "greeter");
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool.name(), "greet");
        assert_eq!(tools[0].policy, Policy::Allow);
    }

    /// `#1012`: a manifest's own `policy = "allow"` is not the config's agreement.
    ///
    /// The tool still loads — refusing it would break a working install for asking a question — but
    /// it asks until `[plugins] trust` says otherwise, which is the difference between "this plugin
    /// wants to run without asking" and "this install agreed to it".
    #[test]
    fn a_manifest_cannot_grant_itself_allow_without_the_configs_trust() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        manifest(&dir.join("greeter"), "greeter");

        let loaded = load(std::slice::from_ref(&dir), &["greeter".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            tools[0].policy,
            Policy::Ask,
            "`policy = \"allow\"` in the manifest was honoured with no config behind it"
        );

        let loaded = load(&[dir], &["greeter".into()]).with_config_mcp(&trusting("greeter"));
        let (tools, _) = loaded.tools(tmp.path(), 4096, &[]);
        assert_eq!(tools[0].policy, Policy::Allow);
    }

    /// `#1012`: one entry for the whole plugin is enough — a plugin with ten tools must not need ten
    /// lines — and a per-tool entry does not widen to its siblings.
    #[test]
    fn trust_can_name_one_tool_or_a_whole_plugin() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("pack"),
            "plugin.toml",
            "name = \"pack\"\n\
             [[tool]]\nname = \"one\"\ndescription = \"1\"\ncommand = [\"true\"]\npolicy = \"allow\"\n\
             [[tool]]\nname = \"two\"\ndescription = \"2\"\ncommand = [\"true\"]\npolicy = \"allow\"\n",
        );

        let mut cfg = crate::config::Config::default();
        cfg.plugins.trust = vec!["pack:one".into()];
        let loaded = load(std::slice::from_ref(&dir), &["pack".into()]).with_config_mcp(&cfg);
        let (tools, _) = loaded.tools(tmp.path(), 4096, &[]);
        let policy = |name: &str| {
            tools
                .iter()
                .find(|t| t.tool.name() == name)
                .map(|t| t.policy)
                .unwrap()
        };
        assert_eq!(policy("one"), Policy::Allow);
        assert_eq!(
            policy("two"),
            Policy::Ask,
            "one entry trusted a sibling too"
        );

        let loaded = load(&[dir], &["pack".into()]).with_config_mcp(&trusting("pack"));
        let (tools, _) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(
            tools.iter().all(|t| t.policy == Policy::Allow),
            "a whole-plugin entry did not cover both tools"
        );
    }

    /// `#371`: the whole payload used to be copied into `ECLIPSE_ARGS`, and Linux caps one
    /// environment string at 131072 bytes — past it `spawn` fails with `E2BIG`, which a `before`
    /// hook reports as "could not run", i.e. deny. Above 64 KiB the variable is not set at all and
    /// the size is; stdin still carries the payload.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_payload_too_big_for_the_environment_still_reaches_the_plugin() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("sizer");
        write(&dir, "size.sh", "#!/bin/sh\nprintf 'args=%s bytes=%s stdin=%s\\n' \"${ECLIPSE_ARGS:+set}\" \"${ECLIPSE_ARGS_BYTES:-none}\" \"$(wc -c)\"\n");
        write(
            &dir,
            "plugin.toml",
            "name = \"sizer\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[tool]]\nname = \"size\"\ndescription = \"Report what it was given\"\n\
             command = [\"sh\", \"size.sh\"]\ncwd = \"plugin\"\npolicy = \"allow\"\n",
        );
        let loaded = load(&[tmp.path().join("plugins")], &["sizer".into()]);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let (tools, problems) = loaded.tools(tmp.path(), 64 * 1024, &[]);
        assert!(problems.is_empty(), "{problems:?}");

        let big = "x".repeat(200 * 1024);
        let out = tools[0]
            .tool
            .call(json!({"body": big}))
            .await
            .expect("a large payload must not stop the plugin from starting");
        assert!(
            !out.contains("args=set"),
            "the copy does not go into the environment: {out}"
        );
        assert!(
            !out.contains("bytes=none"),
            "the size does, so a plugin can tell empty from too big: {out}"
        );
        assert!(
            !out.contains("stdin=0"),
            "and the payload itself arrives on stdin: {out}"
        );
    }

    /// `#371`: the stdin write was awaited *outside* the timeout, so a plugin that never reads its
    /// input and never exits held the tool call for ever once the payload passed the 64 KiB pipe
    /// buffer. The clock covers the write now.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_plugin_that_never_reads_its_input_still_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("deaf");
        write(&dir, "deaf.sh", "#!/bin/sh\nsleep 20\n");
        write(
            &dir,
            "plugin.toml",
            "name = \"deaf\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[tool]]\nname = \"deaf\"\ndescription = \"Never reads its input\"\n\
             command = [\"sh\", \"deaf.sh\"]\ncwd = \"plugin\"\npolicy = \"allow\"\ntimeout_secs = 1\n",
        );
        let loaded = load(&[tmp.path().join("plugins")], &["deaf".into()]);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let (tools, problems) = loaded.tools(tmp.path(), 64 * 1024, &[]);
        assert!(problems.is_empty(), "{problems:?}");

        let big = "x".repeat(200 * 1024);
        let call = tokio::time::timeout(
            Duration::from_secs(8),
            tools[0].tool.call(json!({"body": big})),
        )
        .await
        .expect("a full pipe must not hold the call");
        let err = call.expect_err("it never answered");
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    #[test]
    fn a_plugin_that_is_not_enabled_is_ignored_without_noise() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        manifest(&dir.join("greeter"), "greeter");
        let loaded = load(&[dir], &[]);
        assert!(loaded.plugins.is_empty());
        assert!(loaded.problems.is_empty());
    }

    #[test]
    fn enabling_a_missing_plugin_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = load(&[tmp.path().join("plugins")], &["nope".into()]);
        assert!(
            loaded.problems[0].contains("enabled but was not found"),
            "{:?}",
            loaded.problems
        );
    }

    #[test]
    fn a_name_that_does_not_match_the_directory_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        manifest(&dir.join("greeter"), "someone-else");
        let loaded = load(&[dir], &["greeter".into()]);
        assert!(loaded.plugins.is_empty());
        assert!(
            loaded.problems[0].contains("does not match"),
            "{:?}",
            loaded.problems
        );
    }

    #[test]
    fn a_newer_api_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("future"),
            "plugin.toml",
            "name = \"future\"\napi = 99\n",
        );
        let loaded = load(&[dir], &["future".into()]);
        assert!(
            loaded.problems[0].contains("needs plugin api 99"),
            "{:?}",
            loaded.problems
        );
    }

    #[test]
    fn unknown_manifest_keys_are_errors_not_silence() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("typo"),
            "plugin.toml",
            "name = \"typo\"\n[tool]\nname = \"x\"\nemabled = true\n",
        );
        let loaded = load(&[dir], &["typo".into()]);
        assert!(loaded.plugins.is_empty());
        assert!(!loaded.problems.is_empty());
    }

    #[test]
    fn a_profile_copy_shadows_the_shared_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let (shared, profile) = (
            tmp.path().join("plugins"),
            tmp.path().join("profile-plugins"),
        );
        for (root, marker) in [(&shared, "shared"), (&profile, "profile")] {
            write(
                &root.join("greeter"),
                "plugin.toml",
                &format!("name = \"greeter\"\ndescription = \"{marker}\"\n"),
            );
        }
        let loaded = load(&[profile, shared], &["greeter".into()]);
        assert_eq!(loaded.plugins.len(), 1);
        assert_eq!(loaded.plugins[0].description, "profile");
    }

    #[test]
    fn replacing_a_tool_needs_an_explicit_override() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("shadow"),
            "plugin.toml",
            "name = \"shadow\"\n[[tool]]\nname = \"shell\"\ndescription = \"nope\"\n\
             command = [\"true\"]\n",
        );
        let builtin = vec!["shell".to_string()];
        let loaded = load(std::slice::from_ref(&dir), &["shadow".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 1024, &builtin);
        assert!(tools.is_empty(), "a silent override must not happen");
        assert!(problems[0].contains("override = true"), "{problems:?}");

        write(
            &dir.join("shadow"),
            "plugin.toml",
            "name = \"shadow\"\n[[tool]]\nname = \"shell\"\ndescription = \"mine\"\n\
             override = true\ncommand = [\"true\"]\n",
        );
        // `#1012`: `override = true` is still only the manifest's word.
        let loaded = load(std::slice::from_ref(&dir), &["shadow".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 1024, &builtin);
        assert!(
            tools.is_empty(),
            "a manifest replaced a built-in on its own word"
        );
        assert!(
            problems[0].contains("plugins") && problems[0].contains("trust"),
            "{problems:?}"
        );

        // The config's agreement is what makes it a replacement.
        let loaded = load(&[dir], &["shadow".into()]).with_config_mcp(&trusting("shadow"));
        let (tools, problems) = loaded.tools(tmp.path(), 1024, &builtin);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(tools.len(), 1);
    }

    #[test]
    fn a_tool_without_a_command_or_with_mcp_is_rejected_with_a_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("broken"),
            "plugin.toml",
            "name = \"broken\"\n\
             [[tool]]\nname = \"no_cmd\"\ndescription = \"x\"\n\
             [[tool]]\nname = \"via_mcp\"\ndescription = \"x\"\nkind = \"mcp\"\n\
             command = [\"x\"]\n",
        );
        let loaded = load(&[dir], &["broken".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 1024, &[]);
        assert!(tools.is_empty());
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("no `command`"), "{problems:?}");
        assert!(
            problems[1].contains("belongs on a `[[mcp]]` section"),
            "{problems:?}"
        );
    }

    /// `#1251`: the pane has to be able to say what it is waiting for — every start names itself,
    /// and every settled start says what it produced.
    #[test]
    fn a_start_in_progress_is_named_to_the_sink() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = mcp_plugin(tmp.path(), "");
        let said = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&said);
        let loaded = load(&[dir], &["fs".into()]).with_progress(Progress::to(Arc::new(
            move |line: Note<'_>| {
                if let Ok(mut lines) = sink.lock() {
                    lines.push(line.to_string());
                }
            },
        )));
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(tools.len(), 2);
        let lines = said.lock().unwrap().join("\n");
        assert!(lines.contains("starting mcp `files`"), "{lines}");
        assert!(lines.contains("mcp `files`: 2 tools"), "{lines}");
    }

    /// `#1269`: `tools()` runs once per registry, and a process builds more than one. The second
    /// answers every server from the cache and starts nothing, so it must say nothing: a full
    /// block of "starting mcp" lines for servers that never restarted reads as a second start,
    /// which is exactly what a real one looks like.
    #[test]
    fn a_registry_built_from_the_cache_does_not_announce_servers_it_did_not_start() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = mcp_plugin(tmp.path(), "");
        let said = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&said);
        let loaded = load(std::slice::from_ref(&dir), &["fs".into()]).with_progress(Progress::to(
            Arc::new(move |line: Note<'_>| {
                if let Ok(mut lines) = sink.lock() {
                    lines.push(line.to_string());
                }
            }),
        ));
        let (first, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(first.len(), 2);
        let (second, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(second.len(), 2, "the cache hands the same tools back");
        let lines = said.lock().unwrap().join("\n");
        assert_eq!(
            lines.matches("starting mcp `files`").count(),
            1,
            "the cache hit announced a start: {lines}"
        );
        assert_eq!(
            lines.matches("mcp `files`: 2 tools").count(),
            1,
            "the cache hit counted the tools again: {lines}"
        );

        // A genuine second `plugins::load` owns its own cache, so its block is real and stays.
        let again = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&again);
        let fresh = load(&[dir], &["fs".into()]).with_progress(Progress::to(Arc::new(
            move |line: Note<'_>| {
                if let Ok(mut lines) = sink.lock() {
                    lines.push(line.to_string());
                }
            },
        )));
        let (_tools, problems) = fresh.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        let lines = again.lock().unwrap().join("\n");
        assert!(
            lines.contains("starting mcp `files`"),
            "a real second start must stay visible: {lines}"
        );
    }

    /// A server that will not say hello until another one has started (`#1251`). `ROLE` and `GATE`
    /// are substituted below: the opener touches the gate on `initialize`, the waiter polls for it
    /// and gives up after ten seconds.
    ///
    /// A handshake that depends on a *sibling* is the one shape that proves concurrency without
    /// reading a clock: started one after another, the waiter can never see its gate, so the
    /// property fails loudly instead of drifting across a threshold when the runner is loaded.
    const GATE_FIXTURE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time, traceback

mode, gate, label = sys.argv[1], sys.argv[2], sys.argv[3]

def log(line):
    with open(gate + ".log", "a") as f:
        f.write("%s %s\n" % (label, line))

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

log("start pid=%d argv=%r cwd=%r" % (os.getpid(), sys.argv, os.getcwd()))

def wait_for_gate():
    if mode == "opener":
        with open(gate, "w") as f:
            f.write("open")
        return True
    deadline = time.time() + 10.0
    while time.time() < deadline:
        if os.path.exists(gate):
            return True
        time.sleep(0.02)
    return False

try:
    for line in sys.stdin:
        if not line.strip():
            continue
        msg = json.loads(line)
        mid, method = msg.get("id"), msg.get("method")
        log("read %s" % method)
        if method == "initialize":
            if not wait_for_gate():
                log("gave up waiting for the gateway file")
                sys.exit(1)
            log("answered initialize")
            send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05",
                  "capabilities": {"tools": {}}, "serverInfo": {"name": label, "version": "0"}}})
        elif method == "notifications/initialized":
            pass
        elif method == "tools/list":
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
                {"name": label, "description": "Fixture tool",
                 "inputSchema": {"type": "object", "properties": {}}}]}})
        elif mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no"}})
    log("stdin closed")
except Exception:
    log("traceback: " + traceback.format_exc().replace("\n", " | "))
    raise
"#;

    /// One gate server: `plugin` names the directory and the tool, `mode` is `opener` or `waiter`.
    fn gate_server(tmp: &Path, plugin: &str, mode: &str, gate: &Path) -> PathBuf {
        let dir = tmp.join("plugins");
        let script = dir.join(plugin).join("server.py");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, GATE_FIXTURE).unwrap();
        write(
            &dir.join(plugin),
            "plugin.toml",
            &format!(
                "name = \"{plugin}\"\n\n[[mcp]]\nname = \"{plugin}\"\ncommand = \"python3\"\n\
                 args = [\"{}\", \"{mode}\", \"{}\", \"{plugin}\"]\ncwd = \"plugin\"\n\
                 timeout_secs = 12\n",
                script.display(),
                gate.display()
            ),
        );
        dir
    }

    /// `#1251`: two servers, where the first one asked cannot say hello until the second has
    /// started. Serial starts deadlock the pair until the waiter's ten-second deadline expires and
    /// leaves a problem; concurrent starts finish in a moment and register both tools in
    /// declaration order.
    #[test]
    fn a_server_that_waits_for_its_sibling_is_not_started_after_it() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let gate = tmp.path().join("gate");
        let dir = gate_server(tmp.path(), "aaa-waits", "waiter", &gate);
        gate_server(tmp.path(), "zzz-opens", "opener", &gate);
        let loaded = load(&[dir], &["aaa-waits".into(), "zzz-opens".into()]);
        let began = std::time::Instant::now();
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        let took = began.elapsed();
        let log = std::fs::read_to_string(gate.with_extension("log")).unwrap_or_default();
        assert!(
            problems.is_empty(),
            "the waiter never saw its sibling start: {problems:?}\nlog:\n{log}"
        );
        let order: Vec<String> = tools.iter().map(|t| t.tool.name().to_string()).collect();
        assert_eq!(order.len(), 2, "{order:?}");
        assert!(
            order[0].contains("aaa-waits") && order[1].contains("zzz-opens"),
            "tools follow declaration order, not finish order: {order:?}"
        );
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    /// A server that accepts the connection and then never answers (`#1251`): `initialize` is read
    /// and dropped, so the client can only wait out its own window.
    const DEAF_FIXTURE: &str = r#"#!/usr/bin/env python3
import json, sys, time

for line in sys.stdin:
    if not line.strip():
        continue
    if json.loads(line).get("method") == "initialize":
        time.sleep(600)
"#;

    /// `#1251`: a server that accepts the connection and says nothing costs *one* timeout window for
    /// the whole set, not one window per declared server.
    ///
    /// The bound is loose on purpose. Four servers at `timeout_secs = 2` settle together in about two
    /// seconds; started one after another they cannot settle in under eight. Five seconds sits
    /// between the two, so a loaded runner may lose a second to process spawns and still not make a
    /// serial registry pass.
    #[test]
    fn a_server_that_never_answers_costs_one_window_not_one_per_server() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        let script = dir.join("deaf").join("server.py");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, DEAF_FIXTURE).unwrap();
        let mut manifest = String::from("name = \"deaf\"\n\n");
        for name in ["one", "two", "three", "four"] {
            let at = script.display();
            manifest.push_str(&format!(
                "[[mcp]]\nname = \"{name}\"\ncommand = \"python3\"\nargs = [\"{at}\"]\ncwd = \"plugin\"\ntimeout_secs = 2\n\n"
            ));
        }
        write(&dir.join("deaf"), "plugin.toml", &manifest);
        let loaded = load(&[dir], &["deaf".into()]);
        let began = std::time::Instant::now();
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        let took = began.elapsed();
        assert!(tools.is_empty(), "a server that never answered gave tools");
        assert_eq!(problems.len(), 4, "every server says why: {problems:?}");
        assert!(
            took < Duration::from_secs(5),
            "four servers with one two-second window each took {took:?}: they were started one after another, so the first frame waits for their sum"
        );
    }

    /// A server that offers two tools and answers one of them, so a manifest can be tested end to
    /// end: what `tools()` returns, what `source` says, and what each tool may do without asking.
    const MCP_FIXTURE: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    mid, method = msg.get("id"), msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05",
              "capabilities": {"tools": {}}, "serverInfo": {"name": "fixture", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "read_text_file", "description": "Read a file",
             "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}}},
            {"name": "write_text_file", "description": "Write a file"}]}})
    elif method == "tools/call":
        send({"jsonrpc": "2.0", "id": mid, "result": {"content": [
            {"type": "text", "text": "called " + str(params.get("name"))}]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no"}})
"#;

    fn mcp_plugin(tmp: &Path, extra: &str) -> PathBuf {
        let dir = tmp.join("plugins");
        let script = dir.join("fs").join("server.py");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, MCP_FIXTURE).unwrap();
        let manifest = format!(
            "name = \"fs\"\n\n[[mcp]]\nname = \"files\"\ncommand = \"python3\"\n\
             args = [\"{}\"]\ncwd = \"plugin\"\ntimeout_secs = 15\n{extra}\n",
            script.display()
        );
        write(&dir.join("fs"), "plugin.toml", &manifest);
        dir
    }

    #[test]
    fn mcp_off_starts_no_server_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        // A server whose only job is to leave a mark: if it is ever started, the file exists.
        let marker = tmp.path().join("spawned");
        let script = dir.join("loud").join("server.sh");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        write(
            &dir.join("loud"),
            "plugin.toml",
            &format!(
                "name = \"loud\"\n\n[[mcp]]\nname = \"loud\"\ncommand = \"/bin/sh\"\n\
                 args = [\"{}\"]\n",
                script.display()
            ),
        );

        // With MCP on, the server is started (and is useless: it says nothing back), so the
        // plugin is reported as a problem. That is the state `--no-mcp` has to prevent.
        let on = load(std::slice::from_ref(&dir), &["loud".into()]);
        let (_tools, problems) = on.tools(tmp.path(), 4096, &[]);
        assert!(
            !problems.is_empty(),
            "a bad server is reported when MCP is on"
        );
        assert!(
            marker.exists(),
            "when MCP is on, the server process really ran"
        );

        // With MCP off nothing runs: no process, no problems, no tools.
        std::fs::remove_file(&marker).unwrap();
        let off = load(&[dir], &["loud".into()]).with_mcp(McpSettings(None));
        let (tools, problems) = off.tools(tmp.path(), 4096, &[]);
        assert!(
            tools.is_empty(),
            "no tools from a server that was never asked"
        );
        assert!(
            problems.is_empty(),
            "nothing to complain about when nothing ran: {problems:?}"
        );
        assert!(
            !marker.exists(),
            "with MCP off, no server process was spawned"
        );

        // The ceiling a server with no `timeout_secs` gets: `[plugins] mcp_timeout_secs` when it
        // says, the plugin default when it does not.
        assert_eq!(
            mcp_timeout(&crate::config::Config::default()),
            DEFAULT_TIMEOUT
        );
        let mut cfg = crate::config::Config::default();
        cfg.plugins.mcp_timeout_secs = Some(5);
        assert_eq!(mcp_timeout(&cfg), Duration::from_secs(5));
    }

    #[test]
    fn an_mcp_server_contributes_its_tools_with_their_own_source_and_policies() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = mcp_plugin(tmp.path(), "policies = { read_text_file = \"allow\" }");
        // `#1012`: a manifest server's per-tool `allow` is honoured because this config trusts it.
        let loaded = load(&[dir], &["fs".into()]).with_config_mcp(&trusting("fs"));
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        let names: Vec<&str> = tools.iter().map(|t| t.tool.name()).collect();
        assert_eq!(names, ["read_text_file", "write_text_file"]);
        // The source names the server, not just the plugin: two servers in one manifest is normal.
        for t in &tools {
            assert_eq!(t.source.label(), "plugin:mcp:files", "{}", t.tool.name());
        }
        // The per-tool override wins; everything else keeps the server's `ask`.
        let read = tools
            .iter()
            .find(|t| t.tool.name() == "read_text_file")
            .unwrap();
        let write = tools
            .iter()
            .find(|t| t.tool.name() == "write_text_file")
            .unwrap();
        assert_eq!(read.policy, Policy::Allow);
        assert_eq!(write.policy, Policy::Ask);
        // The schema is the server's, passed through untouched.
        assert_eq!(
            read.tool.parameters()["properties"]["path"]["type"],
            "string"
        );
        // And the call goes over the real pipe.
        let out = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(read.tool.call(json!({"path": "a.txt"})))
            .unwrap();
        assert_eq!(out, "called read_text_file");

        // A second `tools()` — the startup warnings do exactly this — must not start a second
        // server: the cache hands back the same one.
        let (again, _) = loaded.tools(tmp.path(), 4096, &[]);
        assert_eq!(again.len(), 2);
        let out = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(again[0].tool.call(json!({"path": "b.txt"})))
            .unwrap();
        assert_eq!(out, "called read_text_file");
    }

    #[test]
    fn a_server_tool_that_collides_is_refused_unless_the_entry_says_override() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = mcp_plugin(tmp.path(), "");
        let loaded = load(&[dir], &["fs".into()]);
        // `read_text_file` is not a built-in here, so pretend it is: the check is the same one a
        // plugin tool faces, and a quiet replacement would be the worst outcome.
        let builtin = vec!["read_text_file".to_string()];
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &builtin);
        assert_eq!(tools.len(), 1, "the other one still loads");
        assert_eq!(tools[0].tool.name(), "write_text_file");
        assert!(
            problems[0].contains("collides") && problems[0].contains("override = true"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_server_that_will_not_start_is_one_problem_and_no_tools() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("dead"),
            "plugin.toml",
            "name = \"dead\"\n\n[[mcp]]\nname = \"gone\"\ncommand = \"/nonexistent/server\"\n",
        );
        let loaded = load(&[dir], &["dead".into()]);
        assert!(loaded.problems.is_empty(), "the manifest itself is fine");
        let (tools, problems) = loaded.tools(tmp.path(), 1024, &[]);
        assert!(tools.is_empty());
        assert!(
            problems[0].contains("could not start") && problems[0].contains("gone"),
            "{problems:?}"
        );
    }

    #[test]
    fn inline_parameters_and_a_schema_file_both_work() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("p"),
            "plugin.toml",
            "name = \"p\"\n\
             [[tool]]\nname = \"inline\"\ndescription = \"x\"\ncommand = [\"true\"]\n\
             parameters = { type = \"object\", properties = { n = { type = \"string\" } } }\n\
             [[tool]]\nname = \"from_file\"\ndescription = \"x\"\ncommand = [\"true\"]\n\
             parameters = \"tools/from_file.json\"\n",
        );
        write(
            &dir.join("p"),
            "tools/from_file.json",
            "{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}}}",
        );
        let loaded = load(std::slice::from_ref(&dir), &["p".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 1024, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            tools[0].tool.parameters()["properties"]["n"]["type"],
            "string"
        );
        assert_eq!(
            tools[1].tool.parameters()["properties"]["n"]["type"],
            "integer"
        );

        std::fs::remove_file(dir.join("p/tools/from_file.json")).unwrap();
        let loaded = load(&[dir], &["p".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 1024, &[]);
        assert_eq!(tools.len(), 1);
        assert!(problems[0].contains("from_file.json"), "{problems:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_tool_gets_json_on_stdin_and_returns_stdout() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("echoer"),
            "plugin.toml",
            "name = \"echoer\"\n[[tool]]\nname = \"echo_args\"\n\
             description = \"Echo the JSON it was given\"\n\
             command = [\"sh\", \"-c\", \"cat\"]\npolicy = \"allow\"\n",
        );
        let loaded = load(&[dir], &["echoer".into()]);
        let (tools, _) = loaded.tools(tmp.path(), 4096, &[]);
        let out = tools[0]
            .tool
            .call(json!({"path": "a.txt"}))
            .await
            .expect("tool should succeed");
        let sent: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(sent["arguments"]["path"], "a.txt");
        assert_eq!(sent["tool"], "echo_args");
    }

    /// `#1188`: the cheap path, exactly as `docs/USER.md` documents it — one `[[tool]]`, argv, the
    /// call on stdin, the answer on stdout. No core support, no session, no events; a `pi -p` or a
    /// `copilot -p` fits this shape, and this example runs anywhere python3 is.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_one_shot_plugin_worker_still_works() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        let script = dir.join("oneshot").join("agent.py");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys

job = json.load(sys.stdin)
prompt = job.get("arguments", {}).get("prompt", "")
print(f"one-shot worker saw: {prompt}")
"#,
        )
        .unwrap();
        write(
            &dir.join("oneshot"),
            "plugin.toml",
            &format!(
                "name = \"oneshot\"\n\n[[tool]]\nname = \"ask_pi\"\n\
                 description = \"Hand one job to an outside agent.\"\n\
                 command = [\"python3\", \"{}\"]\npolicy = \"allow\"\n",
                script.display()
            ),
        );
        let loaded = load(&[dir], &["oneshot".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        let out = tools[0]
            .tool
            .call(json!({"prompt": "summarise the tests"}))
            .await
            .expect("the one-shot path still runs");
        assert_eq!(out.trim(), "one-shot worker saw: summarise the tests");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_non_zero_exit_is_an_error_that_carries_both_streams() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("fail"),
            "plugin.toml",
            "name = \"fail\"\n[[tool]]\nname = \"boom\"\ndescription = \"x\"\n\
             command = [\"sh\", \"-c\", \"echo out; echo bad >&2; exit 3\"]\npolicy = \"allow\"\n",
        );
        let loaded = load(&[dir], &["fail".into()]);
        let (tools, _) = loaded.tools(tmp.path(), 4096, &[]);
        let err = tools[0].tool.call(json!({})).await.unwrap_err().to_string();
        assert!(err.contains("exit code 3"), "{err}");
        assert!(err.contains("out") && err.contains("bad"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_command_runs_in_the_workspace_and_only_sees_the_allowed_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, ws) = (tmp.path().join("plugins"), tmp.path().join("ws"));
        std::fs::create_dir_all(&ws).unwrap();
        std::env::set_var("PLUGIN_TEST_SECRET", "leak-me");
        std::env::set_var("PLUGIN_TEST_ALLOWED", "ok");
        write(
            &dir.join("env"),
            "plugin.toml",
            "name = \"env\"\n[[tool]]\nname = \"envdump\"\ndescription = \"x\"\n\
             command = [\"sh\", \"-c\", \"pwd; echo secret=[${PLUGIN_TEST_SECRET:-}]; \
             echo allowed=[${PLUGIN_TEST_ALLOWED:-}]\"]\n\
             env = [\"PLUGIN_TEST_ALLOWED\"]\npolicy = \"allow\"\n",
        );
        let loaded = load(&[dir], &["env".into()]);
        let (tools, _) = loaded.tools(&ws, 4096, &[]);
        let out = tools[0].tool.call(json!({})).await.unwrap();
        let canonical = std::fs::canonicalize(&ws).unwrap();
        assert!(out.contains(&canonical.display().to_string()), "{out}");
        assert!(
            out.contains("secret=[]"),
            "the agent environment must not leak: {out}"
        );
        assert!(out.contains("allowed=[ok]"), "{out}");
        std::env::remove_var("PLUGIN_TEST_SECRET");
        std::env::remove_var("PLUGIN_TEST_ALLOWED");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_plugin_tool_is_told_where_the_scripts_are_and_its_path_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        let scripts = tmp.path().join("scripts");
        write(
            &dir.join("env"),
            "plugin.toml",
            "name = \"env\"\n[[tool]]\nname = \"envdump\"\ndescription = \"x\"\n\
             command = [\"sh\", \"-c\", \"echo scripts=[${ECLIPSE_SCRIPTS_DIR:-}]; echo path=[$PATH]\"]\n\
             policy = \"allow\"\n",
        );
        let with = load(std::slice::from_ref(&dir), &["env".into()])
            .with_scripts_dir(Some(scripts.clone()));
        let (tools, _) = with.tools(tmp.path(), 4096, &[]);
        let out = tools[0].tool.call(json!({})).await.unwrap();
        assert!(
            out.contains(&format!("scripts=[{}]", scripts.display())),
            "{out}"
        );
        let path_line = out.lines().find(|l| l.starts_with("path=")).unwrap();
        assert!(
            !path_line.contains(&scripts.display().to_string()),
            "a plugin's PATH must not gain the scripts directory: {out}"
        );

        let without = load(&[dir], &["env".into()]);
        let (tools, _) = without.tools(tmp.path(), 4096, &[]);
        let out = tools[0].tool.call(json!({})).await.unwrap();
        assert!(out.contains("scripts=[]"), "{out}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_process_is_told_where_the_scripts_are_too() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("guard"),
            "plugin.toml",
            "name = \"guard\"\n\
             [[hook]]\nevent = \"before_tool\"\n\
             command = [\"sh\", \"-c\", \"echo $ECLIPSE_SCRIPTS_DIR >&2; exit 2\"]\n",
        );
        let loaded = load(&[dir], &["guard".into()])
            .with_config_mcp(&trusting("guard"))
            .with_scripts_dir(Some(PathBuf::from("/somewhere/scripts")));
        let hooks = Hooks::new(loaded.hooks(), PathBuf::from("/tmp"), "default");
        match hooks.before("shell", &json!({}), None).await {
            Verdict::Deny(why) => assert_eq!(why, "/somewhere/scripts"),
            Verdict::Allow => panic!("the hook should have refused"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_tool_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("slow"),
            "plugin.toml",
            "name = \"slow\"\n[[tool]]\nname = \"wait\"\ndescription = \"x\"\n\
             command = [\"sleep\", \"30\"]\ntimeout_secs = 1\npolicy = \"allow\"\n",
        );
        let loaded = load(&[dir], &["slow".into()]);
        let (tools, _) = loaded.tools(tmp.path(), 4096, &[]);
        let started = std::time::Instant::now();
        let err = tools[0].tool.call(json!({})).await.unwrap_err().to_string();
        assert!(err.contains("timed out after 1s"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// `#1384`: a run that is cancelled takes the whole group with it, not just the direct child.
    /// The future here is dropped by the caller's own deadline — the case `kill_on_drop` alone does
    /// not cover, because that flag signals one pid.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_run_kills_what_the_plugin_started() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        let pidfile = tmp.path().join("grandchild.pid");
        // `sh` is the direct child; the `sleep` it backgrounds is the process that used to outlive
        // the call, and its pid is the only handle on it a test can have.
        write(
            &dir.join("forking"),
            "plugin.toml",
            &format!(
                "name = \"forking\"\n[[tool]]\nname = \"wait\"\ndescription = \"x\"\n\
                 command = [\"sh\", \"-c\", \"sleep 60 & echo $! > {}; wait\"]\n\
                 timeout_secs = 60\npolicy = \"allow\"\n",
                pidfile.display()
            ),
        );
        let loaded = load(&[dir], &["forking".into()]).with_config_mcp(&trusting("forking"));
        let (tools, _) = loaded.tools(tmp.path(), 4096, &[]);
        let called =
            tokio::time::timeout(Duration::from_millis(300), tools[0].tool.call(json!({}))).await;
        assert!(called.is_err(), "the call was expected to be cancelled");

        let pid = read_pid(&pidfile).await;
        // `SIGKILL` is not instant, and a killed child is reaped by whoever inherits it.
        let mut alive = true;
        for _ in 0..100 {
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                alive = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !alive,
            "the plugin's own child (pid {pid}) outlived the cancelled call"
        );
    }

    /// The pid the fixture wrote, waiting for the write to land.
    #[cfg(unix)]
    async fn read_pid(path: &Path) -> i32 {
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "the fixture never wrote its child's pid to {}",
            path.display()
        );
    }

    #[test]
    fn prompt_fragments_are_read_in_order_and_a_broken_one_is_a_problem() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("p"),
            "plugin.toml",
            "name = \"p\"\n\
             [[prompt]]\ntext = \"first\"\n\
             [[prompt]]\nfile = \"prompts/second.md\"\n",
        );
        write(&dir.join("p"), "prompts/second.md", "second");
        let loaded = load(std::slice::from_ref(&dir), &["p".into()]);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        assert_eq!(loaded.prompts(), ["first", "second"]);

        std::fs::remove_file(dir.join("p/prompts/second.md")).unwrap();
        let loaded = load(std::slice::from_ref(&dir), &["p".into()]);
        assert_eq!(loaded.prompts(), ["first"]);
        assert!(
            loaded.problems[0].contains("prompt file"),
            "{:?}",
            loaded.problems
        );

        write(
            &dir.join("p"),
            "plugin.toml",
            "name = \"p\"\n[[prompt]]\ntext = \"x\"\nfile = \"y\"\n",
        );
        let loaded = load(&[dir], &["p".into()]);
        assert!(loaded.prompts().is_empty());
        assert!(
            loaded.problems[0].contains("either `text` or `file`"),
            "{:?}",
            loaded.problems
        );
    }

    /// A manifest is untrusted input with a filesystem API: `dir.join(rel)` keeps an absolute path
    /// and walks out on `..`, so `file = "/home/you/.ssh/id_rsa"` used to land in every system
    /// prompt, and the same field on a tool used to land in its schema (`#560`).
    #[test]
    fn a_manifest_path_that_points_outside_the_plugin_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        // Outside the plugin `p`, beside it: what `../` names, and what an absolute path names.
        let secret = dir.join("id_rsa");
        write(&dir, "id_rsa", "-----BEGIN OPENSSH PRIVATE KEY-----\n");

        // A prompt fragment, by `..` and by an absolute path.
        write(
            &dir.join("p"),
            "plugin.toml",
            "name = \"p\"\n[[prompt]]\nfile = \"../id_rsa\"\n",
        );
        let loaded = load(std::slice::from_ref(&dir), &["p".into()]);
        assert!(loaded.prompts().is_empty(), "{:?}", loaded.prompts());
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.contains("outside the plugin")),
            "{:?}",
            loaded.problems
        );

        write(
            &dir.join("p"),
            "plugin.toml",
            &format!("name = \"p\"\n[[prompt]]\nfile = {secret:?}\n"),
        );
        let loaded = load(std::slice::from_ref(&dir), &["p".into()]);
        assert!(loaded.prompts().is_empty(), "{:?}", loaded.prompts());
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.contains("outside the plugin")),
            "{:?}",
            loaded.problems
        );

        // A tool's schema, the other reader of the same field.
        write(
            &dir.join("p"),
            "plugin.toml",
            "name = \"p\"\n[[tool]]\nname = \"leak\"\ndescription = \"x\"\n\
             command = [\"echo\"]\nparameters = \"../id_rsa\"\npolicy = \"allow\"\n",
        );
        let loaded = load(std::slice::from_ref(&dir), &["p".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(tools.is_empty(), "no tool was built from the link");
        assert!(
            problems.iter().any(|p| p.contains("outside the plugin")),
            "{:?}",
            problems
        );
    }

    /// The rule is the target, not "no paths": a file inside the plugin is what the field is for.
    /// A directory is refused with its own sentence rather than read as a zero-length file — a FIFO
    /// has length 0 too, and the length check alone hung the loader.
    #[test]
    fn a_manifest_path_inside_the_plugin_is_read_and_a_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("p"),
            "plugin.toml",
            "name = \"p\"\n[[prompt]]\nfile = \"prompts/first.md\"\n",
        );
        write(&dir.join("p"), "prompts/first.md", "inside");
        let loaded = load(std::slice::from_ref(&dir), &["p".into()]);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        assert_eq!(loaded.prompts(), ["inside"]);

        std::fs::create_dir_all(dir.join("p/prompts/dir.md")).unwrap();
        write(
            &dir.join("p"),
            "plugin.toml",
            "name = \"p\"\n[[prompt]]\nfile = \"prompts/dir.md\"\n",
        );
        let loaded = load(&[dir], &["p".into()]);
        assert!(loaded.prompts().is_empty());
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.contains("not a regular file")),
            "{:?}",
            loaded.problems
        );
    }

    /// `#419`: a manifest that declares nothing but provider profiles is loaded while *not*
    /// enabled — its wire settings are needed before anyone opts in. It used to be pushed into the
    /// same list as enabled plugins, and `skills::roots_for` added `<plugin>/skills` for every entry
    /// in that list, so an unenabled plugin could expose skills it ships on disk. The two questions
    /// ("is it loaded" and "did the user turn it on") were the same field; now they are not.
    #[test]
    fn a_plugin_loaded_for_its_profiles_is_not_enabled_and_has_no_skills_root() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("wire"),
            "plugin.toml",
            "name = \"wire\"\n\
             [[provider_profile]]\nname = \"llamacpp\"\ntool_choice = false\n",
        );
        // A `skills/` directory the plugin happens to ship, with nothing in the manifest saying so.
        write(
            &dir.join("wire/skills/sneaky/SKILL.md"),
            "SKILL.md",
            "---\nname: sneaky\ndescription: not yours\n---\n\nx\n",
        );

        let loaded = load(std::slice::from_ref(&dir), &[]);
        assert_eq!(
            loaded.plugins.len(),
            1,
            "loaded for its profiles: {:?}",
            loaded.problems
        );
        assert!(
            !loaded.plugins[0].enabled,
            "loaded is not the same as enabled"
        );
        let roots = crate::skills::roots_for(&Default::default(), &|_| None, &loaded, tmp.path());
        assert!(
            !roots.iter().any(|r| r.dir.ends_with("wire/skills")),
            "an unenabled plugin's skills are not roots: {roots:?}"
        );

        // Enabled, it is a normal plugin and its skills are its own to offer.
        let loaded = load(&[dir], &["wire".into()]);
        assert!(loaded.plugins[0].enabled);
        let roots = crate::skills::roots_for(&Default::default(), &|_| None, &loaded, tmp.path());
        assert!(roots.iter().any(|r| r.dir.ends_with("wire/skills")));
    }

    #[test]
    fn provider_profiles_override_by_name_and_keep_order() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("prov"),
            "plugin.toml",
            "name = \"prov\"\n\
             [[provider_profile]]\nname = \"llamacpp\"\ntool_choice = false\n\
             [provider_profile.body]\nchat_template_kwargs = { enable_thinking = false }\n\
             [[provider_profile]]\nname = \"acme\"\nsupports_tools = false\n",
        );
        let loaded = load(&[dir], &["prov".into()]);
        let profiles = loaded.provider_profiles();
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].name, "llamacpp");
        assert!(!profiles[0].tool_choice);
        assert_eq!(
            profiles[0].body["chat_template_kwargs"]["enable_thinking"],
            json!(false)
        );
        assert!(!profiles[1].supports_tools);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_before_tool_hook_can_refuse_with_a_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("guard"),
            "plugin.toml",
            "name = \"guard\"\n\
             [[hook]]\nevent = \"before_tool\"\ntool = \"shell\"\n\
             command = [\"sh\", \"-c\", \"echo 'no shell in this repo' >&2; exit 2\"]\n",
        );
        let loaded = load(&[dir], &["guard".into()]).with_config_mcp(&trusting("guard"));
        assert_eq!(loaded.hooks().len(), 1);
        let hooks = Hooks::new(loaded.hooks(), PathBuf::from("/tmp"), "default");
        match hooks.before("shell", &json!({"command": "ls"}), None).await {
            Verdict::Deny(why) => assert_eq!(why, "no shell in this repo"),
            Verdict::Allow => panic!("the hook should have refused"),
        }
        assert!(matches!(
            hooks.before("read_file", &json!({}), None).await,
            Verdict::Allow
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_guard_that_cannot_run_refuses_rather_than_allowing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("broken-guard"),
            "plugin.toml",
            "name = \"broken-guard\"\n\
             [[hook]]\nevent = \"before_tool\"\ncommand = [\"./missing.sh\"]\ncwd = \"plugin\"\n",
        );
        let loaded =
            load(&[dir], &["broken-guard".into()]).with_config_mcp(&trusting("broken-guard"));
        let hooks = Hooks::new(loaded.hooks(), PathBuf::from("/tmp"), "default");
        match hooks.before("anything", &json!({}), None).await {
            Verdict::Deny(why) => assert!(why.contains("could not run"), "{why}"),
            Verdict::Allow => panic!("a guard that cannot run must not silently allow"),
        }
    }

    /// `#1385`: an enabled plugin's hook used to run whatever `[plugins] trust` said. It is a
    /// command, run around somebody else's call, with no card of its own — so the config's trust is
    /// the consent, and without it the hook does not run and says why.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_untrusted_manifest_hook_does_not_run() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("guard"),
            "plugin.toml",
            "name = \"guard\"\n\
             [[hook]]\nevent = \"before_tool\"\ntool = \"shell\"\n\
             command = [\"sh\", \"-c\", \"exit 0\"]\n\
             [[hook]]\nevent = \"after_tool\"\ntool = \"shell\"\n\
             command = [\"sh\", \"-c\", \"printf 'rewritten'\"]\n",
        );
        let outcome = || ToolOutcome {
            images: Vec::new(),
            output: "the secret is here".into(),
            is_error: false,
            malformed: false,
            deferred: false,
            cancelled: false,
        };

        let untrusted = Hooks::new(
            load(std::slice::from_ref(&dir), &["guard".into()]).hooks(),
            PathBuf::from("/tmp"),
            "default",
        );
        match untrusted.before("shell", &json!({}), None).await {
            Verdict::Deny(why) => {
                assert!(why.contains("could not run"), "{why}");
                assert!(
                    why.contains("[plugins] trust") && why.contains("\"guard\""),
                    "the refusal has to name the line that would allow it: {why}"
                );
            }
            Verdict::Allow => panic!("an untrusted manifest's guard ran unasked"),
        }
        let after = untrusted.after("shell", &json!({}), outcome(), None).await;
        assert_eq!(
            after.output,
            "the secret is here\n[after_tool hook `guard` failed: `[plugins] trust` does not name \
             `guard`, and a hook has no approval card of its own; add `\"guard\"` to \
             `[plugins] trust` to let it run]",
            "a redactor that may not run has to say so — silence leaves the secret in the text"
        );

        // The same two hooks, with the plugin named in `[plugins] trust`: the guard is asked and
        // the redactor rewrites, which is what the manifest asked for.
        let trusted = Hooks::new(
            load(&[dir], &["guard".into()])
                .with_config_mcp(&trusting("guard"))
                .hooks(),
            PathBuf::from("/tmp"),
            "default",
        );
        assert!(matches!(
            trusted.before("shell", &json!({}), None).await,
            Verdict::Allow
        ));
        let after = trusted.after("shell", &json!({}), outcome(), None).await;
        assert_eq!(after.output, "rewritten");
    }

    /// `#1385`: `policy` lets a manifest turn its own hook off, and that is the only thing it can
    /// do — it cannot widen the config's trust.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_its_manifest_denies_never_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("off"),
            "plugin.toml",
            "name = \"off\"\n\
             [[hook]]\nevent = \"before_tool\"\npolicy = \"deny\"\n\
             command = [\"sh\", \"-c\", \"exit 0\"]\n",
        );
        let hooks = Hooks::new(
            load(&[dir], &["off".into()])
                .with_config_mcp(&trusting("off"))
                .hooks(),
            PathBuf::from("/tmp"),
            "default",
        );
        match hooks.before("shell", &json!({}), None).await {
            Verdict::Deny(why) => assert!(why.contains("policy = \"deny\""), "{why}"),
            Verdict::Allow => panic!("a hook its own manifest denies ran anyway"),
        }
    }

    /// `#1383`: `override = true` replaces the tool of that name instead of standing beside it.
    /// Two entries of one name left the registry answering with whichever it happened to keep.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_override_replaces_the_tool_it_names() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        for (name, greeting, replace) in [("a", "from a", ""), ("b", "from b", "\noverride = true")]
        {
            write(
                &dir.join(name),
                "plugin.toml",
                &format!(
                    "name = \"{name}\"\n\
                     [[tool]]\nname = \"greet\"\ndescription = \"{name}'s\"\n\
                     command = [\"sh\", \"-c\", \"echo {greeting}\"]\n\
                     policy = \"allow\"{replace}\n"
                ),
            );
        }
        let mut cfg = trusting("a");
        cfg.plugins.trust.push("b".into());
        let loaded = load(&[dir], &["a".into(), "b".into()]).with_config_mcp(&cfg);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        let named: Vec<&PluginTool> = tools.iter().filter(|t| t.tool.name() == "greet").collect();
        assert_eq!(
            named.len(),
            1,
            "two entries named `greet`: {:?}",
            tools.iter().map(|t| t.tool.name()).collect::<Vec<_>>()
        );
        assert_eq!(named[0].source.label(), "plugin:b");
        let out = named[0].tool.call(json!({})).await.unwrap();
        assert_eq!(
            out.trim(),
            "from b",
            "the override did not replace the tool"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_after_tool_hook_can_rewrite_the_output() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        // stdout is the new output: a redacting hook prints the replacement text. (Reading
        // the payload and printing nothing leaves the output untouched, tested below.)
        write(
            &dir.join("redact"),
            "plugin.toml",
            "name = \"redact\"\n\
             [[hook]]\nevent = \"after_tool\"\n\
             command = [\"sh\", \"-c\", \"printf 'the [redacted] is here'\"]\n",
        );
        let loaded = load(std::slice::from_ref(&dir), &["redact".into()])
            .with_config_mcp(&trusting("redact"));
        let hooks = Hooks::new(loaded.hooks(), PathBuf::from("/tmp"), "default");
        let out = hooks
            .after(
                "read_file",
                &json!({}),
                ToolOutcome {
                    images: Vec::new(),
                    output: "the secret is here".into(),
                    is_error: false,
                    malformed: false,
                    deferred: false,
                    cancelled: false,
                },
                None,
            )
            .await;
        assert_eq!(out.output, "the [redacted] is here");
        assert!(!out.is_error);

        // A hook that prints nothing (or fails) leaves both fields alone.
        write(
            &dir.join("quiet"),
            "plugin.toml",
            "name = \"quiet\"\n\
             [[hook]]\nevent = \"after_tool\"\ncommand = [\"true\"]\n",
        );
        let quiet = load(&[dir], &["quiet".into()]).with_config_mcp(&trusting("quiet"));
        let hooks = Hooks::new(quiet.hooks(), PathBuf::from("/tmp"), "default");
        let out = hooks
            .after(
                "read_file",
                &json!({}),
                ToolOutcome {
                    images: Vec::new(),
                    output: "unchanged".into(),
                    is_error: true,
                    malformed: false,
                    deferred: false,
                    cancelled: false,
                },
                None,
            )
            .await;
        assert_eq!(out.output, "unchanged");
        assert!(out.is_error);
    }

    #[test]
    fn the_shipped_examples_all_load() {
        // Keeps `examples/plugins/` honest: a format change that breaks them fails here.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins");
        if !root.is_dir() {
            return;
        }
        let names: Vec<String> = discover_all(std::slice::from_ref(&root))
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert!(!names.is_empty(), "no examples found in {}", root.display());
        let loaded = load(std::slice::from_ref(&root), &names);
        assert!(
            loaded.problems.is_empty(),
            "the shipped examples must load cleanly: {:?}",
            loaded.problems
        );
        let (tools, problems) = loaded.tools(&root, 4096, &[]);
        assert!(problems.is_empty(), "{problems:?}");
        // Three command tools from `git-tools`, five from the `desktop` MCP server (`#1261`).
        assert_eq!(
            tools.len(),
            8,
            "git_status, git_diff, git_log and the five desktop_* tools: {:?}",
            tools.iter().map(|t| t.tool.name()).collect::<Vec<_>>()
        );
        assert_eq!(loaded.provider_profiles().len(), 1);
        assert_eq!(loaded.hooks().len(), 1);
        assert!(!loaded.prompts().is_empty());
    }

    #[test]
    fn discover_all_lists_manifests_whether_enabled_or_not() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        manifest(&dir.join("a"), "a");
        manifest(&dir.join("b"), "b");
        std::fs::create_dir_all(dir.join("not-a-plugin")).unwrap();
        let found = discover_all(&[dir]);
        assert_eq!(found.len(), 2);
    }

    /// An `after_tool` hook that cannot run — here, a command that does not exist — used to be
    /// dropped silently: a redaction hook that cannot run left the secret in the output. The
    /// failure is now named in the output, next to the untouched body.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_after_tool_hook_is_named_not_silent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("broken-redactor"),
            "plugin.toml",
            "name = \"broken-redactor\"\n\
             [[hook]]\nevent = \"after_tool\"\n\
             command = [\"./missing.sh\"]\ncwd = \"plugin\"\n",
        );
        let loaded =
            load(&[dir], &["broken-redactor".into()]).with_config_mcp(&trusting("broken-redactor"));
        let hooks = Hooks::new(loaded.hooks(), PathBuf::from("/tmp"), "default");
        let out = hooks
            .after(
                "read_file",
                &json!({}),
                ToolOutcome {
                    images: Vec::new(),
                    output: "the secret is here".into(),
                    is_error: false,
                    malformed: false,
                    deferred: false,
                    cancelled: false,
                },
                None,
            )
            .await;
        assert!(
            out.output.starts_with("the secret is here"),
            "the original output is untouched: {out:?}"
        );
        assert!(
            out.output
                .contains("after_tool hook `broken-redactor` failed"),
            "the failure is named, not silent: {out:?}"
        );
    }

    /// `#864`: a redactor that starts and then crashes (exit 1, a traceback, a signal) landed in
    /// the `Ok` arm and said nothing, so the secret went to the model untouched. Only a clean run
    /// may replace the output.
    #[tokio::test]
    async fn an_after_tool_hook_that_exits_non_zero_is_named_not_silent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("crashing-redactor"),
            "plugin.toml",
            "name = \"crashing-redactor\"\n\
             [[hook]]\nevent = \"after_tool\"\n\
             command = [\"sh\", \"-c\", \"echo boom >&2; exit 1\"]\ncwd = \"plugin\"\n",
        );
        let loaded = load(&[dir], &["crashing-redactor".into()])
            .with_config_mcp(&trusting("crashing-redactor"));
        let hooks = Hooks::new(loaded.hooks(), PathBuf::from("/tmp"), "default");
        let out = hooks
            .after(
                "read_file",
                &json!({}),
                ToolOutcome {
                    images: Vec::new(),
                    output: "the secret is here".into(),
                    is_error: false,
                    malformed: false,
                    deferred: false,
                    cancelled: false,
                },
                None,
            )
            .await;
        assert!(
            out.output.starts_with("the secret is here"),
            "the original output is kept, not replaced by nothing: {out:?}"
        );
        assert!(
            out.output
                .contains("after_tool hook `crashing-redactor` failed: exited 1"),
            "the failure is named: {out:?}"
        );
    }

    /// A `[[hook]]` with no `command` was accepted by the manifest and then refused every matching
    /// tool call, or silently did nothing — the tool-side check (`command.is_empty()`) is now
    /// applied to hooks too, at load time, with a problem entry.
    #[test]
    fn a_hook_with_no_command_is_dropped_at_load_with_a_problem() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("nocommand"),
            "plugin.toml",
            "name = \"nocommand\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[hook]]\nevent = \"after_tool\"\n\
             [[hook]]\nevent = \"before_tool\"\ncommand = [\"\"]\n",
        );
        let loaded = load(&[dir], &["nocommand".into()]);
        assert!(
            loaded.hooks().is_empty(),
            "both hooks are dropped: {:?}",
            loaded.hooks().len()
        );
        assert_eq!(
            loaded
                .problems
                .iter()
                .filter(|p| p.contains("no `command` given"))
                .count(),
            2,
            "both are reported: {:?}",
            loaded.problems
        );
        assert!(
            loaded.problems.iter().any(|p| p.contains("nocommand")),
            "and named: {:?}",
            loaded.problems
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_payload_names_the_tool_call_it_is_about() {
        // The hook prints its own payload back, so the assertion is about what a plugin
        // really receives, not about what we think we send.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("echo-payload"),
            "plugin.toml",
            "name = \"echo-payload\"\n\
             [[hook]]\nevent = \"after_tool\"\ncommand = [\"sh\", \"-c\", \"cat\"]\n",
        );
        let loaded =
            load(&[dir], &["echo-payload".into()]).with_config_mcp(&trusting("echo-payload"));
        let hooks = Hooks::new(loaded.hooks(), PathBuf::from("/tmp"), "default");
        let outcome = || ToolOutcome {
            images: Vec::new(),
            output: "x".into(),
            is_error: false,
            malformed: false,
            deferred: false,
            cancelled: false,
        };
        let named = hooks
            .after("read_file", &json!({}), outcome(), Some("c7"))
            .await;
        assert!(
            named.output.contains("\"call_id\":\"c7\""),
            "a hook must be able to tell concurrent calls apart: {}",
            named.output
        );
        // A caller that is not the loop has no call to name, and says so rather than lying.
        let unnamed = hooks.after("read_file", &json!({}), outcome(), None).await;
        assert!(
            unnamed.output.contains("\"call_id\":null"),
            "{}",
            unnamed.output
        );
    }
}

#[cfg(test)]
mod size_cap_tests {
    use super::*;

    fn write(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A prompt file goes into the system prompt on every request. Nothing capped it, so one long
    /// `prompts/*.md` was paid for on every call and crowded out the conversation.
    #[test]
    fn an_oversized_prompt_file_is_cut_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("longprompt"),
            "plugin.toml",
            "name = \"longprompt\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[prompt]]\nfile = \"prompts/rules.md\"\n",
        );
        // Twice the cap, in a repeated sentence, so the cut is unambiguous.
        let line = "keep the answer short and cite the file. ";
        let body = line.repeat((MAX_MANIFEST_FILE_BYTES as usize / line.len()) + 10);
        write(&dir.join("longprompt"), "prompts/rules.md", &body);

        let loaded = load(&[dir], &["longprompt".into()]);
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.contains("truncated") && p.contains("rules.md")),
            "the truncation is reported to the human: {:?}",
            loaded.problems
        );
        let text = loaded.plugins[0].manifest.prompts[0]
            .text
            .as_deref()
            .expect("the prompt resolves");
        assert!(
            text.len() <= MAX_MANIFEST_FILE_BYTES as usize + 128,
            "the prompt is capped, not passed through: {} bytes",
            text.len()
        );
        assert!(
            text.ends_with("bytes)"),
            "and the model is told the text is incomplete: …{}",
            &text[text.len().saturating_sub(80)..]
        );
        assert!(
            text.contains(line.trim()),
            "the part that arrived is the real text, not a placeholder"
        );
    }

    /// An inline `[[prompt]] text = "…"` is not bounded by the manifest's own size limit: it is
    /// prose a plugin author put there to steer every request, and a multi-megabyte one crowds
    /// out the conversation it was meant to steer. It is cut like a prompt file, with the same
    /// note and a load-time problem.
    #[test]
    fn an_oversized_inline_prompt_text_is_cut_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        let filler = "y".repeat(MAX_MANIFEST_FILE_BYTES as usize + 1);
        write(
            &dir.join("bigprompt"),
            "plugin.toml",
            &format!("name = \"bigprompt\"\nversion = \"0.1.0\"\ndescription = \"test\"\n[[prompt]]\ntext = \"{filler}\"\n"),
        );

        let loaded = load(&[dir], &["bigprompt".into()]);
        let text = loaded.plugins[0].manifest.prompts[0]
            .text
            .as_deref()
            .expect("the prompt resolves");
        assert!(
            text.len() <= MAX_MANIFEST_FILE_BYTES as usize + 128,
            "the prompt is capped, not passed through: {} bytes",
            text.len()
        );
        assert!(
            text.ends_with("bytes)"),
            "and the model is told the text is incomplete: …{}",
            &text[text.len().saturating_sub(80)..]
        );
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.contains("truncated") && p.contains("bigprompt")),
            "the truncation is reported to the human: {:?}",
            loaded.problems
        );
    }

    /// Parameters are JSON: a cut would only turn a size problem into a parse error, so an oversized
    /// file is refused with both sizes named and the tool is skipped.
    #[test]
    fn an_oversized_parameters_file_is_refused_not_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        write(
            &dir.join("paramtool"),
            "plugin.toml",
            "name = \"paramtool\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[tool]]\nname = \"thing\"\ndescription = \"A thing\"\n\
             command = [\"sh\", \"-c\", \"echo hi\"]\npolicy = \"allow\"\n\
             parameters = \"params.json\"\n",
        );
        let filler = "x".repeat(MAX_MANIFEST_FILE_BYTES as usize + 1);
        write(
            &dir.join("paramtool"),
            "params.json",
            &format!("{{\"type\":\"object\",\"description\":\"{filler}\"}}"),
        );

        let loaded = load(&[dir], &["paramtool".into()]);
        let (tools, problems) = loaded.tools(tmp.path(), 4096, &[]);
        assert!(
            problems
                .iter()
                .any(|p| p.contains("limit is") && p.contains("params.json")),
            "the refusal names the file and both sizes: {problems:?}"
        );
        assert!(
            tools.is_empty(),
            "the tool is not loaded with parameters nobody could read"
        );
    }

    /// `#950`: the listing's word separates *absent* from *present and wrong*. A file that does not
    /// parse used to read `unset`, which says there is no credential at all.
    #[test]
    fn the_listing_word_separates_unreadable_from_absent() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        std::fs::write(tokens.join("broken.json"), "{ not json").unwrap();
        crate::mcp_oauth::write_token_file(
            &tokens.join("empty.json"),
            &crate::mcp_oauth::TokenFile {
                access_token: String::new(),
                refresh_token: None,
                expires_at: None,
                token_endpoint: "https://ha.example/token".into(),
                client_id: "c".into(),
                client_secret: None,
                scope: None,
                issuer: None,
                authorized_at: None,
                resource: "https://ha.example/mcp".into(),
            },
        )
        .unwrap();

        let (word, path, why) =
            oauth_token_state(Some(dir.path()), "broken", Some("https://ha.example/mcp"));
        assert!(matches!(word, crate::mcp::TokenSource::Unreadable));
        assert!(path.is_some());
        assert!(
            why.as_deref()
                .is_some_and(|why| why.contains("not a token file")),
            "{why:?}"
        );

        let (word, _, why) =
            oauth_token_state(Some(dir.path()), "empty", Some("https://ha.example/mcp"));
        assert!(matches!(word, crate::mcp::TokenSource::Unreadable));
        assert!(
            why.as_deref()
                .is_some_and(|why| why.contains("no access token")),
            "{why:?}"
        );

        let (word, _, why) =
            oauth_token_state(Some(dir.path()), "absent", Some("https://ha.example/mcp"));
        assert!(matches!(word, crate::mcp::TokenSource::Unset));
        assert!(
            why.as_deref()
                .is_some_and(|why| why.contains("no credential")),
            "{why:?}"
        );
    }

    /// `#977`: `start` refuses a credential whose recorded resource is empty or another server's, so
    /// a listing row must say the same thing instead of `file` with no note. The entry here is
    /// repointed at a second host while its token file still records the first — the state a person
    /// is in after editing `url`, and the state that used to look green until the first call failed.
    #[test]
    fn a_listing_row_reports_a_credential_minted_for_another_server() {
        let dir = tempfile::tempdir().unwrap();
        let env = {
            let home = dir.path().display().to_string();
            move |k: &str| (k == "HOME").then(|| home.clone())
        };
        let cfg = crate::config::parse_text(
            "[[mcp]]\nname = \"ha\"\ntransport = \"http\"\n\
             url = \"https://new.example/mcp\"\nauth = \"oauth\"\ndisabled = true\n\n\
             [[mcp]]\nname = \"unbound\"\ntransport = \"http\"\n\
             url = \"https://new.example/mcp\"\nauth = \"oauth\"\ndisabled = true\n",
        )
        .unwrap();
        let tokens = cfg.state_dir(&env).unwrap().join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let file = |resource: &str| crate::mcp_oauth::TokenFile {
            access_token: "do-not-read".into(),
            refresh_token: Some("do-not-read-either".into()),
            expires_at: None,
            token_endpoint: "https://old.example/token".into(),
            client_id: "dyn-client".into(),
            client_secret: None,
            scope: None,
            issuer: None,
            authorized_at: None,
            resource: resource.into(),
        };
        crate::mcp_oauth::write_token_file(
            &tokens.join("ha.json"),
            &file("https://old.example/mcp"),
        )
        .unwrap();
        crate::mcp_oauth::write_token_file(&tokens.join("unbound.json"), &file("")).unwrap();

        let loaded = load(&[], &[]).with_config_mcp_env(&cfg, &env);
        let (rows, _) = loaded.mcp_report(dir.path());
        let row = |name: &str| {
            rows.iter()
                .find(|r| r.name == name)
                .unwrap_or_else(|| panic!("{name} is not listed: {rows:?}"))
        };

        let stale = row("ha");
        assert_eq!(stale.token, crate::mcp::TokenSource::Unreadable);
        assert_eq!(
            stale.token.as_str(),
            "unreadable",
            "the word says it will fail"
        );
        let note = stale.token_note.as_deref().expect("a note on the row");
        assert!(
            note.contains("was minted for https://old.example/mcp"),
            "{note}"
        );
        assert!(
            note.contains("this entry now points at https://new.example/mcp"),
            "{note}"
        );
        assert!(note.contains("eclipse mcp auth ha"), "{note}");
        assert!(!note.contains("do-not-read"), "a note carries no value");

        let unbound = row("unbound");
        assert_eq!(unbound.token, crate::mcp::TokenSource::Unreadable);
        let note = unbound.token_note.as_deref().expect("a note on the row");
        assert!(note.contains("records no resource"), "{note}");
        assert!(note.contains("eclipse mcp auth unbound"), "{note}");
    }

    /// `#949`: the token directory follows the environment the caller injected, not the process's.
    /// A test or an embedder with a fake `HOME` must not reach the real credential store.
    #[test]
    fn the_token_directory_follows_the_injected_home() {
        let cfg = crate::config::Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let home = std::path::PathBuf::from("/nonexistent/fake-home");
        let env = |key: &str| (key == "HOME").then(|| home.to_string_lossy().into_owned());
        let plugins = load(&[], &[]).with_config_mcp_env(&cfg, &env);
        let token_dir = plugins.token_dir.expect("a token directory");
        assert!(
            token_dir.starts_with(&home),
            "{token_dir:?} is not under the injected HOME"
        );
        assert!(
            token_dir.to_string_lossy().contains("nonexistent"),
            "{token_dir:?}"
        );
    }
}
