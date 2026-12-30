//! What formats a project's files, and what the formatter did to them (`#1619`).
//!
//! A run that writes Rust lands the model's own indentation, byte for byte, and the first thing
//! that has an opinion about it is `cargo fmt` inside the gate — one red gate and a whole model
//! round trip spent re-indenting code, with clippy's real findings never printed that round. The
//! formatter is a local binary, ~10 ms, no model, no network, so it belongs to the *edit*: both
//! write tools run it before they answer, and the answer says what it did.
//!
//! ## Three decisions worth stating
//!
//! **A project that never opted into a formatter must not have to opt out.** A built-in entry runs
//! only when its *requirement* is met — a `Cargo.toml` for `rustfmt`, the dependency or a config
//! file for `prettier`, `go.mod` for `gofmt` — never merely because the command exists on PATH. A
//! requirement that is not met is silence, not a failure, and nothing is ever installed to satisfy
//! one.
//!
//! **Resolution is argv, never a shell string.** A candidate is an array of arguments with a
//! literal `$FILE` element, replaced in place. There is no interpolation surface: the file path is
//! one argument, not text spliced into a command line.
//!
//! **A formatter never fails an edit.** Every outcome is a sentence appended to what the tool
//! already returns; a formatter that fails leaves the bytes exactly as the model wrote them. The
//! changed-line count is not decoration — reformatting moves the anchors the model's next `patch`
//! depends on, so the result has to say the bytes on disk are no longer the bytes it wrote.
//!
//! ## The two rules a recipe's `format` command inherits (`#1272`)
//!
//! A project's own `format` command is *project data that runs a program*, so it gets both halves
//! of the rule `verify_gate` earned: a `.eclipse/environment.json` this run wrote is reported and
//! **not executed** (reusing [`crate::verify_gate::written_by_this_run`], not a second copy of the
//! rule), and it needs the consent a typed command needs (`tools.shell`). An edit cannot raise an
//! approval card of its own, so `ask` means the built-in table still runs — the model already asked
//! for the write, and the table is this tool completing it — while a recipe's command does not.
//! `deny` means nothing runs at all, and the sentence says why rather than leaving the edit looking
//! unformatted for no stated reason.

use crate::verify;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

/// How long one formatter may take before it is killed and the file left as written.
///
/// A formatter that hangs must never hold the edit lock open: `write_file` and `patch` hold one
/// guard per path across their whole read-modify-write, so a wedged child would block every later
/// edit of that file for the life of the process.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// How much of a formatter's stderr is held (`#1800`). The note quotes one line; the cap is what
/// keeps a formatter that floods the pipe from growing this process by the megabyte, and the read
/// keeps draining past it so the child never blocks on a full pipe.
const STDERR_CAP: usize = 64 * 1024;

/// `[tools] format`: whether the write tools format what they wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Built-ins by detection, and the project's own `format` command when it declares one.
    #[default]
    Auto,
    /// The blunt switch: nothing formats, in any project, for any reason.
    Off,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Off => "off",
        }
    }
}

/// What a formatter did, in the one shape a tool's sentence can carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// It ran and moved these lines. `lines_changed` is 0 when it rewrote bytes identically.
    Formatted { name: String, lines_changed: usize },
    /// No entry matches this file, or nothing's requirement is met. Silence is *not* the answer:
    /// the model is told there is no formatter, so it stops expecting one to have run.
    Unsupported { ext: String },
    /// It was tried and did not succeed, so the bytes on disk are the model's own.
    ///
    /// `why` is what the program said about it (`#1652`): the first line of its stderr when it
    /// exited non-zero, or the deadline it missed. `None` is "it never started" — the two used to
    /// share `code: None` and both read "could not be run".
    Failed {
        name: String,
        code: Option<i32>,
        why: Option<String>,
    },
    /// Something said not to run it, and the sentence says what — a denied shell, a recipe this
    /// run wrote, a `format` command with no `$FILE`.
    Skipped { why: String },
    /// `[tools] format = "off"`, or the project's recipe says `format: []`. A person's own answer,
    /// said once in the config rather than on every edit.
    Off,
}

impl Outcome {
    /// The parenthesis a write tool appends to its sentence; `None` when there is nothing to say.
    pub fn note(&self) -> Option<String> {
        Some(match self {
            Outcome::Formatted {
                name,
                lines_changed,
            } => format!(
                "({name}: {lines_changed} line{} changed)",
                if *lines_changed == 1 { "" } else { "s" }
            ),
            Outcome::Unsupported { ext } if ext.is_empty() => {
                "(no formatter for this file type)".to_string()
            }
            Outcome::Unsupported { ext } => format!("(no formatter for {ext})"),
            Outcome::Failed {
                name,
                code: Some(code),
                why,
            } => match why {
                Some(why) => format!("({name} exited {code}: {why}; file left as written)"),
                None => format!("({name} exited {code}; file left as written)"),
            },
            Outcome::Failed {
                name,
                code: None,
                why,
            } => match why {
                Some(why) => format!("({name} {why}; file left as written)"),
                None => format!("({name} could not be run; file left as written)"),
            },
            Outcome::Skipped { why } => format!("({why})"),
            Outcome::Off => return None,
        })
    }
}

/// One way of formatting a file: a program name, its argv with `$FILE` already replaced, and
/// whether it came from the project's recipe (project data, so it needs consent) rather than from
/// the built-in table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub name: String,
    pub argv: Vec<String>,
    pub from_recipe: bool,
}

impl Candidate {
    /// The command, with the child's environment scrubbed exactly as a recipe command's is
    /// (`#1378`, `#1515`): a formatter needs `PATH`, and a toolchain in `CARGO_HOME` or
    /// `RUSTUP_HOME` needs the variables the project declared, never this process's keys.
    pub fn command(&self, root: &Path, recipe: &verify::Recipe) -> Command {
        // `argv[0]` is the program — an absolute path when the project named one — and `name` is
        // only what the sentence calls it.
        let mut cmd = Command::new(self.argv.first().map(String::as_str).unwrap_or(&self.name));
        cmd.args(self.argv.iter().skip(1)).current_dir(root);
        crate::childenv::scrub(&mut cmd);
        verify::pass_env(&mut cmd, &recipe.env);
        cmd
    }
}

/// What makes a built-in entry eligible: the project's own evidence that it wants this formatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Needs {
    /// A `Cargo.toml` found walking up from the file.
    CargoToml,
    /// `prettier` in the nearest `package.json`'s dependencies, or a prettier config beside it.
    Prettier,
    /// A `biome.json` or `biome.jsonc` walking up.
    Biome,
    /// A `.clang-format` walking up.
    ClangFormat,
    /// A Ruff config, or `[tool.ruff]` in `pyproject.toml`.
    Ruff,
    /// A `go.mod` walking up.
    GoMod,
    /// A `.rubocop.yml`/`.rubocop_todo.yml`, or a `Gemfile` naming the gem.
    Rubocop,
    /// A `php-cs-fixer` config file, or a `composer.json` naming the package.
    PhpCsFixer,
    /// A `build.gradle`/`build.gradle.kts` naming ktlint — the plugin is the evidence.
    Ktlint,
}

/// The built-in table: the file extensions an entry claims, its argv, and what has to be true
/// before it runs.
///
/// Order is the fallback order. `prettier` before `biome` because a project that has both has a
/// preference and it is the one it configured first; a command that exits non-zero falls through
/// to the next entry, and the sentence names the one that failed.
const BUILTINS: &[(&[&str], &[&str], &str, Needs)] = &[
    (
        &[".rs"],
        &["rustfmt", "--edition", EDITION, FILE],
        "rustfmt",
        Needs::CargoToml,
    ),
    (
        &[
            ".js", ".jsx", ".ts", ".tsx", ".json", ".css", ".scss", ".md", ".yaml", ".yml", ".html",
        ],
        &["prettier", "--write", "$FILE"],
        "prettier",
        Needs::Prettier,
    ),
    (
        &[
            ".js", ".jsx", ".ts", ".tsx", ".json", ".css", ".scss", ".md", ".yaml", ".yml", ".html",
        ],
        &["biome", "format", "--write", "$FILE"],
        "biome",
        Needs::Biome,
    ),
    (
        &[".c", ".h", ".cc", ".cpp", ".hpp"],
        &["clang-format", "-i", "$FILE"],
        "clang-format",
        Needs::ClangFormat,
    ),
    (&[".py"], &["ruff", "format", "$FILE"], "ruff", Needs::Ruff),
    (&[".go"], &["gofmt", "-w", "$FILE"], "gofmt", Needs::GoMod),
    (
        &[".rb", ".rake"],
        &["rubocop", "-a", FILE],
        "rubocop",
        Needs::Rubocop,
    ),
    (
        &[".php"],
        &["php-cs-fixer", "fix", FILE],
        "php-cs-fixer",
        Needs::PhpCsFixer,
    ),
    (
        &[".kt", ".kts"],
        &["ktlint", "-F", FILE],
        "ktlint",
        Needs::Ktlint,
    ),
];

/// The literal argument a file path replaces. An argv without it is a config error, not a command
/// to run with the path appended somewhere the project did not ask for it.
pub const FILE: &str = "$FILE";

/// Resolve what formats `path`, in the project rooted at `root`.
///
/// `None` = nothing to run: no entry claims the extension, no requirement is met, the recipe turned
/// formatting off, or there is no `$FILE` in the recipe's command. The first candidate is what
/// [`run`] would try first; [`candidates`] is the whole fallback chain.
pub fn resolve(root: &Path, recipe: &verify::Recipe, path: &Path) -> Option<Command> {
    let first = candidates(root, recipe, path).into_iter().next()?;
    Some(first.command(root, recipe))
}

/// Every candidate for `path`, in the order they would be tried.
pub fn candidates(root: &Path, recipe: &verify::Recipe, path: &Path) -> Vec<Candidate> {
    let mut out = Vec::new();
    if let Some(argv) = &recipe.format {
        // `format: ["rustfmt", "$FILE"]` is one argv. Present and empty is the project's opt-out,
        // which beats the table below; present without `$FILE` is a config error the caller names.
        if argv.is_empty() {
            return out;
        }
        if let Some(argv) = substitute(argv, path) {
            out.push(Candidate {
                name: program(argv[0].as_str()),
                argv,
                from_recipe: true,
            });
        }
        return out;
    }
    let ext = extension(path);
    for (exts, argv, name, needs) in BUILTINS {
        if !exts.contains(&ext.as_str()) || !met(*needs, root, path) {
            continue;
        }
        if let Some(argv) = substitute(&with_edition(argv, root, path), path) {
            out.push(Candidate {
                name: (*name).to_string(),
                argv,
                from_recipe: false,
            });
        }
    }
    out
}

/// The literal that stands in for the edition the project builds with (`#1651`).
const EDITION: &str = "$EDITION";

/// The argv with `--edition $EDITION` resolved from the nearest `Cargo.toml`.
///
/// `--edition` on the command line is an override, not a default: it beats `rustfmt.toml` and, with
/// `2021` written into the table, rejected every 2024-edition file this build was asked to format.
/// The crate's own `[package] edition` — or the workspace's — is the answer. When a manifest names
/// none, both arguments are dropped and `rustfmt.toml` (which can set one) decides.
fn with_edition(argv: &[&str], root: &Path, path: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(argv.len() + 1);
    let mut resolved = false;
    for arg in argv {
        if *arg != EDITION {
            out.push((*arg).to_string());
            continue;
        }
        if resolved {
            continue;
        }
        resolved = true;
        match edition_of(root, path) {
            Some(edition) => out.push(edition),
            // Nothing to say: drop the `--edition` that precedes the placeholder.
            None => {
                if out.last().map(String::as_str) == Some("--edition") {
                    out.pop();
                }
            }
        }
    }
    out
}

/// The `edition` the nearest manifest declares, as the string `rustfmt` expects.
fn edition_of(root: &Path, path: &Path) -> Option<String> {
    for dir in walk_up(path, root) {
        let Ok(text) = std::fs::read_to_string(dir.join("Cargo.toml")) else {
            continue;
        };
        let Ok(manifest) = text.parse::<toml::Value>() else {
            continue;
        };
        let declared = manifest
            .get("package")
            .and_then(|package| package.get("edition"))
            // `#2843`: `edition.workspace = true` is a *table*, not a string — as_str on the
            // combined result turned it into `None` and skipped the workspace fallback below in
            // the same manifest. The string test belongs on each branch.
            .and_then(toml::Value::as_str)
            // A virtual manifest inherits it: `[workspace.package] edition = "2024"`.
            .or_else(|| {
                manifest
                    .get("workspace")
                    .and_then(|workspace| workspace.get("package"))
                    .and_then(|package| package.get("edition"))
                    .and_then(toml::Value::as_str)
            });
        if let Some(edition) = declared {
            return Some(edition.to_string());
        }
        // A member crate can say `edition.workspace = true` instead of naming one (`#1799`): the
        // answer is in an ancestor's `[workspace.package]`, so the walk goes on. The nearest
        // manifest stays the answer for everything else — a `[package]` with no edition at all
        // means 2015, and that is not the workspace's business.
        let inherits = manifest
            .get("package")
            .and_then(|package| package.get("edition"))
            .and_then(|edition| edition.get("workspace"))
            .and_then(toml::Value::as_bool)
            == Some(true);
        // Otherwise the nearest `[package]` manifest is where the search stops, even when it names
        // no edition: a crate that declares none is 2015, and that is not a manifest above it to
        // answer for.
        if manifest.get("package").is_some() && !inherits {
            break;
        }
    }
    None
}

/// The argv with every `$FILE` replaced by the file's absolute path.
///
/// `None` when the argv is empty or names no `$FILE` at all: running a formatter on the wrong
/// subject is worse than not running one.
fn substitute<S: AsRef<str>>(argv: &[S], path: &Path) -> Option<Vec<String>> {
    if argv.is_empty() || !argv.iter().any(|arg| arg.as_ref().contains(FILE)) {
        return None;
    }
    let file = path.to_string_lossy().into_owned();
    Some(
        argv.iter()
            .map(|arg| arg.as_ref().replace(FILE, &file))
            .collect::<Vec<_>>(),
    )
}

/// The formatter's own name, from argv[0]: `/usr/local/bin/prettier` answers `prettier`.
fn program(argv: &str) -> String {
    Path::new(argv)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| argv.to_string())
}

/// `.rs` from `src/lib.rs`; empty for a file with no extension.
fn extension(path: &Path) -> String {
    path.extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

/// Whether the project shows the evidence this entry needs. Every check walks up from the file, so
/// a project's root is found from any depth.
fn met(needs: Needs, root: &Path, path: &Path) -> bool {
    let dirs = walk_up(path, root);
    match needs {
        Needs::CargoToml => dirs.iter().any(|dir| dir.join("Cargo.toml").is_file()),
        Needs::Biome => dirs
            .iter()
            .any(|dir| dir.join("biome.json").is_file() || dir.join("biome.jsonc").is_file()),
        Needs::ClangFormat => dirs.iter().any(|dir| dir.join(".clang-format").is_file()),
        Needs::GoMod => dirs.iter().any(|dir| dir.join("go.mod").is_file()),
        Needs::Ruff => dirs.iter().any(|dir| {
            dir.join("ruff.toml").is_file()
                || dir.join(".ruff.toml").is_file()
                || std::fs::read_to_string(dir.join("pyproject.toml"))
                    .map(|text| text.contains("[tool.ruff"))
                    .unwrap_or(false)
        }),
        Needs::Prettier => dirs.iter().any(|dir| {
            PRETTIER_CONFIGS.iter().any(|name| dir.join(name).is_file())
                || std::fs::read_to_string(dir.join("package.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .map(|json| {
                        ["dependencies", "devDependencies", "peerDependencies"]
                            .iter()
                            .any(|table| json.get(*table).and_then(|t| t.get("prettier")).is_some())
                    })
                    .unwrap_or(false)
        }),
        // `#1727`: the same standard as `prettier`. A manifest that merely exists is not evidence —
        // most Ruby and PHP projects have a `Gemfile` or a `composer.json` and no opinion about
        // formatting — so the manifest has to *name* the formatter, and a config file the formatter
        // owns is a declaration on its own.
        Needs::Rubocop => dirs.iter().any(|dir| {
            RUBOCOP_CONFIGS.iter().any(|name| dir.join(name).is_file())
                || mentions(dir, "Gemfile", &["rubocop"])
        }),
        Needs::PhpCsFixer => dirs.iter().any(|dir| {
            PHP_CS_FIXER_CONFIGS
                .iter()
                .any(|name| dir.join(name).is_file())
                || mentions(dir, "composer.json", &["friendsofphp/php-cs-fixer"])
        }),
        // ktlint has no config file of its own: it is a Gradle plugin, and the build script that
        // applies it is the only place a Kotlin project says so.
        Needs::Ktlint => dirs.iter().any(|dir| {
            mentions(dir, "build.gradle", &["ktlint"])
                || mentions(dir, "build.gradle.kts", &["ktlint"])
        }),
    }
}

/// Whether `dir/name` is a file that mentions any of `needles`.
///
/// Text, not a parser: two of the three manifests this reads (`composer.json`, `build.gradle.kts`)
/// are not one format, and the question is only "does this project name the formatter". A file that
/// is missing, unreadable or not UTF-8 answers no rather than failing the edit.
fn mentions(dir: &Path, name: &str, needles: &[&str]) -> bool {
    std::fs::read_to_string(dir.join(name))
        .map(|text| needles.iter().any(|needle| text.contains(needle)))
        .unwrap_or(false)
}

/// The files that are themselves a project saying "rubocop formats this tree".
const RUBOCOP_CONFIGS: &[&str] = &[".rubocop.yml", ".rubocop_todo.yml"];

/// The same for `php-cs-fixer`, whose config names itself — its manifest entry is the fallback.
const PHP_CS_FIXER_CONFIGS: &[&str] = &[
    ".php-cs-fixer.php",
    ".php-cs-fixer.dist.php",
    ".php_cs",
    ".php_cs.dist",
];

/// The files that are themselves a project saying "prettier formats this tree".
const PRETTIER_CONFIGS: &[&str] = &[
    ".prettierrc",
    ".prettierrc.json",
    ".prettierrc.json5",
    ".prettierrc.yaml",
    ".prettierrc.yml",
    ".prettierrc.toml",
    ".prettierrc.js",
    ".prettierrc.cjs",
    ".prettierrc.mjs",
    "prettier.config.js",
    "prettier.config.cjs",
    "prettier.config.mjs",
    "prettier.config.ts",
];

/// The directories to look in, from the file's own directory up to the project root.
///
/// Bounded at `root` on purpose: a `Cargo.toml` in `/tmp` when the workspace is a `tempfile::TempDir`
/// is somebody else's project, and a formatter chosen from outside the project the edit belongs to
/// is a surprise, not a detection.
fn walk_up(path: &Path, root: &Path) -> Vec<PathBuf> {
    let Some(start) = path.parent() else {
        return Vec::new();
    };
    // `#1653`: a file outside `root` (a scripts directory is the one way) resolves against its own
    // directory and stops there. Walking up from it never met `root`, so the loop ran to `/` and
    // could pick up a `Cargo.toml` or a `.prettierrc` belonging to an unrelated project above the
    // workspace — the exact surprise this function exists to prevent.
    if !path.starts_with(root) {
        return vec![start.to_path_buf()];
    }
    let mut dirs = Vec::new();
    let mut dir = Some(start);
    while let Some(current) = dir {
        dirs.push(current.to_path_buf());
        if current == root {
            break;
        }
        dir = current.parent();
    }
    dirs
}

/// Run the first candidate that succeeds, bounded by [`TIMEOUT`].
///
/// A non-zero exit falls through to the next candidate and is remembered: when every candidate
/// fails, the sentence names the last one that did. A failed formatter never leaves the file
/// changed — the bytes are read first and written back on failure, because "exits non-zero" and
/// "touched nothing" are not the same claim and only one of them is worth making.
pub async fn run(
    root: &Path,
    recipe: &verify::Recipe,
    path: &Path,
    candidates: &[Candidate],
) -> Outcome {
    let before = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(e) => {
            return Outcome::Skipped {
                why: format!(
                    "{}: could not be read back ({e}), so nothing was formatted",
                    path.display()
                ),
            }
        }
    };
    let mut failed: Option<Outcome> = None;
    for candidate in candidates {
        let mut cmd = tokio::process::Command::from(candidate.command(root, recipe));
        // `#1652`: stderr is captured, not discarded — the reason a formatter refused the file is
        // the one thing that lets a model fix it, and "exited 1" alone sends it guessing.
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // `#1800`: a formatter is often a wrapper — `npm`, a shell script, a gradle task — and
        // `kill_on_drop` signals one pid, not the tree it started. A group of its own makes the
        // whole tree ours to stop.
        #[cfg(unix)]
        cmd.process_group(0);
        // `#2995`'s CI red: `ETXTBSY` on the spawn is not "the formatter is broken" — it means
        // something still holds the file open for writing, and in a program that writes a script
        // and runs it the holder is usually a child forked by another thread a moment ago (the
        // descriptor is inherited until that child execs). The window is microseconds, so a fresh
        // attempt is the right answer here for the same reason `tools::start_retrying` retries it
        // for `shell`. Under a loaded runner the window is wide enough to lose a run: CI failed
        // with `code: None, why: None`, which is this arm and nothing else.
        let mut attempt = 0u32;
        let spawned = loop {
            match cmd.spawn() {
                Ok(child) => break Ok(child),
                Err(e) if attempt < 4 && e.raw_os_error() == Some(libc::ETXTBSY) => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(1 << attempt)).await;
                }
                Err(e) => break Err(e),
            }
        };
        let mut spawned = match spawned {
            Ok(child) => child,
            Err(_) => {
                // Not installed, not executable, not on the scrubbed PATH: this entry did not
                // happen, and the next one might.
                failed = Some(Outcome::Failed {
                    name: candidate.name.clone(),
                    code: None,
                    why: None,
                });
                continue;
            }
        };
        let pid = spawned.id();
        // `#1800`: stderr is drained into a bounded buffer rather than `wait_with_output`'s
        // unbounded one, and it is drained *while* the child runs: a wrapper that prints a
        // megabyte before exiting fills the pipe and then hangs, which is the same defect wearing
        // the other face.
        let stderr = spawned.stderr.take();
        let wait = async move {
            let err = match stderr {
                Some(pipe) => drain_into(pipe, STDERR_CAP).await,
                None => String::new(),
            };
            let mut spawned = spawned;
            (err, spawned.wait().await)
        };
        tokio::pin!(wait);
        match tokio::time::timeout(TIMEOUT, &mut wait).await {
            Ok((_, Ok(status))) if status.success() => {
                // A formatter that exits 0 can still have deleted the file or emptied it, and
                // reading it back is the only evidence either way: `unwrap_or_default()` turned a
                // vanished file into an empty one and then reported the call as `Formatted`,
                // losing the model's work and saying it went well (`#1935`).
                let after = match tokio::fs::read(path).await {
                    Ok(after) => after,
                    Err(e) => {
                        let _ = tokio::fs::write(path, &before).await;
                        return Outcome::Failed {
                            name: candidate.name.clone(),
                            code: status.code(),
                            why: Some(format!("the file was gone after it ran ({e})")),
                        };
                    }
                };
                // An empty result from a file that had content is a formatter that emptied it, not
                // a format that removed everything a person wrote.
                if after.is_empty() && before.iter().any(|byte| !byte.is_ascii_whitespace()) {
                    let _ = tokio::fs::write(path, &before).await;
                    return Outcome::Failed {
                        name: candidate.name.clone(),
                        code: status.code(),
                        why: Some("it emptied the file".to_string()),
                    };
                }
                let lines_changed = lines_changed(
                    &String::from_utf8_lossy(&before),
                    &String::from_utf8_lossy(&after),
                );
                return Outcome::Formatted {
                    name: candidate.name.clone(),
                    lines_changed,
                };
            }
            Ok((err, Ok(status))) => {
                // The bytes it may have half-written are the model's again.
                let _ = tokio::fs::write(path, &before).await;
                failed = Some(Outcome::Failed {
                    name: candidate.name.clone(),
                    code: status.code(),
                    why: stderr_reason(err.as_bytes()),
                });
            }
            Ok((_, Err(e))) => {
                // `#1800`: waiting failed, and the group is still the child's to lead — a wrapper
                // that lost its leader can leave the tree writing to the file this just restored.
                stop_group(pid);
                let _ = tokio::fs::write(path, &before).await;
                failed = Some(Outcome::Failed {
                    name: candidate.name.clone(),
                    code: None,
                    why: Some(format!("could not be waited on ({e})")),
                });
            }
            // The timeout leaves `wait` alive, so the child is unreaped and this pid still names its
            // group: killing the group kills what the wrapper started, which `kill_on_drop` alone
            // never did. It ran and ran too long, which is a different sentence from "it never
            // started".
            Err(_) => {
                stop_group(pid);
                let _ = tokio::fs::write(path, &before).await;
                failed = Some(Outcome::Failed {
                    name: candidate.name.clone(),
                    code: None,
                    why: Some(format!("did not finish within {}s", TIMEOUT.as_secs())),
                });
            }
        }
    }
    failed.unwrap_or(Outcome::Unsupported {
        ext: extension(path),
    })
}

/// Read a formatter's stderr to its end, keeping the first `cap` bytes (`#1800`).
///
/// `wait_with_output` held all of it, which is a formatter's whole output in this process's memory
/// for a line the note truncates to 200 characters. The rest is *discarded*, not left in the pipe:
/// a child that floods has to reach its own exit, or the note loses the exit code that says what it
/// thought was wrong.
async fn drain_into(mut pipe: tokio::process::ChildStderr, cap: usize) -> String {
    use tokio::io::AsyncReadExt;
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// Kill a formatter's process group (`#1800`).
///
/// `kill_on_drop` on the `Command` is the direct child only, which is useless for a wrapper's
/// grandchildren: they outlive the timeout and can still write to the file whose bytes were just
/// restored. Called only while the child is unreaped, so the pid still names the group it leads.
fn stop_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // SAFETY: a negative pid names a process *group*, and this is the group the child leads
        // (`process_group(0)` at the spawn). Nothing else of ours is in it.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// The reason a formatter gave, in one bounded line (`#1652`).
///
/// The first non-empty line of its stderr, capped: a type error, a parse error, "unknown option" —
/// the sentence a model can act on. `None` when it said nothing, so the note stays "exited 1"
/// rather than trailing a colon into nothing.
fn stderr_reason(stderr: &[u8]) -> Option<String> {
    const CAP: usize = 200;
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .to_string();
    Some(if line.chars().count() > CAP {
        format!("{}…", line.chars().take(CAP).collect::<String>())
    } else {
        line
    })
}

/// How many lines differ between two versions of a file.
///
/// Line-by-line when the counts match — the case that matters is a formatter that only re-indents,
/// and there the answer is exactly the number of lines it touched. When the counts differ, a
/// common prefix and suffix are trimmed first and the rest is the count. No diff crate: the repo
/// has `regex-automata` and `serde_json`, not a similarity library, and this is not a patch.
pub fn lines_changed(before: &str, after: &str) -> usize {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    if a.len() == b.len() {
        return a
            .iter()
            .zip(&b)
            .filter(|(left, right)| left != right)
            .count();
    }
    let mut head = 0;
    while head < a.len() && head < b.len() && a[head] == b[head] {
        head += 1;
    }
    let mut tail = 0;
    while tail < a.len() - head
        && tail < b.len() - head
        && a[a.len() - 1 - tail] == b[b.len() - 1 - tail]
    {
        tail += 1;
    }
    (a.len() - head - tail).max(b.len() - head - tail)
}

/// Which paths this process's write tools have written, and when it started.
///
/// The rule a recipe's `format` command inherits (`#1272`) needs to know whether *this run* wrote
/// the recipe, and a tool call has no way to ask the runtime that accumulated `wrote`. This is the
/// smallest honest answer: the write tools record what they wrote, and the process's first write is
/// the moment the run began. It is deliberately conservative — a recipe file written by another
/// process since this one started counts as this run's, which can only ever mean "do not run its
/// command".
#[derive(Clone)]
pub struct Ledger(Arc<Inner>);

struct Inner {
    began: SystemTime,
    paths: Mutex<Vec<PathBuf>>,
}

static PROCESS: LazyLock<Arc<Inner>> = LazyLock::new(|| {
    Arc::new(Inner {
        began: SystemTime::now(),
        paths: Mutex::new(Vec::new()),
    })
});

impl Ledger {
    /// A ledger that began at `began`, for a caller that knows better than the process does.
    pub fn new(began: SystemTime) -> Self {
        Ledger(Arc::new(Inner {
            began,
            paths: Mutex::new(Vec::new()),
        }))
    }

    /// The one ledger in this process.
    pub fn process() -> Self {
        Ledger(PROCESS.clone())
    }

    pub fn record(&self, path: &Path) {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut paths = self.0.paths.lock().unwrap_or_else(|e| e.into_inner());
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    pub fn wrote(&self) -> Vec<PathBuf> {
        self.0
            .paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn began(&self) -> SystemTime {
        self.0.began
    }
}

/// The formatter, as a write tool holds it: the mode from `[tools] format`, the consent the run's
/// `shell` policy grants, and the ledger that says what this run wrote.
#[derive(Clone)]
pub struct Step {
    mode: Mode,
    consent: crate::verify_gate::Consent,
    ledger: Ledger,
}

/// What a write tool gets with no configuration at all — a `WriteFile::new` in a test, or a
/// narrowed registry: built-ins by detection, and no shell policy to consult.
impl Default for Step {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            consent: crate::verify_gate::Consent::Granted,
            ledger: Ledger::process(),
        }
    }
}

impl Step {
    pub fn new(mode: Mode, consent: crate::verify_gate::Consent, ledger: Ledger) -> Self {
        Self {
            mode,
            consent,
            ledger,
        }
    }

    /// The step a run's `[tools]` table describes.
    pub fn from_config(cfg: &crate::config::ToolsConfig) -> Self {
        let shell = Some((cfg.shell, cfg.disabled.iter().any(|name| name == "shell")));
        Self::new(
            cfg.format,
            crate::verify_gate::consent(shell),
            Ledger::process(),
        )
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Record that this process wrote `path` — before the format step, so a run that just wrote the
    /// recipe cannot have its `format` command executed this turn.
    pub fn record(&self, path: &Path) {
        self.ledger.record(path);
    }

    /// Format `path` after `written` landed there, inside the caller's edit lock. Never fails: every
    /// answer is an [`Outcome`] and the edit is already on disk either way.
    pub async fn apply(
        &self,
        root: &Path,
        loaded: Option<&verify::Loaded>,
        path: &Path,
    ) -> Outcome {
        if self.mode == Mode::Off {
            return Outcome::Off;
        }
        // `deny` is a person saying no program runs on their behalf; an edit is not the place to
        // argue with it. `ask` is the default, and an edit cannot raise a card — so the built-in
        // table (this tool completing its own write) still runs and a recipe's command does not.
        let can_run_recipe = match self.consent {
            crate::verify_gate::Consent::Granted => true,
            crate::verify_gate::Consent::Ask => false,
            crate::verify_gate::Consent::Refused => {
                return Outcome::Skipped {
                    why: "formatting skipped: `tools.shell` is deny".to_string(),
                }
            }
        };
        let no_recipe = verify::Recipe::default();
        let recipe = loaded.map(|loaded| &loaded.recipe).unwrap_or(&no_recipe);
        if let Some(loaded) = loaded {
            if let Some(argv) = &recipe.format {
                if argv.is_empty() {
                    // The project's own opt-out: `format: []` beats the table.
                    return Outcome::Off;
                }
                // `#1272`, reused rather than restated: the run that wrote the exam does not get
                // to sit it, and a command it just wrote is not a command it may run.
                if crate::verify_gate::written_by_this_run(
                    &loaded.path,
                    &self.ledger.wrote(),
                    self.ledger.began(),
                    None,
                ) {
                    return Outcome::Skipped {
                        why: format!(
                            "formatting skipped: this run wrote {}, so its `format` command was \
                             not run",
                            loaded.path.display()
                        ),
                    };
                }
                if !argv.iter().any(|arg| arg.contains(FILE)) {
                    return Outcome::Skipped {
                        why: format!(
                            "formatting skipped: {} declares a `format` command with no `{FILE}`, \
                             so nothing knew what to format",
                            loaded.path.display()
                        ),
                    };
                }
            }
        }
        let mut found = candidates(root, recipe, path);
        if !can_run_recipe {
            // `#1649`: only a candidate that *came from* the project's `format` command needs the
            // approval — the built-in table does not. Asking first and looking afterwards meant a
            // file with no formatter at all (`.txt`, a `Makefile`, a `.rs` outside a Cargo project)
            // was told "the project's `format` command needs an approval": a command the project
            // may not declare, needing an approval nobody could grant, instead of the one answer
            // the person can act on — there is no formatter for this file.
            let needs_consent = found.iter().any(|candidate| candidate.from_recipe);
            found.retain(|candidate| !candidate.from_recipe);
            if needs_consent && found.is_empty() {
                return Outcome::Skipped {
                    why: "formatting skipped: the project's `format` command needs an approval an \
                          edit cannot ask for (`tools.shell` is ask)"
                        .to_string(),
                };
            }
        }
        if found.is_empty() {
            return Outcome::Unsupported {
                ext: extension(path),
            };
        }
        run(root, recipe, path, &found).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify_gate::Consent;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// A recipe that declares `format` — or one that declares nothing, which is every project
    /// written before `#1619`.
    fn recipe(format: Option<&[&str]>) -> verify::Recipe {
        verify::Recipe {
            format: format.map(|argv| argv.iter().map(|a| (*a).to_string()).collect()),
            ..Default::default()
        }
    }

    fn project(dir: &Path) {
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    }

    /// An executable fake formatter. It is a shell script rather than a stub because the thing
    /// under test is a child process: `$FILE` really has to arrive, and the file really has to be
    /// the one it rewrites.
    fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// A run that began *after* the project's recipe was written, so the recipe on disk is not "a
    /// recipe this run wrote" — the state every real run is in, and the one a `tempfile` cannot
    /// produce with the process-wide ledger.
    fn after_the_recipe() -> Ledger {
        Ledger::new(SystemTime::now() + Duration::from_secs(3600))
    }

    /// `.eclipse/environment.json` for `dir`, loaded the way a write tool loads it.
    fn project_with_recipe(dir: &Path, recipe_json: &str) -> verify::Loaded {
        let eclipse = dir.join(".eclipse");
        fs::create_dir_all(&eclipse).unwrap();
        fs::write(
            eclipse.join("environment.json"),
            format!("{{\"version\": 1, \"recipe\": {recipe_json}}}"),
        )
        .unwrap();
        verify::resolve_in(dir, None)
            .expect("the recipe parses")
            .expect("the project declares one")
    }

    #[test]
    fn rustfmt_needs_a_cargo_toml_found_walking_up_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("app/src");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("lib.rs");
        fs::write(&file, "fn main(){}\n").unwrap();
        let recipe = recipe(None);

        assert!(
            resolve(dir.path(), &recipe, &file).is_none(),
            "a `.rs` file nobody opted into formatting has no formatter"
        );
        project(&dir.path().join("app"));
        let cmd = resolve(dir.path(), &recipe, &file).expect("a Cargo.toml above the file");
        assert_eq!(cmd.get_program(), "rustfmt");
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        // `#1651`: no edition is claimed for a manifest that declares none — `rustfmt.toml` decides.
        assert_eq!(
            args[0],
            file.to_string_lossy(),
            "`$FILE` is replaced in place, as one argument: {args:?}"
        );
    }

    #[test]
    fn prettier_needs_the_dependency_or_its_own_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app/main.ts");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "const x = 1;\n").unwrap();
        let recipe = recipe(None);
        assert!(resolve(dir.path(), &recipe, &file).is_none());

        fs::write(
            dir.path().join("package.json"),
            "{\"devDependencies\": {\"prettier\": \"^3.0.0\"}}",
        )
        .unwrap();
        assert_eq!(
            resolve(dir.path(), &recipe, &file).unwrap().get_program(),
            "prettier",
            "the dependency is the project saying it wants prettier"
        );

        // The other half: a config file, with no dependency entry at all.
        let bare = tempfile::tempdir().unwrap();
        let file = bare.path().join("main.css");
        fs::write(&file, "a{color:red}\n").unwrap();
        assert!(resolve(bare.path(), &recipe, &file).is_none());
        fs::write(bare.path().join(".prettierrc.json"), "{}").unwrap();
        assert_eq!(
            resolve(bare.path(), &recipe, &file).unwrap().get_program(),
            "prettier"
        );
    }

    #[test]
    fn biome_needs_a_biome_json() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/app.tsx");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "export const x = 1\n").unwrap();
        let recipe = recipe(None);
        assert!(resolve(dir.path(), &recipe, &file).is_none());
        fs::write(dir.path().join("biome.jsonc"), "{}").unwrap();
        let found = candidates(dir.path(), &recipe, &file);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "biome");
        assert_eq!(found[0].argv[1..3], ["format", "--write"]);
    }

    #[test]
    fn clang_format_needs_a_clang_format_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/x.cpp");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "int main(){}\n").unwrap();
        let recipe = recipe(None);
        assert!(resolve(dir.path(), &recipe, &file).is_none());
        fs::write(dir.path().join(".clang-format"), "BasedOnStyle: LLVM\n").unwrap();
        assert_eq!(
            resolve(dir.path(), &recipe, &file).unwrap().get_program(),
            "clang-format"
        );
    }

    #[test]
    fn ruff_needs_a_ruff_config_or_a_pyproject_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tool/x.py");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "x=1\n").unwrap();
        let recipe = recipe(None);
        assert!(resolve(dir.path(), &recipe, &file).is_none());

        // A declaration with nothing in the section is still a declaration.
        fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"x\"\n\n[tool.ruff]\nline-length = 88\n",
        )
        .unwrap();
        assert_eq!(
            resolve(dir.path(), &recipe, &file).unwrap().get_program(),
            "ruff",
            "`[tool.ruff]` in pyproject.toml is the project opting in"
        );

        // And a ruff.toml of its own, without a pyproject at all.
        let bare = tempfile::tempdir().unwrap();
        let file = bare.path().join("x.py");
        fs::write(&file, "x=1\n").unwrap();
        assert!(resolve(bare.path(), &recipe, &file).is_none());
        fs::write(bare.path().join("ruff.toml"), "line-length = 88\n").unwrap();
        assert_eq!(
            resolve(bare.path(), &recipe, &file).unwrap().get_program(),
            "ruff"
        );
    }

    #[test]
    fn gofmt_needs_a_go_mod() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cmd/x.go");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "package main\n").unwrap();
        let recipe = recipe(None);
        assert!(resolve(dir.path(), &recipe, &file).is_none());
        fs::write(dir.path().join("go.mod"), "module x\n").unwrap();
        assert_eq!(
            resolve(dir.path(), &recipe, &file).unwrap().get_program(),
            "gofmt"
        );
    }

    /// `#1727`: the same evidence standard as `prettier` — a manifest that merely exists is not a
    /// declaration, so the `Gemfile` has to name the gem.
    #[test]
    fn rubocop_needs_a_rubocop_config_or_a_gemfile_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib/x.rb");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "def x(a)\nend\n").unwrap();
        let recipe = recipe(None);

        // A Gemfile with no opinion about formatting is not evidence.
        fs::write(
            dir.path().join("Gemfile"),
            "source \"https://rubygems.org\"\ngem \"rails\"\n",
        )
        .unwrap();
        assert!(resolve(dir.path(), &recipe, &file).is_none());

        fs::write(
            dir.path().join("Gemfile"),
            "source \"https://rubygems.org\"\ngem \"rubocop\", require: false\n",
        )
        .unwrap();
        let found = candidates(dir.path(), &recipe, &file);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "rubocop");
        assert_eq!(found[0].argv[1], "-a", "safe autocorrect: {found:?}");

        // And a config file of its own, with no Gemfile at all.
        let bare = tempfile::tempdir().unwrap();
        let file = bare.path().join("x.rb");
        fs::write(&file, "def x(a)\nend\n").unwrap();
        assert!(resolve(bare.path(), &recipe, &file).is_none());
        fs::write(bare.path().join(".rubocop.yml"), "AllCops:\n").unwrap();
        assert_eq!(
            resolve(bare.path(), &recipe, &file).unwrap().get_program(),
            "rubocop"
        );
    }

    /// `#1727`: a `composer.json` names the package, or a config file names itself.
    #[test]
    fn php_cs_fixer_needs_its_config_file_or_a_composer_entry() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/x.php");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "<?php\n$x=1;\n").unwrap();
        let recipe = recipe(None);

        fs::write(
            dir.path().join("composer.json"),
            "{\"require\": {\"php\": \">=8.1\"}}\n",
        )
        .unwrap();
        assert!(resolve(dir.path(), &recipe, &file).is_none());

        fs::write(
            dir.path().join("composer.json"),
            "{\"require-dev\": {\"friendsofphp/php-cs-fixer\": \"^3.0\"}}\n",
        )
        .unwrap();
        let found = candidates(dir.path(), &recipe, &file);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "php-cs-fixer");
        assert_eq!(found[0].argv[1], "fix", "{found:?}");

        // A config file alone: it is the tool's own, so nothing else has to say so.
        let bare = tempfile::tempdir().unwrap();
        let file = bare.path().join("x.php");
        fs::write(&file, "<?php\n$x=1;\n").unwrap();
        assert!(resolve(bare.path(), &recipe, &file).is_none());
        fs::write(bare.path().join(".php-cs-fixer.dist.php"), "<?php\n").unwrap();
        assert_eq!(
            resolve(bare.path(), &recipe, &file).unwrap().get_program(),
            "php-cs-fixer"
        );
    }

    /// `#1727`: ktlint is a Gradle plugin with no config file of its own, so the build script is
    /// the only place a Kotlin project can say it wants it — and `.kts` is Kotlin like `.kt`.
    #[test]
    fn ktlint_needs_a_gradle_build_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/main/kotlin/X.kt");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "fun main() {}\n").unwrap();
        let recipe = recipe(None);

        fs::write(
            dir.path().join("build.gradle.kts"),
            "plugins {\n    kotlin(\"jvm\") version \"2.0.0\"\n}\n",
        )
        .unwrap();
        assert!(resolve(dir.path(), &recipe, &file).is_none());

        fs::write(
            dir.path().join("build.gradle.kts"),
            "plugins {\n    id(\"org.jlleitschuh.gradle.ktlint\") version \"12.1.0\"\n}\n",
        )
        .unwrap();
        let found = candidates(dir.path(), &recipe, &file);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "ktlint");
        assert_eq!(found[0].argv[1], "-F", "{found:?}");

        // A `.kts` build script is a Kotlin file the same entry claims.
        let script = dir.path().join("settings.gradle.kts");
        fs::write(&script, "rootProject.name = \"x\"\n").unwrap();
        assert_eq!(
            candidates(dir.path(), &recipe, &script).len(),
            1,
            "`.kts` is Kotlin"
        );
    }

    /// The issue's other half: this is a comfort, never a new failure mode. Evidence present and
    /// the binary absent is the sentence that already exists — `(rubocop could not be run; file left
    /// as written)` — and the file keeps the bytes the model wrote.
    ///
    /// The program is swapped for a path that cannot exist because the test must not depend on
    /// whether the box running it happens to have `rubocop` installed; the *name* is the real one,
    /// so the sentence under test is the one a person would read.
    #[tokio::test]
    async fn a_project_that_opts_in_and_has_no_binary_installed_gets_a_sentence_not_an_error() {
        for (name, evidence, body) in [
            ("rubocop", ".rubocop.yml", "AllCops:\n"),
            ("php-cs-fixer", ".php-cs-fixer.php", "<?php\n"),
            (
                "ktlint",
                "build.gradle.kts",
                "plugins {\n    id(\"ktlint\")\n}\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ext = match name {
                "rubocop" => "rb",
                "php-cs-fixer" => "php",
                _ => "kt",
            };
            let file = dir.path().join(format!("x.{ext}"));
            fs::write(dir.path().join(evidence), body).unwrap();
            fs::write(&file, "the model's bytes\n").unwrap();

            let found = candidates(dir.path(), &recipe(None), &file);
            assert_eq!(found.len(), 1, "{name} opted in: {found:?}");
            assert_eq!(found[0].name, name);

            let mut missing = found[0].clone();
            missing.argv[0] = "/nonexistent/never-installed".to_string();
            let outcome = run(
                dir.path(),
                &recipe(None),
                &file,
                std::slice::from_ref(&missing),
            )
            .await;
            assert!(
                matches!(outcome, Outcome::Failed { code: None, .. }),
                "{name} is not installed, which is not an error: {outcome:?}"
            );
            assert_eq!(
                outcome.note().unwrap(),
                format!("({name} could not be run; file left as written)")
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), "the model's bytes\n");
        }
    }

    /// The rule the issue states as a requirement: a project that never opted into a formatter
    /// must not have to opt out. Silence in resolution, and a sentence that says there is none.
    #[test]
    fn an_unmet_requirement_is_silence_and_the_sentence_says_no_formatter() {
        let dir = tempfile::tempdir().unwrap();
        let rust = dir.path().join("notes/lib.rs");
        fs::create_dir_all(rust.parent().unwrap()).unwrap();
        fs::write(&rust, "fn main(){}\n").unwrap();
        let recipe = recipe(None);
        assert!(candidates(dir.path(), &recipe, &rust).is_empty());
        let note = Outcome::Unsupported {
            ext: extension(&rust),
        }
        .note()
        .unwrap();
        assert_eq!(note, "(no formatter for .rs)");

        let readme = dir.path().join("README.md");
        assert_eq!(extension(&readme), ".md");
        assert_eq!(
            Outcome::Unsupported {
                ext: extension(&readme)
            }
            .note()
            .unwrap(),
            "(no formatter for .md)"
        );
        let bare = dir.path().join("Makefile");
        assert!(extension(&bare).is_empty());
        assert_eq!(
            Outcome::Unsupported {
                ext: extension(&bare)
            }
            .note()
            .unwrap(),
            "(no formatter for this file type)"
        );
    }

    #[test]
    fn a_recipe_format_command_beats_the_built_in_table() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let file = dir.path().join("src/lib.rs");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "fn main(){}\n").unwrap();

        let found = candidates(
            dir.path(),
            &recipe(Some(&["/opt/bin/their-rustfmt", "--quiet", "$FILE"])),
            &file,
        );
        assert_eq!(
            found.len(),
            1,
            "the project's own command, not the table: {found:?}"
        );
        assert!(found[0].from_recipe);
        assert_eq!(found[0].name, "their-rustfmt");
        assert_eq!(
            found[0].argv,
            [
                "/opt/bin/their-rustfmt".to_string(),
                "--quiet".to_string(),
                file.to_string_lossy().into_owned()
            ]
        );
    }

    #[tokio::test]
    async fn an_empty_recipe_format_array_turns_formatting_off_for_that_project() {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let loaded = project_with_recipe(dir.path(), "{\"name\": \"x\", \"format\": []}");
        let file = dir.path().join("src/lib.rs");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "fn main(){}\n").unwrap();

        assert!(
            candidates(dir.path(), &loaded.recipe, &file).is_empty(),
            "`format: []` beats the table"
        );
        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
        assert_eq!(outcome, Outcome::Off);
        assert_eq!(outcome.note(), None, "a project's own opt-out is not news");
        assert_eq!(fs::read_to_string(&file).unwrap(), "fn main(){}\n");
    }

    #[tokio::test]
    async fn a_recipe_format_command_without_the_file_placeholder_is_reported_and_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let formatter = fake(
            dir.path(),
            "fmt.sh",
            &format!("touch {}\n", marker.display()),
        );
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"--write\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.md");
        fs::write(&file, "one\n").unwrap();

        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
        let note = outcome
            .note()
            .expect("a config error is said, not swallowed");
        assert!(note.contains("no `$FILE`"), "{note}");
        assert!(
            !marker.exists(),
            "a command that does not say what to format is not run"
        );
    }

    /// `#1272`'s rule, inherited rather than restated: the run that wrote the recipe does not get
    /// to have it executed.
    #[tokio::test]
    async fn a_recipe_format_command_this_run_wrote_is_reported_and_not_executed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let formatter = fake(
            dir.path(),
            "fmt.sh",
            &format!(
                "touch {}\nprintf 'formatted\\n' > \"$1\"\n",
                marker.display()
            ),
        );
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "the model's bytes\n").unwrap();

        // The process ledger is the one a real tool holds, and it is the one that records what
        // this run wrote.
        let step = Step::new(Mode::Auto, Consent::Granted, Ledger::process());
        step.record(&loaded.path);
        let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
        let note = outcome.note().expect("it is said");
        assert!(note.contains("this run wrote"), "{note}");
        assert!(
            !marker.exists(),
            "a format command this run wrote is never executed"
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "the model's bytes\n",
            "and the bytes stay the model's"
        );
    }

    #[tokio::test]
    async fn formatter_refuses_to_run_when_shell_is_denied_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let formatter = fake(
            dir.path(),
            "fmt.sh",
            &format!("touch {}\n", marker.display()),
        );
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "one\n").unwrap();

        let denied = Step::new(Mode::Auto, Consent::Refused, after_the_recipe());
        let note = denied
            .apply(dir.path(), Some(&loaded), &file)
            .await
            .note()
            .expect("a refusal is said");
        assert!(note.contains("`tools.shell` is deny"), "{note}");
        assert!(!marker.exists(), "a denied shell runs no formatter");

        // The built-in table is refused too: `deny` is a person saying no program runs on their
        // behalf, and an edit is not the place to argue with it.
        project(dir.path());
        let rust = dir.path().join("src/lib.rs");
        fs::create_dir_all(rust.parent().unwrap()).unwrap();
        fs::write(&rust, "fn main(){}\n").unwrap();
        let note = denied
            .apply(dir.path(), None, &rust)
            .await
            .note()
            .expect("said for a built-in too");
        assert!(note.contains("`tools.shell` is deny"), "{note}");
        assert_eq!(fs::read_to_string(&rust).unwrap(), "fn main(){}\n");
    }

    /// An edit cannot raise an approval card, so `ask` — the shipped default — runs the built-in
    /// table (the tool completing its own write) and leaves the project's own command alone.
    #[tokio::test]
    async fn a_recipe_command_waits_for_an_approval_an_edit_cannot_ask_for() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let formatter = fake(
            dir.path(),
            "fmt.sh",
            &format!("touch {}\n", marker.display()),
        );
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "one\n").unwrap();

        let asking = Step::new(Mode::Auto, Consent::Ask, after_the_recipe());
        let note = asking
            .apply(dir.path(), Some(&loaded), &file)
            .await
            .note()
            .expect("said");
        assert!(note.contains("`tools.shell` is ask"), "{note}");
        assert!(!marker.exists(), "project data waits for a real card");
    }

    #[tokio::test]
    async fn a_formatter_that_exits_non_zero_leaves_the_file_as_written_and_is_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        // It writes, then fails: the interesting case is the one where "exits non-zero" and
        // "touched nothing" are different claims, and only one of them is worth making.
        let formatter = fake(dir.path(), "half.sh", "printf 'BROKEN\\n' > \"$1\"\nexit 1");
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "the model's bytes\n").unwrap();

        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
        assert_eq!(
            outcome,
            Outcome::Failed {
                name: "half.sh".to_string(),
                code: Some(1),
                // The script says nothing on stderr, so the note keeps its old shape.
                why: None,
            }
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "the model's bytes\n",
            "the bytes it half-wrote are the model's again"
        );
        assert_eq!(
            outcome.note().unwrap(),
            "(half.sh exited 1; file left as written)"
        );
    }

    /// A formatter whose file is still open for writing elsewhere is not a broken formatter.
    ///
    /// `ETXTBSY` ("Text file busy") means someone holds the file open for writing — in a program
    /// that writes a script and runs it, usually a child forked by another thread a moment ago,
    /// whose descriptor is inherited until it execs. CI lost a run to it: the spawn was refused and
    /// the outcome was `Failed { code: None, why: None }`, which reads as "could not be run" for a
    /// formatter that is perfectly fine. The retry is what makes the two distinguishable, and this
    /// test holds the file open long enough to force it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_formatter_held_open_for_writing_is_retried_rather_than_reported_as_unrunnable() {
        let dir = tempfile::tempdir().unwrap();
        let formatter = fake(dir.path(), "fmt.sh", "printf 'FORMATTED\\n' > \"$1\"");
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "one\n").unwrap();

        // Hold the formatter open for writing the way another thread's just-forked child does.
        // `O_WRONLY` without truncating: the bytes are beside the point, the write handle is not.
        let held = fs::OpenOptions::new()
            .write(true)
            .open(&formatter)
            .expect("hold the formatter open");
        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let running = step.apply(dir.path(), Some(&loaded), &file);
        // Release the handle while the retry loop is still trying — the window the live bug has.
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            drop(held);
        });
        let outcome = running.await;
        release.await.unwrap();

        assert_eq!(
            outcome,
            Outcome::Formatted {
                name: "fmt.sh".to_string(),
                lines_changed: 1
            },
            "a formatter another thread was still writing is retried, not called unrunnable"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "FORMATTED\n");
    }

    #[tokio::test]
    async fn a_formatter_that_moves_lines_reports_how_many() {
        let dir = tempfile::tempdir().unwrap();
        let formatter = fake(
            dir.path(),
            "fmt.sh",
            "printf 'one\\nINDENTED two\\nthree\\n' > \"$1\"",
        );
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "one\ntwo\nthree\n").unwrap();

        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
        assert_eq!(
            outcome,
            Outcome::Formatted {
                name: "fmt.sh".to_string(),
                lines_changed: 1
            }
        );
        assert_eq!(outcome.note().unwrap(), "(fmt.sh: 1 line changed)");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "one\nINDENTED two\nthree\n",
            "the formatter's bytes are the ones on disk"
        );
    }

    /// `#1935`: a formatter that exits 0 can still have destroyed the file. Deleting it or
    /// truncating it to nothing is a failure that restores the bytes and says so — it was read back
    /// with `unwrap_or_default()` and reported as a successful format of an empty document.
    #[tokio::test]
    async fn a_formatter_that_deletes_or_empties_the_file_is_a_failure_and_the_bytes_come_back() {
        for (name, body) in [("deleter.sh", "rm -f \"$1\""), ("emptier.sh", ": > \"$1\"")] {
            let dir = tempfile::tempdir().unwrap();
            let formatter = fake(dir.path(), name, body);
            let loaded = project_with_recipe(
                dir.path(),
                &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
            );
            let file = dir.path().join("x.txt");
            fs::write(&file, "the model's bytes\n").unwrap();

            let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
            let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
            assert!(
                matches!(outcome, Outcome::Failed { .. }),
                "{name} is not a format: {outcome:?}"
            );
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                "the model's bytes\n",
                "{name}: what it destroyed is back on disk"
            );
            assert!(
                outcome.note().unwrap().ends_with("; file left as written)"),
                "{name}: {:?}",
                outcome.note()
            );
        }
    }

    /// A formatter nobody has is not a failure of the edit — and not silence either.
    #[tokio::test]
    async fn a_missing_formatter_binary_is_reported_and_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = project_with_recipe(
            dir.path(),
            "{\"format\": [\"/nonexistent/their-fmt\", \"$FILE\"]}",
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "one\n").unwrap();

        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let note = step
            .apply(dir.path(), Some(&loaded), &file)
            .await
            .note()
            .unwrap();
        assert_eq!(note, "(their-fmt could not be run; file left as written)");
        assert_eq!(fs::read_to_string(&file).unwrap(), "one\n");
    }

    #[test]
    fn lines_changed_counts_a_reindent_line_by_line() {
        // The case that matters: same number of lines, one of them moved.
        assert_eq!(lines_changed("a\n  b\nc\n", "a\nb\nc\n"), 1);
        assert_eq!(lines_changed("", ""), 0);
        assert_eq!(lines_changed("a\n", "a\n"), 0);
        // And a formatter that adds or drops lines is counted from the trimmed middle.
        assert_eq!(lines_changed("a\nb\n", "a\nb\nc\n"), 1);
        assert_eq!(lines_changed("a\nb\nc\n", "a\nc\n"), 1);
        assert_eq!(lines_changed("a\nb\nc\nd\n", "a\nB\nC\nd\n"), 2);
    }

    #[test]
    fn the_mode_reads_as_the_word_it_is_written_as() {
        assert_eq!(Mode::default(), Mode::Auto);
        assert_eq!(Mode::Off.name(), "off");
    }
    /// `#1649`: under the shipped `tools.shell = "ask"` an edit cannot ask for a shell command, so a
    /// candidate that came from the project's `format` command is dropped. Asking that question
    /// *first* and looking at the list afterwards meant a file with no formatter at all was told
    /// "the project's `format` command needs an approval" — a command the project does not declare,
    /// needing an approval nobody could grant, on every `.md` write.
    #[tokio::test]
    async fn a_file_with_no_formatter_at_all_is_unsupported_and_not_an_approval_request() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(&file, "the model's bytes\n").unwrap();

        let asking = Step::new(Mode::Auto, Consent::Ask, after_the_recipe());
        let outcome = asking.apply(dir.path(), None, &file).await;
        assert_eq!(
            outcome,
            Outcome::Unsupported {
                ext: ".txt".to_string()
            },
            "there is no formatter for `.txt`, and no approval can conjure one"
        );
        assert_eq!(
            outcome.note().as_deref(),
            Some("(no formatter for .txt)"),
            "the sentence the model can act on"
        );
    }

    /// `#1651`: `--edition` on the command line is an *override*; `2021` written into the table beat
    /// `rustfmt.toml` and rejected every 2024-edition file. A manifest that declares an edition is
    /// the answer.
    #[test]
    fn rustfmt_is_told_the_edition_the_manifest_declares() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let file = src.join("lib.rs");
        fs::write(&file, "fn main(){}\n").unwrap();

        let candidate = resolve(dir.path(), &recipe(None), &file).expect("a Cargo.toml above it");
        let argv: Vec<String> = candidate
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            [
                "--edition".to_string(),
                "2024".to_string(),
                file.to_string_lossy().into_owned(),
            ],
            "the crate's own edition, not a number baked into this table"
        );
    }

    /// `#1651`, the other half: a manifest that names no edition (the fixture `project()` writes)
    /// leaves the choice to `rustfmt.toml`, which can set one — so the two arguments are dropped
    /// rather than defaulted to a guess.
    #[test]
    fn a_manifest_with_no_edition_leaves_the_choice_to_rustfmt_toml() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        project(dir.path());
        let file = src.join("lib.rs");
        fs::write(&file, "fn main(){}\n").unwrap();

        let candidate = resolve(dir.path(), &recipe(None), &file).expect("a Cargo.toml above it");
        let argv: Vec<String> = candidate
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            !argv.iter().any(|arg| arg == "--edition"),
            "no edition was declared, so none is claimed: {argv:?}"
        );
    }

    /// `#1799`: a workspace member that says `edition.workspace = true` has not answered, so the
    /// walk has to reach the root's `[workspace.package] edition` instead of stopping on the member.
    #[test]
    fn a_member_that_inherits_the_workspace_edition_is_told_the_workspaces_answer() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("member");
        let src = member.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"member\"]\n\n[workspace.package]\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"m\"\nversion = \"0.1.0\"\nedition.workspace = true\n",
        )
        .unwrap();
        let file = src.join("lib.rs");
        fs::write(&file, "fn main(){}\n").unwrap();

        let candidate = resolve(dir.path(), &recipe(None), &file).expect("a Cargo.toml above it");
        let argv: Vec<String> = candidate
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            [
                "--edition".to_string(),
                "2024".to_string(),
                file.to_string_lossy().into_owned(),
            ],
            "the workspace's edition, reached through the member that inherits it"
        );
    }

    /// `#2843`: one manifest that is both a `[package]` with `edition.workspace = true` and the
    /// `[workspace]` that defines the edition. `or_else` fell through to the workspace branch only
    /// after `as_str` had already turned the package's `{ workspace = true }` table into `None`,
    /// and that `None` was the combined answer — so the fallback in the *same file* was skipped.
    #[test]
    fn a_root_crate_with_edition_workspace_is_told_the_editions_answer() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\nedition.workspace = true\n\n\
             [workspace]\nmembers = [\"root\"]\n\n[workspace.package]\nedition = \"2021\"\n",
        )
        .unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("lib.rs");
        fs::write(&file, "fn main(){}\n").unwrap();

        let candidate = resolve(dir.path(), &recipe(None), &file).expect("a Cargo.toml above it");
        let argv: Vec<String> = candidate
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            [
                "--edition".to_string(),
                "2021".to_string(),
                file.to_string_lossy().into_owned(),
            ],
            "the edition in the same manifest, not an omitted flag"
        );
    }

    /// `#1652`: the reason a formatter refused is the one thing that lets a model fix the file.
    /// `stderr` was `/dev/null`, so a syntax error arrived as `(rustfmt exited 1; …)` and nothing
    /// else.
    #[tokio::test]
    async fn a_formatters_own_complaint_reaches_the_note() {
        let dir = tempfile::tempdir().unwrap();
        let formatter = fake(
            dir.path(),
            "angry.sh",
            "echo 'x.rs:1: unexpected token' >&2\nexit 1",
        );
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "the model's bytes\n").unwrap();

        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
        let note = outcome.note().expect("said");
        assert!(
            note.contains("unexpected token"),
            "the formatter's own sentence has to survive: {note}"
        );
        assert!(note.contains("exited 1"), "{note}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "the model's bytes\n",
            "and the bytes are still the model's"
        );
    }

    /// `#1652`, the other half: a timeout is not a spawn failure. Both used to carry `code: None`
    /// and both read "could not be run", though one of them is worth retrying and the other is not.
    #[test]
    fn a_formatter_that_missed_the_deadline_says_so_rather_than_could_not_be_run() {
        let late = Outcome::Failed {
            name: "rustfmt".to_string(),
            code: None,
            why: Some(format!("did not finish within {}s", TIMEOUT.as_secs())),
        };
        assert_eq!(
            late.note().as_deref(),
            Some("(rustfmt did not finish within 10s; file left as written)")
        );
        let absent = Outcome::Failed {
            name: "rustfmt".to_string(),
            code: None,
            why: None,
        };
        assert_eq!(
            absent.note().as_deref(),
            Some("(rustfmt could not be run; file left as written)")
        );
    }

    /// `#1800`: stderr is drained while the child runs and only its first 64 KiB is kept, so a
    /// wrapper that prints a megabyte is read rather than buffered — and the line that explains the
    /// failure is still the one the note carries.
    #[tokio::test]
    async fn a_formatter_that_floods_stderr_is_read_bounded_and_still_explains_itself() {
        let dir = tempfile::tempdir().unwrap();
        let formatter = fake(
            dir.path(),
            "loud.sh",
            "echo 'x.rs:1: unexpected token' >&2\n\
             i=0\n\
             while [ $i -lt 20000 ]; do echo 'noise noise noise noise noise noise' >&2; i=$((i+1)); done\n\
             exit 1",
        );
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "the model's bytes\n").unwrap();

        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
        let note = outcome.note().expect("said");
        assert!(note.contains("unexpected token"), "{note}");
        assert!(note.contains("exited 1"), "{note}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "the model's bytes\n",
            "and the bytes are still the model's"
        );
    }

    /// `#1800`, the other half: `kill_on_drop` signals one pid, so a wrapper's child outlived the
    /// timeout and could still write to the file after `run` had restored it. The group goes with
    /// the deadline now.
    #[tokio::test]
    async fn a_timed_out_formatter_takes_the_children_of_its_wrapper_with_it() {
        let dir = tempfile::tempdir().unwrap();
        // The child writes the file well after the deadline. Before the fix the parent died at
        // 10 s and the child wrote at 12 s, over the bytes `run` had already put back.
        let formatter = fake(
            dir.path(),
            "slow.sh",
            "( sleep 12; echo 'late' > \"$1\" ) &\nsleep 30",
        );
        let loaded = project_with_recipe(
            dir.path(),
            &format!("{{\"format\": [\"{}\", \"$FILE\"]}}", formatter.display()),
        );
        let file = dir.path().join("x.txt");
        fs::write(&file, "the model's bytes\n").unwrap();

        let step = Step::new(Mode::Auto, Consent::Granted, after_the_recipe());
        let outcome = step.apply(dir.path(), Some(&loaded), &file).await;
        let note = outcome.note().expect("said");
        assert!(
            note.contains("did not finish within 10s"),
            "the deadline is what the note says: {note}"
        );
        // Past the moment the child would have written: it was in the group the deadline killed,
        // so the restored bytes are still the bytes on disk.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "the model's bytes\n",
            "a child of the wrapper wrote over the file after the timeout"
        );
    }

    /// `#1653`: a file outside the workspace root resolved against its own neighbourhood, and the
    /// loop then ran to `/` — a `Cargo.toml` or `.prettierrc` belonging to an unrelated project
    /// above the workspace could be picked up, which is the surprise the bound exists to prevent.
    #[test]
    fn a_file_outside_the_root_looks_only_in_its_own_directory() {
        let root = Path::new("/work/project");
        let outside = Path::new("/work/scripts/deploy.sh");
        assert_eq!(
            walk_up(outside, root),
            vec![PathBuf::from("/work/scripts")],
            "one directory, and not `/work` and `/` above it"
        );
        // Inside the root, the walk still stops at the root rather than at `/`.
        assert_eq!(
            walk_up(Path::new("/work/project/src/app.rs"), root),
            vec![
                PathBuf::from("/work/project/src"),
                PathBuf::from("/work/project")
            ]
        );
    }
}
