//! A language server's opinion of an edit (`#1621`).
//!
//! The tree had no LSP client, and the consequence was concrete: after the edit that breaks a
//! signature, the model found out at the run-end gate — or by reading every caller itself — while a
//! server that already had the file open knew within a hundred milliseconds.
//!
//! ## Why off by default
//!
//! The two harnesses this issue was measured against both ship a client and both spend most of
//! their code on *not* paying for it: one keeps it off by default, and the other's documentation
//! says plainly that servers drift out of sync, use significant memory, vary by version and slow
//! the loop — so in many projects a lint or typecheck CLI is the better trade. That trade is
//! `diagnostics` (the sibling issue, `#1620`), which runs a project's own build command and costs
//! nothing when the project has no server to run. So:
//!
//! - `[lsp] enabled = false` is the shipped value, and it is a **complete** no-op: no server is
//!   parsed for use, no child is spawned, no task is started, no config is read beyond the flag.
//!   A server is only ever spawned by a run that asked for one.
//! - `install_strategy = "none"` is the only strategy there is. **Nothing is ever installed** — no
//!   `rustup component add`, no `npm i -g`, no download. A server that is not on `PATH` is absent
//!   and `doctor` says so; the fix is a person's decision about their machine.
//!
//! ## The rules this module exists to enforce
//!
//! **A write never waits on a server.** [`registry::Registry`] is reached from the write path with
//! a hard inline budget (`wait_timeout`, 80 ms by default); a verdict slower than that budget is
//! deferred, not waited for. The write's own latency is the one number this feature may not move.
//!
//! **Only what the edit introduced.** [`baseline`] keeps the pre-write verdict and the post-write one
//! and diffs them: an error already in the file is not this edit's, and one an edit introduced stays
//! reported (once) across a second edit of the same file.
//!
//! **The server's text is untrusted input.** Diagnostic messages are built from user-controlled
//! identifiers and paths, so rendering goes through [`crate::diagnostics::sanitize`] and the fenced
//! block `diagnostics` already owns — one sanitizer, not two doors.
//!
//! **A broken set.** A `(server, root)` that failed to spawn or initialise is not retried for
//! `broken_retry_seconds` (0 = never), so a missing binary costs one timeout per session, not one
//! per edit, and the failure is named once.
//!
//! ## Layout
//!
//! | module | holds |
//! | --- | --- |
//! | [`framing`] | `Content-Length` framing over any byte stream, by hand |
//! | [`client`] | one server process: handshake, document sync, `publishDiagnostics`, shutdown |
//! | [`registry`] | `(server, root)` → client: spawn once, multi-root attach, broken set, idle reap |
//! | [`baseline`] | the pre/post diff, the per-path verdicts, the undelivered notes, the compact block |
//! | [`write`] | the hook the two write tools call after the edit lock is dropped, and its budget |
//!
//! Incremental `didChange` ranges are deliberately **not** implemented in this first cut: the
//! client sends the whole document on every sync. A wrong range corrupts the server's view of the
//! file, and every diagnostic it publishes afterwards is a lie — full text costs one copy of a file
//! the edit already held in memory.

pub mod baseline;
pub mod client;
pub mod framing;
pub mod registry;
pub mod write;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use client::{Client, Diagnostic, Failure, Publish};
pub use registry::{Broken, Registry, Routed};

/// The inline budget a write will spend on a verdict before deferring it.
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 80;

/// How long a client with no traffic is left running before it is shut down.
pub const DEFAULT_IDLE_REAP_SECONDS: u64 = 600;

/// The floor under `idle_reap_seconds`: a per-edit kill would cost the next edit a full `initialize`.
pub const IDLE_REAP_FLOOR_SECONDS: u64 = 30;

/// How many files' baselines may be retained before the oldest is dropped.
pub const DEFAULT_MAX_BASELINES: usize = 32;

/// When a verdict is delivered, relative to the edit that earned it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitMode {
    /// Try for `wait_timeout` inside the edit's own result; defer whatever has not landed.
    #[default]
    Inline,
    /// Never wait at all: every verdict rides on the next tool result, or the turn's closing note.
    Deferred,
    /// No check runs on an edit. Servers are still declared (and `doctor` still reports them).
    Off,
}

impl WaitMode {
    pub fn name(self) -> &'static str {
        match self {
            WaitMode::Inline => "inline",
            WaitMode::Deferred => "deferred",
            WaitMode::Off => "off",
        }
    }
}

/// How a missing server could be obtained. There is exactly one answer today, and it is the point.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallStrategy {
    /// Nothing is ever installed. A server that is not on `PATH` is absent, and that is all.
    #[default]
    None,
}

impl InstallStrategy {
    pub fn name(self) -> &'static str {
        match self {
            InstallStrategy::None => "none",
        }
    }
}

/// `[lsp]`: the language-server client, off by default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LspConfig {
    /// Run a server at all. `false` — the shipped value — spawns no process and starts no task.
    pub enabled: bool,
    /// When a verdict is delivered: inside the edit (`inline`), or with the next tool result
    /// (`deferred`), or not at all (`off`).
    pub wait_mode: WaitMode,
    /// The inline budget, in milliseconds. A server slower than this costs the write nothing.
    pub wait_timeout: u64,
    /// How a missing server could be obtained: `none`, and nothing is ever installed.
    pub install_strategy: InstallStrategy,
    /// How long a `(server, root)` that failed to start is left alone: `0` = for the session.
    pub broken_retry_seconds: u64,
    /// How long a client with no traffic stays up. Floored at [`IDLE_REAP_FLOOR_SECONDS`].
    pub idle_reap_seconds: u64,
    /// How many files' pre-write baselines are retained.
    pub max_baselines: usize,
    /// `[[lsp.server]]`: the servers a run may start. Empty by default — a person declares the
    /// ones their projects need, with the command, the extensions they answer for, and any
    /// initialisation options the server requires.
    pub server: Vec<ServerSpec>,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            wait_mode: WaitMode::Inline,
            wait_timeout: DEFAULT_WAIT_TIMEOUT_MS,
            install_strategy: InstallStrategy::None,
            broken_retry_seconds: 0,
            idle_reap_seconds: DEFAULT_IDLE_REAP_SECONDS,
            max_baselines: DEFAULT_MAX_BASELINES,
            server: Vec::new(),
        }
    }
}

impl LspConfig {
    /// The keys a shipped config writes, in the order the catalogue lists them.
    pub fn keys() -> &'static [&'static str] {
        &[
            "enabled",
            "wait_mode",
            "wait_timeout",
            "install_strategy",
            "broken_retry_seconds",
            "idle_reap_seconds",
            "max_baselines",
            "server",
        ]
    }

    /// The inline budget as a duration.
    pub fn budget(&self) -> Duration {
        Duration::from_millis(self.wait_timeout)
    }

    /// The idle timeout in force: `idle_reap_seconds`, never below the floor.
    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_reap_seconds.max(IDLE_REAP_FLOOR_SECONDS))
    }

    /// The first server that answers for `ext` (`.rs`, `rs`, `RS` are the same extension).
    pub fn server_for(&self, ext: &str) -> Option<&ServerSpec> {
        let wanted = normalise_ext(ext);
        if wanted.is_empty() {
            return None;
        }
        self.server
            .iter()
            .find(|spec| spec.extensions.iter().any(|e| normalise_ext(e) == wanted))
    }

    /// Shape errors, said at load: a server with no name, no command or no extension can never
    /// run, and a duplicate name makes the registry's `(server, root)` key ambiguous.
    pub fn validate(&self) -> crate::Result<()> {
        let mut seen: Vec<&str> = Vec::new();
        for spec in &self.server {
            if spec.name.trim().is_empty() {
                return Err(crate::Error::Config(
                    "lsp.server: a [[lsp.server]] entry needs a `name`".to_string(),
                ));
            }
            if spec.command.is_empty() || spec.command[0].trim().is_empty() {
                return Err(crate::Error::Config(format!(
                    "lsp.server: `{}` has no `command`; it is an argv array, e.g. \
                     command = [\"rust-analyzer\"]",
                    spec.name
                )));
            }
            if spec.extensions.is_empty() {
                return Err(crate::Error::Config(format!(
                    "lsp.server: `{}` names no `extensions`, so no file can ever reach it",
                    spec.name
                )));
            }
            if spec.extensions.iter().any(|e| normalise_ext(e).is_empty()) {
                return Err(crate::Error::Config(format!(
                    "lsp.server: `{}` contains an empty or dot-only entry in `extensions`",
                    spec.name
                )));
            }
            if seen.contains(&spec.name.as_str()) {
                return Err(crate::Error::Config(format!(
                    "lsp.server: two servers are both named `{}`; one name is one lifecycle",
                    spec.name
                )));
            }
            seen.push(&spec.name);
        }
        Ok(())
    }
}

/// `[[lsp.server]]`: one language server, its command, and the files it answers for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerSpec {
    /// The name this server is reported by, and half of the registry key.
    pub name: String,
    /// The program and its arguments. An argv array, never a shell string: no interpolation.
    pub command: Vec<String>,
    /// The extensions this server answers for, with or without the dot (`.rs`, `rs`).
    pub extensions: Vec<String>,
    /// Extra environment for the child process, verbatim — set *on top of*
    /// [`crate::childenv`]'s allowlist (`#2055`), so this names what the server needs and never
    /// restores what Eclipse keeps to itself.
    pub env: BTreeMap<String, String>,
    /// `initializationOptions`, passed through **verbatim**: options are server-specific
    /// (`rust-analyzer` wants `cargo.features`, `clangd` wants `compileFlags`) and the client has
    /// no business knowing which. `null` sends none at all.
    ///
    /// `#1813`: a null is *skipped* when serialising, not written. TOML has no null, so
    /// `toml::Value::try_from(Config)` failed for every config that named a server without an
    /// `initialization` table — and `Config::settings()` answers a failed serialisation with an
    /// empty catalogue, which the dashboard draws as "the config could not be read". The whole
    /// settings page of a working install came back with zero rows for one absent key. `#[serde(default)]`
    /// on the struct restores the null on read, so the file's shape and the wire behaviour are
    /// unchanged.
    #[serde(skip_serializing_if = "serde_json::Value::is_null")]
    pub initialization: serde_json::Value,
}

impl Default for ServerSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            command: Vec::new(),
            extensions: Vec::new(),
            env: BTreeMap::new(),
            initialization: serde_json::Value::Null,
        }
    }
}

impl ServerSpec {
    /// The program `doctor` looks for on `PATH`.
    pub fn program(&self) -> Option<&str> {
        self.command.first().map(String::as_str)
    }
}

/// `.rs` from `foo.rs`; the empty string when the path has no extension.
pub fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| normalise_ext(&e.to_string_lossy()))
        .unwrap_or_default()
}

/// One spelling for an extension: lowercase, with the leading dot, or `""` when empty/dot-only
/// (`#3200`).
pub fn normalise_ext(ext: &str) -> String {
    let trimmed = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    format!(".{trimmed}")
}

/// The protocol's name for a file's language, which several servers key their parser off.
pub fn language_id(path: &Path) -> &'static str {
    match extension(path).as_str() {
        ".rs" => "rust",
        ".py" | ".pyi" => "python",
        ".ts" => "typescript",
        ".tsx" => "typescriptreact",
        ".js" | ".mjs" | ".cjs" => "javascript",
        ".jsx" => "javascriptreact",
        ".go" => "go",
        ".c" | ".h" => "c",
        ".cc" | ".cpp" | ".cxx" | ".hpp" | ".hh" => "cpp",
        ".java" => "java",
        ".rb" => "ruby",
        ".lua" => "lua",
        ".sh" | ".bash" => "shellscript",
        ".toml" => "toml",
        ".json" | ".jsonc" => "json",
        ".yaml" | ".yml" => "yaml",
        ".md" => "markdown",
        ".css" => "css",
        ".scss" => "scss",
        ".html" | ".htm" => "html",
        _ => "plaintext",
    }
}

/// `file:///path`, percent-encoded where the URI grammar demands it.
///
/// Servers key everything — diagnostics, document sync, workspace folders — off this string, so it
/// has to be the same string every time for the same file. Spaces and non-ASCII bytes in a path are
/// the two ways a naive `format!("file://{}")` breaks: the server keys a different URI than the one
/// it publishes under, and the client waits for a diagnostic nobody will send.
pub fn uri_for(path: &Path) -> String {
    let mut out = String::from("file://");
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    for byte in absolute.to_string_lossy().as_bytes() {
        match byte {
            b'/' => out.push('/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            // Everything else, `:` included in a Windows drive letter's tail but not in a path's
            // `%` — the safe set is the unreserved set and the separator, nothing more.
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// `file:///a/b` back to `/a/b`, for matching a publish against a path.
pub fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let mut out = Vec::with_capacity(rest.len());
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}

/// Whether `program` is on `PATH`, and where.
///
/// A read of `PATH` and nothing else: no installation, no version probe, no `which` dependency. A
/// binary that exists but cannot run is a spawn failure, which the broken set reports with the
/// error the spawn actually returned.
pub fn program_on_path(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let path = PathBuf::from(program);
        return path.is_file().then_some(path);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_extension_is_matched_with_or_without_a_dot_and_in_any_case() {
        let cfg = LspConfig {
            enabled: true,
            server: vec![ServerSpec {
                name: "rust-analyzer".into(),
                command: vec!["rust-analyzer".into()],
                extensions: vec!["rs".into()],
                ..ServerSpec::default()
            }],
            ..LspConfig::default()
        };
        assert!(cfg.server_for(".rs").is_some());
        assert!(cfg.server_for(".RS").is_some());
        assert!(cfg.server_for(".py").is_none());
        assert_eq!(extension(Path::new("/w/main.rs")), ".rs");
        assert_eq!(language_id(Path::new("/w/main.rs")), "rust");
    }

    #[test]
    fn a_file_uri_round_trips_and_escapes_what_the_grammar_escapes() {
        let plain = Path::new("/w/src/main.rs");
        assert_eq!(uri_for(plain), "file:///w/src/main.rs");
        assert_eq!(path_from_uri(&uri_for(plain)), Some(plain.to_path_buf()));

        // A space and a non-ASCII byte are the two that break a naive `file://{}`.
        let odd = Path::new("/w/some dir/ředit.rs");
        let uri = uri_for(odd);
        assert!(!uri.contains(' '), "{uri}");
        assert!(uri.contains("%20"), "{uri}");
        assert!(uri.is_ascii(), "{uri}");
        assert_eq!(path_from_uri(&uri), Some(odd.to_path_buf()));
    }

    #[test]
    fn a_server_with_no_command_or_no_extension_is_a_load_error() {
        let no_command = LspConfig {
            server: vec![ServerSpec {
                name: "x".into(),
                extensions: vec![".rs".into()],
                ..ServerSpec::default()
            }],
            ..LspConfig::default()
        };
        let err = no_command.validate().unwrap_err().to_string();
        assert!(err.contains("no `command`"), "{err}");

        let no_ext = LspConfig {
            server: vec![ServerSpec {
                name: "x".into(),
                command: vec!["x".into()],
                ..ServerSpec::default()
            }],
            ..LspConfig::default()
        };
        assert!(no_ext
            .validate()
            .unwrap_err()
            .to_string()
            .contains("extensions"));

        let twice = LspConfig {
            server: vec![
                ServerSpec {
                    name: "x".into(),
                    command: vec!["x".into()],
                    extensions: vec![".rs".into()],
                    ..ServerSpec::default()
                },
                ServerSpec {
                    name: "x".into(),
                    command: vec!["y".into()],
                    extensions: vec![".py".into()],
                    ..ServerSpec::default()
                },
            ],
            ..LspConfig::default()
        };
        assert!(twice
            .validate()
            .unwrap_err()
            .to_string()
            .contains("both named"));
    }

    #[test]
    fn the_idle_timeout_never_falls_below_the_floor() {
        let mut cfg = LspConfig {
            idle_reap_seconds: 5,
            ..LspConfig::default()
        };
        assert_eq!(cfg.idle_timeout(), Duration::from_secs(30));
        cfg.idle_reap_seconds = 900;
        assert_eq!(cfg.idle_timeout(), Duration::from_secs(900));
    }
}
