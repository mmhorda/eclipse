//! Checkpoints: the bytes an edit replaced, kept so the edit can be undone.
//!
//! An agent's writes are the one thing in this program that can destroy work. `replace_file`
//! renames a temp file over the target, so the previous content is gone the moment the write
//! lands, and nothing else in the tree keeps a copy: `~/.eclipse/config.toml` is not in git, a
//! skill is not in git, and a workspace that *is* in git has uncommitted edits worth more than
//! the last commit. One misread `read_file` window is therefore enough to lose something a
//! person cannot get back.
//!
//! This module is the net. It is **not a tool**: the model is never told it exists, is never
//! given a verb to ask for one, and cannot decline one. Like the approval gate it sits under
//! the model rather than inside it, for the same reason — a safety property that depends on the
//! model's cooperation is not a safety property.
//!
//! # How a snapshot is taken
//!
//! A snapshot is a git commit in a **shadow store** (`state/checkpoints/store/`) that never
//! touches the project's own `.git`: a bare-ish repo driven by `--git-dir` / `--work-tree` /
//! `GIT_INDEX_FILE`, so every project shares one object database and git deduplicates the blobs
//! across projects and across snapshots. Per-project state is three files keyed by
//! [`project_hash`]: an index under `indexes/`, a ref `refs/eclipse/<hash>` that is the history,
//! and a ledger under `ledgers/`.
//!
//! The unit is a **working directory, not a file**, resolved by walking up from the edited path
//! to the nearest project marker. A snapshot of one file would be cheap and useless: what a
//! person wants back is the state of the project that edit was part of.
//!
//! # What keeps it cheap enough to run unasked
//!
//! - **Once per directory per model round.** [`Checkpoints::new_turn`] clears the dedup set at
//!   the top of each iteration, so five `patch` calls in one directory in one reply cost one
//!   snapshot, and the next reply costs another.
//! - **Nothing changed, nothing committed.** The staged tree is compared against the ref tip
//!   (`diff-index --cached --quiet`); a snapshot identical to the last one writes no commit.
//! - **Excluded, not filtered afterwards.** Build output, dependency trees, VCS metadata,
//!   caches, media, compiled binaries, logs and `.env*` are in the store's `info/exclude`, so
//!   `git add` never reads them. A directory over [`MAX_FILES`] files is declined outright, and
//!   no single file over `max_file_size_mb` enters a snapshot.
//! - **Bounded.** `max_snapshots` per project, `max_total_size_mb` for the whole store, and
//!   `retention_days`; the sweep runs after a snapshot and only `git gc`s when it dropped
//!   something.
//!
//! # Why restore has a safe mode
//!
//! A blind restore is a second way to lose work: it overwrites what a person typed since the
//! snapshot. So every landed write records the sha256 of what the agent wrote, and
//! [`Checkpoints::restore`] in safe mode only rewrites a file whose current content still
//! matches that record — a file edited by hand after the agent touched it is **skipped and
//! named**, not clobbered. `all` is the caller saying it meant the whole tree anyway.
//!
//! The ledger is what makes the difference between "the agent's mistake" and "the person's
//! work", and it is the one piece this design cannot infer from the files.

use crate::config::CheckpointsConfig;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Trailer carrying the take time, so a listing can say *when* without trusting the git clock.
pub const TAKEN_AT: &str = "Eclipse-Taken-At";

/// What a snapshot never captures. Build output is regenerable, a dependency tree is a download,
/// VCS metadata belongs to the repo's own history, and `.env` is a secret: a copy of one in a
/// store that never expires is a liability, not a backup.
pub const EXCLUDES: &[&str] = &[
    // Dependency and build output
    "target/",
    "node_modules/",
    "dist/",
    "build/",
    "out/",
    ".next/",
    ".nuxt/",
    // Caches
    "__pycache__/",
    "*.pyc",
    "*.pyo",
    ".cache/",
    ".pytest_cache/",
    ".mypy_cache/",
    ".ruff_cache/",
    "coverage/",
    ".coverage",
    // Virtualenvs
    ".venv/",
    "venv/",
    // VCS and worktrees: a worktree of this project is a sibling, not part of it
    ".git/",
    ".hg/",
    ".svn/",
    ".worktrees/",
    // Compiled binaries
    "*.so",
    "*.dylib",
    "*.dll",
    "*.o",
    "*.a",
    "*.jar",
    "*.class",
    "*.exe",
    "*.obj",
    // Media and archives
    "*.mp4",
    "*.mov",
    "*.mkv",
    "*.webm",
    "*.zip",
    "*.tar",
    "*.tar.gz",
    "*.tgz",
    "*.7z",
    "*.iso",
    // Secrets: a snapshot of a key is a key in a second place
    ".env",
    ".env.*",
    ".env.local",
    "*.pem",
    // OS junk and logs
    ".DS_Store",
    "Thumbs.db",
    "*.log",
    // Browser profiles: locked SQLite files and hundreds of megabytes that are never project state
    "chrome_cdp_profile/",
    "agent-browser-chrome-*/",
];

/// A directory with more files than this is not a project, it is a mistake — and `git add -A`
/// over it would take long enough that the safety net becomes a slowdown.
pub const MAX_FILES: usize = 50_000;

/// Names that make a directory a project root. The same list for every language, because the
/// question is only "is this the top of a tree", not "what kind of tree is it".
const MARKERS: &[&str] = &[
    ".git",
    ".hg",
    "pyproject.toml",
    "package.json",
    "Cargo.toml",
    "go.mod",
    "Makefile",
    "pom.xml",
    "Gemfile",
];

/// How many ledger entries one project keeps. A session touches hundreds of files, not
/// thousands, and the ledger's only job is the newest write per path.
const LEDGER_MAX: usize = 2_000;

/// One snapshot, newest first in a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Full commit hash inside the shadow store.
    pub hash: String,
    /// What a person types: the first eight characters.
    pub short: String,
    /// The reason recorded when it was taken, e.g. `before patch`.
    pub reason: String,
    /// Unix seconds the snapshot was taken.
    pub taken_at: i64,
}

/// What a restore did, in the words a terminal prints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restored {
    /// Files put back.
    pub restored: Vec<String>,
    /// Files left alone because the agent did not write them last (or they were edited since).
    pub skipped: Vec<String>,
}

/// A shadow-git store of working directories, and the ledger of what the agent wrote into them.
///
/// Cheap to clone behind an `Arc` and shared by every tool in one registry, so the dedup set and
/// the store lock are one fact rather than one per tool.
pub struct Checkpoints {
    enabled: bool,
    /// `state/checkpoints`: the store and its side directories live under this.
    base: PathBuf,
    /// The run's workspace, used when a call names no path of its own (`shell`).
    workspace: PathBuf,
    max_snapshots: usize,
    max_total_size_mb: u64,
    max_file_size_mb: u64,
    retention_days: u64,
    min_interval_hours: u64,
    /// Directories already snapshotted in this model round.
    seen: Mutex<HashSet<PathBuf>>,
    /// When the background sweep last ran, so a snapshot does not pay for it every time.
    last_sweep: Mutex<Option<i64>>,
}

impl std::fmt::Debug for Checkpoints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Checkpoints")
            .field("enabled", &self.enabled)
            .field("base", &self.base)
            .field("max_snapshots", &self.max_snapshots)
            .finish_non_exhaustive()
    }
}

impl Checkpoints {
    /// Build from `[checkpoints]`. `base` is `state/checkpoints`, `workspace` the run's root.
    pub fn new(cfg: &CheckpointsConfig, base: PathBuf, workspace: PathBuf) -> Self {
        Self {
            enabled: cfg.enabled,
            base,
            workspace,
            max_snapshots: cfg.max_snapshots.max(1),
            max_total_size_mb: cfg.max_total_size_mb,
            max_file_size_mb: cfg.max_file_size_mb,
            retention_days: cfg.retention_days,
            min_interval_hours: cfg.min_interval_hours,
            seen: Mutex::new(HashSet::new()),
            last_sweep: Mutex::new(None),
        }
    }

    /// Build the handle a registry needs, or `None` when the net is off — a disabled feature
    /// should cost no directory and no branch at the call site.
    pub fn from_config(
        cfg: &CheckpointsConfig,
        base: PathBuf,
        workspace: PathBuf,
    ) -> Option<std::sync::Arc<Self>> {
        if !cfg.enabled {
            return None;
        }
        Some(std::sync::Arc::new(Self::new(cfg, base, workspace)))
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The `state/checkpoints` directory, for `eclipse checkpoints` and `doctor`.
    pub fn base(&self) -> &Path {
        &self.base
    }

    pub fn store(&self) -> PathBuf {
        self.base.join("store")
    }

    /// Reset the per-round dedup. Called at the top of every model iteration, which is the
    /// boundary a person would see as "one reply's worth of edits".
    pub fn new_turn(&self) {
        if let Ok(mut seen) = self.seen.lock() {
            seen.clear();
        }
    }

    // ------------------------------------------------------------------
    // Capture
    // ------------------------------------------------------------------

    /// Snapshot `workdir` once this round, unless the net is off or the directory is not one.
    ///
    /// Never panics and never returns an error: a snapshot that cannot be taken must not stop
    /// the edit it was protecting. The reason is recorded on the commit for whoever reads the
    /// listing months later.
    pub fn capture(&self, workdir: &Path, reason: &str) -> bool {
        self.capture_at(workdir, reason, now_secs())
    }

    /// [`Self::capture`] with the take time supplied, so a test can place a snapshot in the
    /// past without touching the system clock.
    fn capture_at(&self, workdir: &Path, reason: &str, taken_at: i64) -> bool {
        if !self.enabled {
            return false;
        }
        let Ok(dir) = fs::canonicalize(workdir) else {
            return false;
        };
        if dir.is_file() {
            return false;
        }
        if too_broad(&dir) {
            tracing::debug!(dir = %dir.display(), "checkpoint skipped: directory too broad");
            return false;
        }
        if !self.first_this_round(&dir) {
            return false;
        }
        match self.take(&dir, reason, taken_at) {
            Ok(()) => true,
            Err(why) => {
                tracing::debug!(dir = %dir.display(), why, "checkpoint not taken");
                false
            }
        }
    }

    /// Snapshot the project a single file lives in, resolving the root the same way every write
    /// does.
    pub fn capture_file(&self, file: &Path, reason: &str) -> bool {
        match workdir_for(file) {
            Some(dir) => self.capture(&dir, reason),
            None => false,
        }
    }

    fn first_this_round(&self, dir: &Path) -> bool {
        match self.seen.lock() {
            Ok(mut seen) => seen.insert(dir.to_path_buf()),
            // A poisoned dedup set is not a reason to take no snapshot: worst case this round
            // pays for a second one.
            Err(_) => true,
        }
    }

    fn take(&self, dir: &Path, reason: &str, taken_at: i64) -> Result<(), String> {
        let store = self.store();
        self.init()?;
        if count_files(dir) > MAX_FILES {
            return Err(format!("{MAX_FILES} files or more in {}", dir.display()));
        }
        let hash = project_hash(dir);
        let refname = format!("refs/eclipse/{hash}");
        let tip = self.rev(&refname);

        // A throwaway index per snapshot: seeding a long-lived one from the ref drifts as soon
        // as an exclusion changes, and a stale index stages nothing while reporting success.
        let dirs = self.base.join("indexes");
        fs::create_dir_all(&dirs).map_err(|e| e.to_string())?;
        let index = dirs.join(format!(".{hash}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&index);
        if let Some(tip) = tip.as_deref() {
            git(&store, dir, Some(&index), &["read-tree", tip]).map_err(|e| e.to_string())?;
        }

        let add = self.add_args(dir);
        let staged = git(&store, dir, Some(&index), &add).map_err(|e| e.to_string())?;
        if !staged.status.success() {
            let _ = fs::remove_file(&index);
            return Err(String::from_utf8_lossy(&staged.stderr).trim().to_string());
        }
        if self.max_file_size_mb > 0 {
            drop_oversize(&store, dir, &index, self.max_file_size_mb)?;
        }
        if tip.is_none() {
            // Nothing staged and no history: an empty project is not a snapshot worth writing.
            let listed = git(&store, dir, Some(&index), &["ls-files", "--cached", "-z"])
                .map_err(|e| e.to_string())?;
            if String::from_utf8_lossy(&listed.stdout)
                .trim_matches('\0')
                .is_empty()
            {
                let _ = fs::remove_file(&index);
                return Err("nothing to snapshot".into());
            }
        }
        if let Some(tip) = tip.as_deref() {
            // Exit 1 is "they differ"; anything else is the git itself failing.
            let cmp = git(
                &store,
                dir,
                Some(&index),
                &["diff-index", "--cached", "--quiet", tip],
            )
            .map_err(|e| e.to_string())?;
            if cmp.status.code() == Some(0) {
                let _ = fs::remove_file(&index);
                return Err("no changes since the last snapshot".into());
            }
        }

        let tree =
            stdout(git(&store, dir, Some(&index), &["write-tree"]).map_err(|e| e.to_string())?)
                .ok_or_else(|| "write-tree produced no tree".to_string())?;
        let message = format!("{}\n\n{TAKEN_AT}: {taken_at}.000000", one_line(reason));
        let mut commit_args = vec![
            "commit-tree",
            tree.as_str(),
            "-m",
            message.as_str(),
            "--no-gpg-sign",
        ];
        if let Some(tip) = tip.as_deref() {
            commit_args.push("-p");
            commit_args.push(tip);
        }
        let commit =
            stdout(git(&store, dir, Some(&index), &commit_args).map_err(|e| e.to_string())?)
                .ok_or_else(|| "commit-tree produced no commit".to_string())?;
        let mut update = vec!["update-ref", refname.as_str(), commit.as_str()];
        if let Some(tip) = tip.as_deref() {
            update.push(tip);
        }
        let updated = git(&store, dir, None, &update).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&index);
        if !updated.status.success() {
            return Err(String::from_utf8_lossy(&updated.stderr).trim().to_string());
        }
        // The per-project cap is cheap (one log call) and is what keeps a long session's store
        // linear; the store-wide sweep costs a `du` and a possible `gc`, so it is throttled.
        self.prune_project(dir);
        self.maybe_sweep();
        Ok(())
    }

    /// `git add -A` over the working directory, minus a store that lives inside it.
    ///
    /// The store sits under `state/checkpoints`, which is inside `~/.eclipse` — a workspace that
    /// is the home directory itself would otherwise stage the previous snapshot's packfiles into
    /// the next one and grow by its own size every time.
    fn add_args(&self, dir: &Path) -> Vec<String> {
        let mut args = vec![
            "add".to_string(),
            "-A".to_string(),
            "--".to_string(),
            ".".to_string(),
        ];
        if let Some(rel) = relative_inside(&self.base, dir) {
            args.push(format!(":(exclude){rel}"));
        }
        args
    }

    // ------------------------------------------------------------------
    // Listing
    // ------------------------------------------------------------------

    /// Every snapshot for `workdir`, newest first.
    pub fn list(&self, workdir: &Path) -> Vec<Entry> {
        let Ok(dir) = fs::canonicalize(workdir) else {
            return Vec::new();
        };
        self.list_dir(&dir)
    }

    fn list_dir(&self, dir: &Path) -> Vec<Entry> {
        if !self.store().join("HEAD").exists() {
            return Vec::new();
        }
        let hash = project_hash(dir);
        let refname = format!("refs/eclipse/{hash}");
        let store = self.store();
        let Ok(out) = git(
            &store,
            dir,
            None,
            &[
                "--no-pager",
                "log",
                "--format=%H%x1f%s%x1f%ct%x1e",
                "-n",
                &self.max_snapshots.to_string(),
                refname.as_str(),
            ],
        ) else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        parse_log(&String::from_utf8_lossy(&out.stdout))
    }

    /// Every project the store knows about: `(directory, snapshots)`.
    pub fn projects(&self) -> Vec<(PathBuf, usize)> {
        let store = self.store();
        let Ok(entries) = fs::read_dir(store.join("projects")) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(dir) = value.get("workdir").and_then(Value::as_str) else {
                continue;
            };
            let count = self.list_dir(Path::new(dir)).len();
            out.push((PathBuf::from(dir), count));
        }
        out.sort();
        out
    }

    /// Bytes the store occupies, best effort.
    pub fn size_bytes(&self) -> u64 {
        dir_size(&self.store())
    }

    /// The full hash for a listing number or a short hash, resolved the way a person types it.
    fn resolve(&self, dir: &Path, rev: &str) -> Result<String, String> {
        let entries = self.list_dir(dir);
        if entries.is_empty() {
            return Err(format!(
                "no checkpoints for {} — nothing is stored here yet",
                dir.display()
            ));
        }
        if let Ok(n) = rev.parse::<usize>() {
            if n < 1 || n > entries.len() {
                return Err(format!(
                    "`{rev}` is not one of the {} snapshot(s) — /rollback lists them",
                    entries.len()
                ));
            }
            return Ok(entries[n - 1].hash.clone());
        }
        entries
            .iter()
            .find(|e| e.hash.starts_with(rev))
            .map(|e| e.hash.clone())
            .ok_or_else(|| format!("no snapshot starts with `{rev}`"))
    }

    /// The unified diff between a snapshot and the working tree.
    pub fn diff(&self, workdir: &Path, rev: &str, file: Option<&str>) -> Result<String, String> {
        let dir = fs::canonicalize(workdir).map_err(|e| e.to_string())?;
        let commit = self.resolve(&dir, rev)?;
        let store = self.store();
        let mut args = vec!["--no-pager", "diff", commit.as_str()];
        if let Some(file) = file {
            args.push("--");
            args.push(file);
        }
        let out = git(&store, &dir, None, &args).map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    // ------------------------------------------------------------------
    // Restore
    // ------------------------------------------------------------------

    /// Put a snapshot back.
    ///
    /// Safe mode (the default) rewrites only files whose current content still matches the
    /// sha256 the agent recorded when it wrote them — anything a person edited afterwards is
    /// skipped and named. `all` restores the tree as it was, hand-edits included.
    pub fn restore(
        &self,
        workdir: &Path,
        rev: &str,
        file: Option<&str>,
        all: bool,
    ) -> Result<Restored, String> {
        let dir = fs::canonicalize(workdir).map_err(|e| e.to_string())?;
        let commit = self.resolve(&dir, rev)?;
        let store = self.store();
        let hash = project_hash(&dir);
        let dirs = self.base.join("indexes");
        fs::create_dir_all(&dirs).map_err(|e| e.to_string())?;
        let index = dirs.join(format!(".restore-{hash}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&index);

        // Stage the current tree into a throwaway index seeded from the snapshot: the name-only
        // diff against the commit is then exactly "what changed since", new files included.
        let changed = (|| -> Result<Vec<String>, String> {
            git(&store, &dir, Some(&index), &["read-tree", commit.as_str()])
                .map_err(|e| e.to_string())?;
            let add = self.add_args(&dir);
            let staged = git(&store, &dir, Some(&index), &add).map_err(|e| e.to_string())?;
            if !staged.status.success() {
                return Err(String::from_utf8_lossy(&staged.stderr).trim().to_string());
            }
            let out = git(
                &store,
                &dir,
                Some(&index),
                &["diff", "--name-only", "-z", "--cached", commit.as_str()],
            )
            .map_err(|e| e.to_string())?;
            Ok(String::from_utf8_lossy(&out.stdout)
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect())
        })();
        let _ = fs::remove_file(&index);
        let changed = changed?;

        let ledger = self.load_ledger(&dir);
        // No ledger means nothing was ever recorded as the agent's, so the question safe mode
        // asks has no answer: restore the tree rather than skip every file in it.
        let nothing_recorded = ledger.is_empty();
        let mut report = Restored::default();
        let mut put_back: Vec<String> = Vec::new();
        for rel in changed {
            if !is_safe_relative(&rel) {
                report.skipped.push(rel);
                continue;
            }
            if file.is_some_and(|only| only != rel) {
                continue;
            }
            let abs = dir.join(&rel);
            let ours = ledger
                .get(&rel)
                .and_then(|v| v.get("sha256"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let now = sha256_file(&abs);
            let untouched = match (ours.as_deref(), now.as_deref()) {
                (Some(ours), Some(now)) => ours == now,
                // Gone from disk since: the snapshot is the only copy, so put it back.
                (Some(_), None) => true,
                _ => false,
            };
            if all || nothing_recorded || untouched {
                put_back.push(rel.clone());
                report.restored.push(rel);
            } else {
                report.skipped.push(rel);
            }
        }
        if !put_back.is_empty() {
            let mut args = vec!["checkout", commit.as_str(), "--"];
            args.extend(put_back.iter().map(String::as_str));
            let out = git(&store, &dir, None, &args).map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            // What is on disk now came from the snapshot, so the ledger has to say so: a second
            // safe restore must not read its own work as somebody's hand-edit.
            let mut updated = ledger;
            for rel in &report.restored {
                if let Some(digest) = sha256_file(&dir.join(rel)) {
                    let mut row = Map::new();
                    row.insert("sha256".into(), Value::String(digest));
                    row.insert("ts".into(), json!(now_secs()));
                    updated.insert(rel.clone(), Value::Object(row));
                }
            }
            self.save_ledger(&dir, &updated);
        }
        report.restored.sort();
        report.skipped.sort();
        Ok(report)
    }

    // ------------------------------------------------------------------
    // The agent-write ledger
    // ------------------------------------------------------------------

    /// Record what the agent just wrote, so a later safe restore can tell its content from a
    /// person's. Best effort: a ledger that cannot be written costs a rollback its safety, not
    /// the write itself.
    pub fn record_agent_write(&self, file: &Path) {
        if !self.enabled {
            return;
        }
        let Ok(abs) = fs::canonicalize(file) else {
            return;
        };
        let Some(dir) = workdir_for(&abs) else {
            return;
        };
        let Ok(dir) = fs::canonicalize(dir) else {
            return;
        };
        let Ok(rel) = abs.strip_prefix(&dir) else {
            return;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !is_safe_relative(&rel) {
            return;
        }
        let Some(digest) = sha256_file(&abs) else {
            return;
        };
        let mut ledger = self.load_ledger(&dir);
        let mut row = Map::new();
        row.insert("sha256".into(), Value::String(digest));
        row.insert("ts".into(), json!(now_secs()));
        ledger.insert(rel, Value::Object(row));
        if ledger.len() > LEDGER_MAX {
            // Oldest first out: the ledger only needs the newest write per path.
            let mut rows: Vec<(String, i64)> = ledger
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.get("ts").and_then(Value::as_i64).unwrap_or_default(),
                    )
                })
                .collect();
            rows.sort_by_key(|(_, ts)| *ts);
            for (key, _) in rows.into_iter().take(ledger.len() - LEDGER_MAX) {
                ledger.remove(&key);
            }
        }
        self.save_ledger(&dir, &ledger);
    }

    fn ledger_path(&self, dir: &Path) -> PathBuf {
        self.base
            .join("ledgers")
            .join(format!("{}.json", project_hash(dir)))
    }

    fn load_ledger(&self, dir: &Path) -> Map<String, Value> {
        let Ok(text) = fs::read_to_string(self.ledger_path(dir)) else {
            return Map::new();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    }

    fn save_ledger(&self, dir: &Path, ledger: &Map<String, Value>) {
        let path = self.ledger_path(dir);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let text = serde_json::to_string(&Value::Object(ledger.clone())).unwrap_or_default();
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }

    // ------------------------------------------------------------------
    // Maintenance
    // ------------------------------------------------------------------

    /// Drop snapshots past `max_snapshots`, past `retention_days`, or past the store's size cap.
    /// Returns how many commits became unreachable.
    pub fn prune(&self) -> usize {
        let store = self.store();
        if !store.join("HEAD").exists() {
            return 0;
        }
        let mut dropped = 0;
        for (dir, _) in self.projects() {
            dropped += self.prune_project_with(&dir, true);
        }
        if self.max_total_size_mb > 0 {
            let cap = self.max_total_size_mb.saturating_mul(1024 * 1024);
            // Oldest-first across every project until the store fits. Each pass drops one and
            // re-measures: the only honest way to know what git will reclaim.
            let mut guard = 0;
            while self.size_bytes() > cap && guard < 10_000 {
                guard += 1;
                if !self.drop_oldest_anywhere() {
                    break;
                }
                dropped += 1;
            }
        }
        if dropped > 0 {
            let _ = git(
                &store,
                &self.workspace,
                None,
                &["gc", "--prune=now", "--quiet"],
            );
        }
        dropped
    }

    /// The sweep after a snapshot: at most once per `min_interval_hours`, in the background of
    /// the call that triggered it.
    fn maybe_sweep(&self) {
        if self.retention_days == 0 && self.max_total_size_mb == 0 {
            return;
        }
        let now = now_secs();
        {
            let Ok(mut last) = self.last_sweep.lock() else {
                return;
            };
            let due = self
                .min_interval_hours
                .saturating_mul(3600)
                .try_into()
                .unwrap_or(i64::MAX);
            if last.is_some_and(|at| now - at < due) {
                return;
            }
            *last = Some(now);
        }
        self.prune();
    }

    /// Keep at most `max_snapshots` for one project. `retention` also ages snapshots out, which
    /// only the throttled sweep asks for — a per-snapshot cap that dropped a two-hour-old
    /// snapshot because of a 0-day retention would be the wrong shape.
    fn prune_project(&self, dir: &Path) -> usize {
        self.prune_project_with(dir, false)
    }

    fn prune_project_with(&self, dir: &Path, retention: bool) -> usize {
        let store = self.store();
        let hash = project_hash(dir);
        let refname = format!("refs/eclipse/{hash}");
        let Some(tip) = self.rev(&refname) else {
            return 0;
        };
        let Ok(out) = git(
            &store,
            dir,
            None,
            &["--no-pager", "log", "--format=%H%x1f%ct%x1e", &refname],
        ) else {
            return 0;
        };
        if !out.status.success() {
            return 0;
        }
        let commits: Vec<(String, i64)> = String::from_utf8_lossy(&out.stdout)
            .split('\x1e')
            .filter_map(|row| {
                let row = row.trim_matches('\n');
                let (hash, ts) = row.split_once('\x1f')?;
                Some((hash.to_string(), ts.trim().parse().ok()?))
            })
            .collect();
        if commits.is_empty() {
            return 0;
        }
        let mut keep = commits.len().min(self.max_snapshots);
        if retention && self.retention_days > 0 {
            let cutoff = now_secs() - (self.retention_days as i64) * 86_400;
            let recent = commits.iter().take_while(|(_, ts)| *ts >= cutoff).count();
            // The newest snapshot always survives: a store that deleted its own tip would make
            // the last edit unrecoverable to save bytes.
            keep = keep.min(recent.max(1));
        }
        if keep >= commits.len() {
            return 0;
        }
        let new_tip = commits[keep - 1].0.as_str();
        let moved = git(
            &store,
            dir,
            None,
            &["update-ref", refname.as_str(), new_tip, tip.as_str()],
        );
        let dropped = commits.len() - keep;
        match moved {
            Ok(out) if out.status.success() => dropped,
            _ => 0,
        }
    }

    /// Reclaim one snapshot's worth of space: the project holding the most snapshots gives up
    /// its oldest one, by moving its ref forward to the next commit.
    ///
    /// A chain cannot lose its oldest commit in place — commits are immutable — but pointing the
    /// ref at the second-oldest does exactly that: everything older becomes unreachable. The
    /// newest snapshot always survives, because a store that dropped its own tip would make the
    /// last edit the one thing it could not recover.
    fn drop_oldest_anywhere(&self) -> bool {
        let store = self.store();
        let fullest = self
            .projects()
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .max_by_key(|(_, count)| *count);
        let Some((dir, count)) = fullest else {
            return false;
        };
        let hash = project_hash(&dir);
        let refname = format!("refs/eclipse/{hash}");
        let Ok(out) = git(
            &store,
            &dir,
            None,
            &[
                "--no-pager",
                "log",
                "--format=%H",
                "-n",
                &(count - 1).to_string(),
                refname.as_str(),
            ],
        ) else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let log = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut commits: Vec<&str> = log
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        if commits.len() < 2 {
            return false;
        }
        // `log -n (count-1)` is newest-first; its last entry is the oldest one that survives.
        let new_tip = commits.pop().unwrap_or_default();
        matches!(
            git(&store, &self.workspace, None, &["update-ref", refname.as_str(), new_tip]),
            Ok(out) if out.status.success()
        )
    }

    // ------------------------------------------------------------------
    // Store plumbing
    // ------------------------------------------------------------------

    fn init(&self) -> Result<(), String> {
        let store = self.store();
        if store.join("HEAD").exists() {
            return Ok(());
        }
        fs::create_dir_all(&store).map_err(|e| e.to_string())?;
        let out = Command::new("git")
            .args(["init", "--quiet", "--bare"])
            .arg(&store)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("ran git: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        // `bare` refuses path-based operations unless a work tree is named; every call here
        // names one, and this keeps a stray `git status` from being an error.
        let _ = Command::new("git")
            .args(["--git-dir"])
            .arg(&store)
            .args(["config", "core.bare", "false"])
            .output();
        let info = store.join("info");
        fs::create_dir_all(&info).map_err(|e| e.to_string())?;
        fs::write(info.join("exclude"), format!("{}\n", EXCLUDES.join("\n")))
            .map_err(|e| e.to_string())?;
        for dir in ["indexes", "ledgers", "projects"] {
            fs::create_dir_all(store.join(dir)).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn rev(&self, refname: &str) -> Option<String> {
        let out = git(
            &self.store(),
            &self.workspace,
            None,
            &["rev-parse", "--verify", "-q", refname],
        )
        .ok()?;
        stdout(out)
    }
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// Stable per-project key: `sha256(canonical path)[:16]`.
///
/// Derived from the path rather than from the directory's name, so two checkouts called
/// `eclipse` in different places are two projects and not one confused history.
pub fn project_hash(dir: &Path) -> String {
    let bytes = dir.to_string_lossy();
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes.as_bytes());
    digest.as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The project directory a file belongs to: the nearest ancestor carrying a marker, else the
/// file's own directory.
///
/// A snapshot of one file would be cheap and useless — what a person wants back is the project
/// the edit happened in. The walk stops at the home directory and at `/`, so a file in a
/// directory with no marker never turns `$HOME` into a "project".
pub fn workdir_for(file: &Path) -> Option<PathBuf> {
    let path = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let start = if path.is_dir() {
        path
    } else {
        path.parent()?.to_path_buf()
    };
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let mut check = start.clone();
    loop {
        if MARKERS.iter().any(|m| check.join(m).exists()) {
            return Some(check);
        }
        if home.as_ref().is_some_and(|home| &check == home) {
            break;
        }
        let Some(parent) = check.parent() else {
            break;
        };
        if parent == check {
            break;
        }
        check = parent.to_path_buf();
    }
    Some(start)
}

/// `/`, `$HOME` and every ancestor of it: never a project, always the whole machine.
fn too_broad(dir: &Path) -> bool {
    if dir.parent().is_none() {
        return true;
    }
    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .is_some_and(|home| dir == home || home.starts_with(dir))
}

/// `inner` relative to `outer`, when it is inside it — the pathspec a `git add` excludes.
fn relative_inside(inner: &Path, outer: &Path) -> Option<String> {
    let inner = fs::canonicalize(inner).unwrap_or_else(|_| inner.to_path_buf());
    let outer = fs::canonicalize(outer).unwrap_or_else(|_| outer.to_path_buf());
    let rel = inner.strip_prefix(&outer).ok()?;
    let text = rel.to_string_lossy().replace('\\', "/");
    (!text.is_empty()).then_some(text)
}

/// A relative path that stays inside the working directory, and is not absolute or a climb out.
fn is_safe_relative(rel: &str) -> bool {
    let path = Path::new(rel);
    !path.is_absolute()
        && !rel.is_empty()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

// ---------------------------------------------------------------------------
// Git
// ---------------------------------------------------------------------------

/// Run one git command against the shadow store with `workdir` as the work tree.
fn git<S: AsRef<std::ffi::OsStr>>(
    store: &Path,
    workdir: &Path,
    index: Option<&Path>,
    args: &[S],
) -> std::io::Result<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(store)
        .arg("--work-tree")
        .arg(workdir)
        .args(["-c", "core.quotepath=false"])
        .args(["-c", "gc.auto=0"])
        .args(["-c", "commit.gpgsign=false"]);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    cmd.args(args)
        .current_dir(workdir)
        // A snapshot is never allowed to ask a question, and a credential helper has no business
        // in a local store.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // `commit-tree` needs an identity, and the machine running this may have none — a fresh
        // install, a CI runner, a container. A snapshot is the agent's own bookkeeping, so it
        // signs as the store rather than borrowing whoever happens to be logged in.
        .env("GIT_AUTHOR_NAME", "eclipse checkpoints")
        .env("GIT_AUTHOR_EMAIL", "checkpoints@invalid")
        .env("GIT_COMMITTER_NAME", "eclipse checkpoints")
        .env("GIT_COMMITTER_EMAIL", "checkpoints@invalid")
        .stdin(Stdio::null())
        .output()
}

fn stdout(out: std::process::Output) -> Option<String> {
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn one_line(text: &str) -> String {
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    joined.chars().take(200).collect()
}

fn parse_log(text: &str) -> Vec<Entry> {
    text.split('\x1e')
        .filter_map(|row| {
            let row = row.trim_matches('\n');
            let mut parts = row.split('\x1f');
            let hash = parts.next()?.to_string();
            let reason = parts.next().unwrap_or_default().to_string();
            let taken_at = parts
                .next()
                .and_then(|ts| ts.trim().parse().ok())
                .unwrap_or(0);
            (!hash.is_empty()).then(|| Entry {
                short: hash.chars().take(8).collect(),
                hash,
                reason,
                taken_at,
            })
        })
        .collect()
}

/// Count the files a snapshot would look at, pruning the excludes, and stop early once over the
/// cap: the answer only has to be "too many".
fn count_files(root: &Path) -> usize {
    fn walk(dir: &Path, count: &mut usize) {
        if *count > MAX_FILES {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if excluded(&name) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                walk(&entry.path(), count);
            } else {
                *count += 1;
            }
            if *count > MAX_FILES {
                return;
            }
        }
    }
    let mut count = 0;
    walk(root, &mut count);
    count
}

/// Whether a directory entry name is excluded. A file pattern (`*.log`) is spelled without a
/// trailing slash in [`EXCLUDES`], and git applies those to directories too, so the name is
/// matched against every pattern without the slash.
fn excluded(name: &str) -> bool {
    EXCLUDES.iter().any(|pattern| {
        let pattern = pattern.trim_end_matches('/');
        match pattern.strip_prefix("*.") {
            Some(ext) => name.ends_with(&format!(".{ext}")),
            None => name == pattern,
        }
    })
}

/// Remove any staged file over `max_mb` from the index, so one huge artefact cannot make a
/// snapshot enormous (or make `git add` spend a minute hashing it).
fn drop_oversize(store: &Path, dir: &Path, index: &Path, max_mb: u64) -> Result<(), String> {
    let cap = max_mb.saturating_mul(1024 * 1024);
    let out = git(store, dir, Some(index), &["ls-files", "-z"]).map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Ok(());
    }
    let mut oversize: Vec<String> = Vec::new();
    for rel in String::from_utf8_lossy(&out.stdout).split('\0') {
        if rel.is_empty() || !is_safe_relative(rel) {
            continue;
        }
        let Ok(meta) = fs::metadata(dir.join(rel)) else {
            continue;
        };
        if meta.len() > cap {
            oversize.push(rel.to_string());
        }
    }
    for chunk in oversize.chunks(200) {
        let mut args = vec![
            "rm",
            "--cached",
            "--force",
            "--quiet",
            "--ignore-unmatch",
            "--",
        ];
        args.extend(chunk.iter().map(String::as_str));
        git(store, dir, Some(index), &args).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Bytes under a directory, best effort — the same number `du -sb` would give or close to it.
fn dir_size(path: &Path) -> u64 {
    fn walk(path: &Path, total: &mut u64) {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                walk(&entry.path(), total);
            } else {
                *total += meta.len();
            }
        }
    }
    let mut total = 0;
    walk(path, &mut total);
    total
}

/// sha256 of a file, hex. `None` when it cannot be read (gone, a directory, permission).
fn sha256_file(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf).ok()?;
        if read == 0 {
            break;
        }
        ctx.update(&buf[..read]);
    }
    let digest = ctx.finish();
    Some(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// What the tool dispatcher calls
// ---------------------------------------------------------------------------

/// The tools whose calls are worth a snapshot, and where the path is.
///
/// Reading is not here on purpose: `read_file` cannot destroy anything, and a snapshot per read
/// would turn a cheap session into a git commit per question.
fn mutating_path(name: &str, args: &Value) -> Option<PathBuf> {
    match name {
        "write_file" | "patch" => args.get("path").and_then(Value::as_str).map(PathBuf::from),
        _ => None,
    }
}

/// Take the snapshot a call needs before it runs, from the dispatcher — the one place every call
/// passes, so no tool can forget it and the model cannot skip it.
///
/// Runs on a blocking thread: a snapshot of a large tree is seconds of `git add`, and an async
/// task must not be the thing that stalls waiting for it.
pub async fn before_call(cp: std::sync::Arc<Checkpoints>, name: &str, args: &Value) {
    if !cp.enabled() {
        return;
    }
    let path = mutating_path(name, args);
    let destructive = name == "shell"
        && args
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| crate::risk::danger(command).is_some());
    if path.is_none() && !destructive {
        return;
    }
    let reason = match name {
        "shell" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            format!(
                "before shell: {}",
                command.chars().take(60).collect::<String>()
            )
        }
        other => format!("before {other}"),
    };
    let workspace = cp.workspace.clone();
    let target = path;
    let taken = tokio::task::spawn_blocking(move || match target {
        Some(path) => {
            // A relative path is resolved against the workspace, the same way the tool resolves it.
            let abs = if path.is_absolute() {
                path
            } else {
                workspace.join(path)
            };
            cp.capture_file(&abs, &reason)
        }
        // A shell command can touch anything under the workspace; without a path to resolve,
        // the workspace itself is the project.
        None => cp.capture(&workspace, &reason),
    })
    .await
    .unwrap_or(false);
    if taken {
        tracing::debug!(tool = name, "checkpoint taken");
    }
}

/// Record what a call that landed actually wrote, so a later safe restore can tell the agent's
/// content from a person's edit.
pub fn after_call(cp: &Checkpoints, name: &str, args: &Value, failed: bool) {
    if failed || !cp.enabled() {
        return;
    }
    let Some(path) = mutating_path(name, args) else {
        return;
    };
    let abs = if path.is_absolute() {
        path
    } else {
        cp.workspace.join(path)
    };
    cp.record_agent_write(&abs);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("eclipse-cp-{tag}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            // A marker, so the directory is its own project and the walk stops here.
            fs::write(path.join("Cargo.toml"), "[package]\nname = \"t\"\n").unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn store_for(tag: &str) -> (Temp, Arc<Checkpoints>) {
        let work = Temp::new(tag);
        let base = work.0.join(".store");
        let cfg = CheckpointsConfig {
            enabled: true,
            max_snapshots: 20,
            max_total_size_mb: 0,
            max_file_size_mb: 10,
            retention_days: 0,
            min_interval_hours: 0,
        };
        let cp = Arc::new(Checkpoints::new(&cfg, base, work.0.clone()));
        (work, cp)
    }

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// The whole point: the bytes a write replaced are still there afterwards, and the listing
    /// names the tool that was about to change them.
    #[test]
    fn a_snapshot_keeps_the_content_an_edit_is_about_to_replace() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("keeps");
        let file = work.0.join("config.toml");
        fs::write(&file, "keep = 1\n").unwrap();

        assert!(cp.capture_file(&file, "before write_file"));
        fs::write(&file, "gone = 2\n").unwrap();

        let entries = cp.list(&work.0);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].reason, "before write_file");

        cp.restore(&work.0, "1", None, false).expect("restore");
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep = 1\n");
    }

    /// One snapshot per directory per model round: five edits in one reply are one checkpoint,
    /// and the next reply is another.
    #[test]
    fn a_round_takes_one_snapshot_per_directory() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("dedup");
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        assert!(cp.capture_file(&file, "first"));
        fs::write(&file, "two\n").unwrap();
        assert!(
            !cp.capture_file(&file, "second"),
            "same round, same directory"
        );
        cp.new_turn();
        assert!(
            cp.capture_file(&file, "third"),
            "a new round is a new snapshot"
        );
        assert_eq!(cp.list(&work.0).len(), 2);
    }

    /// A snapshot identical to the last one writes no commit: an idle turn costs nothing.
    #[test]
    fn a_snapshot_with_no_changes_writes_no_commit() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("noop");
        let file = work.0.join("a.txt");
        fs::write(&file, "same\n").unwrap();
        assert!(cp.capture_file(&file, "first"));
        cp.new_turn();
        assert!(!cp.capture_file(&file, "second"));
        assert_eq!(cp.list(&work.0).len(), 1);
    }

    /// Safe restore keeps a file a person edited after the agent wrote it, and says so.
    #[test]
    fn a_safe_restore_keeps_a_hand_edit_and_names_it() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("safe");
        let file = work.0.join("notes.md");
        fs::write(&file, "agent's version\n").unwrap();
        assert!(cp.capture_file(&file, "before patch"));

        // The agent's own write is recorded, then the person types over it.
        fs::write(&file, "agent's edit\n").unwrap();
        cp.record_agent_write(&file);
        fs::write(&file, "the person's paragraph\n").unwrap();

        let report = cp.restore(&work.0, "1", None, false).expect("restore");
        assert!(report.restored.is_empty(), "{report:?}");
        assert_eq!(report.skipped, vec!["notes.md".to_string()]);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "the person's paragraph\n"
        );
    }

    /// `--all` is the caller saying it meant the whole tree, hand-edits included.
    #[test]
    fn a_full_restore_overwrites_the_hand_edit() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("all");
        let file = work.0.join("notes.md");
        fs::write(&file, "original\n").unwrap();
        assert!(cp.capture_file(&file, "before patch"));
        fs::write(&file, "the person's paragraph\n").unwrap();
        let report = cp.restore(&work.0, "1", None, true).expect("restore");
        assert_eq!(report.restored, vec!["notes.md".to_string()]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "original\n");
    }

    /// Build output and secrets stay out of the store: a snapshot is the project, not its
    /// artifacts and not its keys.
    #[test]
    fn build_output_secrets_and_vcs_metadata_are_never_captured() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("excludes");
        fs::create_dir_all(work.0.join("target/debug")).unwrap();
        fs::write(work.0.join("target/debug/binary"), "big").unwrap();
        fs::write(work.0.join(".env"), "TOKEN=secret\n").unwrap();
        fs::write(work.0.join("keep.txt"), "kept\n").unwrap();
        let file = work.0.join("keep.txt");
        assert!(cp.capture_file(&file, "first"));

        let store = cp.store();
        let refname = format!("refs/eclipse/{}", project_hash(&work.0));
        let out = git(
            &store,
            &work.0,
            None,
            &["ls-tree", "-r", "--name-only", "-z", refname.as_str()],
        )
        .expect("ls-tree");
        let tracked = String::from_utf8_lossy(&out.stdout);
        let names: Vec<&str> = tracked.split('\0').filter(|s| !s.is_empty()).collect();
        assert!(names.contains(&"keep.txt"), "{names:?}");
        assert!(!names.iter().any(|n| n.starts_with("target/")), "{names:?}");
        assert!(!names.contains(&".env"), "{names:?}");
    }

    /// The cap is enforced by moving the ref forward: the newest snapshots survive, the oldest
    /// become unreachable.
    #[test]
    fn the_snapshot_cap_keeps_the_newest_and_drops_the_oldest() {
        if !git_available() {
            return;
        }
        let work = Temp::new("cap");
        let cfg = CheckpointsConfig {
            enabled: true,
            max_snapshots: 2,
            max_total_size_mb: 0,
            max_file_size_mb: 10,
            retention_days: 0,
            min_interval_hours: 0,
        };
        let cp = Checkpoints::new(&cfg, work.0.join(".store"), work.0.clone());
        let file = work.0.join("a.txt");
        for i in 0..4 {
            fs::write(&file, format!("v{i}\n")).unwrap();
            cp.new_turn();
            assert!(cp.capture_file(&file, "edit"));
        }
        let entries = cp.list(&work.0);
        assert_eq!(entries.len(), 2, "{entries:?}");
    }

    /// A file in a directory with no marker is its own project; a marker above it wins.
    #[test]
    fn the_project_root_is_the_nearest_marker() {
        let work = Temp::new("walk");
        let nested = work.0.join("crates/inner");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("lib.rs");
        fs::write(&file, "fn main() {}\n").unwrap();
        assert_eq!(workdir_for(&file).unwrap(), work.0);

        let lone = std::env::temp_dir().join(format!("eclipse-lone-{}", std::process::id()));
        fs::create_dir_all(&lone).unwrap();
        let file = lone.join("x.txt");
        fs::write(&file, "x").unwrap();
        assert_eq!(workdir_for(&file).unwrap(), lone);
        let _ = fs::remove_dir_all(&lone);
    }

    /// The home directory is never a project: a snapshot of it would be a snapshot of the
    /// machine.
    #[test]
    fn the_home_directory_is_refused_as_too_broad() {
        if let Ok(home) = std::env::var("HOME") {
            assert!(too_broad(&PathBuf::from(home)));
        }
        assert!(too_broad(Path::new("/")));
    }

    /// A path that climbs out of the working directory is refused at restore: the store holds
    /// relative paths and nothing may resolve outside the tree it was taken from.
    #[test]
    fn a_path_that_climbs_out_is_refused() {
        assert!(is_safe_relative("src/main.rs"));
        assert!(!is_safe_relative("../etc/passwd"));
        assert!(!is_safe_relative("/etc/passwd"));
        assert!(!is_safe_relative(""));
    }
}
