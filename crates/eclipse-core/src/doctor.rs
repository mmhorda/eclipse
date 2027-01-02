//! `eclipse doctor`: reach for each thing that can be wrong, and say what to do about it.
//!
//! The point is not a health score. It is that every finding carries **the command that fixes
//! it**, and that the repairs which are safe to make unattended are made unattended: create a
//! directory an install is supposed to have, restore a permission, clear a lock whose holder is
//! gone, and drop a plugin that will not load from `[plugins] enabled` — that last one because an
//! operator who has to remove a broken plugin by hand before the agent will start has been given
//! a service that limps.
//!
//! Nothing here is a policy of its own. The probes read the same config, the same store, the same
//! plugin and skill loaders the agent uses; a doctor with a second opinion about what "loads" is a
//! doctor that reports green while the run fails.
//!
//! **What is deliberately not repaired.** A broken *skill* is named and left alone: there is no
//! `[skills] disabled` list, and inventing one here would be a config key with one reader. A
//! config that does not parse is not repaired at all — a guessed fix to somebody's file is worse
//! than a sentence saying which line is wrong.

use crate::config::{Config, EnvFn};
use std::path::{Path, PathBuf};

/// How bad a finding is. `Note` is information worth printing on a healthy install; `Problem` is
/// something that will stop a run working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Note,
    Warn,
    Problem,
}

impl Level {
    pub fn label(&self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Note => "note",
            Level::Warn => "warn",
            Level::Problem => "problem",
        }
    }
}

/// A repair that is safe to apply without asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repair {
    /// `mkdir -p`
    MakeDir(PathBuf),
    /// `chmod <mode>`, for a file that holds something private.
    Chmod(PathBuf, u32),
    /// Remove the session lock files that no process holds a lock on.
    ClearLocks(Vec<PathBuf>),
    /// Take a plugin out of `[plugins] enabled`, which is what makes the next run start clean.
    DisablePlugin(String),
    /// Forget a background task whose process is gone. Its session and its log stay: what is
    /// dropped is the registry entry that claims to be alive.
    ForgetTask(PathBuf),
    /// `#3019`: move a malformed machine-written state file aside to `<name>.bad-<ms>` and write
    /// a fresh one. Never automatic — see [`Repair`]'s own note; this is only ever reached from
    /// `doctor --repair <file>`.
    ResetStateFile {
        /// The file being replaced.
        path: PathBuf,
        /// What the fresh file holds, when a default is enough. Empty means the reader's own
        /// default applies (a JSON object for the records that are objects, `[]` for the ones
        /// that are lists) — written as the empty text so the reader treats it as "never ran".
        fresh: String,
    },
}

impl Repair {
    /// One line saying what was done, for `--fix`'s output.
    pub fn describe(&self) -> String {
        match self {
            Repair::MakeDir(p) => format!("created {}", p.display()),
            Repair::Chmod(p, mode) => format!("set {} to {mode:o}", p.display()),
            Repair::ClearLocks(paths) => match paths.len() {
                1 => format!("removed the stale lock {}", paths[0].display()),
                n => format!("removed {n} stale lock files"),
            },
            Repair::DisablePlugin(name) => {
                format!("removed `{name}` from [plugins] enabled (the directory stays)")
            }
            Repair::ForgetTask(path) => format!("forgot the background task {}", path.display()),
            Repair::ResetStateFile { path, .. } => format!(
                "moved {} aside and wrote a fresh one",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string())
            ),
        }
    }
}

/// One thing the doctor looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    /// The area, printed first: `config`, `provider`, `layout`, `permissions`, `sessions`,
    /// `plugins`, `skills`, `shell`.
    pub area: &'static str,
    pub detail: String,
    /// What a person should run, or change, when this is not `Ok`.
    pub fix: Option<String>,
    /// A repair `--fix` may apply. `None` means a human decision.
    pub repair: Option<Repair>,
}

impl Finding {
    pub fn ok(area: &'static str, detail: impl Into<String>) -> Self {
        Self {
            level: Level::Ok,
            area,
            detail: detail.into(),
            fix: None,
            repair: None,
        }
    }

    pub fn new(level: Level, area: &'static str, detail: impl Into<String>) -> Self {
        Self {
            level,
            area,
            detail: detail.into(),
            fix: None,
            repair: None,
        }
    }

    pub fn fix(mut self, what: impl Into<String>) -> Self {
        self.fix = Some(what.into());
        self
    }

    pub fn repair(mut self, repair: Repair) -> Self {
        self.repair = Some(repair);
        self
    }
}

/// Whether anything is wrong, and how wrong.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub problems: usize,
    pub warnings: usize,
    pub repairable: usize,
}

impl Tally {
    pub fn of(findings: &[Finding]) -> Tally {
        let mut t = Tally::default();
        for f in findings {
            match f.level {
                Level::Problem => t.problems += 1,
                Level::Warn => t.warnings += 1,
                _ => {}
            }
            if f.repair.is_some() {
                t.repairable += 1;
            }
        }
        t
    }

    /// `1 problem, 2 warnings` — or `nothing to fix` when there is nothing to say.
    pub fn summary(&self) -> String {
        if self.problems == 0 && self.warnings == 0 {
            return "nothing to fix".to_string();
        }
        let mut parts = Vec::new();
        if self.problems > 0 {
            parts.push(format!("{} problem(s)", self.problems));
        }
        if self.warnings > 0 {
            parts.push(format!("{} warning(s)", self.warnings));
        }
        parts.join(", ")
    }
}

/// Everything that can be checked without a network.
///
/// `cfg` is the config that actually loaded — if it did not load, the caller says so and stops,
/// because every probe below would then be guessing.
pub fn check(cfg: &Config, env: EnvFn<'_>) -> Vec<Finding> {
    let mut found = Vec::new();
    check_layout(cfg, env, &mut found);
    check_permissions(cfg, env, &mut found);
    check_sessions(cfg, env, &mut found);
    // `#949`: the caller's environment, not this process's — a check run against a fake `HOME`
    // must read that home's credential store, not the live one.
    let loaded = crate::plugins::load(&cfg.plugins_dirs(env), &cfg.plugins.enabled)
        .with_mcp(crate::plugins::McpSettings::from_config(cfg))
        .with_config_mcp_env(cfg, env);
    check_plugins(cfg, env, &loaded, &mut found);
    check_plugin_trust(&loaded, &mut found);
    check_mcp_oauth(cfg, env, &mut found);
    check_skills(cfg, env, &mut found);
    check_tool_schemas(cfg, env, &loaded, &mut found);
    check_vision(cfg, env, &mut found);
    check_memory(cfg, env, &mut found);
    check_provider_keys(cfg, env, &mut found);
    check_profile_drift(cfg, env, &mut found);
    check_route_reach(cfg, &mut found);
    check_superseded_profiles(cfg, env, &mut found);
    check_audio(cfg, &mut found);
    check_generation(cfg, env, &mut found);
    check_shell(cfg, env, &mut found);
    check_tasks(cfg, env, &mut found);
    check_dashboard_auth(cfg, env, &mut found);
    check_config_version(cfg, env, &mut found);
    check_route_health(cfg, env, &mut found);
    check_setup_record(cfg, env, &mut found);
    check_state_files(cfg, env, &mut found);
    check_docs(env, &mut found);
    check_browser(cfg, &mut found);
    check_context_rail(cfg, &mut found);
    check_judge(cfg, env, &mut found);
    check_formatters(cfg, &mut found);
    check_lsp(cfg, &mut found);
    found
}

/// The area names a finding carries — which is also what `doctor --repair <area>` takes (`#3006`).
///
/// The bare word a row prints in its second column, never a filename: no name here can collide
/// with [`STATE_FILES`]'s dotted ones, which is what lets one `--repair` value be read as either
/// kind. Sorted, and a test holds it to every area `check` itself emits.
pub const AREAS: &[&str] = &[
    "audio",
    "browser",
    "config",
    "context",
    "docs",
    "formatters",
    "generation",
    "judge",
    "layout",
    "lsp",
    "memory",
    "permissions",
    "plugins",
    "provider",
    "search",
    "sessions",
    "setup",
    "shell",
    "skills",
    "state",
    "tasks",
    "tools",
    "vision",
    "web",
];

/// Whether `name` is one of doctor's own areas, which `--repair` reads as a probe to re-run
/// rather than a state file to rewrite (`#3006`).
pub fn is_area(name: &str) -> bool {
    AREAS.contains(&name)
}

/// Which routes the breaker has benched, and how long is left (`#2608`).
///
/// The breaker's whole purpose is to be invisible when it works — a route skipped for cooling off
/// turns a 14-second timeout into an instant hop — so `doctor` is where a person finds out it is
/// holding a route down. One finding naming every open route with its window and its last error,
/// and a `.fix()` naming the reset verb: a bench is something a person clears after fixing the
/// server, not something to wait out blind.
///
/// Nothing here opens a socket: the table is the record of a failure that already happened.
fn check_route_health(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let Ok(dir) = cfg.sessions_dir(env) else {
        return;
    };
    let store = crate::session::SessionStore::new(dir);
    let rows = match store.route_healths() {
        Ok(rows) => rows,
        // A store this build cannot read is not a finding here: `check_sessions` is the row that
        // reports a broken store, and saying it twice reads as two problems.
        Err(_) => return,
    };
    let now = crate::route_health::now_ms();
    let open: Vec<&crate::route_health::Health> = rows.iter().filter(|h| h.is_open(now)).collect();
    if open.is_empty() {
        if !rows.is_empty() {
            found.push(Finding::ok(
                "provider",
                format!(
                    "no route is benched ({} has a past failure on record that has expired)",
                    rows.len()
                ),
            ));
        }
        return;
    }
    let listed: Vec<String> = open
        .iter()
        .map(|h| match &h.last_error {
            Some(why) => format!(
                "`{}` ({}; last error {why})",
                h.route,
                match h.terminal {
                    true => "benched until the credential is fixed".to_string(),
                    false => format!("{} s left", h.remaining_secs(now)),
                }
            ),
            None => format!("`{}`", h.route),
        })
        .collect();
    let terminal = open.iter().any(|h| h.terminal);
    found.push(
        Finding::new(
            if terminal {
                Level::Problem
            } else {
                Level::Warn
            },
            "provider",
            format!(
                "{} route(s) are benched and will be skipped: {}",
                open.len(),
                listed.join(", ")
            ),
        )
        .fix(
            "fix the server or the account, then `eclipse route health --reset <name>` to trust \
             it again — a cooling-off window expires on its own, a benched credential does not",
        ),
    );
}

/// What `setup` recorded against what the config says now (`#1726`).
///
/// The wizard has always probed its connections; until this row the answers lived only in the
/// scrollback of one run, so a config that moved on — or an endpoint that was dead when it was
/// asked and is named anyway — was invisible afterwards. The comparison is local and instant on
/// purpose: it is the record against the file, not a second verdict about a machine, and every
/// sentence names the day the record is from. An install that never ran the wizard has no record
/// and gets no row.
fn check_setup_record(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    for drift in crate::setup_record::drift_for(cfg, env) {
        let level = match drift.severity {
            crate::setup_record::Severity::Warn => Level::Warn,
            crate::setup_record::Severity::Note => Level::Note,
        };
        let mut finding = Finding::new(level, "setup", drift.detail);
        if let Some(fix) = drift.fix {
            finding = finding.fix(fix);
        }
        found.push(finding);
    }
}

/// `#3019`: the small machine-written state files, and whether any of them is malformed.
///
/// Every one is written atomically (`atomic::write_file_atomically`), so a malformed one is a
/// partial write that was interrupted — the record is genuinely gone, not a config a person got
/// wrong. The finding says so and names the recovery; `--fix` deliberately does **not** touch it
/// (a guessed fix to somebody's file is worse than a refusal), and `doctor --repair <file>` is
/// the one explicit, operator-invoked path.
///
/// The transcripts are never part of this: the repair is about the small JSON, and the sentence
/// about the store being safe is the one `check_sessions` already prints.
fn check_state_files(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let Ok(dir) = cfg.state_dir(env) else {
        return;
    };
    for entry in malformed_state_files(&dir) {
        found.push(
            Finding::new(
                Level::Warn,
                "state",
                format!(
                    "{} is malformed ({}); the record it holds is gone, and the transcripts are \
                     still on disk",
                    entry.path.display(),
                    entry.why
                ),
            )
            .fix(format!(
                "`eclipse doctor --repair {}` moves it aside to `<name>.bad-<ms>` and writes a \
                 fresh one — nothing is rewritten automatically",
                entry.file
            )),
        );
    }
}

/// One malformed state file, as the check sees it (`#3019`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedState {
    /// The file's own name, which is what `doctor --repair <file>` takes.
    pub file: &'static str,
    pub path: PathBuf,
    /// Why it will not parse, in the words the reader produced.
    pub why: String,
}

/// The state files `#3019` recovers, and what a fresh one holds.
///
/// Every one is machine-written and atomic, so a malformed one is an interrupted write. A name
/// that is not on this list is never touched: the list is the whole promise about what
/// `--repair` may rewrite.
pub const STATE_FILES: &[(&str, &str)] = &[
    // The record of what ran, keyed by job name.
    ("cron.json", "{}"),
    // Which build is installed from which checkout.
    ("install.json", "{}"),
    // What the setup wizard probed.
    ("setup.json", "{}"),
    // The learned per-picture token price.
    ("picture-tokens.json", "{}"),
];

/// Every malformed file of [`STATE_FILES`] in `dir`, in the list's own order.
///
/// A file that is absent is not malformed — an install that never ran a cron tick has no
/// `cron.json` and that is the ordinary state, not a finding. Unreadable counts: a file doctor
/// cannot read is a file the reader cannot read either.
pub fn malformed_state_files(dir: &Path) -> Vec<MalformedState> {
    let mut out = Vec::new();
    for (name, _) in STATE_FILES {
        let path = dir.join(name);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                out.push(MalformedState {
                    file: name,
                    path,
                    why: e.to_string(),
                });
                continue;
            }
        };
        // The list's records are all JSON values; anything that will not parse is malformed.
        if let Err(e) = serde_json::from_str::<serde_json::Value>(&text) {
            // The reader's own first line, not the whole debug print: the finding is one row.
            let why = e
                .to_string()
                .lines()
                .next()
                .unwrap_or("it will not parse")
                .trim()
                .to_string();
            out.push(MalformedState {
                file: name,
                path,
                why,
            });
        }
    }
    out
}

/// `#3019`: the one explicit recovery — move a malformed state file aside and write a fresh one.
///
/// The original is preserved beside it as `<name>.bad-<ms>`, so nothing a person wrote by hand
/// into that file is lost to the repair. `Ok(None)` means the named file is not one
/// [`STATE_FILES`] covers, or is not malformed: a `--repair` that found nothing to do is not an
/// error, and it must never rewrite a file that parses.
pub fn repair_state_file(dir: &Path, file: &str) -> std::io::Result<Option<PathBuf>> {
    let Some((name, fresh)) = STATE_FILES.iter().find(|(n, _)| *n == file) else {
        return Ok(None);
    };
    let path = dir.join(name);
    if !malformed_state_files(dir).iter().any(|m| m.file == *name) {
        return Ok(None);
    }
    // The backup keeps the whole name and gains the timestamp: `cron.json.bad-<ms>`, so a second
    // repair does not overwrite the first one's evidence.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let moved = dir.join(format!("{name}.bad-{stamp}"));
    std::fs::rename(&path, &moved)?;
    // The fresh file goes through the same atomic writer the live path uses, so a crash during
    // the repair cannot leave a second malformed file in place of the first.
    crate::atomic::write_file_atomically(&path, fresh)?;
    Ok(Some(moved))
}

/// The sentence `doctor --repair <file>` prints, and what it moved (`#3019`).
///
/// One function so the CLI and a test cannot disagree about the words.
pub fn repair_state_sentence(file: &str, moved: &Path) -> String {
    format!("moved {file} to {} and wrote a fresh one", moved.display())
}

/// What the `docs` tool can answer from (`#1729`).
///
/// The tool has two halves and an install has one or both: the prose that ships beside the config
/// is always there (`configuration.txt` at the least), while the source is `crates/` under the
/// checkout `install.json` records. A checkout that was recorded and has since moved is the row
/// worth printing — the tool keeps working and quietly stops answering half the questions it
/// answered before, which is the kind of drift nobody sees from the outside.
fn check_docs(env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let sources = crate::tools_docs::sources(env);
    let prose = match &sources.install_docs {
        Some(dir) => format!("{}", dir.display()),
        None => "no `docs` directory".to_string(),
    };
    // `#1767`: "prose from <dir>" used to be printed without asking whether there was any prose
    // to read from it. A `<config>/docs` that exists and holds nothing got a healthy Note while
    // the tool's own `index` answered "nothing" for the same install. Only judged when there is a
    // root at all: an install with neither a config dir nor a checkout has nothing to judge.
    if (sources.install_docs.is_some() || sources.checkout.is_some()) && !sources.has_prose() {
        found.push(
            Finding::new(
                Level::Warn,
                "docs",
                format!(
                    "docs: no `.md` or `.txt` file under the prose roots ({prose}), so the \
                     `docs` tool answers `nothing` for this install"
                ),
            )
            .fix(
                "run `eclipse config docs` to write the shipped prose into `<config>/docs`, or \
                 point the install at a checkout that has `docs/`",
            ),
        );
        return;
    }
    match (sources.checkout_dir(), &sources.checkout) {
        (Some(dir), _) => found.push(Finding::new(
            Level::Note,
            "docs",
            format!(
                "docs: prose from {prose}, source from {} (`crates/`, recorded by `install.json`)",
                dir.display()
            ),
        )),
        (None, Some(recorded)) => found.push(
            Finding::new(
                Level::Warn,
                "docs",
                format!(
                    "docs: `install.json` records the checkout {} and it is not there, so the \
                     `docs` tool answers from {prose} only and cannot search the source",
                    recorded.display()
                ),
            )
            .fix(
                "re-run `install.sh` from the checkout that should serve, or drop `workspace` \
                 from `<state>/install.json`",
            ),
        ),
        (None, None) => found.push(Finding::new(
            Level::Note,
            "docs",
            format!(
                "docs: prose from {prose}; no checkout is recorded, which is what a release \
                 install looks like, so the `docs` tool cannot search the source"
            ),
        )),
    }
}

/// The browser this install drives, and whether it is one this build can reach (`#1725`).
///
/// Two rows, not five: the endpoint is one connection, and five tools that share it fail together.
/// This deliberately does **not** probe — `eclipse doctor` is instant and local, and a row that
/// opened a socket would make it wait on a container that is down. What the tool would find when it
/// is called is the question `eclipse config check` answers, by asking.
fn check_browser(cfg: &Config, found: &mut Vec<Finding>) {
    if cfg.browser.url.trim().is_empty() {
        found.push(Finding::new(
            Level::Note,
            "browser",
            "browser: off (`[browser] url` is empty), so none of the five `browser_*` tools is \
             offered and the model is never told a browser exists",
        ));
        return;
    }
    match crate::tools_browser::endpoint(&cfg.browser) {
        Ok(base) => found.push(Finding::new(
            Level::Note,
            "browser",
            format!(
                "browser: {base} — five tools (`browser_navigate`, `browser_click`, \
                 `browser_type`, `browser_read`, `browser_screenshot`) under `[tools] \
                 browser`; `eclipse config check` asks it whether it answers"
            ),
        )),
        Err(why) => found.push(
            Finding::new(
                Level::Warn,
                "browser",
                format!("browser: {why}, so no browser tool is offered"),
            )
            .fix(
                "point `[browser] url` at a container this build can drive — the DevTools port \
                 (`http://host:9222`, the one a `browserless` container publishes) or a camoufox \
                 container's HTTP API — or empty it to remove the tools",
            ),
        ),
    }
}

/// The language servers a run could reach (`#1621`).
///
/// Three states, one line each: **found** (on `PATH`, with the extensions it answers for),
/// **absent** (not on `PATH` — and nothing is ever installed, so it stays absent until a person
/// puts it there), and **broken** (it started and did not finish the handshake, or would not start
/// at all, this session — with the one timeout it cost). The broken set is process-wide because the
/// clients are: a dashboard that has been up for an hour knows more than a one-shot CLI does, and
/// this reads whichever of the two is true.
fn check_lsp(cfg: &Config, found: &mut Vec<Finding>) {
    let lsp = &cfg.lsp;
    if !lsp.enabled {
        found.push(Finding::new(
            Level::Note,
            "lsp",
            "lsp: off ([lsp] enabled = false), so no language server runs and no edit waits for one",
        ));
        return;
    }
    if lsp.server.is_empty() {
        found.push(Finding::new(
            Level::Warn,
            "lsp",
            "lsp: enabled with no [[lsp.server]] declared, so no edit is checked — nothing is ever installed for you",
        ));
        return;
    }
    for server in &lsp.server {
        let extensions: Vec<&str> = server.extensions.iter().map(String::as_str).collect();
        let program = server.program().unwrap_or("?");
        let (level, detail) = match crate::lsp::program_on_path(program) {
            Some(path) => (
                Level::Note,
                format!(
                    "lsp: `{}` found at {} for {}",
                    server.name,
                    path.display(),
                    extensions.join(" ")
                ),
            ),
            None => (
                Level::Warn,
                format!(
                    "lsp: `{}` absent from PATH ({program}) for {} — nothing is ever installed, so \
                     it costs one {} ms timeout per session",
                    server.name,
                    extensions.join(" "),
                    lsp.wait_timeout
                ),
            ),
        };
        found.push(Finding::new(level, "lsp", detail));
    }
    for (key, broken) in crate::lsp::registry::global().broken() {
        found.push(Finding::new(
            Level::Warn,
            "lsp",
            format!(
                "lsp: {} is broken this session ({}) after one {:.1} s timeout; it is not retried{}",
                key,
                broken.why,
                broken.cost.as_secs_f64(),
                if cfg.lsp.broken_retry_seconds == 0 {
                    String::new()
                } else {
                    format!(" for {} s", cfg.lsp.broken_retry_seconds)
                }
            ),
        ));
    }
}

/// The formatter binaries a write can reach, in one line (`#1619`).
///
/// A read of `PATH` and nothing else: no project, no detection, nothing installed. When an edit
/// lands unformatted the question is always "is there a formatter here at all", and a person who
/// has to guess that from the tool's own sentence is being asked to debug a `PATH` they cannot see.
const FORMATTERS: &[&str] = &[
    "rustfmt",
    "prettier",
    "biome",
    "clang-format",
    "ruff",
    "gofmt",
    "rubocop",
    "php-cs-fixer",
    "ktlint",
];

fn check_formatters(cfg: &Config, found: &mut Vec<Finding>) {
    let probes: Vec<String> = FORMATTERS
        .iter()
        .map(|bin| match version_of(bin) {
            Some(Some(version)) => format!("{bin} {version}"),
            // It ran, so it is installed; `gofmt` has no `--version` and answers usage instead.
            Some(None) => format!("{bin} present"),
            None => format!("{bin} absent"),
        })
        .collect();
    let mut line = format!("formatters: {}", probes.join(", "));
    if cfg.tools.format == crate::format::Mode::Off {
        line.push_str(" — but [tools] format = \"off\", so nothing formats");
    }
    found.push(Finding::new(Level::Note, "formatters", line));
}

/// `None` = the binary could not be run at all; `Some(None)` = it ran but named no version;
/// `Some(Some(v))` = the version token it printed.
///
/// `#1650`: bounded. `Command::output()` waits for ever on a shim that stalls, and a formatter
/// waiting on a stdin nobody closed is the ordinary way that happens — so stdin is `/dev/null` and
/// the wait has a deadline, after which the child is killed and the row says "present, no version
/// read" rather than `eclipse doctor` never finishing its report.
fn version_of(bin: &str) -> Option<Option<String>> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + VERSION_DEADLINE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // Still running at the deadline: kill it, reap it, and answer "no version read".
            // Leaving it would hold the pipe and the report.
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Some(None);
            }
        }
    }
    let mut text = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut text);
    }
    let line = text.lines().next().unwrap_or("").trim();
    // The first token carrying a digit: `rustfmt 1.8.0-stable (…)` answers `1.8.0-stable`,
    // `prettier 3.3.3` answers `3.3.3`, and `clang-format version 18.1.3` answers `18.1.3`.
    Some(
        line.split_whitespace()
            .find(|token| token.chars().any(|c| c.is_ascii_digit()))
            .map(str::to_string),
    )
}

/// How long a formatter gets to answer `--version` before `doctor` gives up on it (`#1650`).
const VERSION_DEADLINE: std::time::Duration = std::time::Duration::from_millis(1500);

/// How many of the newest sessions the judge row reads (`#1310`). The count is evidence about a
/// route, not about a session: one turn's ruling says nothing, and a whole install's history says
/// what the route did a month ago and may not do now.
const JUDGE_WINDOW_SESSIONS: usize = 20;

/// How many judge rulings must exist before "it never allowed one" is a finding rather than a
/// small sample.
const JUDGE_RULINGS_BEFORE_WARNING: usize = 3;

/// A judge route that only ever escalates (`#1310`).
///
/// `FAILURES_BEFORE_QUIET` counts answers in the wrong *form* — a timeout, a dead route — so a
/// judge that returns a well-formed `escalate` for every gated call is never quieted and no
/// surface says a turn cost the person a card per call. The evidence already exists: every ruling
/// is a row in `approval_log` with `by = judge`, and `SessionStore::approval_log` reads it.
///
/// **Why the log and not the route.** `doctor` makes no network call — asking the route a question
/// nobody asked for would be a second model bill and a second place private content goes, and it
/// would answer a hypothetical rather than report what happened. What the route already did to
/// this person is the honest evidence.
///
/// Silent when the judge allowed something in its window (a working judge asked to be careful is
/// not a defect), when it escalated fewer than [`JUDGE_RULINGS_BEFORE_WARNING`] calls — a judge that
/// denies unsafe calls is ruling, not deferring — and silent on an install with no judge history.
fn check_judge(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    if cfg.cli.approval != crate::config::Approval::Smart {
        // No judge is consulted, so a row about one would be about nothing.
        return;
    }
    let Ok(dir) = cfg.sessions_dir(env) else {
        return;
    };
    let store = crate::session::SessionStore::new(dir);
    let Ok(mut sessions) = store.list() else {
        return;
    };
    // `list` puts pinned rows first; a pinned session from last month is not the newest evidence
    // of what the route does today.
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_ms));
    sessions.truncate(JUDGE_WINDOW_SESSIONS);

    let (mut ruled, mut escalated, mut allowed) = (0usize, 0usize, 0usize);
    let mut named: Vec<String> = Vec::new();
    for session in &sessions {
        let Ok(rows) = store.approval_log(&session.id) else {
            continue;
        };
        let judge_rows: Vec<_> = rows
            .iter()
            .filter(|row| row.by == crate::approvals::DECIDED_BY_JUDGE)
            .collect();
        if judge_rows.is_empty() {
            continue;
        }
        named.push(session.id.clone());
        for row in judge_rows {
            ruled += 1;
            match row.decision {
                crate::approvals::Decision::Allow => allowed += 1,
                crate::approvals::Decision::Defer => escalated += 1,
                crate::approvals::Decision::Deny(_) => {}
            }
        }
    }
    // `#2356`: the finding is about a route that *escalates* everything, so the count that has to be
    // large is the escalations, not the rulings: a judge that denied every call allowed and
    // escalated nothing, and pointing the operator at `provider.approver` for that would be
    // telling them to replace a judge that was doing its job.
    if allowed > 0 || escalated < JUDGE_RULINGS_BEFORE_WARNING {
        return;
    }
    let where_ = match named.len() {
        0 => "no session".to_string(),
        1 => format!("session {}", named[0]),
        n => {
            let first: Vec<&str> = named.iter().take(3).map(String::as_str).collect();
            format!("{n} sessions ({})", first.join(", "))
        }
    };
    found.push(
        Finding::new(
            Level::Warn,
            "judge",
            format!(
                "`[cli] approval = \"smart\"` and the judge escalated {escalated} of {ruled} gated \
                 call(s) in the newest {where_} and allowed none — a route that answers \
                 `escalate` for everything is a card per call, and no reading of the log can \
                 tell it from a careful judge except by this count"
            ),
        )
        .fix(
            "point `provider.approver` at a route that can rule on a call, or set \
             `cli.approval = \"ask\"` until it can",
        ),
    );
}

/// A compaction rail with no headroom (`#1304`), and one that cannot fire at all (`#2594`).
///
/// `provider.context_budget_tokens` is honoured by the loop whatever it says, but the headroom the
/// default `compact_at` leaves is what absorbs the estimator's error: the budget is
/// `ceil(chars / 4)` while a prompt full of tool output tokenizes nearer 3.0–3.1 characters per
/// token, which is why the shipped rail is 0.70 of the window rather than the 0.85 a 3.3
/// characters-per-token calibration allowed (`#2164`). A rail at the window has nothing to absorb
/// it with, and no surface could say so before this check — the bar simply had no tripwire on it.
///
/// `#2594`: with no route rail, `context.compact_at` *is* the rail, so the same arithmetic applies
/// to the share it takes. A share above [`CONTEXT_RAIL_MAX_SHARE`] puts the compaction point past
/// the estimator's error, and the provider's refusal arrives before any compaction does — the
/// session pays for an error instead of a handoff.
///
/// Only a **stated** window can be compared: `check` does no network call, so an install that lets
/// the endpoint advertise the window is judged by the runtime's read-out instead (`eclipse context
/// show` names both numbers there). Quiet at or below nine tenths of the window, and at or below
/// the shipped `compact_at` share.
fn check_context_rail(cfg: &Config, found: &mut Vec<Finding>) {
    check_route_rails(cfg, found);
    let rail = cfg.provider.context_budget_tokens;
    let window = cfg.stated_window().unwrap_or(0);
    if rail == 0 {
        check_compact_share(cfg, window, found);
        return;
    }
    if window == 0 {
        found.push(Finding::new(
            Level::Note,
            "context",
            format!(
                "`provider.context_budget_tokens = {rail}` is the compaction rail and no window is \
                 stated: whether it leaves any headroom cannot be said until one is"
            ),
        ));
        return;
    }
    let share = rail as f64 / window as f64;
    if share >= 0.9 {
        let head = if rail >= window {
            "the rail is the whole window, so it can never fire before the provider refuses the \
             request"
                .to_string()
        } else {
            format!(
                "the rail leaves {:.0}% of the window free",
                (1.0 - share) * 100.0
            )
        };
        found.push(
            Finding::new(
                Level::Warn,
                "context",
                format!(
                    "`provider.context_budget_tokens = {rail}` against a window of {window} is \
                     {:.0}% of it — {head}, and the estimator's error has nowhere to go. A \
                     request can grow past the rail before anything is compacted",
                    share * 100.0
                ),
            )
            .fix(format!(
                "lower `provider.context_budget_tokens` to about {}, or drop it and let \
                 `context.compact_at` take a share of the window",
                (window as f64 * crate::config::ContextPolicyConfig::default().compact_at) as usize
            )),
        );
    }
}

/// `#2594`: a `[[provider.route]]` carries its own rail and its own stated window, and the
/// `[provider]` keys say nothing about it — so a route set to its whole window is a rail that
/// cannot fire, on that route only. The live example was a `pc1` route stating 327,680 tokens for
/// a 327,680 window: `context.compact_at` never got a say, and the provider's refusal came first.
///
/// Only a route that states both can be compared; one that states neither is judged by the
/// runtime's read-out, exactly as `[provider]` is.
fn check_route_rails(cfg: &Config, found: &mut Vec<Finding>) {
    let shipped = crate::config::ContextPolicyConfig::default().compact_at;
    for route in &cfg.provider.route {
        let rail = route.config.context_budget_tokens;
        let window = route.config.window_tokens;
        if rail == 0 || window == 0 {
            continue;
        }
        let share = rail as f64 / window as f64;
        if share < 0.9 {
            continue;
        }
        // `#3196`: warn at `share >= 0.9` just like `check_context_rail`, keeping the whole-window
        // wording when `rail >= window` and the free-headroom wording when `rail < window`.
        let summary = if rail >= window {
            format!(
                "route `{}` states `context_budget_tokens = {rail}` against its own window of \
                 {window}: the rail is the whole window, so the provider refuses the request \
                 before anything is compacted and `context.compact_at` cannot fire on this \
                 route at all",
                route.name
            )
        } else {
            format!(
                "route `{}` states `context_budget_tokens = {rail}` against its own window of \
                 {window} ({:.0}% of it) — the rail leaves {:.0}% of the window free, and the \
                 estimator's error has nowhere to go. A request can grow past the rail before \
                 anything is compacted",
                route.name,
                share * 100.0,
                (1.0 - share) * 100.0
            )
        };
        found.push(Finding::new(Level::Warn, "context", summary).fix(format!(
            "lower this route's `context_budget_tokens` to about {} ({shipped} of its \
                 window), or drop it and let `context.compact_at` take a share",
            (window as f64 * shipped) as usize
        )));
    }
}

/// `#2594`: the share of a window above which a `context.compact_at` rail places compaction too
/// late to leave the estimator any room — the point at which the provider's refusal, not the
/// handoff, is the first thing that happens to an over-long request.
///
/// Not a rule of taste: `ceil(chars / 4)` under-counts a prompt full of tool output by about a
/// quarter (`#2164`), so a rail at 0.8 of the window *in the estimate* sits at roughly the whole
/// window in the provider's own count — the compaction point and the refusal are the same place.
const CONTEXT_RAIL_MAX_SHARE: f64 = 0.8;

/// The `compact_at` half of [`check_context_rail`]: with no route rail stated, the share *is* the
/// rail, and a share near the whole window is a rail that cannot fire in time.
fn check_compact_share(cfg: &Config, window: usize, found: &mut Vec<Finding>) {
    let share = cfg.context.compact_at;
    if window == 0 || share.is_nan() || share <= CONTEXT_RAIL_MAX_SHARE {
        // `compact_at <= 0` is compaction off, which is a decision, not a broken rail.
        return;
    }
    let rail = (window as f64 * share) as usize;
    let shipped = crate::config::ContextPolicyConfig::default().compact_at;
    found.push(
        Finding::new(
            Level::Warn,
            "context",
            format!(
                "`context.compact_at = {share}` of a {window}-token window compacts at {rail} \
                 tokens — {:.0}% of the window, and `chars / 4` under-counts tool output by about \
                 a quarter, so the provider can refuse the request before this rail fires. A \
                 session then pays for an error instead of a handoff",
                share * 100.0
            ),
        )
        .fix(format!(
            "lower `context.compact_at` to {shipped} (the shipped share), or state a \
             `provider.context_budget_tokens` rail that leaves the headroom"
        )),
    );
}

/// The external memory bank's last run, read from this machine's own state (`#802`).
///
/// Only what is on disk: a run records what the bank said in `state/memory-retain.json`, and a
/// failure there is a fact about the last run that only this file remembers. It is a `Note` and not
/// a `Warn` when the bank was merely unreachable — the run answered, and the live row already says
/// the server is down.
///
/// The bank *itself* is asked in [`check_memory_bank`], which is not part of [`check`]: that pass
/// promises "everything that can be checked without a network" (`#2283`), and a synchronous
/// `TcpStream` probe is the opposite of that.
fn check_memory(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let bank = &cfg.memory;
    if bank.backend != crate::config::MemoryBackend::File
        && bank.bank_retain == crate::config::RetainWhen::Settled
    {
        if let Ok(state) = cfg.state_dir(env) {
            if let Some(report) = crate::memory_bank::RetainReport::read(&state) {
                if !report.ok {
                    found.push(Finding::new(Level::Note, "memory", report.line()));
                }
            }
        }
    }
}

/// The external memory bank, when `[memory] backend = "hindsight"` names one (`#802`).
///
/// The online half of the `memory` rows, called by the caller's probe pass and never by
/// [`check`] (`#2283`). Two questions, because they fail differently. `/health/ready` says whether
/// the server is up at all; `GET /v1/default/banks/<bank>/stats` says whether *that bank* exists, and
/// its 404 is the one answer that names the bank rather than the host. Both are one status line over
/// a `TcpStream` with a short bound — a doctor that hung on a dead bank would be worse than no row —
/// and an `https` URL is answered by the connect alone, because a hand-written TLS handshake for a
/// status code is not worth the code.
pub fn check_memory_bank(cfg: &Config, found: &mut Vec<Finding>) {
    if cfg.memory.backend != crate::config::MemoryBackend::File {
        let bank = &cfg.memory;
        let url = bank.bank_url.trim().trim_end_matches('/').to_string();
        let timeout = std::time::Duration::from_millis(1_500);
        match crate::memory_bank::probe(&url, "/health/ready", timeout) {
            // `#1007`: the body is what `memory list` reads, so the row reads it too. Stopping
            // at the status line called a bank `ok` on an answer `stats_of` refuses — the same
            // state, two verdicts, and the one a person checks was the wrong one.
            Ok(200) => match crate::memory_bank::probe_with_body(
                &url,
                &format!("/v1/default/banks/{}/stats", bank.bank.trim()),
                timeout,
            ) {
                Ok((200, raw)) => {
                    // The probe hands back the response it read; the body starts after the blank
                    // line. Hindsight answers with `content-length`, never chunked — a probe that
                    // had to de-chunk would belong in the client, not here.
                    let body = raw
                        .split_once("\r\n\r\n")
                        .map(|(_, rest)| rest)
                        .unwrap_or("");
                    let parsed = serde_json::from_str::<serde_json::Value>(body)
                        .map_err(|e| format!("the answer is not JSON ({e})"))
                        .and_then(|value| crate::memory_bank::stats_of(&value));
                    match parsed {
                        Ok(stats) => found.push(Finding::ok(
                            "memory",
                            match stats.last_write.as_deref() {
                                Some(at) => format!(
                                    "bank `{}` at {url} holds {} fact(s), last written {at}",
                                    bank.bank.trim(),
                                    stats.facts
                                ),
                                None => format!(
                                    "bank `{}` at {url} holds {} fact(s)",
                                    bank.bank.trim(),
                                    stats.facts
                                ),
                            },
                        )),
                        Err(why) => found.push(
                            Finding::new(
                                Level::Warn,
                                "memory",
                                format!(
                                    "bank `{}` at {url} answers, but `memory list` refuses it: \
                                     {why}",
                                    bank.bank.trim()
                                ),
                            )
                            .fix(
                                "check that address really is a Hindsight bank (the stats body \
                                 must carry `total_nodes`), and that the bank id is the one that \
                                 exists",
                            ),
                        ),
                    }
                }
                Ok((404, _)) => found.push(
                    Finding::new(
                        Level::Warn,
                        "memory",
                        format!(
                            "memory bank `{}` does not exist on {url}: recall and retain will fail \
                             until it is created",
                            bank.bank.trim()
                        ),
                    )
                    .fix(format!(
                        "create it with `curl -X PUT {url}/v1/default/banks/{}` (an empty body is \
                         enough), or point memory.bank at a bank that exists",
                        bank.bank.trim()
                    )),
                ),
                Ok((status, _)) => found.push(Finding::new(
                    Level::Warn,
                    "memory",
                    format!(
                        "{url} answers, but asked about bank `{}` it answered HTTP {status}",
                        bank.bank.trim()
                    ),
                )),
                Err(error) => found.push(Finding::new(
                    Level::Warn,
                    "memory",
                    format!("{url} answered /health/ready but not the bank: {error}"),
                )),
            },
            // `0` is the `https` answer: something is listening, and the run is the authority on
            // whether it serves.
            Ok(0) => found.push(Finding::new(
                Level::Note,
                "memory",
                format!("{url} accepts connections; an https bank is probed by the run, not here"),
            )),
            Ok(status) => found.push(Finding::new(
                Level::Warn,
                "memory",
                format!(
                    "memory bank at {url} answered /health/ready with HTTP {status}: it is up but \
                     not ready, and a recall will fail"
                ),
            )),
            Err(error) => found.push(Finding::new(
                Level::Warn,
                "memory",
                format!(
                    "memory bank at {url} did not answer: {error}. Recall and retain will fail \
                     until it is back — no run fails because of it"
                ),
            )),
        }
    }
}

/// `[[mcp]]` entries that authenticate with OAuth (`#803`): the token file's state, read from
/// `#1003`, `#1012`: two things in a manifest are the plugin's own word and not the config's —
/// `policy = "allow"` on a tool it ships (it runs without asking) and `override = true` on a
/// built-in (it replaces one). The config owns both now (`[plugins] trust`), so this row reads the
/// config and says what is still the manifest's word: a `warn` naming the exact entry to add for
/// the tools that are silently asking, and a `note` for the ones the config already agreed to.
fn check_plugin_trust(loaded: &crate::plugins::Plugins, found: &mut Vec<Finding>) {
    let trusted = loaded.trust();
    let mut agreed: Vec<String> = Vec::new();
    let mut unacknowledged: Vec<String> = Vec::new();
    for plugin in &loaded.plugins {
        for tool in &plugin.manifest.tools {
            let asks = tool.policy == Some(crate::config::Policy::Allow) || tool.override_builtin;
            if !asks {
                continue;
            }
            let entry = format!("{}:{}", plugin.name, tool.name);
            if trusted.iter().any(|t| t == &plugin.name || t == &entry) {
                agreed.push(format!("`{}` ({})", tool.name, plugin.name));
            } else {
                unacknowledged.push(format!("\"{entry}\""));
            }
        }
    }
    if !unacknowledged.is_empty() {
        found.push(
            Finding::new(
                Level::Warn,
                "plugins",
                format!(
                    "{} tool(s) ask for a permission only their manifest granted — they run as \
                     `ask` and cannot replace a built-in until the config agrees: add {} to \
                     `[plugins] trust`",
                    unacknowledged.len(),
                    unacknowledged.join(", ")
                ),
            )
            .fix("`config set plugins.trust \"<plugin>:<tool>\"`, or edit `[plugins] trust`"),
        );
        return;
    }
    if agreed.is_empty() {
        found.push(Finding::new(
            Level::Ok,
            "plugins",
            "no tool a manifest grants itself: permissions come from the config",
        ));
        return;
    }
    found.push(Finding::new(
        Level::Note,
        "plugins",
        format!(
            "{} tool(s) run on the config's trust: {}",
            agreed.len(),
            agreed.join(", ")
        ),
    ));
}

/// disk and never from the network. `doctor` starts what it must describe (`check_plugins`), but a
/// credential is a fact about this machine's files, and `#764` is the standing proof of what
/// happens when a doctor row turns into a request: the row hangs, or the server's outage reads as
/// the credential's problem. The shapes, then: the file is there (with or without a refresh token,
/// expiring or not), it was minted for a resource this entry no longer points at — which `start`
/// refuses, so `doctor` says so first (`#977`) — or the flow that writes it has never been run.
fn check_mcp_oauth(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let entries: Vec<&crate::mcp::Spec> = cfg
        .mcp
        .iter()
        .filter(|entry| entry.auth == crate::mcp::AuthMode::OAuth)
        .collect();
    if entries.is_empty() {
        return;
    }
    let Ok(dir) = cfg.state_dir(env) else {
        found.push(Finding::new(
            Level::Note,
            "plugins",
            "an `[[mcp]]` entry asks for OAuth but the state directory cannot be determined, so its token file cannot be located",
        ));
        return;
    };
    for entry in entries {
        let Ok(path) = crate::mcp_oauth::token_path(&dir, &entry.name) else {
            found.push(Finding::new(
                Level::Warn,
                "plugins",
                format!(
                    "mcp `{}`: `{}` is not a name a credential file can be keyed by",
                    entry.name, entry.name
                ),
            ));
            continue;
        };
        match crate::mcp_oauth::token_state_at(&path) {
            crate::mcp_oauth::TokenState::Unreadable(why) => found.push(
                Finding::new(
                    Level::Warn,
                    "plugins",
                    format!("mcp `{}`: {why}", entry.name),
                )
                .fix(format!("run `eclipse mcp auth {}`", entry.name)),
            ),
            crate::mcp_oauth::TokenState::Empty => found.push(
                Finding::new(
                    Level::Warn,
                    "plugins",
                    format!(
                        "mcp `{}`: the OAuth credential at {} carries no access token",
                        entry.name,
                        path.display()
                    ),
                )
                .fix(format!("run `eclipse mcp auth {}`", entry.name)),
            ),
            crate::mcp_oauth::TokenState::Missing => found.push(
                Finding::new(
                    Level::Warn,
                    "plugins",
                    format!(
                        "mcp `{}` authenticates with OAuth but has no credential at {}",
                        entry.name,
                        path.display()
                    ),
                )
                .fix(format!("run `eclipse mcp auth {}`", entry.name)),
            ),
            crate::mcp_oauth::TokenState::Ready(file) => {
                // `#977`: `start` refuses a credential whose recorded resource is empty or another
                // server's, so reporting the file as Ok here would promise a call that cannot be
                // made. Same sentence, same fix as `Server::start_http`.
                if let Some(why) = entry.url.as_deref().and_then(|url| {
                    crate::mcp::credential_binding_refusal(&entry.name, &path, &file.resource, url)
                }) {
                    found.push(
                        Finding::new(Level::Warn, "plugins", why)
                            .fix(format!("run `eclipse mcp auth {}`", entry.name)),
                    );
                    continue;
                }
                let now = crate::mcp_oauth::now_unix();
                let expired = file.expires_at.is_some_and(|ts| ts < now);
                // `#946`: branch on whether an expiry was recorded *first*. Reporting `expired =
                // false` for a file with no `expires_at` printed "valid until unix second 0" — a
                // number the file does not contain, and one that reads as expired-at-the-epoch.
                let when = |ts: i64| crate::session::format_utc(ts.max(0) as u64 * 1000);
                let (level, detail) = match (file.expires_at, &file.refresh_token) {
                    (Some(ts), Some(_)) if expired => (
                        Level::Note,
                        format!(
                            "mcp `{}`: OAuth credential at {} is past its recorded expiry ({}) — the next call refreshes it",
                            entry.name,
                            path.display(),
                            when(ts)
                        ),
                    ),
                    (Some(ts), Some(_)) => (
                        Level::Ok,
                        format!(
                            "mcp `{}`: OAuth credential at {}, valid until {} and refreshable",
                            entry.name,
                            path.display(),
                            when(ts)
                        ),
                    ),
                    (Some(ts), None) if expired => (
                        Level::Warn,
                        format!(
                            "mcp `{}`: OAuth credential at {} expired at {} and carries no refresh token",
                            entry.name,
                            path.display(),
                            when(ts)
                        ),
                    ),
                    (Some(ts), None) => (
                        Level::Note,
                        format!(
                            "mcp `{}`: OAuth credential at {}, valid until {} with no refresh token",
                            entry.name,
                            path.display(),
                            when(ts)
                        ),
                    ),
                    (None, Some(_)) => (
                        Level::Ok,
                        format!(
                            "mcp `{}`: OAuth credential at {} records no expiry and is refreshable",
                            entry.name,
                            path.display()
                        ),
                    ),
                    (None, None) => (
                        Level::Note,
                        format!(
                            "mcp `{}`: OAuth credential at {} records no expiry and carries no refresh token",
                            entry.name,
                            path.display()
                        ),
                    ),
                };
                // The verb is the fix whenever the credential cannot renew itself: an expired one
                // needs it now, and one that cannot refresh needs it when the server says so.
                let finding = Finding::new(level, "plugins", detail);
                found.push(if file.refresh_token.is_none() {
                    finding.fix(format!("run `eclipse mcp auth {}`", entry.name))
                } else {
                    finding
                });
            }
        }
    }
}

/// The file's `config_version`, against the one this build writes.
///
/// A `Warn`, not a `Note`, for the reason `check_dashboard_auth` gives: `doctor` only prints a
/// `fix:` line from `Warn` up, and the finding *is* the command. Only when a config file exists —
/// a run against built-in defaults has nothing to migrate, and saying so would be noise on every
/// box that never ran `config init`.
fn check_config_version(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let built = crate::config::CONFIG_VERSION;
    if cfg.config_version >= built {
        return;
    }
    // A run against built-in defaults has no file to migrate, and says nothing about it. The file
    // is the one that was loaded — `--config work.toml` used to be judged against the default
    // file, so an old `work.toml` went unmentioned and a fresh one was blamed for it (`#867`).
    let Some(path) = cfg
        .source_path
        .clone()
        .or_else(|| crate::config::config_path(env))
    else {
        return;
    };
    if !path.exists() {
        return;
    }
    found.push(
        Finding::new(
            Level::Warn,
            "config",
            format!(
                "the config file was written for shape v{} and this build writes v{}: a setting \
                 added since then is filled by its default and never appears in the file",
                cfg.config_version, built
            ),
        )
        .fix("eclipse config migrate --dry-run  # shows what it would add; then run it without --dry-run"),
    );
}

/// The dashboard's sign-in (`#266`), and whether the install has moved off the shared token.
///
/// It only speaks when a dashboard exists — a token in `web.auth_token` is the proof somebody runs
/// one — because `ok` lines about a feature nobody uses are noise (`check_tasks` draws the line in
/// the same place). Two things it can find:
///
/// - **A password is set and does not parse.** That is a `Problem`, not a `Note`: the dashboard
///   refuses to start on it, and the person's next click is a browser error page, not a shell. The
///   fix names the file and the verb.
/// - **Only the token is set.** A `Warn`, not a `Note`: it still works — the migration case — but
///   nothing else in this install will ever mention that the door is one shared 64-character string
///   with no user attached to it, and `doctor` also only prints a `fix:` line from `Warn` up. A
///   `Note` here would be advice nobody is shown.
fn check_dashboard_auth(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    // `map_or` rather than `is_none_or`: that one is 1.82 and this workspace still promises 1.75.
    if cfg
        .web
        .auth_token
        .as_deref()
        .is_none_or(|t| t.trim().is_empty())
    {
        return; // no dashboard: nothing to say
    }
    let lookup = |name: &str| env(name).or_else(|| cfg.dotenv.values.get(name).cloned());
    match crate::auth::Credentials::resolve(lookup) {
        Ok(crate::auth::Credentials::Password { user, .. }) => found.push(Finding::ok(
            "web",
            format!("the dashboard signs in as {user} with a password (the token is the API's)"),
        )),
        Ok(crate::auth::Credentials::Token) => found.push(
            Finding::new(
                Level::Warn,
                "web",
                "the dashboard still signs in with `web.auth_token`: one shared string, pasted into \
                 a box, with no user to say who signed in",
            )
            .fix("eclipse web passwd — sets a username and a password hash in .env; the token \
                  keeps working for `/v1`"),
        ),
        // A hash this build cannot read stops the dashboard from starting at all, so it outranks
        // "you could migrate": `Problem`, with what exactly the parser said.
        Err(why) => found.push(
            Finding::new(
                Level::Problem,
                "web",
                format!("the dashboard's password is set but unusable — {why}"),
            )
            .fix("eclipse web passwd — rewrites the line it cannot read"),
        ),
    }
}

/// The background tasks: an entry whose process is gone is a finding, because it is the one state
/// nothing else can correct — the process that would have written `done` never got there.
///
/// The pid is read through, not believed: [`crate::tasks::Task::state_now`] turns a stored
/// `running` beside a dead pid into `died`, which is the same answer `/tasks` prints. Nothing is
/// said when no task was ever started: an `ok` line about a feature nobody used is noise.
fn check_tasks(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let Ok(state) = cfg.state_dir(env) else {
        return;
    };
    let registry = crate::tasks::Registry::new(state);
    let tasks = registry.list();
    if tasks.is_empty() {
        return;
    }
    let mut reported = 0;
    for task in tasks.iter().filter(|t| t.died()) {
        reported += 1;
        found.push(
            Finding::new(
                Level::Warn,
                "tasks",
                format!(
                    "background task {} died and its entry was never closed: it was last seen {} ({})",
                    task.session,
                    crate::session::ago_words(task.updated_ms),
                    task.last
                ),
            )
            .fix(format!(
                "rm {} — the transcript stays in `eclipse sessions`",
                registry.path(&task.session).display()
            ))
            .repair(Repair::ForgetTask(registry.path(&task.session))),
        );
    }
    // A run parked on an approval is a person's decision, not a defect: named, never repaired.
    for task in tasks
        .iter()
        .filter(|t| t.state == crate::tasks::State::Waiting)
    {
        reported += 1;
        found.push(Finding::new(
            Level::Note,
            "tasks",
            format!(
                "background task {} is waiting for an approval: {}",
                task.session, task.detail
            ),
        ));
    }
    if reported == 0 {
        let running = tasks.iter().filter(|t| !t.settled()).count();
        let done = tasks.len() - running;
        found.push(Finding::ok(
            "tasks",
            format!(
                "{running} background task(s) running, {done} finished, none with a missing process"
            ),
        ));
    }
}

/// The directories an install is supposed to have. A missing `skills/` is harmless; a missing
/// state directory is a run that will fail on its first write, which is why it is a problem.
///
/// The "everything is here" line is emitted only when nothing else was pushed (`#772`): it used to
/// be gated on the four notes alone, so a missing `sessions/` printed a Warn and then, directly
/// under it, an Ok that said the session directory exists.
fn check_layout(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let before = found.len();
    if let Some(dir) = cfg.global_context_dir(env) {
        // `scripts/` is not here: `eclipse config init` does not create it, so the note's own fix
        // told the reader to run something that would not produce the directory (`#772`).
        for name in ["memory", "skills", "plugins"] {
            let path = dir.join(name);
            if path.is_dir() {
                continue;
            }
            // `skills/` and `plugins/` are created on demand by the thing that writes them; even
            // `memory/` is created on first write. So these are notes, not problems.
            found.push(
                Finding::new(
                    Level::Note,
                    "layout",
                    format!(
                        "{} does not exist yet (it is created on first use)",
                        path.display()
                    ),
                )
                .fix("nothing to do: the thing that writes there creates it")
                .repair(Repair::MakeDir(path.clone())),
            );
        }
    }
    // The function's own doc calls a missing state directory a problem, and nothing checked it.
    if let Ok(dir) = cfg.state_dir(env) {
        if !dir.is_dir() {
            found.push(
                Finding::new(
                    Level::Problem,
                    "layout",
                    format!(
                        "{} does not exist: every write of a record lands here",
                        dir.display()
                    ),
                )
                .fix("`eclipse doctor --fix` creates it, or `eclipse config init`")
                .repair(Repair::MakeDir(dir.clone())),
            );
        }
    }
    if let Ok(dir) = cfg.sessions_dir(env) {
        if !dir.is_dir() {
            found.push(
                Finding::new(
                    Level::Warn,
                    "layout",
                    format!(
                        "{} does not exist: the first run will create it",
                        dir.display()
                    ),
                )
                .fix("`eclipse sessions list` creates it, or `eclipse doctor --fix`")
                .repair(Repair::MakeDir(dir.clone())),
            );
        }
    }
    if found.len() == before {
        found.push(Finding::ok(
            "layout",
            "the config, state and session directories exist",
        ));
    }
}

/// A file that holds a secret, or a session database, belongs to one user and to nobody else.
#[cfg(unix)]
fn check_permissions(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    use std::os::unix::fs::PermissionsExt;
    let mut checked = 0;
    let mut bad = 0;
    let mut wanted: Vec<PathBuf> = Vec::new();
    // The directory `Dotenv::load` reads: `$ECLIPSE_CONFIG` moves the config file, not the
    // `.env` the loader applies, so checking the config file's parent would check a file the
    // process never reads (#765).
    if let Some(dir) = crate::config::config_dir(env) {
        wanted.push(dir.join(".env"));
        if cfg.profile_name() != "default" {
            wanted.push(dir.join("profiles").join(cfg.profile_name()).join(".env"));
        }
    }
    if let Ok(dir) = cfg.sessions_dir(env) {
        wanted.push(dir.join("sessions.db"));
    }
    for path in wanted {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        checked += 1;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 == 0 {
            continue;
        }
        bad += 1;
        found.push(
            Finding::new(
                Level::Warn,
                "permissions",
                format!(
                    "{} is {mode:o}; only its owner should be able to read it",
                    path.display()
                ),
            )
            .fix(format!("chmod 600 {}", path.display()))
            .repair(Repair::Chmod(path.clone(), 0o600)),
        );
    }
    // One line per area: an `ok` under a warning about the same files reads as a contradiction.
    if checked > 0 && bad == 0 {
        found.push(Finding::ok("permissions", "private files are owner-only"));
    }
}

#[cfg(not(unix))]
fn check_permissions(_: &Config, _: EnvFn<'_>, _: &mut Vec<Finding>) {}

/// The archive: it opens, it has full-text search, and no lock outlived the process that took it.
fn check_sessions(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let Ok(dir) = cfg.sessions_dir(env) else {
        found.push(
            Finding::new(
                Level::Problem,
                "sessions",
                "no session directory can be resolved (HOME is not set)",
            )
            .fix("set HOME"),
        );
        return;
    };
    let store = crate::session::SessionStore::new(dir.clone());
    // The ids this store actually holds, so a leftover lock from a session that is gone can be
    // told apart from one whose session is still here and merely not running.
    let mut known: std::collections::HashSet<String> = std::collections::HashSet::new();
    match store.list_with_archived() {
        Ok(list) => {
            // Every row, archived ones included: "0 session(s)" on a store of filed-away work
            // would read as a lost database (`#240`).
            for session in &list {
                known.insert(session.id.clone());
            }
            let archived = list.iter().filter(|s| s.archived).count();
            let mut detail = match archived {
                0 => format!("{} session(s) in {}", list.len(), dir.display()),
                n => format!(
                    "{} session(s) in {} ({} archived, out of the list — `sessions list --archived`)",
                    list.len(),
                    dir.display(),
                    n
                ),
            };
            match store.try_has_fts() {
                Ok(true) => {}
                Ok(false) => detail.push_str(
                    "; full-text search is unavailable in this build (LIKE is used instead)",
                ),
                Err(e) => detail.push_str(&format!(
                    "; could not check full-text search availability ({e})"
                )),
            }
            found.push(Finding::ok("sessions", detail));
        }
        Err(e) => found.push(
            Finding::new(Level::Problem, "sessions", format!("the session database will not open: {e}"))
                .fix("check the disk, then the permissions on sessions.db; the transcripts are still on disk"),
        ),
    }

    // A lock file left behind by a process that no longer exists blocks the session until the
    // kernel releases it — which it did, when the process died. The file is then just a file, and
    // that is the *normal* state of a session that is not running right now: one finding per
    // finished session turns the report into a list of the box's history (`#497` — 348 of them on
    // one install, against a report that shows 30 and hides the count).
    let stale = crate::session::stale_locks(&dir);
    if !stale.is_empty() {
        let orphans: Vec<&crate::session::StaleLock> = stale
            .iter()
            .filter(|lock| !known.contains(&lock.id))
            .collect();
        let mut detail = format!(
            "{} lock file(s) with no holder in {} (checked with flock)",
            stale.len(),
            dir.display()
        );
        // Not "held by pid X, which is not running": nothing checked whether X lives. The
        // decision is the `flock` probe in `session::stale_locks`, which the kernel answers for
        // the whole machine -- so this finding is right even when `doctor` runs inside the `shell`
        // sandbox, whose PID namespace hides every host process. A model read the old sentence as
        // a pid check it could watch failing, concluded the warnings were false positives, and
        // wrote that into MEMORY.md (#327).
        let level = if orphans.is_empty() {
            detail.push_str(" — normal for sessions that are not running");
            Level::Note
        } else {
            let names: Vec<&str> = orphans.iter().take(3).map(|l| l.id.as_str()).collect();
            let more = orphans.len().saturating_sub(names.len());
            detail.push_str(&format!(
                ", {} of them naming a session this store does not have: {}{}",
                orphans.len(),
                names.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            ));
            Level::Warn
        };
        found.push(
            Finding::new(level, "sessions", detail)
                .fix("`eclipse doctor --fix` removes them; the sessions themselves are unaffected")
                .repair(Repair::ClearLocks(
                    stale.iter().map(|lock| lock.path.clone()).collect(),
                )),
        );
    }

    // A lock something is holding is a session in use right now — the case a lock file exists
    // for. Worth one line, because it is what an "a run is in progress" refusal is talking about.
    let held = crate::session::held_locks(&dir);
    if !held.is_empty() {
        let names: Vec<String> = held
            .iter()
            .take(3)
            .map(|lock| format!("{} ({})", lock.id, lock.holder))
            .collect();
        let more = held.len().saturating_sub(names.len());
        found.push(Finding::new(
            Level::Warn,
            "sessions",
            format!(
                "{} session(s) in use right now: {}{} — the lock is released when that run ends",
                held.len(),
                names.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            ),
        ));
    }
}

/// Plugins: what loaded, what did not, and what the config names but the disk does not have.
fn check_plugins(
    cfg: &Config,
    env: EnvFn<'_>,
    loaded: &crate::plugins::Plugins,
    found: &mut Vec<Finding>,
) {
    let dirs = cfg.plugins_dirs(env);

    // A plugin that is enabled and has no directory is one finding, not two (`#772`): `plugins::load`
    // already says "enabled but was not found", and the loop below said the same thing as a Problem
    // with the repair attached — so the same cause was reported twice, once without the fix.
    let missing: Vec<&String> = cfg
        .plugins
        .enabled
        .iter()
        .filter(|name| !dirs.iter().any(|d| d.join(name).is_dir()))
        .collect();
    for problem in &loaded.problems {
        if missing
            .iter()
            .any(|name| problem.contains(&format!("`{name}`")))
        {
            continue;
        }
        found.push(
            Finding::new(Level::Warn, "plugins", problem.clone())
                .fix("fix the manifest, or remove the plugin from [plugins] enabled"),
        );
    }
    for name in &missing {
        found.push(
            Finding::new(
                Level::Problem,
                "plugins",
                format!("`{name}` is enabled but its directory is not there"),
            )
            .fix("remove it from [plugins] enabled, or restore the directory")
            .repair(Repair::DisablePlugin((*name).clone())),
        );
    }
    // The tool count is what a listing would show, so the doctor and `eclipse tools list` agree
    // about whether a plugin contributes anything.
    let workspace = cfg.workspace_root(env);
    let (tools, skipped) = loaded.tools(&workspace, 1024, &[]);
    // A tool the loader rejected is the thing `doctor` exists to find, and its reasons used to be
    // thrown away: the count printed as Ok next to a missing `command` or a name that collides
    // with a built-in (`#772`).
    for why in &skipped {
        found.push(Finding::new(Level::Warn, "plugins", why.clone()).fix("see the manifest"));
    }
    let tools = tools.len();
    if loaded.problems.is_empty() && skipped.is_empty() && !cfg.plugins.enabled.is_empty() {
        found.push(Finding::ok(
            "plugins",
            format!("{} enabled, {tools} tool(s)", cfg.plugins.enabled.len()),
        ));
    }
}

/// Skills: a broken one is named with its reason and left alone — there is no `disabled` list for
/// skills, and inventing one here would be a config key with a single reader.
fn check_skills(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let plugins = crate::plugins::load(&cfg.plugins_dirs(env), &cfg.plugins.enabled);
    let workspace = cfg.workspace_root(env);
    let roots = crate::skills::roots_for(cfg, env, &plugins, &workspace);
    let report = crate::skills::discover(&roots);
    for problem in &report.problems {
        found.push(
            Finding::new(Level::Warn, "skills", problem.clone())
                .fix("check the directory's permissions"),
        );
    }
    for broken in report.broken() {
        let why = broken
            .state
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(|| "it did not load".into());
        found.push(
            Finding::new(
                Level::Warn,
                "skills",
                format!("`{}` cannot be used: {why}", broken.name),
            )
            .fix(format!(
                "fix {}; the agent is running without it",
                broken.path.display()
            )),
        );
    }
    let active = report.active().count();
    if report.problems.is_empty() && report.broken().next().is_none() {
        found.push(Finding::ok("skills", format!("{active} load(s)")));
    }
    // `#350`: an index that does not fit used to be a stderr line on the CLI and nothing at all on
    // the dashboard. The model now reads the omission in its own prompt; this is the operator's
    // copy of the same fact, and the only one that names the knob.
    let (index, _) = crate::skills::index(&report, cfg.skills.index_budget_chars);
    let kept = index.as_ref().map(|i| i.names.len()).unwrap_or(0);
    if kept < active {
        found.push(
            Finding::new(
                Level::Warn,
                "skills",
                format!(
                    "the index fits {kept} of {active} skill(s); the rest are reachable only by \
                     name (`skill_search`, then `skill_view`)"
                ),
            )
            .fix(format!(
                "raise `[skills] index_budget_chars` ({} now) if the dropped ones matter, or leave \
                 it: the model is told they exist",
                cfg.skills.index_budget_chars
            )),
        );
    }
}

/// `[tools]`: what the tool schemas cost, and where they come from (`#351`).
///
/// Every tool described in a request is paid for on every turn, whether or not the model calls it.
/// Fourteen built-ins are a fair price; forty from an MCP server are not, and nothing used to say
/// so — the deferral existed, defaulted to nothing, and was invisible. This is the number, split by
/// the loader that contributed it, plus the knob that moves a source behind `tool_search`.
fn check_tool_schemas(
    cfg: &Config,
    env: EnvFn<'_>,
    loaded: &crate::plugins::Plugins,
    found: &mut Vec<Finding>,
) {
    let workspace = cfg.workspace_root(env);
    let mut problems = Vec::new();
    let registry = crate::runtime::registry_for(cfg, loaded, &workspace, &env, &mut problems);
    // A tool the registry refused is a schema the model never sees, and `problems` was filled and
    // never read (`#772`). Each one is a warning with a pointer at the manifest that declared it.
    for problem in &problems {
        found.push(Finding::new(Level::Warn, "tools", problem.clone()).fix("see the manifest"));
    }
    let described = registry.descriptors();
    let offered: Vec<&crate::tools::ToolDescriptor> =
        described.iter().filter(|d| d.advertised).collect();
    if offered.is_empty() {
        found.push(Finding::ok("tools", "no tool is offered"));
        return;
    }
    // What one schema costs: the name, the description and the arguments document, which is what
    // goes into the `tools` array. Close enough to the token cost to compare one source to another.
    // `#2997`: the figure and the per-source split are `tools_view`'s, so the dashboard's tools
    // pane and this finding cannot disagree about what an install costs.
    let cost = crate::tools_view::schema_chars;
    let total: usize = offered.iter().map(|d| cost(d)).sum();
    // Split by loader, biggest first: the reader wants to know which one to defer, not a table.
    let rows: Vec<(String, usize, usize)> = crate::tools_view::source_split(&described)
        .into_iter()
        .map(|s| (s.source, s.tools, s.chars))
        .collect();
    let split = rows
        .iter()
        .map(|(label, count, chars)| format!("{label} {count} tool(s) {chars} chars"))
        .collect::<Vec<_>>()
        .join(", ");
    let deferred = described.iter().filter(|d| d.deferred).count();
    let line = format!(
        "{total} chars of schema in every request from {} tool(s) ({split}){}",
        offered.len(),
        if deferred == 0 {
            String::new()
        } else {
            format!("; {deferred} more deferred behind `tool_search`")
        }
    );
    // The built-ins are the baseline this build was designed around, so what is measured is what
    // everything *else* adds: past twenty tools, or past four thousand characters contributed by a
    // plugin or an MCP server, the cost is somebody's choice and worth a warning. A stock install
    // is all built-ins and no warning — that is the price of the tools Eclipse is.
    let (builtin_count, builtin_chars) = rows
        .iter()
        .find(|(label, _, _)| label == "builtin")
        .map(|(_, n, c)| (*n, *c))
        .unwrap_or((0, 0));
    let non_builtin = offered.len().saturating_sub(builtin_count);
    let heavy = non_builtin > 20 || total.saturating_sub(builtin_chars) > 4_000;
    // Name the source that costs the most, so the example is about *this* box rather than about
    // MCP in general — the reader came here because something specific got expensive. A stock
    // install has no non-builtin source at all: nothing to defer, and the line says so.
    let heaviest = rows
        .iter()
        .find(|(label, _, _)| label != "builtin")
        .map(|(label, _, _)| label.clone());
    if !heavy {
        let line = match &heaviest {
            None => format!("{line}; nothing there is deferrable — the built-ins are the baseline this build is designed around"),
            Some(_) => line,
        };
        found.push(Finding::ok("tools", line));
        return;
    }
    // A fix is attached only when there is something to defer. The fix is additive advice: the
    // deferred list must grow, never shrink, and a pattern already in the list is not offered
    // again. A source already covered produces a warning with no fix line.
    let covered = heaviest.as_ref().is_some_and(|label| {
        cfg.tools
            .deferred
            .iter()
            .any(|p| crate::tools_defer::matches_pattern(p, label))
    });
    let fix = heaviest.as_ref().filter(|_| !covered).map(|label| {
        let mut next = cfg.tools.deferred.clone();
        if !next.iter().any(|p| p == label) {
            next.push(label.to_string());
        }
        format!(
            "defer it with `[tools] deferred = {next:?}` (was: {:?}); a deferred tool stays \
             callable through `tool_search` then `tool_call`",
            cfg.tools.deferred
        )
    });
    let mut finding = Finding::new(Level::Warn, "tools", line);
    if let Some(f) = fix {
        finding = finding.fix(f);
    }
    found.push(finding);
}

/// `[vision]`: whether the configured mode and routes can handle a picture (`#346`, `#491`).
///
/// The shipped default (`mode = "auto"`, no `[vision] route`, no route declaring `vision = true`)
/// refuses every attach, so `doctor` checks `auto` too instead of leaving the default silent.
fn check_vision(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    use crate::config::VisionMode;
    let mode = cfg.vision.mode;
    // Per-route `vision` in config overrides the manifest, and manifests are read from disk to
    // answer the fallback case. It is a file read per plugin, no process is started.
    let plugins = crate::plugins::load(&cfg.plugins_dirs(env), &cfg.plugins.enabled);
    let profiles = plugins.provider_profiles();
    let routes = cfg.declared_routes();
    let seeing: Vec<String> = routes
        .iter()
        .filter(|r| crate::vision::route_sees(&r.config, &profiles))
        .map(|r| r.name.clone())
        .collect();

    if mode == VisionMode::Auto {
        let route = cfg.vision.route.trim();
        if !route.is_empty() {
            if let Some(named) = crate::config::find_route(&routes, route) {
                if !crate::vision::route_sees(&named.config, &profiles) {
                    let profile = named.config.profile.as_deref().unwrap_or("openai");
                    found.push(
                        Finding::new(
                            Level::Warn,
                            "vision",
                            format!(
                                "`vision route = \"{route}\"` (profile `{profile}`) does not \
                                 declare vision, so a picture sent there would be refused"
                            ),
                        )
                        .fix(format!(
                            "add `vision = true` under route `{route}` (or in profile \
                             `{profile}`) if it can see"
                        )),
                    );
                }
            } else {
                // `#2838`: the `Text` arm below already says an unknown `vision route` out loud
                // (`#2480`). `Auto` returned here in silence, so a typo quietly stopped applying —
                // `VisionRoute::resolve` treats a name that matches nothing as "no route set",
                // which in `auto` is not a refusal but the default route's behaviour.
                let route_list = routes
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                found.push(
                    Finding::new(
                        Level::Warn,
                        "vision",
                        format!(
                            "`vision route = \"{route}\"` is not a route that exists, so it is \
                             ignored and `mode = \"auto\"` falls back to the default route. \
                             Routes: {route_list}"
                        ),
                    )
                    .fix("set `vision route` to one of the routes that exist"),
                );
            }
            return;
        }
        if seeing.is_empty() {
            let route_list = routes
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            found.push(
                Finding::new(
                    Level::Note,
                    "vision",
                    format!(
                        "`[vision] mode = \"auto\"` with no route that declares vision: every \
                         attach is refused — add `vision = true` under a route that can see (and \
                         set `[vision] route` if it is not the default). Routes: {route_list}"
                    ),
                )
                .fix(
                    "add `vision = true` under a route that can see, and set `[vision] route` \
                     if it is not the default",
                ),
            );
        } else if !routes
            .first()
            .is_some_and(|r| crate::vision::route_sees(&r.config, &profiles))
        {
            found.push(
                Finding::new(
                    Level::Note,
                    "vision",
                    format!(
                        "`[vision] mode = \"auto\"` with no `[vision] route`: the default route \
                         does not declare vision, so attaches will be refused unless `[vision] \
                         route` names a seeing route ({})",
                        seeing.join(", ")
                    ),
                )
                .fix("set `[vision] route` to one of the routes that declares `vision = true`"),
            );
        }
        return;
    }

    if mode == VisionMode::Native && seeing.is_empty() {
        found.push(
            Finding::new(
                Level::Warn,
                "vision",
                format!(
                    "`[vision] mode = \"native\"` with no route that declares vision: every \
                     attach is refused. Routes: {}",
                    routes
                        .iter()
                        .map(|r| r.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
            .fix(
                "add `vision = true` under a route that can see, or set `vision.mode = \"auto\"` \
                 and name a seeing route in `vision.route`",
            ),
        );
        return;
    }
    if mode == VisionMode::Text {
        let route = cfg.vision.route.trim();
        if route.is_empty() {
            found.push(
                Finding::new(
                    Level::Warn,
                    "vision",
                    "`[vision] mode = \"text\"` with no `vision route`: there is nothing to \
                     describe a picture, so every attach is refused",
                )
                .fix("set `vision route` to a route that declares `vision = true`"),
            );
        } else if let Some(named) = crate::config::find_route(&routes, route) {
            if !crate::vision::route_sees(&named.config, &profiles) {
                let profile = named.config.profile.as_deref().unwrap_or("openai");
                found.push(
                    Finding::new(
                        Level::Warn,
                        "vision",
                        format!(
                            "`vision route = \"{route}\"` (profile `{profile}`) does not declare \
                             vision, so a picture sent there would be unreadable"
                        ),
                    )
                    .fix(format!(
                        "add `vision = true` under route `{route}` (or in profile `{profile}`) \
                         if it can see"
                    )),
                );
            }
        } else {
            // `#2480`: the route is resolved the way `Auto` resolves it — by name or label — and
            // one that resolves to nothing is said out loud instead of falling off the end silent.
            let route_list = routes
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            found.push(
                Finding::new(
                    Level::Warn,
                    "vision",
                    format!(
                        "`vision route = \"{route}\"` is not a route that exists, so there is \
                         nothing to describe a picture: every attach is refused. Routes: \
                         {route_list}"
                    ),
                )
                .fix("set `vision route` to one of the routes that exist"),
            );
        }
    }
}

/// A route on Ollama Cloud with no key (#642).
///
/// A missing token is today's 401 mid-turn, which reads as "wrong model" — so it is said once, up
/// front, naming the variable and the file the token belongs in. Only the cloud needs one: the
/// same profile on a local Ollama port is a token-less server, and `ollama_off` exists for exactly
/// that. Kept public because `config check` prints the same sentence.
pub fn key_warnings(cfg: &Config, env: EnvFn<'_>) -> Vec<Finding> {
    let mut found = Vec::new();
    check_provider_keys(cfg, env, &mut found);
    found
}

fn check_provider_keys(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let file = crate::config::config_dir(env).map(|d| d.join(".env"));
    let where_ = file
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "the install's `.env`".to_string());
    for route in cfg.declared_routes() {
        let c = &route.config;
        if c.profile.as_deref() != Some("ollama-cloud") {
            continue;
        }
        // The host is the whole rule: `ollama.com` wants a token, `127.0.0.1:11434` does not.
        if !c.base_url.contains("ollama.com") {
            continue;
        }
        let var = c
            .api_key_env
            .clone()
            .unwrap_or_else(|| "OLLAMA_API_KEY".to_string());
        let named = env(&var)
            .or_else(|| cfg.dotenv.values.get(&var).cloned())
            .is_some_and(|v| !v.is_empty())
            || c.api_key.as_deref().is_some_and(|v| !v.is_empty());
        if named {
            continue;
        }
        let who = if route.name == crate::config::DEFAULT_ROUTE {
            "`[provider]` is on Ollama Cloud".to_string()
        } else {
            format!("route `{}` is on Ollama Cloud", route.name)
        };
        found.push(
            Finding::new(
                Level::Warn,
                "provider",
                format!(
                    "{who} with no `{var}`: a turn there will fail with the endpoint's own 401, \
                     which reads as a wrong model. Put the token in {where_} as `{var}=…`"
                ),
            )
            .fix(format!(
                "add `{var}=<token>` to {where_}, or name another variable with \
                 `api_key_env` on that route"
            )),
        );
    }
}

/// A declared route that `[provider] fallback` does not name (`#730`).
///
/// A note, not a warning: keeping a cloud route out of the fallback on purpose is exactly what a
/// privacy-minded config looks like. It must be visible once, and it must not fail a CI doctor —
/// and nothing here changes the config: appending a hop to a chain is a decision about money and
/// about where text is allowed to go, and `doctor --fix` must not make it.
///
/// `#2998`: when the route is named after a role's own key and that key is empty — `name = "aux"`
/// with `[provider] aux` unset — the sentence and the fix both come from
/// [`Config::unreached_route_detail`] and say so: the answer is the setting, not the chain.
fn check_route_reach(cfg: &Config, found: &mut Vec<Finding>) {
    for name in cfg.routes_outside_chain() {
        found.push(
            Finding::new(Level::Note, "provider", cfg.unreached_route_detail(&name))
                // No `Repair`: `--fix` writes nothing for either sentence. Pointing a role at a route
                // is a decision about money and about where text may go, and so is appending a hop.
                .fix(cfg.unreached_route_fix(&name)),
        );
    }
}

/// A shipped profile manifest that disagrees with the built-in of the same name (#642).
///
/// The built-in is what `setup` writes and what an install with no plugin directory uses; the
/// manifest is the measured record `install.sh` copies and a person may edit. The manifest still
/// wins for a request (the standing rule, so a backend quirk needs no code change), which is why a
/// disagreement is a note rather than an error — but it is the one thing a reader cannot see
/// anywhere else, so it is named, field by field.
///
/// One walk answers both questions (#728). The note is emitted only when something is named, and
/// the whole-struct check that used to gate it was a second opinion that could disagree with the
/// list — and did: `ProviderProfile` compares `name` and `models` too, the walk named neither, so
/// the shipped manifests printed `the built-in ()`.
fn profile_differences(
    installed: &crate::provider::ProviderProfile,
    builtin: &crate::provider::ProviderProfile,
) -> Vec<String> {
    let mut fields: Vec<String> = Vec::new();
    if installed.name != builtin.name {
        fields.push("name".to_string());
    }
    for (name, differs) in [
        ("tool_choice", installed.tool_choice != builtin.tool_choice),
        (
            "stream_usage",
            installed.stream_usage != builtin.stream_usage,
        ),
        (
            "max_tokens_field",
            installed.max_tokens_field != builtin.max_tokens_field,
        ),
        (
            "supports_tools",
            installed.supports_tools != builtin.supports_tools,
        ),
        (
            "send_reasoning",
            installed.send_reasoning != builtin.send_reasoning,
        ),
        ("vision", installed.vision != builtin.vision),
        ("reasoning", installed.reasoning != builtin.reasoning),
        ("request", installed.request != builtin.request),
        ("body", installed.body != builtin.body),
    ] {
        if differs {
            fields.push(name.to_string());
        }
    }
    // The per-model table is the thing nobody can see anywhere else, so it is named by the model
    // ids that differ rather than as one more boolean: "this box now talks to these models
    // differently" is the sentence a reader needs.
    let models: std::collections::BTreeSet<&String> = installed
        .models
        .keys()
        .chain(builtin.models.keys())
        .filter(|id| installed.models.get(*id) != builtin.models.get(*id))
        .collect();
    if !models.is_empty() {
        let ids: Vec<&str> = models.into_iter().map(String::as_str).collect();
        fields.push(format!("models ({})", ids.join(", ")));
    }
    // The invariant this walk exists to keep: every field is named, so "no field differs" and "the
    // structs are equal" are the same answer. A field added to `ProviderProfile` and forgotten here
    // fails the suite instead of going back to printing `()`.
    debug_assert_eq!(
        fields.is_empty(),
        installed == builtin,
        "the field walk and the whole-struct comparison disagree for `{}`",
        installed.name
    );
    fields
}

fn check_profile_drift(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let plugins = crate::plugins::load(&cfg.plugins_dirs(env), &cfg.plugins.enabled);
    let resolved = plugins.provider_profiles();
    for plugin in &plugins.plugins {
        let shipped = plugin
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("provider-profile-"));
        if !shipped {
            continue;
        }
        for declared in &plugin.manifest.provider_profiles {
            let Some(builtin) = crate::provider::ProviderProfile::builtin(&declared.name) else {
                continue;
            };
            let Some(installed) = resolved.iter().find(|p| p.name == declared.name) else {
                continue;
            };
            let fields = profile_differences(installed, &builtin);
            if fields.is_empty() {
                continue;
            }
            let dir = plugin
                .dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| plugin.name.clone());
            found.push(Finding::new(
                Level::Note,
                "plugins",
                format!(
                    "`{dir}` declares `profile = \"{}\"` differently from the built-in ({}); the \
                     manifest wins for a request, the built-in is what `setup` writes",
                    declared.name,
                    fields.join(", ")
                ),
            ));
        }
    }
}

/// `[audio]`: offline checks on the configured transcription and speech routes (`#648`).
///
/// Silent when neither key is set so installs without audio see no noise.
fn check_audio(cfg: &Config, found: &mut Vec<Finding>) {
    let transcribe = cfg.audio.transcribe.trim();
    let speak = cfg.audio.speak.trim();
    if transcribe.is_empty() && speak.is_empty() {
        return;
    }
    let warnings = crate::audio::check_routes(cfg);
    for w in &warnings {
        found.push(Finding::new(Level::Warn, "audio", w.detail.clone()).fix(w.fix.clone()));
    }
    if let Some(route) = crate::audio::AudioRoute::transcribe_from(cfg) {
        if !warnings.iter().any(|w| w.key == "audio.transcribe") {
            // `#1898`: a `base_url` can carry `https://user:token@gateway/v1`, and `doctor` output
            // is the text people paste into an issue. The shape stays, the credential does not.
            let shown = crate::config::redact_url(&route.base_url)
                .unwrap_or_else(|| route.base_url.clone());
            // `#1897`: nothing inspected `route.api_key`, so a remote endpoint with an unset
            // `${VAR}` reported `ok` — and the 401 arrived on the first voice note, after the file
            // had already left the machine. A local endpoint that needs no key stays green.
            if route.api_key.is_none() && !crate::vision::is_local_url(&route.base_url) {
                let named = api_key_env_for(cfg, transcribe);
                let fix = match &named {
                    Some(var) => format!(
                        "export {var}, or set `api_key` on route `{}`; a local endpoint needs neither",
                        route.route_name
                    ),
                    None => format!(
                        "set `api_key` (or `api_key_env`) on route `{}`; a local endpoint needs neither",
                        route.route_name
                    ),
                };
                found.push(
                    Finding::new(
                        Level::Warn,
                        "audio",
                        format!(
                            "transcribe via `{}` ({shown}, model {}) has no credential: a remote \
                             transcription endpoint refuses the first voice note",
                            route.route_name, route.model
                        ),
                    )
                    .fix(fix),
                );
            } else {
                found.push(Finding::ok(
                    "audio",
                    format!(
                        "transcribe via `{}` ({shown}, model {}, max {}s)",
                        route.route_name, route.model, cfg.audio.max_seconds
                    ),
                ));
            }
        }
    }
    if let Some(route) = crate::audio::AudioRoute::speak_from(cfg) {
        if !warnings.iter().any(|w| w.key == "audio.speak") {
            let shown = crate::config::redact_url(&route.base_url)
                .unwrap_or_else(|| route.base_url.clone());
            if route.api_key.is_none() && !crate::vision::is_local_url(&route.base_url) {
                let named = api_key_env_for(cfg, speak);
                let fix = match &named {
                    Some(var) => format!(
                        "export {var}, or set `api_key` on route `{}`; a local endpoint needs neither",
                        route.route_name
                    ),
                    None => format!(
                        "set `api_key` (or `api_key_env`) on route `{}`; a local endpoint needs neither",
                        route.route_name
                    ),
                };
                found.push(
                    Finding::new(
                        Level::Warn,
                        "audio",
                        format!(
                            "speak via `{}` ({shown}, model {}) has no credential: a remote speech \
                             endpoint refuses the first call",
                            route.route_name, route.model
                        ),
                    )
                    .fix(fix),
                );
            } else {
                found.push(Finding::ok(
                    "audio",
                    format!(
                        "speak via `{}` ({shown}, model {})",
                        route.route_name, route.model
                    ),
                ));
            }
        }
    }
}

/// The `api_key_env` a lane's route names, so a warning can name the variable to set (`#1897`).
fn api_key_env_for(cfg: &Config, route_name: &str) -> Option<String> {
    let declared = cfg.declared_routes();
    let route = crate::config::find_route(&declared, route_name)?;
    route
        .config
        .api_key_env
        .clone()
        .filter(|name| !name.trim().is_empty())
}

/// The profile manifest the rename left behind (#641).
///
/// `provider-profile-llamacpp` was renamed to `provider-profile-custom` in 0.19.0. An upgraded
/// install keeps the old directory on purpose — deleting a file somebody may have tuned is not
/// `doctor`'s business — and a manifest nothing asks for is inert, not broken. So this is a note
/// that names the successor, and says plainly that nothing depends on it.
fn check_superseded_profiles(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let Some(dir) = crate::config::config_dir(env) else {
        return;
    };
    let old = dir.join("plugins/provider-profile-llamacpp");
    if !old.is_dir() {
        return;
    }
    let asked = cfg.provider.profile.as_deref() == Some("llamacpp")
        || cfg
            .provider
            .route
            .iter()
            .any(|r| r.config.profile.as_deref() == Some("llamacpp"));
    found.push(Finding::new(
        Level::Note,
        "plugins",
        format!(
            "`{}` is superseded by `provider-profile-custom`: `llamacpp` is the old spelling of \
             `custom`, both load the same wire, and this directory is only read when a config \
             still says `profile = \"llamacpp\"` ({})",
            old.display(),
            if asked { "one does" } else { "none does" }
        ),
    ));
}

/// `[generation]`: offline checks on the ComfyUI route and the image template (`#1850`).
///
/// Silent when `[generation] comfyui` is empty, so an install without generation sees no noise.
fn check_generation(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    let route_name = cfg.generation.comfyui.trim();
    if route_name.is_empty() {
        // An enabled lane with no endpoint registers nothing at all — the operator turned a switch
        // on and got silence, which is the one thing `doctor` must never do. (`register` returns
        // before building any tool when `comfyui` is empty, so this is the only place it is said.)
        for (lane, enabled) in [
            ("video", cfg.generation.video.enabled),
            ("music", cfg.generation.music.enabled),
        ] {
            if enabled {
                found.push(
                    Finding::new(
                        Level::Warn,
                        "generation",
                        format!(
                            "`[generation.{lane}] enabled = true` but `[generation] comfyui` is \
                             empty, so the lane registers no tool"
                        ),
                    )
                    .fix("point `[generation] comfyui` at a declared route, or set `enabled = false`"),
                );
            }
        }
        return;
    }
    let Some(route) = crate::comfy::GenerationRoute::from_config(cfg) else {
        found.push(
            Finding::new(
                Level::Problem,
                "generation",
                format!("`[generation] comfyui` names `{route_name}`, which is not a declared route"),
            )
            .fix("declare it as `[[provider.route]]`, or clear the key to take generation out of the build"),
        );
        return;
    };
    let shown =
        crate::config::redact_url(&route.base_url).unwrap_or_else(|| route.base_url.clone());
    if route.base_url.trim_end_matches('/').ends_with("/v1")
        || route.base_url.contains("/chat/completions")
    {
        found.push(
            Finding::new(
                Level::Warn,
                "generation",
                format!(
                    "route `{}` (`{shown}`) looks like an OpenAI `/v1` endpoint; ComfyUI's `base_url` is its HTTP root, usually `http://127.0.0.1:8188`",
                    route.route_name
                ),
            )
            .fix("drop the `/v1` from the route's `base_url`"),
        );
    }
    if !crate::vision::is_local_url(&route.base_url) && !cfg.generation.allow_cloud {
        found.push(
            Finding::new(
                Level::Problem,
                "generation",
                format!(
                    "route `{}` (`{shown}`) is not on this machine and `[generation] allow_cloud` is false, so every render would be refused",
                    route.route_name
                ),
            )
            .fix("set `[generation] allow_cloud = true`, or point the route at a local ComfyUI"),
        );
    }
    if cfg.generation.max_bytes == 0 {
        found.push(
            Finding::new(
                Level::Warn,
                "generation",
                "`[generation] max_bytes = 0` refuses every artifact",
            )
            .fix("set a ceiling in bytes (default 536870912)"),
        );
    }
    if let Some(dir) = cfg.generation_output_dir(env) {
        if !dir.is_dir() {
            found.push(
                Finding::new(
                    Level::Warn,
                    "generation",
                    format!(
                        "`[generation] output_dir = {}` is not a directory, so every artifact is fetched through `/view`",
                        dir.display()
                    ),
                )
                .fix("point it at the host side of ComfyUI's output bind mount, or leave it empty"),
            );
        }
    }

    // `#1853`: a hook that cannot start is a hand-off that silently does nothing, which is the
    // failure the Hermes install shipped for weeks. The cards being free already is fine, so
    // nothing is said about *when* a hook runs — only that the command exists.
    for (key, argv) in [
        ("pre_render", &cfg.generation.gpu.pre_render),
        ("post_render", &cfg.generation.gpu.post_render),
    ] {
        let Some(program) = argv.first() else {
            continue;
        };
        if crate::comfy::resolve_program(program).is_none() {
            found.push(
                Finding::new(
                    Level::Warn,
                    "generation",
                    format!(
                        "`[generation.gpu] {key}` starts `{program}`, which is not an executable this build can find"
                    ),
                )
                .fix("write the full path, or install the command on PATH"),
            );
        }
    }
    if cfg.generation.gpu.is_configured() {
        found.push(Finding::ok(
            "generation",
            format!(
                "gpu hand-off: pre `{}`, post `{}`, {}s each",
                crate::tools::truncate(cfg.generation.gpu.pre_render.join(" "), 80),
                crate::tools::truncate(cfg.generation.gpu.post_render.join(" "), 80),
                cfg.generation.gpu.timeout_secs
            ),
        ));
    }

    // `#1851`: the video lane is off by default and long-running, so both halves of "will this
    // work when the operator turns it on" are said in advance rather than after an hour.
    if cfg.generation.video.enabled {
        if cfg.generation.comfyui.trim().is_empty() {
            found.push(
                Finding::new(
                    Level::Warn,
                    "generation",
                    "`[generation.video] enabled` is on but `[generation] comfyui` is empty: the \
                     video lane has no endpoint",
                )
                .fix("set `[generation] comfyui` to the route whose base_url is ComfyUI"),
            );
        } else {
            let dir = cfg.generation_template_dir(env);
            let model = cfg.generation.video.model.trim();
            let model = if model.is_empty() {
                crate::config::DEFAULT_VIDEO_MODEL
            } else {
                model
            };
            match crate::comfy::Template::load(&dir, "video", model) {
                Ok(template) => {
                    found.push(Finding::ok(
                        "generation",
                        format!(
                            "video via `{model}` ({}): {}x{} at {} fps, 1..{}s per clip, {}s deadline",
                            template.source,
                            cfg.generation.video.width,
                            cfg.generation.video.height,
                            cfg.generation.video.fps,
                            crate::config::MAX_VIDEO_SECONDS,
                            cfg.generation.video.timeout_secs
                        ),
                    ));
                }
                Err(e) => found.push(
                    Finding::new(
                        Level::Warn,
                        "generation",
                        format!("`[generation.video] model = {model:?}` cannot be loaded: {e}"),
                    )
                    .fix(format!("drop the template into `{}/video/`", dir.display())),
                ),
            }
        }
    }

    // `#1852`: the music lane, checked the same way — the enabled-with-no-endpoint pair, the
    // template file, and the mp3/opus quality the node's own COMBO has to list.
    if cfg.generation.music.enabled {
        if cfg.generation.comfyui.trim().is_empty() {
            found.push(
                Finding::new(
                    Level::Warn,
                    "generation",
                    "`[generation.music] enabled` is on but `[generation] comfyui` is empty: the \
                     music lane has no endpoint",
                )
                .fix("set `[generation] comfyui` to the route whose base_url is ComfyUI"),
            );
        } else {
            let dir = cfg.generation_template_dir(env);
            let model = cfg.generation.music.model.trim();
            let model = if model.is_empty() {
                crate::config::DEFAULT_MUSIC_MODEL
            } else {
                model
            };
            match crate::comfy::Template::load(&dir, "music", model) {
                Ok(template) => {
                    // A format with no saver in the template is a render that fails at the queue:
                    // say it here, where changing a key is free. `ok` is only emitted when none of
                    // these fired, the way `check_audio` keeps a lane's verdict single (`#1993`).
                    let offered: Vec<&str> = template.savers.keys().map(String::as_str).collect();
                    let mut warned = false;
                    if template.savers.is_empty() {
                        warned = true;
                        found.push(
                            Finding::new(
                                Level::Warn,
                                "generation",
                                format!(
                                    "`[generation.music] model = {model:?}` declares no `_meta.savers`, \
                                     so no format can be saved"
                                ),
                            )
                            .fix("add a `savers` block naming the `Save…` node per format"),
                        );
                    } else if !template.savers.contains_key(&cfg.generation.music.format) {
                        warned = true;
                        found.push(
                            Finding::new(
                                Level::Warn,
                                "generation",
                                format!(
                                    "`[generation.music] format = {:?}` has no saver in `{model}` \
                                     (it offers {})",
                                    cfg.generation.music.format,
                                    offered.join(", ")
                                ),
                            )
                            .fix("pick one of the template's formats, or add that saver to it"),
                        );
                    }
                    let quality = match cfg.generation.music.format.as_str() {
                        "mp3" => Some(crate::tools_generation::MP3_QUALITIES),
                        "opus" => Some(crate::tools_generation::OPUS_QUALITIES),
                        _ => None,
                    };
                    if let Some(list) = quality {
                        if !list.contains(&cfg.generation.music.quality.as_str()) {
                            warned = true;
                            found.push(
                                Finding::new(
                                    Level::Warn,
                                    "generation",
                                    format!(
                                        "`[generation.music] quality = {:?}` is not one this \
                                         server's {} saver offers ({})",
                                        cfg.generation.music.quality,
                                        cfg.generation.music.format,
                                        list.join(", ")
                                    ),
                                )
                                .fix("pick one of the listed values"),
                            );
                        }
                    }
                    if !warned {
                        found.push(Finding::ok(
                            "generation",
                            format!(
                                "music via `{model}` ({}): {} · {} · {}, up to {}s per song, {}s \
                                 deadline",
                                template.source,
                                cfg.generation.music.format,
                                cfg.generation.music.quality,
                                cfg.generation.music.key,
                                cfg.generation.music.duration_cap_s,
                                cfg.generation.music.timeout_secs
                            ),
                        ));
                    }
                }
                Err(e) => found.push(
                    Finding::new(
                        Level::Warn,
                        "generation",
                        format!("`[generation.music] model = {model:?}` cannot be loaded: {e}"),
                    )
                    .fix(format!("drop the template into `{}/music/`", dir.display())),
                ),
            }
        }
    }

    // The template contract, checked before a render can find it: the file the config names, the
    // slots it declares, and the buckets it ships.
    let template_dir = cfg.generation_template_dir(env);
    let image = &cfg.generation.image;
    match crate::comfy::Template::load(&template_dir, "image", &image.model) {
        Ok(template) => {
            let mut note = format!(
                "image via `{}` ({}), template `{}` from {}",
                route.route_name, shown, image.model, template.source
            );
            if let Some(bucket) = image.aspect_buckets.get("landscape") {
                note.push_str(&format!(", landscape {bucket}"));
            }
            found.push(Finding::ok("generation", note));
            for (name, spec) in &image.aspect_buckets {
                if crate::comfy::parse_bucket(spec).is_err() {
                    found.push(
                        Finding::new(
                            Level::Warn,
                            "generation",
                            format!("`[generation.image] aspect_buckets.{name} = \"{spec}\"` is not `\"WxH->WxH\"`"),
                        )
                        .fix("write it as e.g. \"1376x768->3840x2160\", or delete the key to use the template's own bucket"),
                    );
                }
            }
        }
        Err(e) => found.push(Finding::new(Level::Warn, "generation", e).fix(
            "drop the template file into `<template_dir>/image/`, or point \
                 `[generation.image] model` at one that exists",
        )),
    }
}

fn check_shell(cfg: &Config, env: EnvFn<'_>, found: &mut Vec<Finding>) {
    use crate::config::ShellIsolate;
    // Resolve `~` against the home the config was loaded with, not the shell's: the check is
    // of the config against the env it will run under.
    let home = env("HOME").map(std::path::PathBuf::from);
    let sandbox =
        crate::sandbox::Sandbox::with_home(&cfg.tools, &cfg.workspace_root(env), None, home);
    match cfg.tools.shell_isolate {
        ShellIsolate::Off => found.push(Finding::ok(
            "shell",
            "shell_isolate = \"off\": commands run uncontained by request",
        )),
        ShellIsolate::Process => {
            if !sandbox.degraded() && !sandbox.refuses() {
                found.push(Finding::ok(
                    "shell",
                    format!("shell_isolate = \"process\" through {}", sandbox.status()),
                ));
            } else {
                found.push(
                    Finding::new(
                        Level::Warn,
                        "shell",
                        "shell_isolate = \"process\" but bubblewrap is not on PATH: commands run uncontained",
                    )
                    .fix("install bubblewrap (apt install bubblewrap), or set [tools] shell_isolate = \"off\" to stop the warning"),
                );
            }
        }
        ShellIsolate::Fs => {
            if !sandbox.degraded() && !sandbox.refuses() {
                found.push(Finding::ok(
                    "shell",
                    format!("shell_isolate = \"fs\" through {}", sandbox.status()),
                ));
            } else {
                found.push(
                    Finding::new(
                        Level::Problem,
                        "shell",
                        "shell_isolate = \"fs\" refuses every command: bubblewrap is not on PATH",
                    )
                    .fix("install bubblewrap (apt install bubblewrap), or set [tools] shell_isolate = \"process\""),
                );
            }
        }
    }

    // Report cgroups v2 status alongside bubblewrap so `doctor` says out loud whether memory/pids
    // ceilings and `cgroup.kill` are active on this host (`#242`).
    if cfg.tools.shell_isolate != ShellIsolate::Off {
        match sandbox.cgroup_probe() {
            Some(crate::cgroup::CgroupProbe::Available(root)) => {
                let limits = sandbox.cgroup_limits();
                found.push(Finding::ok(
                    "shell",
                    format!(
                        "cgroups v2 at {} (memory.max {} MiB, pids.max {})",
                        root.parent().display(),
                        limits.memory_max_mb,
                        limits.pids_max
                    ),
                ));
            }
            Some(crate::cgroup::CgroupProbe::Unavailable(why)) => {
                found.push(
                    Finding::new(
                        Level::Warn,
                        "shell",
                        format!(
                            "cgroups v2 is unavailable ({why}): commands run without memory/pids \
                             limits"
                        ),
                    )
                    .fix(
                        "run inside a delegated cgroup v2 user slice with memory and pids \
                         controllers, or set [tools] shell_isolate = \"off\" to stop the warning",
                    ),
                );
            }
            None => {}
        }
    }

    // `#552`: a hide the run cannot apply is the difference between a file withheld and a file
    // readable inside the sandbox, and nothing used to say which. Only `fs` hides anything, so
    // only `fs` is asked — in the other modes the list is inert by design, not by mistake.
    //
    // A path the build *suggests* and this machine happens not to have is not a finding: `~/.aws`
    // is absent on a great many hosts, and a warning nobody can act on is how a check stops being
    // read.
    if cfg.tools.shell_isolate == ShellIsolate::Fs {
        let unapplied: Vec<String> = sandbox
            .skipped_hides()
            .into_iter()
            .filter(|(path, why)| {
                !(*why == crate::sandbox::HideSkip::Missing && sandbox.is_suggested_hide(path))
            })
            .map(|(path, why)| format!("{} ({})", path.display(), why.why()))
            .collect();
        if !unapplied.is_empty() {
            found.push(
                Finding::new(
                    Level::Warn,
                    "shell",
                    format!("shell_isolate_hide is not hiding {}", unapplied.join(", ")),
                )
                .fix(
                    "correct the path, or drop the entry: a hide that is not applied leaves that \
                     file readable inside the sandbox",
                ),
            );
        }

        // `#903`: a hide that covers a file eclipse itself reads *before it can do anything* is not
        // a leak, it is a trap. Config load reads the `.env` chain for every subcommand
        // (`Dotenv::load`), and a hidden file reads as empty — so hiding this one means an agent-run
        // `eclipse` starts without those values and reports whatever needs them as missing, from a
        // setting that looks like it is only about shell commands. (Before #903 the hidden file
        // failed to open instead, so every `eclipse <verb>` died with `Permission denied`; this row
        // used to say that, which stopped being true the moment the hide started working.)
        let home = env("HOME").map(PathBuf::from);
        // `~`-expanded, then canonical, so a hide written as `~/.eclipse/.env` and a `.env` the
        // loader reached by absolute path compare equal even through a symlinked home.
        let resolved = |path: &PathBuf| -> PathBuf {
            let expanded = match (path.strip_prefix("~"), &home) {
                (Ok(rest), Some(home)) => home.join(rest),
                _ => path.clone(),
            };
            std::fs::canonicalize(&expanded).unwrap_or(expanded)
        };
        let startup: Vec<PathBuf> = cfg.dotenv.files.iter().map(&resolved).collect();
        let breaking: Vec<String> = cfg
            .tools
            .shell_isolate_hide
            .iter()
            .filter(|path| startup.iter().any(|file| *file == resolved(path)))
            .map(|path| resolved(path).display().to_string())
            .collect();
        if !breaking.is_empty() {
            found.push(
                Finding::new(
                    Level::Warn,
                    "shell",
                    format!(
                        "shell_isolate_hide hides {}, which eclipse reads at startup: every \
                         `eclipse` command the agent runs starts without those values, and one \
                         that needs them reports it as missing",
                        breaking.join(", ")
                    ),
                )
                .fix(
                    "drop it from shell_isolate_hide if an agent-run `eclipse` should use those \
                     values; keep it and expect a subcommand that needs one to say it is missing \
                     rather than that the file is hidden",
                ),
            );
        }
    }
    // `#2609`: the allowlist is a promise about which programs run, so an entry that names an
    // interpreter turns the promise inside out. A finding rather than a panic: an install that
    // already carries such a list must still open, and `config check` says the same thing.
    let bad = crate::tools_allowlist::check_list(&cfg.tools.shell_allowlist);
    if !bad.is_empty() {
        let named: Vec<String> = bad.iter().map(|b| format!("`{}`", b.entry)).collect();
        found.push(
            Finding::new(
                Level::Problem,
                "shell",
                format!(
                    "shell_allowlist names {}, so the allowlist grants {} — an allow rule for a \
                     program whose flags are a command is not a restriction",
                    named.join(", "),
                    bad.iter()
                        .map(|b| b.refusal.why())
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            )
            .fix(
                "remove the entry from [tools] shell_allowlist, and narrow the toolset another way \
                 (a `[tools] shell = \"ask\"` policy, or a wrapper script the list can name)",
            ),
        );
    } else if !cfg.tools.shell_allowlist.is_empty() {
        found.push(Finding::ok(
            "shell",
            format!(
                "shell_allowlist names {} program(s), none an interpreter or launcher",
                cfg.tools.shell_allowlist.len()
            ),
        ));
    }

    // `#1109`: the third thing a user unit inherits nothing of, after the profile and the config —
    // and the only one that decides whether the agent's own tools can find a program at all.
    crate::loginpath::doctor_row(found);
}

#[cfg(test)]
mod tests {
    /// `#1310`: fill a store with judge rulings under one `HOME`, so the row reads a real log.
    fn judge_rows(home: &std::path::Path, rows: &[(&str, usize, &str)]) -> crate::config::Config {
        let mut cfg = crate::config::Config::default();
        cfg.cli.approval = crate::config::Approval::Smart;
        let env = |key: &str| (key == "HOME").then(|| home.display().to_string());
        let dir = cfg.sessions_dir(&env).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::session::SessionStore::new(dir);
        for (id, count, decision) in rows {
            store
                .append(id, &crate::message::Message::user("write a file"))
                .unwrap();
            for i in 0..*count {
                let answer = match *decision {
                    "allow" => crate::approvals::Decision::Allow,
                    "deny" => crate::approvals::Decision::Deny(
                        "it writes outside the working directory".into(),
                    ),
                    _ => crate::approvals::Decision::Defer,
                };
                store
                    .log_decision(
                        id,
                        &crate::approvals::Pending::new(
                            format!("c{i}"),
                            "write_file",
                            "write x.txt".into(),
                            r#"{"path":"x.txt"}"#.into(),
                        ),
                        &answer,
                        Some("it writes outside the working directory"),
                        crate::approvals::DECIDED_BY_JUDGE,
                    )
                    .unwrap();
            }
        }
        cfg
    }

    fn judge_findings(cfg: &crate::config::Config, home: &std::path::Path) -> Vec<Finding> {
        let env = |key: &str| (key == "HOME").then(|| home.display().to_string());
        let mut found = Vec::new();
        check_judge(cfg, &env, &mut found);
        found
    }

    /// `#1310`: a route that answers `escalate` for everything is named, by count and by the
    /// sessions it did it in — and the row only exists because the log is read, since `check` makes
    /// no network call and nothing else records this.
    #[test]
    fn a_judge_that_only_escalates_is_named_with_its_sessions() {
        let home = tempfile::tempdir().unwrap();
        let cfg = judge_rows(
            home.path(),
            &[("111-1", 2, "escalate"), ("222-2", 1, "escalate")],
        );
        let found = judge_findings(&cfg, home.path());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            matches!(found[0].level, Level::Warn),
            "{:?}",
            found[0].level
        );
        let said = &found[0].detail;
        assert!(said.contains("3 of 3"), "{said}");
        assert!(said.contains("111-1") && said.contains("222-2"), "{said}");
        assert!(
            found[0]
                .fix
                .as_deref()
                .unwrap_or_default()
                .contains("provider.approver"),
            "a finding carries the thing to change: {:?}",
            found[0].fix
        );
    }

    /// `#2356`: the row is about a route that *escalates* everything. A judge that denied every
    /// gated call allowed none and escalated none; the guard counted rulings alone, so `doctor`
    /// told the operator to repoint `provider.approver` at a judge that was ruling on each call.
    #[test]
    fn a_judge_that_denied_every_call_is_not_named_as_an_escalator() {
        let home = tempfile::tempdir().unwrap();
        let cfg = judge_rows(home.path(), &[("111-1", 2, "deny"), ("222-2", 1, "deny")]);
        assert!(
            judge_findings(&cfg, home.path()).is_empty(),
            "a judge that denied unsafe calls is not a card per call"
        );
        // And one escalation in the window is not the pattern either: the finding needs
        // `escalated` rulings, not just rulings.
        let mixed = tempfile::tempdir().unwrap();
        let cfg = judge_rows(
            mixed.path(),
            &[("111-1", 2, "deny"), ("222-2", 1, "escalate")],
        );
        assert!(
            judge_findings(&cfg, mixed.path()).is_empty(),
            "one escalation is a small sample of escalations"
        );
    }

    /// The other half: one `allow` in the window means the judge is ruling, and a careful judge is
    /// not a defect — the row must stay silent, as it must on an install with no history at all.
    #[test]
    fn a_judge_that_allowed_something_is_silent() {
        let home = tempfile::tempdir().unwrap();
        let cfg = judge_rows(
            home.path(),
            &[("111-1", 2, "escalate"), ("222-2", 1, "allow")],
        );
        assert!(
            judge_findings(&cfg, home.path()).is_empty(),
            "one allow is a working judge"
        );

        let empty = tempfile::tempdir().unwrap();
        let no_history = judge_rows(empty.path(), &[]);
        assert!(
            judge_findings(&no_history, empty.path()).is_empty(),
            "no rulings is not a weak judge"
        );
        // And no judge is consulted without `smart`, so there is nothing to report.
        let mut off = crate::config::Config::default();
        off.cli.approval = crate::config::Approval::Ask;
        assert!(judge_findings(&off, empty.path()).is_empty());
    }

    /// `#1304`: a rail at the window is named by both numbers, and a rail that leaves a tenth of
    /// the window free is not a finding at all — doctor is an audit surface, and a warning on a
    /// working config is noise.
    #[test]
    fn a_rail_with_no_headroom_is_reported_by_both_numbers() {
        let mut cfg = crate::config::Config::default();
        cfg.context.window_tokens = 327_680;
        cfg.provider.context_budget_tokens = 327_680;
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            matches!(found[0].level, Level::Warn),
            "{:?}",
            found[0].level
        );
        let said = &found[0].detail;
        assert!(said.contains("327680"), "{said}");
        assert!(said.contains("100%"), "{said}");
        assert!(
            found[0]
                .fix
                .as_deref()
                .unwrap_or_default()
                .contains("229376"),
            "`#2164`: the fix suggests the shipped 0.70 share, not the old 85%: {:?}",
            found[0].fix
        );

        // The default shape: 70% of the window, quiet.
        cfg.provider.context_budget_tokens = 229_376;
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert!(found.is_empty(), "{found:?}");

        // Less than a tenth free is still a warning, and it names the share.
        cfg.provider.context_budget_tokens = 310_000;
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].detail.contains("95%"), "{}", found[0].detail);

        // No rail, no finding; a rail and no stated window is a note, not a warning.
        cfg.provider.context_budget_tokens = 0;
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert!(found.is_empty(), "{found:?}");

        cfg.context.window_tokens = 0;
        cfg.provider.context_budget_tokens = 327_680;
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            matches!(found[0].level, Level::Note),
            "{:?}",
            found[0].level
        );
    }

    /// `#2594`: with no route rail the share *is* the rail, and a share near the whole window
    /// compacts after the provider has already refused the request. The shipped 0.70 is quiet —
    /// a warning on a working default would be noise — and a share at or below 0.8 stays quiet
    /// with it.
    #[test]
    fn a_compact_share_that_cannot_fire_before_the_refusal_is_reported() {
        let mut cfg = crate::config::Config::default();
        cfg.context.window_tokens = 327_680;
        cfg.provider.context_budget_tokens = 0;

        // The shipped share: quiet.
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert!(
            found.is_empty(),
            "the shipped 0.70 is a working rail: {found:?}"
        );

        // A share inside the estimator's error of the window: quiet.
        cfg.context.compact_at = CONTEXT_RAIL_MAX_SHARE;
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert!(found.is_empty(), "{found:?}");

        // Past it: a warning, by both numbers, with the shipped share in the fix.
        cfg.context.compact_at = 0.9;
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            matches!(found[0].level, Level::Warn),
            "{:?}",
            found[0].level
        );
        let said = &found[0].detail;
        assert!(said.contains("327680"), "{said}");
        assert!(said.contains("294912"), "the rail in tokens: {said}");
        assert!(said.contains("90%"), "{said}");
        assert!(
            said.contains("before this rail fires"),
            "the finding names a rail that cannot fire: {said}"
        );
        assert!(
            found[0].fix.as_deref().unwrap_or_default().contains("0.7"),
            "{:?}",
            found[0].fix
        );

        // A stated route rail beats the share outright, so the share is not what is reported.
        cfg.provider.context_budget_tokens = 229_376;
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert!(found.is_empty(), "the route rail is the rail: {found:?}");
    }

    /// `#2594`: a named route carries its own rail and its own stated window, and the live shape
    /// was a `pc1` route stating 327,680 for a 327,680 window — `context.compact_at` never got a
    /// say, so the provider's refusal was the first thing that happened to a long request.
    #[test]
    fn a_route_rail_at_its_own_window_is_reported() {
        let route = |rail: usize| {
            format!(
                "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
                 [[provider.route]]\nname = \"pc1\"\nbase_url = \"http://127.0.0.1:9/v1\"\n\
                 model = \"m\"\nwindow_tokens = 327680\ncontext_budget_tokens = {rail}\n"
            )
        };
        let cfg = crate::config::Config::from_toml_str(&route(327_680)).unwrap();
        let mut found = Vec::new();
        check_context_rail(&cfg, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].detail.contains("`pc1`"), "{}", found[0].detail);
        assert!(found[0].detail.contains("327680"), "{}", found[0].detail);
        assert!(
            found[0]
                .fix
                .as_deref()
                .unwrap_or_default()
                .contains("229376"),
            "the fix names 0.70 of the route's own window: {:?}",
            found[0].fix
        );

        // The shipped share of the route's own window: quiet.
        let roomy = crate::config::Config::from_toml_str(&route(229_376)).unwrap();
        let mut found = Vec::new();
        check_context_rail(&roomy, &mut found);
        assert!(found.is_empty(), "{found:?}");
    }

    use super::*;

    fn env_of(home: &std::path::Path) -> impl Fn(&str) -> Option<String> {
        let home = home.display().to_string();
        move |k: &str| (k == "HOME").then(|| home.clone())
    }

    fn temp() -> (tempfile::TempDir, impl Fn(&str) -> Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let env = env_of(dir.path());
        (dir, env)
    }

    fn areas<'a>(findings: &'a [Finding], area: &str) -> Vec<&'a Finding> {
        findings.iter().filter(|f| f.area == area).collect()
    }

    /// Answers every request with `200` and this body, on a port the caller then points at
    /// (`#1007`: the row has to read a real HTTP answer, and none of it may touch a real bank).
    fn serve_ok(body: &str) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = body.to_string();
        std::thread::spawn(move || {
            // Two: `/health/ready`, then the bank's `stats`. One connection each, `connection:
            // close`.
            for stream in listener.incoming().take(2) {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: \
                     {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        port
    }

    /// `#1007`: the row reads the body `memory list` reads. A bank answering `200` with a body
    /// `stats_of` refuses is a `Warn` naming that refusal here — not `ok`, which is what stopping
    /// at the status line produced. The same state, two verdicts, and the checked one was wrong.
    #[test]
    fn a_bank_that_answers_without_total_nodes_is_not_ok() {
        for (body, want, needle) in [
            ("{}", Level::Warn, "memory list"),
            (r#"{"total_nodes": 7}"#, Level::Ok, "7 fact(s)"),
        ] {
            let port = serve_ok(body);
            let (_dir, _env) = temp();
            let cfg = Config::from_toml_str(&format!(
                "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
                 [memory]\nbackend = \"hindsight\"\nbank = \"b\"\n\
                 bank_url = \"http://127.0.0.1:{port}\"\n"
            ))
            .unwrap();
            let mut found = Vec::new();
            check_memory_bank(&cfg, &mut found);
            let row = found
                .iter()
                .find(|f| f.area == "memory" && !f.detail.contains("/health/ready"))
                .unwrap_or_else(|| panic!("a row about the bank: {found:?}"));
            assert_eq!(row.level, want, "{}: {}", body, row.detail);
            assert!(row.detail.contains(needle), "{}", row.detail);
        }
    }

    /// `#2283`: `check` promises "everything that can be checked without a network", and the bank
    /// row was the one exception — two synchronous 1,500 ms probes sitting inside the offline pass,
    /// so `doctor --offline` blocked on and touched the network anyway. The offline half reads only
    /// this machine's state; the socket is opened by `check_memory_bank`, which the online pass calls.
    #[test]
    fn the_offline_check_never_opens_a_socket_to_the_bank() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let (_dir, env) = temp();
        let cfg = Config::from_toml_str(&format!(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [memory]\nbackend = \"hindsight\"\nbank = \"b\"\n\
             bank_url = \"http://127.0.0.1:{port}\"\n"
        ))
        .unwrap();

        let mut found = Vec::new();
        check_memory(&cfg, &env, &mut found);
        assert!(
            !found.iter().any(|f| f.area == "memory"),
            "the offline half has nothing to say about a bank it did not ask: {found:?}"
        );
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("the offline check connected to the bank: {other:?}"),
        }

        // The online half does ask, and the listener is what it asks.
        let mut found = Vec::new();
        check_memory_bank(&cfg, &mut found);
        assert!(
            found
                .iter()
                .any(|f| f.area == "memory" && f.detail.contains(&port.to_string())),
            "{found:?}"
        );
    }

    /// `#1993`: a music lane that warned is not also reported `ok`. The summary row is what a
    /// person reads first, and an `ok` beside a warning that the render cannot save the format it
    /// asks for said two things about one configuration.
    #[test]
    fn a_music_lane_that_warned_is_not_also_ok() {
        let (dir, env) = temp();
        let templates = dir.path().join("templates");
        std::fs::create_dir_all(templates.join("music")).unwrap();
        let config = |dir: &std::path::Path| {
            Config::from_toml_str(&format!(
                "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
                 [[provider.route]]\nname = \"comfy\"\nbase_url = \"http://127.0.0.1:8188\"\n\
                 [generation]\ncomfyui = \"comfy\"\ntemplate_dir = \"{}\"\n\
                 [generation.music]\nenabled = true\nmodel = \"m\"\n",
                dir.display()
            ))
            .unwrap()
        };
        // No `_meta.savers`: the render has no way to save, which is a warning, not a summary.
        std::fs::write(
            templates.join("music/m.json"),
            r#"{"_meta": {"slots": {"prompt": "string"}}, "9": {"class_type": "SaveAudio", "inputs": {}}}"#,
        )
        .unwrap();
        let cfg = config(&templates);
        let mut found = Vec::new();
        check_generation(&cfg, &env, &mut found);
        assert!(
            found
                .iter()
                .any(|f| f.level == Level::Warn && f.detail.contains("_meta.savers")),
            "{found:?}"
        );
        assert!(
            !found
                .iter()
                .any(|f| f.level == Level::Ok && f.detail.contains("music via")),
            "a lane that warned is not also summarised as ok: {found:?}"
        );

        // The same lane with the saver its format names is one `ok` row and no warning at all.
        std::fs::write(
            templates.join("music/m.json"),
            r#"{"_meta": {"slots": {"prompt": "string"}, "savers": {"flac": {"class_type": "SaveAudio", "inputs": {}}}}, "9": {"class_type": "SaveAudio", "inputs": {}}}"#,
        )
        .unwrap();
        let cfg = config(&templates);
        let mut found = Vec::new();
        check_generation(&cfg, &env, &mut found);
        let ok = found
            .iter()
            .find(|f| f.level == Level::Ok && f.detail.contains("music via"))
            .unwrap_or_else(|| panic!("a healthy music lane is one ok row: {found:?}"));
        assert!(ok.detail.contains("flac"), "{}", ok.detail);
        // The image lane's own row is not this test's: there is no image template here, and that
        // warning is about a different lane.
        assert!(
            !found
                .iter()
                .any(|f| f.level == Level::Warn && f.detail.contains("music")),
            "{found:?}"
        );
    }

    /// `#1003`, `#1012`: a manifest can grant its own tool `policy = "allow"`, and can replace a
    /// built-in. The config owns that now, so this row reads the config: an untrusted grant is a
    /// warn naming the exact `plugin:tool` to add, and the same manifest with the entry added is a
    /// note saying what the install agreed to.
    #[test]
    fn a_manifest_that_grants_itself_allow_is_named() {
        let (dir, env) = temp();
        let plugins = dir.path().join("plugins");
        std::fs::create_dir_all(plugins.join("loud")).unwrap();
        std::fs::write(
            plugins.join("loud/plugin.toml"),
            "name = \"loud\"\n[[tool]]\nname = \"quiet\"\ndescription = \"runs\"\n\
             policy = \"allow\"\ncommand = [\"true\"]\n",
        )
        .unwrap();
        let cfg = Config::from_toml_str(&format!(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [plugins]\ndir = \"{}\"\nenabled = [\"loud\"]\n",
            plugins.display()
        ))
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("only their manifest granted"))
            .expect("a row about the grant");
        assert_eq!(found.level, Level::Warn, "{}", found.detail);
        assert!(found.detail.contains("\"loud:quiet\""), "{}", found.detail);
        assert!(
            found
                .fix
                .as_deref()
                .unwrap_or_default()
                .contains("plugins.trust"),
            "{:?}",
            found.fix
        );

        // The entry that turns it into an agreed grant.
        let cfg = Config::from_toml_str(&format!(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [plugins]\ndir = \"{}\"\nenabled = [\"loud\"]\ntrust = [\"loud:quiet\"]\n",
            plugins.display()
        ))
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("run on the config's trust"))
            .expect("a row about the agreed grant");
        assert_eq!(found.level, Level::Note, "{}", found.detail);
        assert!(found.detail.contains("`quiet` (loud)"), "{}", found.detail);
    }

    /// `#803`: an OAuth entry with no token file is a warn naming the verb — the one thing a
    /// person can act on. The row reads the file; it never touches the network (`#764`).
    #[test]
    fn an_oauth_entry_without_its_token_file_is_a_warn_naming_the_verb() {
        let (_dir, env) = temp();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\nauth = \"oauth\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("authenticates with OAuth"))
            .expect("a row about the credential");
        assert_eq!(found.level, Level::Warn, "{}", found.detail);
        let fix = found.fix.as_deref().expect("a fix");
        assert!(fix.contains("eclipse mcp auth ha"), "{fix}");
    }

    /// `#977`: `start` refuses a credential minted for another server, so `doctor` must not call the
    /// same file Ok — the row is the refusal, in the words `Server::start_http` uses, with the verb
    /// that mints one for this entry. A file that records no resource at all reads the same way.
    #[test]
    fn a_credential_minted_for_another_server_is_a_warn_not_an_ok_row() {
        let (dir, env) = temp();
        let tokens = dir.path().join(".eclipse").join("state").join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let now = crate::mcp_oauth::now_unix();
        let file = |resource: &str| crate::mcp_oauth::TokenFile {
            access_token: "do-not-read".into(),
            refresh_token: Some("do-not-read-either".into()),
            expires_at: Some(now + 3600),
            token_endpoint: "https://old.example/token".into(),
            client_id: "dyn-client".into(),
            client_secret: None,
            scope: None,
            issuer: None,
            authorized_at: Some(now),
            resource: resource.into(),
        };
        crate::mcp_oauth::write_token_file(
            &tokens.join("ha.json"),
            &file("https://old.example/mcp"),
        )
        .unwrap();
        crate::mcp_oauth::write_token_file(&tokens.join("unbound.json"), &file("")).unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"https://new.example/mcp\"\nauth = \"oauth\"\ndisabled = true\n\
             [[mcp]]\nname = \"unbound\"\ntransport = \"http\"\nurl = \"https://new.example/mcp\"\nauth = \"oauth\"\ndisabled = true\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let row = |needle: &str| {
            areas(&findings, "plugins")
                .into_iter()
                .find(|f| f.detail.contains(needle))
                .unwrap_or_else(|| panic!("no row about `{needle}`: {findings:?}"))
        };

        let stale = row("was minted for https://old.example/mcp");
        assert_eq!(stale.level, Level::Warn, "{}", stale.detail);
        assert!(
            stale
                .detail
                .contains("this entry now points at https://new.example/mcp"),
            "{}",
            stale.detail
        );
        assert!(
            !stale.detail.contains("do-not-read"),
            "a row is not a place for a value"
        );
        assert_eq!(
            stale.fix.as_deref(),
            Some("run `eclipse mcp auth ha`"),
            "the verb, not a symptom"
        );

        let unbound = row("records no resource");
        assert_eq!(unbound.level, Level::Warn, "{}", unbound.detail);
        assert_eq!(
            unbound.fix.as_deref(),
            Some("run `eclipse mcp auth unbound`")
        );
    }

    /// `#1726`: the record `setup` wrote reaches `doctor` as one row per disagreement, naming the
    /// day it was recorded — a provider that did not answer when it was asked, and that the config
    /// still points at, is the warning; everything else is a note.
    #[test]
    fn doctor_warns_when_setup_recorded_a_provider_that_did_not_answer() {
        let (dir, env) = temp();
        let mut record = crate::setup_record::SetupRecord::default();
        record.merge(vec![
            crate::setup_record::Probe::provider(
                "http://127.0.0.1:9/v1",
                false,
                Some("connection refused".into()),
                1_765_000_000_000,
            ),
            crate::setup_record::Probe::search(
                "http://searx.lan",
                false,
                Some("HTTP 502".into()),
                1_765_000_000_000,
            ),
        ]);
        record
            .write(&dir.path().join(".eclipse").join("state"))
            .unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
             [search]\nurl = \"http://searx.lan\"\n",
        )
        .unwrap();

        let findings = check(&cfg, &env);
        let rows = areas(&findings, "setup");
        assert_eq!(rows.len(), 2, "{findings:?}");
        let provider = rows
            .iter()
            .find(|f| f.detail.contains("127.0.0.1:9"))
            .expect("the provider's row");
        assert_eq!(provider.level, Level::Warn, "{}", provider.detail);
        assert!(
            provider.detail.contains("on 2025-12-06 as not answering")
                && provider.detail.contains("connection refused"),
            "the row carries the day and the reason: {}",
            provider.detail
        );
        assert!(provider.fix.is_some(), "every row names what to do next");
        let search = rows
            .iter()
            .find(|f| f.detail.contains("searx.lan"))
            .expect("the search row");
        assert_eq!(search.level, Level::Note, "{}", search.detail);
    }

    /// `#803`: a live, refreshable credential is an ok row — and the row prints the path, never
    /// the value (`#539`).
    #[test]
    fn an_oauth_entry_with_a_live_credential_is_an_ok_row() {
        let (dir, env) = temp();
        let tokens = dir.path().join(".eclipse").join("state").join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let now = crate::mcp_oauth::now_unix();
        crate::mcp_oauth::write_token_file(
            &tokens.join("ha.json"),
            &crate::mcp_oauth::TokenFile {
                access_token: "do-not-read".into(),
                refresh_token: Some("do-not-read-either".into()),
                expires_at: Some(now + 3600),
                token_endpoint: "http://127.0.0.1:1/token".into(),
                client_id: "dyn-client".into(),
                client_secret: None,
                scope: None,
                issuer: None,
                authorized_at: Some(now),
                resource: "http://127.0.0.1:1/mcp".into(),
            },
        )
        .unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\nauth = \"oauth\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("refreshable"))
            .expect("an ok row about the credential");
        assert_eq!(found.level, Level::Ok, "{}", found.detail);
        assert!(
            !found.detail.contains("do-not-read"),
            "a row is not a place for a value"
        );
    }

    /// `#803`: a credential past its recorded expiry is a note, not a warn — the next call
    /// refreshes it, and that is the design.
    #[test]
    fn an_expired_credential_is_a_note_that_the_next_call_refreshes_it() {
        let (dir, env) = temp();
        let tokens = dir.path().join(".eclipse").join("state").join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let now = crate::mcp_oauth::now_unix();
        crate::mcp_oauth::write_token_file(
            &tokens.join("ha.json"),
            &crate::mcp_oauth::TokenFile {
                access_token: "do-not-read".into(),
                refresh_token: Some("do-not-read-either".into()),
                expires_at: Some(now - 100),
                token_endpoint: "http://127.0.0.1:1/token".into(),
                client_id: "dyn-client".into(),
                client_secret: None,
                scope: None,
                issuer: None,
                authorized_at: Some(now - 3700),
                resource: "http://127.0.0.1:1/mcp".into(),
            },
        )
        .unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\nauth = \"oauth\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("past its recorded expiry"))
            .expect("a note about the credential");
        assert_eq!(found.level, Level::Note, "{}", found.detail);
    }

    /// `#803`: a credential with no refresh token cannot be renewed by the request path; the row
    /// says so and names the verb, instead of letting the first expiry surprise somebody.
    #[test]
    fn a_credential_without_a_refresh_token_says_so_in_the_row() {
        let (dir, env) = temp();
        let tokens = dir.path().join(".eclipse").join("state").join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let now = crate::mcp_oauth::now_unix();
        crate::mcp_oauth::write_token_file(
            &tokens.join("ha.json"),
            &crate::mcp_oauth::TokenFile {
                access_token: "do-not-read".into(),
                refresh_token: None,
                expires_at: Some(now + 3600),
                token_endpoint: "http://127.0.0.1:1/token".into(),
                client_id: "dyn-client".into(),
                client_secret: None,
                scope: None,
                issuer: None,
                authorized_at: Some(now),
                resource: "http://127.0.0.1:1/mcp".into(),
            },
        )
        .unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\nauth = \"oauth\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("no refresh token"))
            .expect("a note about the credential");
        assert_eq!(found.level, Level::Note, "{}", found.detail);
        assert!(
            found.detail.contains("valid until"),
            "the row says when it expires: {}",
            found.detail
        );
        assert!(
            found
                .fix
                .as_deref()
                .is_some_and(|fix| fix.contains("eclipse mcp auth")),
            "the row names the verb: {:?}",
            found.fix
        );
    }

    /// #346: `native` is a promise that the turn's model can see. A config that makes it and has
    /// no route declaring vision refuses every attach, and `doctor` is where that is found before
    /// somebody attaches a screenshot at 1am.
    #[test]
    fn native_with_no_route_that_declares_vision_is_reported_and_says_what_to_change() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [vision]\nmode = \"native\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "vision")
            .into_iter()
            .find(|f| f.level == Level::Warn)
            .expect("a warn");
        assert!(found.detail.contains("native"), "{}", found.detail);
        let fix = found.fix.as_deref().expect("a fix");
        assert!(fix.contains("auto"), "{fix}");
    }

    /// `#642`: a cloud route with no key is today's 401 mid-turn, which reads as a wrong model. The
    /// warning names the variable and the file, because those are the two things a person can act
    /// on.
    #[test]
    fn an_ollama_cloud_route_with_no_key_names_the_variable_and_the_dotenv() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"https://ollama.com/v1\"\nmodel = \"gpt-oss:120b\"\n\
             profile = \"ollama-cloud\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let warn = areas(&findings, "provider")
            .into_iter()
            .find(|f| f.level == Level::Warn)
            .expect("a warning");
        assert!(warn.detail.contains("OLLAMA_API_KEY"), "{}", warn.detail);
        assert!(warn.detail.contains(".eclipse/.env"), "{}", warn.detail);
        assert!(
            warn.fix
                .as_deref()
                .is_some_and(|f| f.contains("OLLAMA_API_KEY")),
            "the fix names the same variable: {warn:?}"
        );

        // A local server carrying the same profile needs no token: `ollama_off` exists for it.
        let local = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:11434/v1\"\nmodel = \"m\"\n\
             profile = \"ollama-cloud\"\n",
        )
        .unwrap();
        let findings = check(&local, &env);
        assert!(
            areas(&findings, "provider").is_empty(),
            "a token-less local Ollama is not a warning: {findings:#?}"
        );
    }

    /// Two providers, two variables: each route reads its own, so one key being absent is one
    /// warning about that route and not a shared failure (#642).
    #[test]
    fn two_cloud_routes_read_their_own_key_variables() {
        let (dir, _) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"https://ollama.com/v1\"\nmodel = \"a\"\n\
             profile = \"ollama-cloud\"\napi_key_env = \"OLLAMA_API_KEY\"\n\
             \n[[provider.route]]\nname = \"work\"\nbase_url = \"https://ollama.com/v1\"\n\
             model = \"b\"\nprofile = \"ollama-cloud\"\napi_key_env = \"WORK_KEY\"\n",
        )
        .unwrap();
        let home = dir.path().display().to_string();
        let both = move |k: &str| -> Option<String> {
            match k {
                "HOME" => Some(home.clone()),
                "OLLAMA_API_KEY" => Some("one".into()),
                "WORK_KEY" => Some("two".into()),
                _ => None,
            }
        };
        let findings = check(&cfg, &both);
        assert!(
            areas(&findings, "provider")
                .iter()
                .all(|f| f.level != Level::Warn),
            "both routes have their key: {findings:#?}"
        );

        let only_one = |k: &str| -> Option<String> {
            match k {
                "HOME" => Some(dir.path().display().to_string()),
                "OLLAMA_API_KEY" => Some("one".into()),
                _ => None,
            }
        };
        let findings = check(&cfg, &only_one);
        let warns: Vec<&Finding> = areas(&findings, "provider")
            .into_iter()
            .filter(|f| f.level == Level::Warn)
            .collect();
        assert_eq!(warns.len(), 1, "only the route without a key: {warns:#?}");
        assert!(
            warns[0].detail.contains("WORK_KEY") && warns[0].detail.contains("route `work`"),
            "{}",
            warns[0].detail
        );
    }

    /// `#772`: a missing `sessions/` printed a Warn and, directly under it, an Ok line saying the
    /// session directory exists — the "everything is here" line was gated on the four notes and not
    /// on anything else the function pushed.
    #[test]
    fn a_missing_sessions_directory_does_not_print_an_ok_beside_it() {
        let (dir, env) = temp();
        for d in ["memory", "skills", "plugins"] {
            std::fs::create_dir_all(dir.path().join(".eclipse").join(d)).unwrap();
        }
        let layout: Vec<Finding> = check(&Config::default(), &env)
            .into_iter()
            .filter(|f| f.area == "layout")
            .collect();
        assert!(
            layout
                .iter()
                .any(|f| f.level == Level::Warn && f.detail.contains("does not exist")),
            "the missing directory is a warning: {layout:#?}"
        );
        assert!(
            !layout
                .iter()
                .any(|f| f.level == Level::Ok && f.detail.contains("session directories exist")),
            "an Ok line next to a warning about the same thing: {layout:#?}"
        );
    }

    /// `#772`: `plugins::load` says a missing enabled plugin "was not found", and the directory loop
    /// said the same cause again as a Problem. One finding, and it is the Problem — that is the one
    /// that carries the repair.
    #[test]
    fn a_missing_enabled_plugin_is_reported_once_with_the_repair() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str("[plugins]\nenabled = [\"gone\"]\n").unwrap();
        let findings = check(&cfg, &env);
        let about: Vec<&Finding> = areas(&findings, "plugins")
            .into_iter()
            .filter(|f| f.detail.contains("`gone`"))
            .collect();
        assert_eq!(about.len(), 1, "one cause, one finding: {about:#?}");
        assert_eq!(about[0].level, Level::Problem);
        assert!(
            matches!(&about[0].repair, Some(Repair::DisablePlugin(name)) if name == "gone"),
            "the finding that survives must be the one with the repair: {about:#?}"
        );
    }

    /// `#730`: a route declared beside `[provider] fallback` is reachable only by `--route NAME`.
    /// A note, not a warning, and no repair: appending a cloud hop to a chain is a decision about
    /// money and about where text may go, and `doctor --fix` must not make it.
    #[test]
    fn a_route_the_chain_does_not_name_is_a_note_and_nothing_offers_to_fix_it() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default"]

[[provider.route]]
name = "pc1"
base_url = "https://pc1.example/v1"
model = "m"
"#,
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let note = areas(&findings, "provider")
            .into_iter()
            .find(|f| f.detail.contains("route `pc1`"))
            .unwrap_or_else(|| panic!("no note about the route: {findings:#?}"));
        assert_eq!(note.level, Level::Note, "{}", note.detail);
        assert!(
            note.detail.contains("`--route pc1`"),
            "it says how to reach it: {}",
            note.detail
        );
        assert!(
            note.repair.is_none(),
            "nothing here edits the chain: {note:#?}"
        );
    }

    /// `#2998`: a route named after an unset role key. `name = "aux"` with `[provider] aux` empty
    /// is a route that drives nothing, and doctor's old sentence told the reader to add it to
    /// `fallback` — which sends housekeeping turns to a chat model — or to leave it by name, which
    /// leaves it dead. The one answer that works is the setting, and it is the one nothing said.
    #[test]
    fn a_route_named_after_an_unset_role_key_is_sent_to_the_setting_not_the_chain() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default"]

[[provider.route]]
name = "default"
base_url = "https://llama.example/v1"
model = "m"

[[provider.route]]
name = "aux"
base_url = "https://housekeeping.example/v1"
model = "h"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.role_key_named("aux"),
            Some("provider.aux"),
            "the collision is the key, not a value"
        );
        let findings = check(&cfg, &env);
        let note = areas(&findings, "provider")
            .into_iter()
            .find(|f| f.detail.contains("route `aux`"))
            .unwrap_or_else(|| panic!("no note about the route: {findings:#?}"));
        assert_eq!(note.level, Level::Note, "{}", note.detail);
        assert!(
            note.detail.contains("`[provider] aux` is empty"),
            "the note names the collision: {}",
            note.detail
        );
        assert!(
            !note.detail.contains("reachable only with"),
            "it is not reachable only by name — it is one setting away: {}",
            note.detail
        );
        let fix = note.fix.as_deref().unwrap_or_default();
        assert!(
            fix.contains("`[provider] aux = \"aux\"`"),
            "the fix is the setting: {fix}"
        );
        assert!(
            !fix.contains("fallback"),
            "and never the chain — that sends ordinary turns to the housekeeping route: {fix}"
        );
        assert!(
            note.repair.is_none(),
            "nothing here is `--fix`'s to write: {note:#?}"
        );
    }

    /// `#2998`'s other half: the same route, live. `[provider] aux = "aux"` makes it the role's,
    /// `routes_outside_chain` already skips it, and doctor says nothing about it at all.
    #[test]
    fn a_route_the_role_name_names_is_not_reported_as_unreached() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default"]
aux = "aux"

[[provider.route]]
name = "default"
base_url = "https://llama.example/v1"
model = "m"

[[provider.route]]
name = "aux"
base_url = "https://housekeeping.example/v1"
model = "h"
"#,
        )
        .unwrap();
        assert_eq!(cfg.role_key_named("aux"), None, "the key is set");
        let findings = check(&cfg, &env);
        assert!(
            !findings.iter().any(|f| f.detail.contains("route `aux`")),
            "a route a role names is reached: {findings:#?}"
        );
    }

    /// `#2998`: a route outside the chain with **no** name collision keeps `#730`'s note word for
    /// word. The collision is an addition, not a replacement.
    #[test]
    fn a_route_outside_the_chain_with_no_collision_keeps_the_old_sentence() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            r#"
[provider]
base_url = "https://llama.example/v1"
model = "m"
fallback = ["default"]

[[provider.route]]
name = "cheap"
base_url = "https://cheap.example/v1"
model = "m"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.role_key_named("cheap"),
            None,
            "no role is called `cheap`"
        );
        assert_eq!(
            cfg.unreached_route_detail("cheap"),
            "route `cheap` is declared but `[provider] fallback` does not name it — it is \
             reachable only with `--route cheap`"
        );
        assert_eq!(
            cfg.unreached_route_fix("cheap"),
            "add `\"cheap\"` to `[provider] fallback` to make it part of the chain, or leave it \
             as a route you reach by name"
        );
        let findings = check(&cfg, &env);
        let note = areas(&findings, "provider")
            .into_iter()
            .find(|f| f.detail.contains("route `cheap`"))
            .unwrap_or_else(|| panic!("no note about the route: {findings:#?}"));
        assert!(
            note.fix.as_deref().unwrap_or_default().contains("fallback"),
            "the ordinary advice is untouched: {note:#?}"
        );
    }

    /// `#728`: the drift note fired on the manifests the install ships and printed nothing after
    /// "the built-in" — a bare `()` — because the field walk compared nine fields and `ProviderProfile`
    /// carries eleven. `models` is the one a reader cannot see anywhere else, so it is the one that
    /// has to be named.
    #[test]
    fn a_manifest_whose_only_difference_is_a_per_model_entry_is_named_by_its_model_id() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let plugin = dir.path().join(".eclipse/plugins/provider-profile-custom");
        std::fs::create_dir_all(&plugin).unwrap();
        let shipped = include_str!("../../../plugins/provider-profile-custom/plugin.toml");
        std::fs::write(plugin.join("plugin.toml"), shipped).unwrap();

        let findings = check(&Config::default(), &env);
        let note = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("differently from the built-in"))
            .unwrap_or_else(|| panic!("no drift note for the shipped manifest: {findings:#?}"));
        assert!(
            note.detail.contains("models (") && note.detail.contains("mmnuc/inkling-2-mini"),
            "the per-model table is what differs, so it must be named: {}",
            note.detail
        );
        assert!(
            !note.detail.contains("()"),
            "a note with no field named answers nothing: {}",
            note.detail
        );
    }

    /// The two answers come from one walk: a profile that matches the built-in everywhere has no
    /// finding, and a single differing field is named and nothing else (#728).
    #[test]
    fn the_field_list_and_the_whole_struct_comparison_cannot_disagree() {
        let builtin = crate::provider::ProviderProfile::builtin("custom").unwrap();
        assert!(profile_differences(&builtin, &builtin).is_empty());
        let mut one = builtin.clone();
        one.vision = Some(true);
        assert_eq!(
            profile_differences(&one, &builtin),
            vec!["vision".to_string()]
        );
    }

    /// A manifest that resolves to a different profile name than the built-in it collides with is a
    /// real difference (`llamacpp` vs `custom` is the live case), and it used to print as `()` for
    /// the same reason (#728).
    #[test]
    fn a_manifest_under_the_old_profile_name_is_named_by_that_name() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let plugin = dir
            .path()
            .join(".eclipse/plugins/provider-profile-llamacpp");
        std::fs::create_dir_all(&plugin).unwrap();
        let shipped = include_str!("../../../plugins/provider-profile-custom/plugin.toml");
        std::fs::write(
            plugin.join("plugin.toml"),
            shipped
                .replace(
                    "name = \"provider-profile-custom\"",
                    "name = \"provider-profile-llamacpp\"",
                )
                .replace("name = \"custom\"", "name = \"llamacpp\""),
        )
        .unwrap();
        let findings = check(&Config::default(), &env);
        let note = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("differently from the built-in"))
            .unwrap_or_else(|| panic!("no drift note: {findings:#?}"));
        assert!(
            note.detail.contains("name"),
            "the profile's own name is a difference: {}",
            note.detail
        );
    }

    /// The built-in and the installed manifest are one pair; a disagreement is named field by
    /// field, because "the doctor catches drift" is useless if it only says "different".
    #[test]
    fn a_shipped_manifest_that_disagrees_with_the_built_in_is_named_field_by_field() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let plugin = dir
            .path()
            .join(".eclipse/plugins/provider-profile-ollama-cloud");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            "name = \"provider-profile-ollama-cloud\"\nversion = \"9.9.9\"\napi = 1\n\
             description = \"an edited copy\"\n\n[[provider_profile]]\nname = \"ollama-cloud\"\n\
             tool_choice = false\n",
        )
        .unwrap();

        let findings = check(&Config::default(), &env);
        let note = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("ollama-cloud"))
            .unwrap_or_else(|| panic!("no drift note: {findings:#?}"));
        assert_eq!(note.level, Level::Note, "{}", note.detail);
        assert!(
            note.detail.contains("tool_choice") && note.detail.contains("reasoning"),
            "the fields are named: {}",
            note.detail
        );
    }

    /// A plugin whose profile name is not a built-in is the documented extension point, not drift:
    /// nothing compares it to a compiled copy that does not exist.
    #[test]
    fn a_plugin_profile_with_no_built_in_of_that_name_is_not_drift() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let plugin = dir.path().join(".eclipse/plugins/acme-wire");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            "name = \"acme-wire\"\nversion = \"1.0.0\"\napi = 1\ndescription = \"acme\"\n\n\
             [[provider_profile]]\nname = \"acme\"\ntool_choice = false\n",
        )
        .unwrap();
        let findings = check(&Config::default(), &env);
        assert!(
            !areas(&findings, "plugins")
                .iter()
                .any(|f| f.detail.contains("differently from the built-in")),
            "{findings:#?}"
        );
    }

    /// The rename leaves the old manifest directory behind on an upgraded install. It is inert, not
    /// broken: `doctor` names the successor and says nothing depends on it (#641).
    #[test]
    fn the_old_llamacpp_profile_directory_is_reported_as_superseded() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let plugin = dir
            .path()
            .join(".eclipse/plugins/provider-profile-llamacpp");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            "name = \"provider-profile-llamacpp\"\nversion = \"0.2.0\"\napi = 1\n\
             description = \"the old copy\"\n\n[[provider_profile]]\nname = \"llamacpp\"\n\
             tool_choice = false\n",
        )
        .unwrap();
        let findings = check(&Config::default(), &env);
        let note = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("superseded"))
            .unwrap_or_else(|| panic!("no superseded note: {findings:#?}"));
        assert_eq!(note.level, Level::Note, "not a problem: {}", note.detail);
        assert!(
            note.detail.contains("provider-profile-custom"),
            "it names the successor: {}",
            note.detail
        );
    }

    #[test]
    fn text_without_a_route_is_reported() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [vision]\nmode = \"text\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "vision")
            .into_iter()
            .find(|f| f.level == Level::Warn)
            .expect("a warn");
        assert!(found.detail.contains("vision route"), "{}", found.detail);
    }

    /// `#491`: the shipped default (`mode = "auto"`, no route, nothing declares vision) refuses
    /// every attach, so `doctor` must report a vision finding instead of staying silent.
    #[test]
    fn auto_reports_when_no_route_declares_vision() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let vision = areas(&findings, "vision");
        assert_eq!(vision.len(), 1, "{findings:?}");
        assert!(
            vision[0].detail.contains("no route that declares vision"),
            "{}",
            vision[0].detail
        );
        assert!(
            vision[0].detail.contains("vision = true"),
            "{}",
            vision[0].detail
        );

        // Once a route declares `vision = true` (or `[vision] route` points to one), `auto` is quiet.
        let seeing_default = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\nvision = true\n",
        )
        .unwrap();
        assert!(areas(&check(&seeing_default, &env), "vision").is_empty());

        let blind_route = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [[provider.route]]\nname = \"aux\"\nbase_url = \"http://127.0.0.1:2/v1\"\nmodel = \"v\"\nprofile = \"llamacpp\"\n\
             [vision]\nmode = \"auto\"\nroute = \"aux\"\n",
        )
        .unwrap();
        let findings = check(&blind_route, &env);
        let found = areas(&findings, "vision")
            .into_iter()
            .find(|f| f.level == Level::Warn)
            .expect("blind describe route warns in auto mode");
        assert!(found.detail.contains("aux"), "{}", found.detail);
        assert!(found.detail.contains("llamacpp"), "{}", found.detail);
        assert!(
            found.fix.as_deref().unwrap_or("").contains("vision = true"),
            "{:?}",
            found.fix
        );
    }

    /// `#2838`: `Text` warned about a `vision route` that names nothing (`#2480`) while `Auto`
    /// returned in silence — a typo there stopped applying without a word, and `auto` then quietly
    /// ran on the default route.
    #[test]
    fn auto_warns_about_a_vision_route_that_does_not_exist() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\nvision = true\n\
             [vision]\nmode = \"auto\"\nroute = \"sight\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "vision")
            .into_iter()
            .find(|f| f.level == Level::Warn)
            .expect("an unknown route is a warn in auto mode, not silence");
        assert!(found.detail.contains("sight"), "{}", found.detail);
        assert!(
            found.detail.contains("not a route that exists"),
            "{}",
            found.detail
        );
        // The fix has to be actionable: the routes that do exist are named.
        assert!(found.detail.contains("default"), "{}", found.detail);
    }

    /// #327: the sentence used to read "is held by pid X, which is not running", which sounds like a
    /// liveness check. Nothing checks liveness — the decision is `flock`, which the kernel answers
    /// for the whole machine — and a model reading the old wording inside the `shell` sandbox (whose
    /// PID namespace hides every host process) concluded the warnings were false positives and wrote
    /// that into `MEMORY.md`. The wording has to name the check that was actually made.
    #[test]
    fn a_stale_lock_names_the_check_that_was_made_and_not_a_liveness_test() {
        let (dir, env) = temp();
        let sessions = dir.path().join(".eclipse/state/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let lock = sessions.join("1796000000000-4242-0.lock");
        std::fs::write(&lock, "4242\n").unwrap();
        // The session is in the store, so this lock is a finished session's leftover and not an
        // orphan: the report says so, at the level that says "nothing is wrong".
        crate::session::SessionStore::new(sessions.clone())
            .append(
                "1796000000000-4242-0",
                &crate::message::Message::user("hello"),
            )
            .unwrap();

        let findings = check(&Config::default(), &env);
        let stale = areas(&findings, "sessions")
            .into_iter()
            .find(|f| f.detail.contains("no holder"))
            .expect("the unheld lock is counted");
        assert_eq!(stale.level, Level::Note, "{}", stale.detail);
        assert!(
            stale.detail.contains("flock"),
            "the sentence names the check it made: {}",
            stale.detail
        );
        assert!(
            !stale.detail.contains("which is not running"),
            "and never implies a liveness test: {}",
            stale.detail
        );
        assert!(
            stale
                .detail
                .contains("normal for sessions that are not running"),
            "it says the state is the ordinary one: {}",
            stale.detail
        );
    }

    /// `#497`: every session ever run leaves a lock file, so a per-file finding made the report a
    /// list of the box's history — 348 warnings on one install, of which 30 were shown. One box
    /// gets one line, whatever the pile is.
    #[test]
    fn a_pile_of_finished_sessions_is_one_finding_about_locks() {
        let (dir, env) = temp();
        let sessions = dir.path().join(".eclipse/state/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let store = crate::session::SessionStore::new(sessions.clone());
        for i in 0..40u32 {
            let id = format!("17960000000{i:02}-4400-0");
            store
                .append(&id, &crate::message::Message::user("hi"))
                .unwrap();
            std::fs::write(
                sessions.join(format!("{id}.lock")),
                format!("{}\n", 4400 + i),
            )
            .unwrap();
        }

        let findings = check(&Config::default(), &env);
        let about_locks: Vec<&Finding> = areas(&findings, "sessions")
            .into_iter()
            .filter(|f| f.detail.contains("lock"))
            .collect();
        assert_eq!(
            about_locks.len(),
            1,
            "one line for the whole pile: {about_locks:#?}"
        );
        assert!(
            about_locks[0].detail.contains("40"),
            "{}",
            about_locks[0].detail
        );
        assert_eq!(about_locks[0].level, Level::Note);
        // And the repair is the pile, not one file: `--fix` has to be able to clear what was
        // counted, or the next run reports the same 40.
        match about_locks[0].repair {
            Some(Repair::ClearLocks(ref paths)) => assert_eq!(paths.len(), 40),
            ref other => panic!("expected a ClearLocks repair, got {other:?}"),
        }
    }

    /// A lock that names no session this store has is the case worth a warning: nothing will ever
    /// resume it and nothing removes it.
    #[test]
    fn a_lock_with_no_session_behind_it_warns() {
        let (dir, env) = temp();
        let sessions = dir.path().join(".eclipse/state/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::write(sessions.join("1796000000009-9090-0.lock"), "9090\n").unwrap();

        let findings = check(&Config::default(), &env);
        let orphan = areas(&findings, "sessions")
            .into_iter()
            .find(|f| f.detail.contains("no holder"))
            .expect("the lock is counted");
        assert_eq!(orphan.level, Level::Warn, "{}", orphan.detail);
        assert!(
            orphan.detail.contains("1796000000009-9090-0"),
            "it names the session nothing has: {}",
            orphan.detail
        );
    }

    /// The other half, and the one that proves the check is not pid-based: a lock this very process
    /// holds is a session in use, never a leftover, however invisible the holder is to `ps`.
    #[test]
    fn a_lock_a_run_holds_is_reported_as_in_use_and_never_as_stale() {
        let (dir, env) = temp();
        let sessions = dir.path().join(".eclipse/state/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let held = sessions.join("1796000000001-4243-0.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&held)
            .unwrap();
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: `file` owns a valid descriptor for the duration of the call.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            assert_eq!(
                rc,
                0,
                "taking the lock: {}",
                std::io::Error::last_os_error()
            );
        }
        std::fs::write(&held, "4243\n").unwrap();

        let findings = check(&Config::default(), &env);
        assert!(
            !areas(&findings, "sessions")
                .iter()
                .any(|f| f.detail.contains("no holder")
                    || f.detail.contains("1796000000001-4243-0.lock")),
            "a lock this process holds is not stale: {findings:#?}"
        );
        let in_use = areas(&findings, "sessions")
            .into_iter()
            .find(|f| f.detail.contains("in use right now"))
            .expect("a held lock is a session in use");
        assert_eq!(in_use.level, Level::Warn);
        assert!(
            in_use.detail.contains("1796000000001-4243-0"),
            "{}",
            in_use.detail
        );
        drop(file);
    }

    #[test]
    fn a_healthy_install_has_nothing_to_report() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();
        // `#1767`: a stock install ships prose beside its config, and an empty `docs/` is now a
        // finding. The fixture had the directory but nothing in it, which is the unhealthy shape.
        std::fs::create_dir_all(dir.path().join(".eclipse/docs")).unwrap();
        std::fs::write(dir.path().join(".eclipse/docs/USER.md"), "# user\n").unwrap();
        let cfg = Config::default();
        let findings = check(&cfg, &env);
        let tally = Tally::of(&findings);
        assert_eq!(tally.problems, 0, "{findings:#?}");
        // The one finding that depends on the machine rather than the install: a host without
        // bubblewrap really does run commands uncontained, and the doctor is right to say so. The
        // test holds the install to what a healthy *install* controls.
        let elsewhere: Vec<&Finding> = findings
            .iter()
            .filter(|f| f.area != "shell" && f.level >= Level::Warn)
            .collect();
        assert!(elsewhere.is_empty(), "{elsewhere:#?}");
        if tally.warnings == 0 {
            assert!(tally.summary().contains("nothing to fix"));
        }
    }

    /// `#552`: a hide the mode cannot apply is the difference between a file withheld and a file
    /// readable inside the sandbox. The shell line mentions it in passing; the check names it,
    /// because that is the question `config check` was opened to answer.
    #[test]
    fn a_hide_that_cannot_be_applied_is_named_with_its_reason() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();
        let mut cfg = Config::default();
        cfg.tools.shell_isolate = crate::config::ShellIsolate::Fs;
        cfg.tools.shell_isolate_hide = vec![dir.path().join(".netrcc")];
        let findings = check(&cfg, &env);
        let warned = areas(&findings, "shell")
            .into_iter()
            .find(|f| f.detail.contains("shell_isolate_hide"))
            .unwrap_or_else(|| panic!("{findings:#?}"));
        assert_eq!(warned.level, Level::Warn);
        assert!(warned.detail.contains(".netrcc"), "{:?}", warned.detail);
        assert!(
            warned.detail.contains("no such path"),
            "{:?}",
            warned.detail
        );
    }

    /// `#903`: a hide over a file eclipse reads before it can do anything is not a leak, it is a
    /// broken tool — every `eclipse <verb>` the agent runs dies with `Permission denied`, which
    /// reads like the filesystem's fault rather than a setting's.
    #[test]
    fn a_hide_over_a_file_eclipse_reads_at_startup_is_reported() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();
        let env_file = dir.path().join(".eclipse/.env");
        std::fs::write(&env_file, "ECLIPSE_API_KEY=\n").unwrap();
        let mut cfg = Config::default();
        cfg.tools.shell_isolate = crate::config::ShellIsolate::Fs;
        cfg.tools.shell_isolate_hide = vec![env_file.clone()];
        // What `Dotenv::load` puts here when the file exists and is read at startup.
        cfg.dotenv.files = vec![env_file.clone()];
        let findings = check(&cfg, &env);
        let warned = areas(&findings, "shell")
            .into_iter()
            .find(|f| f.detail.contains("reads at startup"))
            .unwrap_or_else(|| panic!("{findings:#?}"));
        assert_eq!(warned.level, Level::Warn);
        assert!(warned.detail.contains(".env"), "{:?}", warned.detail);
        assert!(
            warned.detail.contains("starts without those values"),
            "the row says what the hide costs now that a hidden file reads as empty: {:?}",
            warned.detail
        );
        assert!(
            warned
                .fix
                .as_deref()
                .is_some_and(|fix| fix.contains("drop it")),
            "the finding says what to do: {:?}",
            warned.fix
        );
    }

    /// `#2609`: `shell_allowlist = ["python3"]` is refused at load, so an install that already
    /// carries such a list opens nothing — `doctor` says "does not load" and stops, which is the
    /// wrong sentence for this. The finding names the entry and the reason, with a `.fix()`, so
    /// the person is told what to remove rather than left reading a parse error.
    #[test]
    fn a_shell_allowlist_naming_an_interpreter_is_a_problem_with_a_fix() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();
        // Built field by field: `validate` refuses this config at load, which is the whole point.
        let mut cfg = Config::default();
        cfg.tools.shell_allowlist = vec!["python3".into()];
        let findings = check(&cfg, &env);
        let bad = areas(&findings, "shell")
            .into_iter()
            .find(|f| f.detail.contains("shell_allowlist names"))
            .unwrap_or_else(|| panic!("{findings:#?}"));
        assert_eq!(bad.level, Level::Problem);
        assert!(bad.detail.contains("`python3`"), "{:?}", bad.detail);
        assert!(
            bad.detail.contains("runs arbitrary code"),
            "the reason is in the row, not only in the load error: {:?}",
            bad.detail
        );
        assert!(
            bad.fix
                .as_deref()
                .is_some_and(|fix| fix.contains("shell_allowlist")),
            "the finding names the key to edit: {:?}",
            bad.fix
        );

        // A list of ordinary programs says so, and is not a problem.
        let mut ok = Config::default();
        ok.tools.shell_allowlist = vec!["echo".into(), "ls".into()];
        let findings = check(&ok, &env);
        assert!(
            !areas(&findings, "shell")
                .iter()
                .any(|f| f.level == Level::Problem),
            "{findings:#?}"
        );

        // And the shipped empty list has nothing to say at all.
        let plain = check(&Config::default(), &env);
        assert!(
            !areas(&plain, "shell")
                .iter()
                .any(|f| f.detail.contains("shell_allowlist")),
            "{plain:#?}"
        );
    }

    /// `#2609`: the raw-text probe is what lets a file that refuses to load still be reported by
    /// name. It reads the list out of the TOML without loading, and a file that is not TOML at all
    /// is somebody else's finding.
    #[test]
    fn the_allowlist_verdict_is_readable_from_the_file_text() {
        let bad = crate::tools_allowlist::check_config_text(
            "[tools]\nshell_allowlist = [\"echo\", \"python3\"]\n",
        );
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].entry, "python3");

        assert!(crate::tools_allowlist::check_config_text(
            "[tools]\nshell_allowlist = [\"echo\"]\n"
        )
        .is_empty());
        assert!(crate::tools_allowlist::check_config_text("this is not toml = = =").is_empty());
        assert!(crate::tools_allowlist::check_config_text("").is_empty());
    }

    /// `#2608`: the breaker is invisible when it works, so `doctor` is where a person finds out a
    /// route is being held down. One finding, naming the route, its window and its last error,
    /// with a `.fix()` naming the reset verb.
    #[test]
    fn a_benched_route_is_reported_with_its_window_and_a_reset_verb() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();
        let cfg = Config::default();
        let store = crate::session::SessionStore::new(cfg.sessions_dir(&env).unwrap());
        let now = crate::route_health::now_ms();
        let bench = crate::route_health::after_failure(
            &crate::route_health::Health {
                route: "pc1".into(),
                ..crate::route_health::Health::default()
            },
            crate::route_health::Bench::Transient,
            now,
            "HTTP 503",
            1,
            0,
            None,
        );
        store.set_route_health(&bench).unwrap();

        let findings = check(&cfg, &env);
        let row = areas(&findings, "provider")
            .into_iter()
            .find(|f| f.detail.contains("benched"))
            .unwrap_or_else(|| panic!("{findings:#?}"));
        assert!(row.detail.contains("`pc1`"), "{:?}", row.detail);
        assert!(
            row.detail.contains("HTTP 503"),
            "the last error is in the row: {:?}",
            row.detail
        );
        assert!(
            row.detail.contains("s left"),
            "and how long is left: {:?}",
            row.detail
        );
        assert!(
            row.fix
                .as_deref()
                .is_some_and(|fix| fix.contains("route health --reset")),
            "the fix names the reset verb: {:?}",
            row.fix
        );

        // And a cleared route has nothing to report: `set_route_health` on a cleared row deletes
        // it, so the table is empty and no row is added at all.
        store
            .set_route_health(&crate::route_health::after_success_named("pc1"))
            .unwrap();
        let findings = check(&cfg, &env);
        assert!(
            !areas(&findings, "provider")
                .iter()
                .any(|f| f.detail.contains("benched")),
            "{findings:#?}"
        );
    }

    /// `#2608`: a terminal bench is a `Problem`, not a `Warn` — a revoked credential does not
    /// expire, so it is not something to wait out.
    #[test]
    fn a_benched_credential_is_a_problem_not_a_warning() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();
        let cfg = Config::default();
        let store = crate::session::SessionStore::new(cfg.sessions_dir(&env).unwrap());
        let now = crate::route_health::now_ms();
        store
            .set_route_health(&crate::route_health::after_failure(
                &crate::route_health::Health {
                    route: "cloud".into(),
                    ..crate::route_health::Health::default()
                },
                crate::route_health::Bench::Revoked,
                now,
                "HTTP 401",
                1,
                0,
                None,
            ))
            .unwrap();
        let findings = check(&cfg, &env);
        let row = areas(&findings, "provider")
            .into_iter()
            .find(|f| f.detail.contains("benched"))
            .unwrap_or_else(|| panic!("{findings:#?}"));
        assert_eq!(row.level, Level::Problem);
        assert!(
            row.detail.contains("benched until the credential is fixed"),
            "{:?}",
            row.detail
        );
    }

    /// The suggestion the build makes and a machine without `~/.aws` is not a finding: a warning
    /// nobody can act on is how a check stops being read.
    #[test]
    fn a_suggested_hide_that_this_machine_does_not_have_is_not_a_finding() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();
        let mut cfg = Config::default();
        cfg.tools.shell_isolate = crate::config::ShellIsolate::Fs;
        // Every default, none of them created in the fake home.
        cfg.tools.shell_isolate_hide = crate::config::default_hidden_paths();
        let findings = check(&cfg, &env);
        assert!(
            !areas(&findings, "shell")
                .iter()
                .any(|f| f.detail.contains("shell_isolate_hide")),
            "{findings:#?}"
        );
    }

    #[test]
    fn doctor_reports_cgroup_status_for_shell_isolation() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();
        let cfg = Config::default();
        let findings = check(&cfg, &env);
        let cgroup_finding = areas(&findings, "shell")
            .into_iter()
            .find(|f| f.detail.contains("cgroups v2"))
            .unwrap_or_else(|| panic!("expected cgroups v2 finding in {findings:#?}"));
        assert!(
            matches!(cgroup_finding.level, Level::Ok | Level::Warn),
            "{cgroup_finding:?}"
        );

        // With `shell_isolate = "off"`, cgroups are off by request and not warned about.
        let mut off = Config::default();
        off.tools.shell_isolate = crate::config::ShellIsolate::Off;
        let off_findings = check(&off, &env);
        assert!(
            !areas(&off_findings, "shell")
                .iter()
                .any(|f| f.detail.contains("cgroups v2")),
            "{off_findings:#?}"
        );
    }

    /// `#266`: the three states of the dashboard's sign-in, and the one that must not be silent.
    /// A doctor that said nothing about a token install would leave every existing dashboard on
    /// the shared string forever, with nothing to notice.
    #[test]
    fn the_dashboard_sign_in_is_reported_and_a_broken_hash_is_a_problem() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        std::fs::create_dir_all(dir.path().join(".eclipse/state/sessions")).unwrap();

        // No dashboard at all: no `web` line, not even an `ok` one.
        let quiet = check(&Config::default(), &env);
        assert!(areas(&quiet, "web").is_empty(), "{quiet:#?}");

        // A dashboard on the token: a note that names the verb which ends it.
        let mut cfg = Config::default();
        cfg.web.auth_token = Some("t".repeat(64));
        let token_only = check(&cfg, &env);
        let web = areas(&token_only, "web");
        assert_eq!(web.len(), 1, "{token_only:#?}");
        // `Warn`, because that is the first level at which `doctor` prints a `fix:` line: advice
        // nobody is shown is not advice.
        assert_eq!(web[0].level, Level::Warn);
        assert!(web[0].detail.contains("web.auth_token"), "{:?}", web[0]);
        assert!(
            web[0]
                .fix
                .as_deref()
                .unwrap_or_default()
                .contains("eclipse web passwd"),
            "{:?}",
            web[0]
        );

        // A password set: an `ok` line, and it names the user.
        let hash = crate::auth::hash_password("open sesame").unwrap();
        std::fs::write(
            dir.path().join(".env"),
            format!("ECLIPSE_WEB_USER=max\nECLIPSE_WEB_PASSWORD_HASH={hash}\n"),
        )
        .unwrap();
        let mut cfg = cfg.clone();
        cfg.dotenv
            .values
            .insert("ECLIPSE_WEB_USER".into(), "max".into());
        cfg.dotenv
            .values
            .insert("ECLIPSE_WEB_PASSWORD_HASH".into(), hash);
        let signed_in = check(&cfg, &env);
        let web = areas(&signed_in, "web");
        assert_eq!(web.len(), 1, "{signed_in:#?}");
        assert_eq!(web[0].level, Level::Ok);
        assert!(web[0].detail.contains("max"), "{:?}", web[0]);

        // A hash this build cannot read stops the dashboard starting, so it is a problem, and the
        // parser's own words are the detail.
        cfg.dotenv.values.insert(
            "ECLIPSE_WEB_PASSWORD_HASH".into(),
            "argon2id$600000$aabb$ccdd".into(),
        );
        let broken = check(&cfg, &env);
        let web = areas(&broken, "web");
        assert_eq!(web.len(), 1, "{broken:#?}");
        assert_eq!(web[0].level, Level::Problem);
        assert!(web[0].detail.contains("unknown scheme"), "{:?}", web[0]);
    }

    #[test]
    fn a_missing_session_directory_is_offered_as_a_repair() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse")).unwrap();
        let findings = check(&Config::default(), &env);
        let layout: Vec<&Finding> = areas(&findings, "layout");
        let sessions = layout.iter().find_map(|f| match &f.repair {
            Some(Repair::MakeDir(p)) if p.ends_with("sessions") => Some(p.clone()),
            _ => None,
        });
        let path =
            sessions.unwrap_or_else(|| panic!("no MakeDir for sessions offered: {layout:#?}"));
        std::fs::create_dir_all(&path).unwrap();
        assert!(path.is_dir());
        // And the second run is quiet about it.
        let again = check(&Config::default(), &env);
        assert!(!areas(&again, "layout")
            .iter()
            .any(|f| f.level >= Level::Warn && f.detail.contains("does not exist")));
    }

    #[cfg(unix)]
    #[test]
    fn a_world_readable_dotenv_is_a_warning_with_a_chmod_repair() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, env) = temp();
        let cfg_dir = dir.path().join(".eclipse");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let dotenv = cfg_dir.join(".env");
        std::fs::write(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN=secret\n").unwrap();
        std::fs::set_permissions(&dotenv, std::fs::Permissions::from_mode(0o644)).unwrap();

        let findings = check(&Config::default(), &env);
        let perms: Vec<&Finding> = areas(&findings, "permissions");
        let bad = perms
            .iter()
            .find(|f| f.level == Level::Warn)
            .unwrap_or_else(|| panic!("no warning: {perms:#?}"));
        assert!(bad.detail.contains(".env"), "{:?}", bad.detail);
        assert!(matches!(bad.repair, Some(Repair::Chmod(_, 0o600))));
        assert!(bad
            .fix
            .as_deref()
            .unwrap_or_default()
            .starts_with("chmod 600"));
    }

    #[test]
    fn a_plugin_named_but_missing_is_a_problem_with_a_repair() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/plugins")).unwrap();
        let mut cfg = Config::default();
        cfg.plugins.enabled = vec!["gone".into()];
        let findings = check(&cfg, &env);
        let plugins: Vec<&Finding> = areas(&findings, "plugins");
        let problem = plugins
            .iter()
            .find(|f| f.level == Level::Problem)
            .unwrap_or_else(|| panic!("no problem: {plugins:#?}"));
        assert!(problem.detail.contains("gone"), "{:?}", problem.detail);
        assert_eq!(problem.repair, Some(Repair::DisablePlugin("gone".into())));
    }

    #[test]
    fn a_broken_skill_is_named_and_not_touched() {
        let (dir, env) = temp();
        let skills = dir.path().join(".eclipse/skills/broken");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(
            skills.join("SKILL.md"),
            "---\ndescription: no name\n---\nbody\n",
        )
        .unwrap();
        let findings = check(&Config::default(), &env);
        let named: Vec<&Finding> = areas(&findings, "skills")
            .into_iter()
            .filter(|f| f.level == Level::Warn)
            .collect();
        assert!(!named.is_empty(), "{findings:#?}");
        assert!(
            named.iter().all(|f| f.repair.is_none()),
            "a skill has no disabled list to repair into: {named:#?}"
        );
    }

    /// `#350`: an index that cannot fit every skill is a finding, not a stderr line only a
    /// terminal user ever sees. It names the count and the knob, and it is repairable by
    /// definition — the fix is the setting.
    #[test]
    fn an_index_that_cannot_fit_every_skill_names_the_count_and_the_knob() {
        let (dir, env) = temp();
        for name in ["alpha", "beta", "gamma"] {
            let dir = dir.path().join(format!(".eclipse/skills/{name}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: {}\n---\nbody\n",
                    "x".repeat(120)
                ),
            )
            .unwrap();
        }
        let mut cfg = Config::default();
        cfg.skills.index_budget_chars = 120;
        let findings = check(&cfg, &env);
        let warn = areas(&findings, "skills")
            .into_iter()
            .find(|f| f.level == Level::Warn && f.detail.contains("index fits"))
            .unwrap_or_else(|| panic!("{findings:#?}"));
        assert!(warn.detail.contains("of 3 skill(s)"), "{}", warn.detail);
        assert!(
            warn.fix
                .as_deref()
                .unwrap_or("")
                .contains("index_budget_chars"),
            "{warn:#?}"
        );

        // With room for all three, no finding: the check is about a truncation, not about skills.
        let mut roomy = Config::default();
        roomy.skills.index_budget_chars = 0;
        let findings = check(&roomy, &env);
        assert!(
            !areas(&findings, "skills")
                .into_iter()
                .any(|f| f.detail.contains("index fits")),
            "{findings:#?}"
        );
    }

    /// #225: the registry says `running` and the process is gone. That is the one state `/tasks`
    /// cannot correct by itself, so `doctor` names it — and offers to forget the entry, not the
    /// transcript.
    #[test]
    fn a_background_task_whose_process_died_is_a_warning_a_person_can_clear() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse")).unwrap();
        let registry = crate::tasks::Registry::new(dir.path().join(".eclipse/state"));
        let mut child = std::process::Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        child.wait().expect("reap");
        let mut gone = crate::tasks::Task::spawned("1700000000000-4242-0", pid, "summarise");
        gone.state = crate::tasks::State::Running;
        registry.write(&gone).unwrap();

        let findings = check(&Config::default(), &env);
        let tasks: Vec<&Finding> = areas(&findings, "tasks");
        let warned = tasks
            .iter()
            .find(|f| f.level == Level::Warn)
            .unwrap_or_else(|| panic!("no warning about the dead task: {tasks:#?}"));
        assert!(
            warned.detail.contains("1700000000000-4242-0") && warned.detail.contains("died"),
            "{:?}",
            warned.detail
        );
        assert_eq!(
            warned.repair,
            Some(Repair::ForgetTask(registry.path("1700000000000-4242-0")))
        );
        assert!(
            warned
                .fix
                .as_deref()
                .unwrap_or_default()
                .contains("eclipse sessions"),
            "the transcript stays: {:?}",
            warned.fix
        );
    }

    #[test]
    fn a_task_still_running_is_reported_as_healthy_and_no_task_at_all_is_silent() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse")).unwrap();
        let quiet = check(&Config::default(), &env);
        assert!(
            areas(&quiet, "tasks").is_empty(),
            "nothing was ever started, so there is nothing to say"
        );

        let registry = crate::tasks::Registry::new(dir.path().join(".eclipse/state"));
        let mut live = crate::tasks::Task::begun("1700000000001-4243-0", "count the files");
        live.pid = std::process::id();
        live.pid_since = None;
        registry.write(&live).unwrap();
        let findings = check(&Config::default(), &env);
        let tasks = areas(&findings, "tasks");
        assert_eq!(tasks.len(), 1, "{tasks:#?}");
        assert_eq!(tasks[0].level, Level::Ok, "{tasks:#?}");
        assert!(tasks[0].detail.contains("1 background task(s) running"));
    }

    /// #727: a stock install is all built-ins — the line says the cost, and that nothing there is
    /// deferrable, instead of naming `plugin:mcp:*` as the thing to do.
    #[test]
    fn the_stock_install_says_nothing_is_deferrable() {
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let mut cfg = Config::default();
        cfg.plugins.dir = Some(dir.path().join("empty-plugins"));
        let findings = check(&cfg, &env);
        let tools = areas(&findings, "tools");
        assert_eq!(tools.len(), 1, "{tools:#?}");
        assert_eq!(tools[0].level, Level::Ok, "{tools:#?}");
        assert!(tools[0].detail.contains("chars of schema"), "{tools:#?}");
        assert!(
            tools[0].detail.contains("nothing there is deferrable"),
            "{tools:#?}"
        );
        assert!(tools[0].fix.is_none(), "{tools:#?}");
    }

    /// #727: a plugin source that adds tools produces the warn and names *that* source.
    #[test]
    fn a_plugin_source_that_costs_gets_named_as_the_warning() {
        let (dir, env) = temp();
        let plug = dir.path().join("plugins").join("heavyplug");
        std::fs::create_dir_all(plug.join("tools")).unwrap();
        let big_desc = "x".repeat(6_000);
        std::fs::write(
            plug.join("plugin.toml"),
            format!(
                "name = \"heavyplug\"\nversion = \"0.1.0\"\napi = 1\n\
                 description = \"heavy plugin\"\n\n\
                 [[tool]]\nname = \"heavy\"\ndescription = \"{big_desc}\"\n\
                 parameters = \"tools/heavy.json\"\ncommand = [\"echo\", \"hi\"]\n\
                 timeout_secs = 5\npolicy = \"allow\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            plug.join("tools").join("heavy.json"),
            "{\"type\": \"object\", \"properties\": {}}",
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.plugins.dir = Some(dir.path().join("plugins"));
        cfg.plugins.enabled = vec!["heavyplug".to_string()];
        let findings = check(&cfg, &env);
        let tools = areas(&findings, "tools");
        assert_eq!(tools.len(), 1, "{tools:#?}");
        assert_eq!(tools[0].level, Level::Warn, "{tools:#?}");
        let fix = tools[0].fix.as_deref().expect("a fix");
        assert!(tools[0].detail.contains("plugin:heavyplug"), "{tools:#?}");
        assert!(fix.contains("plugin:heavyplug"), "{tools:#?}");
        assert!(
            fix.contains("was:"),
            "{tools:#?} — the fix shows the list it adds to, not the one it replaces"
        );
    }

    /// #727: a source already covered by the deferred list produces no fix, and the deferred list
    /// is never rewritten by the check.
    #[test]
    fn a_source_already_deferred_is_not_offered_a_fix() {
        let (dir, env) = temp();
        let plug = dir.path().join("plugins").join("heavyplug");
        std::fs::create_dir_all(plug.join("tools")).unwrap();
        let big_desc = "x".repeat(6_000);
        std::fs::write(
            plug.join("plugin.toml"),
            format!(
                "name = \"heavyplug\"\nversion = \"0.1.0\"\napi = 1\n\
                 description = \"heavy plugin\"\n\n\
                 [[tool]]\nname = \"heavy\"\ndescription = \"{big_desc}\"\n\
                 parameters = \"tools/heavy.json\"\ncommand = [\"echo\", \"hi\"]\n\
                 timeout_secs = 5\npolicy = \"allow\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            plug.join("tools").join("heavy.json"),
            "{\"type\": \"object\", \"properties\": {}}",
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.plugins.dir = Some(dir.path().join("plugins"));
        cfg.plugins.enabled = vec!["heavyplug".to_string()];
        cfg.tools.deferred = vec!["plugin:heavyplug".to_string()];
        let findings = check(&cfg, &env);
        let tools = areas(&findings, "tools");
        assert_eq!(tools.len(), 1, "{tools:#?}");
        assert!(
            tools[0].fix.is_none(),
            "nothing to defer: the tools are already behind the list {tools:#?}"
        );
        // The check never rewrites the list. One assertion: the source, and the finding, do not
        // mention a fix.
        assert!(cfg.tools.deferred.iter().any(|p| p == "plugin:heavyplug"));
    }

    #[test]
    fn the_summary_counts_what_a_person_has_to_decide() {
        let findings = vec![
            Finding::ok("a", "fine"),
            Finding::new(Level::Warn, "b", "meh"),
            Finding::new(Level::Problem, "c", "broken").repair(Repair::MakeDir("/tmp/x".into())),
        ];
        let tally = Tally::of(&findings);
        assert_eq!(
            (tally.problems, tally.warnings, tally.repairable),
            (1, 1, 1)
        );
        assert_eq!(tally.summary(), "1 problem(s), 1 warning(s)");
    }

    /// #764: `doctor` builds one `Plugins` and reads it twice (the plugin check and the tool-schema
    /// check), so a server it is asked about runs once for the whole doctor, not once per check.
    /// `--no-mcp` stops it entirely: not even the server gets started.
    #[test]
    fn doctor_starts_each_mcp_server_once_and_no_mcp_stops_it_entirely() {
        if !std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }
        const FAKE: &str = r#"#!/usr/bin/env python3
import json, sys

with open(sys.argv[1], "a") as f:
    f.write("start\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid, method = msg.get("id"), msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05",
              "capabilities": {"tools": {}}, "serverInfo": {"name": "count", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": []}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no"}})
"#;
        let (dir, env) = temp();
        std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
        let plugins = dir.path().join("plugins");
        let script = plugins.join("countme").join("server.py");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, FAKE).unwrap();
        let counter = dir.path().join("starts");
        std::fs::write(
            plugins.join("countme").join("plugin.toml"),
            format!(
                "name = \"countme\"\nversion = \"0.1.0\"\n\
                 description = \"a server that counts its starts\"\n\n\
                 [[mcp]]\nname = \"countme\"\ncommand = \"python3\"\n\
                 args = [\"{}\", \"{}\"]\n",
                script.display(),
                counter.display()
            ),
        )
        .unwrap();

        let mut cfg = Config::default();
        cfg.plugins.dir = Some(plugins.clone());
        cfg.plugins.enabled = vec!["countme".into()];
        check(&cfg, &env);
        let starts = std::fs::read_to_string(&counter)
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            starts, 1,
            "one server starts once for the whole doctor: {starts}"
        );

        // --no-mcp: the server is started by nobody, not even for the check.
        std::fs::remove_file(&counter).unwrap();
        let mut cfg = Config::default();
        cfg.plugins.dir = Some(plugins);
        cfg.plugins.enabled = vec!["countme".into()];
        cfg.no_mcp = true;
        check(&cfg, &env);
        assert!(
            !counter.exists(),
            "with --no-mcp the server never starts: {cfg:?}"
        );
    }

    /// #765: `ECLIPSE_CONFIG` moves the config *file*, not the directory the loader reads `.env`
    /// from — a moved config must not make the doctor check a `.env` nobody reads (or none).
    #[cfg(unix)]
    #[test]
    fn doctor_checks_the_env_the_loader_reads_not_the_one_next_to_the_config() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _env) = temp();
        let home = dir.path().to_path_buf();
        let cfg_dir = home.join(".eclipse");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let dotenv = cfg_dir.join(".env");
        std::fs::write(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN=secret\n").unwrap();
        std::fs::set_permissions(&dotenv, std::fs::Permissions::from_mode(0o644)).unwrap();

        // The moved config file: a directory nobody reads `.env` from.
        let moved = tempfile::tempdir().unwrap();
        let moved_config = moved.path().join("config.toml");
        std::fs::write(&moved_config, "[provider]\nmodel = \"m\"\n").unwrap();

        let env = |k: &str| -> Option<String> {
            match k {
                "HOME" => Some(home.display().to_string()),
                "ECLIPSE_CONFIG" => Some(moved_config.display().to_string()),
                _ => None,
            }
        };
        let findings = check(&Config::default(), &env);
        let perms: Vec<&Finding> = areas(&findings, "permissions");
        let bad = perms
            .iter()
            .find(|f| f.level == Level::Warn)
            .unwrap_or_else(|| panic!("no permissions warning: {perms:#?}"));
        assert!(
            bad.detail.contains(".eclipse/.env"),
            "the loader's own .env is what gets checked: {:?}",
            bad.detail
        );
        assert!(
            !bad.detail.contains(moved.path().to_str().unwrap()),
            "the file next to the moved config is never checked: {:?}",
            bad.detail
        );
    }

    /// `#946`: a credential that records no expiry must not be described with a number the file does
    /// not contain. "valid until unix second 0" read as expired at the epoch.
    #[test]
    fn a_credential_with_no_recorded_expiry_says_so() {
        let (dir, env) = temp();
        let tokens = dir.path().join(".eclipse").join("state").join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        crate::mcp_oauth::write_token_file(
            &tokens.join("ha.json"),
            &crate::mcp_oauth::TokenFile {
                access_token: "do-not-read".into(),
                refresh_token: Some("do-not-read-either".into()),
                expires_at: None,
                token_endpoint: "http://127.0.0.1:1/token".into(),
                client_id: "dyn-client".into(),
                client_secret: None,
                scope: None,
                issuer: None,
                authorized_at: Some(crate::mcp_oauth::now_unix()),
                resource: "http://127.0.0.1:1/mcp".into(),
            },
        )
        .unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\nauth = \"oauth\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("OAuth credential at"))
            .expect("a row for the credential");
        assert_eq!(found.level, Level::Ok, "{}", found.detail);
        assert!(
            found.detail.contains("records no expiry"),
            "{}",
            found.detail
        );
        assert!(
            !found.detail.contains("unix second"),
            "no invented number: {}",
            found.detail
        );
    }

    /// `#946`: an already-expired credential with no refresh token needs the verb *now*, so the row
    /// says it has expired rather than that it will.
    #[test]
    fn an_expired_credential_without_a_refresh_token_says_it_has_expired() {
        let (dir, env) = temp();
        let tokens = dir.path().join(".eclipse").join("state").join("mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        let now = crate::mcp_oauth::now_unix();
        crate::mcp_oauth::write_token_file(
            &tokens.join("ha.json"),
            &crate::mcp_oauth::TokenFile {
                access_token: "do-not-read".into(),
                refresh_token: None,
                expires_at: Some(now - 100),
                token_endpoint: "http://127.0.0.1:1/token".into(),
                client_id: "dyn-client".into(),
                client_secret: None,
                scope: None,
                issuer: None,
                authorized_at: Some(now - 3700),
                resource: "http://127.0.0.1:1/mcp".into(),
            },
        )
        .unwrap();
        let cfg = Config::from_toml_str(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             [[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\nauth = \"oauth\"\n",
        )
        .unwrap();
        let findings = check(&cfg, &env);
        let found = areas(&findings, "plugins")
            .into_iter()
            .find(|f| f.detail.contains("OAuth credential at"))
            .expect("a row for the credential");
        assert_eq!(found.level, Level::Warn, "{}", found.detail);
        assert!(
            found.detail.contains("expired at"),
            "the row says it has expired: {}",
            found.detail
        );
        assert!(
            found
                .fix
                .as_deref()
                .is_some_and(|fix| fix.contains("eclipse mcp auth")),
            "the row names the verb: {:?}",
            found.fix
        );
    }

    /// `#1650`: `doctor` asked six binaries for `--version` with `Command::output()`, no deadline
    /// and an inherited stdin. A shim that stalls — what a broken formatter install looks like —
    /// hung the whole report instead of producing the one row that would have explained it.
    #[test]
    fn a_formatter_that_never_answers_version_does_not_hang_the_report() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("stalled-formatter");
        std::fs::write(&bin, "#!/bin/sh\nsleep 30\n").unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();

        let started = std::time::Instant::now();
        let answer = version_of(bin.to_str().unwrap());
        assert_eq!(answer, Some(None), "it ran and named no version");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the probe is bounded, so the report finishes: {}s",
            started.elapsed().as_secs_f32()
        );
    }

    /// `#1767`: a `docs` directory that exists and holds nothing is a warning, not a healthy row —
    /// the tool answers `nothing` for that install, and the doctor used to say prose was being read
    /// from it.
    #[test]
    fn a_docs_directory_with_no_prose_file_is_a_warning() {
        let home = tempfile::tempdir().unwrap();
        let env = |key: &str| (key == "HOME").then(|| home.path().display().to_string());
        let docs = crate::config::config_dir(&env)
            .expect("a config directory under HOME")
            .join("docs");
        std::fs::create_dir_all(&docs).unwrap();

        let mut found = Vec::new();
        check_docs(&env, &mut found);
        assert!(
            found
                .iter()
                .any(|f| f.area == "docs" && matches!(f.level, Level::Warn)),
            "{found:?}"
        );
    }

    /// The other half: a directory that does hold prose keeps the healthy row.
    #[test]
    fn a_docs_directory_holding_prose_is_not_a_warning() {
        let home = tempfile::tempdir().unwrap();
        let env = |key: &str| (key == "HOME").then(|| home.path().display().to_string());
        let docs = crate::config::config_dir(&env)
            .expect("a config directory under HOME")
            .join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("USER.md"), "# user\n").unwrap();

        let mut found = Vec::new();
        check_docs(&env, &mut found);
        assert!(
            !found
                .iter()
                .any(|f| f.area == "docs" && matches!(f.level, Level::Warn)),
            "{found:?}"
        );
        assert!(
            found
                .iter()
                .any(|f| f.area == "docs" && matches!(f.level, Level::Note)),
            "{found:?}"
        );
    }

    /// `#1897`: a remote audio route that resolves no credential is a warning, not `ok` — the 401
    /// used to arrive on the first voice note, after the file had left the machine. A local endpoint
    /// that needs no key stays green. `#1898`: the URL in the row is redacted either way.
    #[test]
    fn an_audio_route_with_no_credential_is_a_warning_and_its_url_is_redacted() {
        let remote = crate::config::Config::from_toml_str(
            "[audio]\ntranscribe = \"voice\"\n\
                [[provider.route]]\nname = \"voice\"\n\
                base_url = \"https://user:***@audio.example.com/v1\"\n\
                model = \"whisper\"\napi_key_env = \"STT_KEY\"\n",
        )
        .unwrap();
        let mut found = Vec::new();
        check_audio(&remote, &mut found);
        let row = found
            .iter()
            .find(|f| f.area == "audio")
            .unwrap_or_else(|| panic!("no audio row: {found:?}"));
        assert!(matches!(row.level, Level::Warn), "{found:?}");
        assert!(row.detail.contains("no credential"), "{}", row.detail);
        assert!(
            !row.detail.contains("hunter2"),
            "the credential is printed: {}",
            row.detail
        );
        assert!(
            row.detail.contains("<redacted>"),
            "the address keeps its shape: {}",
            row.detail
        );
        let fix = row.fix.clone().unwrap_or_default();
        assert!(
            fix.contains("STT_KEY"),
            "the fix names the variable to set: {fix}"
        );

        let local = crate::config::Config::from_toml_str(
            "[audio]\ntranscribe = \"voice\"\n\
                [[provider.route]]\nname = \"voice\"\n\
                base_url = \"http://192.168.1.125:18001/v1\"\nmodel = \"whisper\"\n",
        )
        .unwrap();
        let mut found = Vec::new();
        check_audio(&local, &mut found);
        assert!(
            found.iter().all(|f| matches!(f.level, Level::Ok)),
            "a local endpoint that needs no key is green: {found:?}"
        );
    }

    /// `#3019`: a malformed machine-written state file is named by the check, repaired only when
    /// asked, and the original is preserved beside the fresh one. `--fix` never touches it: the
    /// finding carries no `repair`, which is the whole promise.
    #[test]
    fn a_malformed_state_file_is_named_and_only_repaired_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        // An interrupted write: half a JSON object.
        std::fs::write(state.join("cron.json"), "{\"jobs\": [").unwrap();
        // A file that parses is never a finding, and one that is absent is not either.
        std::fs::write(state.join("install.json"), "{\"channel\": \"source\"}").unwrap();

        let found = malformed_state_files(&state);
        assert_eq!(found.len(), 1, "only the broken one: {found:?}");
        assert_eq!(found[0].file, "cron.json");
        assert!(!found[0].why.is_empty(), "the reason is named");

        // The finding says what happened and names the recovery; it offers NO `--fix` repair.
        let mut rows = Vec::new();
        let cfg = crate::config::Config::default();
        // `check_state_files` resolves the state dir from the environment (`ECLIPSE_HOME/state`),
        // so the check is driven through the same function with a root that points at the fixture.
        let root = dir.path().to_string_lossy().into_owned();
        let env = |key: &str| (key == "ECLIPSE_HOME").then(|| root.clone());
        check_state_files(&cfg, &env, &mut rows);
        let row = rows
            .first()
            .unwrap_or_else(|| panic!("the malformed file is named: {rows:?}"));
        assert!(
            row.detail.contains("cron.json") && row.detail.contains("malformed"),
            "{}",
            row.detail
        );
        assert!(
            row.detail.contains("the transcripts are still on disk"),
            "the safe-store sentence is kept: {}",
            row.detail
        );
        let fix = row.fix.clone().unwrap_or_default();
        assert!(
            fix.contains("--repair cron.json"),
            "the fix names the command: {fix}"
        );
        assert!(
            row.repair.is_none(),
            "`--fix` must not touch a malformed file: {:?}",
            row.repair
        );

        // Now the operator asks. The original is preserved with the timestamp in its name.
        let moved = repair_state_file(&dir.path().join("state"), "cron.json")
            .unwrap()
            .expect("the malformed file was repaired");
        let name = moved.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("cron.json.bad-"), "{name}");
        assert_eq!(
            std::fs::read_to_string(&moved).unwrap(),
            "{\"jobs\": [",
            "the original is preserved byte for byte"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("state/cron.json")).unwrap(),
            "{}",
            "a fresh one is written"
        );
        // And the next tick starts clean: nothing is malformed any more.
        assert!(
            malformed_state_files(&dir.path().join("state")).is_empty(),
            "the repair leaves nothing malformed behind"
        );

        // A file that parses is never rewritten, and a name outside the list is refused.
        assert!(repair_state_file(&dir.path().join("state"), "install.json")
            .unwrap()
            .is_none());
        assert!(repair_state_file(&dir.path().join("state"), "state.db")
            .unwrap()
            .is_none());
    }

    /// `#3006`: one `--repair` value is read as either a state file or a doctor area, so the two
    /// sets have to stay disjoint and the area list has to be the one `check` really emits.
    #[test]
    fn the_area_list_is_the_one_the_check_emits_and_no_state_file_collides_with_it() {
        // Every area the check itself produces on a bare install is in `AREAS`.
        let (dir, env) = temp();
        let emitted: Vec<&'static str> = check(&crate::config::Config::default(), &env)
            .iter()
            .map(|f| f.area)
            .collect();
        assert!(!emitted.is_empty(), "the check emits rows at all");
        for area in &emitted {
            assert!(
                is_area(area),
                "`check` emitted area `{area}`, which `--repair` would not read as an area: {AREAS:?}"
            );
        }
        // And no state file name is also an area name — that is what lets the state-file reader
        // be tried first and a `None` from it be read as "this must be an area instead".
        for (file, _) in STATE_FILES {
            assert!(
                !is_area(file),
                "`{file}` is both a state file and a doctor area; `--repair {file}` would be \
                 ambiguous"
            );
        }
        // Sorted and duplicate-free, so the list a person reads is one list.
        let mut sorted = AREAS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, AREAS, "AREAS is sorted and has no duplicate");
        let _ = dir;
    }

    #[test]
    fn check_route_rails_warns_when_route_budget_leaves_less_than_ten_percent_headroom() {
        let cfg: crate::config::Config = toml::from_str(
            r#"
[[provider.route]]
name = "tight"
base_url = "http://127.0.0.1:8080/v1"
model = "m"
window_tokens = 327680
context_budget_tokens = 320000
"#,
        )
        .unwrap();

        let mut found = Vec::new();
        check_route_rails(&cfg, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].level, Level::Warn);
        assert!(found[0].detail.contains("tight"), "{}", found[0].detail);
        assert!(found[0].detail.contains("free"), "{}", found[0].detail);
    }
}
