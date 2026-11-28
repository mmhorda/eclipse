//! TOML configuration with XDG-style paths and environment overrides.
//!
//! Resolution order (later wins): built-in defaults < config file < environment.
//! There are deliberately no built-in endpoints or API keys.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

pub const APP_DIR: &str = "rust-agent";

/// Environment lookup, injectable so tests never touch the process environment.
pub type EnvFn<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn home_dir(env: EnvFn) -> Option<PathBuf> {
    env("HOME").map(PathBuf::from)
}

/// `$XDG_CONFIG_HOME/rust-agent` or `~/.config/rust-agent`.
pub fn config_dir(env: EnvFn) -> Option<PathBuf> {
    if let Some(x) = env("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(x).join(APP_DIR));
    }
    home_dir(env).map(|h| h.join(".config").join(APP_DIR))
}

/// `$XDG_STATE_HOME/rust-agent` or `~/.local/state/rust-agent`.
pub fn state_dir(env: EnvFn) -> Option<PathBuf> {
    if let Some(x) = env("XDG_STATE_HOME") {
        return Some(PathBuf::from(x).join(APP_DIR));
    }
    home_dir(env).map(|h| h.join(".local").join("state").join(APP_DIR))
}

/// Config file location: `$RUST_AGENT_CONFIG` or `<config_dir>/config.toml`.
pub fn config_path(env: EnvFn) -> Option<PathBuf> {
    if let Some(p) = env("RUST_AGENT_CONFIG") {
        return Some(PathBuf::from(p));
    }
    config_dir(env).map(|d| d.join("config.toml"))
}

fn expand_tilde(p: &Path, env: EnvFn) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("~") {
        if let Some(h) = home_dir(env) {
            return h.join(rest);
        }
    }
    p.to_path_buf()
}

/// What happens when the model asks for a tool.
/// How `fetch` returns an HTML response by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FetchHtml {
    /// Convert to approximate plain text (see `agent_core::html`).
    Text,
    /// Return the HTML source unchanged.
    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    /// Never run.
    Deny,
    /// Run only if the front-end approver says yes.
    Ask,
    /// Run without asking.
    Allow,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// Base URL of an OpenAI-compatible API, e.g. a local server. No default.
    pub base_url: String,
    /// Prefer `api_key_env` or `RUST_AGENT_API_KEY` over storing a key here.
    pub api_key: Option<String>,
    /// Name of an environment variable holding the key.
    pub api_key_env: Option<String>,
    pub model: String,
    pub temperature: Option<f64>,
    pub timeout_secs: u64,
    /// Ask the endpoint for a token-by-token (SSE) reply. Endpoints that ignore the
    /// request and answer with plain JSON still work; set `false` to never ask.
    pub stream: bool,
    /// Extra attempts after a request fails with HTTP 429 or 5xx (0 = never retry).
    /// Waits `retry_base_delay_ms`, then double, then double again: 2 s, 4 s, 8 s with
    /// the defaults. Other 4xx statuses and network errors are never retried.
    pub max_retries: u32,
    pub retry_base_delay_ms: u64,
    /// Soft cap on the conversation sent to the model, in estimated tokens (characters
    /// / 4, a rough heuristic). When exceeded, the oldest turns are dropped and replaced
    /// by a marker note. 0 = disabled.
    pub context_budget_tokens: usize,
    /// When the budget forces trimming, spend one extra provider request per run on a
    /// model-written summary of the dropped turns (approximate; falls back to the plain
    /// marker note if the request fails). Has no effect while `context_budget_tokens` is 0.
    pub context_summarize: bool,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            api_key: None,
            api_key_env: None,
            model: String::new(),
            temperature: None,
            timeout_secs: 120,
            stream: true,
            max_retries: 3,
            retry_base_delay_ms: 2000,
            context_budget_tokens: 0,
            context_summarize: true,
        }
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("api_key_env", &self.api_key_env)
            .field("model", &self.model)
            .field("temperature", &self.temperature)
            .field("timeout_secs", &self.timeout_secs)
            .field("stream", &self.stream)
            .field("max_retries", &self.max_retries)
            .field("retry_base_delay_ms", &self.retry_base_delay_ms)
            .field("context_budget_tokens", &self.context_budget_tokens)
            .field("context_summarize", &self.context_summarize)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub system_prompt: String,
    pub max_iterations: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_prompt:
                "You are a helpful personal assistant running locally on the user's machine. \
Use tools only when they are needed, and explain briefly what you did."
                    .into(),
            max_iterations: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    /// File tools are confined to this directory. Defaults to the current directory.
    pub workspace_root: Option<PathBuf>,
    pub read_file: Policy,
    pub write_file: Policy,
    pub shell: Policy,
    pub fetch: Policy,
    pub shell_timeout_secs: u64,
    /// If non-empty, `shell` only runs these program names, without a shell.
    pub shell_allowlist: Vec<String>,
    pub fetch_timeout_secs: u64,
    /// `text` (default) converts HTML responses to plain text; `raw` returns the source.
    /// The model can override per call with `{"raw": true|false}`.
    pub fetch_html: FetchHtml,
    /// Tool output is truncated to this many bytes before reaching the model.
    pub max_output_bytes: usize,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            workspace_root: None,
            read_file: Policy::Allow,
            write_file: Policy::Ask,
            shell: Policy::Ask,
            fetch: Policy::Ask,
            shell_timeout_secs: 30,
            shell_allowlist: Vec::new(),
            fetch_timeout_secs: 20,
            fetch_html: FetchHtml::Text,
            max_output_bytes: 32 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionsConfig {
    /// Defaults to `<state_dir>/sessions`.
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
}

impl Default for SessionsConfig {
    fn default() -> Self {
        Self {
            dir: None,
            retention_keep_days: 0,
            retention_keep_count: 0,
            auto_prune: false,
            lock_wait_secs: 30,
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
    pub auth_token: Option<String>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 8787,
            auth_token: None,
        }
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub provider: ProviderConfig,
    pub agent: AgentConfig,
    pub tools: ToolsConfig,
    pub sessions: SessionsConfig,
    pub web: WebConfig,
}

impl Config {
    /// Load from `explicit` (must exist) or the default path (optional), then apply
    /// environment overrides, using the real process environment.
    pub fn load(explicit: Option<&Path>) -> Result<Config> {
        Self::load_with(explicit, &process_env)
    }

    pub fn load_with(explicit: Option<&Path>, env: EnvFn) -> Result<Config> {
        let mut cfg = match explicit {
            Some(p) => Self::from_file(p)?,
            None => match config_path(env) {
                Some(p) if p.exists() => Self::from_file(&p)?,
                _ => Config::default(),
            },
        };
        cfg.apply_env(env);
        Ok(cfg)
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

    /// `RUST_AGENT_BASE_URL`, `RUST_AGENT_API_KEY`, `RUST_AGENT_MODEL`.
    pub fn apply_env(&mut self, env: EnvFn) {
        if let Some(v) = env("RUST_AGENT_BASE_URL") {
            self.provider.base_url = v;
        }
        if let Some(v) = env("RUST_AGENT_MODEL") {
            self.provider.model = v;
        }
        if let Some(v) = env("RUST_AGENT_API_KEY") {
            self.provider.api_key = Some(v);
        } else if let Some(name) = self.provider.api_key_env.clone() {
            if let Some(v) = env(&name) {
                self.provider.api_key = Some(v);
            }
        }
    }

    /// Serialise to TOML with the API key and dashboard token replaced, safe to print.
    pub fn to_toml_redacted(&self) -> Result<String> {
        let mut c = self.clone();
        if c.provider.api_key.is_some() {
            c.provider.api_key = Some("<redacted>".into());
        }
        if c.web.auth_token.is_some() {
            c.web.auth_token = Some("<redacted>".into());
        }
        toml::to_string_pretty(&c).map_err(|e| Error::Config(e.to_string()))
    }

    /// Fail early, with an actionable message, if the provider is not configured.
    pub fn require_provider(&self) -> Result<()> {
        if self.provider.base_url.trim().is_empty() {
            return Err(Error::Config(
                "provider.base_url is not set (config file or RUST_AGENT_BASE_URL); \
                 run `rust-agent config init`"
                    .into(),
            ));
        }
        if self.provider.model.trim().is_empty() {
            return Err(Error::Config(
                "provider.model is not set (config file or RUST_AGENT_MODEL)".into(),
            ));
        }
        Ok(())
    }

    pub fn sessions_dir(&self, env: EnvFn) -> Result<PathBuf> {
        if let Some(d) = &self.sessions.dir {
            return Ok(expand_tilde(d, env));
        }
        state_dir(env)
            .map(|d| d.join("sessions"))
            .ok_or_else(|| Error::Config("cannot determine state dir: HOME is not set".into()))
    }

    pub fn workspace_root(&self, env: EnvFn) -> PathBuf {
        match &self.tools.workspace_root {
            Some(p) => expand_tilde(p, env),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }
}

/// Starter config written by `rust-agent config init`.
pub const STARTER_CONFIG: &str = r#"# rust-agent configuration
#
# Any OpenAI-compatible chat-completions server works (a local server such as
# Ollama/llama.cpp/vLLM, or a hosted one). Nothing is configured by default.
# Environment overrides: RUST_AGENT_BASE_URL, RUST_AGENT_MODEL, RUST_AGENT_API_KEY.

[provider]
# Base URL up to and including the version prefix, e.g. "http://localhost:11434/v1"
base_url = ""
model = ""
# Prefer an environment variable over putting a key in this file.
# api_key_env = "MY_LLM_API_KEY"
# api_key = "..."
# temperature = 0.7
timeout_secs = 120
# Stream replies token by token (falls back to a normal reply if the server cannot).
# stream = true
# Retry HTTP 429 / 5xx with exponential backoff (2s, 4s, 8s); 0 disables. Other 4xx
# errors and network errors are not retried. Streams are only retried before they start.
# max_retries = 3
# retry_base_delay_ms = 2000
# Approximate cap (chars/4 estimate) on the context sent per request; the oldest turns
# are trimmed past it. 0 = disabled.
# context_budget_tokens = 0
# When trimming happens, make ONE extra provider request per run to summarise the dropped
# turns (approximate, model-written; the first 20000 characters of them). If that fails the
# plain "[trimmed N older turns]" note is used instead. Set false to never make that request.
# context_summarize = true

[agent]
max_iterations = 10
# system_prompt = "You are a helpful personal assistant."

# Tool policies: "deny" (never), "ask" (needs approval), "allow" (no prompt).
# The CLI asks on the terminal; the web dashboard shows Approve/Deny buttons. An
# unanswered request is declined.
[tools]
# File tools are confined to this directory (default: current directory).
# workspace_root = "~/notes"
read_file = "allow"
write_file = "ask"
shell = "ask"
fetch = "ask"
shell_timeout_secs = 30
# When non-empty, `shell` runs only these programs, directly (no shell syntax).
# shell_allowlist = ["ls", "git", "cat"]
fetch_timeout_secs = 20
# HTML responses from `fetch`: "text" (approximate plain text) or "raw" (the source).
# fetch_html = "text"
max_output_bytes = 32768

[sessions]
# dir = "~/.local/state/rust-agent/sessions"
# Defaults for `rust-agent sessions prune` (0 = off).
# retention_keep_days = 0
# retention_keep_count = 0
# Off by default. When true, the CLI (`run` and the REPL, not the dashboard) applies the
# limits above at startup, but only deletes if at most 10 sessions would go; otherwise
# it prints a warning and deletes nothing. Does nothing if both limits are 0.
# auto_prune = false
# How long a run waits for another process (the dashboard, another shell) to release the
# same session before failing. 0 = fail immediately instead of waiting.
# lock_wait_secs = 30

[web]
host = "127.0.0.1"
port = 8787
# Dashboard login token: `config init` generates one below. Keep this file private;
# the dashboard refuses to start without it.
"#;

/// Write the starter config with a freshly generated dashboard token appended to the
/// `[web]` section (the token is never returned or printed). Refuses to overwrite
/// unless `force`; overwriting replaces the token. On Unix the file is created 0600.
pub fn write_starter_config(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        return Err(Error::Config(format!(
            "{} already exists (use --force to overwrite)",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    let text = format!(
        "{STARTER_CONFIG}auth_token = \"{}\"\n",
        crate::token::generate()?
    );
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| Error::io(path, e))?;
    std::io::Write::write_all(&mut file, text.as_bytes()).map_err(|e| Error::io(path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| Error::io(path, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn defaults_have_no_endpoint_or_key() {
        let c = Config::default();
        assert!(c.provider.base_url.is_empty());
        assert!(c.provider.api_key.is_none());
        assert!(c.require_provider().is_err());
        assert_eq!(c.tools.write_file, Policy::Ask);
        assert_eq!(c.tools.shell, Policy::Ask);
    }

    #[test]
    fn starter_config_parses_and_matches_defaults() {
        let c = Config::from_toml_str(STARTER_CONFIG).unwrap();
        let d = Config::default();
        assert_eq!(c.tools.read_file, d.tools.read_file);
        assert_eq!(c.tools.fetch, d.tools.fetch);
        assert_eq!(c.web.port, d.web.port);
        assert!(c.provider.base_url.is_empty());
    }

    #[test]
    fn partial_file_fills_defaults() {
        let c = Config::from_toml_str(
            "[provider]\nbase_url=\"http://x/v1\"\nmodel=\"m\"\n[tools]\nshell=\"deny\"\n",
        )
        .unwrap();
        assert_eq!(c.provider.base_url, "http://x/v1");
        assert_eq!(c.tools.shell, Policy::Deny);
        assert_eq!(c.tools.write_file, Policy::Ask);
        assert_eq!(c.agent.max_iterations, 10);
        assert!(c.require_provider().is_ok());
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
            ("RUST_AGENT_BASE_URL", "http://env/v1"),
            ("RUST_AGENT_API_KEY", "env-key"),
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

    #[test]
    fn redacted_toml_hides_key_and_round_trips() {
        let mut c = Config::default();
        c.provider.api_key = Some("hunter2".into());
        c.provider.model = "m".into();
        let t = c.to_toml_redacted().unwrap();
        assert!(!t.contains("hunter2"));
        assert_eq!(Config::from_toml_str(&t).unwrap().provider.model, "m");
    }

    #[test]
    fn xdg_layout() {
        let env = env_of(&[("HOME", "/home/u")]);
        assert_eq!(
            config_path(&env).unwrap(),
            PathBuf::from("/home/u/.config/rust-agent/config.toml")
        );
        assert_eq!(
            Config::default().sessions_dir(&env).unwrap(),
            PathBuf::from("/home/u/.local/state/rust-agent/sessions")
        );
        let env = env_of(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/x/cfg"),
            ("XDG_STATE_HOME", "/x/state"),
        ]);
        assert_eq!(
            config_path(&env).unwrap(),
            PathBuf::from("/x/cfg/rust-agent/config.toml")
        );
        assert_eq!(
            Config::default().sessions_dir(&env).unwrap(),
            PathBuf::from("/x/state/rust-agent/sessions")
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
    fn write_starter_config_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a/b/config.toml");
        write_starter_config(&p, false).unwrap();
        assert!(write_starter_config(&p, false).is_err());
        let first = Config::from_file(&p).unwrap().web.auth_token.unwrap();
        write_starter_config(&p, true).unwrap();
        let second = Config::from_file(&p).unwrap().web.auth_token.unwrap();
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(first, second, "--force issues a new token");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(p.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
