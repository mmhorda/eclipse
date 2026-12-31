//! TOML configuration with XDG-style paths, `.env` files and environment overrides.
//!
//! Resolution order, later wins:
//!
//! ```text
//! built-in defaults < config file < shared .env < profile .env < environment
//! ```
//!
//! Secrets belong in `.env` (mode `0600`) rather than in `config.toml`, which is the file
//! people paste into issues; `config.toml` can then refer to them as `${NAME}` (see
//! [`crate::interpolate`]). There are deliberately no built-in endpoints or API keys.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

pub const APP_DIR: &str = "eclipse";

/// The shape of `config.toml` this build writes, stamped into the file as `config_version`.
///
/// A file with no stamp was written before the stamp existed (`0`), which is what makes the
/// migration in [`config::migrate`] able to run against every install that ever shipped rather
/// than only the ones made after this line was added. Bump it when the *shape* changes — a key
/// added, renamed or given a different shipped default — not for every release. `tests/config_shape.rs`
/// freezes the shipped key set per version, so a shape change that leaves this number alone fails
/// the suite (`#702`: `[search]` landed in 0.16.0 with the stamp still at 1).
pub const CONFIG_VERSION: u32 = 42;

/// Environment lookup, injectable so tests never touch the process environment.
pub type EnvFn<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// The profile `ECLIPSE_PROFILE` names, held to the two rules the loader applies: a
/// whitespace-only value is no profile at all, and `default` is the base config rather than
/// `profiles/default` (`#544`).
///
/// [`parse_text`] and [`entry_from_fragment`] load the `.env` chain themselves, before any of the
/// loader's normalising has run. A blank profile passed `process_env`'s non-empty check and was
/// then refused by [`validate_profile_name`], so every edit and every proof failed while
/// `Config::load` was fine; and `default` read `profiles/default/.env`, a file the loader never
/// reads (`#2328`).
fn env_profile(env: EnvFn<'_>) -> Option<String> {
    env("ECLIPSE_PROFILE")
        .filter(|p| !p.trim().is_empty())
        .filter(|p| p != "default")
}

pub(crate) fn home_dir(env: EnvFn) -> Option<PathBuf> {
    env("HOME").map(PathBuf::from)
}

/// The one directory everything lives in: `$ECLIPSE_HOME`, or `~/.eclipse`.
///
/// Deliberately not XDG. The XDG split is right for a desktop application whose data belongs to
/// the machine's other applications; an agent is one thing a person owns, moves between hosts,
/// backs up and deletes, and "one directory you can `tar` up" is the property that matters more.
/// It is also the shape `~/.hermes` already has, which is what most people using this will have
/// seen first.
///
/// Everything below is derived from this and nothing else: `config.toml`, `.env` and `memory/`
/// sit at the top, machine-written files go in `state/`, a profile gets its own subtree, and the
/// checkout `eclipse upgrade` rebuilds from is recorded in `state/install.json` because it may
/// live anywhere.
pub fn home_root(env: EnvFn) -> Option<PathBuf> {
    if let Some(p) = env("ECLIPSE_HOME") {
        if !p.is_empty() {
            return Some(expand_tilde(Path::new(&p), env));
        }
    }
    home_dir(env).map(|h| h.join(".eclipse"))
}

/// Where `config.toml`, `.env` and the shared `plugins/`, `skills/` and `scripts/` live: the root
/// itself. A `--config` elsewhere moves the file without moving the directory it is read from,
/// which is what [`config_path`] is for.
pub fn config_dir(env: EnvFn) -> Option<PathBuf> {
    home_root(env)
}

/// Machine-written files: sessions, REPL history, locks, `install.json`, `update.json`. Inside the
/// root so that a backup, a move or a delete is one operation, and named for what it is rather
/// than for who wrote it.
pub fn state_dir(env: EnvFn) -> Option<PathBuf> {
    home_root(env).map(|r| r.join("state"))
}

/// Create the directories the layout names, so that `ls ~/.eclipse` answers "where does the
/// agent's stuff go?" without reading a document. Idempotent, and it never touches a file.
///
/// Nothing is created that Eclipse does not use: `memory/` is where the context files go,
/// `skills/` and `plugins/` are the user's own, `profiles/` holds named subtrees, `workspace/` is
/// the default place to point `[tools] workspace_root` when you do not want the current
/// directory, and `state/` is written from the first run. `state/attachments` is here for the
/// reason a folder usually is (`#1338`): a document and a budget both name it, so a fresh install
/// should have it to look at, rather than a first attach being the thing that conjures it.
pub fn ensure_layout(root: &Path) -> std::io::Result<()> {
    for dir in [
        "",
        "bin",
        "memory",
        "skills",
        "plugins",
        "profiles",
        "workspace",
        // `#1360`: the folder a first attach writes into, since the store became
        // `<workspace>/attachments` (`#1349`) — `state/attachments` made a folder nothing looks in.
        "workspace/attachments",
        "state",
    ] {
        let p = if dir.is_empty() {
            root.to_path_buf()
        } else {
            root.join(dir)
        };
        std::fs::create_dir_all(&p)?;
    }
    Ok(())
}

/// The starter `AGENT.md`, written on first install. The user is expected to edit it; the
/// content is a shape and a set of instructions, not facts about the machine.
pub const STARTER_AGENT_MD: &str = "# How to work here
# This file is injected into the system prompt on every run, along with USER.md and MEMORY.md.
# Edit the lines below to describe this project: conventions, commands, gotchas.

You are a direct, practical assistant. Read before acting, say what you are doing,
and keep a reply short unless it needs to be long. Use the workspace and tools to verify
what you are about to do, rather than describing it.

MEMORY.md is for facts about the user and their machines. A procedure — the steps, commands and
pitfalls for a kind of task — belongs in a skill: `skill_manage` writes one, and only its name and
description sit in the prompt until the task calls for it.
";

/// The starter `USER.md`: who the operator is. Edit it; it is the agent's standing picture of
/// the user, injected on every run.
pub const STARTER_USER_MD: &str = "# Who the operator is
# This file is injected into the system prompt on every run. Describe the person who owns
# this install — who they are, what they do, and the preferences you should follow.

The operator is the person who owns this install. Edit this file with their name,
what they do, and standing preferences. Keep it short: this is who they are,
not a data dump.
";

/// Seed the three context files in the memory directory, creating any that are missing.
///
/// **A starter is written only where a file is absent, and its content is never revisited.** Two of
/// these three hold the operator's own words — `AGENT.md` how to work in this project, `USER.md`
/// who they are — and `MEMORY.md` is the agent's record. None of them can be regenerated from the
/// config the way `config.toml` can be regenerated from the wizard, which is why there is no merge,
/// no marker block inside them and no `--force` here: the only writer of a file that exists is
/// whoever the operator asked to write it (an editor, the `memory` tool, the dashboard).
///
/// Starter text is versioned in this binary and may change freely between releases; the change
/// reaches the next *install* — a fresh prefix, or a profile whose `memory/` has no such file —
/// and never an existing one. So this is safe on every path that runs it: repeating it over a
/// directory that has the files does nothing at all.
///
/// Returns the paths created, in the order AGENT, USER, MEMORY.
pub fn seed_context_files(memory_dir: &Path) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(memory_dir).map_err(|e| Error::io_write(memory_dir, e))?;
    let mut created = Vec::new();
    for (name, body) in [
        ("AGENT.md", STARTER_AGENT_MD),
        ("USER.md", STARTER_USER_MD),
        // MEMORY.md starts empty: it is the agent's running record, and the `memory` tool
        // is what fills it. An empty file is valid and is not injected.
        ("MEMORY.md", ""),
    ] {
        let path = memory_dir.join(name);
        if path.exists() {
            continue;
        }
        std::fs::write(&path, body).map_err(|e| Error::io_write(&path, e))?;
        created.push(path);
    }
    Ok(created)
}

mod check;
pub mod migrate;
mod settings;

pub use check::{unknown_keys_in_file, UnknownKey};
pub use migrate::{baseline_path, plan as migration_plan, Change, Plan};
pub use settings::{
    about, choices, parse_value, section_about, set_in_text, set_list_in_text, unset_in_text,
    Applies, Kind, Setting,
};

/// `$ECLIPSE_CONFIG` or `<config_dir>/config.toml`.
pub fn config_path(env: EnvFn) -> Option<PathBuf> {
    if let Some(p) = env("ECLIPSE_CONFIG") {
        return Some(PathBuf::from(p));
    }
    config_dir(env).map(|d| d.join("config.toml"))
}

/// Profile names become directory names, so they are held to the same alphabet as session
/// ids: `[A-Za-z0-9_-]`, 1-64 characters.
pub fn validate_profile_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(Error::Config(format!("invalid profile name {name:?}")))
    }
}

/// `<root>/profiles/<name>`: a profile's own config overlay, `memory/`, `skills/`, `plugins/` and
/// `state/`.
pub fn profile_dir(env: EnvFn, name: &str) -> Option<PathBuf> {
    home_root(env).map(|d| d.join("profiles").join(name))
}

/// The file a config write lands in (`#571`).
///
/// An explicit `--config` is that file and nothing else. Under `--profile <name>` it is the
/// profile's own overlay, because that is the file whose keys win for that profile: writing the
/// shared base while an overlay pinned the same key left the effective value untouched, so
/// `config set provider.model …` printed the overlay's old value and the profile kept serving it.
/// `default` — and no profile at all — is the base file, because that profile *is* the base file.
///
/// One answer for both writers: `config set`/`config unset`/`mcp add` on the command line and the
/// dashboard's settings and MCP panes. Two answers is how one of them came to write the wrong file.
///
/// The directory is not created here: a read asks this question too, and a read must not make
/// one. A caller that writes makes the directory for its own profile first.
/// `root` is where `profiles/` lives ([`home_root`]), `explicit` is a `--config` the person gave,
/// `base` is the file a load reads first, and `profile` is the profile in force.
pub fn write_target(
    root: Option<&Path>,
    explicit: Option<&Path>,
    base: Option<&Path>,
    profile: Option<&str>,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    match profile {
        None | Some("default") => base.map(Path::to_path_buf),
        Some(name) => {
            validate_profile_name(name).ok()?;
            Some(root?.join("profiles").join(name).join("config.toml"))
        }
    }
}

/// State directory for a profile: the root's own `state/` for the default profile, otherwise
/// `profiles/<name>/state` — beside that profile's config, not inside the root's state, so a
/// profile is a subtree you can move or delete in one piece.
pub fn state_dir_for(env: EnvFn, profile: Option<&str>) -> Option<PathBuf> {
    match profile {
        None | Some("default") => state_dir(env),
        Some(name) => profile_dir(env, name).map(|d| d.join("state")),
    }
}

fn expand_tilde(p: &Path, env: EnvFn) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("~") {
        if let Some(h) = home_dir(env) {
            return h.join(rest);
        }
    }
    p.to_path_buf()
}

/// A directory named in the config file: `~` expanded, and a relative path taken under the Eclipse
/// home rather than under whatever directory this process happens to have been started in.
///
/// `#1338`: `[attachments] dir = "attachments"` reached the store as a bare relative path, so the OS
/// resolved it against each front's own working directory — the gateway from `$HOME`, a shell from
/// wherever the person stood — and one config named different folders on different fronts with
/// nothing to say so. A path in this file is about the agent's own tree, so it is read that way.
pub(crate) fn expand_dir(p: &Path, env: EnvFn) -> PathBuf {
    let p = expand_tilde(p, env);
    if p.is_absolute() {
        return p;
    }
    match home_root(env) {
        Some(root) => root.join(p),
        None => p,
    }
}

/// What happens when the model asks for a tool.
/// How `fetch` returns an HTML response by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FetchHtml {
    /// Convert to approximate plain text (see `eclipse_core::html`).
    Text,
    /// Return the HTML source unchanged.
    Raw,
}

/// What a `shell` command can reach once it runs. The mechanics are in `eclipse_core::sandbox`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellIsolate {
    /// A plain process: your files, your network, and anything it starts outlives the call.
    Off,
    /// A private PID namespace, through bubblewrap. The filesystem is unchanged; a daemon the
    /// command leaves behind dies with the run.
    Process,
    /// A private PID namespace and a read-only filesystem, with the workspace writable. Costs a
    /// build that writes outside the workspace (cargo into `~/.cargo`) a `shell_isolate_writable`
    /// line.
    Fs,
}

impl std::fmt::Display for ShellIsolate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Off => "off",
            Self::Process => "process",
            Self::Fs => "fs",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    /// Never run.
    Deny,
    /// Run only if the front-end approver says yes. What "yes" gates depends on the tool: the
    /// shell asks only about commands that cannot be undone, and the file tools never ask, because
    /// they refuse anything outside the workspace themselves.
    Ask,
    /// Run without asking.
    Allow,
}

/// What the shell puts to a person when its policy is [`Policy::Ask`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ShellAsk {
    /// Only a command that can destroy something: `rm`, `sudo`, `dd`, a forced push.
    #[default]
    Dangerous,
    /// Every command, as the interface did before 0.5.1. Kept for a machine where a prompt per
    /// call is the point — a shared box, a demonstration, a first week with an agent.
    Always,
}

/// The `.env` files read for this profile, and what they set.
///
/// Read order is shared `.env` then the profile's, so a profile overrides the shared file
/// key by key. The real process environment still beats both: a `.env` is a fallback for
/// what the shell did not set, never an override of it — otherwise exporting a variable to
/// test something would appear not to work.
///
/// Only the file *names* are ever printed (`config show`); values are secrets by
/// assumption, since that is what this file is for.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Dotenv {
    /// Files that existed and were read, in read order.
    pub files: Vec<PathBuf>,
    pub values: BTreeMap<String, String>,
}

impl fmt::Debug for Dotenv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The file names, and the *names* of what they set — never the values. This file exists
        // to hold secrets, `Config` derives `Debug`, and `Config` holds this: one `{cfg:?}` in a
        // panic message or a failing `assert_eq!` would otherwise print the whole secrets file.
        // The key names stay, because "which variables came from where" is the useful half.
        f.debug_struct("Dotenv")
            .field("files", &self.files)
            .field("keys", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Dotenv {
    /// Load the `.env` chain for `profile` (if any) from the config directory.
    pub fn load(env: EnvFn<'_>, profile: Option<&str>) -> Result<Dotenv> {
        let Some(dir) = config_dir(env) else {
            return Ok(Dotenv::default());
        };
        let mut candidates = vec![dir.join(".env")];
        if let Some(p) = profile {
            validate_profile_name(p)?;
            candidates.push(dir.join("profiles").join(p).join(".env"));
        }
        let mut values = BTreeMap::new();
        let mut files = Vec::new();
        for path in candidates {
            // Same rule as the config file: only `NotFound` is "no `.env` here", so an unreadable
            // one is said out loud instead of yielding no secrets (`#867`).
            match path.try_exists() {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => return Err(Error::io(&path, e)),
            }
            // Later files win, so a profile can override one key without restating the rest.
            // An empty value is *not* a value: the shipped file names every variable and sets
            // none of them, so `NAME=` has to mean "absent" everywhere, not just where a call
            // site remembered to filter it. `config init` used to write one line for exactly
            // that reason, and `setup` still filtered emptiness by hand at two call sites.
            //
            // `#875` reported this as a profile blanking the shared file. It is the documented
            // rule and it has its own test (`a_later_empty_assignment_unsets_an_earlier_one`): a
            // profile has to be able to say "this host does not use it" about a key the shared
            // file sets, and emptiness is the only spelling for that.
            for assignment in crate::dotenv::load(&path)? {
                if assignment.value.is_empty() {
                    values.remove(&assignment.key);
                    continue;
                }
                values.insert(assignment.key, assignment.value);
            }
            files.push(path);
        }
        Ok(Dotenv { files, values })
    }
}

/// `Some("")` is `None` — an empty value is how a shipped config says "not in use".
///
/// The shipped file is complete: every key is live, and the ones that name a secret, an address,
/// a route or a schema are live with `${VAR:-}` or `""`. Without this, `api_key = "${X:-}"` with no
/// `X` would arrive as `Some("")` and be sent as `Authorization: Bearer *** ` — a failure that shows
/// up at the far end of a request instead of in the file that caused it. It applies to the
/// `Option<String>` keys only: `model = ""` and `base_url = ""` are not options but addresses, and
/// "" already means "not configured" there.
fn empty_is_none<'de, D>(d: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(Option::<String>::deserialize(d)?.filter(|v| !v.is_empty()))
}

/// The same rule for a directory (`#1926`): `""` is *no directory*, not "the Eclipse home".
///
/// `workspace_root = ""` used to reach `expand_dir(Path::new(""), env)`, which answers `~/.eclipse`
/// — so the file tools' root moved from the current directory onto the directory that holds
/// `config.toml` and its `.env`. `sessions.dir`, `plugins.dir` and `attachments.dir` read the same
/// way. A path whose only component is nothing is no path.
fn empty_path_is_none<'de, D>(d: D) -> std::result::Result<Option<PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(Option::<PathBuf>::deserialize(d)?.filter(|p| !p.as_os_str().is_empty()))
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// What this route is called on screen. `[provider]` is the one route with no header of its
    /// own, so its id is the constant [`DEFAULT_ROUTE`] and this is how it gets a name a person
    /// chose (`#735`): the interface's provider step, the page's model menu and `doctor` draw
    /// this, while `--route`, `[vision] route` and a pinned session keep accepting the id.
    ///
    /// Only meaningful under `[provider]`: a `[[provider.route]]` carries its own `name`, which is
    /// the route's id, and the route parser takes that key before this struct sees it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "empty_is_none")]
    pub name: Option<String>,
    /// Base URL of an OpenAI-compatible API, e.g. a local server. No default.
    pub base_url: String,
    /// Prefer `api_key_env` or `ECLIPSE_API_KEY` over storing a key here.
    #[serde(deserialize_with = "empty_is_none")]
    pub api_key: Option<String>,
    /// Name of an environment variable holding the key.
    #[serde(deserialize_with = "empty_is_none")]
    pub api_key_env: Option<String>,
    pub model: String,
    pub temperature: Option<f64>,
    pub timeout_secs: u64,
    /// Ask the endpoint for a token-by-token (SSE) reply. Endpoints that ignore the
    /// request and answer with plain JSON still work; set `false` to never ask.
    pub stream: bool,
    /// Where a tool's picture goes on the wire (`#1190`): `followup` (the default) keeps the
    /// `tool` message text-only and puts the picture in a `user` message after it; `native` puts
    /// it inside the `tool` message. See [`ToolImages`].
    #[serde(default)]
    pub tool_images: ToolImages,
    /// Extra attempts after a request fails with HTTP 408, 429 or 5xx, or could not be sent at all —
    /// refused, DNS, TLS (0 = never retry).
    ///
    /// Waits `retry_base_delay_ms`, then double, then double again: 2 s, 4 s, 8 s with the defaults.
    /// Other 4xx statuses are never retried: a wrong key or a rejected option fails the same way
    /// every time. A failure that happened *after* the request went out — a reset mid-generation, a
    /// silent connection — is only repeated when [`retry_after_send`](Self::retry_after_send) says
    /// so, because repeating a billed request can pay for it twice.
    pub max_retries: u32,
    /// Repeat a request that failed **after** it went out — the connection dropped mid-generation, or
    /// nothing came back for `timeout_secs`. Off by default: `/chat/completions` is billed and not
    /// idempotent, so a repeat can pay for the same work twice, up to `max_retries + 1` times a turn.
    /// A connect-stage failure (refused, DNS, TLS) never reached the server and is always repeated.
    pub retry_after_send: bool,
    pub retry_base_delay_ms: u64,
    /// Consecutive transient failures (`429`/5xx/transport, a cut stream) that bench a route
    /// (`#2608`). `3` by default; a **negative** value means transient failures never bench a
    /// route at all, so every run tries every route in chain order.
    ///
    /// A billing failure or a revoked credential does not consult this: it hard-trips on the
    /// first failure, because repeating it would fail the same way.
    pub soft_trip_after: i32,
    /// Replaces the cooling-off ladder (`60`, `300`, `1800` s by trip count) when positive.
    /// `0` — the default — keeps the ladder, which is the right answer for a route whose recovery
    /// time nobody stated.
    pub cooldown_secs: u64,
    /// Soft cap on the conversation sent to the model, in estimated tokens (characters
    /// / 4, a rough heuristic). When exceeded, the oldest turns are dropped and replaced
    /// by a marker note. 0 = disabled.
    pub context_budget_tokens: usize,
    /// This route's model window, in tokens (`#2438`). `0` = this route states none, and the
    /// window is whatever the endpoint advertises for the model that answers.
    ///
    /// It lives on the route and not on `[context]` because a window belongs to a model: one box
    /// with a 327K local model and a 1M cloud model cannot state both in one number, and a stated
    /// number that answered for every route is how a session on the cloud route read
    /// `ctx 139K/328K` and compacted at 22 % of what the model could hold.
    ///
    /// A route that states one is not probed — the person said what it is, for exactly this
    /// model — and no other route inherits it.
    pub window_tokens: usize,
    /// Cap on the reply, in tokens. Sent under the field name the profile asks for.
    /// `None` = do not send a cap.
    pub max_tokens: Option<u32>,
    /// Wire profile: `openai` (default), `llamacpp`, or one a plugin declares. Profiles
    /// change how the request is shaped, never what the model is asked.
    #[serde(deserialize_with = "empty_is_none")]
    pub profile: Option<String>,
    /// Nucleus sampling. Unset = do not send. Most local servers default to 1.0 anyway; set
    /// this when a model rambles.
    pub top_p: Option<f64>,
    /// Ask for a reproducible sample where the backend supports it. Unset = do not send.
    pub seed: Option<i64>,
    /// Up to four sequences the reply must stop at. Unset = do not send.
    pub stop: Option<Vec<String>>,
    /// `low`, `medium` or `high` on backends that have a reasoning knob. Unset = the route's own
    /// declared default, which is `medium` on both shipped profiles, and nothing at all on a
    /// backend that declares no default (`#276`); a spelling this backend does not know comes back
    /// as a 400 naming the field.
    #[serde(deserialize_with = "empty_is_none")]
    pub reasoning_effort: Option<String>,
    /// Ask for several tool calls in one reply. Unset = do not send.
    pub parallel_tool_calls: Option<bool>,
    /// Whether this route's model can see images. Overrides the wire profile's declaration:
    /// `Some(true)` enables vision on a profile that says nothing (such as `llamacpp`),
    /// `Some(false)` forces vision off even if a profile says `true`, and `None` inherits
    /// the profile.
    pub vision: Option<bool>,
    /// `auto`, `none`, `required`, or a tool name. Overrides the profile's default; unset
    /// leaves the profile's own value (`auto` where the backend understands the field).
    pub tool_choice: Option<crate::hooks::ToolChoice>,
    /// `#3238`: how many flares this route may run at once, overriding the profile's own capacity.
    ///
    /// `[[provider.route]] max_parallel` (`#171`) was the only place a lane count could be stated,
    /// so a stock install — whose whole route table is `[provider]` — had no way to say one at
    /// all: `declared_routes` built the `default` route without a shape and never read the key.
    /// Here it is the same setting one level up, so the `[provider]` route carries one too.
    /// Unset takes the profile's declared capacity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<usize>,
    /// JSON merged into every request body, after the config's own fields and before a
    /// per-turn patch. The escape hatch for `chat_template_kwargs` and backend quirks this
    /// build does not model.
    pub extra_body: Option<serde_json::Value>,
    /// The order routes are tried in when a request fails for a transient reason. Only
    /// meaningful directly under `[provider]`; a route that carries one is a config error.
    /// Unset means "just the `default` route", which is what a config without routes does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Vec<String>>,
    /// The route that does the agent's own housekeeping — the summary of trimmed turns — and
    /// never the user's work. Only meaningful directly under `[provider]`; a route that carries
    /// one is a config error. Unset means "the route this run is on".
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "empty_is_none")]
    pub aux: Option<String>,
    /// The route that answers a smart-approval verdict (`[cli] approval = "smart"`). Only
    /// meaningful directly under `[provider]`; a route that carries one is a config error.
    ///
    /// Unset falls back to [`aux`](Self::aux), and then to the route this run is on, so a file
    /// that does not know this key behaves exactly as one that set `aux` and nothing else.
    /// `#799`: the reason for a key per role is that a verdict is a ~25-token question and a
    /// session title is another, while the route that answers them best is rarely the same.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "empty_is_none")]
    pub approver: Option<String>,
    /// The route that rewrites a session's title — one call per new session, at most. Only
    /// meaningful directly under `[provider]`; a route that carries one is a config error.
    /// Unset falls back to [`aux`](Self::aux), and then to the route this run is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "empty_is_none")]
    pub title: Option<String>,
    /// The route that answers the judgement questions: the verdict on a compaction, a `/goal`
    /// turn's, and a `/loop --until` check. Only meaningful directly under `[provider]`; a route
    /// that carries one is a config error. Unset falls back to [`aux`](Self::aux), then to the
    /// route this run is on. (`[context] judge_timeout_secs` is still the ceiling on all three.)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "empty_is_none")]
    pub judge: Option<String>,
    /// The route a `delegate` call's child agent runs on unless the call names one. Only
    /// meaningful directly under `[provider]`; a route that carries one is a config error.
    /// Unset means "the route this run is on".
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "empty_is_none")]
    pub delegate: Option<String>,
    /// `#3007`: a route named per role, by the role's own name — `[provider.roles]` with
    /// `approver = "cheap"`, `title = "cheap"`, `judgement = "big"`, `delegate = "big"`. Only
    /// meaningful directly under `[provider]`; a route that carries one is a config error.
    ///
    /// The precedence is the one the per-role keys already followed, with this table slotted in
    /// the middle: **a role's own key** (`[provider] approver`, `title`, `judge`, `delegate`) **>
    /// `[provider.roles].<role>` > `[provider] aux` > the selected route**, and a `--route` pin
    /// still wins over all of it. So a file that names no table behaves exactly as it did, and one
    /// that names both a table entry and a role's own key keeps the key.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub roles: std::collections::BTreeMap<String, String>,
    /// `[[provider.route]]`: named, complete provider configurations. Only meaningful
    /// directly under `[provider]`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub route: Vec<RouteConfig>,
}

/// One `[[provider.route]]`: a name and a *complete* [`ProviderConfig`].
///
/// Not a delta over `[provider]`. A chain whose entries inherit half their settings from the
/// one before is a debugging hazard — "which `timeout_secs` did the third hop use?" should
/// have the answer "the one written under it".
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RouteConfig {
    /// What `--route`, `fallback` and the readout call this route.
    pub name: String,
    /// How many flares this route may run at once (`#171`). Unset takes the profile's default:
    /// one for a local server, which serves one model and swaps rather than multiplying, and four
    /// for an OpenAI-compatible API, where the limit is money and rate, not hardware. `0` reads
    /// as `1`, the same rule [`ToolsConfig::concurrency`] keeps, because a route with no slot is
    /// a route flares cannot use and silently starving them is worse than a slow run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<usize>,
    /// Routes that share one server share its bound (`#171`): two local routes pointed at the same
    /// llama-swap are one slot, not two, because it swaps by stopping one model to start another.
    /// A group takes its **lowest** member's bound, the conservative reading of "these are the
    /// same box".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(flatten)]
    pub config: ProviderConfig,
}

/// Written by hand because `#[serde(flatten)]` buffers the table and then reports a wrong-typed
/// value as "invalid type ... in `provider.route`", dropping the key. A route is exactly where a
/// misread setting is hardest to spot, so the error says which route and which key.
impl<'de> Deserialize<'de> for RouteConfig {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;
        let mut table = toml::Table::deserialize(d)?;
        let name = match table.remove("name") {
            None => String::new(),
            Some(toml::Value::String(name)) => name,
            Some(other) => {
                return Err(D::Error::custom(format!(
                    "provider.route `name` must be a string, got {}",
                    other.type_str()
                )))
            }
        };
        let label = if name.is_empty() {
            "an unnamed route".to_string()
        } else {
            format!("route `{name}`")
        };
        // Two keys on a route are not provider settings: they shape how many flares may run on
        // it (`#171`). Removed here so `ProviderConfig` cannot read one as an unknown key and so
        // a wrong type is reported against the route that wrote it.
        let max_parallel = match table.remove("max_parallel") {
            None => None,
            Some(toml::Value::Integer(n)) if n >= 0 => Some(n as usize),
            Some(other) => {
                return Err(D::Error::custom(format!(
                    "{label}: `max_parallel` must be a positive integer, got {}",
                    other.type_str()
                )))
            }
        };
        let group = match table.remove("group") {
            None => None,
            Some(toml::Value::String(g)) if !g.trim().is_empty() => Some(g),
            Some(_) => {
                return Err(D::Error::custom(format!(
                    "{label}: `group` must be a non-empty string"
                )))
            }
        };
        let config = ProviderConfig::deserialize(toml::Value::Table(table))
            .map_err(|e| D::Error::custom(format!("{label}: {e}")))?;
        Ok(Self {
            name,
            max_parallel,
            group,
            config,
        })
    }
}

/// The name `[provider]` itself goes by once routes exist.
pub const DEFAULT_ROUTE: &str = "default";

impl ProviderConfig {
    /// Whether anything but the route table says something about the connection. An empty
    /// `[provider]` (or none at all) is how a config that only uses routes looks, and it must
    /// not be mistaken for a `default` route that forgot its `base_url`.
    ///
    /// Identity only — where it points, what it serves, which key it uses. A `[provider]` that
    /// carries nothing but tuning keys (`max_retries`, `temperature`, `context_budget_tokens`)
    /// is not a route: it names no server, so listing it as one would offer the user a route
    /// that cannot be used.
    fn declares_connection(&self) -> bool {
        !self.base_url.trim().is_empty()
            || !self.model.trim().is_empty()
            || self.api_key.is_some()
            || self.api_key_env.is_some()
    }

    /// What to call this route on screen: the `name` this config chose, else [`DEFAULT_ROUTE`].
    ///
    /// A label, never an identity. The id stays [`DEFAULT_ROUTE`] so `--route default`, a
    /// `[vision] route` written before this key existed and a session pinned to `default` keep
    /// resolving; the label is an *extra* spelling that also resolves (`#735`).
    pub fn label(&self) -> &str {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_ROUTE)
    }
}

/// A route with its name attached and the route table itself stripped off, so what is left
/// is exactly one provider's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedRoute {
    pub name: String,
    /// What this route is called on screen (`#735`). The `[provider]` route's `name` key, or the
    /// route's own name for a `[[provider.route]]` — never empty, never an identity: `name` is
    /// what a request and a pin use, `label` is what a person reads.
    pub label: String,
    /// `[[provider.route]] max_parallel` (`#171`); `None` takes the profile's default.
    pub max_parallel: Option<usize>,
    /// `[[provider.route]] group` (`#171`): routes that are one server's worth of slots.
    pub group: Option<String>,
    pub config: ProviderConfig,
}

impl NamedRoute {
    /// What a flare run may assume about this route when the config says nothing: a local server
    /// serves one model at a time (llama-swap swaps rather than multiplying), and an API's limit
    /// is rate and spend.
    ///
    /// `#3238`: the capacity is declared on the **profile** that serves the backend, because the
    /// number is a fact about an account and a manifest can state it — asking "is the profile
    /// literally named `openai`?" landed every case wrong: `ollama-cloud` (the wizard's cloud
    /// preset) got one lane and a serialized fan-out, while the same `openai` profile pointed at a
    /// local Ollama got four lanes for one box. So:
    ///
    ///   1. a route whose address is this machine or the LAN gets one lane, whatever its profile
    ///      says — a single box serves one model at a time and no manifest can overrule that;
    ///   2. otherwise the profile's own [`ProviderProfile::max_parallel`], which `#3238` added to
    ///      the built-ins (`openai` 4, `ollama-cloud` 3, `custom`/`llamacpp` 1) and which a plugin
    ///      manifest may state for a backend whose account differs;
    ///   3. otherwise the name test this method was, kept only as the fallback for a profile nobody
    ///      describes.
    pub fn default_parallel(&self) -> usize {
        self.default_parallel_from(&[])
    }

    /// [`default_parallel`](Self::default_parallel) with the plugin profiles the caller has in
    /// scope (`#3238`). A manifest that declares `max_parallel` wins here; the built-ins and the
    /// name fallback are the same either way, so a caller with no profiles gets a sane answer.
    pub fn default_parallel_from(&self, profiles: &[crate::provider::ProviderProfile]) -> usize {
        // A local server cannot multiply: one model at a time is what the box holds, and a
        // profile that says four does not make a second GPU appear.
        if crate::vision::is_local_url(&self.config.base_url) {
            return 1;
        }
        let profile = self.config.profile.as_deref().unwrap_or("openai");
        if let Ok(resolved) = crate::provider::ProviderProfile::resolve(profile, profiles) {
            if let Some(lanes) = resolved.max_parallel {
                return lanes.max(1);
            }
        }
        if profile.eq_ignore_ascii_case("openai") {
            4
        } else {
            1
        }
    }

    /// How many flares this route may run at once, with `0` read as `1`.
    pub fn parallel(&self) -> usize {
        self.parallel_from(&[])
    }

    /// [`parallel`](Self::parallel) with the resolved profiles in reach (`#3238`).
    pub fn parallel_from(&self, profiles: &[crate::provider::ProviderProfile]) -> usize {
        self.max_parallel
            .unwrap_or_else(|| self.default_parallel_from(profiles))
            .max(1)
    }

    /// The two route keys that are about flares rather than the wire (`#171`), attached after
    /// construction because the default route has neither.
    pub fn with_flare_shape(mut self, max_parallel: Option<usize>, group: Option<String>) -> Self {
        self.max_parallel = max_parallel;
        self.group = group;
        self
    }

    fn new(name: &str, config: &ProviderConfig) -> Self {
        // The label is read before the route table is stripped off, because `[provider] name` is
        // exactly the field this constructor is asked about (`#735`).
        let label = if name == DEFAULT_ROUTE {
            config.label().to_string()
        } else {
            name.to_string()
        };
        let mut config = config.clone();
        config.route.clear();
        config.fallback = None;
        config.aux = None;
        config.delegate = None;
        // `#2785`: and the three route-naming keys `#799` added, which this constructor was never
        // told about. Left on, a named route carried `approver`, `title` and `judge` — so
        // `declared_routes` and `chain` read a route table that belongs to no route, and the doc
        // comment's "what is left is exactly one provider's settings" was not true.
        config.approver = None;
        config.title = None;
        config.judge = None;
        // `#3137`: and the table `#3007` added beside those three — a route carrying the whole
        // `[provider.roles]` map read as if every entry belonged to it, which is the same
        // violation of "exactly one provider's settings" the three keys above were.
        config.roles.clear();
        Self {
            name: name.to_string(),
            label,
            max_parallel: None,
            group: None,
            config,
        }
    }

    /// `[provider]` keeps the messages it has always had; a named route says which one.
    fn require_endpoint(&self, source: ChainSource) -> Result<()> {
        let plain = self.name == DEFAULT_ROUTE && source == ChainSource::Default;
        let missing = |key: &str, hint: &str| {
            Error::Config(if plain {
                format!("provider.{key} is not set {hint}")
            } else {
                format!("route `{}` has no {key}", self.name)
            })
        };
        if self.config.base_url.trim().is_empty() {
            return Err(missing(
                "base_url",
                "(config file or ECLIPSE_BASE_URL); run `eclipse config init`",
            ));
        }
        if self.config.model.trim().is_empty() {
            return Err(missing("model", "(config file or ECLIPSE_MODEL)"));
        }
        Ok(())
    }
}

/// The route a person's word names: its `name` first, then its label.
///
/// Ids before labels, always: a label that happens to equal another route's id must not shadow
/// it. [`Config::validate_routes`] refuses that collision anyway, and this order is why the
/// refusal can be a plain error instead of a "which one did you mean" prompt (`#735`).
pub fn find_route<'a>(routes: &'a [NamedRoute], wanted: &str) -> Option<&'a NamedRoute> {
    let wanted = wanted.trim();
    routes
        .iter()
        .find(|route| route.name == wanted)
        .or_else(|| routes.iter().find(|route| route.label == wanted))
}

/// Where a run's chain of routes came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainSource {
    /// No `fallback`, no pin: `[provider]` alone, exactly as before routes existed.
    Default,
    /// `[provider] fallback`: tried in order on a transient failure.
    Fallback,
    /// `--route` or `ECLIPSE_ROUTE`: one route, and no falling back from it.
    Pinned,
}

/// The routes one run will use, in order.
#[derive(Debug, Clone, PartialEq)]
pub struct Chain {
    pub routes: Vec<NamedRoute>,
    pub source: ChainSource,
    /// The route `[provider] aux` names; `None` when unset, which means the first of `routes`.
    pub aux: Option<NamedRoute>,
    /// The route `[provider] delegate` names; `None` when unset, which means the first of `routes`.
    pub delegate: Option<NamedRoute>,
    /// The route `[provider] approver` names (`#799`); `None` means `aux`, then the first route.
    pub approver: Option<NamedRoute>,
    /// The route `[provider] title` names (`#799`); `None` means `aux`, then the first route.
    pub title: Option<NamedRoute>,
    /// The route `[provider] judge` names (`#799`); `None` means `aux`, then the first route.
    pub judge: Option<NamedRoute>,
}

impl Chain {
    /// Which route each role uses: the one answer `config show`, `/status` and the panel share.
    pub fn roles(&self) -> Vec<crate::router::RoleRoute> {
        crate::router::role_table(
            self.aux.as_ref().map(|r| r.name.as_str()),
            self.delegate.as_ref().map(|r| r.name.as_str()),
            self.approver.as_ref().map(|r| r.name.as_str()),
            self.title.as_ref().map(|r| r.name.as_str()),
            self.judge.as_ref().map(|r| r.name.as_str()),
            self.routes.first().map_or("", |r| r.name.as_str()),
            self.source == ChainSource::Pinned,
        )
    }
}

/// `api_key_env` (and an explicit override) resolved against `env`. Kept as one function so
/// `[provider]` and every route follow the same rule: the named variable beats a literal key.
fn apply_key_env(cfg: &mut ProviderConfig, env: EnvFn, explicit: Option<String>) {
    if let Some(v) = explicit {
        cfg.api_key = Some(v);
    } else if let Some(name) = cfg.api_key_env.clone() {
        if let Some(v) = env(&name) {
            cfg.api_key = Some(v);
        }
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            name: None,
            base_url: String::new(),
            api_key: None,
            api_key_env: None,
            model: String::new(),
            temperature: None,
            tool_images: ToolImages::default(),
            timeout_secs: 120,
            stream: true,
            max_retries: 3,
            retry_after_send: false,
            retry_base_delay_ms: 2000,
            soft_trip_after: crate::route_health::DEFAULT_SOFT_TRIP_AFTER,
            cooldown_secs: 0,
            context_budget_tokens: 0,
            window_tokens: 0,
            max_tokens: None,
            profile: None,
            top_p: None,
            seed: None,
            stop: None,
            reasoning_effort: None,
            parallel_tool_calls: None,
            vision: None,
            tool_choice: None,
            max_parallel: None,
            extra_body: None,
            fallback: None,
            aux: None,
            approver: None,
            title: None,
            judge: None,
            delegate: None,
            roles: std::collections::BTreeMap::new(),
            route: Vec::new(),
        }
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            // The same URL the redacted TOML scrubs: a `{cfg:?}` in a panic message must not be
            // the one place a gateway password survives.
            .field(
                "base_url",
                &redact_url(&self.base_url).unwrap_or_else(|| self.base_url.clone()),
            )
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("api_key_env", &self.api_key_env)
            .field("model", &self.model)
            .field("temperature", &self.temperature)
            .field("timeout_secs", &self.timeout_secs)
            .field("stream", &self.stream)
            .field("max_retries", &self.max_retries)
            .field("retry_after_send", &self.retry_after_send)
            .field("retry_base_delay_ms", &self.retry_base_delay_ms)
            .field("context_budget_tokens", &self.context_budget_tokens)
            .field("window_tokens", &self.window_tokens)
            .field("vision", &self.vision)
            .field("fallback", &self.fallback)
            .field("aux", &self.aux)
            .field("delegate", &self.delegate)
            .field("route", &self.route)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Stop the run after this many consecutive tool calls that could not be used (an unknown
    /// tool, or arguments that are not JSON). 0 disables it, which is the default: a model that
    /// slips once should get another chance, and only a repeat is a pattern.
    pub max_consecutive_malformed_tool_calls: usize,
    /// `#1632`: how many times one call may repeat *unchanged* — same tool, same arguments —
    /// before the run says so, and twice this before it stops. Default 3, because the guard above
    /// only sees calls that could not be used, while a perfectly valid call repeated is the
    /// commoner degeneration: it parses, it runs, it returns the same answer, and nothing tells
    /// the model that asking again will not help. 0 disables it.
    ///
    /// `#1745`: the same number governs the two shapes a streak cannot see. A cycle of calls —
    /// A, B, A, B — is counted in laps instead of in a row, and one call asked again and again in
    /// a turn with an answer that keeps changing is counted by its rate. Both are multiples of
    /// this value rather than settings of their own: the judgement is the same one.
    pub max_identical_tool_calls: usize,
    pub system_prompt: String,
    /// How many model <-> tool round trips one turn may take. No cap by default: the same
    /// default Hermes' engine uses, and the honest one, because the number that is right for a
    /// one-line answer is not the number that is right for a file-plus-tests-plus-a-retry. A cap
    /// is a policy for the box it runs on, so it is set there, not imposed here.
    #[serde(
        default = "unlimited_turns",
        deserialize_with = "de_turn_limit",
        serialize_with = "ser_turn_limit"
    )]
    pub max_iterations: usize,
    /// A JSON Schema every reply must satisfy, as a path (relative to the working directory, like
    /// `workspace_root`) or an inline JSON document. A default for `eclipse run`; a schema is a
    /// contract, not a chat setting, so the interactive surfaces ignore it.
    #[serde(deserialize_with = "empty_is_none")]
    pub output_schema: Option<String>,
    /// Truncate a single context file past this many characters (head and tail kept, with a
    /// visible marker). 0 = no per-file cap.
    pub context_file_max_chars: usize,
    /// Ceiling across every context file; whole files are dropped past it, broadest first,
    /// and `eclipse context show` says which. 0 = no cap.
    pub context_files_budget_chars: usize,
    /// Include prompts, arguments and results in tracing spans. Off by default: the
    /// transcript is already readable; the spans exist for timing and routing.
    pub trace_content: bool,
    /// Which standing prompt blocks ride after `system_prompt` (`#244`): `auto` (the default) takes
    /// every block whose gate matches the model, a list names them, `off` sends none. The library is
    /// [`crate::prompt_blocks`]; `config check` prints what this model is actually being told.
    pub prompt_blocks: crate::prompt_blocks::Choice,
    /// What a run does when the workspace it wrote into declares a verification recipe
    /// (`.eclipse/environment.json`) and that recipe does not pass (`#1229`): `off` says nothing,
    /// `warn` states the outcome and lets the run end, `block` hands a failing phase back to the
    /// model — twice at most — before the run may finish. `unverified` is stated in both modes and
    /// never blocks: it is the report that nothing was proven, not a failure to fix.
    pub verify_gate: crate::verify_gate::Gate,
    /// `#3015`: the wall clock for one turn — a model reply plus the tool calls it leads to.
    /// `0` (the default) is no bound, which is what every run had before this key. On expiry the
    /// turn ends with its own reason and the reply is the summary of what got done, so the
    /// work already paid for is not dropped (`RunOptions::turn_timeout` overrides it per run).
    pub turn_timeout_secs: u64,
}

/// No cap. `usize::MAX` rather than an `Option` so every caller that multiplies, counts or
/// compares a budget keeps working: `for turn in 0..budget` simply never reaches the end.
fn unlimited_turns() -> usize {
    usize::MAX
}

/// A turn budget is written as a number when someone wants a cap and as a word when they do not.
/// `0` and `-1` mean no cap too — they are what people type when they mean "off", and answering
/// "your run gets one request" would be a trap.
fn de_turn_limit<'de, D>(d: D) -> std::result::Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Number(i64),
        Word(String),
    }
    let n = match Raw::deserialize(d)? {
        Raw::Number(n) => n,
        Raw::Word(word) => match word.trim().to_ascii_lowercase().as_str() {
            "unlimited" | "none" | "null" | "inf" | "infinite" | "infinity" | "∞" => 0,
            other => other.parse::<i64>().map_err(|_| {
                serde::de::Error::custom(format!(
                    "`max_iterations` takes a whole number or `unlimited`, not `{other}`"
                ))
            })?,
        },
    };
    Ok(if n <= 0 {
        unlimited_turns()
    } else {
        n as usize
    })
}

/// Printed as the word, so `config show` and the starter file both say what they mean instead of
/// `18446744073709551615`.
fn ser_turn_limit<S>(value: &usize, s: S) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    if *value == usize::MAX {
        s.serialize_str("unlimited")
    } else {
        s.serialize_u64(*value as u64)
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_prompt:
                "You are a helpful personal assistant running locally on the user's machine. \
Use tools only when they are needed, and explain briefly what you did."
                    .into(),
            max_iterations: unlimited_turns(),
            output_schema: None,
            max_consecutive_malformed_tool_calls: 0,
            max_identical_tool_calls: 3,
            context_file_max_chars: crate::context_files::DEFAULT_MAX_FILE_CHARS,
            context_files_budget_chars: crate::context_files::DEFAULT_BUDGET_CHARS,
            trace_content: false,
            prompt_blocks: crate::prompt_blocks::Choice::Auto,
            verify_gate: crate::verify_gate::Gate::Warn,
            turn_timeout_secs: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    /// File tools are confined to this directory. Defaults to the current directory.
    ///
    /// `workspace_root = ""` is no directory, not `~/.eclipse` (`#1926`, [`empty_path_is_none`]).
    #[serde(deserialize_with = "empty_path_is_none")]
    pub workspace_root: Option<PathBuf>,
    pub read_file: Policy,
    /// The `search_files` tool: a read-only walk of the workspace. `allow` for the same reason as
    /// `read_file` — the tree it walks is confined, and a prompt per search is the noise that
    /// teaches people to approve without reading.
    pub search_files: Policy,
    pub write_file: Policy,
    /// Above this many bytes, clobbering an existing file with `write_file` needs `force`.
    /// A rewrite carries the whole file as a tool-call argument, and that argument stays in the
    /// conversation for the rest of the session — the single most expensive way to change a line.
    /// `0` switches the guard off.
    #[serde(default = "default_rewrite_guard")]
    pub rewrite_guard_bytes: usize,
    /// The `patch` tool: a targeted edit of a file that already exists. Same default as
    /// `write_file`, because it is the same side effect, more carefully aimed.
    pub patch: Policy,
    /// Whether `write_file` and `patch` format what they wrote (`#1619`): `auto` runs the project's
    /// own `format` command from `.eclipse/environment.json`, then the built-in table, for a
    /// project whose own files say it wants a formatter; `off` stops all of it, in every project.
    /// A formatter never fails an edit — it is a sentence on the result, not a verdict on the write.
    pub format: crate::format::Mode,
    /// The `diagnostics` tool (`#1620`): run the project's own declared `build` command and report
    /// only the findings it locates in files this run wrote. `allow` by default — it is the point of
    /// the feature, and it inherits the gate's own rule rather than adding a second one: the command
    /// it runs is project data, so the `shell` consent still decides whether it may run at all
    /// (`#1272`). `deny` switches off both the tool and the run-end rung.
    pub diagnostics: Policy,
    /// The `memory` tool: write a durable fact to `MEMORY.md`, which is loaded into every later
    /// system prompt of the session. `ask` by default: clean writes still run silently, and only
    /// writes carrying a verbatim run from a tool result in the same turn prompt (`#482`).
    /// `allow` skips the taint check; `deny` disables the tool.
    pub memory: Policy,
    pub shell: Policy,
    pub fetch: Policy,
    /// The `web_search` tool: ask a SearXNG instance. `ask` by default, like `fetch` — it is a
    /// request to the network that the model, not the person, decided to make.
    pub search: Policy,
    /// The five browser tools (`#1725`): one key, not five.
    ///
    /// A browser is one capability, and the question a person is answering when they choose here
    /// is whether an agent may drive the browser they are logged into — not whether "click" is
    /// safer than "type". Five keys would be five ways to half-enable it: `type` allowed with
    /// `click` denied is a browser that cannot log in, and one config line is one decision somebody
    /// can actually make. `ask` by default for the reason `fetch` and `search` ask: a page the
    /// model chose to open is a request the person did not type this turn. `deny` (or an empty
    /// `[browser] url`) removes all five.
    pub browser: Policy,
    /// The `script` tool, which runs a file from the scripts directory. `ask` by default: a
    /// script is arbitrary code, and one the agent wrote itself is no more trustworthy for it.
    /// A bare `{"list": true}` is a read of a directory the user owns and is not asked about.
    pub script: Policy,
    /// `#3013`: the scripts that may run without asking, by the name a caller types
    /// (`backup/run.sh`). The global `[tools] script` stays the rule for every other one, so an
    /// install that grants nothing here asks about all of them, and a grant for one script never
    /// widens another. A `{"list": true}` is a read either way and is never asked about.
    pub script_allow: Vec<String>,
    /// The `execute_code` tool: a short program written for one job, run from a temporary file
    /// that is deleted afterwards, with a bridge back to the registry so the program can call
    /// tools. `ask` by default: it is arbitrary code, and a bridge makes it more useful, not
    /// more trustworthy.
    pub execute_code: Policy,
    /// `#1639`: the tools a script may call from inside **one** `execute_code` execution, under
    /// the single approval that started it. The card names this list; a nested call that is not
    /// here is refused and the script carries on, and one that is here runs without a second
    /// card. `[]` grants nothing, so the execution can compute but not compose.
    ///
    /// Durable-state tools (`skill_manage`, `cronjob_manage`, `question`, `speak`, `transcribe`,
    /// `delegate`) are dropped from this list with a sentence even when a config names one, and
    /// `memory` is granted for its read actions only: the persistence boundary sits below this
    /// key. See [`crate::tools_compose`].
    #[serde(default = "default_compose")]
    pub compose: Vec<String>,
    /// The `delegate` tool, which hands a job to a child agent. `ask` by default: a child
    /// spends tokens, possibly on a bigger model than the one you are talking to, and may run
    /// tools of its own.
    pub delegate: Policy,
    /// Whether the shell asks about every command or only about the dangerous ones.
    pub shell_ask: ShellAsk,
    /// Ceiling for `shell`, `script` and `execute_code`: they are the same kind of thing, a
    /// process the agent started, and one ceiling keeps them honest with each other. A call may
    /// pass a shorter `timeout`; a longer one is capped here (`#2378`).
    pub shell_timeout_secs: u64,
    /// If non-empty, `shell` only runs these program names, without a shell.
    pub shell_allowlist: Vec<String>,
    /// `#2996`: the grants an `Always` answer on the approval card records, so the next run does
    /// not ask again. A tool name (`web_search`) or `shell:<program>` — never a bare `shell`,
    /// which [`crate::tools_allowlist::always_grants`] refuses, and never `script` or
    /// `execute_code`, which the same reader refuses because what they run is a program the model
    /// chose. `shell_allowlist` is never written to by a card: that key flips `shell` into
    /// deny-everything-else mode, so a keypress must not be able to turn it on.
    pub always_allow: Vec<String>,
    /// What a `shell` command can reach: `off` (a plain process), `process` (a private PID
    /// namespace, filesystem unchanged) or `fs` (also a read-only filesystem). `process` by
    /// default. Any mode but `off` needs bubblewrap, and refuses to run without it rather
    /// than quietly running unsandboxed.
    pub shell_isolate: ShellIsolate,
    /// Paths bound read-write in `fs` mode, beyond the workspace and the scripts directory.
    /// `~` is the home directory. A cargo build needs `~/.cargo` here.
    pub shell_isolate_writable: Vec<PathBuf>,
    /// Paths replaced by an empty directory in `fs` mode, so their contents cannot be read.
    /// `~` is the home directory.
    pub shell_isolate_hide: Vec<PathBuf>,
    /// Whether `fs` mode keeps the network. `true` by default: a build needs it, and a task
    /// that only edits files can turn it off.
    pub shell_isolate_network: bool,
    /// Hard memory ceiling (`memory.max`) for one `shell`, `script` or `execute_code` call under
    /// cgroup v2, in MiB. `4096` (4 GiB) by default; refused below 16 MiB or above 1 TiB.
    pub shell_memory_max_mb: u64,
    /// Hard process/thread ceiling (`pids.max`) for one `shell`, `script` or `execute_code` call
    /// under cgroup v2. `512` by default; refused below 4 or above 1 048 576.
    pub shell_pids_max: u64,
    pub fetch_timeout_secs: u64,
    /// `text` (default) converts HTML responses to plain text; `raw` returns the source.
    /// The model can override per call with `{"raw": true|false}`.
    pub fetch_html: FetchHtml,
    /// Tool output is truncated to this many bytes before reaching the model.
    pub max_output_bytes: usize,
    /// How many of one turn's tool calls may run at the same time. 1 (the default) runs them
    /// one after another; 0 is treated as 1. Results are committed in the order the model
    /// emitted the calls, whatever this is set to.
    pub concurrency: usize,
    /// Tools to remove entirely, whatever their policy says. Not offered to the model, and a
    /// call that names one is refused — the point is that a hallucinated call cannot slip
    /// through. Stronger than `deny`: it also survives a plugin claiming the name.
    pub disabled: Vec<String>,
    /// Tools that stay registered and callable but are **not** described in the request, so they
    /// cost no tokens until they are needed. `tool_search` finds them by keyword,
    /// `tool_describe` gives their arguments, and `tool_call` runs them — all three through the
    /// same policy, approval and hook path as a direct call, so deferring a tool moves it out of
    /// the prompt and changes nothing else. `"*"` defers everything registered, and a trailing
    /// `*` is a prefix. A pattern is matched against a tool's **name** and against its **source**
    /// (`plugin:mcp:<server>`), because MCP tools keep the names their server published and so
    /// cannot be deferred by name (`#351`).
    ///
    /// The shipped default is `plugin:mcp:*`: an MCP server is where forty tools come from, and
    /// forty schemas in every request is four thousand tokens of promise. Plugins that declare a
    /// handful of tools stay visible; anything can be deferred or un-deferred explicitly.
    #[serde(default = "default_deferred")]
    pub deferred: Vec<String>,
    /// The three tools that reach the deferred ones. `allow` by default: none of them has a
    /// side effect of its own, and `tool_call` is a router — the tool it routes *to* is what
    /// the policy and the approval prompt are about, so asking twice would only train the user
    /// to hold down Enter.
    pub tool_search: Policy,
    pub tool_describe: Policy,
    pub tool_call: Policy,
}

/// The secrets under `$HOME` that `fs` mode empties by default: what an injected command would
/// look for first, and none of which a build needs.
///
/// The state directory is deliberately absent: it holds the scripts directory, which every run
/// writes into, so a hide over it would be dropped every time and the status line would carry a
/// warning that never means anything. A profile that keeps its own state elsewhere can add it.
/// The paths `[tools] shell_isolate_hide` names when the file says nothing.
///
/// Public because the sandbox has to tell "this machine does not have `~/.aws`" from "you spelled
/// your own hide wrong": the first is a suggestion that missed, the second leaves a file the
/// person believes is withheld (#552).
pub fn default_hidden_paths() -> Vec<PathBuf> {
    ["~/.ssh", "~/.gnupg", "~/.aws", "~/.hermes"]
        .iter()
        .map(PathBuf::from)
        .collect()
}

/// 32 KB: large enough that no honest one-shot rewrite trips it (a README, a config file, a
/// script), small enough that the files worth patching — a single-file app, a long document —
/// are guarded. A rewrite of something bigger is a decision, not an accident.
/// MCP tools are deferred out of the box (`#351`): an MCP server is where forty tools come from,
/// and forty schemas in every request is four thousand tokens of promise. Matched against the
/// tool's source label (`plugin:mcp:<server>`), not its name — MCP tools keep the name the server
/// published (`#373`), so `mcp_*` would match nothing.
fn default_deferred() -> Vec<String> {
    vec!["plugin:mcp:*".to_string(), "config:mcp:*".to_string()]
}

fn default_rewrite_guard() -> usize {
    32 * 1024
}

/// `#1639`: the safe set a script may call, for a config that does not say.
fn default_compose() -> Vec<String> {
    crate::tools_compose::default_compose()
}

pub const DEFAULT_SHELL_MEMORY_MAX_MB: u64 = 4096;
pub const SHELL_MEMORY_MIN_MB: u64 = 16;
pub const SHELL_MEMORY_MAX_MB: u64 = 1024 * 1024;
pub const DEFAULT_SHELL_PIDS_MAX: u64 = 512;
pub const SHELL_PIDS_MIN: u64 = 4;
pub const SHELL_PIDS_MAX: u64 = 1_048_576;

impl ToolsConfig {
    /// Reject absurd cgroup ceilings at load time rather than discovering mid-run that the kernel
    /// OOM-kills `sh` on startup or refuses every fork (`#242`).
    pub fn validate(&self) -> Result<()> {
        if self.shell_memory_max_mb < SHELL_MEMORY_MIN_MB
            || self.shell_memory_max_mb > SHELL_MEMORY_MAX_MB
        {
            return Err(Error::Config(format!(
                "tools.shell_memory_max_mb: {} MiB is out of range; use between \
                 {SHELL_MEMORY_MIN_MB} and {SHELL_MEMORY_MAX_MB} MiB \
                 ({DEFAULT_SHELL_MEMORY_MAX_MB} is the default)",
                self.shell_memory_max_mb
            )));
        }
        if self.shell_pids_max < SHELL_PIDS_MIN || self.shell_pids_max > SHELL_PIDS_MAX {
            return Err(Error::Config(format!(
                "tools.shell_pids_max: {} is out of range; use between {SHELL_PIDS_MIN} and \
                 {SHELL_PIDS_MAX} ({DEFAULT_SHELL_PIDS_MAX} is the default)",
                self.shell_pids_max
            )));
        }
        // `#2609`: an allowlist that names an interpreter is not a restriction, it is "run
        // arbitrary code" written down. Refused at load rather than warned about, because a config
        // that *claims* to be constrained and is not is worse than one with no list at all.
        if let Some(bad) = crate::tools_allowlist::check_list(&self.shell_allowlist)
            .into_iter()
            .next()
        {
            return Err(Error::Config(format!("tools.{}", bad.message())));
        }
        Ok(())
    }
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            workspace_root: None,
            read_file: Policy::Allow,
            search_files: Policy::Allow,
            // The file tools confine every path to the workspace (and the scripts directory) and
            // refuse the rest, so the refusal — not a prompt — is what keeps them honest. Asking
            // on top of a boundary that already holds is the noise that teaches `y`.
            write_file: Policy::Allow,
            rewrite_guard_bytes: default_rewrite_guard(),
            patch: Policy::Allow,
            format: crate::format::Mode::Auto,
            // `#1620`: `allow`, because the tool is the feature and it inherits the gate's consent
            // rule instead of adding one — `shell` still decides whether the command runs.
            diagnostics: Policy::Allow,
            memory: Policy::Ask,
            shell: Policy::Ask,
            fetch: Policy::Ask,
            // Search reaches the network on the model's initiative, like `fetch`, so it asks for
            // the same reason. An instance the user configured is still a request the user did
            // not type this turn.
            search: Policy::Ask,
            // `#1725`: a browser is a request to the network on the model's initiative, like
            // `fetch` and `search`. One key for the five tools: the capability is one thing.
            browser: Policy::Ask,
            script: Policy::Ask,
            script_allow: Vec::new(),
            execute_code: Policy::Ask,
            // `#1639`: config-declared, because widening it is a config edit rather than a
            // release. A durable-state name in this list is dropped and reported, not honoured.
            compose: default_compose(),
            delegate: Policy::Ask,
            shell_ask: ShellAsk::Dangerous,
            shell_timeout_secs: 30,
            shell_allowlist: Vec::new(),
            always_allow: Vec::new(),
            shell_isolate: ShellIsolate::Process,
            shell_isolate_writable: Vec::new(),
            shell_isolate_hide: default_hidden_paths(),
            shell_isolate_network: true,
            shell_memory_max_mb: DEFAULT_SHELL_MEMORY_MAX_MB,
            shell_pids_max: DEFAULT_SHELL_PIDS_MAX,
            fetch_timeout_secs: 20,
            fetch_html: FetchHtml::Text,
            max_output_bytes: 32 * 1024,
            concurrency: 1,
            disabled: Vec::new(),
            deferred: default_deferred(),
            tool_search: Policy::Allow,
            tool_describe: Policy::Allow,
            tool_call: Policy::Allow,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionsConfig {
    /// Defaults to `<state_dir>/sessions`. `""` is no directory rather than `~/.eclipse` (`#1926`).
    #[serde(deserialize_with = "empty_path_is_none")]
    pub dir: Option<PathBuf>,
    /// Default for `sessions prune --keep-days`: delete sessions whose last activity is
    /// older than this many days. 0 = disabled. Applied unattended only if `auto_prune`.
    pub retention_keep_days: u64,
    /// Default for `sessions prune --keep-count`: keep only the newest N sessions.
    /// 0 = disabled. Applied unattended only if `auto_prune`.
    pub retention_keep_count: usize,
    /// Apply the retention limits when the CLI starts (`run` and the REPL), before the
    /// prompt. Off by default. It deletes only if at most 10 sessions would go; otherwise
    /// it warns and deletes nothing. With both limits 0 it does nothing. The web dashboard
    /// never prunes.
    pub auto_prune: bool,
    /// How long a run waits for another *process* to release the same session before it
    /// fails. 0 = do not wait at all (fail on the first refusal).
    pub lock_wait_secs: u64,
    /// Name sessions: a name derived from the opening message before the first request, and at
    /// most one small-model call per session to replace it with a better one. The call goes to
    /// `provider.aux` when there is one, so it costs the cheap route and never the turn's model.
    pub autotitle: bool,
}

impl Default for SessionsConfig {
    fn default() -> Self {
        Self {
            dir: None,
            retention_keep_days: 0,
            retention_keep_count: 0,
            auto_prune: false,
            lock_wait_secs: 30,
            autotitle: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    pub host: String,
    pub port: u16,
    /// Dashboard login secret, generated by `config init`. The dashboard refuses to
    /// start without one.
    #[serde(deserialize_with = "empty_is_none")]
    pub auth_token: Option<String>,
    /// How long a browser stays signed in. `0` is read as the default rather than as
    /// "expire immediately", which would make the dashboard unusable.
    pub session_ttl_hours: u64,
    /// Which profile the dashboard serves when neither `--profile` nor `ECLIPSE_PROFILE`
    /// names one. `None` means the `default` profile.
    #[serde(deserialize_with = "empty_is_none")]
    pub default_profile: Option<String>,
    /// How reasoning is drawn in the page: `folded` (default), `full` or `hidden`. `hidden`
    /// draws no block at all while the text stays in the session; the page's own fold-all
    /// control still opens what is drawn.
    pub reasoning_display: ReasoningDisplay,
    /// How tool calls are drawn in the page: `folded` (default), `full` (open with the arguments)
    /// or `hidden` (no card at all, while every call stays in the session) (`#1626`).
    pub tool_display: ToolDisplay,
    /// `#813`: whether the dashboard draws a terminal pane and answers its socket. Off by
    /// default — a mode nobody can see must not be reachable. With it off the header has no
    /// toggle and the socket closes `4404` with a sentence naming this key.
    pub terminal: bool,
    /// `#1350`: whether the file pane may write — upload a file into the workspace, and remove one.
    ///
    /// Off by default, for the same reason `terminal` is: it is a capability the page did not have,
    /// and the failure it adds is a hostile page rather than a slip of the mouse. With it off the
    /// pane draws neither control and both routes answer with a sentence naming this key. With it on
    /// a remove still moves the file to `<state>/trash/<timestamp>/…` rather than unlinking it, and
    /// an upload refuses to overwrite without being told twice.
    pub files_write: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 8787,
            auth_token: None,
            session_ttl_hours: DEFAULT_SESSION_TTL_HOURS,
            default_profile: None,
            reasoning_display: ReasoningDisplay::default(),
            // `#1626`: what the page has always drawn, until the file asks for less.
            tool_display: ToolDisplay::default(),
            terminal: false,
            files_write: false,
        }
    }
}

/// `[gateway]`: the one long-lived process that keeps the whole thing running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewayConfig {
    /// How often the gateway runs the update check and logs what it found. Log-only: a version
    /// change is a decision, and the gateway is not the place to make it. `0` turns the check
    /// off.
    pub check_interval_hours: u64,
    /// How long a session created by `POST /v1/chat/completions` is kept. The loop stores every
    /// turn, so each API call leaves one behind; they are tagged `api` and swept after this many
    /// hours, so a script polling the endpoint cannot fill the store. `0` keeps them forever.
    #[serde(default = "default_api_session_ttl_hours")]
    pub api_session_ttl_hours: u64,
    /// Long-poll timeout in seconds for the Telegram bot adapter's `getUpdates` calls (`#509`).
    /// Clamped to `1..=50` (Telegram's own ceiling); the hard client-side HTTP timeout is 10 s
    /// higher so a wedged poll always resets instead of hanging forever.
    #[serde(default = "default_telegram_poll_timeout_secs")]
    pub telegram_poll_timeout_secs: u64,
    /// How a tool call is drawn in the gateway lanes' progress block — Telegram's per-call rows
    /// (`#1626`): `folded` (default), `full` (the call plus its arguments, clipped) or `hidden`
    /// (the progress block keeps the commentary and the answer, and draws no call).
    pub tool_display: ToolDisplay,
    /// How much of the progress block the gateway lanes draw — Telegram's running log (`#2508`):
    /// `full` (default) is the block as every release before the key drew it, `quiet` is the call
    /// rows alone, and `off` draws no block at all and leaves the answer.
    pub progress_display: ProgressDisplay,
}

pub fn default_api_session_ttl_hours() -> u64 {
    24
}

pub fn default_telegram_poll_timeout_secs() -> u64 {
    25
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            check_interval_hours: 6,
            api_session_ttl_hours: default_api_session_ttl_hours(),
            telegram_poll_timeout_secs: default_telegram_poll_timeout_secs(),
            tool_display: ToolDisplay::default(),
            progress_display: ProgressDisplay::default(),
        }
    }
}

/// How long a dashboard login lasts before the browser has to sign in again.
pub const DEFAULT_SESSION_TTL_HOURS: u64 = 12;

/// What the CLI does when a tool's policy is `ask`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Approval {
    /// Prompt. The default, and the only setting that lets you see what a tool is about to do.
    #[default]
    Ask,
    /// Never prompt: behave as if `--yes` were always passed.
    Auto,
    /// Ask the aux route (`#340`). An `ask`-policy call is put to a cheap model as **allow**,
    /// **deny** or **escalate**; only the escalate costs a card. A `deny` policy is untouched —
    /// the judge may clear a call that was going to be asked about, never widen the registry —
    /// and every doubt (a dead route, a timeout, an answer in the wrong words) escalates, because
    /// a timeout that read as "carry on" would be a command nobody approved.
    Smart,
}

/// Terminal behaviour. Every field here is read by the CLI; a setting nothing reads is a lie
/// in the starter config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CliConfig {
    /// Colour. `None` means decide from the stream: a terminal, and `NO_COLOR` unset.
    pub color: Option<bool>,
    /// Markdown in replies. `None` means on when colour is on, off when piping.
    pub markdown: Option<bool>,
    /// What an `ask` policy does. `"ask"` prompts, `"auto"` never does, `"smart"` asks the aux
    /// route first and escalates to you when it is unsure.
    pub approval: Approval,
    /// How many commands the REPL remembers for arrow-up.
    pub history_size: usize,
    /// What an interactive exit does to the screen.
    pub clear_on_exit: ClearOnExit,
    /// How reasoning is drawn: `folded` (default), `full` or `hidden`. `folded` reads exactly like
    /// the interfaces drew before the key existed; `hidden` draws no block at all while the text
    /// stays in the session. `/reasoning` still overrides it for the process, and never writes
    /// back to the file.
    pub reasoning_display: ReasoningDisplay,
    /// How tool calls are drawn: `folded` (default), `full` or `hidden` (`#1626`). `folded` reads
    /// exactly like the interfaces drew before the key existed; `full` adds the call's arguments;
    /// `hidden` draws no call row at all while every call stays in the session. There is no
    /// per-session dial for this one — a call row is not something a person asks to see mid-run.
    pub tool_display: ToolDisplay,
    /// How the MCP startup block is drawn: `lines` (default), `summary` or `off` (`#1322`). Nothing
    /// about what starts changes — only what is said while it starts. `off` never quiets a server
    /// that failed: a quiet flag must not make a broken server look like a fast one.
    pub mcp_startup: McpStartup,
    /// `#825`: how long a card waits for a person before the answer is a refusal by rule. `0`
    /// waits forever. One number for every surface that shows a card — the interface's modal, the
    /// browser's, and the plain terminal prompt — because "how long until nobody answers" is a
    /// property of the person, not of the front they happen to be sitting at.
    pub approval_timeout_secs: u64,
}

/// The default ceiling on a card, in seconds. Matches the constant the dashboard carried before
/// the key existed (`#825`), so a config that sets nothing behaves exactly as it did.
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 120;

impl CliConfig {
    /// [`approval_timeout_secs`](Self::approval_timeout_secs) as a duration, `None` for forever.
    ///
    /// The `0` spelling is the usual one in this file: a limit of zero is "no limit", not "give up
    /// immediately" — the latter is what a gate nobody wants would look like.
    pub fn approval_timeout(&self) -> Option<std::time::Duration> {
        (self.approval_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.approval_timeout_secs))
    }
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            color: None,
            markdown: None,
            approval: Approval::Ask,
            // Matches the constant the REPL used before this was configurable.
            history_size: 1000,
            clear_on_exit: ClearOnExit::Screen,
            reasoning_display: ReasoningDisplay::default(),
            // `#1626`: folded is what every release before the key drew.
            tool_display: ToolDisplay::default(),
            // `#1322`: drawn exactly as every release before the key did until the file asks for less.
            mcp_startup: McpStartup::default(),
            approval_timeout_secs: DEFAULT_APPROVAL_TIMEOUT_SECS,
        }
    }
}

/// How reasoning is drawn: `[cli] reasoning_display` and `[web] reasoning_display`.
///
/// A display choice is not behaviour, so it is never what a run *does* — but it is a
/// per-surface default a person sets once and keeps, which is the whole reason the key exists.
/// `folded` is the default and is exactly what the interfaces did before the key landed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningDisplay {
    /// Folded to a preview with a count — the default, byte-for-byte what every surface drew
    /// before the key existed.
    #[default]
    Folded,
    /// Every block drawn whole, never folded.
    Full,
    /// No block at all. The text is still stored in the session and in the request history,
    /// just not on screen — hiding a display is not discarding what the model said.
    Hidden,
}

impl ReasoningDisplay {
    /// The word a front end draws, in the same words `/reasoning` speaks.
    pub fn word(self) -> &'static str {
        match self {
            ReasoningDisplay::Folded => "folded",
            ReasoningDisplay::Full => "full",
            ReasoningDisplay::Hidden => "hidden",
        }
    }
}

/// How a tool call is drawn: `[cli] tool_display`, `[web] tool_display`, `[gateway] tool_display`.
///
/// `#1626`: the same three words as [`ReasoningDisplay`], deliberately — one vocabulary for "how
/// much of this does the screen show", so a person who has set one has set the other. The default
/// is `folded`, which is byte-for-byte what every surface drew before the key existed: the tool
/// call display is wanted, and this key exists to let a person *quiet* it rather than to replace
/// it. Hiding a display is never discarding the call: every lane still stores it in the session,
/// and the store is where to get it back (`eclipse sessions show`, the transcript, the log).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolDisplay {
    /// The call row with its phrase and preview — the default, and what shipped before this key.
    #[default]
    Folded,
    /// The call plus its arguments.
    Full,
    /// No call rows drawn at all. The calls are still recorded and still reachable.
    Hidden,
}

impl ToolDisplay {
    /// The word this mode is called in the file, for `config check`, `config docs` and the
    /// surfaces' own sentences.
    pub fn word(self) -> &'static str {
        match self {
            ToolDisplay::Folded => "folded",
            ToolDisplay::Full => "full",
            ToolDisplay::Hidden => "hidden",
        }
    }
}

/// How much of a gateway lane's progress block is drawn: `[gateway] progress_display`.
///
/// `#2508`: `tool_display` quiets the *call rows* and can hide them outright, but the block around
/// them — the model's commentary, the recall and retain lines, the notices — had no key at all, so
/// the quietest setting a file could ask for still read like a running log. This is the dial for the
/// block itself, in the same shape as every other display key: three words, the default drawing
/// exactly what shipped before the key existed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressDisplay {
    /// The block as every release before this key drew it: commentary, call rows, verdicts, the
    /// recall and retain lines, notices.
    #[default]
    Full,
    /// The call rows and nothing around them — no commentary, no verdicts, no memory lines, no
    /// notices. What `tool_display` still hides is the rows themselves.
    Quiet,
    /// No progress block at all: the chat sees the typing tick and then the answer.
    Off,
}

impl ProgressDisplay {
    /// The word this mode is called in the file, for `config check`, `config docs` and the
    /// block's own sentences.
    pub fn word(self) -> &'static str {
        match self {
            ProgressDisplay::Full => "full",
            ProgressDisplay::Quiet => "quiet",
            ProgressDisplay::Off => "off",
        }
    }
}

/// How the MCP startup block is drawn: `[cli] mcp_startup`.
///
/// A display choice, not behaviour — the same kind of key as `reasoning_display`. Every version
/// before it drew `starting mcp servers…`, one line per server as it started and one when it
/// settled; that is what `lines` still draws, so a file that sets nothing reads as it did. `off`
/// quiets the routine lines and keeps a server that failed to start: silence about a broken server
/// is the one thing this block must never do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpStartup {
    /// One line as each server starts, one as it settles — what every earlier release drew.
    #[default]
    Lines,
    /// Nothing while they start; one line naming how many servers and tools arrived.
    Summary,
    /// Nothing at all for a start that worked. A failure is still named.
    Off,
}

impl McpStartup {
    /// The word this mode is called in the file, for `config check` and `config docs`.
    pub fn word(self) -> &'static str {
        match self {
            McpStartup::Lines => "lines",
            McpStartup::Summary => "summary",
            McpStartup::Off => "off",
        }
    }
}

/// What an interactive exit does to the screen: `[cli] clear_on_exit`.
///
/// The interface draws in the terminal's ordinary buffer, so its last frame survives the process
/// and the shell prompt lands underneath it — which reads exactly like a crash. Clearing and
/// printing one line says which of the two happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClearOnExit {
    /// Clear the visible screen and keep the scrollback. The default: what was scrolled past is
    /// the reader's own copy/paste history, and this program deliberately does not own it.
    #[default]
    Screen,
    /// Clear the visible screen and the scrollback behind it.
    All,
    /// Clear nothing; the goodbye line is simply printed where the frame ended.
    Off,
}

/// How often the update notice asks the public repository for its latest commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateCheck {
    /// At most once a day. The default: a notice that arrives a month late is not a notice.
    #[default]
    Daily,
    Weekly,
    /// Never. No request is made, and nothing is cached.
    Off,
}

impl UpdateCheck {
    /// Seconds that must pass between two checks, `None` for `Off`.
    pub fn period_secs(self) -> Option<u64> {
        match self {
            UpdateCheck::Daily => Some(86_400),
            UpdateCheck::Weekly => Some(7 * 86_400),
            UpdateCheck::Off => None,
        }
    }
}

/// Which branch a *source* install follows: `[update] track`.
///
/// One name, because there is one long-lived branch and nothing else: `main` takes every topic
/// branch and every release. `release` and `main` are one ref by construction, so a second word
/// for the branch would be the confusion the branch model exists to end — the key names a track,
/// and a track names a branch. The key stays because a file from a two-branch shape carries it,
/// and a key that disappeared would be a file that no longer loads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Track {
    /// `main`: the branch topic branches land on and releases are cut from, and what every
    /// install did before the key existed. The default, and the only value.
    #[default]
    Release,
}

impl Track {
    /// The word the setting takes and the surfaces print.
    pub fn label(self) -> &'static str {
        match self {
            Track::Release => "release",
        }
    }

    /// The branch it follows. `release` is `main`; this is why the key names a track rather than
    /// making a person choose between two words for one branch.
    pub fn branch(self) -> &'static str {
        match self {
            Track::Release => "main",
        }
    }
}

/// `[hooks]`: which in-process loop hooks run, and their settings.
///
/// `order` is the composition order, and the only list: a hook that is not named in it does
/// not run, and a settings table for a hook that is not named in it is refused at load rather
/// than quietly never used. Absent, it is `["redact-secrets"]`; `order = []` runs nothing.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    pub order: Vec<String>,
    /// The `[hooks.<name>]` tables. Read as loose TOML so the parser drops nothing: every key
    /// here is checked by [`crate::hooks::validate`], which names the one that is wrong.
    #[serde(flatten)]
    pub settings: BTreeMap<String, toml::Value>,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            order: crate::hooks::DEFAULT_ORDER
                .iter()
                .map(|n| n.to_string())
                .collect(),
            settings: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for HooksConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `settings` is loose TOML for `[hooks.<name>]`, and a hook's table can hold a secret
        // (`api_key`, a `headers.Authorization`). `Config` derives `Debug`, so one `{cfg:?}` in a
        // panic message or a failing assertion would print it verbatim — the same reason
        // [`Dotenv`] writes its own — so every value goes through `redact` first (`#2051`).
        let settings: BTreeMap<&String, toml::Value> = self
            .settings
            .iter()
            .map(|(name, table)| {
                let mut table = table.clone();
                redact(&mut table);
                (name, table)
            })
            .collect();
        f.debug_struct("HooksConfig")
            .field("order", &self.order)
            .field("settings", &settings)
            .finish()
    }
}

/// `[update]`: the notice that says a newer commit exists. It is the only request this tool
/// makes that is neither a model call nor something the user asked for, so it has a switch.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    pub check: UpdateCheck,
    /// Which branch a *source* install follows: `release` is `main`, the only long-lived branch.
    /// The ref comes from here rather than from the checkout's upstream, so a checkout parked on
    /// a feature branch is refused instead of quietly becoming an update channel nobody chose. A
    /// `release` install has no branch to follow at all: it compares tags.
    pub track: Track,
    /// Where the latest commit is asked for, instead of the public GitHub repository: an
    /// http(s) URL that answers with a commit id, either as the whole body or as a JSON
    /// object with a `sha` field. Because the user wrote it, it may be a host on a private
    /// network, which the `fetch` tool's public-hosts rule would refuse.
    #[serde(deserialize_with = "empty_is_none")]
    pub remote: Option<String>,
    /// Where the newest release is asked for, instead of the public GitHub repository: an
    /// http(s) URL answering with the same JSON shape (`tag_name`, `assets[].name` and
    /// `assets[].browser_download_url`). `eclipse upgrade` on a release install reads its
    /// download URLs from this answer, so a mirror is a mirror. May be a host on your network.
    #[serde(deserialize_with = "empty_is_none")]
    pub releases: Option<String>,
}

impl fmt::Debug for UpdateConfig {
    /// `remote` and `releases` are addresses a person wrote, so they are printed — but a mirror can
    /// carry a credential in its userinfo or its query, and `#1927` was that these two went out
    /// verbatim in a `{cfg:?}`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = |u: &Option<String>| {
            u.as_deref()
                .map(|raw| redact_url(raw).unwrap_or_else(|| raw.to_string()))
        };
        f.debug_struct("UpdateConfig")
            .field("check", &self.check)
            .field("track", &self.track)
            .field("remote", &url(&self.remote))
            .field("releases", &url(&self.releases))
            .finish()
    }
}

impl fmt::Debug for WebConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// `[search]`: the SearXNG instance `web_search` asks (`#644`).
///
/// A client for something a self-hoster already runs, not a new dependency: one `GET` with
/// `format=json`, no key, no cloud fallback. An empty `url` means the tool is not registered at
/// all — the model is never told there is a search, which is the honest shape when there is none.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    /// Base URL of the SearXNG, e.g. `https://search.example.com`. The tool asks
    /// `<url>/search?q=…&format=json`. Empty = no `web_search` tool.
    pub url: String,
    /// What the tool asks for when the model does not say: 5 by default. The model's `count`
    /// overrides it, up to [`crate::tools_web_search::MAX_RESULTS`].
    pub results: usize,
    /// SearXNG categories to search, e.g. `["general"]`, `["news"]`. Empty = the instance's own
    /// default, which is where a new instance starts.
    pub categories: Vec<String>,
    /// `0` off, `1` moderate, `2` strict. Passed through as the instance spells it.
    pub safesearch: u8,
    /// `""`, `day`, `week`, `month` or `year`.
    pub time_range: String,
    /// Ceiling on one search. A LAN instance answers in milliseconds; the timeout is for the one
    /// that does not, and it names the key and the URL when it fires.
    pub timeout_secs: u64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            results: 5,
            categories: Vec::new(),
            safesearch: 0,
            time_range: String::new(),
            timeout_secs: 8,
        }
    }
}

/// Scrubbed, like [`WebConfig`] and [`ProviderConfig`] (`#1927`): the instance's address is printed
/// because that is how a person checks it, but its userinfo and secret-named parameters are not —
/// and `{cfg:?}` in a panic message must not be the one place a SearchXNG password survives.
impl fmt::Debug for SearchConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchConfig")
            .field(
                "url",
                &redact_url(&self.url).unwrap_or_else(|| self.url.clone()),
            )
            .field("results", &self.results)
            .field("categories", &self.categories)
            .field("safesearch", &self.safesearch)
            .field("time_range", &self.time_range)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// `[browser]`: the browsing container five tools drive (`#1725`).
///
/// The shape is decision 23 in `docs/TODO.md`, and it is the same decision `[search]` and `[audio]`
/// already carry: a client for something the operator runs, never a bundled engine. Nothing is
/// installed, nothing is downloaded, and an empty `url` is a build whose model is never told a
/// browser exists — not a tool whose every call fails.
///
/// The address is a **DevTools** endpoint (`http://host:9222`), the one a `browserless` container
/// publishes and a headless Chrome is started with (`--remote-debugging-port`). It is read as
/// `http(s)`, and the socket is derived from it: the browser's own `/json/version` names a
/// `webSocketDebuggerUrl`, but a container prints that with *its* idea of its hostname (`localhost`,
/// a container name), which is right about the container and wrong about the LAN. So the path comes
/// from the browser and the host from this key — the address the operator proved works.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    /// `http://host:port` of the browser's DevTools endpoint. Empty = no browser tools at all.
    pub url: String,
    /// A bearer token, when the container wants one; sent on the probe and on the socket
    /// handshake. Ships as `${ECLIPSE_BROWSER_TOKEN:-}`, so the value lives in `.env`. Empty = no
    /// `Authorization` header, which is what a container on a trusted LAN needs.
    pub token: String,
    /// Ceiling on one command's answer, on the socket handshake, and on the wait for a page to
    /// load. A LAN container answers in milliseconds; this is for the one that does not, and every
    /// timeout names the number and the address it gave up on.
    pub timeout_secs: u64,
    /// `#1753`: whether a navigation may leave the public web.
    ///
    /// `false` vets the address the way `fetch` does — http(s) only, and a host that resolves to
    /// public addresses and nothing else — so the browser is not a second, ungated way out of this
    /// process and cannot read the container's own files through a `file:` address. `true` is the
    /// operator saying this browser exists to reach *their* network: LAN addresses, loopback and
    /// `localhost` names are then allowed, and only the scheme is still checked. The default is the
    /// strict one, because a browsing container is a thing a page can drive.
    pub allow_local: bool,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            token: String::new(),
            timeout_secs: 30,
            allow_local: false,
        }
    }
}

/// `#1927`: `token` is a bearer credential and the address can carry one of its own, so neither is
/// printed raw by `{cfg:?}` — the same rule `ProviderConfig::fmt` and `WebConfig::fmt` follow.
impl fmt::Debug for BrowserConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserConfig")
            .field(
                "url",
                &redact_url(&self.url).unwrap_or_else(|| self.url.clone()),
            )
            .field("token", &(!self.token.is_empty()).then_some("<redacted>"))
            .field("timeout_secs", &self.timeout_secs)
            .field("allow_local", &self.allow_local)
            .finish()
    }
}

/// `[attachments]`: where the pictures someone attaches are kept (`#499`).
///
/// A picture has two facts that used to conflict — the original file, and a small payload the wire
/// will carry — and keeping both means keeping files. These are the two decisions that follow: where
/// they go, and how much room they may take.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AttachmentsConfig {
    /// Where attachments are stored. `None` means `<workspace>/attachments` (`#1349`).
    ///
    /// It used to be `<state_dir>/attachments` (`~/.eclipse/attachments`) — outside the workspace,
    /// which the file pane, the terminal and every file tool refused by name: a person could attach
    /// a PDF and then not open it, download it, replace it or see what the model was given. The
    /// folder the user is meant to work in is the one the workspace pane lists, so the default moved
    /// there. A `.gitignore` holding `*` is written beside the session folders, so a project's `git
    /// status` stays clean.
    ///
    /// The store being inside the workspace does not widen the *write* root beyond the workspace —
    /// it is one directory like any other — and `#1348`'s read roots keep a store that an operator
    /// points elsewhere reachable.
    ///
    /// A relative path is taken under the workspace, never under the process's working directory
    /// (`#1338`) and no longer under the Eclipse home (`#1360`): the store exists so the file pane
    /// and the terminal can reach it, and neither of them looks at `~/.eclipse`. The value ships as
    /// `attachments` in a fresh config, which is the same folder as leaving the key out.
    ///
    /// `dir = ""` is no directory, so it means the default folder rather than the Eclipse home
    /// (`#1926`, [`empty_path_is_none`]).
    #[serde(deserialize_with = "empty_path_is_none")]
    pub dir: Option<PathBuf>,
    /// Ceiling for everything kept, in bytes. The oldest files are pruned when an attach would
    /// exceed it; only if pruning cannot free enough is the attach refused. 0 = no ceiling, which
    /// is the one setting here worth being deliberate about.
    pub max_total_bytes: u64,
}

impl Default for AttachmentsConfig {
    fn default() -> Self {
        Self {
            // `#1360`: spelled out rather than `None`, so the starter writes a line a person can
            // see and uncomment into the folder the default already uses. A commented `# dir =`
            // with no value was a setting that promised nothing and resolved to the Eclipse home.
            dir: Some(PathBuf::from("attachments")),
            max_total_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

/// `[checkpoints]`: the snapshots taken before the agent edits a file (`#897`).
///
/// On by default, unlike most expensive features, because the failure it prevents is not a slow
/// run: `replace_file` renames a temp file over the target, so the bytes an edit replaced are
/// gone the moment it lands, and `config.toml` and a skill are not in git — a misread
/// `read_file` window is enough to lose something that cannot be got back.
///
/// Every number here is a budget, not a promise: a snapshot that cannot fit is dropped rather
/// than allowed to grow, and the newest snapshot of a project is never deleted to save space.
/// `enabled = false` turns the net off completely: no store, no branch, no snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckpointsConfig {
    /// Snapshot the working directory before `write_file`, `patch` and a destructive `shell`
    /// command. The model is never told this exists and has no tool to take one.
    pub enabled: bool,
    /// Snapshots kept per project; the oldest are dropped once there are more.
    pub max_snapshots: usize,
    /// Ceiling for the whole shadow store, in MB; the oldest snapshots across projects are
    /// dropped past it. 0 = no ceiling.
    pub max_total_size_mb: u64,
    /// A file larger than this is left out of a snapshot (a data blob, a model weight).
    pub max_file_size_mb: u64,
    /// Snapshots older than this many days are dropped by the sweep. 0 = keep them until the
    /// caps push them out.
    pub retention_days: u64,
    /// How often the store-wide sweep may run, in hours. The per-project cap runs every time.
    pub min_interval_hours: u64,
}

impl Default for CheckpointsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_snapshots: 20,
            max_total_size_mb: 500,
            max_file_size_mb: 10,
            retention_days: 7,
            min_interval_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The `config_version` the file was written with, and the one thing here that is metadata
    /// rather than a setting: it is not in the catalogue, `config set` refuses it, and the agent
    /// never reads it. `0` means "written before the stamp existed" and is the version every
    /// install older than this key reports.
    ///
    /// Top-level because it describes the file, and it must survive a section rename.
    pub config_version: u32,
    pub provider: ProviderConfig,
    pub agent: AgentConfig,
    pub tools: ToolsConfig,
    /// `[lsp]`: a language server's opinion of an edit (`#1621`). `enabled = false` by default, and
    /// off is a complete no-op: no child, no task, no server parsed for use. A run that wants one
    /// declares `[[lsp.server]]` entries and switches it on.
    #[serde(default)]
    pub lsp: crate::lsp::LspConfig,
    /// `[search]`: the SearXNG instance `web_search` asks. Empty `url` means there is no search
    /// tool at all — not a tool that fails, a tool the model is never told about.
    pub search: SearchConfig,
    /// `[browser]`: the DevTools endpoint five browser tools drive (`#1725`). Same rule as
    /// `[search]`: an empty `url` is a build with no browser at all.
    #[serde(default)]
    pub browser: BrowserConfig,
    pub sessions: SessionsConfig,
    pub attachments: AttachmentsConfig,
    /// `[checkpoints]`: the shadow-git snapshots taken before the agent edits a file.
    pub checkpoints: CheckpointsConfig,
    pub plugins: PluginsConfig,
    pub web: WebConfig,
    pub gateway: GatewayConfig,
    pub cli: CliConfig,
    pub update: UpdateConfig,
    pub hooks: HooksConfig,
    pub context: ContextPolicyConfig,
    pub user: UserConfig,
    /// `[memory]`: which store the durable knowledge goes to (`#802`). Absent means `file`, which
    /// is `MEMORY.md` and nothing else — byte for byte what every earlier build did.
    #[serde(default)]
    pub memory: MemoryConfig,
    pub skills: SkillsConfig,
    pub vision: VisionConfig,
    pub audio: AudioConfig,
    /// `[generation]`: native media generation over a local ComfyUI (`#1850`).
    pub generation: GenerationConfig,
    /// Which profile this was loaded as. Not part of the file: it comes from `--profile` /
    /// `ECLIPSE_PROFILE`, and only decides which overlay and which directories apply.
    #[serde(skip)]
    pub profile: Option<String>,
    /// The file this was loaded from, when there was one. Not part of the file either: it is how
    /// `memory/`, `scripts/` and the global `AGENT.md` follow `--config`, which the environment
    /// alone cannot see — `$ECLIPSE_CONFIG` and a command-line path mean the same directory
    /// (`#867`).
    #[serde(skip)]
    pub source_path: Option<std::path::PathBuf>,
    /// The route a run is pinned to (`--route`, else `ECLIPSE_ROUTE`). Not part of the file:
    /// pinning is a decision about one invocation. Set through [`Config::pin_route`].
    #[serde(skip)]
    pub route_pin: Option<String>,
    /// Which `.env` files were read and what they held. Not part of the file, and never
    /// serialised: values are exactly what must not be printed.
    #[serde(skip)]
    pub dotenv: Dotenv,
    /// `[[mcp]]`: MCP servers declared in `config.toml` (`#352`). The same spec a plugin manifest
    /// carries — one loader, two providers — and the one a name clash with a manifest wins, because
    /// this file is somebody's decision about this machine while a manifest is what a plugin
    /// shipped. Tools they list are reported as `config:mcp:<server>`.
    #[serde(default)]
    pub mcp: Vec<crate::mcp::Spec>,
    /// `[[worker]]`: a program that is not this one (`#1188`). One entry per agent work may be
    /// handed to; `delegate` and `flares` name it with `worker = "…"` next to `route`.
    #[serde(default)]
    pub worker: Vec<crate::worker::Spec>,
    /// `--no-mcp`: start no MCP server for this process. Not part of the file — it is a decision
    /// about one invocation, and it exists because a server that hangs at startup must not be
    /// able to lock someone out of their own agent.
    #[serde(skip)]
    pub no_mcp: bool,
    /// `[flares]`: the budget and cap defaults a flare run starts from (`#171`).
    #[serde(default)]
    pub flares: FlaresConfig,
    /// `[bots.<name>]`: named agent identities (`#509`). A bot is a declaration plus one session
    /// whose `origin` is `bot:<name>` — no second runtime and no second store. The gateway reads
    /// this table at startup, keeps an agent per bot, and the Bots tab lists what it found.
    #[serde(default)]
    pub bots: std::collections::BTreeMap<String, BotConfig>,
}

/// `[flares]`: what a run costs and how wide it may go (`#171`).
///
/// Every number here is a limit, not a promise: a run is N jobs the lead named, and these are
/// what stops an N from being expensive. `count` is only the default for `flares run -n` — the
/// model-facing tool never gets a count, it names its jobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FlaresConfig {
    /// The default for `flares run -n`, and the number a local run starts from. An accidental
    /// fan-out on a server that serves one model at a time is ten minutes of serial turns.
    pub count: usize,
    /// The most flares one run may have in flight, whatever the routes would allow.
    pub max_concurrent: usize,
    /// Per flare, when the job does not say: the same budget `delegate` gives a child.
    pub max_iterations: usize,
    /// The run's own budget. Not `count x max_iterations` in disguise: this is what stops one
    /// wandering flare before it eats the budget of the three beside it.
    ///
    /// Its default is `MAX_FLARES_PER_RUN x max_iterations`, because a job's whole reservation is
    /// taken up front and only the unused part is refunded (`#755`): a ceiling below the largest
    /// job list the tool advertises drops the tail as "the run's iteration budget was spent"
    /// before it ever starts. Raise it to let a run be long; lower it to stop one being long.
    pub total_iterations: usize,
    /// Optional spend cap for the whole run, in tokens. Unset: no cap beyond iterations.
    pub total_tokens: Option<u64>,
    /// The routes a fan-out may use (`#800`), in the operator's order. Unset: every declared
    /// route, which is what a config written before this key means.
    ///
    /// This is what keeps a lane declared for something else — `fallback`, a cloud route kept for
    /// an outage — out of a fan-out. It says *may*: two routes behind one llama-swap still need a
    /// shared `group`, and `max_parallel` still decides how many at once. Empty is refused: a run
    /// with no lane is a typo, not a policy.
    pub routes: Option<Vec<String>>,
}

impl Default for FlaresConfig {
    fn default() -> Self {
        Self {
            count: 3,
            max_concurrent: 4,
            max_iterations: crate::tools_delegate::DEFAULT_CHILD_ITERATIONS,
            // The ceiling `flares` advertises is `MAX_FLARES_PER_RUN` jobs, and a job that names
            // no budget gets the same six (`DEFAULT_CHILD_ITERATIONS`). At 24 a run could only
            // ever start four of them: jobs 5..16 were dropped as "the run's iteration budget
            // was spent" before they began, so the tool offered a shape the shipped config
            // refused. Sized to the largest job list the schema accepts, no default surprises.
            total_iterations: crate::flares::MAX_FLARES_PER_RUN
                * crate::tools_delegate::DEFAULT_CHILD_ITERATIONS,
            total_tokens: None,
            routes: None,
        }
    }
}

impl FlaresConfig {
    /// What this config can actually do: `max_concurrent`, floored by the slots the named routes
    /// bring, and never below one.
    pub fn concurrency(&self) -> usize {
        self.max_concurrent.max(1)
    }

    /// How many iterations one flare gets when its job does not say.
    pub fn per_flare(&self) -> usize {
        self.max_iterations.max(1)
    }

    /// The run's budget as written. Deliberately **not** floored at one flare's worth: a run set
    /// to two iterations with a per-flare default of six gives its first flare two and drops the
    /// rest, and saying so is more honest than quietly raising the number the operator typed.
    pub fn budget(&self) -> usize {
        self.total_iterations.max(1)
    }
}

/// `[bots.<name>]`: one named agent identity (`#509`).
///
/// Every key is optional, because a bot with no keys is still a bot: a session of its own, in
/// the list, with the agent's ordinary prompt. What each key overrides is *only* that bot's run —
/// the instructions are added to the system prompt rather than replacing it, and nothing here
/// changes what the human's own sessions see.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BotConfig {
    /// The file this bot's instructions are read from, relative to this profile's directory
    /// unless absolute. **Added** to the assembled system prompt, never a replacement: the run is
    /// still the CLI/web agent with the bot's words in front of it.
    pub instructions: Option<String>,
    /// The skills this bot may see, by name. Absent leaves every root in force; an empty list is
    /// a bot that sees none — the difference exists because "I declared nothing" and "I declared
    /// nothing for it" are not the same sentence.
    pub skills: Option<Vec<String>>,
    /// Where this bot's `MEMORY.md` lives, relative to this profile's directory unless absolute.
    /// Unset means `<profile>/memory/bots/<name>/MEMORY.md`, so a bot's memory is its own file
    /// whether or not anyone said where.
    pub memory: Option<String>,
    /// The lane that reaches this bot. Unset means web only; `telegram` is driven by the
    /// gateway's Telegram adapter (`#509` slice 3).
    #[serde(deserialize_with = "empty_is_none")]
    pub adapter: Option<String>,
    /// Name of the `.env` / environment variable holding this bot's adapter token — never the
    /// token itself. Required when `adapter = "telegram"`. Two bots whose `token_env` resolves to
    /// the same token share one Telegram lane under the single-lead rule.
    #[serde(deserialize_with = "empty_is_none")]
    pub token_env: Option<String>,
    /// The Bot API root this bot polls and downloads from (`#2311`). Absent or empty means
    /// `https://api.telegram.org`; a self-hosted `telegram-bot-api --local` server is
    /// `http://127.0.0.1:8090`. One base covers both paths — `{base}/bot{token}/…` for calls and
    /// `{base}/file/bot{token}/…` for files — so a local server's larger download ceiling applies
    /// to the lane as a whole. Two bots that resolve to the same token must name the same base:
    /// one token is one `getUpdates` offset, and two pollers on it would steal each other's
    /// updates.
    pub api_base: Option<String>,
    /// The Telegram chats this bot answers, by numeric chat id (`#754`).
    ///
    /// Required for `adapter = "telegram"`: a bot with no list refuses to poll. The token is a
    /// secret, but the bot's `@name` is public — without this, any account that messaged it spent
    /// the owner's model budget and ran the bot's allow-policy tools. A bot that answers in a
    /// group needs that group's (negative) id here as well.
    pub allowed_chats: Vec<i64>,
    /// Whether this bot puts a reaction on the message it answers (`#1487`). On by default.
    ///
    /// A reaction costs no message, no notification and no scroll, and it is the only thing on
    /// this lane that says *it landed* while a turn with a 5–28 s memory write in it is still
    /// running. The switch exists because a reaction lands on **a person's own message**, which is
    /// not quite the consent `allowed_chats` gives: a chat can want answers and no marks.
    pub reactions: bool,
    /// Deliberately rejected by [`Config::validate_bots`]: bot tokens live in `.env` only, never
    /// in `config.toml`.
    #[serde(default, skip_serializing)]
    pub(crate) token: Option<String>,
}

/// A bot that declares nothing is still a bot — and it reacts, because [`BotConfig::reactions`]
/// is on unless the file says otherwise. Written out rather than derived for that one `true`
/// (`#[serde(default)]` on the struct fills every absent key from this).
impl Default for BotConfig {
    fn default() -> Self {
        Self {
            instructions: None,
            skills: None,
            memory: None,
            adapter: None,
            token_env: None,
            api_base: None,
            allowed_chats: Vec::new(),
            reactions: true,
            token: None,
        }
    }
}

/// `#1927`: `token` is a live credential the loader refuses to accept from a file, and a config that
/// somehow carries one must still not print it in a `{cfg:?}`. `token_env` is the *name* of the
/// variable, so it is printed — the same rule [`is_secret_key`] applies to `*_env` keys.
impl fmt::Debug for BotConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BotConfig")
            .field("instructions", &self.instructions)
            .field("skills", &self.skills)
            .field("memory", &self.memory)
            .field("adapter", &self.adapter)
            .field("token_env", &self.token_env)
            // `#2464`: an API root can carry a credential in its userinfo or its query, so it is
            // scrubbed exactly as [`UpdateConfig`]'s `remote` and `releases` are.
            .field(
                "api_base",
                &self
                    .api_base
                    .as_deref()
                    .map(|raw| redact_url(raw).unwrap_or_else(|| raw.to_string())),
            )
            .field("allowed_chats", &self.allowed_chats)
            .field("reactions", &self.reactions)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The adapters this build can actually drive (`#509`). A name that is not here is reported by
/// `problems` rather than refused at load, so a typo or future adapter cannot lock someone out of
/// their dashboard.
pub const BOT_ADAPTERS: &[&str] = &["telegram"];

/// `[context]`: how a request that no longer fits is shortened. The head (first turn) and
/// the tail (newest turns) stay verbatim; what pays is the middle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextPolicyConfig {
    /// Share of the model's window at which a request is compacted, e.g. `0.70`. `0` turns the
    /// threshold off, which leaves only an explicit `provider.context_budget_tokens` as a rail.
    pub compact_at: f64,
    /// Turns kept verbatim at the tail. `0` is read as `1`: the newest turn is never dropped.
    pub protect_last_n: usize,
    /// The tokens the verbatim tail may spend, newest turn included (`#1315`).
    ///
    /// Unset is read as a quarter of the window in force: a count of turns is not a size, and six
    /// tool-heavy turns can be the whole rail. `0` is read as "no budget", which is exactly how
    /// 0.27.0 behaved before the key existed — an existing config cannot get worse by being old.
    pub protect_last_tokens: Option<usize>,
    /// Ask one model one bounded question about *why* the dropped turns went the way they did,
    /// and take its answer only if every name in it appears in the digest it was written from.
    /// On by default — it is the one part of compaction that spends a provider request, and the
    /// shipped default pays it; `judge = false` is how a config keeps compaction deterministic.
    pub judge: bool,
    /// How long that one call may take before the deterministic handoff ships without it.
    ///
    /// `#2594`: a thinking judge on a local OpenAI-compatible server answered this digest in ~14 s
    /// with reasoning off and did not answer inside 45 s with it on. 20 s sat inside that noise and
    /// dropped the pass on a machine that could answer it, so the default is the working ceiling.
    pub judge_timeout_secs: u64,
    /// The window to assume when the endpoint advertises none (`/props`, `/v1/models`). `0`
    /// means assume nothing: a request is never shortened on a guessed window.
    pub window_tokens: usize,
    /// Hard cap, in characters, on the compiled handoff that stands in for the dropped middle.
    /// A handoff that grows to fill the window would defeat the point of compacting it.
    ///
    /// `#2594`: a projection of a 574-message drop is already ~5,750 characters before the
    /// judgement section (capped at a quarter of this budget) is added, so 6,000 left nothing to
    /// put the decisions in.
    pub handoff_chars: usize,
    /// Whether the deterministic prune stage runs before the planner (`#2683`).
    ///
    /// The rung between "the history fits" and "compile the whole middle away": a history over the
    /// rail whose old tool results can be shortened is served pruned, with no handoff compiled and
    /// the request's prefix left as it was. `false` is exactly the behaviour before the key existed.
    pub prune: bool,
    /// A ceiling on `history.len()` (`#2688`). `0` is off, which is the shipped value: a count that
    /// is too low would compact sessions that were perfectly fine, and the four-token per-message
    /// overhead the estimate charges is not a fact about every endpoint.
    ///
    /// It is a ceiling, not a trigger: the token rail decides *when* to compact, and this one says
    /// whether the history is even allowed to grow. Over it, the plan drops whole turns until the
    /// request is at the ceiling, with the tail rules untouched.
    pub max_messages: usize,
    /// How long the server's prefix cache is assumed to survive, in seconds (`#2684`).
    ///
    /// A compaction rewrites the request's prefix, so a warm cache is thrown away and the whole
    /// prefix is re-paid; this is the reading that says the cache is not warm any more. `0`
    /// disables the gate, which is exactly the behaviour before the key existed.
    ///
    /// 300 is the lifetime the shipped tools assume: llama.cpp keeps a slot's KV for as long as
    /// the process lives and nothing evicts it on a clock, so the number is a guess about *idle*
    /// time rather than a fact about the server — which is why it is a key.
    pub cache_window_secs: u64,
    /// What one picture is charged, in estimated tokens (`#2686`). `0` is the shipped value and
    /// means "use the price learned for this `endpoint|model`, else 900".
    ///
    /// The flat 900 is a coarse rail that errs high on average, and it is wrong in both directions
    /// on a local lane: a llama.cpp server with an mmproj projector tiles an image by the model's
    /// own vision config and can charge several times that, while a rescaling cloud model charges
    /// less. An explicit value here is for the person whose lane lies about itself.
    pub picture_tokens: usize,
}

impl Default for ContextPolicyConfig {
    fn default() -> Self {
        Self {
            compact_at: 0.70,
            protect_last_n: crate::context::DEFAULT_PROTECT_LAST_N,
            protect_last_tokens: None,
            judge: true,
            judge_timeout_secs: 45,
            window_tokens: 0,
            handoff_chars: 12_000,
            prune: true,
            max_messages: 0,
            cache_window_secs: 300,
            picture_tokens: 0,
        }
    }
}

impl ContextPolicyConfig {
    /// The budget this policy derives from a window, or 0 when the policy is off.
    pub fn budget_for(&self, window_tokens: usize) -> usize {
        if window_tokens == 0 || self.compact_at.is_nan() || self.compact_at <= 0.0 {
            return 0;
        }
        (window_tokens as f64 * self.compact_at) as usize
    }

    /// The budget for a window of which `reply_tokens` belong to the reply (`#2582`): the share is
    /// taken of `window - reply_tokens`, because a prompt that fits only with no room for the
    /// `provider.max_tokens` the endpoint will be asked to generate is not a fit. `0` reserves
    /// nothing, and so does a reply cap no smaller than the window — that is a cap the model cannot
    /// honour, not a window with nothing in it, and planning against 0 would turn compaction off.
    pub fn budget_reserving(&self, window_tokens: usize, reply_tokens: usize) -> usize {
        let room = if reply_tokens > 0 && reply_tokens < window_tokens {
            window_tokens - reply_tokens
        } else {
            window_tokens
        };
        self.budget_for(room)
    }

    /// The tokens the verbatim tail may spend against `window_tokens`: unset means a quarter of
    /// it, `0` means no budget at all (the 0.27.0 behaviour), and a window nobody stated yields
    /// 0 rather than a guess — the same "no budget" a config without the key always had.
    pub fn tail_budget_for(&self, window_tokens: usize) -> usize {
        match self.protect_last_tokens {
            None => window_tokens / 4,
            Some(0) => 0,
            Some(tokens) => tokens,
        }
    }

    /// `compact_at` is a share of a window, so anything outside (0, 1] is a mistake worth
    /// naming rather than a silently useless rail.
    pub fn validate(&self) -> Result<()> {
        if !(0.0..=1.0).contains(&self.compact_at) {
            return Err(Error::Config(format!(
                "context.compact_at: {} is not a share of the window; use 0.70 for 70%, or 0 to \
                 turn the threshold off",
                self.compact_at
            )));
        }
        if self.handoff_chars < 200 {
            return Err(Error::Config(format!(
                // `#2789`: the default is read off `Default` rather than quoted a second time — it
                // was raised to 12_000 by `#2594` and this message kept saying 6000, so a refusal
                // named half the number the shipped config uses.
                "context.handoff_chars: {} is too small to compile a handoff; 200 is the floor \
                 and {} is the default",
                self.handoff_chars,
                Self::default().handoff_chars
            )));
        }
        Ok(())
    }
}

/// `[user]`: the user model and the agent's memory file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UserConfig {
    /// The user model, relative to this profile's config directory unless absolute.
    pub file: String,
    /// The agent's memory file, same resolution.
    pub memory_file: String,
    /// Ceiling for `MEMORY.md` in characters. The `memory` tool refuses past this rather than
    /// silently overwriting what is already there.
    pub memory_budget_chars: usize,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            file: "USER.md".into(),
            memory_file: "MEMORY.md".into(),
            memory_budget_chars: crate::memory::DEFAULT_BUDGET_CHARS,
        }
    }
}

/// `[memory]`: which store the agent's durable knowledge goes to (`#802`).
///
/// Two layers, named, and the default is the one that has always been there. `file` is `MEMORY.md`:
/// small, verbatim, injected into every turn, hand-editable, never leaving the disk. `hindsight` is
/// a bank on this machine or this LAN, searched on demand by the `memory` tool's `recall` and
/// `reflect` verbs, and never injected on its own — an ambient recall would anchor a fresh topic on
/// last week's, which is the reasoning `hooks::DEFAULT_ORDER` records for keeping `recall-sessions`
/// off.
///
/// `MEMORY.md` does not go away on `hindsight`: it stays the identity layer, still loaded from disk
/// and still printed by `context show`, while the tool's writes and lookups go to the bank.
///
/// The bank's keys are flat here, prefixed `bank_`, rather than a `[memory.hindsight]` table: the
/// settings catalogue is `section.key` and a test holds it to one dot, so a sub-table would be a
/// structure nothing could `config set`. A group of settings is spelled as one.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MemoryConfig {
    pub backend: MemoryBackend,
    /// The bank id to write to and recall from: `hermes-default`. A URL path segment, so letters,
    /// digits, `-` and `_`.
    pub bank: String,
    /// The bank's base URL: `http://192.168.1.120:9177`. No default — a bank is somewhere.
    pub bank_url: String,
    /// What one `recall` may spend on its answer, in tokens. The bank cuts to it; the tool prints
    /// what was dropped when it does.
    pub bank_budget_tokens: usize,
    /// Whether a `bank_url` that is not this machine or this LAN may be used at all.
    ///
    /// `false` by default, and the check is code rather than a paragraph: retaining a transcript
    /// off this box is the largest egress in the program, so it gets the same gate `[vision]` gives
    /// a picture. A name that cannot be resolved to a private address is the internet until proven
    /// otherwise.
    pub bank_allow_cloud: bool,
    /// What a finished run does with its own transcript: nothing, or hand it over once.
    pub bank_retain: RetainWhen,
    /// Whether a retain hands the document over and walks away, or waits for the bank to finish
    /// extracting it.
    ///
    /// `true` by default, because the two halves cost wildly different amounts: a bank accepts a
    /// document in milliseconds and then spends 10 s–3 min turning it into facts, and the
    /// synchronous form puts all of that in front of a turn that has already answered. Measured on
    /// this box: one answered turn accepted in 0.02 s, extracted in 14.1 s.
    ///
    /// The price is the count. Asynchronous means [`RetainReport::items`] is *accepted*, not
    /// *stored*, so the report carries the bank's operation id and [`RetainReport::line`] says so
    /// rather than claiming the extraction landed. Set `false` to keep the verifying form — the
    /// run then waits, and `bank_timeout_secs` decides how long it is willing to.
    pub bank_retain_async: bool,
    /// How long one bank call may take. A bank that is down must cost this much and no more;
    /// `reflect` asks the bank to run a model, so it gets at least 120 s whatever this says.
    pub bank_timeout_secs: u64,
    /// Whether every turn starts with what the bank already knows about the last message (`#1486`).
    ///
    /// Off by default, and deliberately: consulting a bank on every turn is a decision about what
    /// goes into the prompt, not a courtesy. The recall is paid for in the background at the end
    /// of the previous turn, so the turn that reads it waits for nothing — which is also why the
    /// line it draws describes the *previous* message (see `bank_recall_indicator`).
    pub bank_recall: bool,
    /// What one per-turn recall may spend, in tokens. Its own number, not
    /// [`MemoryConfig::bank_budget_tokens`]: a retain hands a whole transcript over once, while a
    /// recall puts facts into a live prompt where they compete with the window and the verbatim
    /// tail — the two want to move independently.
    pub bank_recall_tokens: usize,
    /// Whether the turn says that it was recalled for (`🧠 recalled N memories`), on every front.
    /// The display is separate from the behaviour, so a chat that wants the facts without the line
    /// can have them, and a quiet line costs nothing to put back.
    pub bank_recall_indicator: bool,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            backend: MemoryBackend::File,
            bank: String::new(),
            bank_url: String::new(),
            bank_budget_tokens: crate::memory_bank::DEFAULT_BUDGET_TOKENS,
            bank_allow_cloud: false,
            bank_retain: RetainWhen::Off,
            bank_retain_async: true,
            bank_timeout_secs: crate::memory_bank::DEFAULT_TIMEOUT_SECS,
            bank_recall: false,
            bank_recall_tokens: crate::memory_bank::DEFAULT_RECALL_TOKENS,
            bank_recall_indicator: true,
        }
    }
}

/// `#1927`: `bank_url` is where a whole transcript is handed over, so its userinfo and any
/// secret-named parameter are scrubbed before a `{cfg:?}` prints it. Everything else here is a
/// name, a number or a switch and is printed as it is.
impl fmt::Debug for MemoryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryConfig")
            .field("backend", &self.backend)
            .field("bank", &self.bank)
            .field(
                "bank_url",
                &redact_url(&self.bank_url).unwrap_or_else(|| self.bank_url.clone()),
            )
            .field("bank_budget_tokens", &self.bank_budget_tokens)
            .field("bank_allow_cloud", &self.bank_allow_cloud)
            .field("bank_retain", &self.bank_retain)
            .field("bank_retain_async", &self.bank_retain_async)
            .field("bank_timeout_secs", &self.bank_timeout_secs)
            .field("bank_recall", &self.bank_recall)
            .field("bank_recall_tokens", &self.bank_recall_tokens)
            .field("bank_recall_indicator", &self.bank_recall_indicator)
            .finish()
    }
}

/// Which store `[memory] backend` names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryBackend {
    /// `MEMORY.md` and nothing else: the behaviour every install before `#802` had.
    #[default]
    File,
    /// A Hindsight bank reached over HTTP, with `MEMORY.md` still the identity layer.
    Hindsight,
}

impl MemoryBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryBackend::File => "file",
            MemoryBackend::Hindsight => "hindsight",
        }
    }
}

/// `[memory] bank_retain`: whether a finished run hands its own transcript to the bank.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetainWhen {
    /// Nothing is sent. The default, and what every install gets without asking.
    #[default]
    Off,
    /// The run's own prompt and answer, once, after the run settles.
    Settled,
}

impl MemoryConfig {
    /// What a bank needs before a run may reach it (`#802`).
    ///
    /// Checked at load, not at the first recall: a backend with no `bank_url` is a config mistake,
    /// and the moment to say so is before a session starts believing it has an archive.
    pub fn validate(&self) -> Result<()> {
        if self.backend == MemoryBackend::File {
            // `#981`: the file backend builds no bank, so the settled retain never runs — the run
            // constructs `None` and the block that would send a transcript is skipped. Refused
            // rather than accepted-and-inert, because a key that is set and can never do anything
            // is exactly what the catalogue and `config check` exist to catch.
            if self.bank_retain == RetainWhen::Settled {
                return Err(Error::Config(
                    "memory.bank_retain = \"settled\" needs memory.backend = \"hindsight\": the \
                     file backend has no bank to hand a finished run's transcript to"
                        .into(),
                ));
            }
            // `#1486`: the same refusal for the other direction. A recall setting with no bank
            // would be accepted and silently do nothing, which reads on every surface as a bank
            // that never has anything to say.
            if self.bank_recall {
                return Err(Error::Config(
                    "memory.bank_recall needs memory.backend = \"hindsight\": the file backend \
                     builds no bank, so there is nothing to recall from — set the backend and a \
                     bank_url, or leave this off"
                        .into(),
                ));
            }
            return Ok(());
        }
        if self.bank_url.trim().is_empty() {
            return Err(Error::Config(
                "memory.backend = \"hindsight\" needs memory.bank_url: the address of the bank, \
                 e.g. \"http://192.168.1.120:9177\""
                    .into(),
            ));
        }
        if self.bank.trim().is_empty() {
            return Err(Error::Config(
                "memory.backend = \"hindsight\" needs memory.bank: the id to write to and recall \
                 from, e.g. \"hermes-default\""
                    .into(),
            ));
        }
        let bad_id = self
            .bank
            .trim()
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        if bad_id {
            return Err(Error::Config(format!(
                "memory.bank: {:?} is not a bank id; letters, digits, `-` and `_` only — it is a \
                 URL path segment",
                self.bank.trim()
            )));
        }
        // `#1418`: an error message is the one place an address is printed with nothing scrubbing
        // it. A bank address carries a token in its userinfo or in its query often enough, and
        // `Error::Config` ends up in a terminal, a dashboard pane and a pasted issue — so every
        // message below names the address the way `config show` does. Nothing interpolates the
        // query or the fragment a second time: `shown` already carries both, with the secret-named
        // parameters scrubbed, and the raw form is what was being leaked.
        let raw = self.bank_url.trim();
        let shown = redact_url(raw).unwrap_or_else(|| raw.to_string());
        let parsed = reqwest::Url::parse(raw)
            .map_err(|e| Error::Config(format!("memory.bank_url: {shown:?} is not a URL ({e})")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::Config(format!(
                "memory.bank_url: {shown} is not an http or https URL"
            )));
        }
        // `#980`: this address is the base every bank path is appended to
        // (`<url>/v1/default/banks/<bank>`), so the parts that would swallow that path are
        // refused here rather than misbehaving at the first recall. A query or a fragment would
        // turn the bank path into part of the query or the fragment; a base path would be ignored
        // by `probe`, which builds its request from the host and the caller's path — so `doctor`
        // would report on an endpoint no run ever calls.
        if parsed.query().is_some_and(|q| !q.is_empty()) {
            return Err(Error::Config(format!(
                "memory.bank_url: {shown} carries a query; every call appends the bank path to \
                 this address, so give the scheme, host and port and nothing after them"
            )));
        }
        if parsed.fragment().is_some_and(|f| !f.is_empty()) {
            return Err(Error::Config(format!(
                "memory.bank_url: {shown} carries a fragment; every call appends the bank path to \
                 this address, so give the scheme, host and port and nothing after them"
            )));
        }
        let base_path = parsed.path();
        if !matches!(base_path, "" | "/") {
            return Err(Error::Config(format!(
                "memory.bank_url: {shown} carries a base path (`{base_path}`); `probe` builds its \
                 request from the host while a run appends `/v1/default/banks/<bank>` to this \
                 address, so the two would address different endpoints — give the scheme, host \
                 and port alone"
            )));
        }
        if !self.bank_allow_cloud && !crate::vision::is_local_url(&self.bank_url) {
            return Err(Error::Config(format!(
                "memory.bank_url: {shown} is not on this machine or this LAN, and retaining a \
                 transcript is the largest egress this program makes — the same gate a picture \
                 gets. Point it at a local bank, or set memory.bank_allow_cloud = true to send \
                 the transcript to the internet anyway"
            )));
        }
        if self.bank_budget_tokens < 64 {
            return Err(Error::Config(format!(
                "memory.bank_budget_tokens: {} is too small for a recall to answer with; 64 is the \
                 floor and {} is the default",
                self.bank_budget_tokens,
                crate::memory_bank::DEFAULT_BUDGET_TOKENS
            )));
        }
        // `#1486`: a recall that may spend nothing is a recall that puts nothing in the prompt, and
        // the same floor the tool's own budget gets is the honest one.
        if self.bank_recall && self.bank_recall_tokens < 64 {
            return Err(Error::Config(format!(
                "memory.bank_recall_tokens: {} is too small for a recall to put in a prompt; 64 is \
                 the floor and {} is the default",
                self.bank_recall_tokens,
                crate::memory_bank::DEFAULT_RECALL_TOKENS
            )));
        }
        if self.bank_timeout_secs == 0 {
            return Err(Error::Config(
                "memory.bank_timeout_secs: 0 would fail every call before it was sent; use at \
                 least 1 (default 20)"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// `[skills]`: how much of the prompt the skills index may take.
///
/// One field, because one thing reads it. Where skills are searched is fixed by the layout
/// (shared, profile, workspace, plugins), and a skill is off by being absent; a `dirs` or
/// `enabled` key would be a setting nothing consumes.
/// `[vision]`: what happens to a picture on a turn (`#346`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionConfig {
    /// `native`, `text` or `auto`. The default is `auto`: a model that declares vision gets the
    /// bytes, a model that does not gets a description instead.
    #[serde(default)]
    pub mode: VisionMode,
    /// The route that describes pictures, for `text` and for `auto`'s fallback. Empty means there
    /// is none, which makes `text` a refusal rather than a silent no-op.
    #[serde(default)]
    pub route: String,
    /// Let a description leave this machine. Off by default: a screenshot is the most private
    /// thing this agent touches, and "it went to an API once" cannot be undone by reading a log.
    #[serde(default)]
    pub allow_cloud: bool,
}

/// Where a tool's picture goes on the wire (`#1190`).
///
/// This is about *placement*, not about whether the model can see: `[vision] mode` answers that.
/// A backend can be good at pictures and still refuse an `image_url` part inside a `tool` message,
/// which is the failure this key exists to avoid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolImages {
    /// The picture rides inside the `tool` message. Fewer messages, and only some backends.
    Native,
    /// The `tool` message carries the text and a `user` message right after it carries the
    /// picture — the shape every OpenAI-compatible wire accepts. The default, because a startup
    /// that works everywhere is worth one extra message.
    #[default]
    Followup,
}

/// The three modes, spelled in the file the way a person would say them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VisionMode {
    /// The turn's own model sees the picture, or the attach is refused.
    Native,
    /// The picture is described by `[vision] route` and the turn model reads the description.
    Text,
    /// Native when the turn model declares vision, a description otherwise.
    #[default]
    Auto,
}

/// Default ceiling on one audio file's duration, in seconds (`#648`).
pub const DEFAULT_AUDIO_MAX_SECONDS: u64 = 600;

/// Default ceiling on one generated artifact, in bytes (`#1850`): 512 MiB, above a 4K video clip
/// and far above any picture, so the ceiling is a runaway guard rather than a workflow limit.
pub const DEFAULT_GENERATION_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// The directory generation templates live in, under the config root, when
/// `[generation] template_dir` is empty.
pub const DEFAULT_GENERATION_TEMPLATE_DIR: &str = "generation-templates";

/// The video lane's shipped template: MiniMax H3 plain T2V, extracted from the verified graph.
pub const DEFAULT_VIDEO_MODEL: &str = "minimax-h3";
pub const DEFAULT_VIDEO_SECONDS: u32 = 5;
pub const DEFAULT_VIDEO_FPS: u32 = 24;
pub const DEFAULT_VIDEO_WIDTH: u32 = 1344;
pub const DEFAULT_VIDEO_HEIGHT: u32 = 768;
/// The longest clip one render makes: H3's own range, and the reason this lane has a switch.
pub const MAX_VIDEO_SECONDS: u32 = 15;
/// H3's frame arithmetic: `17n + 5`, measured on the live box.
pub const VIDEO_FRAME_STRIDE: u32 = 17;
pub const VIDEO_FRAME_BASE: u32 = 5;
/// The measured worst case on mmNUC for a 15 s two-pass clip, plus the hand-back.
pub const DEFAULT_VIDEO_TIMEOUT_SECS: u64 = 5400;
pub const DEFAULT_VIDEO_UNET_FL2V: &str = "minimax_h3_fl2va_pruned_int8_convrot.safetensors";
pub const DEFAULT_VIDEO_UNET_REF2V: &str =
    "Minimax-h3_Singularity_ref2va_Pruned_v1.3_int8.safetensors";
pub const DEFAULT_VIDEO_CLIP: &str = "qwen3vl_32b_minimax_h3_nvfp4_awq.safetensors";
pub const DEFAULT_VIDEO_VAE_VIDEO: &str = "minimax_h3_video_vae_int8_convrot.safetensors";
pub const DEFAULT_VIDEO_VAE_AUDIO: &str = "minimax_h3_audio_vae_fp32.safetensors";

/// Default deadline for one `[generation.gpu]` hook command, in seconds: the hand-back waits for
/// VRAM, starts a container and proves it answers, which is minutes rather than seconds.
pub const DEFAULT_GPU_HOOK_TIMEOUT_SECS: u64 = 300;

/// The image template a fresh install names, and the one shipped beside the binary.
pub const DEFAULT_IMAGE_MODEL: &str = "qwen-image-2.1";

/// The music lane's shipped template: YuE 2 3B, extracted from the verified graph (`#1852`).
pub const DEFAULT_MUSIC_MODEL: &str = "yue2";
pub const DEFAULT_MUSIC_BPM: u32 = 112;
pub const DEFAULT_MUSIC_KEY: &str = "E major";
pub const DEFAULT_MUSIC_LANGUAGE: &str = "en";
/// A cap, not a target: YuE 2 stops when the song is done.
pub const DEFAULT_MUSIC_DURATION_CAP: u32 = 210;
/// The model's own ceiling on one render, whatever the config asks for.
pub const MAX_MUSIC_SECONDS: u32 = 300;
pub const DEFAULT_MUSIC_STEPS: u32 = 32;
/// Measured-good on the live box (the official template's own values): dpm_2 / sgm_uniform at
/// cfg 1.0. Not a taste call — the 32-step `dpm_2` pass is what renders cleanly on this checkpoint.
pub const DEFAULT_MUSIC_SAMPLER: &str = "dpm_2";
pub const DEFAULT_MUSIC_SCHEDULER: &str = "sgm_uniform";
pub const DEFAULT_MUSIC_QUALITY: &str = "320k";
pub const DEFAULT_MUSIC_FORMAT: &str = "flac";
pub const DEFAULT_MUSIC_CHECKPOINT: &str = "yue2_3b_bf16.safetensors";
/// A 3.5-minute song is 5–15 minutes on the live box; the deadline has to survive a queue.
pub const DEFAULT_MUSIC_TIMEOUT_SECS: u64 = 3600;
/// YuE 2 reads tempo from the style tags and drifts up by ~7 BPM regardless; the default is the
/// value the plugin measured, and `bpm` is appended to the style string rather than node-tuned.
pub const DEFAULT_MUSIC_TAGS: &str = "warm female vocal, synth-pop, analog synths, rounded bass, restrained drums, clear diction, wide stereo";
pub const DEFAULT_MUSIC_LYRICS: &str = "[Verse 1]
We boot the dream in the neon light,
Tiny sparks turning into sound tonight.

[Chorus]
Make it sing, make it shine,
Turn the code into a melody line.";

/// `[audio]`: speech-to-text and text-to-speech (`#648`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// The route used for speech-to-text (`/audio/transcriptions`); empty = no audio input.
    pub transcribe: String,
    /// The route used for text-to-speech (`/audio/speech`); empty = no audio output.
    pub speak: String,
    /// Let audio leave this machine to a route that is not local. Off by default: a voice memo is
    /// private, and "it went to an API once" cannot be undone by reading a log.
    pub allow_cloud: bool,
    /// Maximum duration of one audio file accepted for transcription, in seconds.
    pub max_seconds: u64,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            transcribe: String::new(),
            speak: String::new(),
            allow_cloud: false,
            max_seconds: DEFAULT_AUDIO_MAX_SECONDS,
        }
    }
}

impl AudioConfig {
    /// `max_seconds` bounds one file before upload; `0` would refuse every clip or mean nothing.
    pub fn validate(&self) -> Result<()> {
        if self.max_seconds == 0 {
            return Err(Error::Config(
                "audio.max_seconds: 0 leaves no room for any recording; use at least 1 (default 600)"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// `[generation]`: native media generation over a local ComfyUI (`#1850`).
///
/// The same contract `[audio]` uses: one key per lane naming a `[[provider.route]]`, empty = the
/// lane is off, and a name that matches no route is refused at load. Nothing here needs ComfyUI to
/// be present — an install that never fills `comfyui` advertises no generation tool at all.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GenerationConfig {
    /// The route whose `base_url` is the ComfyUI HTTP root (`http://127.0.0.1:8188`), not an
    /// OpenAI `/v1` base. Empty = no generation; a named-but-unknown route is refused at load.
    pub comfyui: String,
    /// Let generation leave this machine. Off by default, the same rule as `[audio]`/`[vision]`.
    pub allow_cloud: bool,
    /// Byte ceiling on one downloaded artifact, all lanes; 0 is refused when the lane is on.
    pub max_bytes: u64,
    /// Directory holding the workflow templates (`<lane>/<model>.json`). Empty = the default
    /// `<config dir>/generation-templates`.
    pub template_dir: String,
    /// Host path of the ComfyUI container's output directory when it is a bind mount. Empty =
    /// always fetch through `/view`.
    pub output_dir: String,
    /// The image lane's knobs. There is deliberately no `enabled` key: the `comfyui` route is the
    /// opt-in, exactly as `[audio] transcribe` is.
    pub image: ImageGenerationConfig,
    /// The evict/hand-back pair around a render (`#1853`); both commands empty = off.
    pub gpu: GenerationGpuConfig,
    /// The video lane (`#1851`). Off unless `enabled` — a clip can hold the cards for hours.
    pub video: VideoGenerationConfig,
    /// The music lane (`#1852`). Off unless `enabled`, for the same reason as video.
    pub music: MusicGenerationConfig,
}

impl Default for GenerationConfig {
    fn default() -> Self {
        Self {
            comfyui: String::new(),
            allow_cloud: false,
            max_bytes: DEFAULT_GENERATION_MAX_BYTES,
            template_dir: String::new(),
            output_dir: String::new(),
            image: ImageGenerationConfig::default(),
            gpu: GenerationGpuConfig {
                pre_render: Vec::new(),
                post_render: Vec::new(),
                timeout_secs: DEFAULT_GPU_HOOK_TIMEOUT_SECS,
            },
            video: VideoGenerationConfig::default(),
            music: MusicGenerationConfig::default(),
        }
    }
}

impl GenerationConfig {
    /// Whether any lane is configured at all.
    pub fn is_configured(&self) -> bool {
        !self.comfyui.trim().is_empty()
    }

    /// `max_bytes` bounds every artifact, host copy included; `0` would mean "accept nothing".
    pub fn validate(&self) -> Result<()> {
        if self.is_configured() && self.max_bytes == 0 {
            return Err(Error::Config(
                "generation.max_bytes: 0 refuses every artifact; use at least 1 (default 536870912)"
                    .into(),
            ));
        }
        self.gpu.validate()?;
        self.video.validate()?;
        self.music.validate()?;
        Ok(())
    }
}

/// The image lane's knobs (`[generation.image]`).
///
/// Every value here is a *default the template may be given*, never a node structure: the graph
/// itself is the template file, so swapping architectures is a file plus `model`, not a commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageGenerationConfig {
    /// The template stem under `<template_dir>/image/` that defines the graph.
    pub model: String,
    /// Bucket name → `"WxH->WxH"`: the size sampled natively, then upscaled and cropped to. A
    /// validation list in front of the template's own `_meta` buckets.
    pub aspect_buckets: std::collections::BTreeMap<String, String>,
    /// Sampler steps.
    pub steps: u32,
    /// Classifier-free guidance scale.
    pub cfg_scale: f64,
    /// Sampler name, passed to ComfyUI as-is.
    pub sampler: String,
    /// Scheduler name, passed to ComfyUI as-is.
    pub scheduler: String,
    /// Run the template's upscale tail. False ships the native bucket.
    pub upscale: bool,
    /// Upscale model file, resolved by ComfyUI itself.
    pub upscale_model: String,
    /// Diffusion model file, by name.
    pub unet: String,
    /// Text encoder file, by name.
    pub clip: String,
    /// VAE file, by name.
    pub vae: String,
}

impl Default for ImageGenerationConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_IMAGE_MODEL.to_string(),
            aspect_buckets: default_image_buckets(),
            steps: 25,
            cfg_scale: 1.0,
            sampler: "euler".to_string(),
            scheduler: "simple".to_string(),
            upscale: true,
            upscale_model: "4x-UltraSharpV2.pth".to_string(),
            unet: "qwen_image_2.1_int8_convrot.safetensors".to_string(),
            clip: "qwen3vl_8b_int8_convrot_heretic.safetensors".to_string(),
            vae: "qwen_image_2.1_vae_bf16.safetensors".to_string(),
        }
    }
}

/// `[generation.video]`: the video lane's knobs (`#1851`).
///
/// A lane with a switch, unlike `[generation.image]`: a clip is the longest job on the box (a 15 s
/// two-pass render runs into hours), so an install that never asked for video must not gain a tool
/// that can hold the cards for an hour. `enabled = false` registers nothing at all.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoGenerationConfig {
    /// Register `generate_video`. Off by default.
    pub enabled: bool,
    /// Template stem under `<template_dir>/video/` for a plain T2V render.
    pub model: String,
    /// Clip length in seconds, clamped to the model's own range.
    pub duration: u32,
    pub fps: u32,
    /// Final width; the two-pass template samples at half of it.
    pub width: u32,
    /// Final height; the two-pass template samples at half of it.
    pub height: u32,
    /// Deadlime for one clip, in seconds. Video is the long pole, so this is not the image lane's.
    pub timeout_secs: u64,
    pub unet_fl2v: String,
    pub unet_ref2v: String,
    pub clip: String,
    pub vae_video: String,
    pub vae_audio: String,
}

// The turbo LoRA, the chunked low-VRAM chain and the learned two-pass upscale are **template**
// wiring, not settings: a variant template carries them and no config key turns them on or off.

impl Default for VideoGenerationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: DEFAULT_VIDEO_MODEL.to_string(),
            duration: DEFAULT_VIDEO_SECONDS,
            fps: DEFAULT_VIDEO_FPS,
            width: DEFAULT_VIDEO_WIDTH,
            height: DEFAULT_VIDEO_HEIGHT,
            timeout_secs: DEFAULT_VIDEO_TIMEOUT_SECS,
            unet_fl2v: DEFAULT_VIDEO_UNET_FL2V.to_string(),
            unet_ref2v: DEFAULT_VIDEO_UNET_REF2V.to_string(),
            clip: DEFAULT_VIDEO_CLIP.to_string(),
            vae_video: DEFAULT_VIDEO_VAE_VIDEO.to_string(),
            vae_audio: DEFAULT_VIDEO_VAE_AUDIO.to_string(),
        }
    }
}

impl VideoGenerationConfig {
    /// MiniMax H3's own range: a template's `_meta` can narrow it, never widen it.
    pub fn clamp_seconds(&self, asked: Option<u32>) -> u32 {
        asked.unwrap_or(self.duration).clamp(1, MAX_VIDEO_SECONDS)
    }

    /// The frames a clip of `seconds` is sampled at: H3 wants `17n + 5`, so the ask is snapped
    /// down to the nearest legal count rather than refused — a 1 s clip at 24 fps is 22 frames, not
    /// an error about arithmetic the caller cannot see.
    pub fn frames(&self, seconds: u32) -> u32 {
        let raw = seconds.max(1).saturating_mul(self.fps.max(1));
        let steps = raw.saturating_sub(VIDEO_FRAME_BASE) / VIDEO_FRAME_STRIDE;
        VIDEO_FRAME_BASE
            + steps
                .saturating_mul(VIDEO_FRAME_STRIDE)
                .max(VIDEO_FRAME_STRIDE)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if !(1..=MAX_VIDEO_SECONDS).contains(&self.duration) {
            return Err(Error::Config(format!(
                "generation.video.duration: {}s is outside the model's own 1..{MAX_VIDEO_SECONDS}s \
                 range; a longer clip is several renders",
                self.duration
            )));
        }
        if self.fps == 0 || self.fps > 60 {
            return Err(Error::Config(format!(
                "generation.video.fps: {} is not a frame rate; H3's own default is \
                 {DEFAULT_VIDEO_FPS}",
                self.fps
            )));
        }
        for (key, value) in [("width", self.width), ("height", self.height)] {
            if value < 256 || value % 32 != 0 {
                return Err(Error::Config(format!(
                    "generation.video.{key}: {value} is not a canvas H3 can sample; use a multiple \
                     of 32 at least 256 (default {DEFAULT_VIDEO_WIDTH}x{DEFAULT_VIDEO_HEIGHT})"
                )));
            }
        }
        if self.timeout_secs == 0 {
            return Err(Error::Config(
                "generation.video.timeout_secs: 0 kills every clip the moment it is queued; the \
                 measured default is 5400"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// `[generation.music]`: the music lane's knobs (`#1852`).
///
/// A lane with a switch, like video: a song is 5–15 minutes of a shared card, and a box whose
/// resident model matters must not gain a tool that can evict it unless asked. `enabled = false`
/// registers nothing at all.
///
/// YuE 2 takes no BPM/key/language *node inputs*: the style string carries them (language first,
/// which is the official prompting convention), so those keys are composed into the text rather
/// than wired into the graph. Everything numeric that does reach a node is clamped here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MusicGenerationConfig {
    /// Register `generate_music`. Off by default.
    pub enabled: bool,
    /// Template stem under `<template_dir>/music/`.
    pub model: String,
    /// Advisory tempo, appended to the style string. Clamped 30..300.
    pub bpm: u32,
    /// Musical key, appended to the style string: `E major`, `C# minor`.
    pub key: String,
    /// Lyrics language code, rendered as the first style tag.
    pub language: String,
    /// A cap on one song's length, in seconds; never above `MAX_MUSIC_SECONDS`.
    pub duration_cap_s: u32,
    /// Sampler steps, clamped 4..64.
    pub steps: u32,
    /// Sampler name; a template's COMBO check refuses one this server does not have.
    pub sampler: String,
    pub scheduler: String,
    /// `SaveAudioMP3` / `SaveAudioOpus` quality; `flac` ignores it.
    pub quality: String,
    /// `flac` | `mp3` | `opus`: which saver the template uses.
    pub format: String,
    /// The template's checkpoint slot.
    pub checkpoint: String,
    /// Style tags used when the call gives no `prompt` styling of its own.
    pub default_tags: String,
    /// Lyrics used when the call passes none.
    pub default_lyrics: String,
    /// Deadline for one song, in seconds.
    pub timeout_secs: u64,
}

impl Default for MusicGenerationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: DEFAULT_MUSIC_MODEL.to_string(),
            bpm: DEFAULT_MUSIC_BPM,
            key: DEFAULT_MUSIC_KEY.to_string(),
            language: DEFAULT_MUSIC_LANGUAGE.to_string(),
            duration_cap_s: DEFAULT_MUSIC_DURATION_CAP,
            steps: DEFAULT_MUSIC_STEPS,
            sampler: DEFAULT_MUSIC_SAMPLER.to_string(),
            scheduler: DEFAULT_MUSIC_SCHEDULER.to_string(),
            quality: DEFAULT_MUSIC_QUALITY.to_string(),
            format: DEFAULT_MUSIC_FORMAT.to_string(),
            checkpoint: DEFAULT_MUSIC_CHECKPOINT.to_string(),
            default_tags: DEFAULT_MUSIC_TAGS.to_string(),
            default_lyrics: DEFAULT_MUSIC_LYRICS.to_string(),
            timeout_secs: DEFAULT_MUSIC_TIMEOUT_SECS,
        }
    }
}

impl MusicGenerationConfig {
    /// The length cap a call gets: its own ask, clamped by the config's cap and the model's own
    /// ceiling. `None` — and an explicit `0`, which no caller means as a zero-second song — asks
    /// for the config's cap.
    pub fn clamp_seconds(&self, asked: Option<u32>) -> u32 {
        let cap = self.duration_cap_s.clamp(1, MAX_MUSIC_SECONDS);
        asked
            .filter(|seconds| *seconds > 0)
            .unwrap_or(cap)
            .clamp(1, cap)
    }

    /// Tempo in the model's own range.
    pub fn clamp_bpm(&self, asked: Option<u32>) -> u32 {
        asked.unwrap_or(self.bpm).clamp(30, 300)
    }

    /// Steps in the model's own range.
    pub fn clamp_steps(&self, asked: Option<u32>) -> u32 {
        asked.unwrap_or(self.steps).clamp(4, 64)
    }

    /// `key` as the style string spells it: `E major`, `C# minor`, `Bb minor`.
    pub fn key_is_valid(key: &str) -> bool {
        let key = key.trim();
        let Some((note, mode)) = key.split_once(char::is_whitespace) else {
            return false;
        };
        let mut chars = note.chars();
        let Some(letter) = chars.next() else {
            return false;
        };
        if !matches!(letter, 'A'..='G' | 'a'..='g') {
            return false;
        }
        let rest: String = chars.collect();
        if !matches!(rest.as_str(), "" | "#" | "b") {
            return false;
        }
        matches!(mode.trim(), "major" | "minor")
    }

    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if !(1..=MAX_MUSIC_SECONDS).contains(&self.duration_cap_s) {
            return Err(Error::Config(format!(
                "generation.music.duration_cap_s: {}s is outside the model's own 1..\
                 {MAX_MUSIC_SECONDS}s cap; a longer piece is several renders",
                self.duration_cap_s
            )));
        }
        if !(4..=64).contains(&self.steps) {
            return Err(Error::Config(format!(
                "generation.music.steps: {} is outside 4..64 (the measured default is \
                 {DEFAULT_MUSIC_STEPS})",
                self.steps
            )));
        }
        if !Self::key_is_valid(&self.key) {
            return Err(Error::Config(format!(
                "generation.music.key: `{}` is not a key; write `E major` or `C# minor`",
                self.key
            )));
        }
        if !matches!(self.format.as_str(), "flac" | "mp3" | "opus") {
            return Err(Error::Config(format!(
                "generation.music.format: `{}` is not an audio format; use flac, mp3 or opus",
                self.format
            )));
        }
        if self.timeout_secs == 0 {
            return Err(Error::Config(
                "generation.music.timeout_secs: 0 kills every song the moment it is queued; the \
                 measured default is 3600"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// `[generation.gpu]`: the evict/hand-back pair around a render (`#1853`).
///
/// Box-generic on purpose: the thing sharing the cards is a container on one machine, an API on
/// another, a unit on a third. An argv pair is the honest abstraction, and both empty = off, so an
/// install with no shared card never has a render stop a model behind the operator's back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GenerationGpuConfig {
    /// argv run before a render, without a shell. Empty = no eviction.
    pub pre_render: Vec<String>,
    /// argv run after a render, without a shell. Empty = nothing to hand back.
    pub post_render: Vec<String>,
    /// Deadline for one hook command; Eclipse kills the hook's process group after it.
    pub timeout_secs: u64,
}

impl Default for GenerationGpuConfig {
    /// The timeout is the shipped default, not zero: a file that sets `pre_render` alone takes
    /// every other field from here, and `validate` refuses `timeout_secs = 0` on a configured hook
    /// — so a derived `Default` made that config unloadable.
    fn default() -> Self {
        Self {
            pre_render: Vec::new(),
            post_render: Vec::new(),
            timeout_secs: DEFAULT_GPU_HOOK_TIMEOUT_SECS,
        }
    }
}

impl GenerationGpuConfig {
    pub fn is_configured(&self) -> bool {
        !self.pre_render.is_empty() || !self.post_render.is_empty()
    }

    /// A hook whose first element is empty names no program: refused at load rather than run.
    pub fn validate(&self) -> Result<()> {
        for (key, argv) in [
            ("pre_render", &self.pre_render),
            ("post_render", &self.post_render),
        ] {
            if argv.iter().any(|part| part.is_empty()) {
                return Err(Error::Config(format!(
                    "generation.gpu.{key}: an empty argument names no program; write the argv, \
                     e.g. [\"python3\", \"/path/pool_llm.py\", \"evict\"]"
                )));
            }
        }
        if self.is_configured() && self.timeout_secs == 0 {
            return Err(Error::Config(
                "generation.gpu.timeout_secs: 0 would kill every hook immediately; use at least 1 \
                 (default 300)"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// The three creation buckets the live Qwen-Image 2.1 install uses.
fn default_image_buckets() -> std::collections::BTreeMap<String, String> {
    let mut buckets = std::collections::BTreeMap::new();
    for (name, spec) in [
        ("landscape", "1376x768->3840x2160"),
        ("portrait", "768x1376->2160x3840"),
        ("square", "1024x1024->3072x3072"),
    ] {
        buckets.insert(name.to_string(), spec.to_string());
    }
    buckets
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    /// Ceiling for the index in the system prompt, in characters. Entries that do not fit are
    /// left out and named in `eclipse context show`; 0 = no cap.
    pub index_budget_chars: usize,
    /// `#3012`: extra directories searched for skills, after the profile's and the workspace's and
    /// before the plugin roots — so a directory named here shadows the shared one, and is shadowed
    /// by a plugin shipping a skill of the same name. `~` is the home directory, the same rule
    /// `[tools] shell_isolate_writable` follows. A directory that is not there is skipped silently:
    /// a list of places to look is not a promise that each one exists.
    pub dirs: Vec<PathBuf>,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            index_budget_chars: crate::skills::DEFAULT_INDEX_BUDGET_CHARS,
            dirs: Vec::new(),
        }
    }
}

/// `[plugins]`: where plugins live and which ones may load.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsConfig {
    /// Root of the shared plugin directory (default `<config_dir>/plugins`). A profile's
    /// own `plugins/` directory is always searched first. `""` is no directory rather than
    /// `~/.eclipse` (`#1926`).
    #[serde(deserialize_with = "empty_path_is_none")]
    pub dir: Option<PathBuf>,
    /// Allowlist. A plugin that is not listed is not loaded; an empty list loads none.
    pub enabled: Vec<String>,
    /// What this config agreed to trust a manifest about (`#1012`): `plugin:tool` for one tool, or
    /// `plugin` for everything that plugin ships.
    ///
    /// Two things in a manifest are the plugin's own word and not the config's — `policy = "allow"`
    /// on a tool it ships (it runs without asking) and `override = true` on a built-in (it replaces
    /// one). Neither is honoured without an entry here: the tool registers as `ask`, and an
    /// override is refused with a message naming the entry to add.
    pub trust: Vec<String>,
    /// Default ceiling for one MCP server call, for `[[mcp]]` entries that state no
    /// `timeout_secs` of their own. Clamped to 1–600 s like any plugin timeout.
    pub mcp_timeout_secs: Option<u64>,
}

impl Config {
    /// Load from `explicit` (must exist) or the default path (optional), then apply
    /// environment overrides, using the real process environment.
    pub fn load(explicit: Option<&Path>) -> Result<Config> {
        Self::load_with(explicit, &process_env)
    }

    pub fn load_with(explicit: Option<&Path>, env: EnvFn) -> Result<Config> {
        Self::load_with_profile(explicit, None, env)
    }

    /// Load the base config, then the profile's overlay (`profiles/<name>/config.toml`, if it
    /// exists) on top of it, then environment overrides. Keys the overlay does not mention
    /// keep the base value; a key it does mention replaces it (tables are merged, so a
    /// profile can change one provider field without restating the rest).
    ///
    /// The profile also comes from `ECLIPSE_PROFILE`; an explicit argument wins. The name
    /// `default` is the default profile: it may still have an overlay and its own plugins,
    /// but its state lives in the plain state directory.
    pub fn load_with_profile(
        explicit: Option<&Path>,
        profile: Option<&str>,
        env: EnvFn,
    ) -> Result<Config> {
        Self::load_layers(explicit, profile, None, None, env)
    }

    /// Load `base_text` in place of reading the base file, with the profile's overlay taken from
    /// `overlay_text` or, when that is `None`, from disk (`#1008`).
    ///
    /// This is what a settings writer needs to prove an edit before saving it. A base file can be
    /// proved by loading a copy of it, but a profile's overlay cannot: the loader merges it over the
    /// base, so the overlay on its own is not a configuration. Handing the text in is the only way
    /// to ask "what would the next run load if this were the file" without writing it first.
    pub fn load_with_text(
        explicit: Option<&Path>,
        profile: Option<&str>,
        base_text: &str,
        overlay_text: Option<&str>,
        env: EnvFn,
    ) -> Result<Config> {
        Self::load_layers(explicit, profile, Some(base_text), overlay_text, env)
    }

    fn load_layers(
        explicit: Option<&Path>,
        profile: Option<&str>,
        base_text: Option<&str>,
        overlay_text: Option<&str>,
        env: EnvFn,
    ) -> Result<Config> {
        let profile = profile
            .map(str::to_string)
            .or_else(|| env("ECLIPSE_PROFILE"))
            .filter(|p| !p.trim().is_empty())
            // `default` is the base config, not a profile with a directory of its own. `state_dir_for`
            // and `Where` already read it that way while `context_dir` and this loader did not, so
            // `--profile default`, `ECLIPSE_PROFILE=default` and `[web] default_profile = "default"`
            // detached memory and scripts into `profiles/default/` and left state in the root — one
            // install split across two directories (#544).
            .filter(|p| p != "default");
        if let Some(name) = &profile {
            validate_profile_name(name)?;
        }
        // `.env` is read before the TOML is parsed, because the TOML can reference it:
        // `api_key = "${OPENAI_API_KEY}"` needs the value to exist by the time it is resolved.
        let dotenv = Dotenv::load(env, profile.as_deref())?;
        // One lookup for the whole load: the real environment wins, `.env` fills the gaps — and an
        // empty `.env` value is a gap, not an answer. `process_env`, `${VAR}` interpolation and
        // `pin_route` all treat empty as absent; a raw `.env` value was the one layer that did not,
        // so a half-typed `ECLIPSE_API_KEY=` blanked the key the file already had and requests went
        // out unauthenticated while looking like a server problem.
        let lookup = |k: &str| {
            env(k).or_else(|| {
                dotenv
                    .values
                    .get(k)
                    .filter(|v| !v.is_empty())
                    .map(String::as_str)
                    .map(str::to_string)
            })
        };
        let lookup: EnvFn<'_> = &lookup;

        let base_path = match explicit {
            Some(p) => Some(p.to_path_buf()),
            None => match env("ECLIPSE_CONFIG") {
                // A set variable that points nowhere is not a config that falls back to the
                // defaults: it is a typo, and the loader should say which file it could not read.
                Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
                // `exists()` answers `false` for every stat failure, which made an unreadable
                // `config.toml` load as the built-in defaults with nothing said (`#867`). Only
                // `NotFound` is "there is no file".
                _ => match config_path(env) {
                    Some(p) => match p.try_exists() {
                        Ok(true) => Some(p),
                        Ok(false) => None,
                        Err(e) => return Err(Error::io(&p, e)),
                    },
                    None => None,
                },
            },
        };
        // Kept before the value below takes `base_path` for its own error message: this is what
        // the config's directories follow (`#867`).
        let source_path = base_path.clone();
        // The file a `[hooks]` mistake is blamed on: the overlay when the profile has one.
        let mut hooks_path = base_path.clone();
        let mut value = match (&base_path, base_text) {
            // The text a writer is about to save, blamed on the file it will be saved to: the
            // interpolation and the profile directories both follow that path.
            (Some(p), Some(text)) => {
                let mut parsed = parse_toml_text(text, p)?;
                crate::interpolate::in_value(&mut parsed, p, lookup)?;
                parsed
            }
            (Some(p), None) => {
                let mut parsed = read_toml(p)?;
                crate::interpolate::in_value(&mut parsed, p, lookup)?;
                parsed
            }
            (None, Some(text)) => {
                let named = Path::new("<text>");
                let mut parsed = parse_toml_text(text, named)?;
                crate::interpolate::in_value(&mut parsed, named, lookup)?;
                parsed
            }
            (None, None) => toml::Value::try_from(Config::default())
                .map_err(|e| Error::Config(e.to_string()))?,
        };
        if let Some(name) = &profile {
            if let Some(dir) = profile_dir(env, name) {
                let overlay = dir.join("config.toml");
                // A writer's edited overlay text stands in for the file on disk: proving an overlay
                // means asking what the next run would load if this text were saved (`#1008`).
                let overlay_toml = match overlay_text {
                    Some(text) => Some(text.to_string()),
                    None if overlay.try_exists().map_err(|e| Error::io(&overlay, e))? => Some(
                        std::fs::read_to_string(&overlay).map_err(|e| Error::io(&overlay, e))?,
                    ),
                    None => None,
                };
                if let Some(text) = overlay_toml {
                    let mut over = parse_toml_text(&text, &overlay)?;
                    // The profile's own `.env` is already in `lookup`, so a `${VAR}` here can
                    // refer to a secret only that profile has.
                    crate::interpolate::in_value(&mut over, &overlay, lookup)?;
                    if over.get("hooks").is_some() {
                        hooks_path = Some(overlay.clone());
                    }
                    merge_toml(&mut value, over);
                }
            }
        }
        let mut cfg: Config = value
            .try_into()
            .map_err(|e: toml::de::Error| Error::Parse {
                path: base_path.unwrap_or_else(|| PathBuf::from("<defaults>")),
                message: e.to_string(),
            })?;
        cfg.profile = profile;
        cfg.source_path = source_path;
        cfg.apply_env(lookup);
        cfg.dotenv = dotenv;
        // At load, so a typo in the route table is the first thing said and not the thing a
        // run trips over once it has already started talking to a server.
        cfg.validate_routes()?;
        cfg.memory.validate()?;
        cfg.context.validate()?;
        cfg.audio.validate()?;
        cfg.generation.validate()?;
        cfg.tools.validate()?;
        // `#1621`: a `[[lsp.server]]` with no command or no extensions can never run, and two
        // servers with one name make the registry's `(server, root)` key ambiguous.
        cfg.lsp.validate()?;
        // `#509`: a bot name is parsed back out of `origin` and spelled into a URL, so a name
        // that cannot survive either is a startup error rather than a tab that never lists it.
        cfg.validate_bots()?;
        crate::hooks::validate(&cfg.hooks).map_err(|message| Error::Parse {
            path: hooks_path.unwrap_or_else(|| PathBuf::from("<defaults>")),
            message,
        })?;
        Ok(cfg)
    }

    /// The profile name in effect, `default` when none was selected.
    pub fn profile_name(&self) -> &str {
        self.profile.as_deref().unwrap_or("default")
    }

    /// This profile's state directory (sessions, REPL history).
    pub fn state_dir(&self, env: EnvFn) -> Result<PathBuf> {
        state_dir_for(env, self.profile.as_deref())
            .ok_or_else(|| Error::Config("cannot determine state dir: HOME is not set".into()))
    }

    /// Where generation templates are read from: `[generation] template_dir`, else
    /// `<config dir>/generation-templates`. A relative value is under the config dir, the same rule
    /// `[plugins] dir` follows (`#1419`), so all three binaries agree on one folder.
    pub fn generation_template_dir(&self, env: EnvFn) -> PathBuf {
        let raw = self.generation.template_dir.trim();
        if raw.is_empty() {
            return home_root(env)
                .map(|root| root.join(DEFAULT_GENERATION_TEMPLATE_DIR))
                .unwrap_or_else(|| PathBuf::from(DEFAULT_GENERATION_TEMPLATE_DIR));
        }
        expand_dir(Path::new(raw), env)
    }

    /// The host-side ComfyUI output directory, when the operator named one. `~` and relative paths
    /// are expanded the same way every other configured directory is.
    pub fn generation_output_dir(&self, env: EnvFn) -> Option<PathBuf> {
        let raw = self.generation.output_dir.trim();
        (!raw.is_empty()).then(|| expand_dir(Path::new(raw), env))
    }

    /// Where plugins are looked for, in order: this profile's own `plugins/` directory
    /// first, then the shared one (`[plugins] dir`, else `<config_dir>/plugins`). A profile
    /// copy of a plugin shadows the shared copy.
    ///
    /// `#1419`: `[plugins] dir` is read with `expand_dir`, so a relative one is under the Eclipse
    /// home — the same folder for the CLI, the gateway and the dashboard — rather than under
    /// whichever directory each of them was started from.
    pub fn plugins_dirs(&self, env: EnvFn) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(name) = &self.profile {
            if let Some(dir) = profile_dir(env, name) {
                out.push(dir.join("plugins"));
            }
        }
        let shared = match &self.plugins.dir {
            Some(p) => expand_dir(p, env),
            None => match config_dir(env) {
                Some(d) => d.join("plugins"),
                None => return out,
            },
        };
        if !out.contains(&shared) {
            out.push(shared);
        }
        out
    }

    pub fn from_file(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
        Self::from_toml_str(&text).map_err(|message| Error::Parse {
            path: path.to_path_buf(),
            message,
        })
    }

    pub fn from_toml_str(text: &str) -> std::result::Result<Config, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// `ECLIPSE_BASE_URL`, `ECLIPSE_API_KEY`, `ECLIPSE_MODEL`.
    ///
    /// These describe `[provider]`, the `default` route, and nothing else: one variable cannot
    /// sensibly be the key for every route in a chain. A named route takes its key from its
    /// own `api_key_env`.
    pub fn apply_env(&mut self, env: EnvFn) {
        // Only when `[provider]` is in use, or when the file has no routes at all. All three
        // variables describe the `default` route, so applying one to a routes-only config invented
        // a `default` route that its `fallback` does not name, and `validate_routes` then refused a
        // file that loads fine from a clean shell (#543). `ECLIPSE_API_KEY` was already guarded for
        // exactly this reason; the other two were not.
        if self.provider.route.is_empty() || self.provider.declares_connection() {
            if let Some(v) = env("ECLIPSE_BASE_URL") {
                self.provider.base_url = v;
            }
            if let Some(v) = env("ECLIPSE_MODEL") {
                self.provider.model = v;
            }
            // `#867`: shipped in `ENV_TEMPLATE`, described in `ENV_ABOUT`, and read by nothing —
            // so the file promised a knob that changed no request. It describes the `default`
            // route like the three above it, and is guarded the same way.
            if let Some(v) = env("ECLIPSE_REASONING_EFFORT") {
                self.provider.reasoning_effort = Some(v);
            }
            apply_key_env(&mut self.provider, env, env("ECLIPSE_API_KEY"));
        }
        for route in &mut self.provider.route {
            apply_key_env(&mut route.config, env, None);
        }
    }

    /// Serialise to TOML with every secret-looking value replaced, safe to print.
    ///
    /// Redaction follows the key name rather than a list of known fields, so a new setting
    /// called `api_token` is covered the day it is added instead of the day someone
    /// remembers to add it here.
    pub fn to_toml_redacted(&self) -> Result<String> {
        let mut value = toml::Value::try_from(self).map_err(|e| Error::Config(e.to_string()))?;
        redact(&mut value);
        toml::to_string_pretty(&value).map_err(|e| Error::Config(e.to_string()))
    }

    /// Fail early, with an actionable message, if the provider is not configured.
    pub fn require_provider(&self) -> Result<()> {
        self.chain().map(|_| ())
    }

    /// The routes the file declares, `default` first when `[provider]` is in use.
    ///
    /// With no routes at all `default` is always listed, so a bare config still has one
    /// route and says what is wrong with it rather than that it has none.
    pub fn declared_routes(&self) -> Vec<NamedRoute> {
        let mut out = Vec::new();
        if self.provider.route.is_empty() || self.provider.declares_connection() {
            // `#3238`: the `default` route is a route like any other, and `[provider] max_parallel`
            // is where a stock install states its lane count — it was the one route with no way to.
            out.push(
                NamedRoute::new(DEFAULT_ROUTE, &self.provider)
                    .with_flare_shape(self.provider.max_parallel, None),
            );
        }
        out.extend(self.provider.route.iter().map(|r| {
            NamedRoute::new(&r.name, &r.config).with_flare_shape(r.max_parallel, r.group.clone())
        }));
        out
    }

    /// The declared routes the run chain never reaches.
    ///
    /// `[provider] fallback` *is* the chain (`#730`), so a route declared beside it is reachable
    /// only by `--route NAME` — and nothing said so: `config check` answered "every key is read"
    /// and `doctor` had no line for it, so the way to find out was to have typed the flag already.
    /// A route a role names (`aux`, `delegate`, `[vision] route`, `[audio]`) does reach a request,
    /// so it is not reported here: those are the routes that are used without being in the chain.
    pub fn routes_outside_chain(&self) -> Vec<String> {
        let chain = self.chain_route_names();
        self.provider
            .route
            .iter()
            .map(|r| r.name.clone())
            .filter(|name| !chain.contains(name) && !self.named_as_role(name))
            .collect()
    }

    /// The declared routes the run chain never reaches, whether or not a role names them (`#958`).
    ///
    /// This is the picker's list, not `doctor`'s, and the difference is the whole point: a route is
    /// pickable because it is declared and outside the chain. A role naming it (`approver`,
    /// `judge`, `title`, `aux`, `delegate`, `[vision] route`, an audio lane) says where *that*
    /// request goes; it says nothing about whether a person may pin a turn there. `#875` added the
    /// role filter to `routes_outside_chain` because its sentence is advice about `fallback`, and a
    /// route a role already drives does not need that advice — but the filter then hid those routes
    /// from `/model` and the dashboard, which is not advice at all.
    pub fn pickable_routes_outside_chain(&self) -> Vec<String> {
        let chain = self.chain_route_names();
        self.provider
            .route
            .iter()
            .map(|r| r.name.clone())
            .filter(|name| !chain.contains(name) && !self.media_only_route(name))
            .collect()
    }

    /// Whether the only thing that sends to `name` is an audio lane: `[audio] transcribe` or
    /// `[audio] speak`.
    ///
    /// The audio lanes are routes by the same rule as `aux` (`#648`), so they appear beside the
    /// chat routes — but a picker row means "pin a turn here", and a whisper or an OmniVoice
    /// endpoint has nothing to answer a turn with. A route that is in the chain, or that any
    /// other role names, is not media-only: an endpoint that transcribes *and* chats is two
    /// things, and the second one is a chat route. Filtering here, rather than in a front-end,
    /// is what keeps the dashboard picker and `/model` from disagreeing.
    fn media_only_route(&self, name: &str) -> bool {
        // A ComfyUI route is media-only for the same reason the audio lanes are: it answers
        // `/prompt`, not `/chat/completions`, so offering it in `/model` is a broken picker entry.
        if self.audio.transcribe.trim() != name
            && self.audio.speak.trim() != name
            && self.generation.comfyui.trim() != name
        {
            return false;
        }
        let others = [
            self.provider.aux.as_deref().unwrap_or(""),
            self.provider.delegate.as_deref().unwrap_or(""),
            self.provider.approver.as_deref().unwrap_or(""),
            self.provider.title.as_deref().unwrap_or(""),
            self.provider.judge.as_deref().unwrap_or(""),
            self.vision.route.trim(),
        ];
        // `#3141`: `[provider.roles]` names routes by the same rule as the keys above, and leaving
        // it out hid a route that transcribes *and* takes a role from `/model` and the dashboard
        // picker — the doc comment's "that any other role names is not media-only" was not true.
        !others.iter().any(|role| !role.is_empty() && *role == name)
            && !self.provider.roles.values().any(|role| role.trim() == name)
    }

    /// The names `[provider] fallback` lists, or the single hop the chain means without a list.
    fn chain_route_names(&self) -> Vec<String> {
        match &self.provider.fallback {
            Some(list) if !list.is_empty() => list.clone(),
            // Without a list (or with the empty list an overlay writes to clear it) the chain is
            // `default` alone, and `chain()` refuses a config that declares routes and says
            // nothing about which to use — that error names them already.
            _ if self.provider.declares_connection() || self.provider.route.is_empty() => {
                vec![DEFAULT_ROUTE.to_string()]
            }
            _ => Vec::new(),
        }
    }

    /// `#2998`: the setting a declared route collides with, when the route's name is a role's own
    /// key name and that key is empty.
    ///
    /// [`named_as_role`](Self::named_as_role) matches a route name against the role **values**,
    /// never against the key a role is called by. So a person who writes
    /// `[[provider.route]] name = "aux"` and leaves `[provider] aux` empty gets a route that drives
    /// nothing, and [`routes_outside_chain`](Self::routes_outside_chain) then offers the two wrong
    /// answers: add it to `fallback` (sends housekeeping turns to a chat model) or leave it by name
    /// (leaves it dead). `[provider] aux = "aux"` — the one that makes the route live — is the one
    /// nothing mentions. This returns it.
    ///
    /// `None` when the name is no role's key, and `None` when that key is already set: then
    /// `named_as_role` has skipped the route already and there is nothing to report.
    pub fn role_key_named(&self, name: &str) -> Option<&'static str> {
        let p = &self.provider;
        let provider: [(&'static str, &str); 5] = [
            ("provider.aux", p.aux.as_deref().unwrap_or("")),
            ("provider.delegate", p.delegate.as_deref().unwrap_or("")),
            ("provider.approver", p.approver.as_deref().unwrap_or("")),
            ("provider.title", p.title.as_deref().unwrap_or("")),
            ("provider.judge", p.judge.as_deref().unwrap_or("")),
        ];
        let others: [(&'static str, &str); 4] = [
            ("audio.transcribe", self.audio.transcribe.trim()),
            ("audio.speak", self.audio.speak.trim()),
            ("vision.route", self.vision.route.trim()),
            ("generation.comfyui", self.generation.comfyui.trim()),
        ];
        provider
            .iter()
            .chain(others.iter())
            .find(|(key, value)| {
                // A key is called by its own last segment: `provider.aux` is `aux`.
                key.rsplit('.').next() == Some(name) && value.trim().is_empty()
            })
            .map(|(key, _)| *key)
    }

    /// What to say about a route `[provider] fallback` does not name (`#730`).
    ///
    /// One sentence for both readers — `doctor`'s finding and `config check`'s note — because a
    /// second copy is a second chance for the two to disagree. `#2998` is the case that made that
    /// matter: a route named after an unset role key is not "reachable only with `--route`", it is
    /// one setting away from being live, and the sentence has to say which.
    pub fn unreached_route_detail(&self, name: &str) -> String {
        match self.role_key_named(name) {
            Some(key) => format!(
                "route `{name}` is declared and `[{table}] {leaf}` is empty — the route drives \
                 nothing: the `{name}` role falls back to the selected route",
                table = key.rsplit_once('.').map(|(t, _)| t).unwrap_or("provider"),
                leaf = key.rsplit('.').next().unwrap_or(name),
            ),
            None => format!(
                "route `{name}` is declared but `[provider] fallback` does not name it — it is \
                 reachable only with `--route {name}`"
            ),
        }
    }

    /// What to do about it (`#730`, `#2998`). For a name collision the fix is the **setting**, not
    /// the chain: adding a housekeeping route to `fallback` sends ordinary turns to it.
    pub fn unreached_route_fix(&self, name: &str) -> String {
        match self.role_key_named(name) {
            Some(key) => format!(
                "set `[{table}] {leaf} = \"{name}\"` to make the route that role's, or delete the \
                 route if you do not use it",
                table = key.rsplit_once('.').map(|(t, _)| t).unwrap_or("provider"),
                leaf = key.rsplit('.').next().unwrap_or(name),
            ),
            None => format!(
                "add `\"{name}\"` to `[provider] fallback` to make it part of the chain, or leave \
                 it as a route you reach by name"
            ),
        }
    }

    /// Whether some role in the config sends requests to the route called `name`.
    fn named_as_role(&self, name: &str) -> bool {
        let vision = self.vision.route.trim();
        // `#875`: `approver`, `title` and `judge` are routing roles as surely as `aux` is — they
        // are validated by name in `validate_routes` — and leaving them out made doctor report a
        // route used only as `provider.judge` as "reachable only with --route". That advice costs
        // money and privacy: adding it to `fallback` sends ordinary turns there.
        let roles: [&str; 7] = [
            self.provider.aux.as_deref().unwrap_or(""),
            self.provider.delegate.as_deref().unwrap_or(""),
            self.provider.approver.as_deref().unwrap_or(""),
            self.provider.title.as_deref().unwrap_or(""),
            self.provider.judge.as_deref().unwrap_or(""),
            vision,
            // The audio lanes are routes by the same rule as `aux` (`#648`).
            if self.audio.transcribe.trim().is_empty() {
                ""
            } else {
                self.audio.transcribe.trim()
            },
        ];
        roles.contains(&name)
            // `#3138`: and the values of `[provider.roles]`, the table `#3007` added. A route named
            // only there is as live as one named by a top-level role key — leaving the table out
            // had `routes_outside_chain` report it as never reached and advise adding it to
            // `fallback`, which sends ordinary turns to a housekeeping route.
            || self.provider.roles.values().any(|r| r.trim() == name)
            || self.audio.speak.trim() == name
            // `[generation] comfyui` is a routing role by the same rule (`#1850`): a ComfyUI
            // server declared as a route and named only here is not a chat route, and doctor
            // telling the operator to add it to `fallback` would send turns to a render server.
            || self.generation.comfyui.trim() == name
    }

    /// The routes that exist, for a sentence that has to name them.
    ///
    /// A route whose label is not its id is written `default (mmnuc)`: the id is what a command
    /// takes, the label is what the person typed into the file, and an error that showed only one
    /// of them would leave the reader unable to find the other (`#735`).
    pub fn route_names(&self) -> String {
        let names: Vec<String> = self
            .declared_routes()
            .into_iter()
            .map(|r| {
                if r.label == r.name {
                    r.name
                } else {
                    format!("{} ({})", r.name, r.label)
                }
            })
            .collect();
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    }

    /// One declared route by the word a person uses for it — its id, or the `name` it was given.
    pub fn route_named(&self, wanted: &str) -> Option<NamedRoute> {
        find_route(&self.declared_routes(), wanted).cloned()
    }

    /// Every config key that names the route `name`, derived from the parsed config fields.
    ///
    /// Built directly from the struct rather than a string scan so it cannot miss a key that
    /// [`Self::validate_routes`] checks: a removal tool that leaves one reference behind leaves a
    /// file the next load refuses.
    pub fn route_references(&self, name: &str) -> Vec<&'static str> {
        let wanted = name.trim();
        if wanted.is_empty() {
            return Vec::new();
        }
        let mut refs = Vec::new();
        if self
            .provider
            .fallback
            .as_deref()
            .is_some_and(|list| list.iter().any(|r| r.trim() == wanted))
        {
            refs.push("provider.fallback");
        }
        for (path, slot) in [
            ("provider.aux", self.provider.aux.as_deref()),
            ("provider.approver", self.provider.approver.as_deref()),
            ("provider.title", self.provider.title.as_deref()),
            ("provider.judge", self.provider.judge.as_deref()),
            ("provider.delegate", self.provider.delegate.as_deref()),
        ] {
            if slot.is_some_and(|r| r.trim() == wanted) {
                refs.push(path);
            }
        }
        if self.vision.route.trim() == wanted {
            refs.push("vision.route");
        }
        if self.audio.transcribe.trim() == wanted {
            refs.push("audio.transcribe");
        }
        if self.audio.speak.trim() == wanted {
            refs.push("audio.speak");
        }
        if self.generation.comfyui.trim() == wanted {
            refs.push("generation.comfyui");
        }
        if self
            .flares
            .routes
            .as_deref()
            .is_some_and(|list| list.iter().any(|r| r.trim() == wanted))
        {
            refs.push("flares.routes");
        }
        // `#3139`: `[provider.roles]` names routes by the same rule as the keys above and
        // `validate_routes` checks every entry, so a reference list that omitted the table
        // violated this method's own doc comment — and a removal tool that trusts it left the
        // reference behind and had its result refused by the read-back.
        //
        // The role name is the key's own spelling (`judgement`, not `judge`), so the paths a
        // caller reports are ones the file actually holds. They are `&'static str` because the
        // four role names are the whole set (`router::ROLES`); a role outside it is refused at
        // load, so a route named there cannot be a route this build resolves.
        for (role, path) in [
            ("approver", "provider.roles.approver"),
            ("title", "provider.roles.title"),
            ("judgement", "provider.roles.judgement"),
            ("delegate", "provider.roles.delegate"),
        ] {
            if self
                .provider
                .roles
                .get(role)
                .is_some_and(|r| r.trim() == wanted)
            {
                refs.push(path);
            }
        }
        refs
    }

    /// Check the route table: every rule is something a run would otherwise find out halfway
    /// through, and each message names the route or the key at fault.
    ///
    /// `[provider]` itself is not checked here — whether `base_url` and `model` are set is
    /// asked when a run needs it ([`Config::chain`]), which is why `config show` and
    /// `config init` work on a half-written file.
    pub fn validate_routes(&self) -> Result<()> {
        let p = &self.provider;
        // `[provider] name` is a label, so its job is to be readable and unambiguous (`#735`).
        // The id stays `default`; a label repeated by a route would make `--route` depend on which
        // half of the pair the reader meant, so it is refused here rather than resolved by order.
        if let Some(label) = p.name.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
            if label.chars().count() > 32 || label.chars().any(char::is_control) {
                return Err(Error::Config(format!(
                    "provider.name is a label of at most 32 printable characters, got `{label}`"
                )));
            }
            if let Some(clash) = p.route.iter().find(|r| r.name.trim() == label) {
                return Err(Error::Config(format!(
                    "`[provider] name = \"{label}\"` and route `{}` are called the same thing; a \
                     route's name is its id, so the label needs another word",
                    clash.name
                )));
            }
        }
        let mut seen: Vec<&str> = Vec::new();
        for (i, r) in p.route.iter().enumerate() {
            let name = r.name.trim();
            if name.is_empty() {
                return Err(Error::Config(format!(
                    "provider.route #{} has no name; every [[provider.route]] needs `name = \"...\"`",
                    i + 1
                )));
            }
            if seen.contains(&name) {
                return Err(Error::Config(format!(
                    "two routes are named `{name}`; route names must be unique"
                )));
            }
            seen.push(name);
            if name == DEFAULT_ROUTE && p.declares_connection() {
                return Err(Error::Config(format!(
                    "a route is named `{DEFAULT_ROUTE}`, but `[provider]` is also set and is the \
                     route of that name; rename the route, or move its settings out of [provider]"
                )));
            }
            if r.config.fallback.is_some()
                || r.config.aux.is_some()
                || r.config.approver.is_some()
                || r.config.title.is_some()
                || r.config.judge.is_some()
                || r.config.delegate.is_some()
                || !r.config.roles.is_empty()
                || !r.config.route.is_empty()
            {
                return Err(Error::Config(format!(
                    "route `{name}` has its own `fallback`, `aux`, `approver`, `title`, `judge`, \
                     `delegate`, `roles` or `route`; those belong directly under [provider], not \
                     inside a route"
                )));
            }
            if r.config.base_url.trim().is_empty() {
                return Err(Error::Config(format!(
                    "route `{name}` has no base_url; a route is a complete provider \
                     configuration and does not inherit from [provider]"
                )));
            }
            if r.config.model.trim().is_empty() {
                return Err(Error::Config(format!(
                    "route `{name}` has no model; a route is a complete provider \
                     configuration and does not inherit from [provider]"
                )));
            }
        }
        // `#1962`: an empty list is how a profile overlay clears what the base declared, so it
        // is no longer a typo: it means "unset" — every declared route for a fan-out, `default`
        // alone for the chain — but a name written beside it is still checked.
        if let Some(routes) = &self.flares.routes {
            if !routes.is_empty() {
                let declared = self.declared_routes();
                let mut seen: Vec<&str> = Vec::new();
                for name in routes {
                    if !declared.iter().any(|r| r.name == *name) {
                        return Err(Error::Config(format!(
                            "flares.routes names `{name}`, which is not a declared route. Declared: {}",
                            declared
                                .iter()
                                .map(|r| r.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )));
                    }
                    if seen.contains(&name.as_str()) {
                        return Err(Error::Config(format!(
                            "flares.routes lists `{name}` twice; it is a set of lanes, and naming one \
                             twice says nothing"
                        )));
                    }
                    seen.push(name);
                }
            }
        }
        if let Some(fallback) = &p.fallback {
            if !fallback.is_empty() {
                let declared = self.declared_routes();
                let mut listed: Vec<&str> = Vec::new();
                for name in fallback {
                    // A hop may be written by id or by label (`#735`); both must name a route, and
                    // two spellings of one route count as listing it twice.
                    let Some(route) = find_route(&declared, name) else {
                        return Err(Error::Config(format!(
                            "provider.fallback names `{name}`, which is not a route. Routes that \
                         exist: {}",
                            self.route_names()
                        )));
                    };
                    if listed.contains(&route.name.as_str()) {
                        return Err(Error::Config(format!(
                            "provider.fallback lists `{name}` twice; each route is tried at most \
                         once per run"
                        )));
                    }
                    listed.push(route.name.as_str());
                }
                // `[provider]` set a connection key, so it *is* the route `default` — and `fallback`
                // is the whole chain, without it. The endpoint the user wrote down would never be
                // called. Refused rather than run: both ways out are one word, and a chain that
                // quietly omits the primary is the kind of thing found months later from a bill.
                // A hop written as the label counts as listing `default`: the file says `mmnuc`, and
                // refusing that would be asking for the id of the route the same file just named.
                if p.declares_connection()
                    && !listed
                        .iter()
                        .any(|name| *name == DEFAULT_ROUTE || *name == p.label())
                {
                    return Err(Error::Config(
                        "`[provider]` sets a connection, but provider.fallback is the whole chain \
                     and does not list `default`, so that endpoint would never be called. Put \
                     `default` first in `fallback`, or move the connection keys into a route \
                     and leave `[provider]` to `fallback` alone"
                            .into(),
                    ));
                }
            }
        }
        if let Some(aux) = &p.aux {
            if aux.trim().is_empty() {
                return Err(Error::Config(
                    "provider.aux is empty; name the route that does housekeeping, or remove \
                     the key to use the route the run is on"
                        .into(),
                ));
            }
            if self.route_named(aux).is_none() {
                return Err(Error::Config(format!(
                    "provider.aux names `{aux}`, which is not a route. Routes that exist: {}",
                    self.route_names()
                )));
            }
        }
        // `#3007`: `[provider.roles]` is validated the way every other role key is — an unknown
        // route is a load error naming the routes that exist, not a role that silently falls back
        // to `aux` while the file says otherwise. An unknown *role* is refused too: the four
        // names are the whole set, and a typo that matched nothing would be a pin that never
        // applied.
        for (role, route) in &p.roles {
            if !crate::router::ROLES.contains(&role.as_str()) {
                return Err(Error::Config(format!(
                    "provider.roles names `{role}`, which is not a role. The roles are: {}",
                    crate::router::ROLES.join(", ")
                )));
            }
            if route.trim().is_empty() {
                return Err(Error::Config(format!(
                    "provider.roles.{role} is empty; name a route, or remove the key so the role \
                     falls back to `[provider] aux` and then to the route the run is on"
                )));
            }
            if self.route_named(route).is_none() {
                return Err(Error::Config(format!(
                    "provider.roles.{role} names `{route}`, which is not a route. Routes that \
                     exist: {}",
                    self.route_names()
                )));
            }
        }
        if let Some(delegate) = &p.delegate {
            if delegate.trim().is_empty() {
                return Err(Error::Config(
                    "provider.delegate is empty; name the route subagents run on, or remove \
                     the key to use the route the run is on"
                        .into(),
                ));
            }
            if self.route_named(delegate).is_none() {
                return Err(Error::Config(format!(
                    "provider.delegate names `{delegate}`, which is not a route. Routes that \
                     exist: {}",
                    self.route_names()
                )));
            }
        }
        // `#799`: one route per housekeeping job, refused by name when it names nothing — the same
        // rule `aux` follows, and for the same reason: a role that silently fell back would send a
        // verdict, a title or a goal judgement to a route nobody chose.
        for (key, value) in [
            ("approver", &p.approver),
            ("title", &p.title),
            ("judge", &p.judge),
        ] {
            let Some(name) = value else { continue };
            if name.trim().is_empty() {
                return Err(Error::Config(format!(
                    "provider.{key} is empty; name the route that answers it, or remove the key \
                     to fall back to `aux` and then to the route the run is on"
                )));
            }
            if self.route_named(name).is_none() {
                return Err(Error::Config(format!(
                    "provider.{key} names `{name}`, which is not a route. Routes that exist: {}",
                    self.route_names()
                )));
            }
        }
        // `[vision] route` is checked here for the same reason `aux` is: a name that matches no
        // route would otherwise be a picture described by the fallback route the run happens to be
        // on, which is a picture sent somewhere nobody chose (`#346`).
        let vision_route = self.vision.route.trim();
        if !vision_route.is_empty() && self.route_named(vision_route).is_none() {
            return Err(Error::Config(format!(
                "vision.route names `{vision_route}`, which is not a route. Routes that exist: {}",
                self.route_names()
            )));
        }
        // `[audio] transcribe` and `[audio] speak`: checked at load rather than at request time so
        // an unknown route or an unapproved cloud audio endpoint is refused before a voice memo
        // can ever be sent off this machine (`#648`).
        let declared = self.declared_routes();
        for (role, raw_name) in [
            ("transcribe", self.audio.transcribe.trim()),
            ("speak", self.audio.speak.trim()),
        ] {
            if raw_name.is_empty() {
                continue;
            }
            let Some(route) = crate::config::find_route(&declared, raw_name) else {
                return Err(Error::Config(format!(
                    "audio.{role} names `{raw_name}`, which is not a route. Routes that exist: {}",
                    self.route_names()
                )));
            };
            let url = route.config.base_url.trim();
            if url.is_empty() {
                return Err(Error::Config(format!(
                    "`[audio] {role} = \"{raw_name}\"` points at a route with no `base_url`"
                )));
            }
            if !crate::vision::is_local_url(url) && !self.audio.allow_cloud {
                // `#1418`: the address is the leak here, not the route name — an audio lane with
                // `https://:token@host/v1` on a cloud-less config printed the token in the refusal.
                let shown = redact_url(url).unwrap_or_else(|| url.to_string());
                return Err(Error::Config(format!(
                    "`[audio] {role} = \"{raw_name}\"` ({shown}) is not on this machine, and \
                     sending audio there would leave it — set `[audio] allow_cloud = true` if that \
                     is what you want"
                )));
            }
        }
        // `[generation] comfyui`: the same rule as `[audio]` — an unknown route or a
        // not-approved remote endpoint is refused before a render can ever be queued (`#1850`).
        // The route's `base_url` is the ComfyUI HTTP root, not an OpenAI `/v1` base, so the only
        // shape checked here is that it is an http(s) URL.
        let comfy = self.generation.comfyui.trim();
        if !comfy.is_empty() {
            let Some(route) = crate::config::find_route(&declared, comfy) else {
                return Err(Error::Config(format!(
                    "generation.comfyui names `{comfy}`, which is not a route. Routes that exist: {}",
                    self.route_names()
                )));
            };
            let url = route.config.base_url.trim();
            if url.is_empty() {
                return Err(Error::Config(format!(
                    "`[generation] comfyui = \"{comfy}\"` points at a route with no `base_url`"
                )));
            }
            if !url.starts_with("http://") && !url.starts_with("https://") {
                let shown = redact_url(url).unwrap_or_else(|| url.to_string());
                return Err(Error::Config(format!(
                    "`[generation] comfyui = \"{comfy}\"` ({shown}) is not an http(s) URL; it is the \
                     ComfyUI root, e.g. `http://127.0.0.1:8188`"
                )));
            }
            if !crate::vision::is_local_url(url) && !self.generation.allow_cloud {
                // `#1418`: the address is the leak here, not the route name.
                let shown = redact_url(url).unwrap_or_else(|| url.to_string());
                return Err(Error::Config(format!(
                    "`[generation] comfyui = \"{comfy}\"` ({shown}) is not on this machine, and \
                     every render would leave it — set `[generation] allow_cloud = true` if that \
                     is what you want"
                )));
            }
        }
        Ok(())
    }

    /// Pin this configuration to a route, or leave it unpinned.
    ///
    /// `flag` is `--route`; without it `ECLIPSE_ROUTE` is read from the environment and then
    /// from the `.env` chain, the same layering every other `ECLIPSE_*` setting has. An unknown
    /// name is an error that lists the routes that exist, here rather than after a run starts.
    pub fn pin_route(&mut self, flag: Option<&str>, env: EnvFn) -> Result<()> {
        let wanted = match flag {
            Some(name) if name.trim().is_empty() => {
                return Err(Error::Config(
                    "--route needs a route name; `eclipse config show` lists them".into(),
                ))
            }
            Some(name) => Some(name.trim().to_string()),
            None => env("ECLIPSE_ROUTE")
                .or_else(|| self.dotenv.values.get("ECLIPSE_ROUTE").cloned())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
        };
        if let Some(name) = &wanted {
            if self.route_named(name).is_none() {
                return Err(self.unknown_route(name));
            }
        }
        self.route_pin = wanted;
        Ok(())
    }

    fn unknown_route(&self, name: &str) -> Error {
        Error::Config(format!(
            "unknown route `{name}`. Routes that exist: {}",
            self.route_names()
        ))
    }

    /// `#799`: `[provider] aux` is dead weight when every job that falls back to it names a route
    /// of its own — `approver`, `title` and `judge` all set. Not an error, and not a warning: the
    /// key still says what the fallback *would* be. But a key that changes nothing is the kind of
    /// thing `config check` exists to name, in the same voice as a declared route `fallback` does
    /// not reach.
    pub fn aux_is_shadowed(&self) -> Option<&str> {
        let p = &self.provider;
        let aux = p.aux.as_deref()?;
        // `#3142`: `chain()` resolves `[provider.roles]` before `aux`, so a role set only in that
        // table (`#3007`) already shadows `aux` — checking the three top-level keys alone answered
        // `None` for a config where `aux` was dead weight.
        let named = |own: Option<&String>, role: &str| own.is_some() || p.roles.contains_key(role);
        (named(p.approver.as_ref(), "approver")
            && named(p.title.as_ref(), "title")
            && named(p.judge.as_ref(), "judgement"))
        .then_some(aux)
    }

    /// The settings of the route a run will start on (`#2438`): the pinned route when `--route`
    /// (or `ECLIPSE_ROUTE`) named one, else the first route of `[provider] fallback` when there is
    /// one, else `[provider]`.
    ///
    /// `#2460`: an unpinned run with `fallback` starts on `fallback[0]` — [`Config::chain`] says
    /// so — and this read-out must name that same route rather than `[provider]`, which on a
    /// routes-only config names no server at all.
    ///
    /// For the read-outs that hold a `Config` and no agent — `context show`, `doctor` — and so
    /// must name the same route the run would use. `None` when the pin names a route the file does
    /// not declare: `pin_route` already refused that before a command ran.
    pub fn route_in_force(&self) -> Option<crate::config::ProviderConfig> {
        let all = self.declared_routes();
        let find = |name: &str| find_route(&all, name).map(|r| r.config.clone());
        match self.route_pin.as_deref() {
            Some(name) => find(name),
            // Unpinned: `chain()` starts on `fallback[0]` when there is one (`#2460`), and on
            // `[provider]` itself when there is not.
            None => match self.provider.fallback.as_deref().and_then(|l| l.first()) {
                Some(first) => find(first).or_else(|| Some(self.provider.clone())),
                None => Some(self.provider.clone()),
            },
        }
    }

    /// The window a person **stated** for the route a run will start on (`#2438`): that route's
    /// own `provider.window_tokens`, else `[context] window_tokens` when the route in force is
    /// `[provider]` itself.
    ///
    /// The same precedence [`Agent::context_window`] keeps, for the read-outs that hold a `Config`
    /// and no agent — `context show`, `doctor`, the pre-turn plan. `None` means nobody stated one
    /// for this route and the endpoint is the only place a figure can come from.
    ///
    /// `#2438`: `[context] window_tokens` answers for `[provider]`'s model and nothing else. A route
    /// that states no window of its own is asked about rather than told a number that belongs to
    /// another model — which is the whole bug, and the reason `--route ollama-cloud context show`
    /// printed `327680` for a 1,048,576-token model.
    ///
    /// [`Agent::context_window`]: ../runtime/struct.Agent.html#method.context_window
    pub fn stated_window(&self) -> Option<usize> {
        let all = self.declared_routes();
        // `#2460`: an unpinned run with `[provider] fallback` starts on `fallback[0]`, not on
        // `[provider]`, so that is the route whose stated window answers.
        let unpinned = self
            .provider
            .fallback
            .as_ref()
            .and_then(|l| l.first())
            .cloned();
        let name = match self.route_pin.as_deref() {
            Some(name) => name,
            None => match unpinned.as_deref() {
                Some(first) => first,
                // Unpinned with no fallback, `[provider]` is the route a run starts on.
                None => {
                    if self.provider.window_tokens > 0 {
                        return Some(self.provider.window_tokens);
                    }
                    return (self.context.window_tokens > 0).then_some(self.context.window_tokens);
                }
            },
        };
        // A route answers for itself and nothing else: `[provider]`'s window is a claim about
        // `[provider]`'s model, and `--route cloud` is another model elsewhere.
        let resolved = find_route(&all, name);
        let route = resolved.map(|r| r.config.window_tokens).unwrap_or(0);
        if route > 0 {
            return Some(route);
        }
        // `#2461`: a pin by `[provider]`'s `name` label resolves to the `default` route, so the
        // test is on the *resolved* route's name, never on the raw spelling of the pin.
        (self.context.window_tokens > 0 && resolved.is_some_and(|r| r.name == DEFAULT_ROUTE))
            .then_some(self.context.window_tokens)
    }

    /// The routes a run will use, in order, checked.
    ///
    /// A pinned run gets exactly one route and [`ChainSource::Pinned`]: pinning means pinned,
    /// and nothing downstream may fall back from it. Otherwise it is `[provider] fallback`, or
    /// `default` alone, which is every config that existed before routes did.
    pub fn chain(&self) -> Result<Chain> {
        self.validate_routes()?;
        let all = self.declared_routes();
        let find = |name: &str| find_route(&all, name).cloned();
        let (routes, source) = if let Some(pin) = &self.route_pin {
            let route = find(pin).ok_or_else(|| self.unknown_route(pin))?;
            (vec![route], ChainSource::Pinned)
        } else if let Some(fallback) = self.provider.fallback.as_ref().filter(|l| !l.is_empty()) {
            // validate_routes proved every name is declared.
            let routes = fallback.iter().filter_map(|n| find(n)).collect();
            (routes, ChainSource::Fallback)
        } else if self.provider.declares_connection() || self.provider.route.is_empty() {
            (
                vec![NamedRoute::new(DEFAULT_ROUTE, &self.provider)],
                ChainSource::Default,
            )
        } else {
            return Err(Error::Config(format!(
                "routes are declared but nothing says which to use: set `[provider] fallback = \
                 [...]`, or pass --route NAME. Routes that exist: {}",
                self.route_names()
            )));
        };
        for route in &routes {
            route.require_endpoint(source)?;
        }
        // A pin wins over the role routes. `--route local` is what you say when the text must
        // not leave that server; a `[provider] aux = "cheap"` or `delegate = "big"` that ignored
        // it would be exactly the leak the pin was meant to close. Recorded as the role routes
        // being unset, with `ChainSource::Pinned` saying why.
        let pinned = source == ChainSource::Pinned;
        let only = routes.first().cloned();
        let (aux, delegate, approver, title, judge) = if pinned {
            let only = only.clone();
            (only.clone(), only.clone(), only.clone(), only.clone(), only)
        } else {
            let aux = self.provider.aux.as_deref().and_then(find);
            // `#799`: own key, else `aux`, else the run's route — the three-step order that a
            // config setting nothing already followed, so no existing file changes meaning.
            // `#3007`: `[provider.roles]` slots into the middle of that ladder — a role's own key
            // wins over the table, the table wins over `aux`, and `aux` wins over the run's route.
            let housekeeping = aux.clone();
            let role = |name: &str, own: Option<&String>| {
                own.and_then(|n| find(n))
                    .or_else(|| self.provider.roles.get(name).and_then(|n| find(n)))
                    .or_else(|| housekeeping.clone())
            };
            (
                aux,
                // `delegate` has never fallen back to `aux` — a child agent is work, not
                // housekeeping — so the table adds a step there and the ladder stays the length
                // it was.
                self.provider
                    .delegate
                    .as_ref()
                    .and_then(|n| find(n))
                    .or_else(|| self.provider.roles.get("delegate").and_then(|n| find(n))),
                role("approver", self.provider.approver.as_ref()),
                role("title", self.provider.title.as_ref()),
                role("judgement", self.provider.judge.as_ref()),
            )
        };
        for (name, route) in [
            ("aux", &aux),
            ("delegate", &delegate),
            ("approver", &approver),
            ("title", &title),
            ("judge", &judge),
        ] {
            if let Some(route) = route {
                route.require_endpoint(source).map_err(|e| match e {
                    Error::Config(m) => Error::Config(format!("`[provider] {name}`: {m}")),
                    e => e,
                })?;
            }
        }
        Ok(Chain {
            routes,
            source,
            aux,
            delegate,
            approver,
            title,
            judge,
        })
    }

    pub fn sessions_dir(&self, env: EnvFn) -> Result<PathBuf> {
        if let Some(d) = &self.sessions.dir {
            return Ok(expand_dir(d, env));
        }
        Ok(self.state_dir(env)?.join("sessions"))
    }

    /// `[bots.<name>]`: a bot name is half of a session's `origin` (`bot:<name>`) and a segment of
    /// a dashboard URL, so it is checked once at load rather than at the first request that
    /// spells it — a name with a `:` in it would make its own sessions unparseable.
    ///
    /// Lowercase letters, digits, `-` and `_`, one to thirty-two of them: the same rule a profile
    /// name follows, because it is the same kind of thing (a word a person types, and a path).
    pub fn validate_bots(&self) -> Result<()> {
        for (name, bot) in &self.bots {
            let ok = !name.is_empty()
                && name.len() <= 32
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
            if !ok {
                return Err(Error::Config(format!(
                    "bots.{name}: a bot name is lowercase letters, digits, `-` and `_`, at most \
                     32 of them — it becomes part of a session's `origin` and a URL"
                )));
            }
            // `#509`: bot tokens live in `.env` only, never in `config.toml`. Refusing a literal
            // `token` key (and never echoing its value) stops a secret from landing in config.
            if bot.token.is_some() {
                return Err(Error::Config(format!(
                    "bots.{name}.token: a bot token belongs in `.env`, never in `config.toml`; \
                     put the token in `.env` and set `token_env = \"<VAR_NAME>\"` here"
                )));
            }
            if let Some(var) = bot.token_env.as_deref() {
                let mut chars = var.chars();
                let valid_var = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !valid_var {
                    // Never echo `var`: someone may have pasted a real bot token here.
                    return Err(Error::Config(format!(
                        "bots.{name}.token_env: must be an environment variable name (letters, \
                         digits and `_`), never the token itself — put the token in `.env` and \
                         name the variable here"
                    )));
                }
            }
            // `#2311`: the lane polls whatever root this names, so a typo must not become a poller
            // that retries a host that can never answer. Empty is the cloud default, not an error.
            if let Some(base) = bot
                .api_base
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let ok = (base.starts_with("http://") || base.starts_with("https://"))
                    && reqwest::Url::parse(base)
                        .ok()
                        .and_then(|url| url.host_str().map(str::to_string))
                        .is_some_and(|host| !host.is_empty());
                if !ok {
                    return Err(Error::Config(format!(
                        "bots.{name}.api_base: must be the Bot API root as an `http://` or \
                         `https://` URL (e.g. `http://127.0.0.1:8090` for a local server); leave \
                         it out to poll `https://api.telegram.org`"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Resolve a bot's adapter token from the variable named by `token_env` (`#509`).
    ///
    /// Checks `env` first and the loaded `.env` second — the same order `auth::Credentials` and
    /// `mcp::Spec::token` use — and treats empty values as absent. Never reads a literal secret
    /// from `config.toml`.
    pub fn bot_token(&self, env: EnvFn<'_>, bot: &BotConfig) -> Option<String> {
        let var = bot.token_env.as_deref()?.trim();
        if var.is_empty() {
            return None;
        }
        env(var).filter(|v| !v.is_empty()).or_else(|| {
            self.dotenv
                .values
                .get(var)
                .filter(|v| !v.is_empty())
                .cloned()
        })
    }

    /// A path from a bot's declaration (`instructions`, `memory`): `~` expanded, and a relative
    /// path taken from this profile's own directory, the same rule `[user] file` follows.
    pub fn bot_file(&self, env: EnvFn, path: &str) -> Option<PathBuf> {
        let path = expand_tilde(Path::new(path), env);
        if path.is_absolute() {
            Some(path)
        } else {
            self.context_dir(env).map(|dir| dir.join(path))
        }
    }

    /// Where a bot's `MEMORY.md` lives: its declaration, else `<profile>/memory/bots/<name>/` with
    /// the human's own file name. Always a file of its own — the one thing a bot must not share
    /// with the person it answers.
    pub fn bot_memory(&self, env: EnvFn, name: &str, bot: &BotConfig) -> Option<PathBuf> {
        match bot.memory.as_deref().filter(|m| !m.trim().is_empty()) {
            Some(m) => self.bot_file(env, m),
            None => {
                // The file *name*, never the configured path: `[user] memory_file` may be absolute
                // and `Path::join` discards the prefix for one, which handed every bot the
                // operator's own `MEMORY.md` — the one thing this function exists to prevent
                // (#542).
                let file = std::path::Path::new(&self.user.memory_file)
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("MEMORY.md"));
                self.memory_dir(env)
                    .map(|dir| dir.join("bots").join(name).join(file))
            }
        }
    }

    /// Where attachments are kept: the override, else `<workspace>/attachments` (`#1349`).
    ///
    /// `None` only when neither can be worked out — no `HOME`, no `ECLIPSE_HOME` and no override —
    /// which the caller reports rather than guessing a directory the agent would write to.
    ///
    /// When `[tools] workspace_root` is unset the workspace is the process's working directory, and
    /// the store cannot follow it there: the dashboard runs from a service directory and the
    /// terminal from wherever the person stood, so one config would name two folders in one project
    /// — the failure `#1338` was filed about. The default is the layout's own
    /// `<home>/workspace/attachments` instead, which is the directory `ensure_layout` already makes
    /// and the one the workspace pane opens.
    pub fn attachments_dir(&self, env: EnvFn) -> Option<PathBuf> {
        let base = self.store_root(env)?;
        let Some(dir) = &self.attachments.dir else {
            return Some(base.join("attachments"));
        };
        // `#1360`: a relative `dir` is inside the workspace, not under the Eclipse home. `#1338`
        // pinned it to the home so two fronts could not disagree by cwd — right rule, wrong anchor,
        // because the store exists so the file pane and the terminal can reach it, and neither of
        // those looks at `~/.eclipse`. `dir = "attachments"` and no `dir` are the same folder.
        let p = expand_tilde(dir, env);
        Some(if p.is_absolute() { p } else { base.join(p) })
    }

    /// The tree the store lives in: `[tools] workspace_root`, else `<home>/workspace` — the same
    /// fallback `attachments_dir` has used since `#1349`, never the process's cwd, because a store
    /// that moves with the directory you started from is the `#1338` bug in a different coat.
    ///
    /// `#1419`: that is why the key is read with `expand_dir` and not `expand_tilde` — a relative
    /// `workspace_root = "work"` came back as a bare `work`, and this doc comment was describing a
    /// rule the code did not keep.
    fn store_root(&self, env: EnvFn) -> Option<PathBuf> {
        match &self.tools.workspace_root {
            Some(root) => Some(expand_dir(root, env)),
            None => home_root(env).map(|root| root.join("workspace")),
        }
    }

    /// Every directory a *reader* may open (`#1348`), workspace first.
    ///
    /// The workspace the tools write into, then the two places a turn is handed files it did not
    /// write: the attachments store, whose paths the turn's own text spells out, and the Telegram
    /// lane's inbox, where a document's path is the only handle a bot-chat turn has. Readers used to
    /// refuse both as "outside the workspace" — including the picture whose path the message had
    /// just given the model.
    ///
    /// `#1584` adds the memory directory, for the same reason. `MEMORY.md` is injected into every
    /// prompt under its absolute path and the agent is told it owns the file, but `read_file`
    /// refused that path — so the one file the harness hands the model was the one file it could
    /// not open, and a `patch` had no way to check what it had changed. The *write* root is
    /// unchanged: the `memory` verbs stay the only writer, because they hold the lock and the
    /// character budget, and `shell` or `write_file` would bypass both.
    ///
    /// The write root is [`Self::workspace_root`] alone: the first entry of this list is what
    /// `write_file`, `patch` and `speak` are built over, so a photo somebody attached is not the
    /// agent's to replace. That is the other half of the reason the store lives outside the
    /// workspace in the first place.
    pub fn read_roots(&self, env: EnvFn) -> Vec<PathBuf> {
        let mut roots = vec![self.workspace_root(env)];
        if let Some(dir) = self.attachments_dir(env) {
            roots.push(dir);
        }
        if let Some(dir) = self.memory_dir(env) {
            roots.push(dir);
        }
        // `#2685`: an over-cap tool answer is spilled here and the cut text names the file, so the
        // directory has to be one a reader may open — a path the model is told to read and
        // `read_file` refuses is worse than no path at all.
        if let Ok(dir) = self.state_dir(env) {
            roots.push(dir.join("tool-output"));
        }
        roots.push(crate::attachments::lane_inbox_root());
        roots
    }

    /// The four answers a person needs when a profile surprises them: which profile, from which
    /// file, under which home, writing sessions where.
    ///
    /// Every one of them comes from the function that already answers it — `home_root`,
    /// `config_path`, `sessions_dir` — so `/profile`, `/settings` and `eclipse doctor` cannot
    /// disagree the first time `[sessions] dir` or `ECLIPSE_HOME` moves. `loaded` is the file the
    /// caller actually read: `--config` may point outside the root, and naming the default path
    /// while running from another one is exactly the mistake this reports.
    pub fn where_am_i(&self, env: EnvFn, loaded: Option<&Path>) -> Where {
        let overlay = self
            .profile
            .as_deref()
            .filter(|name| *name != "default")
            .and_then(|name| profile_dir(env, name))
            .map(|dir| dir.join("config.toml"))
            .filter(|path| path.exists());
        Where {
            profile: self.profile.clone(),
            // `#2094`: the default path is only the base file the process read when there is one.
            // Filling it in unconditionally named `~/.eclipse/config.toml` to callers — and to
            // `Where::write_target`'s `#1705` rule — on a fresh profile session where no such file
            // exists, contradicting this field's own doc and reporting a file nothing read.
            config: loaded
                .map(Path::to_path_buf)
                .or_else(|| config_path(env).filter(|path| path.exists())),
            overlay,
            home: home_root(env),
            sessions: self.sessions_dir(env).ok(),
        }
    }

    /// The directory this profile's own files live in: `<config>/profiles/<name>` for a named
    /// profile, the config directory itself for the default one.
    pub fn context_dir(&self, env: EnvFn) -> Option<PathBuf> {
        match self.profile.as_deref() {
            // The backstop for a `Config` built without going through the loader: `default` means
            // the base config here too, which is what [`state_dir_for`] already says (#544).
            Some(name) if name != "default" => profile_dir(env, name),
            _ => self.config_file_dir(env),
        }
    }

    /// The directory the config in force lives in: the file this was loaded from first, because
    /// `--config /etc/e/config.toml` and `$ECLIPSE_CONFIG=/etc/e/config.toml` are the same
    /// install and used to mean different ones (`#867`), then the environment's answer for a
    /// `Config` built without the loader.
    fn config_file_dir(&self, env: EnvFn) -> Option<PathBuf> {
        self.source_path
            .as_ref()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .or_else(|| config_path(env).and_then(|p| p.parent().map(Path::to_path_buf)))
            .or_else(|| config_dir(env))
    }

    /// Where this profile's scripts live: `scripts/` under [`Self::context_dir`], so the
    /// profile's own directory when a profile is in effect and the shared one otherwise.
    /// Nothing falls back from one to the other — a profile with no scripts has none, which is
    /// the same rule the profile's `MEMORY.md` follows.
    ///
    /// Always absolute: the path is handed to scripts in `ECLIPSE_SCRIPTS_DIR` and compared
    /// against the paths a model writes, and `--config some/relative/config.toml` would
    /// otherwise make it mean something different from one working directory to the next.
    pub fn scripts_dir(&self, env: EnvFn) -> Option<PathBuf> {
        let dir = self.context_dir(env)?.join("scripts");
        if dir.is_absolute() {
            return Some(dir);
        }
        std::env::current_dir().ok().map(|cwd| cwd.join(dir))
    }

    /// Where the agent's memory lives: `memory/` under this profile's directory. `AGENT.md`,
    /// `USER.md` and `MEMORY.md` all sit here, because "what the agent has been told" is one
    /// thing and answering "where is it?" with three directories is how you end up with a
    /// `SOUL.md` nobody remembers writing.
    ///
    /// `[user] file` and `[user] memory_file` may still be absolute, and an absolute path wins —
    /// `Path::join` refuses to descend into one.
    pub fn memory_dir(&self, env: EnvFn) -> Option<PathBuf> {
        self.context_dir(env).map(|d| d.join("memory"))
    }

    /// Where the global `AGENT.md` lives.
    ///
    /// `#2790`: the config directory of the config **in force** — the file this was loaded from
    /// first, then the environment's answer — which is [`Self::config_file_dir`] and not "the
    /// config directory, whatever `--config` says" as this used to claim. `--config /other/x.toml`
    /// moves it, which is the whole point of `#867`: the two spellings of one install name one
    /// directory.
    pub fn global_context_dir(&self, env: EnvFn) -> Option<PathBuf> {
        self.config_file_dir(env)
    }

    pub fn home(&self, env: EnvFn) -> Option<PathBuf> {
        home_dir(env)
    }

    /// The directory every file tool is confined to (`#1348`).
    ///
    /// Unset means "the directory this process was started in", which is the one place a cwd is
    /// the honest answer: it is what a shell in a project expects. A *named* workspace is read the
    /// way every other directory in this file is (`#1419`) — `~` expanded and a relative path taken
    /// under the Eclipse home — so `workspace_root = "work"` names one folder on every front
    /// instead of one folder per directory a front happened to start from.
    pub fn workspace_root(&self, env: EnvFn) -> PathBuf {
        match &self.tools.workspace_root {
            Some(p) => expand_dir(p, env),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }
}

/// Where this process is running from — the four answers [`Config::where_am_i`] fills in.
///
/// One struct rather than four calls at each site, because four answers worked out in four places
/// is how `/profile` and `eclipse doctor` come to name different session directories the first
/// time `[sessions] dir` moves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Where {
    /// `None` for the default profile: `default` is not a directory, it is the absence of one.
    pub profile: Option<String>,
    /// The base file this process read — `--config`, else the default path. `None` when it was
    /// started without one. A profile is an overlay *on top of* this, not a replacement.
    pub config: Option<PathBuf>,
    /// The profile's own `config.toml`, when it has one. Read after the base, so it wins.
    pub overlay: Option<PathBuf>,
    /// The root everything lives under: `~/.eclipse`, or `$ECLIPSE_HOME`.
    pub home: Option<PathBuf>,
    /// `[sessions] dir`, else `<state>/sessions`.
    pub sessions: Option<PathBuf>,
}

impl Where {
    /// The name to print: `default` when none was chosen.
    pub fn name(&self) -> &str {
        self.profile.as_deref().unwrap_or("default")
    }

    /// Whether this is the default profile — the one whose files sit in the root itself rather
    /// than under `profiles/<name>`.
    pub fn is_default(&self) -> bool {
        matches!(self.profile.as_deref(), None | Some("default"))
    }

    /// The file `/set` writes: the same answer `config set` gives (`#1063`), from the same helper.
    ///
    /// `Where` records the base file this process read, not whether `--config` named it — and that
    /// is the one thing [`write_target`] needs. It is recovered from the path: an explicit config
    /// is that file and nothing else (`#1044`), so a base that is not the default path was named
    /// by hand, and only a profile session on the default base writes the overlay.
    pub fn write_target(&self, env: EnvFn) -> Option<PathBuf> {
        // `#1705`: `self.config` is the base file this process *read*, so a `--profile` session
        // started before anyone created `~/.eclipse/config.toml` has `None` here. The overlay path
        // (`profiles/<name>/config.toml`) needs only `home`, and `explicit_base` already answers
        // `false` without a base — so the `?` made `/set` report "no target" for a write it could
        // have made, until someone created the base by hand.
        let base = self.config.as_deref();
        write_target(
            self.home.as_deref(),
            if self.explicit_base(env) { base } else { None },
            base,
            self.profile.as_deref(),
        )
    }

    /// Whether the base file was named by hand (`--config`), which makes it the whole configuration
    /// for a write (`#1044`). One answer, so [`write_target`](Self::write_target) and the `/set` reply
    /// that has to mention a winning overlay cannot disagree about it.
    pub fn explicit_base(&self, env: EnvFn) -> bool {
        match self.config.as_deref() {
            Some(base) => config_path(env).as_deref() != Some(base),
            None => false,
        }
    }
}

/// Read and parse one TOML file, with an error that names it.
fn read_toml(path: &Path) -> Result<toml::Value> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    parse_toml_text(&text, path)
}

/// The same parse as [`read_toml`], for text a writer has not saved yet: the path is only what an
/// error is blamed on.
fn parse_toml_text(text: &str, path: &Path) -> Result<toml::Value> {
    toml::from_str::<toml::Value>(text).map_err(|message| Error::Parse {
        path: path.to_path_buf(),
        message: message.to_string(),
    })
}

/// Deep-merge `over` into `base`: tables merge key by key, anything else replaces.
fn merge_toml(base: &mut toml::Value, over: toml::Value) {
    match (base, over) {
        (toml::Value::Table(base), toml::Value::Table(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(slot) => merge_toml(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        // `#867`: every other value replaced wholesale, so one `[[mcp]]` or `[[provider.route]]`
        // in a profile dropped every shared entry and said nothing. Arrays of tables that all
        // carry a `name` (the shape both of those have) merge entry by entry; a list of strings
        // or a scalar still replaces, because there is no key to merge on.
        (toml::Value::Array(base), toml::Value::Array(over)) if merged_by_name(base, &over) => {
            for entry in over {
                let name = entry.get("name").and_then(toml::Value::as_str);
                match base
                    .iter_mut()
                    .find(|slot| slot.get("name").and_then(toml::Value::as_str) == name)
                {
                    Some(slot) => merge_toml(slot, entry),
                    None => base.push(entry),
                }
            }
        }
        (slot, over) => *slot = over,
    }
}

/// Whether two arrays are the named-tables shape `merge_toml` can join on `name`: both sides are
/// tables and every overlay entry carries a `name`.
///
/// An **empty overlay array is the shape too** (`#1928`): `all()` over nothing is true, so
/// `mcp = []` in a profile used to join the base by name — a loop that ran zero times and left
/// every base entry active. A stated `[]` is how an overlay says "none of these", so it replaces
/// the base array outright, exactly as a scalar does.
fn merged_by_name(base: &[toml::Value], over: &[toml::Value]) -> bool {
    !over.is_empty()
        && base
            .iter()
            .chain(over)
            .all(|v| v.get("name").and_then(toml::Value::as_str).is_some())
}

/// Replace secret-looking values with `<redacted>`.
fn redact(value: &mut toml::Value) {
    match value {
        toml::Value::Table(table) => {
            for (key, slot) in table.iter_mut() {
                if is_secret_key(key) && matches!(slot, toml::Value::String(s) if !s.is_empty()) {
                    *slot = toml::Value::String("<redacted>".into());
                    continue;
                }
                if is_url_key(key) {
                    if let toml::Value::String(url) = slot {
                        if let Some(clean) = redact_url(url) {
                            *slot = toml::Value::String(clean);
                            continue;
                        }
                    }
                }
                redact(slot);
            }
        }
        toml::Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
}

/// A key that holds a secret. `_env` keys are the *name* of a variable, not its value, so
/// they are printed as they are — hiding `api_key_env = "MY_KEY"` would make the output
/// less useful without making it safer.
///
/// A bare `key` is deliberately **not** here (`#1929`): `[generation.music] key = "E major"` is the
/// musical key of a song, and masking it made `config show` hide a setting a person had chosen. The
/// spelling that *is* a secret in a query string — `https://gw/v1?key=…` — is recognised by
/// [`is_secret_query`], which is only ever asked about a URL parameter. `authorization` is here
/// because `extra_body.headers` is a table of header names, and `Authorization = "Bearer …"` in it
/// was printed verbatim. `proxy-authorization` and a `*-key` spelling (`X-Access-Key`) are here for
/// the same reason (`#2051`): a header name is hyphenated, not underscored.
pub(crate) fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if k.ends_with("_env") {
        return false;
    }
    // A unit suffix says "a count of these", not "one of these": `window_tokens` is how big the
    // context window is, and redacting it hid a number a person needs to set.
    const COUNTS: &[&str] = &[
        "_tokens",
        "_chars",
        "_secs",
        "_ms",
        "_count",
        "_size",
        "_hours",
        "_days",
        "_bytes",
        "_iterations",
        "_call",
    ];
    if COUNTS.iter().any(|suffix| k.ends_with(suffix)) {
        return false;
    }
    // `#1905`: `apikey` and `api-key` are the spellings most gateways use in a query string, and
    // none of them matched `api_key` or a `*_key` suffix — so `https://gw/v1?apikey=SECRET` printed
    // unchanged and read as a URL with nothing to hide. A bare `key` is the same story in a query
    // and a different story in a table (`#1929`), which is [`is_secret_query`]'s business.
    //
    // `#2051`: a header name is hyphenated, so `Proxy-Authorization` and `X-Access-Key` in
    // `extra_body.headers` matched none of the underscore spellings and printed their values.
    matches!(
        k.as_str(),
        "apikey" | "api-key" | "x-api-key" | "x-apikey" | "authorization" | "proxy-authorization"
    ) || k == "api_key"
        || k.ends_with("_key")
        || k.ends_with("-key")
        || k.contains("token")
        || k.contains("secret")
        || k.contains("password")
}

/// Whether this URL parameter carries a secret — [`is_secret_key`] plus the bare `key` that only a
/// query string means as one (`#1905`, `#1929`).
fn is_secret_query(name: &str) -> bool {
    name.eq_ignore_ascii_case("key") || is_secret_key(name)
}

/// The `name=value` pairs of a query string or a fragment, with the secret-named ones masked.
///
/// The second answer is whether anything changed, so [`redact_url`] can still answer `None` for a
/// URL that carries no credential at all rather than rewriting it. A fragment is parsed as
/// parameters for the same reason a query is (`#2051`): an OAuth implicit-flow token arrives as
/// `#access_token=…`, and it was the one credential spelled like a URL parameter that still
/// printed verbatim.
fn scrub_pairs(params: &str) -> (String, bool) {
    let mut changed = false;
    let pairs: Vec<String> = params
        .split('&')
        .map(|pair| {
            let name = pair.split_once('=').map(|(n, _)| n).unwrap_or(pair);
            if !name.is_empty() && is_secret_query(name) {
                changed = true;
                format!("{name}=<redacted>")
            } else {
                pair.to_string()
            }
        })
        .collect();
    (pairs.join("&"), changed)
}

/// A key whose value is a URL the user wrote. Those are printed as they are — a base URL is how you
/// check what you configured — but a URL can carry a secret of its own, so its userinfo and its
/// secret-named query parameters are scrubbed first.
///
/// A bare `url` counts (`#539`): an `[[mcp]]` entry keeps its endpoint there, so the key was skipped
/// and `https://user:pw@host/mcp?token=…` went into a printout documented as safe to paste into an
/// issue. Nothing is rewritten unless there is a credential in it — `redact_url` answers `None` for a
/// plain URL — so the entry reads the same as before when there is nothing to hide.
fn is_url_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.ends_with("_url")
        || k == "url"
        || k == "remote"
        || k == "releases"
        // `#2464`: `[bots.<name>] api_base` is an API root, and a root can hold a credential.
        || k == "api_base"
}

/// A URL with its secrets taken out, or `None` when there was nothing to take out.
///
/// Two shapes, both legitimate and both printed verbatim before this existed: a basic-auth gateway
/// (`https://user:pw@gw.internal/v1`) and a token in the query
/// (`https://mirror/releases?access_token=…`). The URL keeps its shape — scheme, host, path and the
/// *names* of its parameters — because that is what makes the printout useful.
/// `#1418`, `#1702`, `#1898`: shared by `config check --json`, `doctor`, the audio lane's refusal
/// sentences and the CLI's online probe, so it is public.
pub fn redact_url(text: &str) -> Option<String> {
    let (body, fragment) = match text.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (text, None),
    };
    let (before_query, query) = match body.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (body, None),
    };
    let mut changed = false;

    // `scheme://user:pass@host/path`: everything between `//` and the last `@` of the authority is
    // credentials. An `@` in the path is not one, which is why this stops at the first `/`.
    let head = match before_query.find("://") {
        Some(scheme_end) => {
            let start = scheme_end + 3;
            let rest = &before_query[start..];
            let authority_end = rest.find('/').unwrap_or(rest.len());
            match rest[..authority_end].rfind('@') {
                Some(at) => {
                    changed = true;
                    format!("{}{}<redacted>{}", &before_query[..start], "", &rest[at..])
                }
                None => before_query.to_string(),
            }
        }
        None => before_query.to_string(),
    };

    let query = query.map(|q| {
        let (scrubbed, hit) = scrub_pairs(q);
        changed |= hit;
        scrubbed
    });

    // `#2051`: the fragment carries parameters too (`#access_token=…`), so it is judged by the
    // same rule as the query rather than copied through.
    let fragment = fragment.map(|f| {
        let (scrubbed, hit) = scrub_pairs(f);
        changed |= hit;
        scrubbed
    });

    if !changed {
        return None;
    }
    let mut out = head;
    if let Some(q) = query {
        out.push('?');
        out.push_str(&q);
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(&f);
    }
    Some(out)
}

/// The keys whose shipped spelling is not their Rust default.
///
/// The file is generated from [`Config::default()`], so everything a struct holds appears without
/// anyone maintaining a list — adding a field is enough. The exceptions are the `Option<String>`
/// keys, which serialise to nothing when unset and would then be the only settings a person could
/// not see. Each ships with the spelling the binary reads as "not in use":
///
/// - `""` for a path, a route, a profile name or an address nobody has chosen yet;
/// - `${VAR:-}` for the two that name a secret, so the value lives in `.env` and a missing
///   variable is "no secret" rather than a config that refuses to load. `${VAR}` without `:-`
///   is a load error naming the key, which is right for a value a config cannot work without and
///   wrong for one it can work without.
///
/// `reasoning_effort` is here for a different reason: its Rust default is `None` on purpose (an
/// undeclared backend must not be handed a field it may reject), while the level a fresh install
/// resolves is the shipped `medium`, and the file is where a person reads that.
const SHIPPED_SPELLING: &[(&str, &str, &str)] = &[
    ("provider", "api_key", "${OPENAI_API_KEY:-}"),
    ("provider", "api_key_env", ""),
    ("provider", "profile", ""),
    (
        "provider",
        "reasoning_effort",
        crate::reasoning::SHIPPED_DEFAULT,
    ),
    ("provider", "aux", ""),
    ("provider", "delegate", ""),
    ("agent", "output_schema", ""),
    ("web", "auth_token", "${ECLIPSE_WEB_AUTH_TOKEN:-}"),
    ("web", "default_profile", ""),
    // `#1725`: a container that wants a token gets it from `.env`, like every other secret, so the
    // shipped line names the variable and holds no value.
    ("browser", "token", "${ECLIPSE_BROWSER_TOKEN:-}"),
    ("update", "remote", ""),
    ("update", "releases", ""),
    // Not a placeholder: the struct default is `allow`, and the shipped file has asked since the
    // first install. A fresh install that writes files without a prompt would be a regression in
    // everything but the type system, so the stricter value is the one the file carries.
    ("tools", "write_file", "ask"),
    ("tools", "patch", "ask"),
];

/// One entry of [`SHIPPED_SPELLING`] as TOML: quoted, escaped, and identical to what
/// `toml::Value::String` writes, so a spelling that contains `"` or `\` cannot break the file.
fn shipped_text(spelling: &str) -> String {
    toml::Value::String(spelling.to_string()).to_string()
}

/// One TOML value as the right-hand side of a line inside a nested section: a string quoted, an
/// array or a table inline (`aspect_buckets = { landscape = "…" }`), everything else as TOML
/// writes it. A nested table is written inline rather than as a third-level header, because one
/// level of nesting is the shape the settings catalogue can still explain.
/// A TOML basic string on ONE line, escapes included.
///
/// `toml::Value`'s own `Display` writes a string that holds a newline as a `"""` block, and a block
/// is not line-parseable: the lyrics this build ships contain `[Chorus]`, which every reader that
/// walks a config file by lines — the migration's key map, the shape fixture — reads as a table
/// header. Escaping keeps one setting on one line, which is what those readers assume.
pub(super) fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7f' => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn inline_value(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => toml_string(s),
        toml::Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(inline_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        toml::Value::Table(table) => format!(
            "{{ {} }}",
            table
                .iter()
                // `#2463`: a table key is quoted unless it is a legal TOML bare key. Written raw
                // a dotted key became a nested table on re-parse (failing the read-back), and a
                // key with a space, punctuation or nothing at all was invalid TOML outright.
                .map(|(k, v)| format!("{} = {}", toml_string(k), inline_value(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => other.to_string(),
    }
}

/// The order sections appear in the file: the ones a new install edits first, first.
const SECTION_ORDER: &[&str] = &[
    "provider",
    "agent",
    "tools",
    "lsp",
    "checkpoints",
    "search",
    "browser",
    "flares",
    "sessions",
    "attachments",
    "context",
    "plugins",
    "cli",
    "web",
    "gateway",
    "update",
    "hooks",
    "user",
    "memory",
    "skills",
    "vision",
    "audio",
    "generation",
];

/// The shipped `config.toml`: every setting this build reads, and no prose.
///
/// The file is for reading and editing — one key per line, in the section named after the thing it
/// configures, with nothing between the lines to scroll past. The explanation for a key is not
/// here: it is in the manual `eclipse config docs` renders from [`settings::about`], the same
/// string the settings window and `config explain` show. One description per key in the whole
/// product, so it cannot drift from the code.
///
/// Two kinds of line, and the difference is the convention:
///
/// - `key = value` — the setting is in use at that value. `""` and `[]` are how a key whose "off"
///   state is empty is written, and `""` reads back as "not set" ([`empty_is_none`]). A secret is
///   `"${VAR:-}"` so its value lives in `.env` and a missing variable means no secret.
/// - `# key =` — the setting is not in use, and *no* value could express that: a temperature, a
///   cap, a colour, an explicit boolean. TOML has no empty number, so absence is the spelling, and
///   a commented line is how the file still shows the key and where it goes. `config set` turns it
///   into a real line ([`settings::set_in_text`]).
///
/// Generated from the schema, never written by hand: `Config::default()` serialised, plus
/// [`settings::ABSENT_BY_DEFAULT`] for the keys whose only default is absence, plus
/// [`SHIPPED_SPELLING`]. A field added to a struct is in the next `config init` with no second
/// edit, and `the_starter_config_carries_every_setting_the_build_reads` asserts the file's keys and
/// the catalogue agree exactly, so neither can silently miss one.
pub fn starter_config() -> Result<String> {
    let defaults = toml::Value::try_from(Config::default())
        .map_err(|e| Error::Config(format!("the default config does not serialise: {e}")))?;
    let mut out = String::with_capacity(8 * 1024);
    out.push_str("# Every setting this build reads, and nothing else.\n");
    out.push_str("# What one does, and what it accepts: `eclipse config docs`.\n");
    out.push_str("# A commented key is not in use; an empty value means the same.\n");
    out.push_str(&format!("config_version = {CONFIG_VERSION}\n"));
    for section in SECTION_ORDER {
        out.push_str(&format!("\n[{section}]\n"));
        let table = defaults.get(*section).and_then(toml::Value::as_table);
        let mut lines: Vec<(String, String)> = Vec::new();
        let mut nested: Vec<&str> = Vec::new();
        if let Some(table) = table {
            for (key, value) in table {
                match value {
                    toml::Value::Table(_) => nested.push(key.as_str()),
                    other => {
                        let shipped = SHIPPED_SPELLING
                            .iter()
                            .find(|(s, k, _)| s == section && k == key)
                            .map(|(_, _, spelling)| shipped_text(spelling));
                        let text = match other {
                            toml::Value::String(v) => toml_string(v),
                            other => other.to_string(),
                        };
                        lines.push((key.clone(), shipped.unwrap_or(text)));
                    }
                }
            }
        }
        // Keys whose default is absence: visible, and set to nothing. A key the struct *does*
        // write is never doubled — the schema and the hand-written list cannot disagree here.
        for (abs_section, key, _) in settings::ABSENT_BY_DEFAULT {
            if abs_section == section && !lines.iter().any(|(k, _)| k == key) {
                let shipped = SHIPPED_SPELLING
                    .iter()
                    .find(|(s, k, _)| s == section && k == key)
                    .map(|(_, _, spelling)| shipped_text(spelling));
                lines.push(((*key).to_string(), shipped.unwrap_or_default()));
            }
        }
        lines.sort();
        for (key, text) in lines {
            if text.is_empty() {
                out.push_str(&format!("# {key} =\n"));
            } else {
                out.push_str(&format!("{key} = {text}\n"));
            }
        }
        // A nested table (`[generation.image]`, a hook's own options) is a structure, not a
        // setting, and is written as its own section so the block is copy-pasteable. The header
        // carries the parent (`[generation.image]`, not `[image]`): a bare `[key]` would be a
        // top-level section, which is what a nested table is not.
        nested.sort();
        for key in nested {
            let Some(sub) = table
                .and_then(|t| t.get(key))
                .and_then(toml::Value::as_table)
            else {
                continue;
            };
            out.push_str(&format!("\n[{section}.{key}]\n"));
            let mut inner: Vec<(&String, &toml::Value)> = sub.iter().collect();
            inner.sort_by_key(|(k, _)| k.as_str());
            for (sub_key, value) in inner {
                out.push_str(&format!("{sub_key} = {}\n", inline_value(value)));
            }
        }
        // The hook that is on by default has no settings table in the default config (its options
        // are optional), and `order` has to name a hook this build has. Its block is written
        // empty, with each key it accepts named and commented: the one place a table's shape comes
        // from the hook's own declaration rather than from a hand-written section.
        if *section == "hooks" {
            let default_hooks = Config::default().hooks;
            for name in &default_hooks.order {
                if default_hooks.settings.contains_key(name) {
                    continue;
                }
                let Some(info) = crate::hooks::SHIPPED.iter().find(|h| h.name == name) else {
                    continue;
                };
                out.push_str(&format!("\n[hooks.{name}]\n"));
                let mut keys = info.settings.to_vec();
                keys.sort_unstable();
                for key in keys {
                    out.push_str(&format!("# {key} =\n"));
                }
            }
        }
    }
    Ok(out)
}

/// Every variable the shipped `.env` lists, in the order it lists them, with empty values.
///
/// Empty is the whole point: with [`Dotenv`] treating an empty assignment as absent — the same as
/// the line not being there — a file that names every variable and sets none of them behaves
/// exactly like a file with one line in it, and it is a directory of what can be set.
///
/// Only variables that are actually read from `.env` are here. `ECLIPSE_HOME`, `ECLIPSE_CONFIG` and
/// `ECLIPSE_PROFILE` are read to *find* the file, so a `.env` cannot set them ([`ENV_SHELL_ONLY`]),
/// and the rest are plumbing this tool puts in a child's environment ([`ENV_INTERNAL`]).
pub const ENV_TEMPLATE: &[&str] = &[
    "ECLIPSE_BASE_URL",
    "ECLIPSE_MODEL",
    "ECLIPSE_API_KEY",
    "ECLIPSE_REASONING_EFFORT",
    "ECLIPSE_ROUTE",
    "OPENAI_API_KEY",
    "ECLIPSE_WEB_AUTH_TOKEN",
    "ECLIPSE_BROWSER_TOKEN",
    "ECLIPSE_WEB_USER",
    "ECLIPSE_WEB_PASSWORD_HASH",
];

/// One line per variable, for the manual: what it is for.
///
/// The `.env` is shipped as a list of names and nothing else — a name with no explanation is a
/// puzzle, and the explanation does not belong in a secrets file. This table is the other half,
/// and [`every_classified_variable_has_a_description`] keeps it level with the three lists above.
pub const ENV_ABOUT: &[(&str, &str)] = &[
    ("ECLIPSE_BASE_URL", "The provider's base URL, up to and including the version: it beats `[provider] base_url` for this process only"),
    ("ECLIPSE_MODEL", "The model name to ask for, beating `[provider] model`; the same as `--model`"),
    ("ECLIPSE_API_KEY", "The provider's key, resolved by `api_key = \"${ECLIPSE_API_KEY}\"`; never put the key itself in `config.toml`"),
    ("ECLIPSE_REASONING_EFFORT", "The reasoning level for this process: none, minimal, low, medium, high, xhigh, max"),
    ("ECLIPSE_ROUTE", "Pin one named route and never fall back from it, the same as `--route`"),
    ("OPENAI_API_KEY", "The variable the shipped `provider.api_key` line refers to; any name works, this one is the convention"),
    ("ECLIPSE_WEB_AUTH_TOKEN", "The dashboard's bearer token, generated by `config init`; the dashboard refuses to start without it"),
    ("ECLIPSE_BROWSER_TOKEN", "The token a browser container wants, resolved by `[browser] token`; empty means the endpoint is asked without an `Authorization` header"),
    ("ECLIPSE_MAINTENANCE_VERB", "Set by a detached `/restart` or `/upgrade` unit: which verb it is running, so the gateway that comes up can say it is back (`#1612`, `#1613`)"),
    ("ECLIPSE_MAINTENANCE_FRONT", "Set by a detached maintenance unit: the interface that asked (tui, repl, web, telegram), so the line goes back to the right place"),
    ("ECLIPSE_MAINTENANCE_CHAT", "Set by a detached maintenance unit: the chat to answer, when a chat asked"),
    ("ECLIPSE_MAINTENANCE_BOT", "Set by a detached maintenance unit: the bot that owns that chat, because a token belongs to a bot"),
    ("ECLIPSE_MAINTENANCE_STATE", "Set by a detached maintenance unit: the state directory to leave `maintenance.last` in, which the unit does not inherit"),
    ("ECLIPSE_MAINTENANCE_FROM", "Set by a detached maintenance unit: the version that was serving before the restart, so the back line can say `(was X)` (`#2409`)"),
    ("ECLIPSE_MAINTENANCE_TURNS", "Set by a detached maintenance unit: how many turns were live when it was queued, so the back line can say what it dropped or waited for (`#2409`)"),
    ("ECLIPSE_WEB_USER", "The dashboard's sign-in name, when it asks for a name and a password instead of the token"),
    ("ECLIPSE_WEB_PASSWORD_HASH", "That password, as `eclipse web passwd` writes it: `pbkdf2-sha256$<iterations>$<salt>$<digest>`"),
    ("ECLIPSE_HOME", "The one directory everything lives in (`~/.eclipse` otherwise). Read from the shell, never from this file"),
    ("ECLIPSE_CONFIG", "The config file to read (`<home>/config.toml` otherwise). Read from the shell, never from this file"),
    ("ECLIPSE_PROFILE", "The profile to load, the same as `--profile`. Read from the shell, never from this file"),
    ("ECLIPSE_BIN", "The `eclipse` binary a spawned job should use; this tool sets it, and only a test overrides it"),
    ("ECLIPSE_ARGS", "The JSON arguments of the tool call a plugin or MCP server is being asked about; set by this tool"),
    ("ECLIPSE_ARGS_BYTES", "How big that JSON was, when it was too big to duplicate into `ECLIPSE_ARGS` (over 64 KiB); set by this tool"),
    ("ECLIPSE_TOOL", "The tool name a bridged call is for; set by this tool"),
    ("ECLIPSE_TOOL_SOCKET", "Where a script or plugin calls back into the running agent; set by this tool"),
    ("ECLIPSE_WORKSPACE", "The workspace root, given to a child process; set by this tool from `[tools] workspace_root`"),
    ("ECLIPSE_PLUGIN_DIR", "The plugin directory, given to a child process; set by this tool"),
    ("ECLIPSE_SCRIPTS_DIR", "The scripts directory, given to a child process; set by this tool"),
    ("ECLIPSE_SEARCH_URL", "The SearXNG the ignored live `web_search` test asks; the tool itself reads `[search] url` from the config"),
    ("ECLIPSE_LIVE_BROWSER", "The camoufox container the ignored live `browser_*` test drives; the tools themselves read `[browser] url` from the config"),
    ("ECLIPSE_FFMPEG", "The converter a Telegram voice bubble is made with; the test suite puts a script here, nothing else sets it"),
];

/// What one variable is for, or `""` — the same lookup shape as [`settings::about`].
pub fn env_about(name: &str) -> &'static str {
    ENV_ABOUT
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, about)| *about)
        .unwrap_or("")
}

/// Variables read before a `.env` is opened, or from the process environment only. Setting one of
/// these *inside* `.env` would be inert, which is worse than absent: it looks like a setting.
pub const ENV_SHELL_ONLY: &[&str] = &["ECLIPSE_HOME", "ECLIPSE_CONFIG", "ECLIPSE_PROFILE"];

/// Variables this tool sets in a child's environment (a plugin, an MCP server, a spawned tool
/// call). Nobody sets these by hand, and a value in `.env` would be overwritten anyway.
pub const ENV_INTERNAL: &[&str] = &[
    "ECLIPSE_BIN",
    "ECLIPSE_ARGS",
    "ECLIPSE_ARGS_BYTES",
    "ECLIPSE_TOOL",
    "ECLIPSE_TOOL_SOCKET",
    "ECLIPSE_WORKSPACE",
    "ECLIPSE_PLUGIN_DIR",
    "ECLIPSE_SCRIPTS_DIR",
    "ECLIPSE_SEARCH_URL",
    "ECLIPSE_LIVE_BROWSER",
    // `#1901`: the converter a voice bubble is made with, so the suite can put a script there and
    // assert that a WAV really is converted before `sendVoice`. Never set by a person.
    "ECLIPSE_FFMPEG",
    // `#1612`, `#1613`: what a detached maintenance unit carries to the binary it runs, so the
    // gateway that comes up knows who asked. Set by `maintenance::queue`, read by
    // `maintenance::note_before_restart`, never by a person.
    "ECLIPSE_MAINTENANCE_VERB",
    "ECLIPSE_MAINTENANCE_FRONT",
    "ECLIPSE_MAINTENANCE_CHAT",
    "ECLIPSE_MAINTENANCE_BOT",
    "ECLIPSE_MAINTENANCE_STATE",
    "ECLIPSE_MAINTENANCE_FROM",
    "ECLIPSE_MAINTENANCE_TURNS",
];

/// The shipped `.env`: every variable, nothing set, and the dashboard token already generated.
///
/// The token is the one value a first install cannot invent for you — the dashboard refuses to
/// start without it — so `config init` fills exactly that one line and leaves the rest empty.
pub fn starter_env(token: &str) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("# Secrets and per-host overrides. The shell beats this file. Mode 0600.\n");
    out.push_str("# Every variable this build reads; an empty value is not set. `eclipse config docs` explains each.\n");
    for name in ENV_TEMPLATE {
        if *name == "ECLIPSE_WEB_AUTH_TOKEN" {
            out.push_str(&format!("{name}={token}\n"));
        } else {
            out.push_str(&format!("{name}=\n"));
        }
    }
    out
}

/// The file a named profile starts from: an overlay, not a whole config. Only the keys a
/// profile usually changes are here, uncommented examples included — a profile that restated
/// every default would pin them, and then a change to the base config would stop reaching it.
pub const STARTER_PROFILE_CONFIG: &str = r#"# A profile overlay: keys here replace the base config's, and a key left out follows it.
# Examples are commented out on purpose — an empty value here *replaces* the base value.

[provider]
# base_url = "http://127.0.0.1:8080/v1"
# model = "qwen3-coder:30b"
# profile = "llamacpp"

[tools]
# shell = "ask"
"#;

/// What `config init` did, so the caller can report it without re-deriving paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitReport {
    pub config: PathBuf,
    pub dotenv: PathBuf,
    /// False when a `.env` was already there: an existing file holds secrets and is never
    /// overwritten, not even by `--force`.
    pub dotenv_written: bool,
}

/// Write the starter config, and the `.env` **where the loader will read it**, with a freshly
/// generated dashboard token (the token is never returned or printed).
///
/// Refuses to overwrite the config unless `force`. The `.env` is *never* overwritten: it
/// holds the user's secrets, and consent to replace a config is not consent to lose those.
/// Both files are created `0600` on Unix.
///
/// The two files are not always neighbours: `[dotenv]` is read from the config *directory*
/// (`$ECLIPSE_HOME`, or `~/.eclipse`) whatever `--config` points at, so a `.env` written beside a
/// `--config /other/config.toml` would never be opened — `config init` would report a token that
/// the next start cannot see. Without a home directory there is no place the loader reads, and the
/// file goes beside the config as before.
pub fn write_starter_config(path: &Path, force: bool, env: EnvFn) -> Result<InitReport> {
    if path.exists() && !force {
        return Err(Error::Config(format!(
            "{} already exists (use --force to overwrite)",
            path.display()
        )));
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| Error::io_write(dir, e))?;
    write_private(path, &starter_config()?)?;

    let secrets_dir = config_dir(env).unwrap_or_else(|| dir.to_path_buf());
    std::fs::create_dir_all(&secrets_dir).map_err(|e| Error::io_write(&secrets_dir, e))?;
    let dotenv = secrets_dir.join(".env");
    let mut dotenv_written = false;
    if !dotenv.exists() {
        let token = crate::token::generate()?;
        write_private(&dotenv, &starter_env(&token))?;
        dotenv_written = true;
    }
    // The template this file was generated from, kept so a later version can tell "the operator
    // chose this" from "we shipped this" (`config migrate`). Best effort: a config that was written
    // is a config that works, and a missing baseline costs nothing but a kept default.
    let _ = migrate::write_baseline(path);
    Ok(InitReport {
        config: path.to_path_buf(),
        dotenv,
        dotenv_written,
    })
}

/// The value `[section] key = ...` holds in this TOML text, unquoted, if the key is set.
/// Commented-out template lines do not count: they are documentation, not config.
pub fn toml_value(text: &str, section: &str, key: &str) -> Option<String> {
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let inside = multiline_lines(&lines);
    let mut in_section = false;
    let mut i = 0;
    while i < lines.len() {
        if inside[i] {
            // Inside a `"""`/`'''` block: its lines are the value, never a `[header]` or a key.
            i += 1;
            continue;
        }
        let trimmed = lines[i].trim();
        if let Some(state) = header_state(trimmed, section) {
            in_section = state;
            i += 1;
            continue;
        }
        if !in_section || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if let Some((k, v)) = key_value(trimmed) {
            if k == key {
                return Some(v);
            }
        }
        // `#2627`: a value that runs past its own line has continuation lines this walk must not
        // read as keys or headers.
        i = value_end(&lines, i).max(i + 1);
    }
    None
}

/// One `[[provider.route]]` block, as the wizard collects it (`#641`).
pub struct NewRoute<'a> {
    pub name: &'a str,
    pub base_url: &'a str,
    pub model: &'a str,
    pub profile: &'a str,
    /// The `.env` variable for this route's key; `None` leaves the route on `ECLIPSE_API_KEY`.
    pub api_key_env: Option<&'a str>,
}

/// Append one route block using the shared `[[provider.route]]` renderer.
///
/// `toml_set_string` edits one line inside one section; an array-of-tables entry is a block, so
/// this delegates to the route block inserter: after the last `[[provider.route]]` block, or at
/// the end of the file when there are none. Everything above it — comments and order included —
/// survives byte for byte.
pub fn append_route(text: &str, route: &NewRoute<'_>) -> String {
    let entry = RouteConfig {
        name: route.name.to_string(),
        max_parallel: None,
        group: None,
        config: ProviderConfig {
            base_url: route.base_url.to_string(),
            model: route.model.to_string(),
            profile: (!route.profile.is_empty()).then(|| route.profile.to_string()),
            api_key_env: route.api_key_env.map(str::to_string),
            ..Default::default()
        },
    };
    insert_route_block(text, &entry)
}

/// Set `[section] key = "value"` in this TOML text and return the whole text back.
///
/// Everything the wizard does not ask about survives untouched — comments, ordering, other
/// sections — because this rewrites one line rather than re-serialising the config. An
/// uncommented line is replaced in place; a commented template line (`# key = ...`) becomes
/// the real one; otherwise the key is added under the section header, and the section itself
/// is appended if it was missing.
pub fn toml_set_string(text: &str, section: &str, key: &str, value: &str) -> String {
    // `toml_string`, not a bare pair of quotes: a value holding a newline, a tab or a control
    // character has to stay one escaped line, or the file stops parsing (`#2327`).
    toml_set_value(text, section, key, &toml_string(value))
}

/// Set `[section] key = <value>` where `value` is already TOML — `9000`, `true`, `["a", "b"]`,
/// `"text"` with its quotes. The line-editing rules are [`toml_set_string`]'s.
pub fn toml_set_value(text: &str, section: &str, key: &str, value: &str) -> String {
    place_line(text, section, key, &format!("{key} = {value}"))
}

// ── `[[mcp]]` entries (`#352`) ────────────────────────────────────────────────────────────────
//
// An entry is an array-of-tables *block*, not a line, so `place_line` cannot reach it: it edits one
// key inside one section. These three writers therefore work on line ranges, and each touches only
// the block it names — a `mcp add` leaves every hand-written entry, and every comment around it,
// exactly as it was. Re-rendering the whole file from the parsed config would be far less code and
// would delete every comment a person wrote, which is the one thing `toml_set_value` exists to
// avoid.

/// One array-of-tables block (`[[mcp]]` or `[[provider.route]]`): its line range (`end`
/// exclusive) and the name it declares, if the block reads at all. A malformed block keeps its
/// place and has no name, so no name-based verb can silently match it.
struct BlockSpan {
    name: Option<String>,
    start: usize,
    end: usize,
}

fn is_table_header(trimmed: &str) -> bool {
    trimmed.starts_with('[')
}

/// The table path a header names, with anything after it dropped: `[[provider.route]]` →
/// `provider.route`, `[mcp.policies]` → `mcp.policies`, `[[mcp]] # note` → `mcp`.
///
/// TOML lets a header carry a trailing comment, and a reader that compared the whole line against
/// `[[mcp]]` never saw the entry it declared (`#1930`).
fn header_path(trimmed: &str) -> Option<String> {
    if !is_table_header(trimmed) {
        return None;
    }
    let end = trimmed.find(']')?;
    Some(
        trimmed[..=end]
            .trim_matches(|c| c == '[' || c == ']')
            .trim()
            .to_string(),
    )
}

/// A block's body as the fragment its own struct parses.
///
/// Inside the file a sub-table is written with the array's full path (`[provider.route.extra_body]`,
/// `[mcp.policies]`); parsed on its own — which is how an entry is read back — that path hangs the
/// table off a `provider`/`mcp` key the entry's struct does not have, so the sub-table's fields
/// disappeared from the entry the diff compared (`#1930`). One level of prefix is the whole
/// difference between a fragment and a file.
fn body_without_array_path(body: &str, array: &str) -> String {
    let prefix = format!("{array}.");
    let lines: Vec<String> = body.lines().map(str::to_string).collect();
    let inside = multiline_lines(&lines);
    lines
        .iter()
        .zip(inside)
        .map(|(line, inside)| {
            if inside {
                // A `[provider.route.x]`/`[mcp.x]` line inside a `"""`/`'''` block is the string's
                // text, not a header: rewriting it here but not in the file made the read-back
                // compare two different strings and refuse the edit (`#2330`).
                return line.to_string();
            }
            let Some(path) = header_path(line.trim()) else {
                return line.to_string();
            };
            match path.strip_prefix(prefix.as_str()) {
                Some(rest) => line.replacen(path.as_str(), rest, 1),
                None => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A block fragment as the entry it describes, with `${VAR}` substituted the way the read-back
/// will substitute it (`#2180`).
///
/// The text spliced back into the file is never interpolated — a `${VAR}` line stays a `${VAR}`
/// line — but the comparison both editors make is against [`readback_route`] / [`readback_mcp`],
/// which go through [`parse_text`] and its lookup. Parsing the "before" entry raw made every edit
/// to an entry whose key or url is a `${VAR}` fail the equality check and be refused, and made a
/// non-string field spelled `timeout_secs = "${TIMEOUT}"` unparseable.
fn entry_from_fragment<T>(body: &str) -> std::result::Result<T, String>
where
    T: serde::de::DeserializeOwned,
{
    let dotenv = Dotenv::load(&process_env, env_profile(&process_env).as_deref())
        .map_err(|e| settings::one_line(&e.to_string()))?;
    let lookup = |key: &str| {
        process_env(key).or_else(|| {
            dotenv
                .values
                .get(key)
                .filter(|value| !value.is_empty())
                .cloned()
        })
    };
    let mut parsed: toml::Value =
        toml::from_str(body).map_err(|e| settings::one_line(&e.to_string()))?;
    crate::interpolate::in_value(&mut parsed, Path::new("<entry>"), &lookup)
        .map_err(|e| settings::one_line(&e.to_string()))?;
    parsed
        .try_into()
        .map_err(|e: toml::de::Error| settings::one_line(&e.to_string()))
}

fn array_spans(
    lines: &[String],
    header: &str,
    parse_name: impl Fn(&str) -> Option<String>,
) -> Vec<BlockSpan> {
    let array = header_path(header).unwrap_or_default();
    let mut spans: Vec<BlockSpan> = Vec::new();
    let mut open: Option<usize> = None;
    let mut closed_by_header = true;
    let mut depth = 0;
    let mut block_string: Option<&'static str> = None;
    let inside = multiline_lines(lines);
    for (i, line) in lines.iter().enumerate() {
        if inside[i] {
            // A `[Chorus]` or a `key = value` line inside a `"""`/`'''` block is text: it neither
            // ends this entry nor starts the next one (`#2181`). The line that *closes* the block is
            // the exception: a `]` or `}` written after its delimiter still ends the value that
            // opened on the block's first line, and losing it kept `depth` above zero, so every
            // later header was read as part of this entry (`#2259`).
            if let Some(delim) = block_string.take() {
                match block_tail(line, delim) {
                    Some(tail) => {
                        if open.is_some() {
                            depth = (depth + bracket_depth(tail)).max(0);
                        }
                        block_string = scan_multiline(tail, None);
                    }
                    None => block_string = Some(delim),
                }
            }
            continue;
        }
        block_string = scan_multiline(line, None);
        let trimmed = line.trim();
        // A sub-table that extends the block's own path — `[provider.route.extra_body]`,
        // `[mcp.policies]` — belongs to this entry rather than starting the next one (`#1930`).
        // Ending the block there orphaned the sub-table on a removal and dropped its keys from an
        // update, because both writers work on the range this loop hands them.
        let sub_table = header_path(trimmed).is_some_and(|path| {
            path.strip_prefix(array.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
        });
        if open.is_some() && depth == 0 && is_table_header(trimmed) && !sub_table {
            if let Some(start) = open.take() {
                spans.push(BlockSpan {
                    name: None,
                    start,
                    end: i,
                });
                closed_by_header = true;
            }
        }
        if depth == 0
            && trimmed.starts_with("[[")
            && header_path(trimmed).as_deref() == Some(array.as_str())
        {
            open = Some(i);
            continue;
        }
        if open.is_some() && !trimmed.starts_with('#') {
            depth = (depth + bracket_depth(line)).max(0);
        }
    }
    if let Some(start) = open {
        spans.push(BlockSpan {
            name: None,
            start,
            end: lines.len(),
        });
        closed_by_header = false;
    }
    // A block ends where the next one *starts being described*, not where its header sits: blank
    // lines and the comment directly above the next table header are the next entry's. Trimming
    // them here is what keeps a new key out from under that comment, and what stops a removal from
    // taking the neighbour's note with it. The last block keeps its trailing lines — at the end of
    // the file there is nobody else they could belong to.
    let count = spans.len();
    for (i, span) in spans.iter_mut().enumerate() {
        let at_eof = i + 1 == count && !closed_by_header;
        while span.end > span.start + 1 {
            let tail = lines[span.end - 1].trim();
            let belongs_to_next = !at_eof && (tail.is_empty() || tail.starts_with('#'));
            if tail.is_empty() || belongs_to_next {
                span.end -= 1;
            } else {
                break;
            }
        }
    }
    for span in &mut spans {
        // The entry's **own** keys: a sub-table inside the block is a table, and handing it to a
        // flat parse either shadows `name` or makes the parse fail outright (`Spec` refuses unknown
        // fields), which left the entry nameless and unreachable by every name-based verb. A
        // `[Chorus]` line inside a `"""`/`'''` block is the string's, not a header, so it does not
        // cut the fragment either (`#2260`).
        // `#2628`: the fragment used to stop at the first line starting with `[`, so a multiline
        // array whose continuation line begins `["a"],` cut the entry's own body in half and the
        // parse failed: `name` became `None` and every name-based verb reported the entry missing.
        // `next_table_line` is the bound that knows a nested `[` from a real header.
        let stop = next_table_line(lines, &inside, span.start + 1)
            .unwrap_or(span.end)
            .min(span.end);
        let body = (span.start + 1..stop)
            .map(|i| lines[i].trim())
            .collect::<Vec<_>>()
            .join("\n");
        span.name = parse_name(&body);
    }
    spans
}

fn mcp_spans(lines: &[String]) -> Vec<BlockSpan> {
    array_spans(lines, "[[mcp]]", |body| {
        // `#2462`: the fragment is parsed the way the read-back parses it, with `${VAR}`
        // interpolated — a raw parse failed on `disabled = "${DISABLED}"` and lost the name.
        entry_from_fragment::<crate::mcp::Spec>(body)
            .ok()
            .map(|spec| spec.name)
    })
}

fn route_spans(lines: &[String]) -> Vec<BlockSpan> {
    array_spans(lines, "[[provider.route]]", |body| {
        // `#2462`: same rule as `mcp_spans` — `timeout_secs = "${TIMEOUT}"` made a raw parse fail
        // and left `span.name` empty, so every name-based verb reported the entry missing.
        entry_from_fragment::<RouteConfig>(body)
            .ok()
            .map(|route| route.name)
            .filter(|name| !name.is_empty())
    })
}

/// Insert a rendered array-of-tables block right after the last existing block, or at EOF.
fn insert_block_after_last(lines: &mut Vec<String>, spans: &[BlockSpan], rendered: &str) {
    match spans.last() {
        Some(last) => {
            let at = last.end;
            let mut fresh: Vec<String> = Vec::new();
            // One blank line between entries; a block that already ends with one does not get two.
            if at > 0 && !lines[at - 1].trim().is_empty() {
                fresh.push(String::new());
            }
            fresh.extend(rendered.lines().map(str::to_string));
            if at < lines.len() && !lines[at].trim().is_empty() {
                fresh.push(String::new());
            }
            lines.splice(at..at, fresh);
        }
        None => {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.extend(rendered.lines().map(str::to_string));
        }
    }
}

/// Delete a block plus the `#` comment lines attached directly above it and one trailing blank.
fn remove_span_lines(lines: &mut Vec<String>, span: &BlockSpan) {
    // A comment directly above the header describes this entry, so it goes with it — stopping at
    // the first blank line, which is where the previous entry's own trailing note lives.
    let mut start = span.start;
    while start > 0 && lines[start - 1].trim_start().starts_with('#') {
        start -= 1;
    }
    // Take the blank line *after* the block with it when there is one, so removing an entry does
    // not leave a hole where the next entry's separation used to be.
    let mut end = span.end;
    if end < lines.len() && lines[end].trim().is_empty() {
        end += 1;
    }
    lines.drain(start..end);
}

fn rendered_key_lines(rendered: &str) -> Vec<(String, String)> {
    rendered
        .lines()
        .skip(1) // the `[[...]]` header, which stays where it is
        .filter_map(|line| key_of(line, None).map(|key| (key, line.to_string())))
        .collect()
}

/// Rewrite only the keys whose rendered value changed inside `span`, preserving every unchanged
/// line (including multi-line values, comments and trailing inline comments) byte for byte.
fn splice_block_diff(
    lines: &mut Vec<String>,
    span: &BlockSpan,
    old_rendered: &str,
    new_rendered: &str,
) {
    let old: BTreeMap<String, String> = rendered_key_lines(old_rendered).into_iter().collect();
    let new_order = rendered_key_lines(new_rendered);
    let new: BTreeMap<String, String> = new_order.iter().cloned().collect();
    let start = (span.start + 1).min(lines.len());
    let end = span.end.min(lines.len());
    // Walk the block one key (plus its continuation lines) at a time and keep everything the new
    // entry still says in the same place.
    let block: Vec<String> = lines[start..end].to_vec();
    let inside = multiline_lines(&block);
    // The array prefix the block's own header spells (`provider.route`, `mcp`): a sub-table header
    // below it names a field of this entry, not a key of its own (`#2324`).
    let array = header_path(lines[span.start].trim());
    let mut rebuilt: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut i = 0;
    while i < block.len() {
        if inside[i] {
            // Only reachable when a block starts inside a string that opened above it: the line is
            // the string's, not a key, and it is never dropped (`#2181`).
            rebuilt.push(block[i].clone());
            i += 1;
            continue;
        }
        let line = &block[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            rebuilt.push(line.clone());
            i += 1;
            continue;
        }
        let first = i;
        if is_table_header(trimmed) {
            // A sub-table header owns every line under it up to the next header: the table is one
            // value, and the renderer writes it as one inline key (`#1930`). The scan skips a
            // `[...]` that is text inside a `"""`/`'''` block or a continuation of a value still
            // open above it, so such a line neither ends this table nor gets a new key spliced
            // into it (`#2326`).
            i = next_table_line(&block, &inside, first + 1).unwrap_or(block.len());
            // A nested sub-table naming the same field — `[provider.route.extra_body.chat_template_kwargs]`
            // beside `[provider.route.extra_body]` — is part of that one value, not a second key
            // (`#2324`).
            if let Some(field) = key_of(trimmed, array.as_deref()) {
                while i < block.len()
                    && !inside[i]
                    && is_table_header(block[i].trim())
                    && key_of(&block[i], array.as_deref()).as_deref() == Some(field.as_str())
                {
                    i = next_table_line(&block, &inside, i + 1).unwrap_or(block.len());
                }
            }
        } else {
            i = value_end(&block, first);
        }
        match key_of(&block[first], array.as_deref()) {
            Some(key) => {
                // `#2783`: a dotted key (`extra_body.chat_template_kwargs.enable_thinking = false`)
                // and the inline `extra_body = { … }` the renderer writes are the *same* field.
                // Replacing both would leave TOML defining one key twice — a file that no longer
                // loads — so the first occurrence takes the rendered line and the rest of the
                // field's spellings go, exactly as a cleared key's line goes.
                let already = seen.contains(&key);
                seen.push(key.clone());
                // Nothing is kept for a later spelling: the loop cursor `i` already sits past this
                // span, so the field simply contributes no second line.
                if !already {
                    match (old.get(&key), new.get(&key)) {
                        // Unchanged: the file's own line(s), byte for byte.
                        (Some(was), Some(is)) if was == is => {
                            rebuilt.extend(block[first..i].iter().cloned())
                        }
                        // Explicit default that was not edited: keep it untouched.
                        (None, None) => rebuilt.extend(block[first..i].iter().cloned()),
                        (_, Some(is)) => rebuilt.push(is.clone()),
                        // Cleared back to its default: the line goes, and nothing else moves.
                        (Some(_), None) => {}
                    }
                }
            }
            // A line that names no key is somebody's text; it is never dropped.
            None => rebuilt.extend(block[first..i].iter().cloned()),
        }
    }
    // A key the entry did not have before is inserted *above* the block's first sub-table
    // header, not at the end of `rebuilt`: TOML reads every line after `[mcp.policies]` as a key
    // of that sub-table, so appending `disabled = true` there put it on the wrong table and
    // `readback_mcp` / `readback_route` refused the save (`#2052`).
    let mut added: Vec<String> = Vec::new();
    for (key, line) in &new_order {
        if !seen.contains(key) {
            added.push(line.clone());
        }
    }
    if !added.is_empty() {
        let rebuilt_inside = multiline_lines(&rebuilt);
        let at = next_table_line(&rebuilt, &rebuilt_inside, 0).unwrap_or(rebuilt.len());
        rebuilt.splice(at..at, added);
    }
    lines.splice(start..end, rebuilt);
}

/// Collapse runs of blank lines left behind by a removal. Comments are never touched: a file that
/// gains a double blank line is untidy, and a file that loses somebody's note is broken.
fn tidy_blanks(lines: Vec<String>) -> Vec<String> {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    let mut out: Vec<String> = Vec::with_capacity(end);
    let mut blanks = 0;
    for line in &lines[..end] {
        if line.trim().is_empty() {
            blanks += 1;
            if blanks > 1 {
                continue;
            }
        } else {
            blanks = 0;
        }
        out.push(line.clone());
    }
    out
}

/// How one entry is written back out: only the keys it actually sets, in the order the docs list
/// them. Rendering the whole struct would emit `args = []`, `env = []`, `policies = {}` and every
/// default beside the two lines a person meant to write.
fn render_mcp_entry(entry: &crate::mcp::Spec) -> String {
    // `toml_string`, not `Value::String(..).to_string()`: the latter writes a newline as a `"""`
    // block, which `rendered_key_lines` truncates at the first line — the diff then spliced an
    // unterminated string in and `readback_mcp` refused the save (`#2258`).
    let quote = toml_string;
    let mut out = String::from("[[mcp]]\n");
    out.push_str(&format!("name = {}\n", quote(&entry.name)));
    if entry.transport == crate::mcp::Transport::Http {
        out.push_str("transport = \"http\"\n");
    }
    if !entry.command.is_empty() {
        out.push_str(&format!("command = {}\n", quote(&entry.command)));
    }
    if !entry.args.is_empty() {
        let args: Vec<String> = entry.args.iter().map(|a| quote(a)).collect();
        out.push_str(&format!("args = [{}]\n", args.join(", ")));
    }
    if let Some(url) = &entry.url {
        out.push_str(&format!("url = {}\n", quote(url)));
    }
    if let Some(var) = &entry.token_env {
        out.push_str(&format!("token_env = {}\n", quote(var)));
    }
    if entry.auth == crate::mcp::AuthMode::OAuth {
        out.push_str("auth = \"oauth\"\n");
    }
    if entry.cwd != crate::plugins::Cwd::default() {
        let cwd = match entry.cwd {
            crate::plugins::Cwd::Workspace => "workspace",
            crate::plugins::Cwd::Plugin => "plugin",
        };
        out.push_str(&format!("cwd = \"{cwd}\"\n"));
    }
    if let Some(secs) = entry.timeout_secs {
        out.push_str(&format!("timeout_secs = {secs}\n"));
    }
    if entry.policy != Policy::Ask {
        let policy = match entry.policy {
            Policy::Deny => "deny",
            Policy::Ask => "ask",
            Policy::Allow => "allow",
        };
        out.push_str(&format!("policy = \"{policy}\"\n"));
    }
    if !entry.policies.is_empty() {
        let pairs: Vec<String> = entry
            .policies
            .iter()
            .map(|(tool, policy)| {
                let policy = match policy {
                    Policy::Deny => "deny",
                    Policy::Ask => "ask",
                    Policy::Allow => "allow",
                };
                // The tool name is the server's word, not a TOML key: unquoted, `a.b` becomes a
                // nested table and `a b` does not parse at all, so `mcp add` rejected its own
                // output for such a name (#541).
                format!("{} = \"{policy}\"", quote(tool))
            })
            .collect();
        out.push_str(&format!("policies = {{ {} }}\n", pairs.join(", ")));
    }
    if !entry.prefix.is_empty() {
        out.push_str(&format!("prefix = {}\n", quote(&entry.prefix)));
    }
    if !entry.env.is_empty() {
        let env: Vec<String> = entry.env.iter().map(|e| quote(e)).collect();
        out.push_str(&format!("env = [{}]\n", env.join(", ")));
    }
    if entry.override_builtin {
        out.push_str("override = true\n");
    }
    if entry.disabled {
        out.push_str("disabled = true\n");
    }
    out
}

/// Add `[[mcp]]` entry — to `config.toml`, which is the file this edits (`#352`).
pub fn mcp_add(text: &str, entry: &crate::mcp::Spec) -> std::result::Result<String, String> {
    entry
        .validate()
        .map_err(|why| format!("that entry is not usable, so nothing was saved: {why}"))?;
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = mcp_spans(&lines);
    if let Some(existing) = spans
        .iter()
        .find(|s| s.name.as_deref() == Some(&entry.name))
    {
        return Err(format!(
            "`{}` is already declared at line {} — `eclipse mcp remove {}` first, or edit that entry",
            entry.name,
            existing.start + 1,
            entry.name
        ));
    }
    let rendered = render_mcp_entry(entry);
    insert_block_after_last(&mut lines, &spans, &rendered);
    let out = join_lines(tidy_blanks(lines));
    readback_mcp(&out, &entry.name, |spec| spec == entry)
}

/// Remove the `[[mcp]]` entry called `name`. Only that block goes.
pub fn mcp_remove(text: &str, name: &str) -> std::result::Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = mcp_spans(&lines);
    let Some(span) = spans.iter().find(|s| s.name.as_deref() == Some(name)) else {
        let known: Vec<&str> = spans.iter().filter_map(|s| s.name.as_deref()).collect();
        return Err(if known.is_empty() {
            format!("no `[[mcp]]` entry for `{name}` in this file")
        } else {
            format!(
                "no `[[mcp]]` entry for `{name}`; this file declares {}",
                known.join(", ")
            )
        });
    };
    remove_span_lines(&mut lines, span);
    readback_mcp_absent(&join_lines(tidy_blanks(lines)), name)
}

/// Switch an entry off (or back on) in place: `disabled = true` inside its own block.
pub fn mcp_set_disabled(
    text: &str,
    name: &str,
    disabled: bool,
) -> std::result::Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = mcp_spans(&lines);
    let Some(span) = spans.iter().find(|s| s.name.as_deref() == Some(name)) else {
        return Err(format!("no `[[mcp]]` entry for `{name}` in this file"));
    };
    let line = if disabled {
        "disabled = true".to_string()
    } else {
        // Written rather than deleted: a person reading the file sees the server was switched off
        // deliberately, and the loader treats `false` exactly like absence.
        "disabled = false".to_string()
    };
    let body = span.start + 1..span.end;
    let inside = multiline_lines(&lines);
    // A sub-table inside the block (`[mcp.policies]`) owns every line after its header: a
    // `disabled` written there is a policy called `disabled`, and one read from there would be
    // the same mistake in reverse. Both the search and the place a new line goes stop at the
    // first header (`#2179`, the sibling of `#2052` in `splice_block_diff`). A `[Chorus]` or
    // `disabled = …` line inside a `"""`/`'''` block is the string's text, not a header and not a
    // key of the entry (`#2260`).
    let own_end = (body.start..body.end)
        .find(|&i| !inside[i] && is_table_header(lines[i].trim()))
        .unwrap_or(span.end);
    // Above the blank line that separates the sub-table from the entry's own keys, so the new
    // line lands with the keys it belongs to.
    let mut at = own_end;
    while at > body.start + 1 && !inside[at - 1] && lines[at - 1].trim().is_empty() {
        at -= 1;
    }
    match (body.start..own_end).find(|&i| {
        !inside[i]
            && lines[i]
                .trim_start()
                .strip_prefix("disabled")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
    }) {
        Some(found) => lines[found] = line,
        None => lines.insert(at, line),
    }
    readback_mcp(&join_lines(lines), name, |spec| spec.disabled == disabled)
}

/// Change the `[[mcp]]` entry called `name` in place (`#517`).
///
/// `change` is handed **the entry the file declares**, not a shape from a form: a key the surface
/// does not show (`disabled`, `env`, `policies`, `override`, `cwd`) is not a key the person cleared.
/// The text that comes back differs only in the lines whose *value* changed, which is why both
/// renderings are compared: a hand-written entry keeps its own quoting, its own order and every
/// comment, and a field set back to its default loses its line rather than gaining a default one.
/// The rename is refused rather than done, because a rename is a remove and an add.
pub fn mcp_update(
    text: &str,
    name: &str,
    change: impl FnOnce(&mut crate::mcp::Spec),
) -> std::result::Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = mcp_spans(&lines);
    let Some(span) = spans.iter().find(|s| s.name.as_deref() == Some(name)) else {
        let known: Vec<&str> = spans.iter().filter_map(|s| s.name.as_deref()).collect();
        return Err(if known.is_empty() {
            format!("no `[[mcp]]` entry for `{name}` in this file")
        } else {
            format!(
                "no `[[mcp]]` entry for `{name}`; this file declares {}",
                known.join(", ")
            )
        });
    };
    let fragment = lines[span.start + 1..span.end].join("\n");
    let body = body_without_array_path(&fragment, "mcp");
    let before: crate::mcp::Spec = entry_from_fragment(&body).map_err(|e| {
        format!(
            "the entry for `{name}` at line {} does not read as it stands, so nothing was saved: {e}",
            span.start + 1,
        )
    })?;
    let mut after = before.clone();
    change(&mut after);
    if after.name != name {
        return Err(format!(
            "an edit does not rename: `{name}` stays `{name}` — remove the entry and add the new \
             name instead"
        ));
    }
    after
        .validate()
        .map_err(|why| format!("that entry is not usable, so nothing was saved: {why}"))?;
    splice_block_diff(
        &mut lines,
        span,
        &render_mcp_entry(&before),
        &render_mcp_entry(&after),
    );
    let out = join_lines(lines);
    readback_mcp(&out, name, |spec| spec == &after)
}

/// The `key` of a `key = value` line, or `None` for a comment, a blank line or a continuation.
///
/// A sub-table header inside a block counts as the field it sets on the entry: the first segment
/// after the array's own path (`array`), because that is the key the renderers write inline.
/// `[mcp.policies]` is `policies`, `[provider.route.extra_body]` is `extra_body` — and so is
/// `[provider.route.extra_body.chat_template_kwargs]`, which is that same `extra_body` value
/// spelled one level deeper. Reading the last segment instead made the nested table a key the
/// renderer never writes: it was never marked seen, a duplicate inline `extra_body` was spliced in
/// above it, and the read-back refused the save (`#1930`, `#2324`).
///
/// A dotted *key* is the same field spelled horizontally (`#2783`):
/// `extra_body.chat_template_kwargs.enable_thinking = false` sets `extra_body`, exactly as the
/// header above it does. Returning `None` for it left the field unseen, so the same duplicate
/// inline `extra_body` was spliced in and the read-back refused every save on that entry.
fn key_of(line: &str, array: Option<&str>) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.starts_with('#') {
        return None;
    }
    if let Some(path) = header_path(trimmed) {
        let field = match array {
            Some(array) => path
                .strip_prefix(array)
                .and_then(|rest| rest.strip_prefix('.'))
                .unwrap_or(path.as_str()),
            None => path.as_str(),
        };
        return field
            .split('.')
            .next()
            .filter(|key| !key.is_empty())
            .map(str::to_string);
    }
    let (key, _) = trimmed.split_once('=')?;
    let key = key.trim();
    // Every dot-separated segment has to be a bare key, and there has to be one of them: `a.b = 1`
    // names `a`, the field a renderer would write inline, while `a..b` and a quoted segment
    // (`"a.b".c`) are left alone — the first is not TOML, the second names one key that happens to
    // contain a dot, which no entry field of this build's does.
    let mut segments = key.split('.');
    let first = segments.next()?;
    let bare = |s: &str| {
        !s.is_empty()
            && !s.contains(char::is_whitespace)
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    let plain = bare(first) && segments.all(bare);
    plain.then(|| first.to_string())
}

/// How many brackets a line opens: a value that ends above zero continues on the next line.
/// Quotes are honoured, so an `args = ["a=b"]` is still one line.
///
/// Only a double-quoted string has escapes: TOML's literal strings (`'…'`) do not, so a
/// `shell_allowlist = ['C:\']` closes at its own quote instead of swallowing the `]` (`#2182`).
fn bracket_depth(line: &str) -> i32 {
    let mut depth = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    // `#2626`: `"""` and `'''` open a *block* string, and an unescaped `"` inside one is content,
    // not a closer — the old walk read `"""say " [user"""` as three single quotes, closed on the
    // second one and counted the `[` as value syntax, so `value_end` ran to EOF.
    let mut triple: Option<char> = None;
    let bytes = line.as_bytes();
    let mut chars = line.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if let Some(q) = triple {
            if escaped {
                escaped = false;
                continue;
            }
            if c == '\\' && q == '"' {
                escaped = true;
                continue;
            }
            if c == q
                && bytes[at..].starts_with(if q == '"' {
                    &b"\"\"\""[..]
                } else {
                    &b"'''"[..]
                })
            {
                // Consume the whole run of quotes, not just the three (`#2782`): a multiline string
                // may end with one or two quote characters that are content, and stopping at the
                // first three left a stray quote that opened a single-line string and swallowed
                // the `]` behind it.
                let run = quote_run(bytes, at, q as u8) - at;
                for _ in 1..run {
                    chars.next();
                }
                triple = None;
            }
            continue;
        }
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' && q == '"' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        if c == '"' || c == '\'' {
            if bytes[at..].starts_with(if c == '"' {
                &b"\"\"\""[..]
            } else {
                &b"'''"[..]
            }) {
                chars.next();
                chars.next();
                triple = Some(c);
                continue;
            }
            quote = Some(c);
            continue;
        }
        match c {
            '[' | '{' => depth += 1,
            ']' | '}' => depth -= 1,
            '#' => break, // a trailing comment is prose, not value
            _ => {}
        }
    }
    depth
}

/// The index just past a run of quotes at `at`, where the run has to be at least three long.
///
/// `#2782`: TOML 1.0 lets a multiline string *end* with one or two quote characters, so
/// `"""a""""` is the content `a"` closed by three quotes — five in a row, of which only the last
/// three are the delimiter. Every walker here closes on the first three it sees, which left a
/// stray quote behind that opened a single-line string and swallowed the `[` or `]` after it.
///
/// Returns the index after the whole run, so the caller resumes past all of it.
fn quote_run(bytes: &[u8], at: usize, quote: u8) -> usize {
    let mut end = at;
    while end < bytes.len() && bytes[end] == quote {
        end += 1;
    }
    end.max(at + 3)
}

/// The `"""`/`'''` block a line leaves open, given the one the lines before it left open.
///
/// A multiline string is the one value that spans lines without a bracket: `bracket_depth` reads
/// `key = """` as depth 0, so every walker here would treat the string's own lines as keys,
/// headers or comments. Tracking the delimiter is what keeps a `[Chorus]` inside a lyrics block
/// from ending a section, and the block itself editable as one value (`#2181`).
fn scan_multiline(line: &str, open: Option<&'static str>) -> Option<&'static str> {
    const TRIPLE_DOUBLE: &[u8] = b"\"\"\"";
    const TRIPLE_SINGLE: &[u8] = b"'''";
    let bytes = line.as_bytes();
    let mut open = open;
    // A one-line string still looking for its closing quote. TOML keeps them on one line, so this
    // never survives the end of `line`; it only stops a `#` inside `"…"` from being a comment.
    let mut single: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(delim) = open {
            let closer = if delim == "\"\"\"" {
                TRIPLE_DOUBLE
            } else {
                TRIPLE_SINGLE
            };
            if bytes[i..].starts_with(closer) {
                // `#2782`: a multiline string may end with up to two quote characters that are
                // *content* — `"""a""""` is `a"` and then the closer — so the closing delimiter is
                // the last three quotes of the run, not the first three. Closing on the first
                // three left a stray quote that opened a single-line string and swallowed the
                // `]` after it, keeping `depth > 0` so `value_end` ran to EOF and `place_line`
                // replaced the rest of the file.
                i = quote_run(bytes, i, closer[0]);
                open = None;
            } else if delim == "\"\"\"" && bytes[i] == b'\\' {
                // In a basic string a backslash escapes the character after it, so `\"""` is one
                // escaped quote and two raw ones — valid content, not a closing delimiter. The
                // single-quote arm below already does this; without it the `multiline_lines`,
                // `toml_value`, `place_line`, `toml_comment_out` and `array_spans` walkers read the
                // rest of the string as keys and headers (`#2331`).
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = single {
            if q == b'"' && bytes[i] == b'\\' {
                i += 2; // the escape and the character it escapes
                continue;
            }
            if bytes[i] == q {
                single = None;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'#' => break, // a trailing comment is prose, not value
            b'"' | b'\'' => {
                let (triple, delim): (&[u8], &'static str) = if bytes[i] == b'"' {
                    (TRIPLE_DOUBLE, "\"\"\"")
                } else {
                    (TRIPLE_SINGLE, "'''")
                };
                if bytes[i..].starts_with(triple) {
                    open = Some(delim);
                    i += 3;
                } else {
                    single = Some(bytes[i]);
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    open
}

/// The text a line carries *after* a block's real closing delimiter, for a line that begins
/// inside the block (`None`: the block runs past this line).
///
/// `find` stops at the first `"""` it sees, but in a basic string `\"""` is content — the
/// backslash escapes one quote, so those three close nothing. [`scan_multiline`] is the one place
/// that knows that rule, so this asks it instead of repeating the walk: the closer is the first
/// candidate after which the line is no longer open. Reading the raw `find` ended a value and an
/// entry span a line early and left the real closing delimiter — and whatever followed it —
/// dangling (`#2386`, `#2387`).
fn block_tail<'a>(line: &'a str, delim: &'static str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(rel) = line[from..].find(delim) {
        let at = from + rel;
        // `#2782`: the closing delimiter is the *end* of a run of quotes — `"""a""""` closes after
        // the fifth — so the candidate is the whole run, and the tail begins past all of it.
        let end = quote_run(line.as_bytes(), at, delim.as_bytes()[0]);
        if scan_multiline(&line[..end], Some(delim)).is_none() {
            return Some(&line[end..]);
        }
        from = at + 1;
    }
    None
}

/// For each line, whether it *begins* inside a `"""`/`'''` block.
///
/// The line that opens one is `false` — it is still the key's own first line — and every line
/// through the closing delimiter is `true`, so its contents are never read as keys or headers.
fn multiline_lines(lines: &[String]) -> Vec<bool> {
    let mut out = Vec::with_capacity(lines.len());
    let mut open: Option<&'static str> = None;
    for line in lines {
        out.push(open.is_some());
        open = scan_multiline(line, open);
    }
    out
}

/// Where the value that starts on line `i` ends (`end` exclusive): brackets still open, and a
/// `"""`/`'''` block taken whole with all of its lines (`#2181`).
///
/// The line that closes a block still holds value syntax *after* its delimiter: `stop = ["""`
/// opens the array on the key's line and closes it on the block's last one, so the closing line
/// cannot be skipped whole. Skipping it left the depth above zero, the value ran to EOF, and
/// [`place_line`] then replaced the rest of the file (`#2259`).
fn value_end(lines: &[String], i: usize) -> usize {
    let mut depth = bracket_depth(&lines[i]);
    let mut open = scan_multiline(&lines[i], None);
    let mut end = i + 1;
    while end < lines.len() && (open.is_some() || depth > 0) {
        match open {
            Some(delim) => {
                // The whole line is the string, so nothing on it is value syntax.
                if let Some(tail) = block_tail(&lines[end], delim) {
                    depth = (depth + bracket_depth(tail)).max(0);
                    open = scan_multiline(tail, None);
                }
            }
            // A line that opens nothing on the key's own line can still open a `"""`/`'''`
            // block: `stop = [` followed by an element written as a block string. Without
            // carrying that opener out of this arm, a `]` inside the block was read as value
            // syntax, `depth` fell to zero and the rest of the string was left dangling
            // (`#2325`).
            None => {
                depth += bracket_depth(&lines[end]);
                open = scan_multiline(&lines[end], None);
            }
        }
        end += 1;
    }
    end
}

/// The first line at or after `from` that opens a table, ignoring a `[...]` that is text inside a
/// `"""`/`'''` block (`inside`) or a continuation of a value still open above it (`#2326`).
///
/// A bare `is_table_header` walks by eye, not by TOML: a `[Chorus]` line in a lyric block, or an
/// array element written `["a"],` on its own line, both start with `[`. Reading one as a header
/// ended a sub-table early or spliced a new key into somebody's string, and the read-back then
/// refused the save.
fn next_table_line(lines: &[String], inside: &[bool], from: usize) -> Option<usize> {
    let mut i = from;
    while i < lines.len() {
        if inside[i] {
            i += 1;
            continue;
        }
        let trimmed = lines[i].trim();
        if is_table_header(trimmed) {
            return Some(i);
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        i = value_end(lines, i);
    }
    None
}

/// The guard every writer here shares, in `set_in_text`'s voice: the text must load, and the entry
/// it names must read back as what was asked. Anything else means nothing is written.
fn readback_mcp(
    text: &str,
    name: &str,
    ok: impl Fn(&crate::mcp::Spec) -> bool,
) -> std::result::Result<String, String> {
    let cfg = parse_text(text).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            settings::one_line(&e.to_string())
        )
    })?;
    match cfg.mcp.iter().find(|s| s.name == name) {
        Some(spec) if ok(spec) => Ok(text.to_string()),
        Some(_) => {
            Err("the file would not read that entry back as written; nothing was saved".into())
        }
        None => Err(format!(
            "the edit lost `{name}` on the way back in; nothing was saved"
        )),
    }
}

fn readback_mcp_absent(text: &str, name: &str) -> std::result::Result<String, String> {
    let cfg = parse_text(text).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            settings::one_line(&e.to_string())
        )
    })?;
    if cfg.mcp.iter().any(|s| s.name == name) {
        return Err(format!("`{name}` survived the removal; nothing was saved"));
    }
    Ok(text.to_string())
}

// ── `[[provider.route]]` entries ─────────────────────────────────────────────────────────────
//
// Mirror of the `[[mcp]]` editor above: pure text transformations over line spans so hand-written
// routes, inline comments, multi-line values and ordering survive byte for byte. Every write is
// proved by re-parsing the resulting text before returning it.

/// Whether `var` is a valid environment variable name and not a pasted API key.
fn is_valid_env_var_name(var: &str) -> bool {
    const SECRET_PREFIXES: &[&str] = &[
        "sk_", "gsk_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "hf_", "AIza", "AKIA",
    ];
    if var.is_empty() || var.len() > 64 {
        return false;
    }
    if SECRET_PREFIXES.iter().any(|p| var.starts_with(p)) {
        return false;
    }
    let mut chars = var.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Check one `[[provider.route]]` entry before any writer touches `config.toml`.
///
/// Shared between the text editor and the web layer so both enforce the exact same rules on route
/// names, endpoints, models, variable names and wire profiles, naming the route and the offending
/// field in every refusal.
pub fn validate_route(route: &RouteConfig) -> std::result::Result<(), String> {
    let name_ok = !route.name.is_empty()
        && route.name.len() <= 32
        && route
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !name_ok {
        return Err(format!(
            "route {:?}: `name` must be 1–32 letters, digits, `-` or `_`",
            route.name
        ));
    }
    let base_url = route.config.base_url.trim();
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(format!(
            "route `{}`: `base_url` must start with `http://` or `https://`",
            route.name
        ));
    }
    let parsed = reqwest::Url::parse(base_url).map_err(|e| {
        format!(
            "route `{}`: `base_url` is not a valid URL ({e})",
            route.name
        )
    })?;
    if parsed.host_str().unwrap_or("").is_empty() {
        return Err(format!(
            "route `{}`: `base_url` must include a host",
            route.name
        ));
    }
    if route.config.model.trim().is_empty() {
        return Err(format!("route `{}`: `model` must not be empty", route.name));
    }
    if route
        .config
        .api_key_env
        .as_deref()
        .is_some_and(|var| !is_valid_env_var_name(var))
    {
        // Never echo the value: someone may have pasted a real API key here.
        return Err(format!(
            "route `{}`: `api_key_env` must be an environment variable name (letters, digits and \
             `_`), never the key itself",
            route.name
        ));
    }
    if route
        .config
        .profile
        .as_deref()
        .is_some_and(|p| p.trim().is_empty() || p.chars().any(char::is_whitespace))
    {
        return Err(format!(
            "route `{}`: `profile` must not be empty",
            route.name
        ));
    }
    if route.config.fallback.is_some()
        || route.config.aux.is_some()
        || route.config.approver.is_some()
        || route.config.title.is_some()
        || route.config.judge.is_some()
        || route.config.delegate.is_some()
        // `#3140`: the same rule `Config::validate_routes` keeps — a route carrying its own
        // `[provider.route.roles]` table was accepted here and refused at load, so `route_add`
        // passed this check, silently omitted the table it does not render, and then failed the
        // read-back with a mismatch instead of naming the key.
        || !route.config.roles.is_empty()
        || !route.config.route.is_empty()
    {
        return Err(format!(
            "route `{}`: `fallback`, `aux`, `approver`, `title`, `judge`, `delegate`, `roles` and \
             `route` belong directly under [provider], not inside a route",
            route.name
        ));
    }
    Ok(())
}

/// Render one `[[provider.route]]` block, emitting `name` first and only the keys that differ from
/// [`ProviderConfig::default`].
fn render_route_entry(route: &RouteConfig) -> String {
    // The same one-line rule as `render_mcp_entry` (`#2258`): a `stop` sequence holding a newline
    // must not become a `"""` block the diff truncates.
    let quote = toml_string;
    let defaults = ProviderConfig::default();
    let c = &route.config;
    let mut out = String::from("[[provider.route]]\n");
    out.push_str(&format!("name = {}\n", quote(&route.name)));
    if !c.base_url.is_empty() {
        out.push_str(&format!("base_url = {}\n", quote(&c.base_url)));
    }
    if !c.model.is_empty() {
        out.push_str(&format!("model = {}\n", quote(&c.model)));
    }
    if let Some(profile) = c.profile.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("profile = {}\n", quote(profile)));
    }
    if let Some(var) = c.api_key_env.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("api_key_env = {}\n", quote(var)));
    }
    if let Some(key) = c.api_key.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("api_key = {}\n", quote(key)));
    }
    if let Some(n) = route.max_parallel {
        out.push_str(&format!("max_parallel = {n}\n"));
    }
    if let Some(group) = route.group.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("group = {}\n", quote(group)));
    }
    if let Some(temp) = c.temperature {
        out.push_str(&format!("temperature = {}\n", toml::Value::Float(temp)));
    }
    if let Some(top_p) = c.top_p {
        out.push_str(&format!("top_p = {}\n", toml::Value::Float(top_p)));
    }
    if let Some(max_tokens) = c.max_tokens {
        out.push_str(&format!("max_tokens = {max_tokens}\n"));
    }
    if let Some(seed) = c.seed {
        out.push_str(&format!("seed = {seed}\n"));
    }
    if let Some(stops) = &c.stop {
        let items: Vec<String> = stops.iter().map(|s| quote(s)).collect();
        out.push_str(&format!("stop = [{}]\n", items.join(", ")));
    }
    if let Some(effort) = c.reasoning_effort.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("reasoning_effort = {}\n", quote(effort)));
    }
    if let Some(parallel) = c.parallel_tool_calls {
        out.push_str(&format!("parallel_tool_calls = {parallel}\n"));
    }
    if let Some(vision) = c.vision {
        out.push_str(&format!("vision = {vision}\n"));
    }
    if let Some(choice) = &c.tool_choice {
        out.push_str(&format!(
            "tool_choice = {}\n",
            quote(choice.as_config_str())
        ));
    }
    // `#1931`: the read-back parses this block and compares it with the route that was asked for,
    // so a key that differs from the default has to be written — `native` is not the default, and
    // leaving it out made `route_add`/`route_update` reject their own correct output.
    if c.tool_images != defaults.tool_images {
        let word = match c.tool_images {
            ToolImages::Native => "native",
            ToolImages::Followup => "followup",
        };
        out.push_str(&format!("tool_images = {}\n", quote(word)));
    }
    if c.timeout_secs != defaults.timeout_secs {
        out.push_str(&format!("timeout_secs = {}\n", c.timeout_secs));
    }
    if c.stream != defaults.stream {
        out.push_str(&format!("stream = {}\n", c.stream));
    }
    if c.max_retries != defaults.max_retries {
        out.push_str(&format!("max_retries = {}\n", c.max_retries));
    }
    if c.retry_after_send != defaults.retry_after_send {
        out.push_str(&format!("retry_after_send = {}\n", c.retry_after_send));
    }
    // `#2625`: `#2608`'s two breaker knobs were never rendered, so `route_add` / `route_update`
    // failed their own read-back check whenever either differed from the default.
    if c.soft_trip_after != defaults.soft_trip_after {
        out.push_str(&format!("soft_trip_after = {}\n", c.soft_trip_after));
    }
    if c.cooldown_secs != defaults.cooldown_secs {
        out.push_str(&format!("cooldown_secs = {}\n", c.cooldown_secs));
    }
    if c.retry_base_delay_ms != defaults.retry_base_delay_ms {
        out.push_str(&format!(
            "retry_base_delay_ms = {}\n",
            c.retry_base_delay_ms
        ));
    }
    if c.context_budget_tokens != defaults.context_budget_tokens {
        out.push_str(&format!(
            "context_budget_tokens = {}\n",
            c.context_budget_tokens
        ));
    }
    if c.window_tokens != defaults.window_tokens {
        out.push_str(&format!("window_tokens = {}\n", c.window_tokens));
    }
    if let Some(value) = c
        .extra_body
        .as_ref()
        .and_then(|extra| toml::Value::try_from(extra).ok())
    {
        // `Value`'s own `Display` writes a string holding a newline as a `"""` block, which
        // `rendered_key_lines` truncates at the first newline — the diff then spliced in an
        // unterminated `"""` and `readback_route` refused the save (`#2183`). `inline_value` is
        // the one line-parseable spelling.
        out.push_str(&format!("extra_body = {}\n", inline_value(&value)));
    }
    out
}

fn insert_route_block(text: &str, route: &RouteConfig) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = route_spans(&lines);
    let rendered = render_route_entry(route);
    insert_block_after_last(&mut lines, &spans, &rendered);
    join_lines(tidy_blanks(lines))
}

/// Add one `[[provider.route]]` block to this config text, returning the new text.
///
/// Inserted directly after the last existing `[[provider.route]]` block (or at the end of the file
/// when there are none) so hand-written routes, unrelated sections and comments survive byte for
/// byte. Only keys that differ from [`ProviderConfig::default`] are written, with `name` first.
pub fn route_add(text: &str, route: &RouteConfig) -> std::result::Result<String, String> {
    validate_route(route)
        .map_err(|why| format!("that route is not usable, so nothing was saved: {why}"))?;
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = route_spans(&lines);
    if let Some(existing) = spans
        .iter()
        .find(|s| s.name.as_deref() == Some(&route.name))
    {
        return Err(format!(
            "route `{}` is already declared at line {} — remove `{}` first, or edit that route",
            route.name,
            existing.start + 1,
            route.name
        ));
    }
    let out = insert_route_block(text, route);
    readback_route(&out, &route.name, |r| r == route)
}

/// Change the `[[provider.route]]` entry called `name` in place.
///
/// `change` is handed the route the file currently declares so keys a surface does not display are
/// never silently cleared. Only lines whose rendered value changed are rewritten: unchanged keys
/// keep their exact original bytes (including multi-line values and inline comments), cleared keys
/// leave the block, and new keys are written above any sub-table header so they stay part of the
/// entry (`#2052`). Renaming is refused because a rename is a remove and an add.
pub fn route_update(
    text: &str,
    name: &str,
    change: impl FnOnce(&mut RouteConfig),
) -> std::result::Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = route_spans(&lines);
    let Some(span) = spans.iter().find(|s| s.name.as_deref() == Some(name)) else {
        let known: Vec<&str> = spans.iter().filter_map(|s| s.name.as_deref()).collect();
        return Err(if known.is_empty() {
            format!("no `[[provider.route]]` entry for `{name}` in this file")
        } else {
            format!(
                "no `[[provider.route]]` entry for `{name}`; this file declares {}",
                known.join(", ")
            )
        });
    };
    let fragment = lines[span.start + 1..span.end].join("\n");
    let body = body_without_array_path(&fragment, "provider.route");
    let before: RouteConfig = entry_from_fragment(&body).map_err(|e| {
        format!(
            "the route `{name}` at line {} does not read as it stands, so nothing was saved: {e}",
            span.start + 1,
        )
    })?;
    let mut after = before.clone();
    change(&mut after);
    if after.name != name {
        return Err(format!(
            "an edit does not rename: `{name}` stays `{name}` — remove the route and add the new \
             name instead"
        ));
    }
    validate_route(&after)
        .map_err(|why| format!("that route is not usable, so nothing was saved: {why}"))?;
    splice_block_diff(
        &mut lines,
        span,
        &render_route_entry(&before),
        &render_route_entry(&after),
    );
    let out = join_lines(lines);
    readback_route(&out, name, |r| r == &after)
}

/// Remove the `[[provider.route]]` entry called `name`, taking any `#` comment lines attached
/// directly above it and one trailing blank line.
///
/// Leaves keys in other sections untouched; call [`route_detach_and_remove`] when references to
/// `name` should be cleared before removing the block.
pub fn route_remove(text: &str, name: &str) -> std::result::Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = route_spans(&lines);
    let Some(span) = spans.iter().find(|s| s.name.as_deref() == Some(name)) else {
        let known: Vec<&str> = spans.iter().filter_map(|s| s.name.as_deref()).collect();
        return Err(if known.is_empty() {
            format!("no `[[provider.route]]` entry for `{name}` in this file")
        } else {
            format!(
                "no `[[provider.route]]` entry for `{name}`; this file declares {}",
                known.join(", ")
            )
        });
    };
    remove_span_lines(&mut lines, span);
    readback_route_absent(&join_lines(tidy_blanks(lines)), name)
}

/// List the route names declared in this config text, for a chooser.
///
/// Includes `default` first when `[provider]` declares a connection, followed by each
/// `[[provider.route]]` name in file order.
pub fn route_names_in_text(text: &str) -> std::result::Result<Vec<String>, String> {
    let cfg = parse_text(text).map_err(|e| settings::one_line(&e.to_string()))?;
    let mut names = Vec::new();
    if cfg.provider.declares_connection() {
        names.push(DEFAULT_ROUTE.to_string());
    }
    names.extend(cfg.provider.route.into_iter().map(|r| r.name));
    Ok(names)
}

/// List every config key in `text` that names the route `name`.
///
/// Parses `text` and delegates to [`Config::route_references`] so the answer cannot disagree with
/// [`Config::validate_routes`].
pub fn route_references_in_text(
    text: &str,
    name: &str,
) -> std::result::Result<Vec<&'static str>, String> {
    let cfg = parse_text(text).map_err(|e| settings::one_line(&e.to_string()))?;
    Ok(cfg.route_references(name))
}

/// Detach `name` from every key that references it, then remove its `[[provider.route]]` block.
///
/// Removes `name` from list keys (`provider.fallback`, `flares.routes`) — commenting the key out
/// when the list would become empty, because an empty list is a load error — comments out any
/// single-value role key pointing at it, then removes the block. Returns the edited text and the
/// keys that were detached so a caller can report them.
pub fn route_detach_and_remove(
    text: &str,
    name: &str,
) -> std::result::Result<(String, Vec<&'static str>), String> {
    let cfg = parse_text(text).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            settings::one_line(&e.to_string())
        )
    })?;
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let spans = route_spans(&lines);
    if !spans.iter().any(|s| s.name.as_deref() == Some(name)) {
        let known: Vec<&str> = spans.iter().filter_map(|s| s.name.as_deref()).collect();
        return Err(if known.is_empty() {
            format!("no `[[provider.route]]` entry for `{name}` in this file")
        } else {
            format!(
                "no `[[provider.route]]` entry for `{name}`; this file declares {}",
                known.join(", ")
            )
        });
    }
    let detached = cfg.route_references(name);
    let mut edited = text.to_string();
    let render_list = |items: &[String]| -> String {
        let quoted: Vec<String> = items
            .iter()
            .map(|s| toml::Value::String(s.clone()).to_string())
            .collect();
        format!("[{}]", quoted.join(", "))
    };
    for &path in &detached {
        match path {
            "provider.fallback" => {
                let remaining: Vec<String> = cfg
                    .provider
                    .fallback
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .filter(|r| r.trim() != name)
                    .cloned()
                    .collect();
                if remaining.is_empty() {
                    edited = toml_comment_out(&edited, "provider", "fallback");
                } else {
                    edited =
                        toml_set_value(&edited, "provider", "fallback", &render_list(&remaining));
                }
            }
            "flares.routes" => {
                let remaining: Vec<String> = cfg
                    .flares
                    .routes
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .filter(|r| r.trim() != name)
                    .cloned()
                    .collect();
                if remaining.is_empty() {
                    edited = toml_comment_out(&edited, "flares", "routes");
                } else {
                    edited = toml_set_value(&edited, "flares", "routes", &render_list(&remaining));
                }
            }
            other => {
                // `#3139`: `rsplit_once`, because a `[provider.roles]` entry is
                // `provider.roles.<role>` — two dots — and `split_once('.')` read that as section
                // `provider`, key `roles.approver`, which is neither a header nor a key in the
                // file. The split is from the right, so a one-dot path (`provider.aux`,
                // `vision.route`) is unchanged.
                if let Some((section, key)) = other.rsplit_once('.') {
                    edited = toml_comment_out(&edited, section, key);
                }
            }
        }
    }
    let out = route_remove(&edited, name)?;
    let checked = parse_text(&out).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            settings::one_line(&e.to_string())
        )
    })?;
    let leftover = checked.route_references(name);
    if !leftover.is_empty() {
        return Err(format!(
            "route `{name}` is still referenced by {}; nothing was saved",
            leftover.join(", ")
        ));
    }
    Ok((out, detached))
}

fn readback_route(
    text: &str,
    name: &str,
    ok: impl Fn(&RouteConfig) -> bool,
) -> std::result::Result<String, String> {
    let cfg = parse_text(text).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            settings::one_line(&e.to_string())
        )
    })?;
    match cfg.provider.route.iter().find(|r| r.name == name) {
        Some(route) if ok(route) => Ok(text.to_string()),
        Some(_) => {
            Err("the file would not read that route back as written; nothing was saved".into())
        }
        None => Err(format!(
            "the edit lost route `{name}` on the way back in; nothing was saved"
        )),
    }
}

fn readback_route_absent(text: &str, name: &str) -> std::result::Result<String, String> {
    let cfg = parse_text(text).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            settings::one_line(&e.to_string())
        )
    })?;
    if cfg.provider.route.iter().any(|r| r.name == name) {
        return Err(format!(
            "route `{name}` survived the removal; nothing was saved"
        ));
    }
    Ok(text.to_string())
}

/// Replace the line for `[section] key` with `replacement`, or insert one after the section header.
///
/// The one traversal both a value and a comment go through, so "where a key's line goes" is decided
/// once: a commented `# key = …` in that section is the line to replace, and a section with neither
/// gets the line directly under its header.
fn place_line(text: &str, section: &str, key: &str, replacement: &str) -> String {
    let quoted = replacement.to_string();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let inside = multiline_lines(&lines);
    let mut in_section = false;
    let mut header_at: Option<usize> = None;
    let mut commented_at: Option<usize> = None;
    let mut i = 0;
    while i < lines.len() {
        if inside[i] {
            // Inside a `"""`/`'''` block: its lines are the value, so a `[header]` or a `key =`
            // there neither ends the section nor is one to replace (`#2181`).
            i += 1;
            continue;
        }
        let trimmed = lines[i].trim();
        if let Some(state) = header_state(trimmed, section) {
            in_section = state;
            if in_section && header_at.is_none() {
                header_at = Some(i);
            }
            i += 1;
            continue;
        }
        if !in_section {
            i += 1;
            continue;
        }
        if key_value(trimmed).is_some_and(|(k, _)| k == key) {
            let end = value_end(&lines, i);
            lines.splice(i..end, [quoted]);
            return join_lines(lines);
        } else if key_value(trimmed).is_some() {
            // `#2627`: a value that runs past this line — a multiline array, a `"""` block — has
            // continuation lines that `header_state` and `key_value` read as keys and headers: a
            // `# key = …` comment *inside* the array looked like a commented default and a nested
            // `[...]` element ended the section. Step over the whole value.
            i = value_end(&lines, i).max(i + 1);
            continue;
        } else if let Some(rest) = trimmed.strip_prefix('#') {
            // `# key = "default"` is how the starter documents an optional key.
            if key_value(rest.trim()).is_some_and(|(k, _)| k == key) && commented_at.is_none() {
                commented_at = Some(i);
            }
        }
        i += 1;
    }
    match (header_at, commented_at) {
        (_, Some(i)) => lines[i] = quoted,
        (Some(i), None) => lines.insert(i + 1, quoted),
        (None, None) => {
            lines.push(String::new());
            lines.push(format!("[{section}]"));
            lines.push(quoted);
        }
    }
    join_lines(lines)
}

/// Insert `# key =` under `[section]`, which is how a shipped file says "this key exists and is not
/// in use" for a key whose off state has no spelling (a number, a colour, an explicit boolean).
///
/// The companion to [`toml_set_value`], and deliberately not a call to it with a `#` in the key:
/// this line is *inert*, and a migration that wrote it as a value would be imposing something.
pub fn comment_in_text(text: &str, section: &str, key: &str) -> String {
    place_line(text, section, key, &format!("# {key} ="))
}

/// Write `config_version = N` into this TOML text, at the top, where the generated file puts it.
///
/// Top-level because it describes the file and must survive a section being renamed, and replacing
/// the existing line rather than appending keeps it at the top of a file that already has one.
pub fn stamp_version(text: &str, version: u32) -> std::result::Result<String, String> {
    let line = format!("config_version = {version}");
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let inside = multiline_lines(&lines);
    // The stamp is top-level metadata, so only a top-level line may be replaced: a line that
    // merely starts with `config_version` inside a `"""`/`'''` block or under the first table is
    // somebody else's text, and rewriting it corrupted the string and left the file unstamped
    // (`#2329`).
    let first_table = next_table_line(&lines, &inside, 0).unwrap_or(lines.len());
    let existing = (0..first_table).find(|&i| {
        !inside[i]
            && lines[i]
                .trim_start()
                .strip_prefix("config_version")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
    });
    if let Some(at) = existing {
        lines[at] = line;
    } else {
        // Under the header comments and above the first table: TOML wants top-level scalars before
        // the first `[section]`, and the header comment is the file's own front page. The spacing
        // is normalised to what `config init` writes — no blank line above the stamp, one below —
        // so a migrated file and a fresh one cannot be told apart by looking at them.
        let mut insert_at = 0;
        while insert_at < first_table
            && (lines[insert_at].trim_start().starts_with('#')
                || lines[insert_at].trim().is_empty())
        {
            insert_at += 1;
        }
        lines.insert(insert_at, String::new());
        lines.insert(insert_at, line);
        while insert_at > 0 && lines[insert_at - 1].trim().is_empty() {
            lines.remove(insert_at - 1);
            insert_at -= 1;
        }
    }
    let out = join_lines(lines);
    // Proved, like every other write here: a file that does not parse afterwards is not written.
    parse_text(&out).map_err(|e| format!("stamping the version would not load: {e}"))?;
    Ok(out)
}

/// Comment `[section] key = …` out of this TOML text, so the file falls back to the default.
///
/// Commented, not deleted: the neighbours of that line explain the key, and a person who unsets
/// `web.port` should still be able to see what it is called. A key that is not there at all is
/// left alone — unsetting what is already unset is not an error.
pub fn toml_comment_out(text: &str, section: &str, key: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let inside = multiline_lines(&lines);
    let mut in_section = false;
    let mut i = 0;
    while i < lines.len() {
        if inside[i] {
            // Inside a `"""`/`'''` block: the line is the string, not a key, a header or a
            // comment, and commenting it would break the block (`#2181`).
            i += 1;
            continue;
        }
        let trimmed = lines[i].trim();
        if let Some(state) = header_state(trimmed, section) {
            in_section = state;
            i += 1;
            continue;
        }
        if !in_section || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if key_value(trimmed).is_some_and(|(k, _)| k == key) {
            // The key's whole value is commented out — a `"""`/`'''` block included, which
            // `bracket_depth` alone could not see (`#2181`).
            let end = value_end(&lines, i);
            for line in &mut lines[i..end] {
                let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                let commented = format!("{indent}# {}", line.trim());
                *line = commented;
            }
            return join_lines(lines);
        }
        if key_value(trimmed).is_some() {
            // `#2627`: step over this value's continuation lines — a nested `[...]` element read as
            // a header would drop `in_section`, and the keys below it would be missed.
            i = value_end(&lines, i).max(i + 1);
            continue;
        }
        i += 1;
    }
    join_lines(lines)
}

/// What a line is, as far as the line editor is concerned.
///
/// Three answers rather than `Option<&str>` because `[[provider.route]]` is neither "a section"
/// nor "not a header": it *ends* the section above it, and none of that section's keys may be
/// edited inside it. A route flattens a provider config, so it carries the same key names as
/// `[provider]` — read as part of the section, `config unset provider.timeout_secs` commented out
/// the route's key, saved, and reported success (#535).
pub(crate) enum Header<'a> {
    /// `[section]` — the current section becomes this name.
    Section(&'a str),
    /// `[[a.b]]` — one element of an array of tables. It ends the current section.
    Array,
    /// Not a header at all.
    Other,
}

/// `[section]` → `section`; `[[table]]` → an array header; anything else is not a header. `[a.b]`
/// is its own name, not `a`.
///
/// A header may carry a trailing comment (`[tools] # sandbox`), and `#1930` fixed the same rule in
/// [`header_path`]: the name ends at the closing `]`, and only whitespace or a `#` comment may
/// follow it. Requiring the `]` at end-of-line made `header_state` answer `None`, so an edit in the
/// section above bled past the header and `place_line` appended a second `[tools]` (`#2053`).
pub(crate) fn classify(trimmed: &str) -> Header<'_> {
    if trimmed.starts_with("[[") {
        return Header::Array;
    }
    let Some(rest) = trimmed.strip_prefix('[') else {
        return Header::Other;
    };
    let Some(end) = rest.find(']') else {
        return Header::Other;
    };
    let name = rest[..end].trim();
    let after = rest[end + 1..].trim_start();
    if !after.is_empty() && !after.starts_with('#') {
        return Header::Other;
    }
    // `#2786`: `[ provider ]` and `[tools ]` are valid TOML 1.0 headers, and the name is trimmed
    // above rather than refused below. `name.trim() != name` sent them to `Header::Other`, so
    // `header_state` answered `None`, `toml_value` found nothing, `toml_comment_out` left the key
    // active and `place_line` appended a duplicate `[provider]` at EOF — unparseable TOML. The
    // bracket check is the one that has to stay: `[[a]]` is an array header, not a section.
    if name.contains(['[', ']']) || name.is_empty() {
        return Header::Other;
    }
    Header::Section(name)
}

/// If this line is a table header, whether it starts `section`.
///
/// `Some(false)` for `[[a.b]]`: the walkers below are looking for one section's keys, and an array
/// element is the end of whatever came before it. `None` means the line is not a header, so the
/// caller should read it as content.
pub(crate) fn header_state(trimmed: &str, section: &str) -> Option<bool> {
    match classify(trimmed) {
        Header::Section(name) => Some(name == section),
        Header::Array => Some(false),
        Header::Other => None,
    }
}

/// `key = value` → (`key`, unquoted value). Anything without an `=` or with an empty key is
/// not a key/value line.
pub(crate) fn key_value(trimmed: &str) -> Option<(&str, String)> {
    let (k, v) = trimmed.split_once('=')?;
    let k = k.trim();
    if k.is_empty() || k.contains([' ', '"', '\\']) {
        return None;
    }
    // `#2787`: the value's trailing `#` comment goes first, and only outside quotes. Cutting it
    // after unquoting ate everything from the first `"` inside a comment to the end — and a value
    // that is `"a" # "b"` came back as `a" # "b`. The doc's promise is the *unquoted* value, so a
    // literal `'...'` string is unquoted too, and without the escape pass a basic string needs.
    let v = strip_trailing_comment(v.trim()).trim();
    let unquoted = if let Some(inner) = v.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        inner.replace("\\\"", "\"").replace("\\\\", "\\")
    } else if let Some(inner) = v.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        // A TOML literal string: no escapes at all, which is what makes `'C:\path'` one value.
        inner.to_string()
    } else {
        v.to_string()
    };
    Some((k, unquoted))
}

/// `v` cut before a trailing `#` comment, and only when that `#` is outside quotes (`#2787`).
///
/// A `#` inside a string is part of the value — `model = "a#b"` names a model with a hash in it,
/// and `[tools] # sandbox` is a comment on a header. The quote walk is what tells the two apart;
/// `None` and no `#` both mean the whole value stands.
fn strip_trailing_comment(v: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (at, ch) in v.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, ch) {
            (Some('"'), '\\') => escaped = true,
            (Some(q), c) if q == c => quote = None,
            (None, '"') | (None, '\'') => quote = Some(ch),
            (None, '#') => return &v[..at],
            _ => {}
        }
    }
    v
}

fn join_lines(lines: Vec<String>) -> String {
    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Write config text back with the same permissions as the starter (`0600`) — the file can
/// carry `api_key`, and a config people paste into bug reports should still be readable only
/// by them.
///
/// `#2425`: every config write in the product goes through here, and it used to leave nothing
/// behind — the `ollama-cloud` route's model changed with no log line and no `.bak`. This is the
/// one place that can say what changed, so it does: one `info` line per changed key, `old -> new`,
/// with **secrets never printed** (a key whose name says secret reports only that it changed). A
/// `.bak` is written beside the file the first time a write changes anything, so a change made by
/// `config set`, a migration or the app itself is recoverable rather than forensically invisible.
///
/// The backup is best effort and never fails the write: a config that will not save because a
/// backup could not be made is the wrong trade.
pub fn save_config_text(path: &Path, text: &str) -> Result<()> {
    let before = std::fs::read_to_string(path).unwrap_or_default();
    let changes = config_changes(&before, text);
    if !changes.is_empty() {
        // Keep the file as it was on *every* changing write, stamped so a rotation does not erase
        // the previous one. `#2425` asked for a backup per write and this used to keep only the
        // first divergence — a later write was unrecoverable, and after an api_key rotation the
        // stale backup still held the old secret (audit of `#2425`). A migration's own deliberate
        // `<config>.bak` (`#408`) lives beside these and is untouched.
        if path.exists() {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let backup = path.with_extension(format!("toml.bak-config-write.{stamp}"));
            let _ = std::fs::copy(path, &backup);
        }
    }
    let written = write_private(path, text);
    match &written {
        Ok(()) => {
            for (key, old, new) in &changes {
                tracing::info!(
                    path = %path.display(),
                    key = %key,
                    from = %old,
                    to = %new,
                    "config write: {key}: {old} -> {new}"
                );
            }
            if changes.is_empty() {
                tracing::debug!(path = %path.display(), "config write: no key changed");
            }
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "config write failed");
        }
    }
    written
}

/// Whether a config key's name says its value is a secret (`#2425`): the one thing a config-write
/// log line must never print. [`is_secret_key`] is the module's one answer to that question —
/// `_env` names, counts and `[generation.music] key` are not secrets, and this must not disagree.
fn secret_to_log(key: &str) -> bool {
    is_secret_key(key.rsplit('.').next().unwrap_or(key))
}

/// The keys whose value differs between `before` and `after` (`#2425`), as `(key, old, new)`.
///
/// Parsed as TOML, not diffed line by line: `[[provider.route]]` is an *array* of tables, so a
/// line-based map turned every route's `model` into the same key `[provider.route].model` and only
/// the last one survived — the very change `#2425` was filed about (ollama-cloud `:1017` → `:1214`)
/// was invisible unless that route happened to be last, and the line could never name the route
/// (audit of `#2425`). An array of tables is keyed by its `name`, so each route is its own path.
///
/// A text that does not parse — a half-written file mid-migration — falls back to the line map, so
/// a broken write still reports what it can instead of reporting nothing.
///
/// A value that is itself a table or array reports `[changed]`: an inline table such as
/// `extra_body = { headers = { Authorization = "Bearer …" } }` is not a secret *by name* and used
/// to print its first eighty characters into the journal. A secret by name reports `[changed]`
/// too, and every remaining value is passed through [`redact_url`] so a query-string key or
/// `user:pass@` in a `base_url` is never journaled.
fn config_changes(before: &str, after: &str) -> Vec<(String, String, String)> {
    fn flatten(
        value: &toml::Value,
        path: String,
        out: &mut std::collections::BTreeMap<String, String>,
    ) {
        match value {
            toml::Value::Table(table) => {
                for (key, value) in table {
                    let path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    flatten(value, path, out);
                }
            }
            // An array of tables is keyed by its `name` when it has one (`[[provider.route]]`),
            // else by index, so two routes never collide.
            toml::Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    let slot = match item.get("name").and_then(|n| n.as_str()) {
                        Some(name) => format!("{path}[{name}]"),
                        None => format!("{path}[{i}]"),
                    };
                    flatten(item, slot, out);
                }
            }
            other => {
                out.insert(path, scalar_text(other));
            }
        }
    }
    fn scalar_text(value: &toml::Value) -> String {
        match value {
            toml::Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    }
    fn map(text: &str) -> std::collections::BTreeMap<String, String> {
        let mut out = std::collections::BTreeMap::new();
        if let Ok(value) = toml::from_str::<toml::Value>(text) {
            flatten(&value, String::new(), &mut out);
            return out;
        }
        // Not valid TOML: a line map is all that can be read out of it.
        let mut section = String::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some(name) = trimmed
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                section = name.to_string();
                continue;
            }
            let Some((key, value)) = key_value(trimmed) else {
                continue;
            };
            let path = if section.is_empty() {
                key.to_string()
            } else {
                format!("{section}.{key}")
            };
            out.insert(path, value);
        }
        out
    }
    let old = map(before);
    let new = map(after);
    let mut changes = Vec::new();
    for (key, value) in &new {
        match old.get(key) {
            Some(was) if was == value => {}
            Some(was) => {
                changes.push((key.clone(), shown_value(key, was), shown_value(key, value)))
            }
            None => changes.push((key.clone(), "(unset)".to_string(), shown_value(key, value))),
        }
    }
    for (key, was) in &old {
        if !new.contains_key(key) {
            changes.push((key.clone(), shown_value(key, was), "(unset)".to_string()));
        }
    }
    changes.sort();
    changes
}

/// One value as a log line may show it (`#2425`): a secret is `[changed]`, a URL is passed through
/// [`redact_url`], and a long value is clipped.
///
/// Redaction by key name alone was not enough (audit of `#2425`): `base_url = "https://gw/v1?apikey=…"`
/// is not a secret by name, and `user:pass@host` in an endpoint had nowhere to hide.
fn shown_value(key: &str, value: &str) -> String {
    if secret_to_log(key) {
        return "[changed]".to_string();
    }
    // A table or array value is a whole structure; its shape is what changed, not its spelling.
    if value.starts_with('{') || value.starts_with('[') {
        return "[changed]".to_string();
    }
    let value = redact_url(value).unwrap_or_else(|| value.to_string());
    if value.chars().count() > 80 {
        return format!("{}…", value.chars().take(77).collect::<String>());
    }
    value
}

/// Set (or, with `None`, comment out) one key in this config text, and prove the result loads —
/// returning the text to save and the config it loads as. Nothing is written here (`#1008`).
///
/// This is the one shape of a settings write. Three surfaces had their own: `config set` proved a
/// staged copy, `/set` did the same through a helper, and the dashboard saved first and put the old
/// file back when the load failed (`#998`). The dashboard's version could not do better, because a
/// profile's overlay cannot be proved from a copy of itself — hence [`Config::load_with_text`].
/// "Prove, then save" cannot go stale, and a caller cannot skip the proof: there is no other way
/// through this function.
pub fn set_and_prove(
    text: &str,
    key: &str,
    value: Option<&toml::Value>,
    prove: impl FnOnce(&str) -> Result<Config>,
) -> std::result::Result<(String, Config), String> {
    let edited = match value {
        Some(value) => settings::set_in_text(text, key, value)?,
        None => settings::unset_in_text(text, key)?,
    };
    let proved =
        prove(&edited).map_err(|e| format!("that would not load, so nothing was saved: {e}"))?;
    Ok((edited, proved))
}

/// Parse config text exactly as the loader would. A writer uses this to prove what it is
/// about to save is loadable *before* it replaces the user's file.
///
/// `#2040`: "exactly as the loader" is the whole promise, so every check [`Config::load_layers`]
/// runs is run here, in the same order. It used to run `hooks::validate` alone, which let
/// `route_remove` delete a route still named in `provider.fallback`: the edit parsed, was written,
/// and the *next* start refused the file the writer had just proved.
///
/// `#2054`: the loader substitutes `${VAR}` *before* it validates, so this does too — with the
/// same lookup (the process environment over the `.env` chain, where an empty value is a gap).
/// Without it, every config that keeps a secret in `.env` failed to prove an edit it had just
/// made, while a `${MISSING}` in an unchecked field proved fine here and refused the next start.
///
/// `#2784`: the loader also runs [`Config::apply_env`] — `ECLIPSE_BASE_URL`, `ECLIPSE_MODEL`,
/// `ECLIPSE_API_KEY` and an `api_key_env` resolved from the environment — *before* it validates,
/// and this did not. A writer could therefore prove and save a config that the next start refused:
/// `base_url` from the environment pointing somewhere the routes do not accept, or a `model` the
/// file leaves empty and `ECLIPSE_MODEL` fills. The override runs on a **clone**, because the
/// returned `Config` is compared field by field against the un-expanded entry by
/// [`readback_route`] and [`readback_mcp`] — expanding `api_key` there would make a route with
/// `api_key_env` read back unequal to itself and refuse every save on it.
pub fn parse_text(text: &str) -> Result<Config> {
    // The loader takes the profile name from `ECLIPSE_PROFILE` when no argument names one, and the
    // `.env` chain follows that name — so a profile's own secret resolves here too.
    let dotenv = Dotenv::load(&process_env, env_profile(&process_env).as_deref())?;
    let lookup = |key: &str| {
        process_env(key).or_else(|| {
            dotenv
                .values
                .get(key)
                .filter(|value| !value.is_empty())
                .cloned()
        })
    };
    let mut parsed: toml::Value =
        toml::from_str(text).map_err(|e| Error::Config(format!("invalid config: {e}")))?;
    crate::interpolate::in_value(&mut parsed, Path::new("<text>"), &lookup)?;
    let cfg: Config = parsed
        .try_into()
        .map_err(|e: toml::de::Error| Error::Config(format!("invalid config: {e}")))?;
    // The checks below read the config the *loader* would build, environment overrides and all.
    let mut effective = cfg.clone();
    effective.apply_env(&lookup);
    effective.validate_routes()?;
    effective.memory.validate()?;
    effective.context.validate()?;
    effective.audio.validate()?;
    effective.generation.validate()?;
    effective.tools.validate()?;
    effective.lsp.validate()?;
    effective.validate_bots()?;
    crate::hooks::validate(&cfg.hooks)
        .map_err(|e| Error::Config(format!("invalid config: {e}")))?;
    Ok(cfg)
}

/// An advisory lock beside a `.env`, held for the whole read-edit-rename a save performs.
///
/// Two surfaces write this file by reading it, editing the text in memory and renaming the result
/// over it: this library (`setup`, `config set`) and, through the dashboard, a second process. With
/// no lock the later writer publishes the snapshot it read *before* the other one landed, so a
/// freshly rotated key, or one added in another terminal, disappears with no error anywhere
/// (`#1559`).
///
/// The lock is beside the target, not on it, because [`write_private`] renames a new inode over the
/// path: a lock on the old inode would protect a file nobody is looking at any more. The kernel
/// drops it when the handle closes, so a save that is killed leaves nothing holding the file.
fn lock_beside(path: &Path) -> Result<std::fs::File> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lock = dir.join(format!(".{name}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock)
        .map_err(|e| Error::Config(format!("{}: {e}, so nothing was written", lock.display())))?;
    lock_exclusive(&file)
        .map_err(|e| Error::Config(format!("{}: {e}, so nothing was written", lock.display())))?;
    Ok(file)
}

#[cfg(unix)]
fn lock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: the fd belongs to this live `File` and the call takes no pointer; the lock lives as
    // long as the file description does.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn lock_exclusive(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

/// Set `KEY=value` in a `.env`, creating it `0600` if it does not exist. An existing line for
/// that key is replaced; every other line, comment included, is kept. Values are written raw:
/// a `.env` is not TOML and the loader takes the rest of the line as the value.
pub fn save_dotenv_var(path: &Path, key: &str, value: &str) -> Result<()> {
    // Held to the last line of the function: the read below is only a snapshot, and a save that
    // publishes it without the lock can drop whatever another writer landed in between (`#1559`).
    let _lock = lock_beside(path)?;
    // A line break is not part of a value: it would write a second line into the file, and in a
    // `.env` a stray line is another secret (`#538`).
    if key.contains(['\n', '\r']) || value.contains(['\n', '\r']) {
        return Err(Error::Config(format!(
            "{key:?} cannot be written to {}: a line break in a key or a value would make a second \
             assignment",
            path.display()
        )));
    }
    // A read error is not an empty file. `unwrap_or_default()` collapsed `EACCES`, `EIO` and invalid
    // UTF-8 into "", and the write that followed replaced `.env` with one line — taking every other
    // secret in it with the read error (`#538`).
    let existing = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| {
            Error::Config(format!(
                "{}: not valid UTF-8, so nothing was written — repair or remove it by hand",
                path.display()
            ))
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(Error::Config(format!(
                "{}: {e}, so nothing was written — whatever else is in it is untouched",
                path.display()
            )))
        }
    };
    let line = format!("{key}={value}");
    let mut out = String::new();
    let mut replaced = false;
    for l in existing.lines() {
        // `#2788`: the line is identified the way `crate::dotenv` *reads* it — `export KEY=v` and
        // `KEY = v` are both an assignment to `key` there, and only `KEY=` matched here. A save
        // that missed them appended a second line and proved itself by last-one-wins, leaving the
        // old secret on disk in `.env`. Same `strip_export`, same `trim`, so the two cannot
        // disagree about which line is which key.
        let is_key = crate::dotenv::strip_export(l.trim_start())
            .split_once('=')
            .map(|(k, _)| k.trim() == key)
            .unwrap_or(false);
        if is_key {
            out.push_str(&line);
            out.push('\n');
            replaced = true;
        } else {
            out.push_str(l);
            out.push('\n');
        }
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&line);
        out.push('\n');
    }
    // `#1420`: prove the rendered line reads back as this value *before* it replaces anything.
    // This check used to run only after `write_private`, so a value the loader reads differently —
    // `a #b` loses the tail to a comment, `"x"` loses its quotes — had already overwritten `.env`
    // and taken the old secret with it by the time the error was reported. "Prove, then save" is
    // the rule the settings writers already follow (`set_and_prove`); a `.env` gets it too.
    let proof = crate::dotenv::parse(&out)
        .map_err(|e| Error::Config(format!("{}: {e}, so nothing was written", path.display())))?
        .into_iter()
        .rfind(|a| a.key == key)
        .map(|a| a.value);
    match proof {
        Some(got) if got == value => {}
        Some(_) => {
            // `#1558`: this used to print the value and its read-back, which is a secret in a
            // terminal, a dashboard pane and any bug report pasted from either. The key names the
            // failure; what the value *is* never leaves here.
            return Err(Error::Config(format!(
                "{key} would not read back as the value given, so nothing was written and {} is as \
                 it was. A `.env` value cannot be written raw when it holds an inline `#` or starts \
                 with a quote; the value itself is not repeated here because it is a secret",
                path.display()
            )));
        }
        None => {
            return Err(Error::Config(format!(
                "{key} would not be visible to the loader, so nothing was written and {} is as it \
                 was",
                path.display()
            )))
        }
    }
    write_private(path, &out)?;
    // And prove the file, not just the string: a write that landed short is the one failure the
    // proof above cannot see, and it is a secret-shaped failure.
    let back = crate::dotenv::load(path)
        .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?
        .into_iter()
        .rfind(|a| a.key == key)
        .map(|a| a.value);
    match back {
        Some(got) if got == value => Ok(()),
        Some(_) => Err(Error::Config(format!(
            "{}: {key} was written but does not read back as the value given; the rest of the file \
             is intact, so fix that line by hand. The value is not repeated here because it is a \
             secret",
            path.display()
        ))),
        None => Err(Error::Config(format!(
            "{}: {key} was written but the loader does not see it",
            path.display()
        ))),
    }
}

/// The value of `KEY` in a `.env` file, if it has one.
///
/// Answered by the loader that reads the file for real (`crate::dotenv`), so `export`, quotes and a
/// repeated key mean here exactly what they mean there: last one wins, as in the loader, and an empty
/// value is absence, as `#295` says everywhere else. The old reader took the first duplicate, kept
/// the quotes and answered `Some("")` for `KEY=` — three ways to disagree with the run it was
/// describing (`#538`).
pub fn dotenv_var(path: &Path, key: &str) -> Option<String> {
    crate::dotenv::load(path)
        .ok()?
        .into_iter()
        .rfind(|a| a.key == key)
        .map(|a| a.value)
        .filter(|value| !value.is_empty())
}

/// Write a file that only its owner may read: created `0600` on Unix, and replaced in place
/// rather than appended to.
pub(crate) fn write_private(path: &Path, text: &str) -> Result<()> {
    // `#408`: this truncated the file before writing it, so a crash, a full disk or a `kill -9`
    // between the two left a zero-length `config.toml` — which loads as *defaults*, so every
    // `provider.*` value silently vanished. Write beside and rename instead; `0600` is set on the
    // temporary file, so there is no window where the secrets are readable by anyone else.
    crate::atomic::write_file_atomically(path, text).map_err(|e| Error::io_write(path, e))
}

#[test]
fn writing_the_empty_value_proves_itself_by_reading_back_as_unset() {
    // The rule from #295: an empty value *is* absence. So `key = ""` has to be writable, and it has
    // to verify — which it could not while `set_in_text` demanded the value come back as `""`. The
    // 0.9.0-shaped file (every key commented) exposed it: a migration adding 78 keys hit the first
    // empty-string key and refused the whole file.
    let text = starter_config().unwrap();
    let without = settings::unset_in_text(&text, "agent.output_schema").expect("known key");
    assert_eq!(
        Config::from_toml_str(&without).unwrap().agent.output_schema,
        None
    );
    let back = settings::set_in_text(
        &without,
        "agent.output_schema",
        &toml::Value::String(String::new()),
    )
    .expect("an empty value can be written");
    assert!(back.contains("output_schema = \"\""), "{back}");
    assert_eq!(
        Config::from_toml_str(&back).unwrap().agent.output_schema,
        None,
        "and it reads as unset, which is what it means"
    );
    assert_eq!(
        toml_value(&back, "agent", "output_schema"),
        Some(String::new()),
        "the line is there; what it holds is nothing"
    );
}

#[cfg(test)]
mod tests {
    /// `#1639` decision 2: a durable-state name in `[tools] compose` is **dropped and reported**,
    /// never honoured and never fatal. The file loads, the rest of the list stands, and the
    /// sentence says why the name was ignored — the tree must not brick a config over one line.
    #[test]
    fn a_durable_name_in_compose_loads_and_grants_nothing() {
        let cfg = parse_text(
            "config_version = 25\n\
             [tools]\n\
             compose = [\"read_file\", \"skill_manage\", \"patch\", \"red_file\"]\n",
        )
        .expect("a bad compose line must not fail the file");
        let (granted, dropped) = crate::tools_compose::Compose::resolve(&cfg.tools.compose);
        assert_eq!(
            granted.names(),
            ["read_file".to_string(), "patch".to_string()],
            "the rest of the list stands"
        );
        assert_eq!(dropped.len(), 2);
        assert!(dropped
            .iter()
            .any(|d| d.name == "skill_manage" && d.why.contains("durable state")));
        assert!(dropped
            .iter()
            .any(|d| d.name == "red_file" && d.why.contains("nothing in this build")));
    }

    /// The default is the safe set, and `compose = []` means "this script may compute, not
    /// compose" — an explicit off, not "revert to the default".
    #[test]
    fn an_empty_compose_grants_nothing_and_an_absent_one_grants_the_safe_set() {
        assert_eq!(
            Config::default().tools.compose,
            crate::tools_compose::default_compose()
        );
        let cfg = parse_text("config_version = 25\n[tools]\ncompose = []\n").unwrap();
        assert!(cfg.tools.compose.is_empty());
        let (granted, dropped) = crate::tools_compose::Compose::resolve(&cfg.tools.compose);
        assert!(granted.names().is_empty());
        assert!(dropped.is_empty());
    }

    /// An audio lane is a route like `aux` is, but a picker row is an offer to pin a *turn*
    /// there, and a transcribe or speak endpoint cannot answer one. It leaves the picker; a route
    /// that chats as well as transcribes stays, because that is a chat route with a second job.
    #[test]
    fn a_route_only_an_audio_lane_uses_is_not_a_chat_model() {
        let mut cfg = Config::default();
        let route = |name: &str| RouteConfig {
            name: name.to_string(),
            max_parallel: None,
            group: None,
            config: ProviderConfig::default(),
        };
        cfg.provider.route = vec![route("voice"), route("both"), route("chat")];
        cfg.provider.fallback = Some(vec!["chat".into()]);
        cfg.audio.transcribe = "voice".into();
        cfg.audio.speak = "both".into();
        cfg.provider.judge = Some("both".into());
        let pickable = cfg.pickable_routes_outside_chain();
        assert!(
            !pickable.contains(&"voice".to_string()),
            "an audio-only lane is not offered as a chat model: {pickable:?}"
        );
        assert!(
            pickable.contains(&"both".to_string()),
            "a route that is also a judge is a chat route: {pickable:?}"
        );
        assert!(
            !pickable.contains(&"chat".to_string()),
            "the chain is not off-chain"
        );
    }

    /// `#3141`: the same rule for `[provider.roles]`. A route a media lane uses *and* a role names
    /// is two things, and the second is a chat route — leaving the table out hid it from `/model`
    /// and the dashboard picker, which is what `media_only_route`'s doc comment promised not to do.
    #[test]
    fn a_route_a_role_in_the_table_names_is_not_media_only() {
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://api.example.com/v1"
model = "m"
fallback = ["chat"]

[provider.roles]
delegate = "shared"

[audio]
transcribe = "shared"

[[provider.route]]
name = "chat"
base_url = "https://api.example.com/v1"
model = "m"

[[provider.route]]
name = "shared"
base_url = "https://api.example.com/v1"
model = "m"
"#,
        )
        .unwrap();
        let pickable = cfg.pickable_routes_outside_chain();
        assert!(
            pickable.contains(&"shared".to_string()),
            "a route [provider.roles] names is a chat route too, so the picker offers it: {pickable:?}"
        );
        // And an audio-only lane nothing else names still leaves the picker.
        let whisper_only = Config::from_toml_str(
            r#"
[provider]
base_url = "https://api.example.com/v1"
model = "m"
fallback = ["chat"]

[audio]
transcribe = "whisper"

[[provider.route]]
name = "chat"
base_url = "https://api.example.com/v1"
model = "m"

[[provider.route]]
name = "whisper"
base_url = "https://api.example.com/v1"
model = "whisper"
"#,
        )
        .unwrap();
        assert!(
            !whisper_only
                .pickable_routes_outside_chain()
                .contains(&"whisper".to_string()),
            "an endpoint that only transcribes cannot answer a turn"
        );
    }

    /// `#3138`: a route named only in `[provider.roles]` reaches real requests, so `doctor` must
    /// not report it as never reached and advise adding it to `fallback` — which would send
    /// ordinary turns to a housekeeping route.
    #[test]
    fn a_route_named_only_in_the_roles_table_is_not_reported_as_unreached() {
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://api.example.com/v1"
model = "m"
fallback = ["default"]

[provider.roles]
approver = "cheap"

[[provider.route]]
name = "cheap"
base_url = "https://api.example.com/v1"
model = "small"
"#,
        )
        .unwrap();
        assert!(
            cfg.routes_outside_chain().is_empty(),
            "the roles table reaches `cheap`, so there is nothing to report: {:?}",
            cfg.routes_outside_chain()
        );
        // A route nothing names is still reported: the table did not silence the finding.
        let unreached = Config::from_toml_str(
            r#"
[provider]
base_url = "https://api.example.com/v1"
model = "m"
fallback = ["default"]

[provider.roles]
approver = "cheap"

[[provider.route]]
name = "cheap"
base_url = "https://api.example.com/v1"
model = "small"

[[provider.route]]
name = "spare"
base_url = "https://api.example.com/v1"
model = "spare"
"#,
        )
        .unwrap();
        assert_eq!(
            unreached.routes_outside_chain(),
            vec!["spare".to_string()],
            "only the route nothing reaches"
        );
    }

    /// `#3142`: `chain()` resolves `[provider.roles]` before `aux`, so a config that sets all three
    /// housekeeping roles in that table leaves `aux` dead weight — and `aux_is_shadowed` answered
    /// `None` because it only looked at the three top-level keys.
    #[test]
    fn aux_is_shadowed_when_the_roles_table_names_all_three_housekeeping_roles() {
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://api.example.com/v1"
model = "m"
aux = "cheap"
fallback = ["default"]

[provider.roles]
approver = "big"
title = "big"
judgement = "big"

[[provider.route]]
name = "cheap"
base_url = "https://api.example.com/v1"
model = "small"

[[provider.route]]
name = "big"
base_url = "https://api.example.com/v1"
model = "large"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.aux_is_shadowed(),
            Some("cheap"),
            "every job that falls back to aux names a route of its own"
        );
        // One role missing and `aux` still answers it, so the key is not dead weight.
        let partial = Config::from_toml_str(
            r#"
[provider]
base_url = "https://api.example.com/v1"
model = "m"
aux = "cheap"
fallback = ["default"]

[provider.roles]
approver = "big"
judgement = "big"

[[provider.route]]
name = "cheap"
base_url = "https://api.example.com/v1"
model = "small"

[[provider.route]]
name = "big"
base_url = "https://api.example.com/v1"
model = "large"
"#,
        )
        .unwrap();
        assert_eq!(
            partial.aux_is_shadowed(),
            None,
            "`title` still falls back to aux, so aux is not shadowed"
        );
    }

    /// `#730`: `[provider] fallback` is the chain, so a route declared beside it is reachable only
    /// by `--route NAME` — and nothing said so. A route a role names does reach a request, so it is
    /// not this finding's business.

    #[test]
    fn a_declared_route_the_chain_does_not_name_is_reported() {
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default", "pc1"]

[[provider.route]]
name = "pc1"
base_url = "https://pc1.example/v1"
model = "m"

[[provider.route]]
name = "ollama-cloud"
base_url = "https://ollama.com/v1"
model = "gpt-oss:120b"
profile = "ollama-cloud"
api_key_env = "OLLAMA_API_KEY"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.routes_outside_chain(),
            vec!["ollama-cloud".to_string()],
            "the route the chain does not name is the one to report"
        );
    }

    /// The same declaration is silent once the chain names it, and silent when a role reaches it —
    /// `aux` sends real requests there, so calling it unreachable would be false.
    #[test]
    fn a_route_the_chain_or_a_role_reaches_is_not_reported() {
        let in_chain = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default", "ollama-cloud"]

[[provider.route]]
name = "ollama-cloud"
base_url = "https://ollama.com/v1"
model = "gpt-oss:120b"
profile = "ollama-cloud"
api_key_env = "OLLAMA_API_KEY"
"#,
        )
        .unwrap();
        assert!(in_chain.routes_outside_chain().is_empty(), "{in_chain:?}");

        for role in ["aux", "delegate"] {
            let cfg = Config::from_toml_str(&format!(
                r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default"]
{role} = "ollama-cloud"

[[provider.route]]
name = "ollama-cloud"
base_url = "https://ollama.com/v1"
model = "gpt-oss:120b"
profile = "ollama-cloud"
api_key_env = "OLLAMA_API_KEY"
"#
            ))
            .unwrap();
            assert!(
                cfg.routes_outside_chain().is_empty(),
                "`{role}` reaches it: {:?}",
                cfg.routes_outside_chain()
            );
        }

        let vision = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default"]

[vision]
route = "ollama-cloud"

[[provider.route]]
name = "ollama-cloud"
base_url = "https://ollama.com/v1"
model = "gpt-oss:120b"
profile = "ollama-cloud"
api_key_env = "OLLAMA_API_KEY"
"#,
        )
        .unwrap();
        assert!(
            vision.routes_outside_chain().is_empty(),
            "`[vision] route` reaches it"
        );
    }

    /// `#2785`: a named route is one provider's settings. `NamedRoute::new` stripped `route`,
    /// `fallback`, `aux` and `delegate` but not the three role keys `#799` added, so a route
    /// carried the `[provider]` table's `approver`, `title` and `judge` — a route table that
    /// belongs to no route.
    #[test]
    fn a_named_route_carries_no_role_keys_of_its_own() {
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
approver = "ovms"
title = "ovms"
judge = "ovms"

[[provider.route]]
name = "ovms"
base_url = "http://192.168.1.120:18000/v3"
model = "qwen-3.6-35b-a3b"
"#,
        )
        .unwrap();
        // No route carries a provider-level key, the default included: the constructor clears
        // what it was told about, and this is the three `#799` added. Role resolution reads
        // `self.provider.approver` directly, so none of them was ever needed on a route.
        for route in cfg.declared_routes() {
            assert_eq!(
                route.config.approver, None,
                "approver leaked onto `{}`",
                route.name
            );
            assert_eq!(
                route.config.title, None,
                "title leaked onto `{}`",
                route.name
            );
            assert_eq!(
                route.config.judge, None,
                "judge leaked onto `{}`",
                route.name
            );
            // And the four the constructor already knew about stay stripped too.
            assert!(route.config.fallback.is_none(), "{}", route.name);
            assert!(route.config.aux.is_none(), "{}", route.name);
            assert!(route.config.delegate.is_none(), "{}", route.name);
            assert!(route.config.route.is_empty(), "{}", route.name);
        }
        // The role keys are still read where they belong, off `[provider]` (`#799`).
        assert_eq!(cfg.provider.approver.as_deref(), Some("ovms"));
        assert_eq!(cfg.provider.title.as_deref(), Some("ovms"));
        assert_eq!(cfg.provider.judge.as_deref(), Some("ovms"));
        // And the config still resolves them to the route they name.
        assert!(
            cfg.routes_outside_chain().is_empty(),
            "the roles still reach `ovms`: {:?}",
            cfg.routes_outside_chain()
        );
    }

    /// `#3137`: the same rule for the table `#3007` added beside those three keys. `NamedRoute::new`
    /// cleared `approver`, `title` and `judge` (`#2785`) but not `[provider.roles]`, so every route
    /// — `default` included — carried the whole role table, and the doc comment's "what is left is
    /// exactly one provider's settings" was still not true.
    #[test]
    fn a_named_route_carries_no_roles_table_of_its_own() {
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default"]

[provider.roles]
approver = "ovms"
title = "cheap"
judgement = "ovms"
delegate = "ovms"

[[provider.route]]
name = "ovms"
base_url = "http://192.168.1.120:18000/v3"
model = "qwen-3.6-35b-a3b"

[[provider.route]]
name = "cheap"
base_url = "http://192.168.1.120:18001/v1"
model = "small"
"#,
        )
        .unwrap();
        // Role resolution reads `self.provider.roles` directly, so no route ever needed the table
        // — and a route carrying it is a route table that belongs to no route.
        for route in cfg.declared_routes() {
            assert!(
                route.config.roles.is_empty(),
                "the [provider.roles] table leaked onto `{}`: {:?}",
                route.name,
                route.config.roles
            );
        }
        // Read where it belongs, off `[provider]`, and still resolving:
        assert_eq!(cfg.provider.roles.len(), 4, "the table is still read");
        let chain = cfg.chain().unwrap();
        assert_eq!(
            chain.approver.as_ref().map(|r| r.name.as_str()),
            Some("ovms"),
            "the table still drives the role"
        );
    }

    /// `#2789`: the refusal names the default the build actually ships. It was raised to 12_000 by
    /// `#2594` and the message kept quoting 6000 — half the number, in the one sentence a person
    /// reads while fixing their config.
    #[test]
    fn the_handoff_floor_refusal_names_the_shipped_default() {
        let policy = ContextPolicyConfig {
            handoff_chars: 100,
            ..ContextPolicyConfig::default()
        };
        let err = policy.validate().expect_err("100 is under the floor");
        let said = err.to_string();
        assert!(
            said.contains(&ContextPolicyConfig::default().handoff_chars.to_string()),
            "the refusal has to name the real default: {said}"
        );
        assert!(
            !said.contains("6000"),
            "the old default is still quoted: {said}"
        );
    }

    /// `#2790`: `global_context_dir` is the directory of the config **in force**, and the doc
    /// comment said it was "the config directory, whatever `--config` says" — the opposite, and
    /// contradicting the body `#867` had already fixed. The behaviour itself is pinned by
    /// `the_directories_follow_the_config_file_the_loader_was_given`; what this holds is the
    /// sentence a reader sees, because it is what the audit found.
    #[test]
    fn the_global_context_dir_doc_matches_what_the_body_does() {
        let full = include_str!("config.rs");
        let src = &full[..full.find("mod tests {").expect("the test module")];
        assert!(
            !src.contains("(the config directory, whatever `--config` says)"),
            "the doc still claims `--config` does not move it, which `#867` made false"
        );
        assert!(
            src.contains("Where the global `AGENT.md` lives"),
            "the method still documents where the file lives"
        );
    }

    /// `#2786`: `[ provider ]` and `[tools ]` are valid TOML 1.0 headers, and `classify` sent them
    /// to `Header::Other` because `name.trim() != name`. The name is trimmed now; everything that
    /// walks a config through `header_state` — `toml_value`, `toml_comment_out`, `place_line` —
    /// reads the section as what it is instead of appending a duplicate header at EOF.
    #[test]
    fn a_header_padded_with_spaces_is_still_its_section() {
        assert!(matches!(
            classify("[ provider ]"),
            Header::Section("provider")
        ));
        assert!(matches!(classify("[tools ]"), Header::Section("tools")));
        assert!(matches!(
            classify("[  tools  ] # sandbox"),
            Header::Section("tools")
        ));
        // The cases that must keep going to `Other`: an array header, a doubled bracket, an empty
        // name, and trailing text that is not a comment.
        assert!(matches!(classify("[[provider.route]]"), Header::Array));
        assert!(matches!(classify("[a[b]"), Header::Other));
        assert!(matches!(classify("[]"), Header::Other));
        assert!(matches!(classify("[tools] junk"), Header::Other));

        let text = "[ provider ]\nmodel = \"gpt-4o\"\n";
        assert_eq!(
            toml_value(text, "provider", "model").as_deref(),
            Some("gpt-4o"),
            "a spaced header's keys are readable"
        );
    }

    /// `#2787`: `key_value` promises the value "unquoted", and it neither dropped a trailing `#`
    /// comment nor unquoted a TOML literal string. `model = "a" # "b"` came back as `a" # "b"` —
    /// the comment's own quote unquoted the value — and `'gpt-4o'` kept its quotes.
    #[test]
    fn a_value_drops_its_comment_and_reads_a_literal_string() {
        let kv = |line: &str| key_value(line).map(|(_, v)| v);
        assert_eq!(
            kv("model = \"gpt-4o\" # primary").as_deref(),
            Some("gpt-4o"),
            "a trailing comment is not part of the value"
        );
        assert_eq!(
            kv("model = \"a\" # \"b\"").as_deref(),
            Some("a"),
            "the comment's own quote must not unquote the value"
        );
        assert_eq!(
            kv("model = 'gpt-4o'").as_deref(),
            Some("gpt-4o"),
            "a TOML literal string is unquoted too"
        );
        assert_eq!(
            kv("model = 'C:\\path\\to'").as_deref(),
            Some("C:\\path\\to"),
            "and a literal string keeps its backslashes, which is what makes it a literal"
        );
        // A `#` inside a string is part of the value, not a comment.
        assert_eq!(kv("model = \"a#b\"").as_deref(), Some("a#b"));
        assert_eq!(kv("model = \"a#b\" # tail").as_deref(), Some("a#b"));
        // And the unquoted forms still read as they did.
        assert_eq!(kv("model = gpt-4o").as_deref(), Some("gpt-4o"));
        assert_eq!(kv("model = \"a\\\"b\"").as_deref(), Some("a\"b"));
    }

    /// `#2788`: `save_dotenv_var` identified an existing line as `KEY=` and nothing else, so
    /// `export KEY=old` and `KEY = old` were left in `.env` while a new line was appended —
    /// last-one-wins proved the read back and the old secret stayed on disk. The line is matched
    /// the way `crate::dotenv` reads it.
    #[test]
    fn a_dotenv_save_replaces_the_line_the_parser_would_read() {
        for (existing, want) in [
            ("export OPENAI_API_KEY=old\n", "OPENAI_API_KEY=new\n"),
            ("OPENAI_API_KEY = old\n", "OPENAI_API_KEY=new\n"),
            ("export   OPENAI_API_KEY = old\n", "OPENAI_API_KEY=new\n"),
            ("OPENAI_API_KEY=old\n", "OPENAI_API_KEY=new\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(".env");
            std::fs::write(&path, existing).unwrap();
            save_dotenv_var(&path, "OPENAI_API_KEY", "new").unwrap();
            let got = std::fs::read_to_string(&path).unwrap();
            assert_eq!(got, want, "from {existing:?}");
            assert!(
                !got.contains("old"),
                "the old secret is still on disk: {got:?}"
            );
        }
        // A variable literally named `export` is its own key, and a key that merely starts with
        // this one is another line.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "OPENAI_API_KEY_OLD=keep\nexport=keep\n").unwrap();
        save_dotenv_var(&path, "OPENAI_API_KEY", "new").unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        assert!(got.contains("OPENAI_API_KEY_OLD=keep"), "{got:?}");
        assert!(got.contains("export=keep"), "{got:?}");
        assert!(got.contains("OPENAI_API_KEY=new"), "{got:?}");
    }

    /// `#958`: the doctor's role filter must not narrow the picker. A route a role names is still
    /// an ordinary declared endpoint, so it stays in the list `/model` and the dashboard offer.
    #[test]
    fn a_role_named_route_is_still_pickable() {
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default"]
approver = "ovms"
judge = "ovms"

[[provider.route]]
name = "ovms"
base_url = "http://192.168.1.120:18000/v3"
model = "qwen-3.6-35b-a3b"
"#,
        )
        .unwrap();
        assert!(
            cfg.routes_outside_chain().is_empty(),
            "the verdict roles reach it, so `doctor` has nothing to say: {:?}",
            cfg.routes_outside_chain()
        );
        assert_eq!(
            cfg.pickable_routes_outside_chain(),
            vec!["ovms".to_string()],
            "but a person may still pin a turn there"
        );
    }

    /// `#802`: a backend with nowhere to go is a load error, and it names the key rather than
    /// failing at the first recall inside a session that already believed it had an archive.
    #[test]
    fn a_bank_backend_with_no_url_or_no_bank_is_refused_at_load() {
        let no_url = Config::from_toml_str("[memory]\nbackend = \"hindsight\"\n").unwrap();
        let err = no_url.memory.validate().unwrap_err().to_string();
        assert!(err.contains("memory.bank_url"), "{err}");

        let no_bank = Config::from_toml_str(
            "[memory]\nbackend = \"hindsight\"\nbank_url = \"http://127.0.0.1:9177\"\n",
        )
        .unwrap();
        let err = no_bank.memory.validate().unwrap_err().to_string();
        assert!(err.contains("memory.bank"), "{err}");

        // The file backend needs neither, which is the point of the default.
        let file = Config::from_toml_str("[memory]\nbackend = \"file\"\n").unwrap();
        file.memory.validate().unwrap();
    }

    /// `#2609`: `shell_allowlist = ["python3"]` was documented as constraining `shell` and was
    /// actually "run arbitrary Python". An allow rule whose program's flags are a command is
    /// refused at load — and the refusal names the entry as written, so the fix is obvious.
    #[test]
    fn an_allowlist_naming_an_interpreter_is_refused_at_load() {
        for entry in [
            "python3",
            "python3.11",
            "/usr/bin/env",
            "mkfs.ext4",
            "bash",
            "sudo",
        ] {
            let cfg = Config::from_toml_str(&format!("[tools]\nshell_allowlist = [\"{entry}\"]\n"))
                .unwrap();
            let err = cfg.tools.validate().unwrap_err().to_string();
            assert!(
                err.contains(entry) && err.contains("remove it and use a narrower program"),
                "the refusal names the entry as written: {err}"
            );
        }

        // A program a person would actually allowlist still loads — the list is about programs
        // whose flags are a command, not "this program is dangerous".
        let ok = Config::from_toml_str(
            "[tools]\nshell_allowlist = [\"echo\", \"ls\", \"jq\", \"sha256sum\"]\n",
        )
        .unwrap();
        ok.tools.validate().unwrap();

        // `[]`, the shipped default, is untouched.
        Config::from_toml_str("[tools]\nshell_allowlist = []\n")
            .unwrap()
            .tools
            .validate()
            .unwrap();
    }

    /// `#2609`: `git` still loads. It is refused for one reason — it runs hooks — and it is not on
    /// the list because "git is dangerous", which is the danger classifier's own job.
    #[test]
    fn git_is_refused_for_running_hooks_not_for_being_dangerous() {
        let bad = crate::tools_allowlist::check_entry("git").unwrap();
        assert_eq!(bad.refusal, crate::tools_allowlist::Refusal::RunsHooks);
        assert!(
            bad.message().contains("hooks or script files"),
            "{}",
            bad.message()
        );
    }

    /// `#802`: a transcript leaving this box for the internet is the same class of decision a
    /// picture leaving it is, so it gets the same gate — and the same escape hatch, spelled out.
    #[test]
    fn only_a_local_bank_is_reached_without_allow_cloud() {
        let build = |url: &str, allow: bool| {
            Config::from_toml_str(&format!(
                "[memory]\nbackend = \"hindsight\"\nbank_url = \"{url}\"\n\
                 bank = \"hermes-default\"\nbank_allow_cloud = {allow}\n"
            ))
            .unwrap()
        };
        for url in [
            "http://127.0.0.1:9177",
            "http://192.168.1.120:9177",
            "http://localhost:9177",
        ] {
            build(url, false)
                .memory
                .validate()
                .unwrap_or_else(|e| panic!("{url} is local: {e}"));
        }
        let err = build("https://api.example.com", false)
            .memory
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("memory.bank_url"), "{err}");
        assert!(err.contains("allow_cloud = true"), "{err}");
        build("https://api.example.com", true)
            .memory
            .validate()
            .unwrap();
    }

    /// `#1486`: a recall that could never fire is refused at load, the way `bank_retain` with a
    /// file backend is — an accepted setting that can never do anything is the failure the
    /// catalogue and `doctor` exist to catch.
    #[test]
    fn a_recall_that_could_never_fire_is_refused_by_name() {
        let cfg =
            Config::from_toml_str("[memory]\nbackend = \"file\"\nbank_recall = true\n").unwrap();
        let err = cfg.memory.validate().unwrap_err().to_string();
        assert!(err.contains("memory.bank_recall"), "{err}");
        assert!(
            err.contains("memory.backend") && err.contains("hindsight"),
            "the sentence names the key that fixes it: {err}"
        );

        let err = Config::from_toml_str(
            "[memory]\nbackend = \"hindsight\"\nbank_url = \"http://127.0.0.1:9177\"\n\
             bank = \"hermes-default\"\nbank_recall = true\nbank_recall_tokens = 8\n",
        )
        .unwrap()
        .memory
        .validate()
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("memory.bank_recall_tokens"),
            "a budget too small for one fact is refused: {err}"
        );
    }

    /// `#1486`: the recall knobs are settings too, and the two that matter are on unless the file
    /// says otherwise — a person who has a bank and no opinion gets the facts, and the line that
    /// says where they came from.
    #[test]
    fn the_recall_keys_are_settings_a_person_can_set() {
        use crate::config::settings::set_in_text;
        let cfg = Config::default();
        assert!(
            !cfg.memory.bank_recall,
            "consulting a bank on every turn is a decision, not a default"
        );
        assert_eq!(
            cfg.memory.bank_recall_tokens,
            crate::memory_bank::DEFAULT_RECALL_TOKENS
        );
        assert!(cfg.memory.bank_recall_indicator);

        let mut text = String::new();
        // The backend first, because `bank_recall` on a file backend is refused — a key that could
        // never fire is not a setting, it is a typo with consequences.
        for (key, value) in [
            (
                "memory.bank_url",
                toml::Value::String("http://127.0.0.1:9177".into()),
            ),
            ("memory.bank", toml::Value::String("hermes-default".into())),
            ("memory.backend", toml::Value::String("hindsight".into())),
            ("memory.bank_recall", toml::Value::Boolean(true)),
            ("memory.bank_recall_tokens", toml::Value::Integer(400)),
            ("memory.bank_recall_indicator", toml::Value::Boolean(false)),
        ] {
            text = set_in_text(&text, key, &value).expect("a settable key");
        }
        let cfg = Config::from_toml_str(&text).unwrap();
        assert!(cfg.memory.bank_recall);
        assert_eq!(cfg.memory.bank_recall_tokens, 400);
        assert!(!cfg.memory.bank_recall_indicator);
    }

    /// `#802`: the keys are settings, so `config set` finds them — flat scalars in `[memory]`, with
    /// `bank_` on the ones that belong to the bank, and the catalogue is derived from the struct.
    #[test]
    fn the_bank_keys_are_settings_a_person_can_set() {
        use crate::config::settings::set_in_text;
        let word = |text: &str| toml::Value::String(text.to_string());
        // `#998`: the order is the one the loader accepts — the address and the id before the
        // backend that needs them, because the writer now runs the same check.
        let mut text = set_in_text("", "memory.bank_url", &word("http://127.0.0.1:9177"))
            .expect("a settable key");
        text = set_in_text(&text, "memory.bank", &word("hermes-default")).expect("a settable key");
        assert_eq!(
            Config::from_toml_str(&text).unwrap().memory.bank,
            "hermes-default"
        );
        text = set_in_text(&text, "memory.backend", &word("hindsight")).expect("a settable key");
        let cfg = Config::from_toml_str(&text).unwrap();
        assert_eq!(cfg.memory.backend, MemoryBackend::Hindsight);
        text = set_in_text(&text, "memory.bank_retain", &word("settled"))
            .expect("the retain policy is a word a person types: off | settled");
        assert_eq!(
            Config::from_toml_str(&text).unwrap().memory.bank_retain,
            RetainWhen::Settled
        );
        assert_eq!(
            Config::from_toml_str(&text).unwrap().memory.bank_url,
            "http://127.0.0.1:9177"
        );
    }

    /// `#980`: the bank address is a base, and the three shapes that are not one are refused at
    /// load with a sentence naming the part. A query or a fragment would swallow the bank path
    /// every call appends; a base path would be ignored by `probe`, so `doctor` and a run would
    /// disagree about the same config.
    #[test]
    fn a_bank_url_that_is_not_a_bare_base_is_refused_at_load() {
        let build = |url: &str| {
            Config::from_toml_str(&format!(
                "[memory]\nbackend = \"hindsight\"\nbank_url = \"{url}\"\nbank = \"hermes-default\"\n"
            ))
            .unwrap()
            .memory
            .validate()
            .unwrap_err()
            .to_string()
        };
        let query = build("http://127.0.0.1:9177/?refresh=true");
        assert!(query.contains("memory.bank_url"), "{query}");
        assert!(query.contains("query"), "the part is named: {query}");
        let fragment = build("http://127.0.0.1:9177/#banks");
        assert!(
            fragment.contains("fragment"),
            "the part is named: {fragment}"
        );
        let base = build("http://127.0.0.1:9177/hindsight");
        assert!(base.contains("base path"), "the part is named: {base}");
        assert!(base.contains("/hindsight"), "{base}");
        // The bare base is the one shape a run and `doctor` both address, and it still loads.
        Config::from_toml_str(
            "[memory]\nbackend = \"hindsight\"\nbank_url = \"http://127.0.0.1:9177\"\n\
             bank = \"hermes-default\"\n",
        )
        .unwrap()
        .memory
        .validate()
        .unwrap();
    }

    /// `#1905`: `key`, `apikey` and `api-key` are the three spellings most gateways use in a query
    /// string, and none of them matched `api_key` or a `*_key` suffix.
    #[test]
    fn a_url_carrying_a_bare_key_parameter_is_redacted() {
        for raw in [
            "https://gw.example/v1?key=SECRETVALUE",
            "https://gw.example/v1?apikey=SECRETVALUE",
            "https://gw.example/v1?api-key=SECRETVALUE",
            "https://gw.example/v1?x-api-key=SECRETVALUE",
        ] {
            let shown = redact_url(raw).unwrap_or_else(|| panic!("{raw} was not redacted"));
            assert!(!shown.contains("SECRETVALUE"), "{shown}");
            assert!(shown.contains("<redacted>"), "{shown}");
            assert!(
                shown.contains("gw.example/v1"),
                "the address keeps its shape: {shown}"
            );
        }
        // The exemptions still hold: a count and a `*_env` name are not secrets.
        assert!(redact_url("https://gw/v1?window_tokens=1000").is_none());
        assert!(redact_url("https://gw/v1?OPENAI_API_KEY_env=1").is_none());
        assert!(redact_url("https://gw/v1?token_budget_tokens=5").is_none());
    }

    /// `#2051`: a fragment carries parameters as a query does (`#access_token=…`), and a header
    /// name is hyphenated (`Proxy-Authorization`, `X-Access-Key`), so both spellings printed their
    /// values verbatim. `HooksConfig` is the third door: it holds loose TOML and `Config` derives
    /// `Debug`.
    #[test]
    fn a_fragment_and_a_hyphenated_header_are_redacted_too() {
        for raw in [
            "https://gw.example/v1#access_token=SECRETVALUE",
            "https://gw.example/cb#state=keep&access_token=SECRETVALUE",
        ] {
            let shown = redact_url(raw).unwrap_or_else(|| panic!("{raw} was not redacted"));
            assert!(!shown.contains("SECRETVALUE"), "{shown}");
            assert!(shown.contains("access_token=<redacted>"), "{shown}");
        }
        // A fragment with nothing secret in it is still left alone.
        assert!(redact_url("https://gw.example/v1#banks").is_none());

        for name in ["Proxy-Authorization", "X-Access-Key"] {
            assert!(is_secret_key(name), "{name} is a credential header");
        }

        let mut settings = BTreeMap::new();
        settings.insert(
            "redact-secrets".to_string(),
            toml::from_str("api_key = \"SECRETVALUE\"\n").unwrap(),
        );
        let hooks = HooksConfig {
            order: vec!["redact-secrets".into()],
            settings,
        };
        let printed = format!("{hooks:?}");
        assert!(!printed.contains("SECRETVALUE"), "{printed}");
        assert!(
            printed.contains("api_key"),
            "the key's name is what makes the printout useful: {printed}"
        );
    }

    /// `#1929`: `is_secret_key` matched a bare `key`, so `config show` printed the music lane's
    /// musical key as `key = "<redacted>"` — while an `Authorization` header inside `extra_body`
    /// went out verbatim. One word, two meanings, told apart by where it appears.
    #[test]
    fn the_musical_key_is_printed_and_a_bearer_header_is_not() {
        let mut c = Config::default();
        c.provider.route.push(RouteConfig {
            name: "cloud".into(),
            max_parallel: None,
            group: None,
            config: ProviderConfig {
                base_url: "https://api.example.com/v1".into(),
                model: "m".into(),
                extra_body: Some(serde_json::json!({
                    "headers": {"Authorization": "Bearer live-token-value"}
                })),
                ..Default::default()
            },
        });

        let shown = c.to_toml_redacted().expect("the config prints");
        assert!(
            shown.contains("key = \"E major\""),
            "a musical key is a setting, not a secret: {shown}"
        );
        assert!(
            !shown.contains("live-token-value"),
            "a bearer token in `extra_body` is a secret: {shown}"
        );
        assert!(
            shown.contains("Authorization"),
            "the header's name is what makes the printout useful: {shown}"
        );
    }

    /// `#1418`: a load error is the one place a URL is printed with nothing scrubbing it, and
    /// `Error::Config` goes to a terminal, a dashboard pane and often a pasted issue. The bank
    /// address keeps its shape — scheme, host, port, the *names* of its parameters — because that
    /// is what makes the refusal useful, and loses the secret.
    #[test]
    fn a_refused_bank_url_does_not_print_the_secret_it_carries() {
        let build = |url: &str| {
            Config::from_toml_str(&format!(
                "[memory]\nbackend = \"hindsight\"\nbank_url = \"{url}\"\nbank = \"hermes-default\"\n"
            ))
            .unwrap()
            .memory
            .validate()
            .unwrap_err()
            .to_string()
        };
        // A token in the query, on the arm that exists to say the address has a query.
        let query = build("http://127.0.0.1:9177/?access_token=hunter2");
        assert!(query.contains("memory.bank_url"), "{query}");
        assert!(query.contains("query"), "the part is named: {query}");
        assert!(
            !query.contains("hunter2"),
            "the token is in the refusal: {query}"
        );
        // A token in front of the host, with the empty password `#1425` taught `redact_url` to see.
        let userinfo = build("http://:hunter2@127.0.0.1:9177/some/path");
        assert!(userinfo.contains("base path"), "{userinfo}");
        assert!(
            !userinfo.contains("hunter2"),
            "the token is in the refusal: {userinfo}"
        );
        assert!(
            userinfo.contains("127.0.0.1:9177"),
            "and the address is still readable: {userinfo}"
        );
        // Nothing is rewritten when there is nothing to hide: the plain refusal reads as it did.
        let plain = build("http://127.0.0.1:9177/#banks");
        assert!(plain.contains("http://127.0.0.1:9177/#banks"), "{plain}");
    }

    /// The other half of `#1418`: `validate_routes` refused a cloud audio lane and printed the
    /// lane's `base_url` — the address, which is where the credential is, not the route name.
    #[test]
    fn a_refused_audio_route_does_not_print_the_secret_in_its_url() {
        let cfg = Config::from_toml_str(
            "[audio]\nallow_cloud = false\ntranscribe = \"voice\"\n\
             [[provider.route]]\nname = \"voice\"\n\
             base_url = \"https://:hunter2@audio.example.com/v1\"\nmodel = \"whisper\"\n",
        )
        .unwrap();
        let err = cfg.validate_routes().unwrap_err().to_string();
        assert!(err.contains("transcribe"), "{err}");
        assert!(
            !err.contains("hunter2"),
            "the token is in the refusal: {err}"
        );
        assert!(
            err.contains("audio.example.com"),
            "and the address is still readable: {err}"
        );
    }

    /// `#981`: `bank_retain = "settled"` with the file backend is a promise nothing keeps — no
    /// bank is built for `file`, so the retain block never runs. Refused at load, naming both
    /// keys, instead of loading clean and silently doing nothing.
    #[test]
    fn a_settled_retain_without_a_bank_is_refused_at_load() {
        let cfg =
            Config::from_toml_str("[memory]\nbackend = \"file\"\nbank_retain = \"settled\"\n")
                .unwrap();
        let err = cfg.memory.validate().unwrap_err().to_string();
        assert!(err.contains("memory.bank_retain"), "{err}");
        assert!(err.contains("memory.backend"), "both keys are named: {err}");
        assert!(err.contains("hindsight"), "{err}");
        // `off` is the default and needs no bank; and with `hindsight` the pair is what the run
        // actually does, so it still loads.
        Config::from_toml_str("[memory]\nbackend = \"file\"\n")
            .unwrap()
            .memory
            .validate()
            .unwrap();
        Config::from_toml_str(
            "[memory]\nbackend = \"hindsight\"\nbank_url = \"http://127.0.0.1:9177\"\n\
             bank = \"hermes-default\"\nbank_retain = \"settled\"\n",
        )
        .unwrap()
        .memory
        .validate()
        .unwrap();
    }

    // ---------------------------------------------------------------------------------------
    // `#171`: two route keys say how many flares a route holds, and `[flares]` says what a run
    // costs. The arithmetic that combines them lives in `flares::slots`, but the reading of the
    // keys is here.
    // ---------------------------------------------------------------------------------------

    #[test]
    fn a_route_can_say_how_many_flares_it_holds() {
        let cfg = Config::from_toml_str(
            r#"
[provider]
fallback = ["local", "cloud"]

[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"
profile = "llamacpp"
group = "gpu0"
max_parallel = 2

[[provider.route]]
name = "cloud"
base_url = "https://api.example.com/v1"
model = "big"
"#,
        )
        .unwrap();
        let routes = cfg.declared_routes();
        let local = routes.iter().find(|r| r.name == "local").unwrap();
        assert_eq!(local.parallel(), 2, "the route said two slots");
        assert_eq!(local.group.as_deref(), Some("gpu0"));
        let cloud = routes.iter().find(|r| r.name == "cloud").unwrap();
        // An API states no shape, so the profile decides: openai is four, a local server one.
        assert_eq!(cloud.parallel(), 4, "an openai route defaults to four");
        assert!(cloud.group.is_none());
        assert_eq!(
            local.default_parallel(),
            1,
            "llamacpp serves one model at a time"
        );

        // `0` is read as `1`: a route with no slot is a route flares cannot use, and starving
        // them silently is worse than a slow run.
        let zero = Config::from_toml_str(
            r#"
[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"
max_parallel = 0
"#,
        )
        .unwrap();
        assert_eq!(zero.declared_routes()[0].parallel(), 1);

        // A wrong type is the route's error, not a mysterious one about `provider.route`.
        let bad = Config::from_toml_str(
            r#"
[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"
max_parallel = "two"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(bad.contains("route `local`"), "{bad}");
        assert!(bad.contains("max_parallel"), "{bad}");
    }

    /// `#3238`: the lane count comes from the profile that serves the backend, not from the
    /// profile's *name* — asking "is it literally `openai`?" gave a cloud route one lane and a
    /// local Ollama four. One assertion per row of the issue's table.
    #[test]
    fn a_routes_lane_count_comes_from_the_profile_that_serves_it() {
        let lanes = |body: &str| -> (usize, usize) {
            let cfg = Config::from_toml_str(body).unwrap();
            let route = cfg.declared_routes().into_iter().next().unwrap();
            (route.parallel(), route.default_parallel())
        };

        // The stock starter: a blank `profile` is the `openai` wire, four lanes — a remote API,
        // which is the only thing that profile describes.
        assert_eq!(
            lanes("[provider]\nbase_url = \"https://api.openai.com/v1\"\nmodel = \"m\"\n"),
            (4, 4),
            "an unset profile is the openai wire and an API's limit is rate and spend"
        );

        // `eclipse setup` → Ollama Cloud writes `profile = "ollama-cloud"`. It used to get one
        // lane — measured in session 1798734526107-509032-0, seven flares ran strictly one at a
        // time — because the name is not `openai`. Ollama Cloud allows three concurrent requests
        // on Pay-as-you-go and Pro (`ollama.com/pricing`, read 2026-12-31).
        assert_eq!(
            lanes(
                "[provider]\nbase_url = \"https://ollama.com/v1\"\nmodel = \"m\"\n\
                 profile = \"ollama-cloud\"\n"
            ),
            (3, 3),
            "a cloud route is not serialized"
        );

        // `eclipse setup` → a local Ollama writes `profile = "openai"`, and that same four would
        // have put four flares on one box: llama-swap swaps rather than multiplying.
        assert_eq!(
            lanes(
                "[provider]\nbase_url = \"http://127.0.0.1:11434/v1\"\nmodel = \"m\"\n\
                 profile = \"openai\"\n"
            ),
            (1, 1),
            "a local address is one box whatever profile names it"
        );

        // llama-swap over the LAN, the `custom` wire: one, which it was and stays.
        assert_eq!(
            lanes(
                "[provider]\nbase_url = \"https://llama.mhnets.com/v1\"\nmodel = \"m\"\n\
                 profile = \"custom\"\n"
            ),
            (1, 1),
            "the custom wire serves one model at a time"
        );

        // A LAN address is local too — the same server, named rather than loopback.
        assert_eq!(
            lanes(
                "[provider]\nbase_url = \"http://192.168.3.100:8080/v1\"\nmodel = \"m\"\n\
                 profile = \"openai\"\n"
            ),
            (1, 1),
            "a LAN address is this fleet's box, not an API"
        );
    }

    /// `#3238`: `[[provider.route]] max_parallel` stays the operator's per-account override, and
    /// `[provider] max_parallel` is the same setting for a stock install — which had no way to
    /// state one at all, because `declared_routes` built the `default` route without a shape.
    #[test]
    fn a_stock_install_can_state_how_many_flares_its_route_holds() {
        // A fresh install: one `[provider]` table and nothing else, now with a lane count on it.
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"https://ollama.com/v1\"\nmodel = \"m\"\n\
             profile = \"ollama-cloud\"\nmax_parallel = 10\n",
        )
        .unwrap();
        let default = cfg.declared_routes().into_iter().next().unwrap();
        assert_eq!(default.name, DEFAULT_ROUTE);
        assert_eq!(
            default.max_parallel,
            Some(10),
            "the [provider] route carries the lane count a stock install wrote"
        );
        assert_eq!(default.parallel(), 10, "Max and Team allow ten");

        // The key is settable, which is what "no escape hatch for a stock install" was about:
        // `config explain` answers about it rather than "not a setting this build reads".
        let row = Config::default()
            .setting("provider.max_parallel")
            .expect("provider.max_parallel is a setting now");
        assert_eq!(row.kind, settings::Kind::Integer);

        // And a route's own `max_parallel` still wins over the profile's declared capacity.
        let routed = Config::from_toml_str(
            "[provider]\nmax_parallel = 2\nfallback = [\"cloud\"]\n\n\
             [[provider.route]]\nname = \"cloud\"\nbase_url = \"https://ollama.com/v1\"\n\
             model = \"m\"\nprofile = \"ollama-cloud\"\nmax_parallel = 7\n",
        )
        .unwrap();
        let cloud = routed
            .declared_routes()
            .into_iter()
            .find(|r| r.name == "cloud")
            .unwrap();
        assert_eq!(cloud.parallel(), 7, "the route's own key is the override");

        // `0` reads as `1` here as everywhere: a route with no slot is a route flares cannot use.
        let zero = Config::from_toml_str(
            "[provider]\nbase_url = \"https://ollama.com/v1\"\nmodel = \"m\"\nmax_parallel = 0\n",
        )
        .unwrap();
        assert_eq!(zero.declared_routes()[0].parallel(), 1);
    }

    /// `#3238`: a plugin manifest may state the capacity, because the number is a fact about the
    /// **account** a backend serves and a manifest that knows its backend is where that belongs.
    #[test]
    fn a_plugin_profile_can_declare_its_own_lane_count() {
        let mut profile = crate::provider::ProviderProfile::builtin("custom").unwrap();
        assert_eq!(profile.max_parallel, Some(1), "the built-in serves one box");
        profile.max_parallel = Some(9);

        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\n\
             profile = \"custom\"\n",
        )
        .unwrap();
        let route = cfg.declared_routes().into_iter().next().unwrap();
        assert_eq!(
            route.default_parallel(),
            1,
            "with no profiles in reach, the built-in's own capacity is the answer"
        );
        assert_eq!(
            route.default_parallel_from(&[profile]),
            9,
            "the manifest's declared capacity beats the built-in it replaces"
        );
        // The operator's key still wins over a manifest.
        let pinned = Config::from_toml_str(
            "[provider]\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\n\
             profile = \"custom\"\nmax_parallel = 2\n",
        )
        .unwrap();
        assert_eq!(
            pinned.declared_routes()[0].parallel_from(&[]),
            2,
            "max_parallel is the override, and no manifest overrules it"
        );
    }

    #[test]
    fn flares_default_to_three_on_one_local_slot() {
        let cfg = Config::from_toml_str("").unwrap();
        assert_eq!(cfg.flares.count, 3, "the local default");
        assert_eq!(cfg.flares.concurrency(), 4);
        assert_eq!(cfg.flares.per_flare(), 6);
        // The shipped budget has to hold the whole job list the tool advertises at the per-flare
        // default: a job's reservation is taken up front, so a smaller ceiling drops the tail.
        assert_eq!(
            cfg.flares.budget(),
            crate::flares::MAX_FLARES_PER_RUN * cfg.flares.per_flare(),
            "the default budget fits every job `flares` will accept"
        );

        let cfg = Config::from_toml_str(
            r#"
[flares]
count = 5
max_concurrent = 0
max_iterations = 0
total_iterations = 2
"#,
        )
        .unwrap();
        assert_eq!(cfg.flares.count, 5);
        // Zero is never a usable cap: the same rule as `[tools] concurrency`, and a run allowed
        // fewer turns than one flare would fail before it began.
        assert_eq!(cfg.flares.concurrency(), 1);
        assert_eq!(cfg.flares.per_flare(), 1);
        assert_eq!(cfg.flares.budget(), 2);
    }

    // ---------------------------------------------------------------------------------------
    // `#542`, `#543`, `#544`: three places where a path or a variable from outside the file was
    // applied without asking whether the file had room for it.
    // ---------------------------------------------------------------------------------------

    fn home_env(k: &str) -> Option<String> {
        (k == "HOME").then(|| "/home/op".to_string())
    }

    /// `#542`: `[user] memory_file` may be absolute, and `Path::join` discards the prefix for one —
    /// so every bot read and wrote the operator's own `MEMORY.md`, the one thing `bot_memory`'s
    /// own doc says must not be shared.
    #[test]
    fn a_bot_gets_its_own_memory_even_when_the_operator_names_an_absolute_file() {
        let mut cfg = Config::default();
        cfg.user.memory_file = "/srv/notes/MEMORY.md".to_string();
        let path = cfg
            .bot_memory(&home_env, "triage", &crate::config::BotConfig::default())
            .expect("a home directory is known");
        assert!(
            path.ends_with("bots/triage/MEMORY.md"),
            "{}",
            path.display()
        );
        assert!(
            !path.starts_with("/srv/notes"),
            "the absolute path is not a bot's memory: {}",
            path.display()
        );
    }

    /// `#1487`: a bot marks the messages it answers unless the file says otherwise.
    ///
    /// The key is per bot rather than per lane because a bot is what has a token and a chat list —
    /// and two bots can share one token, where "this one reacts, that one does not" has to be
    /// sayable.
    #[test]
    fn a_bot_reacts_unless_the_file_says_otherwise() {
        let declared = "[bots.nox]\nadapter = \"telegram\"\ntoken_env = \"NOX_TG_TOKEN\"\n\
                        allowed_chats = [42]\n";
        let cfg = Config::from_toml_str(declared).expect("a bot with no opinion loads");
        assert!(
            cfg.bots["nox"].reactions,
            "an absent key must be on: a chat that says nothing wants the mark"
        );
        assert!(BotConfig::default().reactions);

        let cfg = Config::from_toml_str(&format!("{declared}reactions = false\n"))
            .expect("the switch loads");
        assert!(
            !cfg.bots["nox"].reactions,
            "`reactions = false` was not read, so a chat that asked for no marks gets them"
        );
    }

    #[test]
    fn a_bot_token_must_live_in_dotenv_and_never_in_config() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cfg_dir = home.join(".eclipse");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let env = |k: &str| (k == "HOME").then(|| home.display().to_string());

        // A literal `token` key in config.toml is refused, and the secret is never echoed.
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            "[bots.nox]\nadapter = \"telegram\"\ntoken = \"123456:secret-value\"\n",
        )
        .unwrap();
        let err = Config::load_with_profile(Some(&cfg_path), None, &env)
            .expect_err("a literal token in config.toml must be refused")
            .to_string();
        assert!(
            err.contains("token_env") && err.contains(".env"),
            "error should direct the operator to .env + token_env: {err}"
        );
        assert!(
            !err.contains("123456:secret-value"),
            "the pasted secret must never appear in the error: {err}"
        );

        // Pasting a literal token into `token_env` is refused too, without echoing it.
        std::fs::write(
            &cfg_path,
            "[bots.nox]\nadapter = \"telegram\"\ntoken_env = \"123456:secret-value\"\n",
        )
        .unwrap();
        let err = Config::load_with_profile(Some(&cfg_path), None, &env)
            .expect_err("a literal token inside token_env must be refused")
            .to_string();
        assert!(
            err.contains("token_env") && err.contains(".env"),
            "error should explain token_env holds a variable name: {err}"
        );
        assert!(
            !err.contains("123456:secret-value"),
            "the pasted secret must never appear in the error: {err}"
        );

        // `telegram` is a supported adapter in this build.
        assert!(
            BOT_ADAPTERS.contains(&"telegram"),
            "slice 3 wires telegram into BOT_ADAPTERS"
        );
    }

    /// `#2311`: `api_base` is the lane's Bot API root, so a value that is not an `http(s)` URL is
    /// refused at load — naming the key — instead of becoming a poller that retries a host that
    /// can never answer. Empty is the cloud default, not an error, and a local server needs no
    /// flag of its own.
    #[test]
    fn a_bot_api_base_must_be_an_http_url() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cfg_dir = home.join(".eclipse");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        let env = |k: &str| (k == "HOME").then(|| home.display().to_string());

        std::fs::write(
            &cfg_path,
            "[bots.nox]\nadapter = \"telegram\"\ntoken_env = \"NOX_TG_TOKEN\"\n\
             api_base = \"127.0.0.1:8090\"\n",
        )
        .unwrap();
        let err = Config::load_with_profile(Some(&cfg_path), None, &env)
            .expect_err("an api_base that is not a URL must be refused")
            .to_string();
        assert!(
            err.contains("bots.nox.api_base") && err.contains("http://"),
            "the refusal names the key and the spelling it wants: {err}"
        );

        std::fs::write(
            &cfg_path,
            "[bots.nox]\nadapter = \"telegram\"\ntoken_env = \"NOX_TG_TOKEN\"\n\
             api_base = \"http://127.0.0.1:8090\"\n",
        )
        .unwrap();
        let cfg = Config::load_with_profile(Some(&cfg_path), None, &env).unwrap();
        assert_eq!(
            cfg.bots["nox"].api_base.as_deref(),
            Some("http://127.0.0.1:8090"),
            "a local Bot API server is a plain url, with no opt-in flag to set"
        );

        std::fs::write(
            &cfg_path,
            "[bots.nox]\nadapter = \"telegram\"\ntoken_env = \"NOX_TG_TOKEN\"\napi_base = \"\"\n",
        )
        .unwrap();
        Config::load_with_profile(Some(&cfg_path), None, &env)
            .expect("an empty api_base is the cloud default, not an error");
    }

    #[test]
    fn a_bot_token_resolves_from_dotenv_with_environment_override() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cfg_dir = home.join(".eclipse");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            "[bots.nox]\nadapter = \"telegram\"\ntoken_env = \"NOX_TG_TOKEN\"\n",
        )
        .unwrap();
        std::fs::write(cfg_dir.join(".env"), "NOX_TG_TOKEN=111:from-dotenv\n").unwrap();

        let home_only = |k: &str| (k == "HOME").then(|| home.display().to_string());
        let cfg = Config::load_with_profile(Some(&cfg_path), None, &home_only).unwrap();
        let bot = &cfg.bots["nox"];
        assert_eq!(
            cfg.bot_token(&home_only, bot).as_deref(),
            Some("111:from-dotenv")
        );

        let with_env = |k: &str| match k {
            "HOME" => Some(home.display().to_string()),
            "NOX_TG_TOKEN" => Some("222:from-env".to_string()),
            _ => None,
        };
        assert_eq!(
            cfg.bot_token(&with_env, bot).as_deref(),
            Some("222:from-env")
        );

        let shown = cfg.to_toml_redacted().unwrap();
        assert!(
            shown.contains("token_env = \"NOX_TG_TOKEN\""),
            "variable name stays visible: {shown}"
        );
        assert!(
            !shown.contains("from-dotenv"),
            "the secret never appears in config output: {shown}"
        );
    }

    /// `#543`: the three connection variables describe the `default` route. Applied to a config
    /// that has only named routes, they invent a `default` that `fallback` does not name, and
    /// `validate_routes` refuses a file that loads fine from a clean shell.
    #[test]
    fn an_exported_model_does_not_break_a_routes_only_config() {
        let text = "\
[provider]
fallback = [\"local\"]

[[provider.route]]
name = \"local\"
base_url = \"http://127.0.0.1:8080/v1\"
model = \"m\"
";
        let exported = |k: &str| match k {
            "ECLIPSE_MODEL" => Some("from-the-shell".to_string()),
            "ECLIPSE_BASE_URL" => Some("http://elsewhere.example/v1".to_string()),
            _ => None,
        };
        let mut cfg = Config::from_toml_str(text).unwrap();
        cfg.apply_env(&exported);
        assert_eq!(cfg.route_names(), "local", "no phantom `default` route");
        cfg.validate_routes()
            .expect("a routes-only config still validates with variables exported");
    }

    /// `#544`: `default` is the base config, not a directory of its own. Read the other way,
    /// `--profile default` split one install in two — memory and scripts under `profiles/default/`,
    /// state in the root.
    #[test]
    fn the_default_profile_is_the_base_config() {
        let plain = Config::default();
        let named = Config {
            profile: Some("default".to_string()),
            ..Default::default()
        };
        assert_eq!(named.context_dir(&home_env), plain.context_dir(&home_env));
        assert_eq!(named.scripts_dir(&home_env), plain.scripts_dir(&home_env));
        assert_eq!(
            named.state_dir(&home_env).unwrap(),
            plain.state_dir(&home_env).unwrap()
        );
        let dir = named.context_dir(&home_env).unwrap();
        assert!(
            !dir.ends_with("profiles/default"),
            "`default` is not a profile directory: {}",
            dir.display()
        );
    }

    // `#535`: the line editor walks text looking for one section's keys, and `[[provider.route]]`
    // carries the same key names as `[provider]` (a route is a whole provider config). An array
    // header that did not end the section let `config unset provider.timeout_secs` comment out a
    // *route's* key, save the file and report success.
    // ---------------------------------------------------------------------------------------

    /// `[provider]` says nothing about `timeout_secs`; the first route does. That is the shape the
    /// bug needed: a key the section does not set but a route does, which the walker used to find
    /// inside `[[provider.route]]` and edit there.
    const ROUTED: &str = "\
[provider]
base_url = \"http://127.0.0.1:8080/v1\"

[[provider.route]]
name = \"slow\"
base_url = \"http://gpu-box:8000/v1\"
model = \"m\"
timeout_secs = 900
";

    #[test]
    fn an_array_header_ends_the_section_above_it() {
        assert_eq!(
            toml_value(ROUTED, "provider", "timeout_secs"),
            None,
            "the route's key is not `[provider]`'s"
        );

        // Unsetting what `[provider]` does not set is a no-op, and the route keeps its line.
        let unset = toml_comment_out(ROUTED, "provider", "timeout_secs");
        assert_eq!(unset, ROUTED, "nothing in `[provider]` to comment out");

        // Setting it writes under `[provider]` — not over the route's 900, which is what the
        // walker used to do while reporting success.
        let set = toml_set_value(ROUTED, "provider", "timeout_secs", "45");
        let (provider, routes) = set.split_once("[[provider.route]]").unwrap();
        assert!(
            provider.contains("timeout_secs = 45"),
            "written under `[provider]`: {set}"
        );
        assert!(
            routes.contains("timeout_secs = 900"),
            "the route keeps its own timeout: {set}"
        );
    }

    #[test]
    fn a_key_the_section_does_not_have_yet_is_added_under_its_own_header() {
        let set = toml_set_string(ROUTED, "provider", "api_key_env", "LOCAL_KEY");
        let (provider, routes) = set.split_once("[[provider.route]]").unwrap();
        assert!(
            provider.contains("api_key_env = \"LOCAL_KEY\""),
            "added under `[provider]`, not inside a route: {set}"
        );
        assert!(
            !routes.contains("api_key_env"),
            "the route is untouched: {set}"
        );
    }

    #[test]
    fn a_header_is_classified_by_what_it_names() {
        assert!(matches!(
            classify("[provider]"),
            Header::Section("provider")
        ));
        assert!(matches!(classify("[[provider.route]]"), Header::Array));
        assert!(matches!(classify("[a.b]"), Header::Section("a.b")));
        // `#2786`: `[ spaced ]` is a valid TOML 1.0 header for the section `spaced` — `toml` reads
        // it as `{ spaced = { … } }` — so this used to be the wrong answer, not the right one.
        assert!(matches!(classify("[ spaced ]"), Header::Section("spaced")));
        assert!(matches!(classify("[]"), Header::Other));
        assert!(matches!(classify("[provider"), Header::Other));
        assert!(matches!(classify("key = 1"), Header::Other));
        assert_eq!(header_state("[provider]", "provider"), Some(true));
        assert_eq!(header_state("[[provider.route]]", "provider"), Some(false));
        assert_eq!(header_state("key = 1", "provider"), None);
    }

    /// `#541`: a tool name is the server's word, not a TOML key.
    #[test]
    fn an_mcp_tool_name_with_a_dot_or_a_space_is_quoted() {
        let spec: crate::mcp::Spec = toml::from_str(
            "name = \"srv\"\ncommand = \"x\"\n\
             policies = { \"a.b\" = \"allow\", \"read text\" = \"deny\" }\n",
        )
        .unwrap();
        let out = render_mcp_entry(&spec);
        assert!(out.contains("\"a.b\" = \"allow\""), "{out}");
        assert!(out.contains("\"read text\" = \"deny\""), "{out}");
        // The point of quoting is that the file this writes is a file the loader reads again.
        // `render_mcp_entry` starts with the `[[mcp]]` header, which belongs to the file rather
        // than to the entry: the loader is handed the block without it.
        let body = out.lines().skip(1).collect::<Vec<_>>().join("\n");
        let back: crate::mcp::Spec = toml::from_str(&body).unwrap();
        assert_eq!(back.policies.get("a.b"), Some(&Policy::Allow));
        assert_eq!(back.policies.get("read text"), Some(&Policy::Deny));
    }

    /// `#803`: `auth = "oauth"` renders, reads back, and the default stays quiet — a static entry
    /// prints no word, so every file written before this build reads the same after it.
    #[test]
    fn an_oauth_entry_renders_its_auth_word_and_reads_back() {
        let spec: crate::mcp::Spec = toml::from_str(
            "name = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\nauth = \"oauth\"\n",
        )
        .unwrap();
        assert_eq!(spec.auth, crate::mcp::AuthMode::OAuth);
        let out = render_mcp_entry(&spec);
        assert!(out.contains("auth = \"oauth\""), "{out}");
        let mut quiet = spec.clone();
        quiet.auth = crate::mcp::AuthMode::Static;
        let quiet_out = render_mcp_entry(&quiet);
        assert!(
            !quiet_out.contains("auth"),
            "the default is not printed: {quiet_out}"
        );
        // The point of the round trip: the block the file gets is the entry the loader reads.
        let body = out.lines().skip(1).collect::<Vec<_>>().join("\n");
        let back: crate::mcp::Spec = toml::from_str(&body).unwrap();
        assert_eq!(back.auth, crate::mcp::AuthMode::OAuth);
    }

    use super::*;
    use std::collections::HashMap;

    /// The shipped config, generated — the fixture every test about the file itself starts from.
    fn starter() -> String {
        starter_config().expect("the starter config generates")
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    /// Load `text` as a config file exactly as the binary would, and say what happened.
    fn load_hooks(text: &str) -> std::result::Result<Config, String> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        let env = env_of(&[("HOME", tmp.path().to_str().unwrap())]);
        Config::load_with_profile(Some(&path), None, &env).map_err(|e| e.to_string())
    }

    #[test]
    fn the_memory_and_the_filter_are_on_by_default_when_there_is_no_hooks_section() {
        let want = crate::hooks::DEFAULT_ORDER;
        let c = load_hooks("[agent]\nmax_iterations = 3\n").unwrap();
        assert_eq!(c.hooks.order, want);
        assert_eq!(Config::default().hooks.order, want);
        let c = load_hooks("").unwrap();
        assert_eq!(c.hooks.order, want);
        assert!(
            !want.contains(&"recall-sessions"),
            "a new session is a new session: recall is opt-in, and `session_search` is how the \
             agent reaches the archive"
        );
    }

    #[test]
    fn an_empty_order_turns_every_hook_off() {
        let c = load_hooks("[hooks]\norder = []\n").unwrap();
        assert!(c.hooks.order.is_empty());
    }

    #[test]
    fn a_settings_table_alone_keeps_the_default_order() {
        let c = load_hooks("[hooks.redact-secrets]\nallow = [\"fixture-key\"]\n").unwrap();
        assert_eq!(c.hooks.order, crate::hooks::DEFAULT_ORDER);
    }

    #[test]
    fn a_hook_name_this_build_does_not_have_is_refused_and_the_real_ones_are_listed() {
        let err =
            load_hooks("[hooks]\norder = [\"redact-secrets\", \"redact-secret\"]\n").unwrap_err();
        assert!(err.contains("`redact-secret`"), "{err}");
        assert!(
            err.contains("Hooks that exist: recall-sessions, redact-secrets"),
            "{err}"
        );
        assert!(err.contains("config.toml"), "the file is named: {err}");
    }

    #[test]
    fn a_settings_table_for_a_hook_that_is_not_in_order_is_refused() {
        let err =
            load_hooks("[hooks]\norder = []\n[hooks.redact-secrets]\nallow = []\n").unwrap_err();
        assert!(err.contains("[hooks.redact-secrets]"), "{err}");
        assert!(err.contains("never run"), "{err}");
        assert!(err.contains("Add \"redact-secrets\" to order"), "{err}");
    }

    #[test]
    fn a_settings_table_for_a_hook_that_does_not_exist_is_refused() {
        let err = load_hooks("[hooks.nope]\nx = 1\n").unwrap_err();
        assert!(err.contains("[hooks.nope]"), "{err}");
        assert!(err.contains("Hooks that exist"), "{err}");
    }

    #[test]
    fn an_unknown_key_in_a_hooks_table_is_refused_and_the_known_ones_are_listed() {
        let err = load_hooks("[hooks.redact-secrets]\nalow = [\"x\"]\n").unwrap_err();
        assert!(err.contains("unknown key `alow`"), "{err}");
        assert!(err.contains("accepts: allow"), "{err}");
    }

    #[test]
    fn a_stray_key_directly_under_hooks_is_refused() {
        let err = load_hooks("[hooks]\nenabled = true\n").unwrap_err();
        assert!(err.contains("`enabled`"), "{err}");
        assert!(err.contains("`order`"), "{err}");
    }

    #[test]
    fn a_hook_listed_twice_and_a_malformed_allow_list_are_refused() {
        let err =
            load_hooks("[hooks]\norder = [\"redact-secrets\", \"redact-secrets\"]\n").unwrap_err();
        assert!(err.contains("twice"), "{err}");
        let err = load_hooks("[hooks.redact-secrets]\nallow = \"x\"\n").unwrap_err();
        assert!(err.contains("must be a list of strings"), "{err}");
        let err = load_hooks("[hooks.redact-secrets]\nallow = [\"\"]\n").unwrap_err();
        assert!(err.contains("empty string"), "{err}");
        let err = load_hooks("[hooks.redact-secrets]\nallow = [1]\n").unwrap_err();
        assert!(err.contains("only strings"), "{err}");
    }

    #[test]
    fn a_profile_overlay_that_breaks_the_hooks_section_is_blamed_on_the_overlay() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join(".eclipse");
        std::fs::create_dir_all(dir.join("profiles/work")).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "[hooks]\norder = [\"redact-secrets\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("profiles/work/config.toml"),
            "[hooks]\norder = [\"typo\"]\n",
        )
        .unwrap();
        let env = env_of(&[("HOME", home.to_str().unwrap())]);
        let err = Config::load_with_profile(None, Some("work"), &env)
            .unwrap_err()
            .to_string();
        assert!(err.contains("profiles/work/config.toml"), "{err}");
        assert!(err.contains("`typo`"), "{err}");
    }

    /// An empty value is "not in use", and it has to be true in one place: a shipped `.env` names
    /// every variable and sets none of them, so `NAME=` has to read as absent — in the loader that
    /// resolves `${VAR}`, in the token the dashboard needs, and not one call site at a time.
    #[test]
    fn an_empty_value_is_not_a_value_in_the_dotenv() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join(".eclipse")).unwrap();
        let path = home.join(".eclipse/.env");
        std::fs::write(
            &path,
            "ECLIPSE_API_KEY=\nECLIPSE_MODEL=m\nECLIPSE_WEB_AUTH_TOKEN=\n",
        )
        .unwrap();
        let home_s = home.to_str().unwrap().to_string();
        let env = env_of(&[("HOME", &home_s)]);
        let loaded = Dotenv::load(&env, None).unwrap();
        assert_eq!(
            loaded.values.get("ECLIPSE_MODEL").map(String::as_str),
            Some("m")
        );
        assert!(
            !loaded.values.contains_key("ECLIPSE_API_KEY"),
            "an empty assignment is absent: {:?}",
            loaded.values.keys().collect::<Vec<_>>()
        );
        assert!(!loaded.values.contains_key("ECLIPSE_WEB_AUTH_TOKEN"));
    }

    /// A later line still wins even when it empties a key: "this host does not use it" is a thing
    /// a profile's `.env` has to be able to say about the shared one.
    #[test]
    fn a_later_empty_assignment_unsets_an_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join(".eclipse").join("profiles/work")).unwrap();
        std::fs::write(home.join(".eclipse/.env"), "ECLIPSE_MODEL=big\n").unwrap();
        std::fs::write(home.join(".eclipse/profiles/work/.env"), "ECLIPSE_MODEL=\n").unwrap();
        let home_s = home.to_str().unwrap().to_string();
        let env = env_of(&[("HOME", &home_s)]);
        let loaded = Dotenv::load(&env, Some("work")).unwrap();
        assert_eq!(loaded.files.len(), 2);
        assert_eq!(loaded.values.get("ECLIPSE_MODEL"), None);
    }

    /// The shipped `.env` is a directory of what can be set: every variable the build reads from
    /// it, nothing set, and the token the dashboard cannot invent for you.
    #[test]
    fn the_starter_env_lists_every_variable_and_sets_none_of_them() {
        let text = starter_env("tok");
        for name in ENV_TEMPLATE {
            assert!(
                text.contains(&format!("\n{name}=")),
                "`{name}` is in the shipped .env"
            );
        }
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let (name, value) = line.split_once('=').expect("KEY=VALUE");
            if name == "ECLIPSE_WEB_AUTH_TOKEN" {
                assert_eq!(value, "tok", "the one value a first install cannot invent");
            } else {
                assert!(value.is_empty(), "`{name}` ships unset, found `{value}`");
            }
        }
    }

    /// The classification is exhaustive against the source, not against a list beside it: a new
    /// `ECLIPSE_*` variable has to be decided on — shipped, shell-only, or internal — before it
    /// compiles past this test. Without it the shipped `.env` silently stops being complete.
    #[test]
    fn every_environment_variable_the_build_reads_is_classified() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut seen = Vec::new();
        let mut dirs = vec![
            root.join("eclipse-core/src"),
            root.join("eclipse-cli/src"),
            root.join("eclipse-web/src"),
        ];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                for name in env_names(&text) {
                    if !seen.contains(&name) {
                        seen.push(name);
                    }
                }
            }
        }
        assert!(seen.len() > 10, "the scan found the variables: {seen:?}");
        for name in &seen {
            let known = ENV_TEMPLATE.contains(&name.as_str())
                || ENV_SHELL_ONLY.contains(&name.as_str())
                || ENV_INTERNAL.contains(&name.as_str());
            assert!(
                known,
                "`{name}` is read by the build and is in none of ENV_TEMPLATE, ENV_SHELL_ONLY, ENV_INTERNAL"
            );
        }
        // And the other direction: a name in the template has to be one something acts on — read
        // by the build, or interpolated by the config the build ships. A variable nobody consumes
        // is a line in a secrets file that does nothing, which reads as a setting that is broken.
        let shipped = starter();
        for name in ENV_TEMPLATE {
            let read = seen.iter().any(|s| s == name);
            let interpolated = shipped.contains(&format!("${{{name}"));
            assert!(
                read || interpolated,
                "`{name}` is in the shipped .env and nothing reads or interpolates it"
            );
        }
    }

    /// The manual's environment table and the `.env` template describe the same set: a name in
    /// one and not the other is either a variable nobody can look up or a paragraph about a
    /// variable that does not exist.
    #[test]
    fn every_classified_variable_has_a_description() {
        let classified: Vec<&str> = ENV_TEMPLATE
            .iter()
            .chain(ENV_SHELL_ONLY)
            .chain(ENV_INTERNAL)
            .copied()
            .collect();
        for name in &classified {
            assert!(
                !env_about(name).is_empty(),
                "`{name}` is classified and has no line in ENV_ABOUT"
            );
        }
        for (name, about) in ENV_ABOUT {
            assert!(
                classified.contains(name),
                "ENV_ABOUT explains `{name}`, which the build does not read"
            );
            assert!(
                about.len() > 30 && !about.ends_with('.'),
                "one sentence, no full stop: {about}"
            );
        }
    }

    /// Every `"ECLIPSE_…"` literal in a source file, quoted form only (a doc comment naming one is
    /// prose, not a read).
    fn env_names(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some(at) = rest.find("\"ECLIPSE_") {
            let after = &rest[at + 1..];
            let Some(end) = after.find('"') else {
                break;
            };
            let name = &after[..end];
            // A name, not a prefix: `"ECLIPSE_"` used to build one at run time ends in an
            // underscore, and this scanner's own search literal is in the tree it scans.
            let complete = name
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
            if complete
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            {
                out.push(name.to_string());
            }
            rest = &after[end + 1..];
        }
        out
    }

    #[test]
    fn an_empty_optional_string_loads_as_unset() {
        // The shipped spelling of a secret is `${VAR:-}`, which resolves to "" when the variable
        // is absent — and "" has to mean "no secret", not "an empty one".
        let c = Config::from_toml_str(
            "[provider]\napi_key = \"\"\napi_key_env = \"\"\nmodel = \"m\"\n[web]\nauth_token = \"\"\n",
        )
        .unwrap();
        assert_eq!(c.provider.api_key, None);
        assert_eq!(c.provider.api_key_env, None);
        assert_eq!(c.web.auth_token, None);
        // A path is not an option and "" is already its absent state.
        assert_eq!(c.provider.model, "m");
        // The shipped spelling is `${VAR:-}`, and that resolves through the *loader* — an absent
        // variable is no key, not the string with the braces left in it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[provider]\napi_key = \"${NOT_SET_ANYWHERE:-}\"\n").unwrap();
        let from_var = Config::load_with(Some(&path), &env_of(&[])).unwrap();
        assert_eq!(
            from_var.provider.api_key, None,
            "an absent variable is no key"
        );
    }

    /// The file ships every setting and no prose, and it is the schema's own file: the assertion
    /// is against the catalogue, not against a list written here, so a field added to a struct
    /// cannot reach this build without reaching the next install's config.
    #[test]
    fn the_starter_config_carries_every_setting_the_build_reads() {
        let text = starter();
        let c = parse_text(&text).unwrap();
        let settings = Config::default().settings();
        assert!(
            settings.len() > 80,
            "the catalogue is the yardstick: {settings:?}"
        );
        for setting in &settings {
            let key = setting.key.clone();
            let present = text.lines().any(|l| {
                l.trim_start_matches("# ")
                    .trim_start()
                    .starts_with(&format!("{key} ="))
            });
            assert!(
                present,
                "[{}] `{key}` is missing from the shipped file:\n{text}",
                setting.section
            );
        }
        // No prose: the header is three lines, and every other comment is a `key =` that is not
        // in use. A paragraph in this file is the thing the manual exists to replace.
        for line in text.lines().filter(|l| l.starts_with('#')) {
            assert!(
                line.starts_with("# ") && line[2..].contains(" =") || line.len() < 120,
                "a comment in the settings file should be a key, not a sentence: {line}"
            );
        }
        let prose = text
            .lines()
            .filter(|l| l.starts_with('#') && !l[1..].trim_start().contains(" ="))
            .count();
        assert!(prose <= 3, "only the three header lines: {prose}");
        // It loads, and the hooks block it writes is the order this build actually defaults to.
        assert_eq!(c.hooks.order, crate::hooks::DEFAULT_ORDER);
        assert_eq!(c.hooks.order, Config::default().hooks.order);
        assert!(c.hooks.settings.contains_key("redact-secrets"));
        crate::hooks::validate(&c.hooks).expect("the starter config's hooks validate");
        assert!(
            !c.hooks.settings.contains_key("recall-sessions"),
            "a settings table for a hook that is not in `order` cannot run"
        );
        // And every key in it is one the build reads: a config that answers "nothing reads this"
        // about its own file is a config that teaches people to ignore the checker.
        let value: toml::Value = toml::from_str(&text).unwrap();
        let unknown = c.unknown_keys(&value);
        assert!(
            unknown.is_empty(),
            "unknown keys in the shipped file: {unknown:?}"
        );
        assert_eq!(
            c.config_version, CONFIG_VERSION,
            "the file stamps its shape"
        );
    }

    /// `#539`: an `[[mcp]]` entry keeps its endpoint under the bare key `url`, which `is_url_key` did
    /// not match — so basic-auth userinfo and a `?token=` went into a printout documented as safe to
    /// paste into an issue.
    #[test]
    fn config_show_scrubs_credentials_carried_in_an_mcp_url() {
        let c = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\n\n\
             [[mcp]]\nname = \"gh\"\ntransport = \"http\"\n\
             url = \"https://user:pw@example.test/mcp?token=abc&limit=5\"\n\n\
             [[mcp]]\nname = \"plain\"\ntransport = \"http\"\n\
             url = \"https://example.test/mcp\"\n",
        )
        .unwrap();
        let shown = c.to_toml_redacted().unwrap();
        assert!(!shown.contains("pw"), "the password is gone: {shown}");
        assert!(!shown.contains("abc"), "the token is gone: {shown}");
        assert!(
            shown.contains("https://<redacted>@example.test/mcp"),
            "the shape is kept, the credentials are not: {shown}"
        );
        assert!(
            shown.contains("token=<redacted>"),
            "the parameter name stays, its value does not: {shown}"
        );
        assert!(
            shown.contains("limit=5"),
            "a parameter that is not a secret is not touched: {shown}"
        );
        assert!(
            shown.contains("url = \"https://example.test/mcp\""),
            "an endpoint with no credentials in it reads exactly as written: {shown}"
        );
    }

    #[test]
    fn the_hooks_section_survives_a_round_trip_through_the_redacted_printout() {
        let c = load_hooks(
            "[hooks]\norder = [\"redact-secrets\"]\n[hooks.redact-secrets]\nallow = [\"fx\"]\n",
        )
        .unwrap();
        let shown = c.to_toml_redacted().unwrap();
        let again = Config::from_toml_str(&shown).unwrap();
        assert_eq!(again.hooks, c.hooks);
    }

    #[test]
    fn defaults_have_no_endpoint_or_key() {
        let c = Config::default();
        assert!(c.provider.base_url.is_empty());
        assert!(c.provider.api_key.is_none());
        assert!(c.require_provider().is_err());
        // The file tools confine every path themselves, so the default is not to ask; the shell
        // asks, but only about commands that cannot be undone.
        assert_eq!(c.tools.write_file, Policy::Allow);
        assert_eq!(c.tools.shell, Policy::Ask);
        assert_eq!(c.tools.shell_ask, ShellAsk::Dangerous);
    }

    #[test]
    fn cli_section_defaults_and_parses() {
        // Absent: the documented defaults, and `None` meaning "decide from the stream".
        let d = Config::from_toml_str("").unwrap().cli;
        assert_eq!(d.color, None);
        assert_eq!(d.markdown, None);
        assert_eq!(d.approval, Approval::Ask);
        assert_eq!(d.history_size, 1000);

        let c = Config::from_toml_str(
            "[cli]\ncolor = false\nmarkdown = true\napproval = \"auto\"\nhistory_size = 50\n",
        )
        .unwrap()
        .cli;
        assert_eq!(c.color, Some(false));
        assert_eq!(c.markdown, Some(true));
        assert_eq!(c.approval, Approval::Auto);
        assert_eq!(c.history_size, 50);
    }

    /// `#825`: the ceiling on a card is a setting, and `0` is "no ceiling" — the spelling every
    /// other limit in this file uses — not "give up immediately". Before the key, only the
    /// dashboard had one (120 s) and the terminal had none.
    #[test]
    fn the_approval_timeout_is_a_setting_where_zero_waits_forever() {
        let d = CliConfig::default();
        assert_eq!(d.approval_timeout_secs, DEFAULT_APPROVAL_TIMEOUT_SECS);
        assert_eq!(
            d.approval_timeout(),
            Some(std::time::Duration::from_secs(120))
        );

        let c = Config::from_toml_str("[cli]\napproval_timeout_secs = 45\n")
            .unwrap()
            .cli;
        assert_eq!(
            c.approval_timeout(),
            Some(std::time::Duration::from_secs(45))
        );

        let c = Config::from_toml_str("[cli]\napproval_timeout_secs = 0\n")
            .unwrap()
            .cli;
        assert_eq!(c.approval_timeout(), None, "0 is no ceiling, not a no");
    }

    /// A `[generation.gpu]` table that sets only the hook pair takes its timeout from the shipped
    /// default. A derived `Default` left it at 0, which `validate` refuses — so the file loaded
    /// fine as written by hand and then refused to load at all once the key existed.
    #[test]
    fn a_gpu_hook_table_without_a_timeout_loads_with_the_shipped_default() {
        let cfg = Config::from_toml_str(
            "[generation.gpu]\npre_render = [\"true\"]\npost_render = [\"true\"]\n",
        )
        .expect("a hook pair with no timeout has to load");
        assert_eq!(
            cfg.generation.gpu.timeout_secs, DEFAULT_GPU_HOOK_TIMEOUT_SECS,
            "the shipped default is what a file that omits the key gets"
        );
        assert_eq!(
            GenerationGpuConfig::default().timeout_secs,
            DEFAULT_GPU_HOOK_TIMEOUT_SECS
        );
    }

    #[test]
    fn an_unknown_approval_is_an_error_rather_than_a_silent_ask() {
        // Guessing here would mean either prompting someone who asked not to be prompted, or
        // not prompting someone who asked to be. Refuse instead.
        let err = Config::from_toml_str("[cli]\napproval = \"sometimes\"\n").unwrap_err();
        assert!(err.contains("approval"), "{err}");
    }

    /// `#1322`: how the MCP startup block is drawn. `lines` is the default and is what every earlier
    /// release printed, so a file that says nothing cannot change by being old; an unknown word is
    /// refused rather than silently read as the default.
    #[test]
    fn mcp_startup_parses_the_three_words_and_refuses_the_fourth() {
        let c = Config::from_toml_str("[cli]\nmcp_startup = \"off\"\n").unwrap();
        assert_eq!(c.cli.mcp_startup, McpStartup::Off);
        let c = Config::from_toml_str("[cli]\nmcp_startup = \"summary\"\n").unwrap();
        assert_eq!(c.cli.mcp_startup, McpStartup::Summary);

        let d = Config::from_toml_str("").unwrap();
        assert_eq!(d.cli.mcp_startup, McpStartup::Lines);
        assert_eq!(d.cli.mcp_startup.word(), "lines");

        let err = Config::from_toml_str("[cli]\nmcp_startup = \"quiet\"\n").unwrap_err();
        assert!(err.contains("mcp_startup"), "{err}");
    }

    /// `[cli] reasoning_display` and `[web] reasoning_display`: the file's own default for
    /// what a surface draws. `folded` is the default and means exactly what every surface drew
    /// before the key existed.
    #[test]
    fn reasoning_display_parses_the_three_words_and_refuses_the_fourth() {
        let c = Config::from_toml_str("[cli]\nreasoning_display = \"hidden\"\n").unwrap();
        assert_eq!(c.cli.reasoning_display, ReasoningDisplay::Hidden);
        let c = Config::from_toml_str("[web]\nreasoning_display = \"full\"\n").unwrap();
        assert_eq!(c.web.reasoning_display, ReasoningDisplay::Full);

        let d = Config::from_toml_str("").unwrap();
        assert_eq!(d.cli.reasoning_display, ReasoningDisplay::Folded);
        assert_eq!(d.web.reasoning_display, ReasoningDisplay::Folded);

        // An unknown word is refused, naming the three the key takes — the same sentence the
        // settings form and `config set` echo.
        let err = Config::from_toml_str("[cli]\nreasoning_display = \"hide\"\n").unwrap_err();
        assert!(err.contains("reasoning_display"), "{err}");
        assert!(err.contains("folded"), "{err}");
        assert!(err.contains("hidden"), "{err}");
        assert!(err.contains("full"), "{err}");
    }

    /// `#1626`: the tool-call display is the reasoning display's own three words, on all three
    /// surfaces that draw a call. `folded` is the default and means exactly what every surface
    /// drew before the key existed — the display is wanted; the key exists to let it be quieted.
    #[test]
    fn tool_display_parses_the_three_words_and_refuses_the_fourth() {
        let c = Config::from_toml_str("[cli]\ntool_display = \"hidden\"\n").unwrap();
        assert_eq!(c.cli.tool_display, ToolDisplay::Hidden);
        let c = Config::from_toml_str("[web]\ntool_display = \"full\"\n").unwrap();
        assert_eq!(c.web.tool_display, ToolDisplay::Full);
        let c = Config::from_toml_str("[gateway]\ntool_display = \"hidden\"\n").unwrap();
        assert_eq!(c.gateway.tool_display, ToolDisplay::Hidden);

        let d = Config::from_toml_str("").unwrap();
        assert_eq!(d.cli.tool_display, ToolDisplay::Folded);
        assert_eq!(d.web.tool_display, ToolDisplay::Folded);
        assert_eq!(d.gateway.tool_display, ToolDisplay::Folded);

        // An unknown word is refused, naming the three the key takes.
        let err = Config::from_toml_str("[cli]\ntool_display = \"hush\"\n").unwrap_err();
        assert!(err.contains("tool_display"), "{err}");
        assert!(err.contains("folded"), "{err}");
        assert!(err.contains("full"), "{err}");
        assert!(err.contains("hidden"), "{err}");

        // `#1626`: hiding a call is a display choice, not a deletion — the word says so, which is
        // the same promise `reasoning_display = hidden` makes.
        assert_eq!(ToolDisplay::Hidden.word(), "hidden");
    }

    /// `#2508`: `[gateway] progress_display` is the dial for the block itself, in the same three-word
    /// shape as every other display key. `full` is the default and draws exactly what shipped
    /// before the key; `quiet` and `off` are the two quieter words, and a fourth is refused naming
    /// the three that exist.
    #[test]
    fn progress_display_parses_its_three_words_and_refuses_a_fourth() {
        let c = Config::from_toml_str("[gateway]\nprogress_display = \"quiet\"\n").unwrap();
        assert_eq!(c.gateway.progress_display, ProgressDisplay::Quiet);
        let c = Config::from_toml_str("[gateway]\nprogress_display = \"off\"\n").unwrap();
        assert_eq!(c.gateway.progress_display, ProgressDisplay::Off);
        assert_eq!(
            Config::from_toml_str("").unwrap().gateway.progress_display,
            ProgressDisplay::Full,
            "the block every release before the key drew is what a file that says nothing gets"
        );

        let err = Config::from_toml_str("[gateway]\nprogress_display = \"hush\"\n").unwrap_err();
        assert!(err.contains("progress_display"), "{err}");
        for word in ["full", "quiet", "off"] {
            assert!(err.contains(word), "the refusal names `{word}`: {err}");
        }
        assert_eq!(ProgressDisplay::Off.word(), "off");
        assert_eq!(ProgressDisplay::Quiet.word(), "quiet");
    }

    /// `#813`: the terminal is off unless the file asks for it, and a file that asks keeps the
    /// answer. The starter spells the default out, so a person reading `config.toml` sees that
    /// the key exists and that it is `false` rather than having to know it is there at all.
    #[test]
    fn the_terminal_is_off_unless_the_config_asks_for_it() {
        assert!(
            !Config::default().web.terminal,
            "a mode nobody can see is off"
        );
        let c = Config::from_toml_str("[web]\nterminal = true\n").unwrap();
        assert!(c.web.terminal, "the file asked for it");
        let c = Config::from_toml_str("[web]\nport = 8787\n").unwrap();
        assert!(!c.web.terminal, "absent reads as off, not as an error");

        let text = starter_config().expect("the starter writes");
        assert!(
            text.contains("\nterminal = false\n"),
            "the starter spells the default out: {text}"
        );
    }

    #[test]
    fn web_section_parses_its_ttl_and_default_profile() {
        let d = Config::from_toml_str("").unwrap().web;
        assert_eq!(d.session_ttl_hours, DEFAULT_SESSION_TTL_HOURS);
        assert_eq!(d.default_profile, None);

        let w = Config::from_toml_str("[web]\nsession_ttl_hours = 1\ndefault_profile = \"work\"\n")
            .unwrap()
            .web;
        assert_eq!(w.session_ttl_hours, 1);
        assert_eq!(w.default_profile.as_deref(), Some("work"));
    }

    /// A `config.toml` on its own has to load: copying the starter file to another host, or
    /// losing `.env`, must not take every command down behind a dashboard credential. The token
    /// loads empty and only the dashboard refuses it.
    #[test]
    fn the_starter_config_loads_without_a_dotenv_and_leaves_the_token_unset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, starter()).unwrap();
        // `|_| None` is the whole environment: nothing set, and no config dir to find a `.env`
        // in, which is exactly what a copied file sees on a new machine.
        let c = Config::load_with(Some(&path), &|_| None)
            .expect("the starter config loads with no .env at all");
        assert_eq!(
            c.web.auth_token, None,
            "an unset token loads as no token, not as a load error and not as an empty secret"
        );
        assert_eq!(c.provider.model, Config::default().provider.model);
    }

    #[test]
    fn starter_config_parses_and_matches_defaults() {
        let c = Config::from_toml_str(&starter()).unwrap();
        let d = Config::default();
        assert_eq!(c.tools.read_file, d.tools.read_file);
        assert_eq!(c.tools.fetch, d.tools.fetch);
        assert_eq!(c.web.port, d.web.port);
        assert!(c.provider.base_url.is_empty());
    }

    /// `#2594`: the values a person has to be able to see and change are the ones the file states.
    /// The block was already generated from the schema, so this pins the two numbers the issue is
    /// about — a default that drifted from the file would make `config init` a lie.
    #[test]
    fn the_starter_context_block_carries_the_working_defaults() {
        let text = starter();
        let c = Config::from_toml_str(&text).unwrap();
        assert_eq!(
            (c.context.judge_timeout_secs, c.context.handoff_chars),
            (45, 12_000),
            "the starter's own `[context]` block must carry the defaults:\n{text}"
        );
        assert!(
            text.contains("\njudge_timeout_secs = 45\n")
                && text.contains("\nhandoff_chars = 12000\n"),
            "both keys are stated, not commented out:\n{text}"
        );
    }

    #[test]
    fn partial_file_fills_defaults() {
        let c = Config::from_toml_str(
            "[provider]\nbase_url=\"http://x/v1\"\nmodel=\"m\"\n[tools]\nshell=\"deny\"\n",
        )
        .unwrap();
        assert_eq!(c.provider.base_url, "http://x/v1");
        assert_eq!(c.tools.shell, Policy::Deny);
        assert_eq!(c.tools.write_file, Policy::Allow);
        assert_eq!(
            c.agent.max_iterations,
            usize::MAX,
            "no cap unless the box asks for one"
        );
        assert!(c.require_provider().is_ok());

        for word in ["unlimited", "none", "inf", "0", "-1"] {
            let raw = format!("[agent]\nmax_iterations = {word}\n");
            let raw = if word.parse::<i64>().is_ok() {
                raw
            } else {
                format!("[agent]\nmax_iterations = \"{word}\"\n")
            };
            let c = Config::from_toml_str(&raw).unwrap();
            assert_eq!(c.agent.max_iterations, usize::MAX, "`{word}` means no cap");
        }

        let c = Config::from_toml_str("[agent]\nmax_iterations = 12\n").unwrap();
        assert_eq!(c.agent.max_iterations, 12, "a number is a cap");

        let words = Config::from_toml_str("[agent]\nmax_iterations = \"unlimited\"\n").unwrap();
        let printed = toml::to_string(&words).unwrap();
        assert!(
            printed.contains("max_iterations = \"unlimited\""),
            "the schema says the word, not a length: {printed}"
        );

        let refused = Config::from_toml_str("[agent]\nmax_iterations = \"plenty\"\n");
        assert!(
            refused.is_err(),
            "a word that is not one of ours is an error"
        );
    }

    #[test]
    fn unknown_policy_is_rejected() {
        assert!(Config::from_toml_str("[tools]\nshell=\"yolo\"\n").is_err());
    }

    #[test]
    fn env_overrides_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        std::fs::write(
            &p,
            "[provider]\nbase_url=\"http://file/v1\"\nmodel=\"file-model\"\napi_key=\"file-key\"\n",
        )
        .unwrap();
        let env = env_of(&[
            ("ECLIPSE_BASE_URL", "http://env/v1"),
            ("ECLIPSE_API_KEY", "env-key"),
        ]);
        let c = Config::load_with(Some(&p), &env).unwrap();
        assert_eq!(c.provider.base_url, "http://env/v1");
        assert_eq!(c.provider.model, "file-model");
        assert_eq!(c.provider.api_key.as_deref(), Some("env-key"));
    }

    #[test]
    fn api_key_env_indirection() {
        let env = env_of(&[("MY_KEY", "secret")]);
        let mut c = Config::from_toml_str("[provider]\napi_key_env=\"MY_KEY\"\n").unwrap();
        c.apply_env(&env);
        assert_eq!(c.provider.api_key.as_deref(), Some("secret"));
    }

    #[test]
    fn debug_redacts_api_key() {
        let mut c = Config::default();
        c.provider.api_key = Some("hunter2".into());
        assert!(!format!("{c:?}").contains("hunter2"));
    }

    #[test]
    fn debug_and_redacted_toml_hide_web_token() {
        let mut c = Config::default();
        c.web.auth_token = Some("s3cret-token-value".into());
        assert!(!format!("{c:?}").contains("s3cret"));
        assert!(!c.to_toml_redacted().unwrap().contains("s3cret"));
    }

    /// `Config` derives `Debug` and holds the loaded `.env`; the values in it are the whole point of
    /// the file. `config show` was safe, `{cfg:?}` was not — and a panic message or a failing
    /// `assert_eq!` is exactly where it would have gone out.
    #[test]
    fn debug_never_prints_a_dotenv_value() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(".env"),
            "ECLIPSE_API_KEY=dotenvvalue123\nMY_PRIVATE_MIRROR=mirrorvalue456\n",
        )
        .unwrap();
        let cfg_path = root.join("config.toml");
        std::fs::write(
            &cfg_path,
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\napi_key = \"${ECLIPSE_API_KEY}\"\n",
        )
        .unwrap();
        let env = env_of(&[
            ("ECLIPSE_HOME", root.to_str().unwrap()),
            ("HOME", dir.path().to_str().unwrap()),
        ]);

        let cfg = Config::load_with_profile(Some(&cfg_path), None, &env).unwrap();
        let debug = format!("{cfg:?}");
        assert!(
            !debug.contains("dotenvvalue123") && !debug.contains("mirrorvalue456"),
            "the .env values must never be printed: {debug}"
        );
        assert!(debug.contains("ECLIPSE_API_KEY"), "{debug}");
        assert!(debug.contains("Dotenv"), "{debug}");
        // And the token reached the provider, so this is a real loaded .env, not an empty one.
        assert_eq!(cfg.provider.api_key.as_deref(), Some("dotenvvalue123"));
    }

    /// `#1927`: `BrowserConfig`, `MemoryConfig`, `SearchConfig`, `UpdateConfig` and `BotConfig`
    /// derived `Debug` while their siblings scrubbed themselves, so a `{cfg:?}` in a panic message
    /// printed `browser.token` and whatever credential a bank, a search or a mirror URL carries.
    #[test]
    fn a_debug_printout_scrubs_the_browser_bank_search_and_update_credentials() {
        let mut c = Config::default();
        c.browser.url = "http://browser.internal:9222".into();
        c.browser.token = "browser-token-value".into();
        c.memory.bank_url = "https://bank-user:bank-password@bank.internal".into();
        c.search.url = "https://searx.internal/search?key=search-secret".into();
        c.update.remote =
            Some("https://mirror.internal/releases?access_token=mirror-secret".into());
        c.update.releases = Some("https://mirror.internal/api".into());
        c.bots.insert(
            "work".into(),
            BotConfig {
                token: Some("bot-token-value".into()),
                ..Default::default()
            },
        );

        let debug = format!("{c:?}");
        for secret in [
            "browser-token-value",
            "bank-password",
            "search-secret",
            "mirror-secret",
            "bot-token-value",
        ] {
            assert!(
                !debug.contains(secret),
                "a credential reached the printout: {debug}"
            );
        }
        // The shape is what makes the printout useful, so it survives.
        assert!(debug.contains("browser.internal:9222"), "{debug}");
        assert!(debug.contains("bank.internal"), "{debug}");
    }

    #[test]
    fn redacted_toml_hides_key_and_round_trips() {
        let mut c = Config::default();
        c.provider.api_key = Some("hunter2".into());
        c.provider.model = "m".into();
        let t = c.to_toml_redacted().unwrap();
        assert!(!t.contains("hunter2"));
        assert_eq!(Config::from_toml_str(&t).unwrap().provider.model, "m");
    }

    /// The update track is a word in the file and a branch in the code: `release` and `main` are
    /// one ref, which is why the key names a track. `develop` was the second word of the
    /// two-branch model and is gone with the branch: a file still carrying it is a parse error,
    /// never a silent fall back to the release track.
    #[test]
    fn the_update_track_names_a_branch_and_takes_one_word() {
        assert_eq!(Config::default().update.track, Track::Release);
        assert_eq!(Track::Release.branch(), "main");
        assert_eq!(Track::Release.label(), "release");
        let cfg = Config::from_toml_str("[update]\ntrack = \"release\"\n").unwrap();
        assert_eq!(cfg.update.track, Track::Release);
        for word in ["develop", "main"] {
            let err = Config::from_toml_str(&format!("[update]\ntrack = \"{word}\"\n"))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(word) && err.contains("release"),
                "the refusal names the word it read and the one it takes: {err}"
            );
        }
    }

    /// A URL is printed as it is, because that is how you check what you configured — but a URL can
    /// carry a secret, and both legitimate spellings were printed verbatim by `config show`.
    #[test]
    fn a_url_keeps_its_shape_and_loses_its_secrets() {
        let mut c = Config::default();
        c.provider.base_url = "https://user:hunter2@gw.internal/v1".into();
        c.update.remote =
            Some("https://mirror.internal/releases?access_token=abc123&page=2".into());
        c.update.releases = Some("https://mirror.internal/api#frag".into());

        let t = c.to_toml_redacted().unwrap();
        assert!(
            !t.contains("hunter2") && !t.contains("abc123"),
            "the secrets are gone: {t}"
        );
        // The shape survives: scheme, host, path, and the *names* of the parameters.
        assert!(
            t.contains("https://<redacted>@gw.internal/v1"),
            "the userinfo is replaced, not the URL: {t}"
        );
        assert!(
            t.contains("access_token=<redacted>&page=2"),
            "the secret parameter keeps its name and loses its value: {t}"
        );
        assert!(t.contains("https://mirror.internal/api#frag"), "{t}");

        // And the same URL is not the one place a secret survives: `{cfg:?}` scrubs it too.
        let debug = format!("{c:?}");
        assert!(!debug.contains("hunter2"), "{debug}");

        // A URL with nothing secret in it is left exactly as written.
        let plain = Config::default();
        assert!(plain
            .to_toml_redacted()
            .unwrap()
            .contains(&plain.provider.base_url));
    }

    #[test]
    fn one_root_layout() {
        // One directory, everything in it. Deliberately not XDG: the reason is in `home_root`.
        let env = env_of(&[("HOME", "/home/u")]);
        assert_eq!(
            config_path(&env).unwrap(),
            PathBuf::from("/home/u/.eclipse/config.toml")
        );
        assert_eq!(
            Config::default().sessions_dir(&env).unwrap(),
            PathBuf::from("/home/u/.eclipse/state/sessions")
        );
        assert_eq!(
            Config::default().memory_dir(&env).unwrap(),
            PathBuf::from("/home/u/.eclipse/memory")
        );
        // XDG is not consulted, even when it is set: two roots is the thing this layout exists
        // to prevent, and honouring XDG "sometimes" would be the worst of both.
        let env = env_of(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/x/cfg"),
            ("XDG_STATE_HOME", "/x/state"),
        ]);
        assert_eq!(
            config_path(&env).unwrap(),
            PathBuf::from("/home/u/.eclipse/config.toml")
        );
        // ECLIPSE_HOME is the one way to move it.
        let env = env_of(&[("HOME", "/home/u"), ("ECLIPSE_HOME", "/opt/ecl")]);
        assert_eq!(
            config_path(&env).unwrap(),
            PathBuf::from("/opt/ecl/config.toml")
        );
    }

    #[test]
    fn missing_default_file_is_ok_but_explicit_missing_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_of(&[("HOME", dir.path().to_str().unwrap())]);
        assert!(Config::load_with(None, &env).is_ok());
        assert!(Config::load_with(Some(&dir.path().join("nope.toml")), &env).is_err());
    }

    #[test]
    fn auto_prune_is_off_by_default_and_can_be_enabled() {
        assert!(!Config::default().sessions.auto_prune);
        let c = Config::from_toml_str("[sessions]\nauto_prune = true\nretention_keep_count = 5\n")
            .unwrap();
        assert!(c.sessions.auto_prune);
        assert_eq!(c.sessions.retention_keep_count, 5);
    }

    #[test]
    fn sessions_dir_expands_tilde() {
        let env = env_of(&[("HOME", "/home/u")]);
        let mut c = Config::default();
        c.sessions.dir = Some("~/s".into());
        assert_eq!(c.sessions_dir(&env).unwrap(), PathBuf::from("/home/u/s"));
    }

    #[test]
    fn config_init_writes_a_private_dotenv_and_the_config_refers_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a/b/config.toml");
        let env = env_of(&[("ECLIPSE_HOME", dir.path().to_str().unwrap())]);
        let report = write_starter_config(&p, false, &env).unwrap();
        assert!(report.dotenv_written);
        assert_eq!(
            report.dotenv,
            dir.path().join(".env"),
            "the .env goes where the loader reads it, not beside a config elsewhere"
        );

        let dotenv = std::fs::read_to_string(&report.dotenv).unwrap();
        let token = dotenv
            .lines()
            .find_map(|l| l.strip_prefix("ECLIPSE_WEB_AUTH_TOKEN="))
            .expect("the token lives in .env");
        assert_eq!(token.len(), 64, "a generated token, not a placeholder");
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(
            !std::fs::read_to_string(&p).unwrap().contains(token),
            "the config carries the reference, never the secret"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&p, &report.dotenv] {
                assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
        }

        // End to end: the value is resolvable through the chain the loader uses. The config
        // has to sit where the loader looks, or its `.env` is a different file's.
        let root = dir.path().join("root");
        let cfg_dir = root.clone();
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let real = cfg_dir.join("config.toml");
        let env = env_of(&[
            ("ECLIPSE_HOME", root.to_str().unwrap()),
            ("HOME", dir.path().to_str().unwrap()),
        ]);
        let written = write_starter_config(&real, false, &env).unwrap();
        let cfg = Config::load_with_profile(Some(&real), None, &env).unwrap();
        let token = std::fs::read_to_string(&written.dotenv)
            .unwrap()
            .lines()
            .find_map(|l| {
                l.strip_prefix("ECLIPSE_WEB_AUTH_TOKEN=")
                    .map(str::to_string)
            })
            .unwrap();
        assert_eq!(cfg.web.auth_token.as_deref(), Some(token.as_str()));
        assert_eq!(cfg.dotenv.files, vec![written.dotenv]);
    }

    /// A `.env` line with no value is a half-typed line, not a setting: every other layer treats
    /// empty as absent, and the loader used to hand the raw empty string through — which blanked the
    /// key the config file already had and made requests go out unauthenticated.
    #[test]
    fn an_empty_dotenv_value_is_absent_not_an_empty_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(".env"),
            "ECLIPSE_API_KEY=\nECLIPSE_MODEL=\nECLIPSE_BASE_URL=\n",
        )
        .unwrap();
        let cfg_path = root.join("config.toml");
        std::fs::write(
            &cfg_path,
            "[provider]\napi_key = \"sk-from-the-file\"\nmodel = \"keep-me\"\n\
             base_url = \"http://127.0.0.1:9999/v1\"\n",
        )
        .unwrap();
        let env = env_of(&[
            ("ECLIPSE_HOME", root.to_str().unwrap()),
            ("HOME", dir.path().to_str().unwrap()),
        ]);

        let cfg = Config::load_with_profile(Some(&cfg_path), None, &env).unwrap();
        assert_eq!(
            cfg.provider.api_key.as_deref(),
            Some("sk-from-the-file"),
            "an empty .env value must not blank the key"
        );
        assert_eq!(cfg.provider.model, "keep-me", "nor the model");
        assert_eq!(
            cfg.provider.base_url, "http://127.0.0.1:9999/v1",
            "nor the base URL"
        );
    }

    #[test]
    fn context_files_are_seeded_and_existing_ones_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let memory = tmp.path().join("memory");
        let created = seed_context_files(&memory).unwrap();
        assert_eq!(created.len(), 3, "AGENT, USER, MEMORY: {created:?}");
        assert!(memory.join("AGENT.md").exists());
        assert!(memory.join("USER.md").exists());
        assert!(memory.join("MEMORY.md").exists());
        assert_eq!(
            std::fs::read_to_string(memory.join("MEMORY.md")).unwrap(),
            ""
        );

        // Re-run: nothing is overwritten.
        let created = seed_context_files(&memory).unwrap();
        assert!(
            created.is_empty(),
            "existing files are left alone: {created:?}"
        );

        // All three hold an operator's text, not just the one this test used to check: a rewrite
        // of a starter is the failure mode (#295), so the assertion has to be byte for byte on
        // every file that can carry a person's words.
        let written = [
            ("AGENT.md", "run make, no cargo test\n"),
            ("USER.md", "I am the operator; keep it short\n"),
            ("MEMORY.md", "- one durable fact\n"),
        ];
        for (name, body) in written {
            std::fs::write(memory.join(name), body).unwrap();
        }
        let created = seed_context_files(&memory).unwrap();
        assert!(created.is_empty(), "{created:?}");
        for (name, body) in written {
            assert_eq!(
                std::fs::read_to_string(memory.join(name)).unwrap(),
                body,
                "{name} was rewritten"
            );
        }
    }

    /// "Once" is a fact about a directory, not about a process or an install: a profile whose
    /// `memory/` has the files is left alone exactly as the base install is, and a profile that
    /// has never been used is a first install and gets the starters. Seeding one must not touch
    /// the other, which is what makes it safe for `setup` to run against any profile (#295).
    #[test]
    fn a_new_profile_is_a_first_install_and_an_existing_one_is_never_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("memory");
        let lived_in = tmp.path().join("profiles/work/memory");
        let fresh = tmp.path().join("profiles/lab/memory");

        assert_eq!(seed_context_files(&base).unwrap().len(), 3);
        std::fs::write(base.join("USER.md"), "the operator\n").unwrap();

        std::fs::create_dir_all(&lived_in).unwrap();
        for name in ["AGENT.md", "USER.md", "MEMORY.md"] {
            std::fs::write(lived_in.join(name), format!("{name} as it was lived in\n")).unwrap();
        }

        assert!(
            seed_context_files(&lived_in).unwrap().is_empty(),
            "an existing profile's files are not rewritten"
        );
        assert_eq!(
            seed_context_files(&fresh).unwrap().len(),
            3,
            "a profile that has never been used is a first install"
        );

        assert_eq!(
            std::fs::read_to_string(base.join("USER.md")).unwrap(),
            "the operator\n"
        );
        for name in ["AGENT.md", "USER.md", "MEMORY.md"] {
            assert_eq!(
                std::fs::read_to_string(lived_in.join(name)).unwrap(),
                format!("{name} as it was lived in\n")
            );
        }
    }

    /// `--config /other/config.toml`: the config is there, the secrets are in the config
    /// directory. Writing the `.env` beside the config put it where no start would ever read it —
    /// `config init` reported a dashboard token that the next launch did not have.
    #[test]
    fn config_init_puts_the_dotenv_where_a_start_with_that_config_will_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let elsewhere = dir.path().join("other");
        let path = elsewhere.join("config.toml");
        let env = env_of(&[
            ("ECLIPSE_HOME", home.to_str().unwrap()),
            ("HOME", dir.path().to_str().unwrap()),
        ]);

        let report = write_starter_config(&path, false, &env).unwrap();
        let token = std::fs::read_to_string(&report.dotenv)
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("ECLIPSE_WEB_AUTH_TOKEN="))
            .expect("the token lives in .env")
            .to_string();
        assert_eq!(report.dotenv, home.join(".env"));

        let cfg = Config::load_with_profile(Some(&path), None, &env).unwrap();
        assert_eq!(
            cfg.web.auth_token.as_deref(),
            Some(token.as_str()),
            "the token `config init` reported is the token the next start reads"
        );
    }

    #[test]
    fn config_init_refuses_to_overwrite_a_config_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c/config.toml");
        let env = env_of(&[("ECLIPSE_HOME", dir.path().to_str().unwrap())]);
        write_starter_config(&p, false, &env).unwrap();
        assert!(write_starter_config(&p, false, &env).is_err());
    }

    #[test]
    fn config_init_never_overwrites_an_existing_dotenv() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("d/config.toml");
        let env = env_of(&[("ECLIPSE_HOME", dir.path().to_str().unwrap())]);
        let first = write_starter_config(&p, false, &env).unwrap();
        let before = std::fs::read_to_string(&first.dotenv).unwrap();

        // `--force` replaces the config. It is not consent to lose the user's secrets.
        let again = write_starter_config(&p, true, &env).unwrap();
        assert!(!again.dotenv_written);
        assert_eq!(std::fs::read_to_string(&again.dotenv).unwrap(), before);
    }

    /// `#1008`: the write is proved from the text, so nothing has to be written to find out.
    ///
    /// The refusal and the success are the same call, which is the point: a surface that wanted an
    /// answer had to write the file first, and the dashboard did (`#998`).
    #[test]
    fn set_and_prove_returns_the_text_and_what_it_loads_as() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let before = "[provider]\nmodel = \"old\"\n";
        std::fs::write(&path, before).unwrap();
        let env = env_of(&[("HOME", dir.path().to_str().unwrap())]);

        let typed = parse_value("new-model");
        let (edited, cfg) = set_and_prove(before, "provider.model", Some(&typed), |text| {
            Config::load_with_text(Some(&path), None, text, None, &env)
        })
        .unwrap();
        assert!(edited.contains("new-model"), "{edited}");
        assert_eq!(cfg.provider.model, "new-model");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "proving an edit wrote the file"
        );

        // The same call, refused: the loader is the judge, so a value only it rejects comes back as
        // a sentence and the file it would have replaced is untouched.
        let broken = parse_value("[\"nope\"]");
        let err = set_and_prove(before, "provider.fallback", Some(&broken), |text| {
            Config::load_with_text(Some(&path), None, text, None, &env)
        })
        .unwrap_err();
        assert!(err.contains("nothing was saved"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "a refused edit wrote the file"
        );
    }

    /// `#1008`: an overlay text merges over a base text, which is what lets a dashboard prove an
    /// edit to a profile's overlay without saving it first.
    #[test]
    fn load_with_text_merges_an_overlay_text_over_the_base_text() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cfg_dir = home.join(".eclipse");
        std::fs::create_dir_all(cfg_dir.join("profiles/work")).unwrap();
        let base_text = "[provider]\nbase_url = \"http://base/v1\"\nmodel = \"base-model\"\n";
        std::fs::write(cfg_dir.join("config.toml"), base_text).unwrap();
        let env = env_of(&[("HOME", home.to_str().unwrap())]);

        let cfg = Config::load_with_text(
            Some(&cfg_dir.join("config.toml")),
            Some("work"),
            base_text,
            Some("[provider]\nmodel = \"overlay-model\"\n"),
            &env,
        )
        .unwrap();
        // The edited overlay replaced one key and left its siblings alone, exactly as a saved file
        // would have — and no overlay file exists on disk.
        assert_eq!(cfg.provider.model, "overlay-model");
        assert_eq!(cfg.provider.base_url, "http://base/v1");
        assert!(
            !cfg_dir.join("profiles/work/config.toml").exists(),
            "the proof wrote an overlay"
        );
    }

    #[test]
    fn a_profile_overlay_merges_over_the_base_config() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cfg_dir = home.join(".eclipse");
        std::fs::create_dir_all(cfg_dir.join("profiles/work")).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            "[provider]\nbase_url = \"http://base/v1\"\nmodel = \"base-model\"\n\
             temperature = 0.2\n[agent]\nmax_iterations = 7\n",
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join("profiles/work/config.toml"),
            "[provider]\nmodel = \"work-model\"\n",
        )
        .unwrap();
        let env = env_of(&[("HOME", home.to_str().unwrap())]);

        let base = Config::load_with(None, &env).unwrap();
        assert_eq!(base.provider.model, "base-model");
        assert_eq!(base.profile_name(), "default");

        let work = Config::load_with_profile(None, Some("work"), &env).unwrap();
        // The overlay replaced one key and left its siblings alone.
        assert_eq!(work.provider.model, "work-model");
        assert_eq!(work.provider.base_url, "http://base/v1");
        assert_eq!(work.provider.temperature, Some(0.2));
        assert_eq!(work.agent.max_iterations, 7);
        assert_eq!(work.profile_name(), "work");
        // Same config file, different state.
        assert_eq!(
            work.sessions_dir(&env).unwrap(),
            home.join(".eclipse/profiles/work/state/sessions")
        );
        assert_eq!(
            base.sessions_dir(&env).unwrap(),
            home.join(".eclipse/state/sessions")
        );
        assert_eq!(
            work.state_dir(&env).unwrap(),
            home.join(".eclipse/profiles/work/state")
        );
    }

    /// `#1928`: `merged_by_name` answered `true` for an empty overlay array — `all()` over nothing
    /// is true — so the merge loop ran zero times and every base `[[mcp]]` stayed active. A stated
    /// `[]` is an overlay saying "none of these", which is the only spelling it has.
    #[test]
    fn an_empty_overlay_array_clears_the_base_entries_instead_of_keeping_them() {
        let mut base: toml::Value = toml::from_str(
            "[[mcp]]\nname = \"one\"\ncommand = \"a\"\n\n[[mcp]]\nname = \"two\"\ncommand = \"b\"\n",
        )
        .unwrap();
        let over: toml::Value = toml::from_str("mcp = []\n").unwrap();
        merge_toml(&mut base, over);
        assert_eq!(
            base.get("mcp")
                .and_then(toml::Value::as_array)
                .map(Vec::len),
            Some(0),
            "the profile's `[]` means none: {base}"
        );

        // ...and a non-empty overlay still joins on `name`, so this is not "replace everything".
        let mut merged: toml::Value =
            toml::from_str("[[mcp]]\nname = \"one\"\ncommand = \"a\"\n").unwrap();
        let over: toml::Value =
            toml::from_str("[[mcp]]\nname = \"one\"\ncommand = \"z\"\n").unwrap();
        merge_toml(&mut merged, over);
        let first = merged
            .get("mcp")
            .and_then(toml::Value::as_array)
            .and_then(|entries| entries.first());
        assert_eq!(
            first
                .and_then(|entry| entry.get("command"))
                .and_then(toml::Value::as_str),
            Some("z"),
            "{merged}"
        );
    }

    /// `#2040`: `parse_text` promised to parse "exactly as the loader" and ran `hooks::validate`
    /// alone, so `route_remove` could delete a route another key still named: the edit parsed, was
    /// written, and the next start refused the file the writer had just proved.
    #[test]
    fn parse_text_refuses_what_the_loader_would_refuse() {
        let err = parse_text(
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\nfallback = [\"ghost\"]\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ghost"), "the route check ran: {err}");

        // Not only the route table: every section the loader checks is checked here.
        let err = parse_text("[tools]\nshell_memory_max_mb = 1\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("shell_memory_max_mb"), "{err}");
        let err = parse_text("[audio]\nmax_seconds = 0\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("audio.max_seconds"), "{err}");

        // What the loader accepts, this accepts.
        parse_text("[provider]\nmodel = \"m\"\n").expect("a plain file still parses");
    }

    /// `#2054`: the loader substitutes `${VAR}` before it validates, so the proof a writer runs
    /// does too. Without it, a config naming its secret in `.env` could not be edited at all, and
    /// an unset `${MISSING}` in an unchecked field passed here and refused the next start.
    #[test]
    fn parse_text_resolves_interpolations_like_the_loader() {
        // `:-` needs no environment, and the value is only valid *after* substitution.
        let cfg = parse_text("[agent]\nmax_iterations = \"${ECLIPSE_AUDIT_UNSET:-3}\"\n")
            .expect("a `${VAR:-default}` is a value the loader reads");
        assert_eq!(cfg.agent.max_iterations, 3);

        // An unset variable with no fallback is the load error it is, not a string a writer saves.
        let err = parse_text("[provider]\nmodel = \"${ECLIPSE_AUDIT_UNSET}\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains(&["ECLIPSE", "AUDIT_UNSET"].join("_")), "{err}");
    }

    /// `#2328`: `parse_text` and `entry_from_fragment` load the `.env` chain themselves, so they
    /// must normalise `ECLIPSE_PROFILE` the way `Config::load_layers` does. A whitespace-only value
    /// passed `process_env`'s non-empty check and was then refused by `validate_profile_name`, so
    /// every edit and every proof failed while the loader was fine; `default` read
    /// `profiles/default/.env`, a file the loader never reads. The one test that has to touch the
    /// process environment, because `parse_text` takes no `EnvFn`.
    #[test]
    fn parse_text_normalises_the_profile_the_loader_normalises() {
        struct Guard(&'static str, Option<String>);
        impl Drop for Guard {
            fn drop(&mut self) {
                match self.1.take() {
                    Some(v) => std::env::set_var(self.0, v),
                    None => std::env::remove_var(self.0),
                }
            }
        }
        let secret: String = ["ECLIPSE", "AUDIT_PROFILE_SECRET"].join("_");
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("profiles/default")).unwrap();
        std::fs::write(
            home.join("profiles/default/.env"),
            format!("{secret}=from-the-default-profile\n"),
        )
        .unwrap();
        let _home = Guard("ECLIPSE_HOME", std::env::var("ECLIPSE_HOME").ok());
        std::env::set_var("ECLIPSE_HOME", &home);
        let _profile = Guard("ECLIPSE_PROFILE", std::env::var("ECLIPSE_PROFILE").ok());

        // A value that is only whitespace is no profile at all, not an invalid one.
        std::env::set_var("ECLIPSE_PROFILE", " ");
        parse_text("[provider]\nmodel = \"m\"\n")
            .expect("a blank profile must not refuse the proof");

        // And `default` is the base config: its `profiles/default/.env` is not read, so a variable
        // only that file sets stays unresolved — as it does for the loader.
        std::env::set_var("ECLIPSE_PROFILE", "default");
        let err = parse_text(&format!("[provider]\nmodel = \"${{{secret}}}\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&secret), "{err}");
        let fragment = format!("model = \"${{{secret}}}\"\n");
        let err = entry_from_fragment::<toml::Value>(&fragment)
            .expect_err("the fragment side reads no profiles/default/.env either");
        assert!(err.contains(&secret), "{err}");
    }

    #[test]
    fn the_profile_comes_from_the_environment_and_the_argument_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".eclipse/profiles/env")).unwrap();
        std::fs::write(
            home.join(".eclipse/profiles/env/config.toml"),
            "[agent]\nmax_iterations = 3\n",
        )
        .unwrap();
        let env = env_of(&[("HOME", home.to_str().unwrap()), ("ECLIPSE_PROFILE", "env")]);
        let from_env = Config::load_with(None, &env).unwrap();
        assert_eq!(from_env.profile_name(), "env");
        assert_eq!(from_env.agent.max_iterations, 3);

        let explicit = Config::load_with_profile(None, Some("other"), &env).unwrap();
        assert_eq!(explicit.profile_name(), "other");
        // No overlay for "other": the base defaults apply, which is no cap at all.
        assert_eq!(explicit.agent.max_iterations, usize::MAX);
    }

    #[test]
    fn the_default_profile_keeps_the_plain_state_directory() {
        let env = env_of(&[("HOME", "/home/u")]);
        assert_eq!(
            state_dir_for(&env, Some("default")).unwrap(),
            PathBuf::from("/home/u/.eclipse/state")
        );
        assert_eq!(
            state_dir_for(&env, None).unwrap(),
            PathBuf::from("/home/u/.eclipse/state")
        );
        assert_eq!(
            state_dir_for(&env, Some("work")).unwrap(),
            PathBuf::from("/home/u/.eclipse/profiles/work/state")
        );
    }

    #[test]
    fn a_profile_name_must_be_a_safe_directory_name() {
        for bad in ["", "../etc", "a/b", "sp ace"] {
            assert!(
                validate_profile_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
        assert!(validate_profile_name("work-2026_x").is_ok());
        let env = env_of(&[("HOME", "/home/u")]);
        assert!(Config::load_with_profile(None, Some("../evil"), &env).is_err());
    }

    #[test]
    fn plugin_directories_put_the_profile_first() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".eclipse")).unwrap();
        let env = env_of(&[("HOME", home.to_str().unwrap())]);
        let mut cfg = Config::default();
        let default_dirs = cfg.plugins_dirs(&env);
        assert_eq!(
            default_dirs,
            vec![home.join(".eclipse/plugins")],
            "the default profile has no profile plugin dir"
        );

        cfg.profile = Some("work".into());
        let dirs = cfg.plugins_dirs(&env);
        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[0], home.join(".eclipse/profiles/work/plugins"));
        assert_eq!(dirs[1], home.join(".eclipse/plugins"));

        cfg.plugins.dir = Some("~/elsewhere/plugins".into());
        assert_eq!(cfg.plugins_dirs(&env)[1], home.join("elsewhere/plugins"));
    }

    #[test]
    fn plugins_are_off_until_named() {
        let cfg = Config::default();
        assert!(cfg.plugins.enabled.is_empty());
        assert!(cfg.plugins.dir.is_none());
        let parsed = Config::from_toml_str("[plugins]\nenabled = [\"a\", \"b\"]\n").unwrap();
        assert_eq!(parsed.plugins.enabled, ["a", "b"]);
    }

    // ---- editing a config file in place (what `eclipse setup` does) ----------------------

    #[test]
    fn setting_a_key_fills_the_empty_value_and_keeps_every_other_line() {
        let text = toml_set_string(&starter(), "provider", "base_url", "http://h:1/v1");
        let text = toml_set_string(&text, "provider", "model", "some-model");
        assert!(text.contains("base_url = \"http://h:1/v1\""), "{text}");
        assert!(text.contains("model = \"some-model\""), "{text}");
        // The shipped file is what a person reads and edits: nothing else may move.
        assert!(text.contains("# Every setting this build reads"));
        assert!(text.contains("[agent]"));
        assert!(
            !text.contains("base_url = \"\""),
            "the empty blank must be gone: {text}"
        );
        // And it is still a config the real loader accepts.
        let cfg: Config = toml::from_str(&text).expect("edited config must parse");
        assert_eq!(cfg.provider.base_url, "http://h:1/v1");
        assert_eq!(cfg.provider.model, "some-model");
    }

    #[test]
    fn setting_a_key_turns_a_commented_template_line_into_the_real_one() {
        let text = toml_set_string(&starter(), "provider", "profile", "llamacpp");
        assert!(text.contains("\nprofile = \"llamacpp\""), "{text}");
        assert_eq!(
            text.matches("\nprofile = ").count(),
            1,
            "no duplicate key (the commented [web] default_profile is a different key): {text}"
        );
        let cfg: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.provider.profile.as_deref(), Some("llamacpp"));
    }

    #[test]
    fn setting_a_key_does_not_reach_into_another_section_with_the_same_name() {
        // `[sessions] dir` and `[plugins] dir` both exist; only the one asked for may change.
        let text = toml_set_string(&starter(), "sessions", "dir", "/tmp/sessions-here");
        let cfg: Config = toml::from_str(&text).unwrap();
        assert_eq!(
            cfg.sessions.dir.as_deref(),
            Some(std::path::Path::new("/tmp/sessions-here"))
        );
        assert_eq!(cfg.plugins.dir, None, "{text}");
    }

    #[test]
    fn setting_a_key_in_a_missing_section_adds_the_section() {
        let text = toml_set_string("[agent]\nmax_iterations = 5\n", "web", "host", "0.0.0.0");
        let cfg: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.web.host, "0.0.0.0");
        assert_eq!(cfg.agent.max_iterations, 5);
    }

    #[test]
    fn reading_a_key_sees_the_live_line_and_not_the_commented_one() {
        let text = starter();
        assert_eq!(
            toml_value(&text, "provider", "base_url"),
            Some(String::new())
        );
        // An absent-by-default key is present in the file *as a comment*, and reads as unset:
        // nothing is imposed by shipping the key, which is the whole point of the two kinds of
        // line. `config set` is what turns one into a value.
        assert_eq!(toml_value(&text, "provider", "temperature"), None);
        assert!(text.contains("# temperature ="), "{text}");
        assert_eq!(
            toml_value(&text, "agent", "max_iterations"),
            Some("unlimited".to_string()),
            "the cap is written, and its off value is the word `unlimited`"
        );
    }

    /// `#538`: `read_to_string(..).unwrap_or_default()` collapsed every read error into "no file", so
    /// the write that followed replaced `.env` with a single line. A directory at the path is the one
    /// read error a test can produce without caring whether it runs as root.
    #[test]
    fn a_dotenv_that_cannot_be_read_is_not_treated_as_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::create_dir(&dotenv).unwrap();
        std::fs::write(dotenv.join("ECLIPSE_WEB_AUTH_TOKEN"), "still here").unwrap();

        let err = save_dotenv_var(&dotenv, "ECLIPSE_API_KEY", "sk-1").unwrap_err();
        let said = err.to_string();
        assert!(
            said.contains("nothing was written"),
            "the refusal says the file is untouched: {said}"
        );
        assert!(
            dotenv.is_dir(),
            "a failed save must not have replaced the path"
        );
        assert_eq!(
            std::fs::read_to_string(dotenv.join("ECLIPSE_WEB_AUTH_TOKEN")).unwrap(),
            "still here",
            "and nothing under it was touched"
        );
    }

    /// The other half of the same defect: a value with a line break wrote a second assignment.
    #[test]
    fn a_line_break_in_a_value_is_refused_before_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN=tok\n").unwrap();

        let err = save_dotenv_var(&dotenv, "ECLIPSE_API_KEY", "sk-1\nECLIPSE_ADMIN=1").unwrap_err();
        assert!(err.to_string().contains("second assignment"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&dotenv).unwrap(),
            "ECLIPSE_WEB_AUTH_TOKEN=tok\n",
            "a refused save leaves the file byte for byte"
        );
    }

    /// `#1420`: the round-trip check ran *after* `write_private`, so a value the loader reads
    /// differently had already replaced `.env` — and the secret that was there — by the time the
    /// error was reported. The proof now runs on the rendered text, before the file is touched.
    #[test]
    fn a_value_the_loader_would_read_differently_never_reaches_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        let before = "ECLIPSE_WEB_AUTH_TOKEN=tok\nECLIPSE_API_KEY=***";
        std::fs::write(&dotenv, before).unwrap();

        // An inline `#` is a comment to the loader; a leading quote is stripped by it.
        for bad in ["a #b", "\"x\"", "'y'"] {
            let err = save_dotenv_var(&dotenv, "ECLIPSE_API_KEY", bad).unwrap_err();
            let said = err.to_string();
            assert!(
                said.contains("nothing was written"),
                "{bad:?}: the refusal says the file is untouched: {said}"
            );
            assert!(
                said.contains("ECLIPSE_API_KEY"),
                "{bad:?}: the key is named: {said}"
            );
            assert_eq!(
                std::fs::read_to_string(&dotenv).unwrap(),
                "ECLIPSE_WEB_AUTH_TOKEN=tok\nECLIPSE_API_KEY=***",
                "{bad:?}: the old secret must survive a refused save"
            );
        }
        // A value the loader reads back as itself still saves, and replaces the old line.
        save_dotenv_var(&dotenv, "ECLIPSE_API_KEY", "sk-#1").unwrap();
        assert_eq!(
            dotenv_var(&dotenv, "ECLIPSE_API_KEY").as_deref(),
            Some("sk-#1"),
            "a `#` with no space in front of it is part of the value"
        );
        assert_eq!(
            dotenv_var(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN").as_deref(),
            Some("tok"),
            "and the unrelated secret is still there"
        );
    }

    #[test]
    fn a_dotenv_save_waits_for_another_writer_and_keeps_its_line() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(&dotenv, "").unwrap();

        // The other writer's whole window: it holds the lock, then replaces the file. A save that
        // does not wait for it reads the empty file, publishes its one line, and is then overwritten
        // — so the key it saved is gone with no error anywhere.
        let other = dotenv.clone();
        let (took_it, took_it_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let _held = lock_beside(&other).expect("the other writer takes the lock");
            took_it.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            std::fs::write(&other, "FROM_THE_OTHER_WRITER=1\n").unwrap();
        });
        took_it_rx.recv().unwrap();

        save_dotenv_var(&dotenv, "ECLIPSE_API_KEY", "sk-1").unwrap();
        writer.join().unwrap();

        let body = std::fs::read_to_string(&dotenv).unwrap();
        assert!(
            body.contains("FROM_THE_OTHER_WRITER=1"),
            "the line the other writer landed must survive: {body:?}"
        );
        assert_eq!(
            dotenv_var(&dotenv, "ECLIPSE_API_KEY").as_deref(),
            Some("sk-1"),
            "and so must ours: {body:?}"
        );
    }

    /// And the file that survives a save is the file the loader reads: comments, quotes, `export` and
    /// a duplicate key all come through untouched.
    #[test]
    fn a_save_keeps_every_other_line_and_the_loader_still_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        let before = "# secrets\n\
                      export ECLIPSE_WEB_USER='max h'\n\
                      ECLIPSE_WEB_PASSWORD_HASH=\"pbkdf2$abc\"\n\
                      ECLIPSE_API_KEY=first\n\
                      ECLIPSE_API_KEY=second\n";
        std::fs::write(&dotenv, before).unwrap();

        save_dotenv_var(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN", "tok").unwrap();

        let after = std::fs::read_to_string(&dotenv).unwrap();
        for line in before.lines() {
            assert!(after.contains(line), "{line:?} did not survive:\n{after}");
        }
        assert!(after.contains("ECLIPSE_WEB_AUTH_TOKEN=tok"), "{after}");
    }

    /// `#1558`: the refusal quoted the value it refused — `would read back as {got:?}, not
    /// {value:?}` — so a key that could not be written was printed in full to a terminal, a
    /// dashboard pane, and any bug report pasted from either.
    #[test]
    fn a_refused_dotenv_value_is_named_by_its_key_and_never_quoted_back() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN=tok\n").unwrap();

        // Each of these reads back as something else: the tail is a comment, the quotes go.
        for secret in ["sk-live-9f2a #tail", "\"sk-live-9f2a\"", "'sk-live-9f2a'"] {
            let err = save_dotenv_var(&dotenv, "ECLIPSE_API_KEY", secret).unwrap_err();
            let said = err.to_string();
            assert!(
                said.contains("ECLIPSE_API_KEY"),
                "{secret:?}: the key is what names the failure: {said}"
            );
            assert!(
                !said.contains("sk-live-9f2a"),
                "{secret:?}: the value is a secret and is not echoed back: {said}"
            );
            assert_eq!(
                std::fs::read_to_string(&dotenv).unwrap(),
                "ECLIPSE_WEB_AUTH_TOKEN=tok\n",
                "{secret:?}: and nothing was written"
            );
        }
    }

    /// `#538`: the reader answered the first duplicate, kept the quotes, and called `KEY=` a value —
    /// three disagreements with the loader that the same run then used.
    #[test]
    fn dotenv_var_answers_what_the_loader_answers() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(
            &dotenv,
            "A=first\nA=second\nexport B='quoted value'\nC=\"also quoted\"\nD=\n",
        )
        .unwrap();

        assert_eq!(
            dotenv_var(&dotenv, "A").as_deref(),
            Some("second"),
            "the loader is last-wins, so the reader is too"
        );
        assert_eq!(dotenv_var(&dotenv, "B").as_deref(), Some("quoted value"));
        assert_eq!(dotenv_var(&dotenv, "C").as_deref(), Some("also quoted"));
        assert_eq!(
            dotenv_var(&dotenv, "D"),
            None,
            "an empty value is absence, as everywhere else"
        );
        assert_eq!(dotenv_var(&dotenv, "MISSING"), None);
    }

    #[test]
    fn a_config_written_by_setup_is_private_and_a_dotenv_keeps_its_other_lines() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let dotenv = dir.path().join(".env");
        save_config_text(&cfg_path, "[provider]\nbase_url = \"h\"\n").unwrap();
        save_dotenv_var(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN", "tok").unwrap();
        save_dotenv_var(&dotenv, "ECLIPSE_API_KEY", "sk-1").unwrap();
        save_dotenv_var(&dotenv, "ECLIPSE_API_KEY", "sk-2").unwrap();
        let body = std::fs::read_to_string(&dotenv).unwrap();
        assert_eq!(body.matches("ECLIPSE_API_KEY").count(), 1, "{body}");
        assert_eq!(
            dotenv_var(&dotenv, "ECLIPSE_API_KEY").as_deref(),
            Some("sk-2")
        );
        assert_eq!(
            dotenv_var(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN").as_deref(),
            Some("tok"),
            "an unrelated secret must survive"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&cfg_path, &dotenv] {
                let mode = std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{}", f.display());
            }
        }
    }

    #[test]
    fn trace_content_is_off_by_default_and_can_be_set() {
        assert!(!Config::default().agent.trace_content);
        let cfg = Config::from_toml_str(
            "[agent]
trace_content = true
",
        )
        .unwrap();
        assert!(cfg.agent.trace_content);
    }

    #[test]
    fn an_output_schema_is_absent_until_somebody_asks_for_one() {
        // A default schema would make every reply in a conversation have to be JSON, so there is
        // no default at all: it is opt-in, per install or per run.
        assert_eq!(Config::default().agent.output_schema, None);
        let cfg = Config::from_toml_str(
            "[agent]
output_schema = \"schemas/plan.json\"
",
        )
        .unwrap();
        assert_eq!(
            cfg.agent.output_schema.as_deref(),
            Some("schemas/plan.json")
        );
    }

    #[test]
    fn the_user_section_has_the_defaults_the_docs_promise() {
        let cfg = Config::default();
        assert_eq!(cfg.user.file, "USER.md");
        assert_eq!(cfg.user.memory_file, "MEMORY.md");
        assert_eq!(cfg.user.memory_budget_chars, 3000);
        assert_eq!(
            cfg.agent.context_file_max_chars,
            crate::context_files::DEFAULT_MAX_FILE_CHARS
        );
        assert_eq!(
            cfg.agent.context_files_budget_chars,
            crate::context_files::DEFAULT_BUDGET_CHARS
        );
    }

    #[test]
    fn the_context_and_memory_budgets_can_be_set_in_the_file() {
        let cfg = Config::from_toml_str(
            "[agent]\ncontext_file_max_chars = 100\ncontext_files_budget_chars = 200\n\
             [user]\nfile = \"WHO.md\"\nmemory_file = \"FACTS.md\"\nmemory_budget_chars = 50\n",
        )
        .unwrap();
        assert_eq!(cfg.agent.context_file_max_chars, 100);
        assert_eq!(cfg.agent.context_files_budget_chars, 200);
        assert_eq!(cfg.user.file, "WHO.md");
        assert_eq!(cfg.user.memory_file, "FACTS.md");
        assert_eq!(cfg.user.memory_budget_chars, 50);
    }

    #[test]
    fn the_default_profile_keeps_its_files_in_the_config_directory() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/m".to_string()),
            _ => None,
        };
        let mut cfg = Config::default();
        assert_eq!(
            cfg.context_dir(&env),
            Some(PathBuf::from("/home/m/.eclipse"))
        );
        cfg.profile = Some("work".into());
        assert_eq!(
            cfg.context_dir(&env),
            Some(PathBuf::from("/home/m/.eclipse/profiles/work"))
        );
    }

    #[test]
    fn scripts_live_under_the_profile_when_there_is_one_and_the_config_directory_otherwise() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/m".to_string()),
            _ => None,
        };
        let mut cfg = Config::default();
        assert_eq!(
            cfg.scripts_dir(&env),
            Some(PathBuf::from("/home/m/.eclipse/scripts"))
        );
        cfg.profile = Some("work".into());
        assert_eq!(
            cfg.scripts_dir(&env),
            Some(PathBuf::from("/home/m/.eclipse/profiles/work/scripts"))
        );
        let no_home = |_: &str| None;
        assert_eq!(Config::default().scripts_dir(&no_home), None);
    }

    #[test]
    fn a_relative_config_path_still_gives_an_absolute_scripts_directory() {
        let env = |k: &str| match k {
            "ECLIPSE_CONFIG" => Some("rel/config.toml".to_string()),
            _ => None,
        };
        let dir = Config::default().scripts_dir(&env).unwrap();
        assert!(dir.is_absolute(), "{}", dir.display());
        assert!(dir.ends_with("rel/scripts"), "{}", dir.display());
    }

    /// `#1348`: the roots a reader is handed are the workspace, the store, the memory directory and
    /// the lane's inbox — and the workspace is first, because the first one is what every writer is
    /// built over.
    ///
    /// A picture's original lives in the store and a Telegram document lives in the inbox; both are
    /// named in a turn's own text, and both were refused by every reader before this list existed.
    /// `#1584` added the memory directory on the same rule: `MEMORY.md` is named in every prompt and
    /// was readable by nothing.
    #[test]
    fn the_read_roots_name_the_store_the_identity_layer_and_the_lane_inbox() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/m".to_string()),
            _ => None,
        };
        let cfg = Config::default();
        let roots = cfg.read_roots(&env);
        assert_eq!(
            roots.first(),
            Some(&cfg.workspace_root(&env)),
            "the write root is the first read root: {roots:?}"
        );
        assert!(
            roots.iter().any(|r| r.ends_with("attachments")),
            "the store is readable: {roots:?}"
        );
        assert!(
            roots.contains(
                &cfg.memory_dir(&env)
                    .expect("a default profile has a memory dir")
            ),
            "the identity layer is readable (`#1584`): {roots:?}"
        );
        assert!(
            roots
                .iter()
                .any(|r| r.ends_with(std::path::Path::new("tool-output"))),
            "the spill directory a cut tool answer names is readable (`#2685`): {roots:?}"
        );
        assert_eq!(
            roots.last(),
            Some(&crate::attachments::lane_inbox_root()),
            "the lane's inbox is readable: {roots:?}"
        );
    }

    /// `#1338`: a directory in the config file is the agent's own tree, never the process's working
    /// directory. `[attachments] dir = "attachments"` used to reach the store as a bare relative
    /// path, so the gateway (started from `$HOME`) and a shell (started anywhere) read one config as
    /// two different folders and nothing said so.
    ///
    /// `#1360` moved the anchor from the Eclipse home to the workspace: `~/.eclipse/attachments` was
    /// a folder the file pane and the terminal do not look at, which is the whole reason the store
    /// is inside the workspace since `#1349`. `dir = "attachments"` and no `dir` are one folder.
    #[test]
    fn a_relative_attachments_directory_is_taken_under_the_workspace() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/m".to_string()),
            _ => None,
        };
        let cfg = Config::from_toml_str("[attachments]\ndir = \"attachments\"\n").unwrap();
        assert_eq!(
            cfg.attachments_dir(&env),
            Some(PathBuf::from("/home/m/.eclipse/workspace/attachments")),
            "a relative store is under the workspace, not under ~/.eclipse"
        );
        // `ECLIPSE_HOME` moves the whole tree, and a relative path moves with it — still inside the
        // workspace, never at the tree's root.
        let moved = |k: &str| match k {
            "HOME" => Some("/home/m".to_string()),
            "ECLIPSE_HOME" => Some("/srv/ecl".to_string()),
            _ => None,
        };
        assert_eq!(
            cfg.attachments_dir(&moved),
            Some(PathBuf::from("/srv/ecl/workspace/attachments"))
        );
        // A configured workspace is the base for both spellings: the key with the default value and
        // the key left out resolve to one folder, which is what the catalogue promises.
        for written in ["", "[attachments]\ndir = \"attachments\"\n"] {
            let cfg = Config::from_toml_str(&format!(
                "{written}[tools]\nworkspace_root = \"/srv/work\"\n"
            ))
            .unwrap();
            assert_eq!(
                cfg.attachments_dir(&env),
                Some(PathBuf::from("/srv/work/attachments")),
                "{written:?}"
            );
        }
        // A relative path that names a subdirectory keeps it inside the workspace.
        let cfg = Config::from_toml_str(
            "[attachments]\ndir = \"media/attachments\"\n[tools]\nworkspace_root = \"/srv/work\"\n",
        )
        .unwrap();
        assert_eq!(
            cfg.attachments_dir(&env),
            Some(PathBuf::from("/srv/work/media/attachments"))
        );
        // An absolute path and `~` are read as written.
        for (written, want) in [("/data/pics", "/data/pics"), ("~/pics", "/home/m/pics")] {
            let cfg =
                Config::from_toml_str(&format!("[attachments]\ndir = \"{written}\"\n")).unwrap();
            assert_eq!(
                cfg.attachments_dir(&env),
                Some(PathBuf::from(want)),
                "{written}"
            );
        }
        // `#1349`: the default is the folder the person works in — the one the workspace pane lists
        // and the terminal starts in — not a state directory nothing but the agent could reach. A
        // relative `[sessions] dir` is still not written into whatever directory a front started
        // from.
        assert_eq!(
            Config::default().attachments_dir(&env),
            Some(PathBuf::from("/home/m/.eclipse/workspace/attachments"))
        );
        let ses = Config::from_toml_str("[sessions]\ndir = \"sessions\"\n").unwrap();
        assert_eq!(
            ses.sessions_dir(&env).unwrap(),
            PathBuf::from("/home/m/.eclipse/sessions")
        );
    }

    /// `#1419`: a *named* root is read the way every other directory in this file is read — `~`
    /// expanded, and a relative path taken under the Eclipse home. `expand_tilde` left it relative,
    /// so `[tools] workspace_root = "work"` reached the store as `work/attachments` and each front
    /// resolved it against its own working directory: the CLI from a project, the gateway from
    /// `$HOME`, one config naming two folders on one disk. `store_root`'s own doc comment already
    /// claimed otherwise.
    #[test]
    fn a_relative_workspace_and_plugin_root_resolve_under_the_home_not_the_cwd() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/m".to_string()),
            _ => None,
        };
        let cfg = Config::from_toml_str(
            "[tools]\nworkspace_root = \"work\"\n[plugins]\ndir = \"my-plugins\"\n",
        )
        .unwrap();

        let root = cfg.workspace_root(&env);
        assert_eq!(root, PathBuf::from("/home/m/.eclipse/work"));
        assert!(
            root.is_absolute(),
            "a configured root is never cwd-relative"
        );
        assert_eq!(
            cfg.attachments_dir(&env),
            Some(PathBuf::from("/home/m/.eclipse/work/attachments")),
            "the store hangs off the same root, so it is absolute too"
        );
        assert_eq!(
            cfg.plugins_dirs(&env),
            vec![PathBuf::from("/home/m/.eclipse/my-plugins")]
        );

        // An absolute path and `~` still read as written, and `ECLIPSE_HOME` moves a relative one
        // with the tree rather than with the process.
        let moved = |k: &str| match k {
            "HOME" => Some("/home/m".to_string()),
            "ECLIPSE_HOME" => Some("/srv/ecl".to_string()),
            _ => None,
        };
        assert_eq!(cfg.workspace_root(&moved), PathBuf::from("/srv/ecl/work"));
        for (written, want) in [("/srv/work", "/srv/work"), ("~/work", "/home/m/work")] {
            let cfg = Config::from_toml_str(&format!("[tools]\nworkspace_root = \"{written}\"\n"))
                .unwrap();
            assert_eq!(cfg.workspace_root(&env), PathBuf::from(want), "{written}");
        }
    }

    /// `#1926`: `""` is how the shipped file says "not chosen", and for a directory it resolved to
    /// the Eclipse home instead — `workspace_root = ""` put the file tools' root on the directory
    /// that holds `config.toml` and its `.env`. An empty path is no path, on all four keys.
    #[test]
    fn an_empty_directory_setting_is_no_directory_rather_than_the_eclipse_home() {
        let cfg = Config::from_toml_str(
            "[tools]\nworkspace_root = \"\"\n[sessions]\ndir = \"\"\n\
             [plugins]\ndir = \"\"\n[attachments]\ndir = \"\"\n",
        )
        .unwrap();
        assert_eq!(cfg.tools.workspace_root, None, "no workspace was named");
        assert_eq!(cfg.sessions.dir, None);
        assert_eq!(cfg.plugins.dir, None);
        assert_eq!(
            cfg.attachments.dir, None,
            "the default folder, not the home"
        );

        let env = |k: &str| (k == "HOME").then(|| "/home/m".to_string());
        assert_ne!(
            cfg.workspace_root(&env),
            PathBuf::from("/home/m/.eclipse"),
            "the sandbox did not move onto the directory holding config.toml"
        );
    }

    /// `#1338`: the folder is part of the layout, so asking where an attachment goes before there is
    /// one has an answer — the empty directory was half of what made a stored picture look like it
    /// had never been stored.
    ///
    /// `#1349`: the answer moved to `<workspace>/attachments`, so the layout no longer plants a
    /// store under `state/` — the runtime makes the real one, and it knows the configured path.
    #[test]
    fn the_layout_has_the_attachments_directory_before_the_first_attachment() {
        let dir = tempfile::tempdir().unwrap();
        ensure_layout(dir.path()).unwrap();
        assert!(dir.path().join("workspace").is_dir());
        assert!(
            dir.path().join("workspace/attachments").is_dir(),
            "`#1360`: the folder a first attach writes into, so it is there to look at"
        );
        assert!(
            !dir.path().join("state/attachments").exists(),
            "the store is not a state directory any more"
        );
    }

    /// `#1360`: the catalogue is the sentence a person reads in the settings pane, so it has to name
    /// the folder the code resolves. It went on saying `<state_dir>/attachments` for two releases
    /// after the store moved to the workspace.
    #[test]
    fn the_settings_catalogue_names_the_folder_the_store_really_uses() {
        let said = super::settings::about("attachments.dir");
        assert!(said.contains("<workspace>/attachments"), "{said}");
        assert!(
            !said.contains("state_dir"),
            "the store is not in the state directory any more: {said}"
        );
    }

    /// `#1360`: a fresh install ships the line, with the value the default uses. `# dir =` — no
    /// value — was a setting that promised nothing and resolved to the Eclipse home if uncommented.
    #[test]
    fn a_fresh_config_names_the_attachments_folder_it_will_use() {
        let text = super::tests::starter();
        // Inside the section: `[sessions] dir` and `[state] dir` come first, and a bare search for
        // `dir =` finds those.
        let section = text
            .split("[attachments]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .unwrap_or_default();
        let line = section
            .lines()
            .find(|l| l.trim_start_matches('#').trim_start().starts_with("dir ="))
            .unwrap_or_default();
        assert!(
            line.contains("\"attachments\""),
            "the starter spells the default out: {line:?} in {section:?}"
        );
    }

    #[test]
    fn the_script_tool_is_asked_about_by_default_and_the_policy_can_be_set_in_the_file() {
        assert_eq!(Config::default().tools.script, Policy::Ask);
        let cfg = Config::from_toml_str("[tools]\nscript = \"deny\"\n").unwrap();
        assert_eq!(cfg.tools.script, Policy::Deny);
        let starter = Config::from_toml_str(&super::tests::starter()).unwrap();
        assert_eq!(starter.tools.script, Policy::Ask);
        assert!(Config::from_toml_str("[tools]\nscript = \"yolo\"\n").is_err());
    }

    #[test]
    fn sight_defaults_to_auto_with_no_route_and_no_cloud() {
        let cfg = Config::default();
        assert_eq!(cfg.vision.mode, VisionMode::Auto);
        assert_eq!(cfg.vision.route, "");
        assert!(!cfg.vision.allow_cloud);
    }

    #[test]
    fn the_three_vision_modes_are_spelled_in_the_file_the_way_a_person_says_them() {
        for (text, mode) in [
            ("native", VisionMode::Native),
            ("text", VisionMode::Text),
            ("auto", VisionMode::Auto),
        ] {
            let cfg = Config::from_toml_str(&format!("[vision]\nmode = \"{text}\"\n")).unwrap();
            assert_eq!(cfg.vision.mode, mode, "{text}");
        }
    }

    #[test]
    fn a_vision_mode_nobody_implements_is_a_load_error_that_lists_the_three() {
        let err = Config::from_toml_str("[vision]\nmode = \"telepathy\"\n").unwrap_err();
        let sentence = err.to_string();
        assert!(sentence.contains("telepathy"), "{sentence}");
        assert!(sentence.contains("native"), "{sentence}");
        assert!(sentence.contains("text"), "{sentence}");
        assert!(sentence.contains("auto"), "{sentence}");
    }

    #[test]
    fn a_vision_route_that_is_not_a_route_is_refused_by_name() {
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [vision]\nroute = \"sight\"\n",
        )
        .unwrap();
        let err = cfg.validate_routes().unwrap_err().to_string();
        assert!(err.contains("vision.route"), "{err}");
        assert!(err.contains("sight"), "{err}");
        assert!(err.contains("default"), "{err}");
    }

    #[test]
    fn a_vision_route_that_exists_validates() {
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [vision]\nroute = \"default\"\n",
        )
        .unwrap();
        cfg.validate_routes().unwrap();
        assert_eq!(cfg.vision.route, "default");
    }

    #[test]
    fn the_skills_budget_has_its_documented_default_and_can_be_set_in_the_file() {
        assert_eq!(Config::default().skills.index_budget_chars, 4000);
        let cfg = Config::from_toml_str("[skills]\nindex_budget_chars = 250\n").unwrap();
        assert_eq!(cfg.skills.index_budget_chars, 250);
        assert!(starter().contains("[skills]"));
        let starter = Config::from_toml_str(&super::tests::starter()).unwrap();
        assert_eq!(starter.skills.index_budget_chars, 4000);
    }

    #[test]
    fn the_redacted_config_shows_the_skills_section() {
        let mut cfg = Config::default();
        cfg.skills.index_budget_chars = 123;
        let shown = cfg.to_toml_redacted().unwrap();
        assert!(shown.contains("[skills]"), "{shown}");
        assert!(shown.contains("index_budget_chars = 123"), "{shown}");
    }

    #[test]
    fn the_starter_writes_the_context_file_settings() {
        let text = starter();
        let cfg = Config::from_toml_str(&text).unwrap();
        assert_eq!(cfg.user.memory_file, "MEMORY.md");
        for key in ["context_files_budget_chars", "[user]", "USER.md"] {
            assert!(text.contains(key), "the shipped file names `{key}`");
        }
    }

    // ---- routes (M12, slice 1) ----

    const TWO_ROUTES: &str = "\
[provider]
fallback = [\"local\", \"big\"]
[[provider.route]]
name = \"local\"
base_url = \"http://127.0.0.1:8081/v1\"
model = \"small\"
[[provider.route]]
name = \"big\"
base_url = \"http://10.0.0.2:8000/v1\"
model = \"large\"
api_key = \"hunter2\"
timeout_secs = 30
";

    fn parse(text: &str) -> Config {
        Config::from_toml_str(text).unwrap()
    }

    fn refusal(text: &str) -> String {
        let c = parse(text);
        c.validate_routes()
            .and_then(|_| c.chain().map(|_| ()))
            .unwrap_err()
            .to_string()
    }

    /// `#800`: a fan-out's pool is a set of lanes, so a name is either declared or refused by
    /// name. `#1962`: an empty list is how a profile overlay clears what the base declared, so it
    /// means "unset" (every declared route) rather than a typo.
    #[test]
    fn a_flare_pool_must_name_routes_that_exist_and_may_not_be_empty() {
        let c = parse("[flares]\nroutes = []\n");
        assert_eq!(c.flares.routes.as_deref(), Some(&[][..]));
        c.validate_routes()
            .expect("an emptied pool loads like an unset one");

        let declared = "[[provider.route]]\nname = \"local\"\nbase_url=\"u\"\nmodel=\"m\"\n";
        let e = refusal(&format!("{declared}[flares]\nroutes = [\"cloud\"]\n"));
        assert!(
            e.contains("`cloud`") && e.contains("not a declared route") && e.contains("local"),
            "{e}"
        );

        let e = refusal(&format!(
            "{declared}[flares]\nroutes = [\"local\", \"local\"]\n"
        ));
        assert!(e.contains("twice"), "{e}");

        // A pool that names declared routes is accepted, in the order it was written.
        let c = parse(&format!("{declared}[flares]\nroutes = [\"local\"]\n"));
        assert_eq!(c.flares.routes.as_deref(), Some(&["local".to_string()][..]));
        // Unset means every declared route: no existing file changes behaviour.
        let c = parse("");
        assert!(c.flares.routes.is_none());
    }

    #[test]
    fn a_route_is_a_full_provider_config_and_inherits_nothing_from_provider() {
        let c = parse(
            "[provider]\nbase_url=\"http://d/v1\"\nmodel=\"dm\"\ntimeout_secs=7\n\
             [[provider.route]]\nname=\"r\"\nbase_url=\"http://r/v1\"\nmodel=\"rm\"\n",
        );
        let r = c.declared_routes();
        assert_eq!(
            r.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["default", "r"],
            "[provider] is the route called default"
        );
        assert_eq!(r[0].config.timeout_secs, 7);
        assert_eq!(
            r[1].config.timeout_secs, 120,
            "the route got the built-in default, not [provider]'s 7"
        );
    }

    #[test]
    fn provider_may_be_omitted_when_fallback_names_a_route() {
        let c = parse(TWO_ROUTES);
        c.validate_routes().unwrap();
        let chain = c.chain().unwrap();
        assert_eq!(chain.source, ChainSource::Fallback);
        let names: Vec<_> = chain.routes.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["local", "big"]);
        assert_eq!(chain.routes[1].config.timeout_secs, 30);
        assert!(
            c.declared_routes().iter().all(|r| r.name != "default"),
            "no phantom default route appears"
        );
    }

    #[test]
    fn a_provider_endpoint_left_out_of_the_chain_is_refused_not_ignored() {
        // `fallback` is the whole chain. Writing a base_url into `[provider]` and then a
        // fallback that does not list `default` is a config where the endpoint the user typed
        // is never called — the sort of thing discovered later from a bill.
        let text = r#"
[provider]
base_url = "https://api.example.com/v1"
model = "gpt"
fallback = ["local"]

[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen3-coder"
"#;
        let err = parse(text).validate_routes().unwrap_err().to_string();
        assert!(err.contains("would never be called"), "{err}");
        assert!(
            err.contains("Put `default` first"),
            "it says what to type: {err}"
        );
    }

    #[test]
    fn listing_default_first_puts_the_provider_endpoint_back_in_front() {
        let text = r#"
[provider]
base_url = "https://api.example.com/v1"
model = "gpt"
fallback = ["default", "local"]

[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen3-coder"
"#;
        let c = parse(text);
        c.validate_routes().unwrap();
        let chain = c.chain().unwrap();
        let names: Vec<_> = chain.routes.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["default", "local"]);
        assert_eq!(chain.routes[0].config.model, "gpt");
    }

    #[test]
    fn a_provider_block_of_tuning_keys_alone_does_not_become_a_route() {
        // `max_retries = 0` at provider level is a tuning key, not a server: a config that
        // uses only routes must not grow a `default` route with no endpoint, or every error
        // that lists the routes offers one that cannot be used.
        let text = "\
[provider]
max_retries = 0
fallback = [\"local\", \"big\"]
[[provider.route]]
name = \"local\"
base_url = \"http://127.0.0.1:8081/v1\"
model = \"small\"
[[provider.route]]
name = \"big\"
base_url = \"http://127.0.0.1:8082/v1\"
model = \"large\"
";
        let c = parse(text);
        c.validate_routes().unwrap();
        let names: Vec<String> = c.declared_routes().into_iter().map(|r| r.name).collect();
        assert_eq!(names, ["local", "big"], "no phantom default route");

        let mut pinned = parse(text);
        let e = pinned.pin_route(Some("default"), &|_| None).unwrap_err();
        let e = e.to_string();
        assert!(
            e.contains("unknown route `default`") && e.contains("local, big"),
            "{e}"
        );
        assert!(!e.contains("provider.base_url"), "{e}");
    }

    #[test]
    fn two_routes_with_the_same_name_are_refused_naming_it() {
        let e = refusal(
            "[[provider.route]]\nname=\"a\"\nbase_url=\"u\"\nmodel=\"m\"\n\
             [[provider.route]]\nname=\"a\"\nbase_url=\"u\"\nmodel=\"m\"\n",
        );
        assert!(e.contains("`a`") && e.contains("unique"), "{e}");
    }

    #[test]
    fn a_route_with_an_empty_or_missing_name_is_refused_by_position() {
        let e = refusal("[[provider.route]]\nname=\"  \"\nbase_url=\"u\"\nmodel=\"m\"\n");
        assert!(
            e.contains("provider.route #1") && e.contains("no name"),
            "{e}"
        );
        let e = refusal("[[provider.route]]\nbase_url=\"u\"\nmodel=\"m\"\n");
        assert!(e.contains("provider.route #1"), "{e}");
    }

    #[test]
    fn a_named_provider_keeps_its_id_and_answers_to_both_words() {
        let c = parse("[provider]\nname = \"mmnuc\"\nbase_url=\"u\"\nmodel=\"m\"\n");
        let routes = c.declared_routes();
        assert_eq!(routes[0].name, DEFAULT_ROUTE, "the id does not move");
        assert_eq!(routes[0].label, "mmnuc");
        assert_eq!(c.route_named("mmnuc").unwrap().name, DEFAULT_ROUTE);
        assert_eq!(c.route_named("default").unwrap().label, "mmnuc");
        // Both words in one sentence: the id is what a command takes, the label is what the file
        // says, and an error that printed only one would send the reader after the other.
        assert_eq!(c.route_names(), "default (mmnuc)");
    }

    #[test]
    fn an_empty_name_is_no_name() {
        let c = parse("[provider]\nname = \"\"\nbase_url=\"u\"\nmodel=\"m\"\n");
        assert_eq!(c.declared_routes()[0].label, DEFAULT_ROUTE);
        assert_eq!(c.route_names(), "default");
    }

    #[test]
    fn a_pin_and_a_fallback_hop_may_be_written_as_the_label() {
        let toml = "[provider]\nname = \"mmnuc\"\nbase_url=\"u\"\nmodel=\"m\"\n\
                    fallback = [\"mmnuc\", \"cloud\"]\n\
                    [[provider.route]]\nname = \"cloud\"\nbase_url=\"v\"\nmodel=\"m\"\n";
        let mut c = parse(toml);
        let chain = c.chain().expect("a label is a route");
        assert_eq!(chain.routes.len(), 2, "two hops, not three");
        assert_eq!(
            chain.routes[0].name, DEFAULT_ROUTE,
            "the label is `default`"
        );
        assert_eq!(chain.routes[0].label, "mmnuc");
        assert_eq!(chain.routes[1].name, "cloud");
        c.pin_route(Some("mmnuc"), &|_| None)
            .expect("`--route mmnuc` lands on [provider]");
        let pinned = c.chain().unwrap();
        assert_eq!(pinned.routes[0].name, DEFAULT_ROUTE);
        assert_eq!(pinned.routes[0].label, "mmnuc");
        assert_eq!(pinned.routes.len(), 1, "a pin is pinned");
    }

    #[test]
    fn a_label_that_repeats_a_route_name_is_refused() {
        let e = refusal(
            "[provider]\nname = \"cloud\"\nbase_url=\"u\"\nmodel=\"m\"\n\
             [[provider.route]]\nname = \"cloud\"\nbase_url=\"v\"\nmodel=\"m\"\n",
        );
        assert!(e.contains("`cloud`") && e.contains("label"), "{e}");
    }

    #[test]
    fn a_label_is_a_word_on_screen_and_not_a_paragraph() {
        let long = "x".repeat(33);
        let e = refusal(&format!(
            "[provider]\nname = \"{long}\"\nbase_url=\"u\"\nmodel=\"m\"\n"
        ));
        assert!(e.contains("at most 32"), "{e}");
    }

    #[test]
    fn a_route_named_default_is_refused_only_when_provider_is_also_set() {
        let route = "[[provider.route]]\nname=\"default\"\nbase_url=\"u\"\nmodel=\"m\"\n";
        let e = refusal(&format!("[provider]\nbase_url=\"x\"\nmodel=\"y\"\n{route}"));
        assert!(e.contains("`default`") && e.contains("[provider]"), "{e}");
        let c = parse(&format!("[provider]\nfallback=[\"default\"]\n{route}"));
        assert_eq!(c.chain().unwrap().routes[0].name, "default");
    }

    #[test]
    fn a_route_without_base_url_or_model_is_refused_naming_the_route() {
        let e = refusal("[[provider.route]]\nname=\"nourl\"\nmodel=\"m\"\n");
        assert!(e.contains("`nourl`") && e.contains("base_url"), "{e}");
        let e = refusal("[[provider.route]]\nname=\"nomodel\"\nbase_url=\"u\"\n");
        assert!(e.contains("`nomodel`") && e.contains("model"), "{e}");
    }

    #[test]
    fn a_route_does_not_inherit_a_missing_base_url_from_provider() {
        let e = refusal(
            "[provider]\nbase_url=\"http://d/v1\"\nmodel=\"dm\"\n\
             [[provider.route]]\nname=\"r\"\nmodel=\"m\"\n",
        );
        assert!(e.contains("`r`") && e.contains("does not inherit"), "{e}");
    }

    #[test]
    fn fallback_naming_a_route_that_does_not_exist_lists_the_ones_that_do() {
        let e = refusal(&TWO_ROUTES.replace("\"big\"]", "\"cloud\"]"));
        assert!(e.contains("`cloud`"), "{e}");
        assert!(e.contains("local, big"), "{e}");
    }

    /// `#1962`: an empty fallback is how an overlay clears the base chain; it loads as unset
    /// (`default` alone) rather than being refused.
    #[test]
    fn an_empty_fallback_is_a_typo_not_a_policy() {
        let c = parse("[provider]\nbase_url=\"http://d/v1\"\nmodel=\"dm\"\nfallback = []\n");
        let chain = c
            .chain()
            .expect("an emptied chain falls back to default alone");
        assert_eq!(chain.routes.len(), 1, "{:?}", chain.routes);
        assert_eq!(chain.routes[0].name, "default");
    }

    #[test]
    fn a_fallback_that_lists_a_route_twice_is_refused() {
        let e = refusal(&TWO_ROUTES.replace("[\"local\", \"big\"]", "[\"local\", \"local\"]"));
        assert!(e.contains("`local` twice"), "{e}");
    }

    #[test]
    fn a_fallback_or_route_table_inside_a_route_is_refused() {
        let e = refusal(
            "[[provider.route]]\nname=\"r\"\nbase_url=\"u\"\nmodel=\"m\"\nfallback=[\"r\"]\n",
        );
        assert!(e.contains("`r`") && e.contains("directly"), "{e}");
    }

    const WITH_AUX: &str = "\
[provider]
base_url = \"http://d/v1\"
model = \"dm\"
aux = \"cheap\"
[[provider.route]]
name = \"cheap\"
base_url = \"http://c/v1\"
model = \"cm\"
";

    #[test]
    fn the_roles_table_names_a_route_per_role_and_the_own_key_still_wins() {
        // `#3007`: `[provider.roles]` sets a different route for two roles.
        let text = "\
[provider]
base_url = \"http://d/v1\"
model = \"dm\"
[[provider.route]]
name = \"cheap\"
base_url = \"http://c/v1\"
model = \"cm\"
[[provider.route]]
name = \"big\"
base_url = \"http://b/v1\"
model = \"bm\"
[provider.roles]
approver = \"cheap\"
judgement = \"big\"
";
        let chain = parse(text).chain().unwrap();
        let roles = chain.roles();
        let row = |name: &str| {
            roles
                .iter()
                .find(|r| r.role == name)
                .unwrap_or_else(|| panic!("no {name} row: {roles:?}"))
                .to_string()
        };
        assert_eq!(row("approver"), "approver \u{2192} cheap");
        assert_eq!(row("judgement"), "judgement \u{2192} big");
        // `title` is not in the table and there is no `aux`, so it stays on the run's route.
        assert_eq!(row("title"), "title \u{2192} default (no aux route set)");
        assert_eq!(
            row("delegate"),
            "delegate \u{2192} default (no delegate route set)"
        );

        // The ladder: a role's own key > the table > `aux` > the selected route. Written both
        // ways, the key wins.
        let both = "\
[provider]
base_url = \"http://d/v1\"
model = \"dm\"
approver = \"big\"
[[provider.route]]
name = \"cheap\"
base_url = \"http://c/v1\"
model = \"cm\"
[[provider.route]]
name = \"big\"
base_url = \"http://b/v1\"
model = \"bm\"
[provider.roles]
approver = \"cheap\"
judgement = \"big\"
";
        let c = parse(both).chain().unwrap();
        assert_eq!(
            c.roles()
                .iter()
                .find(|r| r.role == "approver")
                .unwrap()
                .to_string(),
            "approver \u{2192} big",
            "a role's own key wins over the table"
        );
        let with_aux = text.replace(
            "[[provider.route]]\nname = \"cheap\"",
            "aux = \"big\"\n[[provider.route]]\nname = \"cheap\"",
        );
        let c2 = parse(&with_aux).chain().unwrap();
        assert_eq!(
            c2.roles()
                .iter()
                .find(|r| r.role == "approver")
                .unwrap()
                .to_string(),
            "approver \u{2192} cheap",
            "the table wins over [provider] aux"
        );
        // And a pin wins over all of it.
        let mut pinned = parse(text);
        pinned.route_pin = Some("big".into());
        let c3 = pinned.chain().unwrap();
        assert_eq!(
            c3.roles()
                .iter()
                .find(|r| r.role == "approver")
                .unwrap()
                .to_string(),
            "approver \u{2192} big (pinned)"
        );

        // An unknown route is a load error naming the routes that exist, and an unknown role is
        // refused too — a typo that matched nothing would be a pin that never applied.
        let ghost = text.replace("approver = \"cheap\"", "approver = \"ghost\"");
        let e = refusal(&ghost);
        assert!(
            e.contains("provider.roles.approver names `ghost`")
                && e.contains("default, cheap, big"),
            "{e}"
        );
        let typo = text.replace("approver = \"cheap\"", "approvver = \"cheap\"");
        let e = refusal(&typo);
        assert!(
            e.contains("provider.roles names `approvver`, which is not a role")
                && e.contains("approver, title, judgement, delegate"),
            "{e}"
        );
        // And a route may not carry the table: it belongs directly under [provider].
        let inside = "\
[provider]
fallback = [\"r\"]
[[provider.route]]
name = \"r\"
base_url = \"http://r/v1\"
model = \"rm\"
[provider.route.roles]
approver = \"r\"
";
        let e = refusal(inside);
        assert!(e.contains("roles"), "{e}");
    }

    #[test]
    fn aux_names_a_route_and_the_role_table_says_so() {
        let chain = parse(WITH_AUX).chain().unwrap();
        assert_eq!(chain.aux.as_ref().map(|r| r.name.as_str()), Some("cheap"));
        assert_eq!(chain.aux.unwrap().config.model, "cm");
        // `#799`: four rows, one per job. `aux` is the answer for the three that fall back to it.
        let roles = parse(WITH_AUX).chain().unwrap().roles();
        assert_eq!(roles.len(), 4, "one row per job");
        for row in ["approver", "title", "judgement"] {
            assert!(
                roles
                    .iter()
                    .any(|r| r.to_string() == format!("{row} \u{2192} cheap")),
                "{roles:?}"
            );
        }
        assert_eq!(
            roles[3].to_string(),
            "delegate \u{2192} default (no delegate route set)"
        );
    }

    #[test]
    fn delegate_names_a_route_and_the_role_table_says_so() {
        let c = parse(&WITH_AUX.replace("aux = \"cheap\"", "delegate = \"cheap\""));
        let chain = c.chain().unwrap();
        assert_eq!(
            chain.delegate.as_ref().map(|r| r.name.as_str()),
            Some("cheap")
        );
        assert!(chain.aux.is_none());
        let roles = chain.roles();
        assert_eq!(
            roles[0].to_string(),
            "approver \u{2192} default (no aux route set)"
        );
        assert_eq!(
            roles[2].to_string(),
            "judgement \u{2192} default (no aux route set)"
        );
        assert_eq!(roles[3].to_string(), "delegate \u{2192} cheap");
    }

    #[test]
    fn a_pin_overrules_the_aux_and_delegate_routes_and_the_role_table_says_pinned() {
        // Both keys set, and `--route cheap`: every role is on `cheap`, because a pin bounds
        // where this run's text may go.
        let mut c =
            parse(&WITH_AUX.replace("aux = \"cheap\"", "aux = \"cheap\"\ndelegate = \"cheap\""));
        c.pin_route(Some("cheap"), &|_| None).unwrap();
        let chain = c.chain().unwrap();
        assert_eq!(chain.source, ChainSource::Pinned);
        assert_eq!(
            chain.aux.as_ref().map(|r| r.name.as_str()),
            Some("cheap"),
            "the pinned route, not the key's own value"
        );
        assert_eq!(
            chain.delegate.as_ref().map(|r| r.name.as_str()),
            Some("cheap")
        );
        for role in chain.roles() {
            assert!(role.pinned, "{role} should be pinned");
            assert!(!role.set, "{role} should not claim the key decided it");
            assert_eq!(role.route, "cheap");
            assert!(role.to_string().ends_with("(pinned)"), "{role}");
        }

        // The same config without a pin keeps both keys.
        let c =
            parse(&WITH_AUX.replace("aux = \"cheap\"", "aux = \"cheap\"\ndelegate = \"cheap\""));
        let chain = c.chain().unwrap();
        assert!(chain.roles().iter().all(|r| r.set && !r.pinned));
    }

    #[test]
    fn an_unknown_empty_or_nested_delegate_route_is_refused_with_the_routes_that_exist() {
        let e = refusal(&WITH_AUX.replace("aux = \"cheap\"", "delegate = \"ghost\""));
        assert!(
            e.contains("provider.delegate names `ghost`") && e.contains("default, cheap"),
            "{e}"
        );
        // Empty means unset, the same as an absent line — the shipped config writes it that way.
        let c = parse(&WITH_AUX.replace("aux = \"cheap\"", "delegate = \"\""));
        c.validate_routes()
            .expect("an empty delegate is a config that loads");
        let e = refusal(
            "[[provider.route]]\nname=\"r\"\nbase_url=\"u\"\nmodel=\"m\"\ndelegate=\"r\"\n\
             [provider]\nfallback=[\"r\"]\n",
        );
        assert!(
            e.contains("`r`") && e.contains("`delegate`") && e.contains("directly"),
            "{e}"
        );
        let e = Config::from_toml_str("[provider]\ndelegate = 3\n").unwrap_err();
        assert!(e.contains("delegate"), "{e}");
    }

    #[test]
    fn the_delegate_tool_is_asked_about_by_default_and_the_policy_can_be_set_in_the_file() {
        assert_eq!(Config::default().tools.delegate, Policy::Ask);
        let cfg = Config::from_toml_str("[tools]\ndelegate = \"deny\"\n").unwrap();
        assert_eq!(cfg.tools.delegate, Policy::Deny);
        let starter = Config::from_toml_str(&super::tests::starter()).unwrap();
        assert_eq!(starter.tools.delegate, Policy::Ask);
        assert!(Config::from_toml_str("[tools]\ndelegate = \"yolo\"\n").is_err());
    }

    #[test]
    fn with_no_aux_the_summary_role_uses_the_selected_route_and_says_it_was_not_set() {
        let chain = parse(TWO_ROUTES).chain().unwrap();
        assert!(chain.aux.is_none());
        assert_eq!(
            chain.roles()[2].to_string(),
            "judgement \u{2192} local (no aux route set)"
        );
        let bare = parse("[provider]\nbase_url=\"u\"\nmodel=\"m\"\n");
        assert_eq!(
            bare.chain().unwrap().roles()[2].to_string(),
            "judgement \u{2192} default (no aux route set)"
        );
    }

    #[test]
    fn an_unknown_aux_route_is_refused_listing_the_routes_that_exist() {
        let e = refusal(&WITH_AUX.replace("aux = \"cheap\"", "aux = \"ghost\""));
        assert!(
            e.contains("provider.aux names `ghost`") && e.contains("default, cheap"),
            "{e}"
        );
        // Empty is not a misspelling to refuse any more: it is the shipped spelling of "no aux
        // route", and the file a first install writes has it in it (`empty_is_none`). A name that
        // is *set* and unknown is still refused, above.
        let c = parse(&WITH_AUX.replace("aux = \"cheap\"", "aux = \"\""));
        c.validate_routes()
            .expect("an empty aux route is a config that loads");
        assert!(c.chain().unwrap().aux.is_none());
    }

    #[test]
    fn aux_inside_a_route_is_refused_like_fallback_and_route() {
        let e = refusal(
            "[[provider.route]]\nname=\"r\"\nbase_url=\"u\"\nmodel=\"m\"\naux=\"r\"\n\
             [provider]\nfallback=[\"r\"]\n",
        );
        assert!(
            e.contains("`r`") && e.contains("`aux`") && e.contains("directly"),
            "{e}"
        );
    }

    #[test]
    fn a_wrong_typed_aux_is_an_error_naming_the_key() {
        let e = Config::from_toml_str("[provider]\naux = 3\n").unwrap_err();
        assert!(e.contains("aux"), "{e}");
    }

    #[test]
    fn aux_may_name_the_default_route_when_provider_is_one() {
        let c = parse(&WITH_AUX.replace("aux = \"cheap\"", "aux = \"default\""));
        assert_eq!(c.chain().unwrap().aux.unwrap().name, "default");
        let tuning_only = "[provider]\naux = \"default\"\nmax_retries = 1\n\
             [[provider.route]]\nname=\"r\"\nbase_url=\"u\"\nmodel=\"m\"\n";
        assert!(refusal(tuning_only).contains("Routes that exist: r"));
    }

    #[test]
    fn a_wrong_typed_route_value_is_an_error_and_not_a_default() {
        let bad =
            "[[provider.route]]\nname=\"r\"\nbase_url=\"u\"\nmodel=\"m\"\ntimeout_secs=\"soon\"\n";
        let e = Config::from_toml_str(bad).unwrap_err();
        assert!(e.contains("timeout_secs") || e.contains("soon"), "{e}");
        let e = Config::from_toml_str("[provider]\nfallback = \"local\"\n").unwrap_err();
        assert!(e.contains("fallback") || e.contains("sequence"), "{e}");
    }

    #[test]
    fn routes_with_no_fallback_and_no_pin_say_what_to_set() {
        let e = refusal("[[provider.route]]\nname=\"r\"\nbase_url=\"u\"\nmodel=\"m\"\n");
        assert!(
            e.contains("fallback") && e.contains("--route") && e.contains("r"),
            "{e}"
        );
    }

    #[test]
    fn with_no_fallback_and_no_pin_the_chain_is_the_default_route_alone() {
        let c = parse(
            "[provider]\nbase_url=\"http://d/v1\"\nmodel=\"dm\"\n\
             [[provider.route]]\nname=\"r\"\nbase_url=\"u\"\nmodel=\"m\"\n",
        );
        let chain = c.chain().unwrap();
        assert_eq!(chain.source, ChainSource::Default);
        assert_eq!(chain.routes.len(), 1);
        assert_eq!(chain.routes[0].name, "default");
        let bare = parse("[provider]\nbase_url=\"http://d/v1\"\nmodel=\"dm\"\n");
        assert_eq!(bare.chain().unwrap().source, ChainSource::Default);
    }

    #[test]
    fn a_bare_config_still_says_what_is_wrong_with_provider() {
        let e = Config::default()
            .require_provider()
            .unwrap_err()
            .to_string();
        assert!(e.contains("provider.base_url is not set"), "{e}");
        assert!(e.contains("eclipse config init"), "{e}");
        let c = parse("[provider]\nbase_url=\"u\"\n");
        assert!(c
            .require_provider()
            .unwrap_err()
            .to_string()
            .contains("provider.model is not set"));
    }

    #[test]
    fn a_pin_selects_one_route_and_marks_the_chain_pinned() {
        let mut c = parse(TWO_ROUTES);
        c.pin_route(Some("big"), &env_of(&[])).unwrap();
        let chain = c.chain().unwrap();
        assert_eq!(chain.source, ChainSource::Pinned);
        assert_eq!(chain.routes.len(), 1);
        assert_eq!(chain.routes[0].name, "big");
    }

    #[test]
    fn an_unknown_pin_lists_the_routes_that_exist() {
        let mut c = parse(TWO_ROUTES);
        let e = c
            .pin_route(Some("nope"), &env_of(&[]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("`nope`") && e.contains("local, big"), "{e}");
        let e = c
            .pin_route(Some(" "), &env_of(&[]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("--route needs a route name"), "{e}");
    }

    #[test]
    fn eclipse_route_is_honoured_when_the_flag_is_absent_and_the_flag_wins() {
        let mut c = parse(TWO_ROUTES);
        c.pin_route(None, &env_of(&[("ECLIPSE_ROUTE", "big")]))
            .unwrap();
        assert_eq!(c.route_pin.as_deref(), Some("big"));
        c.pin_route(Some("local"), &env_of(&[("ECLIPSE_ROUTE", "big")]))
            .unwrap();
        assert_eq!(c.route_pin.as_deref(), Some("local"));
        let mut c = parse(TWO_ROUTES);
        c.dotenv
            .values
            .insert("ECLIPSE_ROUTE".into(), "local".into());
        c.pin_route(None, &env_of(&[])).unwrap();
        assert_eq!(
            c.route_pin.as_deref(),
            Some("local"),
            "the .env chain counts too"
        );
        let mut c = parse(TWO_ROUTES);
        c.pin_route(None, &env_of(&[])).unwrap();
        assert_eq!(c.route_pin, None);
    }

    #[test]
    fn a_route_takes_its_key_from_its_own_api_key_env_and_eclipse_api_key_is_default_only() {
        let mut c = parse(
            "[provider]\nbase_url=\"http://d/v1\"\nmodel=\"dm\"\n\
             [[provider.route]]\nname=\"r\"\nbase_url=\"u\"\nmodel=\"m\"\napi_key_env=\"R_KEY\"\n",
        );
        c.apply_env(&env_of(&[
            ("R_KEY", "from-r"),
            ("ECLIPSE_API_KEY", "for-default"),
        ]));
        assert_eq!(c.provider.api_key.as_deref(), Some("for-default"));
        assert_eq!(
            c.provider.route[0].config.api_key.as_deref(),
            Some("from-r")
        );

        let mut only_routes = parse(TWO_ROUTES);
        only_routes.apply_env(&env_of(&[("ECLIPSE_API_KEY", "stray")]));
        assert_eq!(
            only_routes.provider.api_key, None,
            "no phantom default route"
        );
        assert_eq!(only_routes.provider.route[0].config.api_key, None);
    }

    #[test]
    fn the_redacted_config_hides_every_routes_key_and_round_trips() {
        let c = parse(TWO_ROUTES);
        let t = c.to_toml_redacted().unwrap();
        assert!(!t.contains("hunter2"), "{t}");
        assert!(
            t.contains("[[provider.route]]") && t.contains("<redacted>"),
            "{t}"
        );
        let back = parse(&t);
        assert_eq!(back.provider.fallback, c.provider.fallback);
        assert_eq!(back.provider.route.len(), 2);
        assert_eq!(back.provider.route[1].config.timeout_secs, 30);
    }

    #[test]
    fn a_config_without_routes_prints_no_provider_route_keys() {
        // The table, not the letters: `[vision] route` is a key of its own, and a substring check
        // for the word would have made that a regression instead of a setting.
        let c = parse("[provider]\nbase_url=\"u\"\nmodel=\"m\"\n");
        let t = c.to_toml_redacted().unwrap();
        let parsed: toml::Value = toml::from_str(&t).unwrap();
        let provider = parsed.get("provider").expect("a provider table");
        for absent in ["route", "fallback", "aux", "delegate"] {
            assert!(
                provider.get(absent).is_none(),
                "`provider.{absent}` printed for a config with one route: {t}"
            );
        }
    }

    #[test]
    fn a_bad_route_table_is_refused_when_the_config_is_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("c.toml");
        std::fs::write(&path, "[provider]\nfallback = [\"ghost\"]\n").unwrap();
        let e = Config::load_with(Some(&path), &env_of(&[]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("`ghost`"), "{e}");
    }

    #[test]
    fn context_policy_defaults_and_the_rail_it_derives() {
        let c = ContextPolicyConfig::default();
        assert!(
            c.judge,
            "the model half is the judgement pass, and it ships on: compile plus one bounded call"
        );
        assert_eq!(
            c.judge_timeout_secs, 45,
            "`#2594`: a local thinking judge answered in ~14 s off and not inside 45 s on; 20 s \
             dropped the pass inside the noise"
        );
        assert_eq!(
            c.handoff_chars, 12_000,
            "`#2594`: a 574-message drop projects to ~5,750 characters before the judgement \
             section, which is capped at a quarter of this"
        );
        assert_eq!(c.compact_at, 0.70);
        assert_eq!(
            c.protect_last_n, 6,
            "the tail keeps six turns: twenty left a tool-heavy session at 87% after a manual \
             compaction"
        );
        assert_eq!(c.window_tokens, 0, "no window is invented");
        assert_eq!(c.budget_for(0), 0, "no window, no rail");
        assert_eq!(
            c.budget_for(327_680),
            229_376,
            "`#2164`: 0.70 of a 327,680 window — the rail a live tool-heavy session needed, not \
             the 85% that landed past the provider's real window"
        );
        let off = ContextPolicyConfig {
            compact_at: 0.0,
            ..c.clone()
        };
        assert_eq!(off.budget_for(327_680), 0, "compact_at = 0 is off");
        let half = ContextPolicyConfig {
            compact_at: 0.5,
            ..c
        };
        assert_eq!(half.budget_for(131_072), 65_536);
    }

    /// `#2582`: the rail is a share of the window less the reply the route is asked for, and a
    /// reply cap that is absent, zero, or no smaller than the window reserves nothing.
    #[test]
    fn the_rail_is_a_share_of_the_window_less_the_reply() {
        let c = ContextPolicyConfig::default();
        assert_eq!(
            c.budget_reserving(327_680, 8_192),
            ((327_680 - 8_192) as f64 * 0.7) as usize,
            "floor((window - max_tokens) * compact_at)"
        );
        assert_eq!(c.budget_reserving(327_680, 8_192), 223_641);
        assert_eq!(c.budget_reserving(327_680, 0), c.budget_for(327_680));
        assert_eq!(c.budget_reserving(327_680, 327_680), c.budget_for(327_680));
        assert_eq!(c.budget_reserving(0, 8_192), 0, "no window, no rail");
        let off = ContextPolicyConfig {
            compact_at: 0.0,
            ..c
        };
        assert_eq!(
            off.budget_reserving(327_680, 8_192),
            0,
            "compact_at = 0 is off"
        );
    }

    /// `#1315`: the tail's size is a key, and unset means a quarter of the window in force.
    /// `0` is the spelling for "no budget", which is what 0.27.0 did before the key existed.
    #[test]
    fn the_tail_budget_is_a_quarter_of_the_window_unless_a_person_says_otherwise() {
        let unset = parse("[context]\nwindow_tokens = 131072\n");
        assert_eq!(unset.context.protect_last_tokens, None);
        assert_eq!(unset.context.tail_budget_for(131_072), 32_768);
        assert_eq!(
            unset.context.tail_budget_for(0),
            0,
            "a window nobody stated is not a budget"
        );
        let off = parse("[context]\nprotect_last_tokens = 0\nwindow_tokens = 131072\n");
        assert_eq!(off.context.tail_budget_for(131_072), 0, "0 is no budget");
        let set = parse("[context]\nprotect_last_tokens = 9000\n");
        assert_eq!(set.context.tail_budget_for(131_072), 9_000);
    }

    #[test]
    fn a_compact_at_outside_the_window_is_a_config_error_naming_the_key() {
        for bad in ["1.5", "-0.2"] {
            let c = parse(&format!("[context]\ncompact_at = {bad}\n"));
            let err = c.context.validate().unwrap_err().to_string();
            assert!(
                err.contains("context.compact_at"),
                "{bad} must be named in the error: {err}"
            );
        }
        assert!(parse("[context]\ncompact_at = 0.6\n")
            .context
            .validate()
            .is_ok());
        assert!(parse("[context]\ncompact_at = 0\n")
            .context
            .validate()
            .is_ok());
    }

    fn sample_route(name: &str, url: &str, model: &str) -> RouteConfig {
        RouteConfig {
            name: name.into(),
            max_parallel: None,
            group: None,
            config: ProviderConfig {
                base_url: url.into(),
                model: model.into(),
                profile: Some("custom".into()),
                ..Default::default()
            },
        }
    }

    /// `#3140`: `validate_route` is the gate `route_add`/`route_update` go through, so a rule
    /// `Config::validate_routes` keeps has to be kept here too — a route carrying its own `roles`
    /// table passed this check, was written without the table, and failed the read-back with a
    /// mismatch instead of naming the key.
    #[test]
    fn a_route_carrying_its_own_roles_table_is_refused_by_validate_route() {
        let mut route = sample_route("r", "http://r/v1", "rm");
        assert!(
            validate_route(&route).is_ok(),
            "a plain route is fine: {:?}",
            validate_route(&route)
        );
        route.config.roles.insert("approver".into(), "other".into());
        let said = validate_route(&route).expect_err("roles inside a route is refused");
        assert!(said.contains("roles"), "the refusal names the key: {said}");
        assert!(said.contains("route `r`"), "and the route: {said}");
        // And the load path refuses the same file, so the two agree: a route carrying its own
        // `[provider.route.roles]` table parses, and `validate_routes` rejects it.
        let text = "[provider]\nfallback = [\"r\"]\n\n[[provider.route]]\nname = \"r\"\n\
                    base_url = \"http://r/v1\"\nmodel = \"rm\"\n[provider.route.roles]\n\
                    approver = \"r\"\n";
        let parsed = Config::from_toml_str(text).expect("the table parses onto the route");
        let route_cfg = parsed
            .provider
            .route
            .iter()
            .find(|r| r.name == "r")
            .unwrap();
        assert!(
            !route_cfg.config.roles.is_empty(),
            "the table lands on the route, which is what validate_route now refuses"
        );
        let e = parsed.validate_routes().unwrap_err().to_string();
        assert!(e.contains("roles"), "{e}");
    }

    /// `#3139`: `route_references` promised to name every key `validate_routes` checks and omitted
    /// `[provider.roles]` — so a route named only there looked unreferenced, and
    /// `route_detach_and_remove` skipped detaching the entry, leaving a file the removal then
    /// refused at the read-back.
    #[test]
    fn a_route_named_in_the_roles_table_is_referenced_and_detached() {
        let text = "[provider]\n\
base_url = \"https://api.example.com/v1\"\n\
model = \"m\"\n\
\n\
[provider.roles]\n\
delegate = \"big\"\n\
\n\
[[provider.route]]\n\
name = \"big\"\n\
base_url = \"https://api.example.com/v1\"\n\
model = \"large\"\n";
        let cfg = Config::from_toml_str(text).unwrap();
        assert_eq!(
            cfg.route_references("big"),
            vec!["provider.roles.delegate"],
            "the table is a reference, by the key's own spelling"
        );
        // Every reference the tool reports is detached, and the removal then loads.
        let (out, detached) = route_detach_and_remove(text, "big").expect("the detach succeeds");
        assert_eq!(detached, vec!["provider.roles.delegate"]);
        assert!(
            out.contains("# delegate = \"big\""),
            "the entry is commented out, not deleted: {out}"
        );
        let after = parse_text(&out).expect("parses after detach");
        after
            .validate_routes()
            .expect("the detached file passes validate_routes");
        assert!(
            after.route_references("big").is_empty(),
            "nothing references the route that was removed"
        );
    }

    #[test]
    fn a_route_is_added_after_the_last_route_and_the_comments_survive() {
        let before = "# header note\n\
[provider]\n\
base_url = \"http://127.0.0.1:8080/v1\"\n\
model = \"main\"\n\
\n\
# first local route\n\
[[provider.route]]\n\
name = \"one\"\n\
base_url = \"http://127.0.0.1:8081/v1\"\n\
# max_tokens = 4096\n\
model = \"m1\"\n\
\n\
# second local route\n\
[[provider.route]]\n\
name = \"two\"\n\
base_url = \"http://127.0.0.1:8082/v1\"\n\
model = \"m2\"\n\
\n\
# mcp server below\n\
[[mcp]]\n\
name = \"srv\"\n\
command = \"echo\"\n";

        let third = RouteConfig {
            name: "three".into(),
            max_parallel: Some(2),
            group: None,
            config: ProviderConfig {
                base_url: "https://api.example.com/v1".into(),
                model: "m3".into(),
                profile: Some("openai".into()),
                api_key_env: Some("EXAMPLE_API_KEY".into()),
                ..Default::default()
            },
        };
        let out = route_add(before, &third).expect("adding a third route succeeds");

        // Every original line survives in its original order.
        let mut cursor = 0;
        for orig in before.lines() {
            if orig.is_empty() {
                continue;
            }
            let pos = out[cursor..]
                .find(orig)
                .unwrap_or_else(|| panic!("lost line {orig:?}:\n{out}"));
            cursor += pos + orig.len();
        }
        // Inserted after the second route and before `[[mcp]]`.
        let two_at = out.find("name = \"two\"").unwrap();
        let three_at = out.find("name = \"three\"").unwrap();
        let mcp_at = out.find("[[mcp]]").unwrap();
        assert!(two_at < three_at && three_at < mcp_at, "{out}");
        // Only non-default keys are emitted, with `name` first.
        assert!(!out.contains("timeout_secs"), "{out}");
        assert!(!out.contains("stream ="), "{out}");
        assert!(
            out.contains("[[provider.route]]\nname = \"three\""),
            "{out}"
        );

        let cfg = parse_text(&out).expect("edited text parses");
        let names: Vec<&str> = cfg.provider.route.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["one", "two", "three"]);
        assert_eq!(cfg.provider.route[2], third);
    }

    #[test]
    fn a_route_edit_rewrites_only_the_keys_that_changed() {
        // A raw string, not a `\`-continued one: a continuation swallows the indentation of the
        // next line, which is exactly the whitespace this test is about.
        let before = r#"[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "main"

[[provider.route]]
name = "fast"
base_url = "http://127.0.0.1:8081/v1" # local box
model = "old-model"
stop = [
    "</s>",
    "<|end|>",
]

[[provider.route]]
name = "cloud"
base_url = "https://api.example.com/v1"
model = "big"
"#;

        let out = route_update(before, "fast", |r| {
            r.config.model = "new-model".into();
        })
        .expect("updating model succeeds");

        assert!(
            out.contains("base_url = \"http://127.0.0.1:8081/v1\" # local box"),
            "inline comment survived verbatim:\n{out}"
        );
        assert!(
            out.contains("stop = [\n    \"</s>\",\n    \"<|end|>\",\n]"),
            "multi-line value survived verbatim:\n{out}"
        );
        assert!(out.contains("model = \"new-model\""), "{out}");
        assert!(!out.contains("model = \"old-model\""), "{out}");

        let cfg = parse_text(&out).expect("edited text parses");
        assert_eq!(cfg.provider.route[0].config.model, "new-model");
        assert_eq!(
            cfg.provider.route[0].config.stop,
            Some(vec!["</s>".into(), "<|end|>".into()])
        );
        assert_eq!(cfg.provider.route[1].name, "cloud");
        assert_eq!(cfg.provider.route[1].config.model, "big");

        // Missing route is refused naming the requested route.
        let err = route_update(before, "ghost", |_| {}).unwrap_err();
        assert!(err.contains("ghost"), "{err}");
    }

    /// `#1930`: `array_spans` ended a block at any `[`-prefixed line, so a route carrying a
    /// sub-table of its own — `[provider.route.extra_body]` — looked finished at that header.
    /// Removing the route orphaned the sub-table under its neighbour, and updating it lost the
    /// keys the sub-table held.
    #[test]
    fn a_sub_table_inside_a_route_belongs_to_that_route() {
        let before = r#"[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "main"

[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8081/v1"
model = "m1"

[provider.route.extra_body]
headers = { Authorization = "Bearer local-token" }

[[provider.route]]
name = "cloud"
base_url = "https://api.example.com/v1"
model = "big"
"#;
        let lines: Vec<String> = before.lines().map(str::to_string).collect();
        let spans = route_spans(&lines);
        let names: Vec<Option<&str>> = spans.iter().map(|span| span.name.as_deref()).collect();
        assert_eq!(
            names,
            vec![Some("local"), Some("cloud")],
            "two routes, and the sub-table is not an entry of its own"
        );

        // Removing the route takes the sub-table with it, instead of leaving it attached to
        // whatever entry comes next.
        let removed = route_remove(before, "local").expect("removing `local` succeeds");
        assert!(
            !removed.contains("extra_body") && !removed.contains("local-token"),
            "the sub-table went with the route it described: {removed}"
        );
        let cfg = parse_text(&removed).expect("the result still loads");
        let left: Vec<&str> = cfg.provider.route.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(left, ["cloud"]);

        // An edit keeps the sub-table where it is, and the entry still reads back equal — which is
        // what an update that dropped its fields could not do.
        let updated = route_update(before, "local", |r| r.config.model = "m2".into())
            .expect("updating `local` succeeds");
        assert!(
            updated.contains("[provider.route.extra_body]") && updated.contains("local-token"),
            "the sub-table stayed: {updated}"
        );
        let cfg = parse_text(&updated).expect("the result still loads");
        assert_eq!(cfg.provider.route[0].config.model, "m2");
        assert!(
            cfg.provider.route[0].config.extra_body.is_some(),
            "and the entry still carries what the sub-table said"
        );
    }

    /// `#2324`: `[provider.route.extra_body.chat_template_kwargs]` is the entry's `extra_body`
    /// table spelled one level deeper, not a key called `chat_template_kwargs`. `key_of` read the
    /// last path segment, so `extra_body` was never marked seen and the diff spliced a second
    /// `extra_body = { … }` above the sub-table; TOML then read the table twice and the read-back
    /// refused the save.
    #[test]
    fn a_nested_sub_table_is_the_field_it_belongs_to() {
        let before = r#"[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "main"

[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8081/v1"
model = "m1"

[provider.route.extra_body.chat_template_kwargs]
enable_thinking = false
"#;
        let updated = route_update(before, "local", |r| r.config.model = "m2".into())
            .expect("a route whose extra_body is a nested sub-table is editable");
        assert_eq!(
            updated.matches("extra_body").count(),
            1,
            "one definition of the field, no inline duplicate spliced above the header:\n{updated}"
        );
        assert!(
            updated.contains("[provider.route.extra_body.chat_template_kwargs]"),
            "the nested header is untouched:\n{updated}"
        );
        let cfg = parse_text(&updated).expect("the result loads");
        assert_eq!(cfg.provider.route[0].config.model, "m2");
        assert_eq!(
            cfg.provider.route[0]
                .config
                .extra_body
                .as_ref()
                .and_then(|body| body.get("chat_template_kwargs"))
                .and_then(|kwargs| kwargs.get("enable_thinking"))
                .and_then(serde_json::Value::as_bool),
            Some(false),
            "and the entry still carries the nested table"
        );

        // Clearing `extra_body` takes both headers and their bodies, not the field alone.
        let cleared = route_update(before, "local", |r| r.config.extra_body = None)
            .expect("clearing a nested extra_body is editable");
        assert!(
            !cleared.contains("chat_template_kwargs"),
            "the nested sub-table went with the field it belonged to:\n{cleared}"
        );
        let cfg = parse_text(&cleared).expect("the result loads");
        assert!(cfg.provider.route[0].config.extra_body.is_none());
    }

    /// `#2783`: a dotted key sets a field the same way a nested sub-table header does. `key_of`
    /// rejected it, so `extra_body` was never marked seen, an inline `extra_body = { … }` was
    /// spliced above it and the read-back refused every save on that entry.
    #[test]
    fn a_dotted_key_is_the_field_it_belongs_to() {
        let before = r#"[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "main"

[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8081/v1"
model = "m1"
extra_body.chat_template_kwargs.enable_thinking = false
"#;
        let updated = route_update(before, "local", |r| r.config.model = "m2".into())
            .expect("a route whose extra_body is a dotted key is editable");
        assert_eq!(
            updated.matches("extra_body").count(),
            1,
            "one definition of the field, no inline duplicate spliced above the dotted key:\n{updated}"
        );
        assert!(
            updated.contains("extra_body.chat_template_kwargs.enable_thinking = false"),
            "the dotted key is untouched:\n{updated}"
        );
        let cfg = parse_text(&updated).expect("the result loads");
        assert_eq!(cfg.provider.route[0].config.model, "m2");
        assert_eq!(
            cfg.provider.route[0]
                .config
                .extra_body
                .as_ref()
                .and_then(|body| body.get("chat_template_kwargs"))
                .and_then(|kwargs| kwargs.get("enable_thinking"))
                .and_then(serde_json::Value::as_bool),
            Some(false),
            "and the entry still carries the dotted value"
        );

        // A dotted `[mcp]` policy key is the same shape on the other array entry.
        let mcp = r#"[[mcp]]
name = "mine"
command = "npx"
policies.read = "allow"
"#;
        let edited = mcp_update(mcp, "mine", |spec| spec.command = "node".into())
            .expect("an mcp entry whose policies are a dotted key is editable");
        assert_eq!(
            edited.matches("policies").count(),
            1,
            "one definition of policies, no inline duplicate:\n{edited}"
        );
        let cfg = parse_text(&edited).expect("the result loads");
        assert_eq!(cfg.mcp[0].name, "mine");
        assert_eq!(
            cfg.mcp[0].policies.get("read"),
            Some(&Policy::Allow),
            "and the dotted policy key survived the edit"
        );
    }

    /// `#2784`: `parse_text` proves the config the *loader* would build, not the file alone.
    /// `Config::load_layers` runs `apply_env` before it validates, so `ECLIPSE_BASE_URL` pointing
    /// off this machine while `[generation] comfyui = "default"` and `allow_cloud = false` is a
    /// config the next start refuses — and a writer that only parsed the file proved and saved it.
    /// The one part of this that has to touch the process environment, because `parse_text` takes
    /// no `EnvFn`; the `Guard` is the same shape `parse_text_normalises_the_profile_...` uses.
    #[test]
    fn parse_text_validates_the_environment_the_loader_would_apply() {
        let text = "\
[provider]
base_url = \"http://127.0.0.1:8080/v1\"
model = \"m\"

[generation]
comfyui = \"default\"
allow_cloud = false
";
        // Locally: the file as written is fine, and stays fine.
        parse_text(text).expect("a local base_url with a default comfyui route loads");

        // The same file with the `default` route pointed at a cloud host: the loader applies the
        // override before validating, so this is the refusal it gives.
        let exported = |k: &str| match k {
            "ECLIPSE_BASE_URL" => Some("https://api.example.com/v1".to_string()),
            _ => None,
        };
        let mut effective = parse_text(text).expect("the file alone still parses");
        effective.apply_env(&exported);
        let refusal = effective
            .validate_routes()
            .expect_err("a remote base_url under a non-local comfyui route is refused")
            .to_string();
        assert!(
            refusal.contains("allow_cloud") && refusal.contains("api.example.com"),
            "{refusal}"
        );

        // And the proof itself sees the same thing: with that variable exported, `parse_text` has
        // to refuse, because `Config::load_layers` would.
        struct Guard(&'static str, Option<String>);
        impl Drop for Guard {
            fn drop(&mut self) {
                match self.1.take() {
                    Some(v) => std::env::set_var(self.0, v),
                    None => std::env::remove_var(self.0),
                }
            }
        }
        let _url = Guard("ECLIPSE_BASE_URL", std::env::var("ECLIPSE_BASE_URL").ok());
        std::env::set_var("ECLIPSE_BASE_URL", "https://api.example.com/v1");
        let err = parse_text(text)
            .expect_err("parse_text applies the environment the loader applies")
            .to_string();
        assert!(err.contains("allow_cloud"), "{err}");
    }

    /// `#2325`: an array element written as a `"""` block may hold a `]`. `value_end` counted that
    /// `]` as the array's close because the block's opener sat on a continuation line, so the edit
    /// replaced only part of the array and left the rest of the string dangling.
    #[test]
    fn a_bracket_inside_a_block_string_on_a_continuation_line_does_not_end_the_value() {
        let text = r#"[provider]
stop = [
"""
] not the end
""",
"x",
]
model = "main"
"#;
        let edited = toml_set_value(text, "provider", "stop", "[\"a\"]");
        assert_eq!(
            edited, "[provider]\nstop = [\"a\"]\nmodel = \"main\"\n",
            "the whole array is replaced and the file after it is untouched"
        );
        let cfg = parse_text(&edited).expect("the result loads");
        assert_eq!(cfg.provider.stop.as_deref(), Some(&["a".to_string()][..]));
        assert_eq!(cfg.provider.model, "main");
    }

    /// `#2326`: a `[Chorus]` line inside a `"""` block is text, whoever asks. The sub-table span
    /// and the "first header in rebuilt" lookup both used `is_table_header` alone, so a span ended
    /// at that line and a new key was spliced into the string — each edit produced a file the
    /// read-back refused.
    #[test]
    fn a_bracketed_line_inside_a_multiline_string_is_never_a_sub_table() {
        // A new key goes above `[mcp.policies]`, not inside the lyric block held in `args`.
        let text = r#"[[mcp]]
name = "box"
command = "run"
args = [
"""
[Chorus]
""",
]

[mcp.policies]
"read" = "deny"
"#;
        let out = mcp_update(text, "box", |entry| entry.disabled = true)
            .expect("an entry whose args hold a lyric block is editable");
        let at = |needle: &str| {
            out.find(needle)
                .unwrap_or_else(|| panic!("{needle:?} is missing:\n{out}"))
        };
        assert!(
            at("disabled = true") < at("[mcp.policies]"),
            "the new key is above the sub-table, not spliced into the string:\n{out}"
        );
        assert!(
            out.contains("args = [\n\"\"\"\n[Chorus]\n\"\"\",\n]"),
            "the lyric block is byte for byte:\n{out}"
        );
        let cfg = parse_text(&out).expect("the result loads");
        assert_eq!(cfg.mcp[0].args.len(), 1);
        assert_eq!(cfg.mcp[0].args[0], "[Chorus]\n");
        assert!(cfg.mcp[0].disabled);

        // A sub-table whose value is a block string is one value: clearing `extra_body` takes the
        // header and every line under it, `[Chorus]` and the closing quotes included.
        let route = r#"[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "main"

[[provider.route]]
name = "local"
base_url = "http://127.0.0.1:8081/v1"
model = "m"

[provider.route.extra_body]
chat_template = """
[Chorus]
"""
"#;
        let cleared = route_update(route, "local", |r| r.config.extra_body = None)
            .expect("a sub-table holding a block string is editable");
        assert!(
            !cleared.contains("Chorus"),
            "the block string went with the sub-table it belonged to:\n{cleared}"
        );
        let cfg = parse_text(&cleared).expect("the result loads");
        assert!(cfg.provider.route[0].config.extra_body.is_none());
    }

    /// `#2329`: the stamp is top-level metadata. `stamp_version` searched every line, so a
    /// `config_version = …` line inside a `"""` block was overwritten — the string corrupted and the
    /// file left unstamped.
    #[test]
    fn stamping_the_version_leaves_a_config_version_inside_a_string_alone() {
        let text = r#"[agent]
system_prompt = """
config_version = 999
"""
"#;
        let stamped = stamp_version(text, 7).expect("the stamped file loads");
        assert!(
            stamped.starts_with("config_version = 7\n"),
            "the stamp went in at the top:\n{stamped}"
        );
        assert!(
            stamped.contains("config_version = 999"),
            "the string's own line is untouched:\n{stamped}"
        );
        let cfg = parse_text(&stamped).expect("the result parses");
        assert_eq!(cfg.config_version, 7);
        assert_eq!(cfg.agent.system_prompt.trim(), "config_version = 999");

        // An existing top-level stamp is still replaced, not duplicated.
        let stamped = stamp_version(&stamped, 8).expect("restamping is still a load");
        assert_eq!(
            stamped.matches("config_version = 8").count(),
            1,
            "{stamped}"
        );
        assert!(stamped.contains("config_version = 999"), "{stamped}");
    }

    /// `#2330`: a `[mcp.x]`/`[provider.route.x]` line inside a `"""` block is the string's text, not
    /// a sub-table. `body_without_array_path` stripped the prefix there too, so the "before" entry
    /// and the read-back disagreed on the string and the edit was refused.
    #[test]
    fn a_sub_table_prefix_inside_a_block_string_keeps_its_path_in_the_fragment() {
        let text = r#"[[mcp]]
name = "box"
command = "run"
args = [
"""
[mcp.policies]
""",
]
"#;
        let out = mcp_update(text, "box", |entry| entry.disabled = true)
            .expect("a bracket line inside a block string is not a sub-table");
        assert!(
            out.contains("[mcp.policies]"),
            "the string is byte for byte:\n{out}"
        );
        let cfg = parse_text(&out).expect("the result loads");
        assert_eq!(cfg.mcp[0].args[0], "[mcp.policies]\n");
        assert!(cfg.mcp[0].disabled);
    }

    /// `#2327`: a value holding a newline, a tab or a control character stays one escaped line.
    /// `escape_toml` escaped only `\` and `"`, so `toml_set_string` wrote a raw newline inside a
    /// basic string and the file stopped parsing.
    #[test]
    fn a_value_holding_a_newline_is_written_as_one_escaped_string() {
        let out = toml_set_string("[agent]\n", "agent", "system_prompt", "one\ntwo\t\"three\"");
        assert_eq!(
            out, "[agent]\nsystem_prompt = \"one\\ntwo\\t\\\"three\\\"\"\n",
            "the newline and the tab are escapes, not raw bytes"
        );
        assert_eq!(
            parse_text(&out).unwrap().agent.system_prompt,
            "one\ntwo\t\"three\""
        );

        // A control character is spelled `\u00XX`, which TOML reads back as the same character.
        let out = toml_set_string("[agent]\n", "agent", "system_prompt", "bell\u{7}");
        assert!(
            out.contains("system_prompt = \"bell\\u0007\""),
            "a control character is escaped too:\n{out}"
        );
        parse_text(&out).expect("the result loads");
    }

    /// `#2180`: the "before" entry is parsed the way the read-back parses it — with `${VAR}`
    /// substituted — so an entry that keeps its key or url in the environment can still be edited.
    /// Raw, `before` held the literal `${VAR}` while the read-back held the value, the two never
    /// compared equal, and every edit was refused with "nothing was saved".
    #[test]
    fn an_edit_parses_an_interpolated_entry_like_the_read_back_does() {
        let text = "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"main\"\n\n\
                    [[provider.route]]\nname = \"cloud\"\n\
                    base_url = \"https://api.example.com/v1\"\nmodel = \"big\"\n\
                    api_key = \"${ECLIPSE_AUDIT_UNSET:-placeholder-key}\"\n\n\
                    [[mcp]]\nname = \"box\"\ntransport = \"http\"\n\
                    url = \"${ECLIPSE_AUDIT_UNSET:-http://127.0.0.1:9/mcp}\"\n";
        let out = route_update(text, "cloud", |r| r.config.model = "bigger".into())
            .expect("a route whose key is a `${VAR}` is editable");
        assert!(
            out.contains("api_key = \"${ECLIPSE_AUDIT_UNSET:-placeholder-key}\""),
            "the variable stays in the file, unexpanded:\n{out}"
        );
        assert_eq!(
            parse_text(&out).expect("the result loads").provider.route[0]
                .config
                .model,
            "bigger"
        );

        let out = mcp_update(&out, "box", |entry| entry.prefix = "b_".into())
            .expect("an entry whose url is a `${VAR}` is editable");
        assert!(
            out.contains("url = \"${ECLIPSE_AUDIT_UNSET:-http://127.0.0.1:9/mcp}\""),
            "the url keeps its variable:\n{out}"
        );
        let cfg = parse_text(&out).expect("the result loads");
        assert_eq!(cfg.mcp[0].prefix, "b_");
        assert_eq!(cfg.mcp[0].url.as_deref(), Some("http://127.0.0.1:9/mcp"));
    }

    /// `#2183`: an `extra_body` holding a newline is written as one escaped line. `Value`'s own
    /// `Display` wrote a `"""` block, which `rendered_key_lines` truncated — the diff then
    /// spliced in an unterminated string and the read-back refused the save.
    #[test]
    fn a_route_whose_extra_body_holds_a_newline_still_round_trips() {
        let text = "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"main\"\n\n\
                    [[provider.route]]\nname = \"local\"\n\
                    base_url = \"http://127.0.0.1:8081/v1\"\nmodel = \"m\"\n\
                    extra_body = { chat_template = \"a\\nb\" }\n";
        let out = route_update(text, "local", |r| r.config.model = "m2".into())
            .expect("a route whose extra_body holds a newline is editable");
        assert!(
            !out.contains("\"\"\""),
            "no block string is written:\n{out}"
        );
        assert!(
            out.contains("chat_template = \"a\\nb\""),
            "the newline stays escaped, on the one line:\n{out}"
        );
        let cfg = parse_text(&out).expect("the result loads");
        assert_eq!(cfg.provider.route[0].config.model, "m2");
        assert!(
            cfg.provider.route[0].config.extra_body.is_some(),
            "and the entry still carries its extra body"
        );
    }

    /// `#2258`: an `args` element holding a newline is written as one escaped line. `Value`'s own
    /// `Display` wrote a `"""` block, which `rendered_key_lines` truncated at its first line — the
    /// diff spliced in an unterminated string and `readback_mcp` refused the save.
    #[test]
    fn an_mcp_argument_holding_a_newline_is_written_as_one_escaped_line() {
        let text = "[[mcp]]\nname = \"box\"\ncommand = \"run\"\n";
        let out = mcp_update(text, "box", |entry| {
            entry.args = vec!["a\n[Chorus]".into()];
        })
        .expect("an argument holding a newline is editable");
        assert!(
            !out.contains("\"\"\""),
            "no block string is written:\n{out}"
        );
        assert!(
            out.contains("args = [\"a\\n[Chorus]\"]"),
            "the newline stays escaped, on the one line:\n{out}"
        );
        let cfg = parse_text(&out).expect("the result loads");
        assert_eq!(cfg.mcp[0].args, ["a\n[Chorus]"]);
    }

    /// The other half of `#2258`: `render_route_entry` writes a `stop` sequence through the same
    /// one escaped spelling, so a stop sequence holding a newline is editable too.
    #[test]
    fn a_route_stop_holding_a_newline_is_written_as_one_escaped_line() {
        let text = "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"main\"\n\n\
                    [[provider.route]]\nname = \"local\"\n\
                    base_url = \"http://127.0.0.1:8081/v1\"\nmodel = \"m\"\n";
        let out = route_update(text, "local", |route| {
            route.config.stop = Some(vec!["\n".into()]);
        })
        .expect("a stop sequence holding a newline is editable");
        assert!(
            !out.contains("\"\"\""),
            "no block string is written:\n{out}"
        );
        assert!(out.contains("stop = [\"\\n\"]\n"), "{out}");
        let cfg = parse_text(&out).expect("the result loads");
        assert_eq!(
            cfg.provider.route[0].config.stop.as_deref(),
            Some(&["\n".to_string()][..])
        );
    }

    /// `#1931`: `render_route_entry` never wrote `tool_images`, so `route_add` and `route_update`
    /// rejected their own output whenever the route asked for `native` — the read-back parsed the
    /// default back and refused the save.
    #[test]
    fn a_route_that_asks_for_native_tool_images_is_written_and_reads_back() {
        let mut route = RouteConfig {
            name: "local".into(),
            max_parallel: None,
            group: None,
            config: ProviderConfig {
                base_url: "http://127.0.0.1:8081/v1".into(),
                model: "m".into(),
                tool_images: ToolImages::Native,
                ..Default::default()
            },
        };
        let text = "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"main\"\n";
        let out = route_add(text, &route).expect("a route with native tool images is added");
        assert!(
            out.contains("tool_images = \"native\""),
            "the key is written, not assumed: {out}"
        );
        let cfg = parse_text(&out).expect("the result loads");
        assert_eq!(cfg.provider.route[0], route);

        // An edit to it is written the same way, and the route still reads back.
        route.config.model = "other".into();
        let edited = route_update(&out, "local", |r| r.config.model = "other".into())
            .expect("the edit is written");
        assert_eq!(
            parse_text(&edited)
                .expect("the result loads")
                .provider
                .route[0],
            route
        );
    }

    #[test]
    fn a_cleared_route_key_leaves_the_block_and_a_new_one_is_appended() {
        let before = "[provider]\n\
base_url = \"http://127.0.0.1:8080/v1\"\n\
model = \"main\"\n\
\n\
[[provider.route]]\n\
name = \"fast\"\n\
base_url = \"http://127.0.0.1:8081/v1\"\n\
model = \"qwen3\"\n\
max_tokens = 2048\n";

        let out = route_update(before, "fast", |r| {
            r.config.max_tokens = None;
            r.config.vision = Some(true);
        })
        .expect("clearing one key and adding another succeeds");

        assert!(!out.contains("max_tokens"), "cleared key removed:\n{out}");
        assert!(
            out.contains("model = \"qwen3\"\nvision = true\n"),
            "new key appended at end of block:\n{out}"
        );
        let cfg = parse_text(&out).expect("edited text parses");
        assert_eq!(cfg.provider.route[0].config.max_tokens, None);
        assert_eq!(cfg.provider.route[0].config.vision, Some(true));
    }

    #[test]
    fn a_route_removal_takes_its_comments_and_leaves_no_double_blank_line() {
        let before = "[provider]\n\
base_url = \"http://127.0.0.1:8080/v1\"\n\
model = \"main\"\n\
\n\
# first route note\n\
# second line of note\n\
[[provider.route]]\n\
name = \"one\"\n\
base_url = \"http://127.0.0.1:8081/v1\"\n\
model = \"m1\"\n\
\n\
# keep this note\n\
[[provider.route]]\n\
name = \"two\"\n\
base_url = \"http://127.0.0.1:8082/v1\"\n\
model = \"m2\"\n";

        let after_first = route_remove(before, "one").expect("removing first route");
        assert!(!after_first.contains("# first route note"), "{after_first}");
        assert!(
            !after_first.contains("# second line of note"),
            "{after_first}"
        );
        assert!(after_first.contains("# keep this note"), "{after_first}");
        assert!(!after_first.contains("\n\n\n"), "{after_first}");
        let cfg = parse_text(&after_first).expect("parses after first removal");
        assert_eq!(cfg.provider.route.len(), 1);
        assert_eq!(cfg.provider.route[0].name, "two");

        // Removing the last remaining route still leaves a valid file.
        let after_last = route_remove(&after_first, "two").expect("removing last route");
        assert!(!after_last.contains("[[provider.route]]"), "{after_last}");
        assert!(!after_last.contains("# keep this note"), "{after_last}");
        assert!(!after_last.contains("\n\n\n"), "{after_last}");
        let cfg = parse_text(&after_last).expect("parses after last removal");
        assert!(cfg.provider.route.is_empty());
    }

    #[test]
    fn every_key_that_names_a_route_is_reported() {
        let text = "[provider]\n\
base_url = \"http://127.0.0.1:8080/v1\"\n\
model = \"main\"\n\
fallback = [\"default\", \"cheap\"]\n\
aux = \"cheap\"\n\
judge = \"other\"\n\
\n\
[vision]\n\
route = \"cheap\"\n\
\n\
[audio]\n\
speak = \"other\"\n\
\n\
[flares]\n\
routes = [\"default\", \"cheap\"]\n\
\n\
[[provider.route]]\n\
name = \"cheap\"\n\
base_url = \"http://127.0.0.1:8081/v1\"\n\
model = \"small\"\n\
\n\
[[provider.route]]\n\
name = \"other\"\n\
base_url = \"http://127.0.0.1:8082/v1\"\n\
model = \"alt\"\n";

        assert_eq!(
            route_names_in_text(text).unwrap(),
            vec!["default", "cheap", "other"]
        );
        assert_eq!(
            route_references_in_text(text, "cheap").unwrap(),
            vec![
                "provider.fallback",
                "provider.aux",
                "vision.route",
                "flares.routes",
            ]
        );
        assert_eq!(
            route_references_in_text(text, "other").unwrap(),
            vec!["provider.judge", "audio.speak"]
        );
    }

    #[test]
    fn detaching_a_route_comments_out_a_list_it_would_empty() {
        // Two routes in `fallback`: removing one leaves a valid single-element list, while
        // `flares.routes` (which only named the removed route) and `aux` are commented out.
        let two = "[provider]\n\
base_url = \"http://127.0.0.1:8080/v1\"\n\
model = \"main\"\n\
fallback = [\"default\", \"cloud\"]\n\
aux = \"cloud\"\n\
\n\
[flares]\n\
routes = [\"cloud\"]\n\
\n\
[[provider.route]]\n\
name = \"cloud\"\n\
base_url = \"https://api.example.com/v1\"\n\
model = \"big\"\n";

        let (out, detached) = route_detach_and_remove(two, "cloud").expect("detach succeeds");
        assert_eq!(
            detached,
            vec!["provider.fallback", "provider.aux", "flares.routes"]
        );
        assert!(out.contains("fallback = [\"default\"]"), "{out}");
        assert!(out.contains("# aux = \"cloud\""), "{out}");
        assert!(out.contains("# routes = [\"cloud\"]"), "{out}");
        assert!(!out.contains("[[provider.route]]"), "{out}");
        let cfg = parse_text(&out).expect("parses after detach");
        cfg.validate_routes().expect("passes validate_routes");

        // `fallback` naming only the removed route is commented out rather than left empty.
        let solo = "[provider]\n\
fallback = [\"only\"]\n\
\n\
[[provider.route]]\n\
name = \"only\"\n\
base_url = \"http://127.0.0.1:8081/v1\"\n\
model = \"m\"\n";

        let (out, detached) = route_detach_and_remove(solo, "only").expect("solo detach succeeds");
        assert_eq!(detached, vec!["provider.fallback"]);
        assert!(out.contains("# fallback = [\"only\"]"), "{out}");
        assert!(!out.contains("fallback = []"), "{out}");
        let cfg = parse_text(&out).expect("parses after solo detach");
        assert_eq!(cfg.provider.fallback, None);
        cfg.validate_routes().expect("passes validate_routes");
    }

    #[test]
    fn a_route_name_is_checked_before_anything_is_written() {
        let base = "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";

        // Empty name, space in name, dot in name.
        for bad_name in ["", "my route", "my.route"] {
            let route = sample_route(bad_name, "http://127.0.0.1:8081/v1", "m");
            let err = validate_route(&route).unwrap_err();
            assert!(err.contains("name"), "{bad_name:?}: {err}");
            assert!(route_add(base, &route).is_err());
        }

        // `base_url` with no scheme or no host.
        for bad_url in ["127.0.0.1:8081/v1", "http://"] {
            let route = sample_route("fast", bad_url, "m");
            let err = validate_route(&route).unwrap_err();
            assert!(
                err.contains("base_url") && err.contains("fast"),
                "{bad_url:?}: {err}"
            );
        }

        // Empty model.
        let no_model = sample_route("fast", "http://127.0.0.1:8081/v1", "");
        let err = validate_route(&no_model).unwrap_err();
        assert!(err.contains("model") && err.contains("fast"), "{err}");

        // Empty profile.
        let mut empty_profile = sample_route("fast", "http://127.0.0.1:8081/v1", "m");
        empty_profile.config.profile = Some(String::new());
        let err = validate_route(&empty_profile).unwrap_err();
        assert!(err.contains("profile") && err.contains("fast"), "{err}");

        // Pasted API key in `api_key_env` is refused without echoing the secret.
        for pasted in ["sk-live-supersecret123", "gsk_supersecret123456"] {
            let mut route = sample_route("cloud", "https://api.example.com/v1", "m");
            route.config.api_key_env = Some(pasted.into());
            let err = validate_route(&route).unwrap_err();
            assert!(
                err.contains("api_key_env") && err.contains("cloud"),
                "{pasted}: {err}"
            );
            assert!(!err.contains(pasted), "must never echo the secret: {err}");
        }

        // A normal entry is accepted.
        let mut good = sample_route("cloud_1", "https://api.example.com/v1", "gpt-4o");
        good.config.api_key_env = Some("OPENAI_API_KEY".into());
        validate_route(&good).expect("normal route is accepted");
        assert!(route_add(base, &good).is_ok());
    }
}

#[cfg(test)]
mod mcp_editor_tests {
    use super::*;
    use crate::mcp::Spec;

    fn spec(text: &str) -> Spec {
        toml::from_str(text).unwrap()
    }

    fn add(spec: &Spec) -> String {
        let out = mcp_add(CONFIG, spec).unwrap();
        // Every writer proves itself the same way: the file it returns loads.
        parse_text(&out).unwrap();
        out
    }

    const CONFIG: &str = r#"# my config
[provider]
base_url = "http://127.0.0.1:8081/v1"
model = "m"

# this comment belongs to the first entry
[[mcp]]
name = "first"
command = "one"

# and this one to the second
[[mcp]]
name = "second"
command = "two"
policy = "allow"
"#;

    #[test]
    fn an_added_entry_reads_back_and_leaves_the_comments_alone() {
        let out = add(&spec(
            "name = \"third\"\ncommand = \"three\"\nargs = [\"--x\"]\nprefix = \"t_\"\n",
        ));
        let cfg = parse_text(&out).unwrap();
        assert_eq!(
            cfg.mcp.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
        let third = cfg.mcp.iter().find(|s| s.name == "third").unwrap();
        assert_eq!(third.args, ["--x"]);
        assert_eq!(third.prefix, "t_");
        // The two hand-written entries and both comments are untouched, byte for byte.
        for line in [
            "# my config",
            "# this comment belongs to the first entry",
            "# and this one to the second",
        ] {
            assert!(out.contains(line), "lost {line:?}:\n{out}");
        }
        assert!(
            out.contains("[[mcp]]\nname = \"first\"\ncommand = \"one\""),
            "{out}"
        );
        assert!(
            !out.contains("args = []"),
            "only what was set is written:\n{out}"
        );
    }

    #[test]
    fn a_duplicate_name_is_refused_and_named_by_line() {
        let err = mcp_add(CONFIG, &spec("name = \"first\"\ncommand = \"again\"")).unwrap_err();
        assert!(err.contains("already declared at line 7"), "{err}");
    }

    #[test]
    fn an_unusable_entry_is_refused_before_anything_is_written() {
        // http with a command: `Spec::validate`'s own refusal, wrapped in the writer's voice.
        let err = mcp_add(
            CONFIG,
            &spec("name = \"bad\"\ntransport = \"http\"\ncommand = \"x\"\nurl = \"http://h/mcp\""),
        )
        .unwrap_err();
        assert!(err.starts_with("that entry is not usable"), "{err}");
        assert!(err.contains("belong to the stdio transport"), "{err}");
    }

    #[test]
    fn remove_takes_the_named_block_and_the_blank_line_after_it() {
        let out = mcp_remove(CONFIG, "first").unwrap();
        let cfg = parse_text(&out).unwrap();
        assert_eq!(
            cfg.mcp.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["second"]
        );
        // The second entry's comment stays with the second entry.
        assert!(out.contains("# and this one to the second"), "{out}");
        assert!(!out.contains("name = \"first\""), "{out}");
        assert!(!out.contains("\n\n\n"), "no hole left behind:\n{out}");
    }

    #[test]
    fn remove_says_what_the_file_does_declare() {
        let err = mcp_remove(CONFIG, "nope").unwrap_err();
        assert!(err.contains("declares first, second"), "{err}");
        let bare = "[provider]\nbase_url = \"http://d/v1\"\nmodel = \"m\"\n";
        let err = mcp_remove(bare, "nope").unwrap_err();
        assert!(err.contains("no `[[mcp]]` entry for `nope`"), "{err}");
    }

    #[test]
    fn disable_flips_the_line_inside_its_own_block() {
        let off = mcp_set_disabled(CONFIG, "second", true).unwrap();
        let cfg = parse_text(&off).unwrap();
        assert!(
            cfg.mcp
                .iter()
                .find(|s| s.name == "second")
                .unwrap()
                .disabled
        );
        assert!(!cfg.mcp.iter().find(|s| s.name == "first").unwrap().disabled);
        // Written into the block that already exists, not appended to the file.
        let second_at = off.find("name = \"second\"").unwrap();
        let tail = &off[second_at..];
        assert!(tail.contains("disabled = true"), "{off}");
        assert!(tail.find("disabled").unwrap() < tail.find("\n[[").unwrap_or(tail.len()));

        let on = mcp_set_disabled(&off, "second", false).unwrap();
        let cfg = parse_text(&on).unwrap();
        assert!(
            !cfg.mcp
                .iter()
                .find(|s| s.name == "second")
                .unwrap()
                .disabled
        );
        assert!(
            on.contains("disabled = false"),
            "said out loud, not deleted:\n{on}"
        );
    }

    #[test]
    fn disable_on_an_entry_without_the_key_inserts_one() {
        let off = mcp_set_disabled(CONFIG, "first", true).unwrap();
        assert!(off.contains("command = \"one\"\ndisabled = true"), "{off}");
        assert!(parse_text(&off).unwrap().mcp[0].disabled);
    }

    /// `#2179`: `disabled` is a key of the `[[mcp]]` entry, so it is written above a
    /// `[mcp.policies]` sub-table — and read from above it. Appended after that header it was a
    /// policy called `disabled`, and `readback_mcp` refused every toggle on such an entry.
    #[test]
    fn disable_puts_the_key_above_the_blocks_policy_table() {
        let text = "[[mcp]]\nname = \"box\"\ncommand = \"x\"\n\n\
                    [mcp.policies]\n\"read text\" = \"deny\"\n";
        let off = mcp_set_disabled(text, "box", true).expect("the toggle is written");
        let at = |needle: &str| {
            off.find(needle)
                .unwrap_or_else(|| panic!("{needle:?} is missing:\n{off}"))
        };
        assert!(
            at("disabled = true") < at("[mcp.policies]"),
            "the key is written above the sub-table header:\n{off}"
        );
        let cfg = parse_text(&off).expect("the result still loads");
        assert!(cfg.mcp[0].disabled, "the toggle landed on the entry");
        assert_eq!(
            cfg.mcp[0].policies.get("read text"),
            Some(&Policy::Deny),
            "and the sub-table still reads as one policy:\n{off}"
        );

        let on = mcp_set_disabled(&off, "box", false).expect("the toggle back is written");
        let cfg = parse_text(&on).expect("the result still loads");
        assert!(!cfg.mcp[0].disabled);
        assert_eq!(cfg.mcp[0].policies.get("read text"), Some(&Policy::Deny));
    }

    /// `#2260`: a `[Chorus]` line inside a `"""` block is the string's text, not a table header.
    /// Read as one, it cut the entry's own fragment before `name`, so every name-based verb
    /// answered "no `[[mcp]]` entry" for an entry that was right there.
    #[test]
    fn a_bracket_line_inside_a_block_string_does_not_hide_an_entry() {
        let text =
            "[[mcp]]\nname = \"lyrics\"\ncommand = \"run\"\nargs = [\"\"\"\n[Chorus]\n\"\"\"]\n";
        let out = mcp_remove(text, "lyrics").expect("the entry is reachable by its name");
        assert!(!out.contains("lyrics"), "the block went:\n{out}");
        assert!(parse_text(&out).is_ok(), "and the rest still loads:\n{out}");
    }

    /// The other half of `#2260`: a `disabled = false` line inside a `"""` block is the string's
    /// text, not the entry's key. Read as one it was rewritten, and the toggle refused itself.
    #[test]
    fn a_disabled_line_inside_a_block_string_is_not_the_entries_key() {
        let text = "[[mcp]]\nname = \"lyrics\"\ncommand = \"run\"\nenv = [\"\"\"\ndisabled = false\n\"\"\"]\n";
        let off = mcp_set_disabled(text, "lyrics", true).expect("the toggle is written");
        assert!(
            off.contains("disabled = false\n\"\"\"]"),
            "the string keeps its own line:\n{off}"
        );
        let cfg = parse_text(&off).expect("the result still loads");
        assert!(cfg.mcp[0].disabled, "the key was added beside it:\n{off}");
        assert_eq!(cfg.mcp[0].env.len(), 1);
        assert!(cfg.mcp[0].env[0].contains("disabled = false"));
    }

    /// `#517`: an edit is a line-level splice inside one block. The neighbours — and this entry's
    /// own comments and ordering — round trip byte for byte; only the lines whose value changed
    /// move, which is the whole reason this is not a remove followed by an add.
    #[test]
    fn an_edit_changes_the_changed_line_and_leaves_every_other_byte_alone() {
        let out = mcp_update(CONFIG, "second", |entry| entry.prefix = "t_".into()).unwrap();
        parse_text(&out).unwrap();
        assert_eq!(
            out,
            CONFIG.replace(
                "command = \"two\"\npolicy = \"allow\"",
                "command = \"two\"\npolicy = \"allow\"\nprefix = \"t_\""
            ),
            "one added line, and not one other character moved:\n{out}"
        );
    }

    /// A field set back to its default loses its line rather than gaining a default one, and a
    /// new one is appended in the renderer's order — again, nothing else moves.
    #[test]
    fn an_edit_sets_and_clears_token_env_without_touching_the_rest() {
        let on = mcp_update(CONFIG, "second", |entry| {
            entry.token_env = Some("HA_TOKEN".into())
        })
        .unwrap();
        assert_eq!(
            on,
            CONFIG.replace(
                "command = \"two\"\npolicy = \"allow\"",
                "command = \"two\"\npolicy = \"allow\"\ntoken_env = \"HA_TOKEN\""
            ),
            "{on}"
        );
        let off = mcp_update(&on, "second", |entry| entry.token_env = None).unwrap();
        assert_eq!(
            off, CONFIG,
            "clearing a field removes its line and nothing else"
        );
    }

    /// A comment written *inside* a block belongs to that block, so it survives an edit to a
    /// neighbouring line of the same entry.
    #[test]
    fn an_edit_keeps_a_comment_written_inside_the_block() {
        let inner = "[[mcp]]\nname = \"a\"\n# the endpoint is on the box\ncommand = \"x\"\n";
        let out = mcp_update(inner, "a", |entry| {
            entry.args = vec!["--y".into()];
        })
        .unwrap();
        assert_eq!(
            out,
            "[[mcp]]\nname = \"a\"\n# the endpoint is on the box\ncommand = \"x\"\n\
             args = [\"--y\"]\n",
            "{out}"
        );
    }

    /// `#2052`: a key the entry did not have before belongs to the `[[mcp]]` entry, so it goes
    /// above the block's first sub-table header. Appended after `[mcp.policies]`, TOML reads it as
    /// a policy called `disabled`, the readback sees a different entry and the save is refused.
    #[test]
    fn an_edit_puts_a_new_key_above_the_blocks_sub_table() {
        let text = "[[mcp]]\nname = \"box\"\ncommand = \"x\"\n\n\
                    [mcp.policies]\n\"read text\" = \"deny\"\n";
        let out = mcp_update(text, "box", |entry| entry.disabled = true).unwrap();
        let at = |needle: &str| {
            out.find(needle)
                .unwrap_or_else(|| panic!("{needle:?} is missing:\n{out}"))
        };
        assert!(
            at("disabled = true") < at("[mcp.policies]"),
            "the new key is written above the sub-table header:\n{out}"
        );
        assert!(
            out.contains("\"read text\" = \"deny\""),
            "the sub-table itself is untouched:\n{out}"
        );
        assert!(
            parse_text(&out).unwrap().mcp[0].disabled,
            "the key lands on the entry:\n{out}"
        );
    }

    /// `#2053`: TOML lets a header carry a trailing comment, the rule `header_path` already
    /// followed (`#1930`). Read as "not a header", `header_state` never left the section above, so
    /// a key was appended under a duplicate `[tools]` — a file that no longer parses.
    #[test]
    fn a_section_header_with_a_trailing_comment_still_ends_the_section() {
        assert!(matches!(
            classify("[tools] # sandbox"),
            Header::Section("tools")
        ));
        assert!(matches!(classify("[tools]   "), Header::Section("tools")));
        assert!(matches!(classify("[[mcp]] # note"), Header::Array));
        assert!(matches!(classify("[tools] sandbox"), Header::Other));

        let text = "[agent]\nmax_iterations = 3\n\n[tools] # sandbox\nshell = \"allow\"\n";
        assert_eq!(toml_value(text, "tools", "shell").as_deref(), Some("allow"));
        let out = toml_set_value(text, "tools", "read_file", "\"allow\"");
        assert_eq!(
            out.matches("[tools]").count(),
            1,
            "no duplicate header:\n{out}"
        );
        assert!(
            out.contains("[tools] # sandbox\nread_file = \"allow\""),
            "the key goes under the header it names:\n{out}"
        );
        // ...and a key for the section above stays above the commented header.
        let out = toml_set_value(text, "agent", "trace_content", "true");
        let at = |needle: &str| {
            out.find(needle)
                .unwrap_or_else(|| panic!("{needle}:\n{out}"))
        };
        assert!(
            at("trace_content = true") < at("[tools]"),
            "the edit stayed in `[agent]`:\n{out}"
        );
        assert!(parse_text(&out).unwrap().agent.trace_content);
    }

    /// `#2181`: a `"""` block is one value however many lines it spans. Its lines are the string —
    /// a `[Chorus]` there is not a header, a `key = value` there is not a key — and the whole
    /// block is replaced or commented out as a unit instead of its opening line alone.
    #[test]
    fn a_multiline_string_is_one_value_and_its_lines_are_not_headers() {
        let text = "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"\"\"\n\
                    [Chorus]\nmodel = not a key here\n\"\"\"\ntimeout_secs = 120\n";
        // The section still ends where it says and reads only its own keys.
        assert_eq!(
            toml_value(text, "provider", "base_url").as_deref(),
            Some("http://127.0.0.1:8080/v1")
        );
        assert_eq!(
            toml_value(text, "provider", "timeout_secs").as_deref(),
            Some("120")
        );
        assert_eq!(
            toml_value(text, "Chorus", "model"),
            None,
            "a line inside the string opened no section"
        );

        // An edit below the block touches that line and nothing inside the string.
        let edited = place_line(text, "provider", "timeout_secs", "timeout_secs = 240");
        assert_eq!(
            edited,
            text.replace("timeout_secs = 120", "timeout_secs = 240"),
            "only the one line moved:\n{edited}"
        );

        // Unsetting the string's key comments out the whole block, so the file still parses.
        let gone = toml_comment_out(text, "provider", "model");
        assert!(gone.contains("# model = \"\"\""), "{gone}");
        assert!(gone.contains("# [Chorus]"), "{gone}");
        assert!(gone.contains("\ntimeout_secs = 120"), "{gone}");
        gone.parse::<toml::Value>()
            .expect("a commented-out block is still valid TOML");
    }

    /// `#2782`: TOML 1.0 lets a multiline string end with one or two quote characters that are
    /// *content*, so `"""a""""` is `a"` closed by three quotes. Matching the first three quotes of
    /// the run closed the string early, left a stray quote that opened a single-line string, and
    /// swallowed the `]` behind it — `depth` stayed above zero so `value_end` ran to EOF and
    /// `place_line` replaced the rest of the file.
    #[test]
    fn a_closing_run_longer_than_three_closes_the_multiline_string_at_its_end() {
        // A basic string ending in one quote character: five quotes in a row.
        assert_eq!(
            scan_multiline(r#"stop = ["""a""""]"#, None),
            None,
            "the whole run closed the string on one line"
        );
        assert_eq!(
            scan_multiline("stop = [\"\"\"a\"\"\"\"]", None),
            None,
            "and a five-quote run does too"
        );
        // A literal string with the same shape.
        assert_eq!(
            scan_multiline("stop = ['''a'''']", None),
            None,
            "a literal multiline string closes at the end of its run too"
        );
        // The closing run's own tail is what comes after it, not the stray quote.
        assert_eq!(
            block_tail(r#"a""""]"#, "\"\"\""),
            Some("]"),
            "the tail starts past the whole run, so the `]` is value syntax"
        );

        // The consequence the issue names: the value ends on the line that closes the array, not
        // at EOF, so a write below it survives.
        let text = "[provider]\nstop = [\"\"\"a\"\"\"\"]\nmodel = \"main\"\n";
        let edited = place_line(text, "provider", "stop", "stop = []");
        assert_eq!(
            edited, "[provider]\nstop = []\nmodel = \"main\"\n",
            "the rest of the file survived the rewrite:\n{edited}"
        );
        edited
            .parse::<toml::Value>()
            .expect("the replaced file is valid TOML");

        // And the next table is not merged into the array's span: an entry after the block is
        // still its own entry, which `mcp_remove` can only find if the span ended where it should.
        let text = "[[mcp]]\nname = \"first\"\ncommand = \"run\"\nargs = [\"\"\"a\"\"\"\"]\n[[mcp]]\nname = \"second\"\ncommand = \"run\"\n";
        let out = mcp_remove(text, "second").expect("the second entry is a block of its own");
        assert!(out.contains("name = \"first\""), "{out}");
        assert!(!out.contains("second"), "the entry went alone:\n{out}");
        assert!(parse_text(&out).is_ok(), "the rest loads:\n{out}");
    }

    /// `#2331`: in a `"""` basic string a backslash escapes the next character, so `\"""` is one
    /// escaped quote followed by two raw ones — content, not a closing delimiter. Closing there made
    /// the walkers read the rest of the string as keys and table headers.
    #[test]
    fn an_escaped_quote_does_not_close_a_basic_multiline_string() {
        let text = r#"[agent]
system_prompt = """
a \""" b
[tools]
port = 8787
"""
"#;
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        let inside = multiline_lines(&lines);
        assert!(
            inside[2] && inside[3] && inside[4],
            "the escaped quotes closed nothing: {inside:?}"
        );
        assert_eq!(
            toml_value(text, "tools", "port"),
            None,
            "the `[tools]` line is the string's text, not a section"
        );
    }

    /// `#2386`: `value_end` ended a `"""` block at the escaped `\"""` on a content line, so a
    /// write replaced only the lines above the real closer and left it — with the keys after it —
    /// dangling. It asks `scan_multiline` where the block really closes now.
    #[test]
    fn an_escaped_triple_quote_does_not_end_the_value() {
        let text = r#"[agent]
system_prompt = """
a \""" b
"""
model = "main"
"#;
        let edited = place_line(text, "agent", "system_prompt", "system_prompt = \"short\"");
        assert_eq!(
            edited, "[agent]\nsystem_prompt = \"short\"\nmodel = \"main\"\n",
            "the whole block went, its closing quotes included:\n{edited}"
        );
        edited
            .parse::<toml::Value>()
            .expect("the replaced file is valid TOML");

        // Unsetting comments the block out line by line, and the file still loads.
        let gone = toml_comment_out(text, "agent", "system_prompt");
        assert!(gone.contains("# a \\\"\"\" b"), "{gone}");
        assert!(gone.contains("\nmodel = \"main\""), "{gone}");
        gone.parse::<toml::Value>()
            .expect("a commented-out block is still valid TOML");
    }

    /// `#2387`: `array_spans` cleared `block_string` at an escaped `\"""`, so the `]` on the real
    /// closing line was never counted, `depth` stayed above zero and the span ran to EOF — the next
    /// `[[mcp]]` block was read as part of the first one.
    #[test]
    fn an_escaped_triple_quote_does_not_merge_the_next_block_into_the_span() {
        let text = r#"[[mcp]]
name = "first"
command = "run"
args = ["""
a \""" b
"""]
[[mcp]]
name = "second"
command = "run"
"#;
        let out = mcp_remove(text, "second").expect("the second entry is a block of its own");
        assert!(out.contains("name = \"first\""), "{out}");
        assert!(!out.contains("second"), "the entry went alone:\n{out}");
        assert!(parse_text(&out).is_ok(), "the rest loads:\n{out}");
    }

    /// `#2259`: `stop = ["""` opens a list that closes on the block's own last line. Read as
    /// string-only, that `]` was lost, the value ran to EOF, and the edit replaced every line
    /// after the key.
    #[test]
    fn a_bracket_written_after_the_closing_quote_ends_the_value() {
        let text = "[provider]\nstop = [\"\"\"\nhello\n\"\"\"]\nmodel = \"main\"\n";
        let edited = place_line(text, "provider", "stop", "stop = [\"a\"]");
        assert!(
            edited.contains("model = \"main\""),
            "the rest of the file is still there:\n{edited}"
        );
        let cfg = parse_text(&edited).expect("the result loads");
        assert_eq!(cfg.provider.stop.as_deref(), Some(&["a".to_string()][..]));
        assert_eq!(cfg.provider.model, "main");
    }

    /// The sibling of `#2259` in `array_spans`: the `]` after a block's closing delimiter ends the
    /// entry, so the next `[[mcp]]` header starts a block of its own instead of being swallowed.
    #[test]
    fn a_bracket_after_the_closing_quote_ends_the_entry_too() {
        let text =
            "[[mcp]]\nname = \"first\"\ncommand = \"run\"\nargs = [\"\"\"\n[Chorus]\n\"\"\"]\n\n\
                    [[mcp]]\nname = \"second\"\ncommand = \"run\"\n";
        let out = mcp_remove(text, "second").expect("the second entry is a block of its own");
        assert!(out.contains("name = \"first\""), "{out}");
        assert!(!out.contains("second"), "{out}");
        assert!(parse_text(&out).is_ok(), "the rest loads:\n{out}");
    }

    /// `#2182`: a TOML literal string has no escapes, so `['C:\']` closes at its own quote. Read
    /// as an escape, the `]` was swallowed and every line after it was a continuation.
    #[test]
    fn a_literal_string_ending_in_a_backslash_does_not_swallow_the_rest() {
        let line = "shell_allowlist = ['C:\\']";
        assert_eq!(bracket_depth(line), 0, "the list closes on its own line");

        let text = "[tools]\nshell_allowlist = ['C:\\']\nmax_iterations = 5\n";
        assert_eq!(
            toml_value(text, "tools", "max_iterations").as_deref(),
            Some("5")
        );
        let edited = place_line(text, "tools", "max_iterations", "max_iterations = 9");
        assert_eq!(
            edited,
            text.replace("max_iterations = 5", "max_iterations = 9"),
            "the next key was its own line:\n{edited}"
        );
        let commented = toml_comment_out(text, "tools", "shell_allowlist");
        assert!(
            commented.contains("# shell_allowlist = ['C:\\']"),
            "{commented}"
        );
        assert!(
            commented.contains("\nmax_iterations = 5"),
            "and the key after it is not commented out with it:\n{commented}"
        );
    }

    /// A rename is a remove and an add, and the writer says so rather than doing half of one.
    #[test]
    fn an_edit_refuses_a_rename_and_names_what_the_file_declares() {
        let err = mcp_update(CONFIG, "second", |entry| entry.name = "renamed".into()).unwrap_err();
        assert!(err.contains("an edit does not rename"), "{err}");

        let err = mcp_update(CONFIG, "nope", |_| {}).unwrap_err();
        assert!(err.contains("declares first, second"), "{err}");

        // And an unusable result is the validator's sentence, before anything is written.
        let err = mcp_update(CONFIG, "second", |entry| {
            entry.transport = crate::mcp::Transport::Http;
            entry.url = Some("http://h/mcp".into());
        })
        .unwrap_err();
        assert!(err.starts_with("that entry is not usable"), "{err}");
        assert!(err.contains("belong to the stdio transport"), "{err}");
    }

    #[test]
    fn an_empty_file_gets_its_first_entry_cleanly() {
        let out = mcp_add("", &spec("name = \"only\"\ncommand = \"x\"")).unwrap();
        assert!(out.starts_with("[[mcp]]\n"), "{out:?}");
        assert_eq!(parse_text(&out).unwrap().mcp[0].name, "only");
    }

    #[test]
    fn a_second_entry_is_separated_by_exactly_one_blank_line() {
        let out = add(&spec("name = \"third\"\ncommand = \"three\""));
        assert!(!out.contains("\n\n\n"), "{out}");
        assert!(
            out.contains("policy = \"allow\"\n\n[[mcp]]\nname = \"third\""),
            "{out}"
        );
    }

    #[test]
    fn absurd_shell_memory_and_pids_ceilings_are_refused_by_the_loader() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let empty_env = |_: &str| None;

        for bad in [
            "[tools]\nshell_memory_max_mb = 0\n",
            "[tools]\nshell_memory_max_mb = 1\n",
            "[tools]\nshell_memory_max_mb = 15\n",
            "[tools]\nshell_memory_max_mb = 2000000\n",
            "[tools]\nshell_pids_max = 0\n",
            "[tools]\nshell_pids_max = 1\n",
            "[tools]\nshell_pids_max = 3\n",
            "[tools]\nshell_pids_max = 2000000\n",
        ] {
            std::fs::write(&cfg_path, bad).unwrap();
            let err = match Config::load_with(Some(&cfg_path), &empty_env) {
                Ok(cfg) => panic!("must refuse absurd ceiling ({bad}): {cfg:?}"),
                Err(err) => err.to_string(),
            };
            assert!(
                err.contains("tools.shell_memory_max_mb") || err.contains("tools.shell_pids_max"),
                "error should name the offending key: {err}"
            );
        }

        for good in [
            "[tools]\nshell_memory_max_mb = 16\nshell_pids_max = 4\n",
            "[tools]\nshell_memory_max_mb = 4096\nshell_pids_max = 512\n",
            "[tools]\nshell_memory_max_mb = 1048576\nshell_pids_max = 1048576\n",
        ] {
            std::fs::write(&cfg_path, good).unwrap();
            Config::load_with(Some(&cfg_path), &empty_env)
                .unwrap_or_else(|e| panic!("valid ceiling refused ({good}): {e}"));
        }
    }

    /// `#641`: a second endpoint is appended, and every line above it survives byte for byte — the
    /// same rule `toml_set_string` keeps for a single key. It goes at the END of the file, because a
    /// `[[provider.route]]` under the `[provider]` header would make every following key a key of the
    /// route table.
    #[test]
    fn appending_a_route_leaves_every_other_line_untouched() {
        let before = "# a person's note\nconfig_version = 2\n\n[provider]\n\
                  base_url = \"http://a/v1\" # the box\nmodel = \"a\"\nprofile = \"custom\"\n\n\
                  [web]\nport = 8787\n";
        let after = append_route(
            before,
            &NewRoute {
                name: "aux",
                base_url: "http://b/v1",
                model: "b",
                profile: "custom",
                api_key_env: Some("AUX_API_KEY"),
            },
        );
        assert!(
            after.starts_with(before),
            "nothing above the block may change:\n{after}"
        );
        let cfg = Config::from_toml_str(&after).expect("the appended file parses");
        assert_eq!(
            cfg.provider.base_url, "http://a/v1",
            "[provider] is untouched"
        );
        assert_eq!(cfg.web.port, 8787, "[web] still reads");
        let route = cfg.provider.route.first().expect("one route");
        assert_eq!(route.name, "aux");
        assert_eq!(route.config.base_url, "http://b/v1");
        assert_eq!(route.config.model, "b");
        assert_eq!(route.config.profile.as_deref(), Some("custom"));
        assert_eq!(route.config.api_key_env.as_deref(), Some("AUX_API_KEY"));
    }

    /// Two routes appended in one run: the second block is still one entry, not a key of the first.
    #[test]
    fn two_appended_routes_are_two_entries() {
        let base = "[provider]\nmodel = \"a\"\n";
        let one = append_route(
            base,
            &NewRoute {
                name: "aux",
                base_url: "http://b/v1",
                model: "b",
                profile: "custom",
                api_key_env: None,
            },
        );
        let two = append_route(
            &one,
            &NewRoute {
                name: "other",
                base_url: "http://c/v1",
                model: "c",
                profile: "openai",
                api_key_env: None,
            },
        );
        let cfg = Config::from_toml_str(&two).unwrap();
        let names: Vec<&str> = cfg.provider.route.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["aux", "other"]);
        assert!(cfg.provider.route[0].config.api_key_env.is_none());
    }

    /// #749: a set `ECLIPSE_CONFIG` that points at a missing file is a typo, not a config that
    /// falls back to defaults silently — the load must name the file.
    #[test]
    fn a_set_config_env_pointing_at_a_missing_file_fails_naming_the_path() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("does-not-exist.toml");
        let env = |k: &str| (k == "ECLIPSE_CONFIG").then(|| path.display().to_string());
        let err = Config::load_with(None, &env).unwrap_err();
        let rendered = err.to_string();
        assert!(
            rendered.contains("does-not-exist.toml"),
            "the failure names the file: {rendered}"
        );
    }

    /// An unset `ECLIPSE_CONFIG` still falls back to the default location and loads.
    #[test]
    fn an_unset_config_env_still_loads_the_default_location() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env = |k: &str| (k == "HOME").then(|| home.display().to_string());
        let cfg = Config::load_with(None, &env).expect("no config file: defaults");
        assert!(
            cfg.provider.model.is_empty(),
            "a bare load is the shipped defaults: {cfg:?}"
        );
    }

    /// #786: a failed `config set` reports the write, not a read of a file that does not exist.
    #[test]
    fn a_failed_config_set_reports_the_write_and_names_the_path() {
        let temp = tempfile::tempdir().unwrap();
        // A parent that is a *file*, not a directory: the atomic writer cannot create it, so the
        // write fails before a single byte is written.
        let blocker = temp.path().join("blocker");
        std::fs::write(&blocker, "not a directory").unwrap();
        let path = blocker.join("config.toml");
        let err = save_config_text(&path, "[provider]\nmodel = \"x\"\n").unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("failed to write"), "{rendered}");
        assert!(rendered.contains("config.toml"), "{rendered}");
        assert!(!rendered.contains("failed to read"), "{rendered}");
    }
}

/// `#867`: the config layer's own regressions — a named-array overlay, and a variable the shipped
/// `.env` advertises.
#[cfg(test)]
mod audit_867 {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn an_overlay_merges_named_arrays_instead_of_dropping_the_base_entries() {
        let mut base: toml::Value = toml::from_str(
            "[[mcp]]\nname = \"one\"\ncommand = \"a\"\n\n[[mcp]]\nname = \"two\"\ncommand = \"b\"\n",
        )
        .unwrap();
        let over: toml::Value =
            toml::from_str("[[mcp]]\nname = \"two\"\ncommand = \"B\"\n").unwrap();
        merge_toml(&mut base, over);
        let servers = base["mcp"].as_array().unwrap();
        assert_eq!(servers.len(), 2, "the base server survived the overlay");
        assert_eq!(servers[0]["command"].as_str(), Some("a"));
        assert_eq!(
            servers[1]["command"].as_str(),
            Some("B"),
            "and the overlay won on its own"
        );

        // A list of strings has no key to merge on, so it still replaces: the overlay's list is
        // the list.
        let mut base: toml::Value = toml::from_str("enabled = [\"a\", \"b\"]\n").unwrap();
        let over: toml::Value = toml::from_str("enabled = [\"c\"]\n").unwrap();
        merge_toml(&mut base, over);
        let listed = base["enabled"].as_array().unwrap();
        assert_eq!(listed.len(), 1, "an unnamed list replaces");
        assert_eq!(listed[0].as_str(), Some("c"));
    }

    #[test]
    fn eclipse_reasoning_effort_reaches_the_request_and_not_just_the_status_line() {
        let mut cfg = Config {
            provider: ProviderConfig {
                reasoning_effort: Some("medium".into()),
                ..Default::default()
            },
            ..Config::default()
        };
        let env = env_of(&[("ECLIPSE_REASONING_EFFORT", "high")]);
        cfg.apply_env(&env);
        assert_eq!(
            cfg.provider.reasoning_effort.as_deref(),
            Some("high"),
            "the variable is applied by the loader, which is what a request reads"
        );
    }

    #[test]
    fn the_directories_follow_the_config_file_the_loader_was_given() {
        let cfg = Config {
            source_path: Some(std::path::PathBuf::from("/etc/e/config.toml")),
            ..Config::default()
        };
        let env = env_of(&[("HOME", "/home/nobody")]);
        assert_eq!(
            cfg.context_dir(&env),
            Some(std::path::PathBuf::from("/etc/e")),
            "`--config /etc/e/config.toml` moves `memory/` and `scripts/` with it"
        );
        assert_eq!(
            cfg.global_context_dir(&env),
            Some(std::path::PathBuf::from("/etc/e"))
        );
    }

    /// `#1705`: `Where::config` is the base file this process *read*. A `--profile` session that
    /// started before `~/.eclipse/config.toml` existed has `None` there — and `/set` still has a
    /// file to write, because the overlay path needs only `home`. The `?` on the base made `/set`
    /// answer "no write target" for a write it could have made.
    #[test]
    fn a_profile_with_no_base_file_still_has_a_write_target() {
        let profiled = Where {
            profile: Some("work".into()),
            config: None,
            overlay: None,
            home: Some(std::path::PathBuf::from("/home/x/.eclipse")),
            sessions: None,
        };
        assert_eq!(
            profiled.write_target(&|_| None),
            Some(std::path::PathBuf::from(
                "/home/x/.eclipse/profiles/work/config.toml"
            )),
            "the overlay is resolved from `home` alone"
        );
        // The default profile has no overlay: with no base file read there is nowhere to write,
        // and that answer has to stay `None` rather than inventing a path.
        let plain = Where {
            profile: None,
            ..profiled
        };
        assert_eq!(plain.write_target(&|_| None), None);
    }

    /// `#2094`: `Where::config` is the base file this process *read* — naming a path nobody has
    /// written yet contradicted the field's own doc and read as "a file was loaded" to `/profile`
    /// and `doctor`. Once the file exists, the default path is what the loader reads, so it is
    /// named again.
    #[test]
    fn where_am_i_names_no_base_file_when_there_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env = env_of(&[("HOME", home.to_str().unwrap())]);
        let cfg = Config::default();
        assert_eq!(
            cfg.where_am_i(&env, None).config,
            None,
            "no config.toml was read, so none is named"
        );

        let path = home.join(".eclipse/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        assert_eq!(cfg.where_am_i(&env, None).config, Some(path));
    }
}
