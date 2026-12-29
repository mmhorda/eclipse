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

/// Trailer naming one file the size cap left out of a snapshot, one line per file.
///
/// A snapshot that silently lacks a file is a snapshot that lies about the tree; naming the file
/// on the commit is what lets `checkpoints list` say so.
pub const SKIPPED: &str = "Eclipse-Skipped";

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

/// `take`'s answer when the tree already matches the newest snapshot: there is nothing new to
/// record. Not a failure — the newest snapshot *is* the tree as it stands — but it is worth its own
/// name, because `restore` has to tell it apart from a snapshot it could not take (#1364): the
/// before-rollback snapshot of an unedited tree answers this, and refusing the rollback over it
/// made going back to an older snapshot impossible exactly when nothing had been touched since.
const UNCHANGED: &str = "no changes since the last snapshot";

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
    /// Files the size cap left out of this snapshot, named so a listing can say it is partial.
    pub skipped: Vec<String>,
}

/// One snapshot commit, as `prune` needs it to write the kept ones again.
struct Commit {
    hash: String,
    tree: String,
    taken_at: i64,
    message: String,
}

/// What a restore did, in the words a terminal prints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restored {
    /// Files put back from the snapshot.
    pub restored: Vec<String>,
    /// Files the rollback deleted. Only `--all` deletes: a safe rollback never does, because a
    /// deletion is the one outcome with nothing on disk to undo it.
    pub removed: Vec<String>,
    /// Files left alone because the agent did not write them last (or they were edited since).
    pub skipped: Vec<String>,
    /// The project had no record of what the agent wrote — a session that only used `shell`, or a
    /// ledger a crash truncated — so a hand edit is indistinguishable from the agent's.
    pub unknown_provenance: bool,
}

/// What a checkpoint store held for a path before a call wrote it (`#1611`).
///
/// A surface may say "all added" only when it can see that there was nothing. This is that
/// question answered once, here, rather than guessed at by three renderers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Before {
    /// No copy, and no way to tell whether one existed: the store is off, this project has never
    /// been snapshotted, or git refused. Nothing may be claimed — a rewrite drawn as all
    /// additions is the lie this type exists to prevent.
    Unknown,
    /// The newest pre-write snapshot has no entry for the path: the call created the file.
    Absent,
    /// The store's own unified diff between its copy and the file as it is now. Empty when the
    /// call wrote exactly what was already there.
    Diff(String),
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
        self.take_with(dir, reason, taken_at, true)
    }

    /// [`Self::take`], with the per-project prune and the store sweep it ends in made optional.
    ///
    /// `#2225`: `restore_with` snapshots the tree it is about to overwrite, and that snapshot must
    /// not prune. `max_snapshots` can drop the very commit the rollback is about to check out from
    /// `refs/eclipse/<hash>`, and `maybe_sweep`'s `gc --prune=now` then deletes it before
    /// `git checkout` names it. The caller runs [`Self::sweep_after_write`] once the checkout is
    /// done instead.
    fn take_with(
        &self,
        dir: &Path,
        reason: &str,
        taken_at: i64,
        sweep: bool,
    ) -> Result<(), String> {
        let store = self.store();
        self.init()?;
        if count_files(dir) > MAX_FILES {
            return Err(format!("{MAX_FILES} files or more in {}", dir.display()));
        }
        let hash = project_hash(dir);
        let refname = format!("refs/eclipse/{hash}");
        // One writer per project at a time. Two threads of one run shared a temp index name and
        // a ledger temp path, so the loser's rename could fail with `ENOENT` (#931).
        let lock = ProjectLock::acquire(&self.base, &hash)?;
        // The store lock is what keeps a sweep's `gc --prune=now` off the blobs this snapshot is
        // about to write: they are unreachable until `update-ref` lands below. Shared, so two
        // projects still snapshot in parallel (#971).
        let store_lock = StoreLock::acquire(&self.base, LockMode::Shared)?;
        let tip = self.rev(dir, &refname)?;

        // A throwaway index per snapshot: seeding a long-lived one from the ref drifts as soon
        // as an exclusion changes, and a stale index stages nothing while reporting success.
        let dirs = self.base.join("indexes");
        fs::create_dir_all(&dirs).map_err(|e| e.to_string())?;
        let index = unique_temp(&dirs, &format!("{hash}-take"));
        let _index = TempPath(index.clone());
        if let Some(tip) = tip.as_deref() {
            // A `read-tree` that did not run leaves this index empty or stale, and the snapshot
            // below would then describe a tree the project never had (#970).
            git_ok(&store, dir, Some(&index), &["read-tree", tip])?;
        }

        // What not to stage is decided *before* git reads it: `git add` writes every file into
        // the object store, so unstaging an oversize one afterwards leaves the blob behind
        // (#930). `drop_oversize` below stays as the assertion for a file that grew in between.
        let oversize = if self.max_file_size_mb > 0 {
            self.oversize_paths(&store, dir, &index)?
        } else {
            Vec::new()
        };

        let add = self.add_args(dir, &oversize);
        let staged = git(&store, dir, Some(&index), &add).map_err(|e| e.to_string())?;
        if !staged.status.success() {
            return Err(String::from_utf8_lossy(&staged.stderr).trim().to_string());
        }
        if self.max_file_size_mb > 0 {
            drop_oversize(&store, dir, &index, self.max_file_size_mb)?;
        }
        if tip.is_none() {
            // Nothing staged and no history: an empty project is not a snapshot worth writing.
            let listed = git(&store, dir, Some(&index), &["ls-files", "--cached", "-z"])
                .map_err(|e| e.to_string())?;
            if !listed.status.success() {
                return Err(String::from_utf8_lossy(&listed.stderr).trim().to_string());
            }
            if String::from_utf8_lossy(&listed.stdout)
                .trim_matches('\0')
                .is_empty()
            {
                return Err("nothing to snapshot".into());
            }
        }
        if let Some(tip) = tip.as_deref() {
            // Three-way, as `diff-index --quiet` documents it: 0 is the same, 1 is "they differ",
            // and anything else is the git itself failing — which used to fall through as "they
            // differ" and snapshot a store mid-failure (#970).
            let args = ["diff-index", "--cached", "--quiet", tip];
            let cmp = git(&store, dir, Some(&index), &args)
                .map_err(|e| format!("git {}: {e}", command_line(&args)))?;
            match cmp.status.code() {
                Some(0) => return Err(UNCHANGED.into()),
                Some(1) => {}
                _ => return Err(git_failed(&args, &cmp)),
            }
        }

        let tree =
            stdout(git(&store, dir, Some(&index), &["write-tree"]).map_err(|e| e.to_string())?)
                .ok_or_else(|| "write-tree produced no tree".to_string())?;
        // The files the cap left out are named on the commit, so a listing can say the snapshot
        // is missing them rather than describing a tree that never had them (#930).
        let mut message = format!("{}\n", one_line(reason));
        for rel in &oversize {
            message.push_str(&format!("\n{SKIPPED}: {rel}"));
        }
        message.push_str(&format!("\n\n{TAKEN_AT}: {taken_at}.000000"));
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
        let commit = stdout(
            git_with_env(
                &store,
                dir,
                Some(&index),
                &commit_args,
                &[
                    ("GIT_AUTHOR_DATE", &format!("{taken_at} +0000")),
                    ("GIT_COMMITTER_DATE", &format!("{taken_at} +0000")),
                ],
            )
            .map_err(|e| e.to_string())?,
        )
        .ok_or_else(|| "commit-tree produced no commit".to_string())?;
        let mut update = vec!["update-ref", refname.as_str(), commit.as_str()];
        if let Some(tip) = tip.as_deref() {
            update.push(tip);
        }
        let updated = git(&store, dir, None, &update).map_err(|e| e.to_string())?;
        if !updated.status.success() {
            return Err(String::from_utf8_lossy(&updated.stderr).trim().to_string());
        }
        // Every object this snapshot wrote is named by the ref now, so the sweep may prune again.
        drop(store_lock);
        self.record_project(dir, &hash);
        // Released before the sweep: `prune` takes the same lock, and a lock never nests.
        drop(lock);
        if sweep {
            self.sweep_after_write(dir);
        }
        Ok(())
    }

    /// The per-project cap and the throttled store sweep, after a snapshot or a restore has
    /// finished writing.
    ///
    /// The per-project cap is cheap (one log call) and is what keeps a long session's store
    /// linear; the store-wide sweep costs a `du` and a possible `gc`, so it is throttled. A
    /// per-project cap that cannot be enforced is a warning, not the edit's failure.
    fn sweep_after_write(&self, dir: &Path) {
        if let Err(why) = self.prune_project(dir) {
            tracing::warn!(why, "checkpoint store prune failed");
        }
        self.maybe_sweep();
    }

    /// The files the size cap leaves out, decided before `git add` reads them.
    ///
    /// `ls-files -m -o` is the cheap superset: modified tracked files, which were under the cap
    /// when they entered and may have grown since, and untracked ones, which git has not seen at
    /// all. Reading a length here is a stat, not a hash — the bytes are only read by the `add`
    /// that no longer sees them.
    fn oversize_paths(
        &self,
        store: &Path,
        dir: &Path,
        index: &Path,
    ) -> Result<Vec<String>, String> {
        let cap = self.max_file_size_mb.saturating_mul(1024 * 1024);
        let out = git(
            store,
            dir,
            Some(index),
            &["ls-files", "-m", "-o", "--exclude-standard", "-z"],
        )
        .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        let mut oversize = Vec::new();
        for rel in String::from_utf8_lossy(&out.stdout).split('\0') {
            if rel.is_empty() || !is_safe_relative(rel) {
                continue;
            }
            // `metadata` on purpose: a link to a huge file is just as much a huge thing to copy
            // into the store as the file itself.
            if fs::metadata(dir.join(rel)).is_ok_and(|meta| meta.len() > cap) {
                oversize.push(rel.to_string());
            }
        }
        oversize.sort();
        Ok(oversize)
    }

    /// `git add -A` over the working directory, minus a store that lives inside it and minus the
    /// files the size cap refuses.
    ///
    /// The store sits under `state/checkpoints`, which is inside `~/.eclipse` — a workspace that
    /// is the home directory itself would otherwise stage the previous snapshot's packfiles into
    /// the next one and grow by its own size every time.
    fn add_args(&self, dir: &Path, oversize: &[String]) -> Vec<String> {
        let mut args = vec![
            "add".to_string(),
            "-A".to_string(),
            "--".to_string(),
            ".".to_string(),
        ];
        if let Some(rel) = relative_inside(&self.base, dir) {
            args.push(format!(":(exclude){rel}"));
        }
        // `literal` because a file name may carry a glob character, and the exclusion has to
        // name that one file and not a pattern.
        for rel in oversize {
            args.push(format!(":(exclude,literal){rel}"));
        }
        args
    }

    /// Remember which directory a project hash names, so the sweep can list and age it.
    ///
    /// git holds the snapshots and nothing about the directory they were taken from, and a record
    /// nothing writes is what left `store/projects/` empty and every cap that reads it dead
    /// (#928). Best effort: a snapshot that landed is worth more than its bookkeeping.
    fn record_project(&self, dir: &Path, hash: &str) {
        let path = self.store().join("projects").join(format!("{hash}.json"));
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let document = json!({
            "workdir": dir.to_string_lossy(),
            "ref": format!("refs/eclipse/{hash}"),
            "updated_at": now_secs(),
        });
        let Ok(text) = serde_json::to_string(&document) else {
            return;
        };
        // The rename is the only mutation of the final path, so a run killed mid-write leaves the
        // old record or the new one and never half of both (#973). A truncated record parses as
        // nothing, and every reader — `status`, retention, the size cap — skipped it in silence.
        let tmp = unique_temp(parent, "project");
        let _guard = TempPath(tmp.clone());
        if fs::write(&tmp, text).is_err() {
            return;
        }
        let _ = fs::rename(&tmp, &path);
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
        self.list_dir_checked(dir).unwrap_or_default()
    }

    /// The snapshots of `dir`, or `None` when git refused the question.
    ///
    /// `#2854`: `None` and "no snapshots yet" are different answers — the first says nothing may
    /// be claimed about what was there, the second says the store staged nothing. Collapsing both
    /// into an empty `Vec` is what let an overwrite of an existing file read as all-additions when
    /// `git log` failed.
    fn list_dir_checked(&self, dir: &Path) -> Option<Vec<Entry>> {
        if !self.store().join("HEAD").exists() {
            return Some(Vec::new());
        }
        let hash = project_hash(dir);
        let refname = format!("refs/eclipse/{hash}");
        let store = self.store();
        let out = git(
            &store,
            dir,
            None,
            &[
                "--no-pager",
                "log",
                "--format=%H%x1f%s%x1f%ct%x1f%B%x1e",
                "-n",
                &self.max_snapshots.to_string(),
                refname.as_str(),
            ],
        )
        .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(parse_log(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Every project the store knows about: `(directory, snapshots)`.
    ///
    /// The records under `store/projects/` are the only place the directory behind a project hash
    /// exists; a record whose directory is gone is dropped rather than listed forever, so the
    /// sweep cannot keep failing on it.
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
            let dir = PathBuf::from(dir);
            if !dir.is_dir() {
                // A record is not deleted by a reader — `status` reaches this, and a directory that
                // is merely unmounted would lose its history for good (#992). `prune` ages the
                // orphan out, ref and record together.
                continue;
            }
            let count = self.list_dir(&dir).len();
            out.push((dir, count));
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
    ///
    /// The diff is computed through a throwaway index seeded from the snapshot, which is not an
    /// optimisation but a correctness fix (`#1611`): the store keeps no index of its own — every
    /// snapshot was staged into a temporary one (`take`) — and `git diff <commit>` reads the work
    /// tree *through* an index. With none, git finds nothing tracked on the work-tree side and
    /// reports every file the snapshot holds as **deleted**, which is the shape a `write_file`
    /// preview would then draw: a rewrite of a whole file, in red, on every surface.
    ///
    /// `#2709`: when the caller names one file, the index holds **one entry** — that file's blob
    /// from the snapshot — instead of the whole tree. Seeding the full index made `git diff` stat
    /// every tracked path in the project to decide what differed, and the index is thrown away
    /// after the call (`TempPath`), so nothing was ever cached: on a project of 31,801 files one
    /// one-file diff cost 4.7 s, and a session page paid it once per stored `write_file` row.
    /// With the single entry the same diff is 0.00 s and byte-identical, paths and all.
    pub fn diff(&self, workdir: &Path, rev: &str, file: Option<&str>) -> Result<String, String> {
        let dir = fs::canonicalize(workdir).map_err(|e| e.to_string())?;
        let commit = self.resolve(&dir, rev)?;
        let store = self.store();
        let indexes = self.base.join("indexes");
        fs::create_dir_all(&indexes).map_err(|e| e.to_string())?;
        let index = unique_temp(&indexes, &format!("{}-diff", project_hash(&dir)));
        let _guard = TempPath(index.clone());
        match file {
            Some(rel) => {
                // Empty index + the one entry. A path the snapshot does not hold adds no entry,
                // which is the same state as "the snapshot has nothing here" and diffs as an
                // addition from the work tree.
                git_ok(&store, &dir, Some(&index), &["read-tree", "--empty"])?;
                if let Some((mode, blob)) = self.blob_at(&store, &commit, rel)? {
                    git_ok(
                        &store,
                        &dir,
                        Some(&index),
                        &[
                            "update-index",
                            "--add",
                            "--cacheinfo",
                            &format!("{mode},{blob},{rel}"),
                        ],
                    )?;
                }
            }
            None => {
                git_ok(&store, &dir, Some(&index), &["read-tree", commit.as_str()])?;
            }
        }
        let mut args = vec!["--no-pager", "diff", commit.as_str()];
        if let Some(file) = file {
            args.push("--");
            args.push(file);
        }
        let out = git(&store, &dir, Some(&index), &args).map_err(|e| e.to_string())?;
        // A non-zero exit is git failing to compute the diff (a missing object, a bad path), not
        // "nothing changed": the empty stdout must not become the answer (#934).
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if why.is_empty() {
                format!(
                    "git diff exited {} for snapshot {commit}",
                    out.status.code().unwrap_or(-1)
                )
            } else {
                why
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// What this store held for `file` before the call that is writing it now (`#1611`).
    ///
    /// This is the question a surface has to answer before it may draw a write as a diff. A new
    /// file really is all additions — but a *rewrite* shown as all additions is a lie, and the
    /// difference between the two is a fact only the store can settle:
    ///
    /// * [`Before::Absent`] — no snapshot of this project holds the path, so there was no file to
    ///   lose. A caller may draw the content as additions.
    /// * [`Before::Diff`] — the snapshot holds a copy, and this is the store's own unified diff
    ///   between that copy and the file as it is on disk now. Parse it; never count it by hand.
    /// * [`Before::Unknown`] — the store is off, the path is one it deliberately ignores, or git
    ///   refused. Nothing may be claimed about what was there.
    ///
    /// An empty store is an answer, not a shrug (`#1611`): `take` stages the *whole project*, so a
    /// store with no snapshot in it staged nothing — and a file the store would have staged, that
    /// is not there now, was not there then. Reading that as `Absent` is what lets a first write in
    /// a fresh project draw its additions instead of falling back to a sentence; the reading it
    /// cannot make is a path `excluded` skips, which stays `Unknown` rather than becoming a free
    /// all-green.
    ///
    /// Dedup is per turn (`first_this_round`), which is why the newest snapshot is used whatever
    /// wrote it (a `shell` call earlier in the turn snapshots the same directory) and why a second
    /// write to one file in a turn diffs against the copy taken before the *first*: that is the
    /// truth of the store, and a caller says so rather than dressing it up.
    pub fn before_write(&self, file: &Path) -> Before {
        // `#2286`: an off store claims nothing, whatever happens to be on disk under it. The diff
        // arm below is the one that cannot make the decision for itself — a snapshot already in the
        // store would answer `Diff` on a store whose own doc says `Unknown`.
        if !self.enabled {
            return Before::Unknown;
        }
        // The path as the tool resolved it: a relative argument is against the workspace, exactly
        // as `before_call` resolves it for the snapshot this is reading back.
        let absolute = if file.is_absolute() {
            file.to_path_buf()
        } else {
            self.workspace.join(file)
        };
        let absolute = fs::canonicalize(&absolute).unwrap_or(absolute);
        let Some(dir) = workdir_for(&absolute) else {
            return Before::Unknown;
        };
        // The path as the store knows it: relative to the project root, which is what `git diff`
        // and `git ls-tree` take beside `--work-tree`.
        let Ok(rel) = absolute.strip_prefix(&dir) else {
            return Before::Unknown;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        // `#2663`: `capture_at` refuses a `too_broad` directory outright, so the store is always
        // empty there — reading that empty listing as "fresh project, no file" turned an overwrite
        // of an existing `$HOME/notes.txt` into an all-additions diff.
        if too_broad(&dir) {
            return Before::Unknown;
        }
        // `#2854`: and the same for a directory `capture_at` declines for its size. `MAX_FILES` is
        // the other way the store is *always* empty, so the empty listing must not become
        // `Absent` — that turned an overwrite in a 50k-file repository into all additions.
        if count_files(&dir) > MAX_FILES {
            return Before::Unknown;
        }
        // `#2854`: a `git log` that failed is not "no snapshots yet" either. `list` answers an
        // empty `Vec` for both, and the empty one was read as `Absent` — so a store that could not
        // be read claimed there was nothing there to lose.
        let Some(entries) = self.list_dir_checked(&dir) else {
            return Before::Unknown;
        };
        let Some(entry) = entries.into_iter().next() else {
            let ignored = rel.split('/').any(excluded);
            return if self.enabled && !ignored {
                Before::Absent
            } else {
                Before::Unknown
            };
        };
        // An existing snapshot says nothing about a path the store *chose* to leave out: an
        // `EXCLUDES` match or an oversize skip is missing from the snapshot by design, so a
        // missing copy must not become the all-additions answer for a `.env` or a `.log` that was
        // there all along (`#1923`).
        let ignored = rel.split('/').any(excluded) || entry.skipped.iter().any(|s| s == &rel);
        match self.copied(&dir, &entry.hash, &rel) {
            // Nothing of this path in the snapshot: the write created it.
            Ok(false) if !ignored => Before::Absent,
            Ok(false) => Before::Unknown,
            Ok(true) => match self.diff(&dir, &entry.hash, Some(&rel)) {
                Ok(text) if !text.trim().is_empty() => Before::Diff(text),
                // The copy is there and the tree matches it: the write changed nothing. An empty
                // diff is the honest answer, and the caller draws no rows for it.
                Ok(_) => Before::Diff(String::new()),
                Err(_) => Before::Unknown,
            },
            Err(_) => Before::Unknown,
        }
    }

    /// Whether a snapshot holds `rel`: `ls-tree` prints the entry when it does.
    ///
    /// A non-zero exit is git failing, not a missing path — `cat-file -e` cannot tell those apart,
    /// and reading a broken store as "the file was new" is exactly the false all-green this
    /// distinction exists to prevent.
    fn copied(&self, dir: &Path, commit: &str, rel: &str) -> Result<bool, String> {
        let out = git(
            &self.store(),
            dir,
            None,
            &["ls-tree", "-z", commit, "--", rel],
        )
        .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(!out.stdout.is_empty())
    }

    /// The mode and blob hash a snapshot holds for one path, or `None` when it holds nothing there.
    ///
    /// One indexed `ls-tree` of one path — no work-tree read, no index. It is what lets [`diff`]
    /// seed a single-entry index instead of the whole tree (`#2709`).
    ///
    /// `#2855`: the mode comes back with the hash. `update-index --cacheinfo` needs it, and a
    /// hardcoded `100644` made an executable (`100755`) entry in the snapshot diff against a
    /// regular file the moment a store read the mode from its index instead of the work tree
    /// (`core.filemode = false`) — a mode change on a file nobody touched.
    fn blob_at(
        &self,
        store: &Path,
        commit: &str,
        rel: &str,
    ) -> Result<Option<(String, String)>, String> {
        let out = git(
            store,
            Path::new("."),
            None,
            &["ls-tree", "-z", commit, "--", rel],
        )
        .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        // `<mode> <type> <hash>\t<path>\0`; an empty stdout is the path not being in the snapshot.
        let text = String::from_utf8_lossy(&out.stdout);
        let Some(entry) = text.split('\0').find(|r| !r.is_empty()) else {
            return Ok(None);
        };
        let mut meta = entry
            .split('\t')
            .next()
            .unwrap_or_default()
            .split_whitespace();
        let (mode, hash) = (
            meta.next().unwrap_or_default().to_string(),
            meta.nth(1).unwrap_or_default().to_string(),
        );
        if mode.is_empty() || hash.is_empty() {
            return Ok(None);
        }
        Ok(Some((mode, hash)))
    }

    // ------------------------------------------------------------------
    // Restore
    // ------------------------------------------------------------------

    /// Put a snapshot back.
    ///
    /// Safe mode (the default) rewrites a file only when the snapshot holds it and its current
    /// content still matches the sha256 the agent recorded — anything a person edited afterwards is
    /// skipped and named. A file the snapshot never held is **never deleted** without `all`; that
    /// path used to run in safe mode too, which is how a rollback came to delete work the person
    /// made themselves (#988).
    ///
    /// Before anything changes, the current tree is snapshotted (`before rollback`), so a rollback
    /// is itself reversible. `dry_run` reports what would happen and touches nothing.
    pub fn restore(
        &self,
        workdir: &Path,
        rev: &str,
        file: Option<&str>,
        all: bool,
    ) -> Result<Restored, String> {
        self.restore_with(workdir, rev, file, all, false)
    }

    /// What [`restore`](Self::restore) would do, without doing it.
    pub fn restore_plan(
        &self,
        workdir: &Path,
        rev: &str,
        file: Option<&str>,
        all: bool,
    ) -> Result<Restored, String> {
        self.restore_with(workdir, rev, file, all, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_with(
        &self,
        workdir: &Path,
        rev: &str,
        file: Option<&str>,
        all: bool,
        dry_run: bool,
    ) -> Result<Restored, String> {
        let dir = fs::canonicalize(workdir).map_err(|e| e.to_string())?;
        let commit = self.resolve(&dir, rev)?;
        let store = self.store();
        let hash = project_hash(&dir);
        // The ledger and the ref are read-modify-written here, so this holds the lock a snapshot
        // takes (#931).
        let _lock = ProjectLock::acquire(&self.base, &hash)?;
        let dirs = self.base.join("indexes");
        fs::create_dir_all(&dirs).map_err(|e| e.to_string())?;
        let index = unique_temp(&dirs, &format!("{hash}-restore"));
        let _index = TempPath(index.clone());

        // What the snapshot holds, decided before staging so the oversize exclusion can tell a
        // new blob from a file a rollback has to put back.
        git_ok(&store, &dir, Some(&index), &["read-tree", commit.as_str()])?;
        let in_snapshot = self.paths_in(&store, &dir, &commit)?;
        // Stage the current tree into a throwaway index seeded from the snapshot: the name-only
        // diff against the commit is then exactly "what changed since", new files included.
        let changed = (|| -> Result<Vec<String>, String> {
            // The same exclusions `take` decides before git reads anything, and for the same
            // reason: `git add` writes every file into the object store, so an untracked artefact
            // over the cap would be hashed into a store the cap exists to keep it out of (#974).
            // Excluding an oversize path is about keeping a *new* blob out of the store. A path the
            // snapshot already holds is a file a rollback must put back, so the cap does not apply
            // to it — skipping it here made `restore` do nothing and then say nothing differed
            // (#991).
            let oversize: Vec<String> = if self.max_file_size_mb > 0 {
                self.oversize_paths(&store, &dir, &index)?
                    .into_iter()
                    .filter(|p| !in_snapshot.contains(p))
                    .collect()
            } else {
                Vec::new()
            };
            let add = self.add_args(&dir, &oversize);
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
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            Ok(String::from_utf8_lossy(&out.stdout)
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect())
        })();
        let changed = changed?;

        let ledger = self.load_ledger(&dir);
        // An empty ledger means nothing was ever recorded as the agent's — a session that only used
        // `shell`, or a ledger a crash truncated. Putting back a file the snapshot holds is still
        // what a rollback means, but a *deletion* on that basis would be a guess about provenance
        // with nothing to undo it, so a deletion needs `--all`.
        let nothing_recorded = ledger.is_empty();
        let mut report = Restored {
            unknown_provenance: nothing_recorded,
            ..Restored::default()
        };
        let mut put_back: Vec<String> = Vec::new();
        let mut remove: Vec<String> = Vec::new();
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
            let held = in_snapshot.contains(&rel);
            // A file the snapshot holds is what a rollback is for. One it does not hold is a
            // deletion, and only `--all` may ask for that.
            if !(all || untouched || (nothing_recorded && held)) {
                report.skipped.push(rel);
                continue;
            }
            if held {
                put_back.push(rel.clone());
                report.restored.push(rel);
            } else if all {
                remove.push(rel.clone());
                report.removed.push(rel);
            } else {
                report.skipped.push(rel);
            }
        }
        report.restored.sort();
        report.removed.sort();
        if dry_run {
            report.skipped.sort();
            return Ok(report);
        }
        if put_back.is_empty() && remove.is_empty() {
            report.skipped.sort();
            return Ok(report);
        }
        // The tree as it is now, before anything is rewritten: a rollback that is regretted is
        // undone by rolling back to this snapshot. `take` acquires the project lock this function
        // holds, so it runs in the window where that lock is free.
        drop(_lock);
        // `#1364`: "no changes since the last snapshot" is not a reason to refuse a rollback — it
        // means the newest snapshot already holds the tree as it stands, which is the same thing the
        // snapshot taken here would have recorded. Every other failure still stops the restore
        // before a byte is rewritten, because a rollback that cannot be undone is not one to start.
        // `#2225`: the snapshot taken here must not prune. `max_snapshots` may drop `commit` —
        // the one the checkout below names — from `refs/eclipse/<hash>`, and the sweep that follows
        // would `gc --prune=now` it. Both run after the checkout instead.
        match self.take_with(&dir, "before rollback", now_secs(), false) {
            Ok(()) => {}
            Err(why) if why == UNCHANGED => {}
            Err(why) => {
                return Err(format!(
                    "could not record a snapshot before rolling back, so nothing was changed: {why}"
                ))
            }
        }
        let _lock = ProjectLock::acquire(&self.base, &hash)?;

        // The same throwaway index, so a checkout cannot collide with a concurrent snapshot on the
        // store's own `index.lock` (#931).
        if !put_back.is_empty() {
            let mut args = vec!["checkout", commit.as_str(), "--"];
            args.extend(put_back.iter().map(String::as_str));
            let out = git(&store, &dir, Some(&index), &args).map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
        }
        // `#1695`: a deletion that fails half-way used to return before the ledger was written, so
        // the disk was rolled back and the ledger still described the tree as it was. The next safe
        // restore then read the rollback's own work as somebody's hand-edit and skipped it. Deleting
        // stops at the first failure, but what was deleted is recorded before the error is returned.
        let mut deleted: Vec<String> = Vec::new();
        let mut failure: Option<String> = None;
        for rel in &remove {
            let path = dir.join(rel);
            // `#1793`: only a path this loop took off the disk is a deletion. A path that is now a
            // directory (a gitlink checked out as one), or one that cannot be stat-ed at all, was
            // skipped — and the ledger used to drop it anyway, so the next safe restore read a
            // tree the ledger no longer described.
            match removal_outcome(&path) {
                Removal::Done => deleted.push(rel.clone()),
                Removal::Skipped => {}
                Removal::Failed(why) => {
                    failure = Some(format!("{}: {why}", path.display()));
                    break;
                }
            }
        }
        // `#2484`: `report.removed` above is the plan, which `dry_run` returns. A real restore
        // reports only what the loop actually took off the disk: a directory left in place
        // (`Removal::Skipped`) was never removed and must not be listed as removed.
        report.removed = deleted.clone();
        report.removed.sort();
        // What is on disk now came from the snapshot, so the ledger has to say so: a second safe
        // restore must not read its own work as somebody's hand-edit. A ledger that cannot be
        // written fails the restore, because the next safe restore would read a ledger describing
        // a tree it is not looking at (#932).
        //
        // `#1565`: a deletion is a change to the tree as well. The guard used to name only
        // `restored`, so a `--all` rollback that deleted and put nothing back left its entries
        // behind, and the next safe restore read a file the agent had written as one that must
        // still be on disk.
        if !put_back.is_empty() || !deleted.is_empty() {
            let mut updated = ledger;
            for rel in &deleted {
                updated.remove(rel);
            }
            for rel in &put_back {
                if let Some(digest) = sha256_file(&dir.join(rel)) {
                    let mut row = Map::new();
                    row.insert("sha256".into(), Value::String(digest));
                    row.insert("ts".into(), json!(now_secs()));
                    updated.insert(rel.clone(), Value::Object(row));
                }
            }
            self.save_ledger(&dir, &updated)?;
        }
        // `#2225`: the snapshot taken before the rollback deferred its prune and sweep, so neither
        // could drop and `gc` the commit the checkout above names. They run here, outside the lock
        // `prune_project` takes.
        drop(_lock);
        self.sweep_after_write(&dir);
        if let Some(why) = failure {
            return Err(why);
        }
        report.restored.sort();
        report.skipped.sort();
        Ok(report)
    }

    /// The paths one commit holds, so a restore can tell "put this back" from "this did not exist
    /// yet".
    fn paths_in(&self, store: &Path, dir: &Path, commit: &str) -> Result<HashSet<String>, String> {
        let out = git(
            store,
            dir,
            None,
            &["ls-tree", "-r", "--name-only", "-z", commit],
        )
        .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect())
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
        let Ok(_lock) = ProjectLock::acquire(&self.base, &project_hash(&dir)) else {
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
        // Best effort: a ledger that cannot be written costs a rollback its safety, not the write
        // itself — the file this describes has already landed.
        let _ = self.save_ledger(&dir, &ledger);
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

    fn save_ledger(&self, dir: &Path, ledger: &Map<String, Value>) -> Result<(), String> {
        let path = self.ledger_path(dir);
        let Some(parent) = path.parent() else {
            return Err(format!("{} has no directory", path.display()));
        };
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let text = serde_json::to_string(&Value::Object(ledger.clone()))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // A fixed `<hash>.json.tmp` was one name for every writer in every process, so two of them
        // truncated each other's temp file (#931).
        let tmp = unique_temp(parent, "ledger");
        let _guard = TempPath(tmp.clone());
        fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
    }

    // ------------------------------------------------------------------
    // Maintenance
    // ------------------------------------------------------------------

    /// Drop snapshots past `max_snapshots`, past `retention_days`, or past the store's size cap.
    ///
    /// Returns how many commits became unreachable, and what could not be done. A failure is a
    /// sentence for the caller — a bare zero is what let a failed prune print "the store is inside
    /// its caps" (#1004).
    pub fn prune(&self) -> (usize, Vec<String>) {
        // A person asked for this one, so a store held for a few milliseconds by a snapshot is worth
        // waiting for; the background sweep in `maybe_sweep` uses the no-wait form.
        self.prune_with_wait(std::time::Duration::from_millis(500))
    }

    fn prune_with_wait(&self, wait: std::time::Duration) -> (usize, Vec<String>) {
        let store = self.store();
        let mut problems: Vec<String> = Vec::new();
        if !store.join("HEAD").exists() {
            return (0, problems);
        }
        let mut dropped = 0;
        for (dir, _) in self.projects() {
            match self.prune_project_with(&dir, true) {
                Ok(n) => dropped += n,
                Err(why) => problems.push(format!("{}: {why}", dir.display())),
            }
        }
        // A project whose directory is gone is never enumerated by the passes above, so its ref
        // holds objects nothing can reach or age out. `prune` is the one verb allowed to delete, so
        // the orphan goes here (#992).
        //
        // `#1562`: neither this call nor the `gc` below reads a work tree, and `git` runs in the
        // directory it is given — so both name the store, which exists whenever there is a HEAD.
        // They named `self.workspace`, a path a long-lived `Checkpoints` outlives as soon as the
        // project is removed, which is exactly the case this loop exists for: `ENOENT` aborted the
        // ref deletion and the `gc` (#1365 fixed the same argument in `rev`).
        for (record, hash) in self.orphans() {
            let refname = format!("refs/eclipse/{hash}");
            match git(&store, &store, None, &["update-ref", "-d", &refname]) {
                Ok(out) if out.status.success() => {
                    dropped += 1;
                    let _ = fs::remove_file(&record);
                }
                Ok(out) => problems.push(format!(
                    "`git update-ref -d {refname}`: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )),
                Err(why) => problems.push(format!("`git update-ref -d {refname}`: {why}")),
            }
        }
        if self.max_total_size_mb > 0 {
            let cap = self.max_total_size_mb.saturating_mul(1024 * 1024);
            // Oldest-first across every project until the store fits. `git` reclaims nothing until a
            // `gc` runs, so each pass drops one, reclaims, and re-measures — re-measuring a store
            // that cannot shrink walked every project down to one snapshot and still reported over
            // cap (#990).
            let mut guard = 0;
            while self.size_bytes() > cap && guard < 10_000 {
                guard += 1;
                match self.drop_oldest_anywhere() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(why) => {
                        problems.push(why);
                        break;
                    }
                }
                dropped += 1;
                match self.gc_now(&store, wait) {
                    Ok(true) => {}
                    // Another sweep holds the store: stop rather than spin on an unchanged size.
                    Ok(false) => break,
                    Err(why) => {
                        problems.push(why);
                        break;
                    }
                }
            }
        }
        if dropped > 0 {
            if let Err(why) = self.gc_now(&store, wait) {
                problems.push(why);
            }
        }
        (dropped, problems)
    }

    /// `gc --prune=now` under the store's try-exclusive lock — the call that actually frees disk.
    ///
    /// `Ok(false)` means another sweep holds the lock; that is not a failure, and the next sweep
    /// asks again.
    fn gc_now(&self, store: &Path, wait: std::time::Duration) -> Result<bool, String> {
        let deadline = std::time::Instant::now() + wait;
        let _store = loop {
            match StoreLock::acquire(&self.base, LockMode::TryExclusive) {
                Ok(lock) => break lock,
                // A snapshot in flight holds it shared. An explicit `prune` is worth a short wait:
                // returning "nothing to prune" because a write 5 ms older was still landing is the
                // silent zero this command exists to stop reporting (#1004).
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(_) => return Ok(false),
            }
        };
        // The store as well as the git directory: `gc` reads no work tree either, and the workspace
        // can be gone by the time a sweep runs (#1562).
        git_ok(store, store, None, &["gc", "--prune=now", "--quiet"])?;
        Ok(true)
    }

    /// Project records whose directory is gone: the ref still names objects nothing else can.
    fn orphans(&self) -> Vec<(PathBuf, String)> {
        let Ok(entries) = fs::read_dir(self.store().join("projects")) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(workdir) = value.get("workdir").and_then(Value::as_str) else {
                continue;
            };
            if PathBuf::from(workdir).is_dir() {
                continue;
            }
            let Some(hash) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            out.push((path.clone(), hash.to_string()));
        }
        out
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
        let _ = self.prune_with_wait(std::time::Duration::ZERO);
    }

    /// Keep at most `max_snapshots` for one project. `retention` also ages snapshots out, which
    /// only the throttled sweep asks for — a per-snapshot cap that dropped a two-hour-old
    /// snapshot because of a 0-day retention would be the wrong shape.
    fn prune_project(&self, dir: &Path) -> Result<usize, String> {
        self.prune_project_with(dir, false)
    }

    fn prune_project_with(&self, dir: &Path, retention: bool) -> Result<usize, String> {
        self.drop_down_to(dir, |commits| self.keep_count(commits, retention))
    }

    /// How many of the newest snapshots a project keeps.
    fn keep_count(&self, commits: &[Commit], retention: bool) -> usize {
        let mut keep = commits.len().min(self.max_snapshots);
        if retention && self.retention_days > 0 {
            let cutoff = now_secs() - (self.retention_days as i64) * 86_400;
            let recent = commits.iter().take_while(|c| c.taken_at >= cutoff).count();
            // The newest snapshot always survives: a store that deleted its own tip would make the
            // last edit unrecoverable to save bytes.
            keep = keep.min(recent.max(1));
        }
        keep
    }

    /// Leave only the newest `keep(commits)` snapshots reachable for one project, and return how
    /// many became unreachable.
    ///
    /// The ref is moved to a chain written from the kept trees, oldest first. A commit's parent is
    /// part of its hash, so a linear chain cannot drop its oldest entries in place; pointing the
    /// ref at an ancestor — what this used to do — *kept* the oldest and orphaned the newest,
    /// including the snapshot taken immediately before the sweep (#927).
    fn drop_down_to(&self, dir: &Path, keep: impl Fn(&[Commit]) -> usize) -> Result<usize, String> {
        let store = self.store();
        let hash = project_hash(dir);
        let refname = format!("refs/eclipse/{hash}");
        // The ref is read, rewritten and moved: one writer at a time (#931). Then the store, for
        // the same reason `take` takes it: the rewritten commits are unreachable between
        // `commit-tree` and `update-ref`, and a concurrent sweep's `gc --prune=now` would eat them
        // (#993). Project then store is the order `take` uses, so the two cannot deadlock.
        let _lock = ProjectLock::acquire(&self.base, &hash)?;
        let _store_lock = StoreLock::acquire(&self.base, LockMode::Shared)?;
        let Some(tip) = self.rev(dir, &refname)? else {
            return Ok(0);
        };
        let commits = self.chain(&store, dir, &refname)?;
        if commits.is_empty() {
            return Ok(0);
        }
        let keep = keep(&commits).clamp(1, commits.len());
        if keep >= commits.len() {
            return Ok(0);
        }
        // A failure here is a prune that did not happen; the caller reports it instead of turning
        // it into "nothing to prune" (#1004).
        self.rewrite_chain(&store, dir, &refname, &commits, keep, &tip)
    }

    /// One project's snapshots, newest first.
    fn chain(&self, store: &Path, dir: &Path, refname: &str) -> Result<Vec<Commit>, String> {
        let out = git(
            store,
            dir,
            None,
            &[
                "--no-pager",
                "log",
                "--format=%H%x1f%T%x1f%ct%x1f%B%x00",
                refname,
            ],
        )
        .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter_map(|row| {
                let row = row.trim_start_matches('\n');
                let mut parts = row.splitn(4, '\x1f');
                Some(Commit {
                    hash: parts.next()?.trim().to_string(),
                    tree: parts.next()?.trim().to_string(),
                    taken_at: parts.next()?.trim().parse().ok()?,
                    message: parts.next().unwrap_or_default().trim_end().to_string(),
                })
            })
            .filter(|commit| !commit.hash.is_empty())
            .collect())
    }

    /// Write the newest `keep` snapshots again as a chain rooted at the oldest of them, and move
    /// the ref to the new tip.
    ///
    /// Trees are shared with the originals, so a rewrite costs one commit object per kept
    /// snapshot, not a copy of the tree. Each commit keeps its recorded date, which is what
    /// `retention_days` reads.
    fn rewrite_chain(
        &self,
        store: &Path,
        dir: &Path,
        refname: &str,
        commits: &[Commit],
        keep: usize,
        tip: &str,
    ) -> Result<usize, String> {
        let mut parent: Option<String> = None;
        // `commits` is newest-first, so the kept ones are its head and the chain is written from
        // the end of that head backwards.
        for commit in commits[..keep].iter().rev() {
            let date = format!("{} +0000", commit.taken_at);
            let mut args = vec![
                "commit-tree",
                commit.tree.as_str(),
                "-m",
                commit.message.as_str(),
                "--no-gpg-sign",
            ];
            if let Some(parent) = parent.as_deref() {
                args.push("-p");
                args.push(parent);
            }
            let made = git_with_env(
                store,
                dir,
                None,
                &args,
                &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
            )
            .map_err(|e| e.to_string())?;
            let made = stdout(made).ok_or_else(|| "commit-tree produced no commit".to_string())?;
            parent = Some(made);
        }
        let new_tip = parent.ok_or_else(|| "nothing kept".to_string())?;
        let moved = git(
            store,
            dir,
            None,
            &["update-ref", refname, new_tip.as_str(), tip],
        )
        .map_err(|e| e.to_string())?;
        if !moved.status.success() {
            return Err(String::from_utf8_lossy(&moved.stderr).trim().to_string());
        }
        Ok(commits.len() - keep)
    }

    /// Reclaim one snapshot's worth of space: the project holding the most snapshots gives up its
    /// oldest one.
    ///
    /// The same primitive as the cap, so there is one place that knows how a chain is shortened.
    /// The newest snapshot always survives, because a store that dropped its own tip would make
    /// the last edit the one thing it could not recover.
    fn drop_oldest_anywhere(&self) -> Result<bool, String> {
        let fullest = self
            .projects()
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .max_by_key(|(_, count)| *count);
        let Some((dir, _)) = fullest else {
            return Ok(false);
        };
        Ok(self.drop_down_to(&dir, |commits| commits.len().saturating_sub(1))? == 1)
    }

    // ------------------------------------------------------------------
    // Store plumbing
    // ------------------------------------------------------------------

    fn init(&self) -> Result<(), String> {
        let store = self.store();
        // A temp file a killed process left behind: the drop guard cannot run when the process is
        // killed outright, and nothing else references these (#933). Only old ones, because a temp
        // belongs to a live writer for as long as its snapshot takes.
        self.sweep_temps(86_400);
        if self.ready(&store) {
            return Ok(());
        }
        // Serialised on the store, and judged by the last thing the winner writes rather than by
        // `HEAD`: `git init` writes `HEAD` before `core.bare` and `info/exclude`, so a second
        // process that read `HEAD` as "done" staged a tree with no excludes at all — `.env` into
        // the store's objects, durable and invisible to `status` (#972).
        let _lock = StoreLock::acquire(&self.base, LockMode::Exclusive)?;
        if self.ready(&store) {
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
            // Two threads of one run, or two runs, can reach this at the same time; the loser's
            // `git init` trips over the winner's template copy (`File exists` on `description`).
            // A store with a `HEAD` is the answer — but the winner writes `HEAD` *last*, so looking
            // once is a race the loser loses, and it used to return the other thread's fatal as the
            // snapshot's own report (#953). Wait for it, re-trying the init, and only then give up.
            let mut tries = 0;
            while !store.join("HEAD").exists() {
                if tries >= 100 {
                    return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                tries += 1;
                if tries % 25 == 0 {
                    let _ = Command::new("git")
                        .args(["init", "--quiet", "--bare"])
                        .arg(&store)
                        .stdin(Stdio::null())
                        .output();
                }
            }
        }
        // `bare` refuses path-based operations unless a work tree is named; every call here
        // names one, and this keeps a stray `git status` from being an error.
        let _ = Command::new("git")
            .args(["--git-dir"])
            .arg(&store)
            .args(["config", "core.bare", "false"])
            .output();
        for dir in ["indexes", "ledgers", "projects", "locks"] {
            fs::create_dir_all(store.join(dir)).map_err(|e| e.to_string())?;
        }
        // The excludes are written last, through a temp and a rename, because this file *is* the
        // marker [`Self::ready`] reads: a half-written exclude list must never look like a finished
        // store, and neither must one that never got `core.bare`.
        let info = store.join("info");
        fs::create_dir_all(&info).map_err(|e| e.to_string())?;
        let tmp = unique_temp(&info, "exclude");
        let _guard = TempPath(tmp.clone());
        fs::write(&tmp, format!("{}\n", EXCLUDES.join("\n"))).map_err(|e| e.to_string())?;
        fs::rename(&tmp, info.join("exclude")).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// A store is initialised when the excludes that keep secrets out of it are on disk. `HEAD`
    /// alone is the half a concurrent `take` used to mistake for the whole (#972).
    fn ready(&self, store: &Path) -> bool {
        // Present is not enough: `info/exclude` is what keeps `.env` and build output out of the
        // store, so a zero-byte one is a store that stages everything (#1004).
        store.join("HEAD").exists()
            && store
                .join("info")
                .join("exclude")
                .metadata()
                .is_ok_and(|meta| meta.len() > 0)
    }

    /// Delete temp files older than `max_age` seconds from every directory a temp is written to.
    fn sweep_temps(&self, max_age: u64) {
        // `indexes/` and `ledgers/` sit under the base; the project records and the exclude file
        // live under the *store*. Sweeping `base/projects` read a directory nothing ever creates,
        // so a killed writer's `.project.*.tmp` in `store/projects/` was never swept (#1987).
        let store = self.store();
        let dirs = [
            self.base.join("indexes"),
            self.base.join("ledgers"),
            store.join("projects"),
            store.join("info"),
        ];
        for dir in dirs {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let is_temp = path
                    .file_name()
                    .map(|name| name.to_string_lossy().starts_with('.'))
                    .unwrap_or(false);
                if !is_temp {
                    continue;
                }
                let stale = entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age.as_secs() > max_age);
                if stale {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    /// The commit a ref names, or `None` when the ref is genuinely absent.
    ///
    /// `rev-parse --verify -q` exits **1** for "no such ref" and 128 for a store it cannot read
    /// (`EMFILE`, `ENOMEM`, a corrupt ref, a pack being rewritten). Folding both into `None` made
    /// a failure look like a project with no history, and `take` then wrote a root commit over the
    /// existing chain, which the next `gc` pruned (#989).
    ///
    /// `workdir` is the directory being inspected, not the net's own workspace: `git` runs with it
    /// as `current_dir`, so passing a workspace that has been deleted since the net was built made
    /// every `rev-parse` fail with `ENOENT` and aborted the snapshot or the prune (#1365).
    fn rev(&self, workdir: &Path, refname: &str) -> Result<Option<String>, String> {
        let store = self.store();
        let out = git(
            &store,
            workdir,
            None,
            &["rev-parse", "--verify", "-q", refname],
        )
        .map_err(|e| format!("`git rev-parse --verify -q {refname}`: {e}"))?;
        match out.status.code() {
            Some(0) => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                Ok((!text.is_empty()).then_some(text))
            }
            Some(1) => Ok(None),
            _ => Err(format!(
                "`git rev-parse --verify -q {refname}` in {}: {}",
                store.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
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
    git_with_env(store, workdir, index, args, &[])
}

/// [`git`] with extra environment.
///
/// Only one caller needs it: rewriting a chain keeps each snapshot's committer date, and a date
/// is not an argument — `prune` that stamped everything "now" would make a two-day-old snapshot
/// outlive `retention_days` forever.
fn git_with_env<S: AsRef<std::ffi::OsStr>>(
    store: &Path,
    workdir: &Path,
    index: Option<&Path>,
    args: &[S],
    envs: &[(&str, &str)],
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
    for (key, value) in envs {
        cmd.env(key, value);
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

/// The command as a person would type it, so a message can name the call that failed.
fn command_line<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> String {
    args.iter()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The error for a git call whose exit status says it failed: the command, named, with its stderr.
/// A bare status leaves the reader guessing which of a snapshot's five calls broke.
fn git_failed<S: AsRef<std::ffi::OsStr>>(args: &[S], out: &std::process::Output) -> String {
    let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if why.is_empty() {
        format!("git {}: {}", command_line(args), out.status)
    } else {
        format!("git {}: {why}", command_line(args))
    }
}

/// One git call that must succeed: a spawn that failed *and* a status that is not zero are both
/// errors here, so no caller can read a fatal as an answer (#970).
///
/// `diff-index --quiet` is the one call this cannot cover — it exits 1 for "they differ" — so that
/// site reads its status itself and sends everything but 0 and 1 through [`git_failed`].
fn git_ok<S: AsRef<std::ffi::OsStr>>(
    store: &Path,
    workdir: &Path,
    index: Option<&Path>,
    args: &[S],
) -> Result<std::process::Output, String> {
    let out =
        git(store, workdir, index, args).map_err(|e| format!("git {}: {e}", command_line(args)))?;
    if !out.status.success() {
        return Err(git_failed(args, &out));
    }
    Ok(out)
}

/// How [`lock_file`] asks for a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockMode {
    /// Other readers may hold it too: what a snapshot in flight asks for.
    Shared,
    /// Nobody else, waiting as long as it takes.
    Exclusive,
    /// Nobody else, or an error straight away — a sweep must not queue behind a slow snapshot.
    TryExclusive,
}

/// One advisory lock over the whole store, for the work that is store-wide and that a per-project
/// lock cannot see.
///
/// Two callers, both because `--prune=now` and a half-built store are facts about the store rather
/// than about one project: a snapshot holds it [`LockMode::Shared`] while it writes objects no ref
/// names yet, and the sweep's `gc` asks for [`LockMode::TryExclusive`] so it cannot delete those
/// objects mid-write, stepping aside instead of queueing behind a slow snapshot (#971); `init`
/// takes it exclusive so two first snapshots cannot race an exclude file into existence (#972).
struct StoreLock {
    // Held for its file description: closing it is what releases the lock.
    #[allow(dead_code)]
    file: fs::File,
}

impl StoreLock {
    fn acquire(base: &Path, mode: LockMode) -> Result<Self, String> {
        let dir = base.join("locks");
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        // A name no project hash can take: those are sixteen lowercase hex characters.
        let path = dir.join("store");
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        lock_file(&file, mode).map_err(|e| format!("could not lock {}: {e}", path.display()))?;
        Ok(Self { file })
    }
}

/// One advisory lock per project, held across the read-modify-write of that project's ref, index
/// and ledger.
///
/// `flock` rather than a lock file: the kernel drops it when the last handle closes, so a run that
/// is killed outright cannot leave the next one waiting forever. Per project rather than per
/// store, so two workspaces still take snapshots in parallel.
struct ProjectLock {
    // Held for its file description: closing it is what releases the lock.
    #[allow(dead_code)]
    file: fs::File,
}

impl ProjectLock {
    fn acquire(base: &Path, hash: &str) -> Result<Self, String> {
        let dir = base.join("locks");
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(hash);
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        lock_file(&file, LockMode::Exclusive)
            .map_err(|e| format!("could not lock {}: {e}", path.display()))?;
        Ok(Self { file })
    }
}

#[cfg(unix)]
fn lock_file(file: &fs::File, mode: LockMode) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let op = match mode {
        LockMode::Shared => libc::LOCK_SH,
        LockMode::Exclusive => libc::LOCK_EX,
        LockMode::TryExclusive => libc::LOCK_EX | libc::LOCK_NB,
    };
    // SAFETY: the fd belongs to this live `File` and the call takes no pointer; the lock lives as
    // long as the file description does.
    if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Without `flock` there is no cross-process exclusion: two runs behave as they did before the
/// lock existed, and the per-writer temp names below still keep their writes apart.
#[cfg(not(unix))]
fn lock_file(_file: &fs::File, _mode: LockMode) -> std::io::Result<()> {
    Ok(())
}

/// A path that deletes itself when it goes out of scope, however the function leaves.
///
/// Every early `?` in [`Checkpoints::take`] and [`Checkpoints::restore`] used to leave a
/// throwaway index in the store; this is the unlink that cannot be forgotten.
struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// A name no second writer can pick. A pid is one *process*, and the threads of one run share it,
/// which is exactly how two snapshots collided on one temp index.
fn unique_temp(dir: &Path, tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    dir.join(format!(".{tag}.{}.{n}.{nanos:09}.tmp", std::process::id()))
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
    let prefix = format!("{SKIPPED}:");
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
            let body = parts.next().unwrap_or_default();
            let skipped: Vec<String> = body
                .lines()
                .filter_map(|line| line.trim().strip_prefix(prefix.as_str()))
                .map(|rel| rel.trim().to_string())
                .filter(|rel| !rel.is_empty())
                .collect();
            (!hash.is_empty()).then(|| Entry {
                short: hash.chars().take(8).collect(),
                hash,
                reason,
                taken_at,
                skipped,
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
///
/// Three shapes: a leading wildcard (`*.log`), a trailing one (`agent-browser-chrome-*`, `.env.*`)
/// and an exact name. The trailing-wildcard form used to be compared as an exact name, so a
/// browser-profile directory was walked into `MAX_FILES` and an existing `.env.production` was
/// read as `Before::Absent` — an overwrite rendered as all additions (`#2224`).
fn excluded(name: &str) -> bool {
    EXCLUDES.iter().any(|pattern| {
        let pattern = pattern.trim_end_matches('/');
        if let Some(ext) = pattern.strip_prefix("*.") {
            return name.ends_with(&format!(".{ext}"));
        }
        match pattern.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == pattern,
        }
    })
}

/// Remove any staged file over `max_mb` from the index, so one huge artefact cannot make a
/// snapshot enormous (or make `git add` spend a minute hashing it).
fn drop_oversize(store: &Path, dir: &Path, index: &Path, max_mb: u64) -> Result<(), String> {
    let cap = max_mb.saturating_mul(1024 * 1024);
    // Both calls below must succeed. Read as "nothing oversize", a failed `ls-files` silently
    // passed the assertion #930 left here; and a `rm --cached` whose spawn returned is not a file
    // that was unstaged, so an oversize file stayed staged and got committed (#970).
    let out = git_ok(store, dir, Some(index), &["ls-files", "-z"])?;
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
        git_ok(store, dir, Some(index), &args)?;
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
///
/// A symlink is hashed as the link it is — the target string — because that is what the snapshot
/// stored. Hashing through it made a link and its target indistinguishable to the safe-restore
/// check, so a restore could overwrite a file the agent never touched (#932).
fn sha256_file(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    let digest = if meta.file_type().is_symlink() {
        let target = fs::read_link(path).ok()?;
        // The prefix keeps a link from ever colliding with a regular file whose bytes happen to
        // be that path.
        ring::digest::digest(
            &ring::digest::SHA256,
            format!("symlink:{}", target.to_string_lossy()).as_bytes(),
        )
    } else if meta.is_file() {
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
        ctx.finish()
    } else {
        return None;
    };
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

/// What became of one path a rollback meant to delete (`#1793`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Removal {
    /// It was a file and is not now — a deletion the ledger records.
    Done,
    /// It is a directory, so this rollback did not create or remove it: nothing to record.
    Skipped,
    /// It could not be read or unlinked: a failure to report rather than a deletion to record.
    Failed(String),
}

/// Take one path off the tree, or say why not (`#1793`).
fn removal_outcome(path: &Path) -> Removal {
    match fs::symlink_metadata(path) {
        // A directory is not something the agent created as a file; leave it and say nothing.
        Ok(meta) if meta.is_dir() => Removal::Skipped,
        Ok(_) => match fs::remove_file(path) {
            Ok(()) => Removal::Done,
            // Gone already is what the caller asked for.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Removal::Done,
            Err(e) => Removal::Failed(e.to_string()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Removal::Done,
        Err(e) => Removal::Failed(e.to_string()),
    }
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

    /// Whether an object is in the store — the only way to tell a staged file from one git never
    /// read.
    fn in_store(store: &Path, dir: &Path, object: &str) -> bool {
        git(store, dir, None, &["cat-file", "-e", object])
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    /// The blob id of a file's bytes, computed without writing them into any store.
    fn blob_of(path: &Path) -> String {
        let out = Command::new("git")
            .arg("hash-object")
            .arg(path)
            .output()
            .expect("git hash-object");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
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

    /// `#1611`: the rows a `write_file` draws. A file that did not exist is a file of additions —
    /// and the store is what says it did not exist, not the renderer's optimism.
    #[test]
    fn a_file_the_snapshot_never_held_is_all_additions() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("before-new");
        // A snapshot of the project that has no `b.txt` in it: the write creates the file.
        fs::write(work.0.join("a.txt"), "x\n").unwrap();
        assert!(cp.capture_file(&work.0.join("a.txt"), "before write_file"));

        let file = work.0.join("b.txt");
        fs::write(&file, "one\ntwo\n").unwrap();
        let before = cp.before_write(&file);
        assert_eq!(before, Before::Absent, "{before:?}");

        let rows = crate::diff::of_write(
            r#"{"path":"b.txt","content":"one\ntwo\n"}"#,
            &Before::Absent,
        );
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.kind == crate::diff::Kind::Add));
        assert_eq!(rows[0].new, Some(1));
        assert_eq!(rows[1].text, "two");
        assert_eq!(crate::diff::label(&rows), "+2 \u{2212}0");
    }

    /// The half that matters: an overwrite is a *diff*. The before-copy is in the store, the diff
    /// is the store's own, and the removals survive all the way to the row a surface draws. A
    /// rewrite drawn as "all added" is the lie this issue is about.
    #[test]
    fn a_rewrite_is_a_diff_with_its_removals() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("before-rewrite");
        let file = work.0.join("index.html");
        fs::write(&file, "<h1>old</h1>\n<p>gone</p>\n").unwrap();
        assert!(cp.capture_file(&file, "before write_file"));
        fs::write(&file, "<h1>new</h1>\n<p>kept</p>\n").unwrap();

        let before = cp.before_write(&file);
        let Before::Diff(ref text) = before else {
            panic!("the store held a copy: {before:?}");
        };
        assert!(text.contains("-<h1>old</h1>"), "{text}");

        let rows = crate::diff::of_write(
            r#"{"path":"index.html","content":"<h1>new</h1>\n<p>kept</p>\n"}"#,
            &before,
        );
        assert!(
            rows.iter()
                .any(|row| row.kind == crate::diff::Kind::Remove && row.text == "<h1>old</h1>"),
            "the line the write destroyed is in the drawing: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.kind == crate::diff::Kind::Add && row.text == "<h1>new</h1>"),
            "the line the write created is in the drawing: {rows:?}"
        );
        let (added, removed) = crate::diff::change(&rows);
        assert!(added > 0 && removed > 0, "{added} added, {removed} removed");
    }

    /// `#2855`: the single-entry index was seeded with a hardcoded `100644`, so a snapshot entry
    /// that is executable (`100755`) came back as a mode change nobody made.
    ///
    /// **What this test does and does not prove, measured while red-proofing it.** With the
    /// store's own `core.filemode = true` — what `git init --bare` always writes, whatever the
    /// global config says — `git diff <commit>` reads the work-tree mode straight out of `lstat`
    /// and the seeded index mode is invisible; every snapshot/work-tree pairing (executable,
    /// symlink, regular; unchanged, chmod'd, edited, deleted, retyped) prints the same diff with
    /// either seed. Only a store whose `core.filemode` is `false` lets the index entry stand in
    /// for the work-tree mode, and that is the store built here — so this pins the fix in the one
    /// state where a hardcoded mode is observable, not in the default one.
    #[cfg(unix)]
    #[test]
    fn an_executable_snapshot_entry_is_not_diffed_as_a_mode_change() {
        use std::os::unix::fs::PermissionsExt;
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("mode-diff");
        let file = work.0.join("run.sh");
        fs::write(&file, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        // `git init --bare` probes the filesystem for an exec bit and writes its answer into the
        // store's config, so on a noexec mount the entry would be `100644` and there would be no
        // mode to lose. Init the store, then set it rather than assume it: the snapshot has to
        // record `100755`.
        cp.init().expect("init");
        let out = git(
            &cp.store(),
            &work.0,
            None,
            &["config", "core.filemode", "true"],
        )
        .expect("config");
        assert!(out.status.success(), "{out:?}");
        assert!(cp.capture_file(&file, "before write_file"), "no snapshot");
        let commit = cp.list(&work.0)[0].hash.clone();
        let entry = {
            let out = git(
                &cp.store(),
                &work.0,
                None,
                &["ls-tree", &commit, "--", "run.sh"],
            )
            .expect("ls-tree");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert!(entry.starts_with("100755"), "the snapshot entry: {entry}");

        // A store on a filesystem that has no exec bit reads the mode back from the index.
        let out = git(
            &cp.store(),
            &work.0,
            None,
            &["config", "core.filemode", "false"],
        )
        .expect("config");
        assert!(out.status.success(), "{out:?}");

        let text = cp
            .diff(&work.0, &commit, Some("run.sh"))
            .expect("the diff of an untouched file");
        assert!(
            text.trim().is_empty(),
            "a file nobody touched was diffed as a mode change: {text}"
        );
    }

    /// `#1611`: an empty store is an answer, not a shrug.
    ///
    /// `take` stages the whole project, so a store with no snapshot in it staged nothing when this
    /// call's own capture ran — and a file the store would have staged, that is not there now, was
    /// not there then. The write created the file, and its rows are additions.
    ///
    /// This test asserted the *opposite* until a real run happened: the first live `write_file` in
    /// a fresh workspace drew no diff and a sentence about "what it replaced", with a green suite,
    /// because the suite was checking the behaviour I had written rather than the one the issue
    /// asks for. The assertion was the bug.
    #[test]
    fn a_first_write_in_a_fresh_project_is_all_additions() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("before-fresh");
        let file = work.0.join("index.html");
        fs::write(&file, "<h1>hi</h1>\n").unwrap();

        let before = cp.before_write(&file);
        assert_eq!(before, Before::Absent, "{before:?}");

        let rows = crate::diff::of_write(
            r#"{"path":"index.html","content":"<h1>hi</h1>\n"}"#,
            &before,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, crate::diff::Kind::Add);
        assert_eq!(crate::diff::label(&rows), "+1 \u{2212}0");
    }

    /// The reading the empty store cannot make: a path the store deliberately ignores could have
    /// been there all along, so nothing is claimed about it.
    #[test]
    fn a_path_the_store_ignores_stays_unknown() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("before-ignored");
        let file = work.0.join("lib.so");
        fs::write(&file, "binary").unwrap();
        assert_eq!(cp.before_write(&file), Before::Unknown);
    }

    /// `#2854`: a store whose listing **failed** claims nothing. `list` answered an empty `Vec`
    /// for "git refused" and for "no snapshots yet" alike, and `before_write` read the empty one
    /// as `Before::Absent` — so an overwrite of an existing file was drawn as all additions.
    #[test]
    fn a_listing_that_failed_stays_unknown() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("before-listing-failed");
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        assert!(cp.capture_file(&file, "before write_file"));
        // The store is fine, so the snapshot is readable: the control for the arm below.
        assert!(matches!(cp.before_write(&file), Before::Diff(_)));
        // Break the ref the listing reads. `git log` then fails with a nonzero status, which
        // `list_dir_checked` reports as `None` rather than as "no snapshots".
        let store = cp.store().to_path_buf();
        let hash = project_hash(&fs::canonicalize(work.0.clone()).unwrap());
        let ref_path = store.join("refs").join("eclipse").join(&hash);
        fs::write(&ref_path, "not a sha\n").unwrap();
        assert!(
            cp.list_dir_checked(&fs::canonicalize(work.0.clone()).unwrap())
                .is_none(),
            "the listing really did fail"
        );
        assert_eq!(
            cp.before_write(&file),
            Before::Unknown,
            "a store that could not be read says nothing about what was there"
        );
    }

    /// `#2854`: and a directory the store *declines* for its size is the same story. `capture_at`
    /// refuses a project over `MAX_FILES`, so the store is always empty there, and that empty
    /// listing used to become `Before::Absent` — the exact sibling of `#2663`'s `too_broad` guard.
    #[test]
    fn a_directory_over_the_file_ceiling_stays_unknown() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("before-too-many-files");
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        // Seed a snapshot first, so the store is *not* empty and the answer is not trivially
        // `Absent`: an overwrite of a file the store already holds has to be a diff.
        assert!(cp.capture_file(&file, "before write_file"));
        assert!(matches!(cp.before_write(&file), Before::Diff(_)));
        // Push the directory over the ceiling. `count_files` walks it, so real files are the only
        // way — 50,001 of them is what the guard is written against.
        let crowd = work.0.join("crowd");
        fs::create_dir_all(&crowd).unwrap();
        for i in 0..(MAX_FILES + 1) {
            fs::write(crowd.join(format!("f{i}")), "").unwrap();
        }
        assert!(count_files(&work.0) > MAX_FILES);
        assert_eq!(
            cp.before_write(&file),
            Before::Unknown,
            "a directory the store declines says nothing about what was there"
        );
    }

    /// `#1923`: a snapshot in the store does not make an ignored path knowable. `copied` answers
    /// "not in the snapshot" for a `.log` the store refused to stage exactly as it does for a file
    /// created this moment, and only the exclusion can tell those two apart — reading the first as
    /// `Absent` drew an overwrite of an existing log as all additions.
    #[test]
    fn an_ignored_path_with_a_snapshot_stays_unknown() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("before-ignored-snapshot");
        fs::write(work.0.join("a.txt"), "x\n").unwrap();
        assert!(cp.capture_file(&work.0.join("a.txt"), "before write_file"));

        let log = work.0.join("run.log");
        fs::write(&log, "one\ntwo\n").unwrap();
        assert_eq!(cp.before_write(&log), Before::Unknown);
    }

    /// A store that is switched off knows nothing, and says so rather than answering with the
    /// empty store's "nothing was there".
    #[test]
    fn a_store_that_is_off_claims_nothing() {
        let work = Temp::new("before-off");
        let cfg = CheckpointsConfig {
            enabled: false,
            max_snapshots: 20,
            max_total_size_mb: 0,
            max_file_size_mb: 10,
            retention_days: 0,
            min_interval_hours: 0,
        };
        let cp = Checkpoints::new(&cfg, work.0.join(".store"), work.0.clone());
        let file = work.0.join("d.txt");
        fs::write(&file, "hello\n").unwrap();
        assert_eq!(cp.before_write(&file), Before::Unknown);
    }

    /// `#2286`: and it claims nothing when there *is* a snapshot on disk, which is the arm that
    /// used to slip through — `Ok(true)` diffed against it and answered `Diff` on a store whose own
    /// doc says an off store answers `Unknown`.
    #[test]
    fn an_off_store_claims_nothing_even_with_a_snapshot_on_disk() {
        if !git_available() {
            return;
        }
        let work = Temp::new("before-off-snapshot");
        let base = work.0.join(".store");
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        let on = CheckpointsConfig {
            enabled: true,
            max_snapshots: 20,
            max_total_size_mb: 0,
            max_file_size_mb: 10,
            retention_days: 0,
            min_interval_hours: 0,
        };
        let stored = Checkpoints::new(&on, base.clone(), work.0.clone());
        assert!(stored.capture_file(&file, "before write_file"));
        // Same base, same workspace, switched off: the snapshot is there and is not an answer.
        let off = CheckpointsConfig {
            enabled: false,
            ..on
        };
        fs::write(&file, "two\n").unwrap();
        let cp = Checkpoints::new(&off, base, work.0.clone());
        assert_eq!(cp.before_write(&file), Before::Unknown);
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

    fn cfg_with(
        max_snapshots: usize,
        max_file_size_mb: u64,
        retention_days: u64,
    ) -> CheckpointsConfig {
        CheckpointsConfig {
            enabled: true,
            max_snapshots,
            max_total_size_mb: 0,
            max_file_size_mb,
            retention_days,
            min_interval_hours: 24,
        }
    }

    /// The sweep keeps the newest snapshots. `git log` is newest-first, so pointing the ref at an
    /// ancestor kept the oldest and orphaned the newest — including the one just taken (#927).
    #[test]
    fn the_sweep_keeps_the_newest_snapshots_reachable() {
        if !git_available() {
            return;
        }
        let work = Temp::new("sweep-newest");
        let cp = Checkpoints::new(&cfg_with(2, 10, 0), work.0.join(".store"), work.0.clone());
        let file = work.0.join("a.txt");
        for i in 0..5 {
            fs::write(&file, format!("v{i}\n")).unwrap();
            cp.new_turn();
            assert!(cp.capture_file(&file, "edit"));
        }

        let store = cp.store();
        let refname = format!("refs/eclipse/{}", project_hash(&work.0));
        let count = git(
            &store,
            &work.0,
            None,
            &["rev-list", "--count", refname.as_str()],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&count.stdout).trim(),
            "2",
            "the chain holds the two newest and no orphaned ancestors"
        );

        // The snapshot taken immediately before the sweep is the newest one, and it has to be the
        // one a rollback reaches for.
        fs::write(&file, "gone\n").unwrap();
        cp.restore(&work.0, "1", None, false)
            .expect("restore newest");
        assert_eq!(fs::read_to_string(&file).unwrap(), "v4\n");
    }

    /// A snapshot leaves a record the sweep can find. `store/projects/` was created and never
    /// written, so every cap that reads it was dead (#928).
    #[test]
    fn the_store_lists_its_projects_after_a_snapshot() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("projects");
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        assert!(cp.capture_file(&file, "first"));

        let projects = cp.projects();
        assert_eq!(projects.len(), 1, "{projects:?}");
        assert_eq!(projects[0].0, fs::canonicalize(&work.0).unwrap());
        assert_eq!(projects[0].1, 1);
    }

    /// `retention_days` ages a snapshot out on the sweep, and the newest still survives when it is
    /// the only one left (#928).
    #[test]
    fn retention_removes_a_snapshot_past_its_days() {
        if !git_available() {
            return;
        }
        let work = Temp::new("retention");
        let cp = Checkpoints::new(&cfg_with(20, 10, 1), work.0.join(".store"), work.0.clone());
        let file = work.0.join("a.txt");
        fs::write(&file, "old\n").unwrap();
        cp.new_turn();
        assert!(cp.capture_at(&work.0, "old edit", now_secs() - 2 * 86_400));
        fs::write(&file, "new\n").unwrap();
        cp.new_turn();
        assert!(cp.capture_at(&work.0, "recent edit", now_secs()));
        assert_eq!(cp.list(&work.0).len(), 2);

        assert_eq!(cp.prune().0, 1, "the two-day-old snapshot aged out");
        let entries = cp.list(&work.0);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].reason, "recent edit");
    }

    /// A file the agent created after the snapshot is a deletion to undo, not a path for
    /// `git checkout`: one absent path aborted the whole restore (#929).
    #[test]
    fn a_restore_after_a_new_file_is_created_still_works() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("created");
        let notes = work.0.join("notes.md");
        fs::write(&notes, "original\n").unwrap();
        assert!(cp.capture_file(&notes, "before patch"));
        fs::write(&notes, "the agent's rewrite\n").unwrap();
        fs::write(work.0.join("created.md"), "made after the snapshot\n").unwrap();

        let report = cp.restore(&work.0, "1", None, true).expect("restore --all");
        assert_eq!(fs::read_to_string(&notes).unwrap(), "original\n");
        assert!(
            !work.0.join("created.md").exists(),
            "a file the snapshot never held is removed"
        );
        assert!(
            report.removed.contains(&"created.md".to_string()),
            "a deletion is reported as one, not as a restore: {report:?}"
        );
    }

    /// `#988`: a safe rollback puts files back, it never deletes one. A file the snapshot never
    /// held is either the person's own work or an artifact, and either way nothing on disk can
    /// bring it back — so it takes `--all`, which says "make the tree exactly that snapshot".
    #[test]
    fn a_safe_rollback_never_deletes_a_file_the_snapshot_never_held() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("no-delete");
        let notes = work.0.join("notes.md");
        fs::write(&notes, "original\n").unwrap();
        assert!(cp.capture_file(&notes, "before patch"));

        // A shell-only session leaves no ledger, and the person makes a file of their own.
        let mine = work.0.join("mine.md");
        fs::write(&mine, "my own notes\n").unwrap();
        fs::write(&notes, "the agent's rewrite\n").unwrap();

        let plan = cp.restore_plan(&work.0, "1", None, false).expect("plan");
        assert!(
            plan.skipped.contains(&"mine.md".to_string()),
            "a dry run names it as left alone: {plan:?}"
        );

        let report = cp.restore(&work.0, "1", None, false).expect("restore");
        assert!(report.removed.is_empty(), "{report:?}");
        assert_eq!(
            fs::read_to_string(&mine).unwrap(),
            "my own notes\n",
            "the person's own file survives a safe rollback"
        );
        assert_eq!(fs::read_to_string(&notes).unwrap(), "original\n");

        // `--all` is the caller asking for the tree as it was, deletions included. The pre-rollback
        // snapshot above is now `1`, so the snapshot under test is `2`.
        let report = cp.restore(&work.0, "2", None, true).expect("restore --all");
        assert!(
            !mine.exists(),
            "--all deletes what the snapshot never held: {report:?}"
        );
        assert_eq!(report.removed, vec!["mine.md".to_string()]);
    }

    /// `#988`: a rollback is itself undoable — the tree it replaced is a snapshot before the first
    /// file is touched, and it is the newest one.
    #[test]
    fn a_rollback_snapshots_the_tree_it_is_about_to_replace() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("undo");
        let file = work.0.join("a.txt");
        fs::write(&file, "original\n").unwrap();
        assert!(cp.capture_file(&file, "before edit"));

        fs::write(&file, "the agent's edit\n").unwrap();
        cp.record_agent_write(&file);
        let before = cp.list(&work.0).len();

        let report = cp.restore(&work.0, "1", None, false).expect("restore");
        assert_eq!(report.restored, vec!["a.txt".to_string()]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "original\n");

        let entries = cp.list(&work.0);
        assert_eq!(
            entries.len(),
            before + 1,
            "a pre-rollback snapshot: {entries:?}"
        );
        assert_eq!(entries[0].reason, "before rollback");

        // Rolling back to it puts the edit the rollback undid back on disk.
        cp.restore(&work.0, "1", None, true)
            .expect("undo the rollback");
        assert_eq!(fs::read_to_string(&file).unwrap(), "the agent's edit\n");
    }

    /// `#991`: a file the snapshot holds but which is now over the cap is a change, not a
    /// non-event: it is restored (or named), never silently left behind while the command says
    /// nothing differed.
    #[test]
    fn a_restore_sees_an_oversize_file_the_snapshot_holds() {
        if !git_available() {
            return;
        }
        let work = Temp::new("oversize-restore");
        let cp = Checkpoints::new(&cfg_with(10, 1, 0), work.0.join(".store"), work.0.clone());
        let file = work.0.join("data.json");
        fs::write(&file, "small\n").unwrap();
        assert!(cp.capture_file(&file, "before edit"));

        // Grown past the 1 MiB cap after the snapshot, so it is excluded from `git add`.
        fs::write(&file, "x".repeat(2 * 1024 * 1024)).unwrap();

        let report = cp.restore(&work.0, "1", None, false).expect("restore");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "small\n",
            "the snapshot copy is what a rollback exists to put back: {report:?}"
        );
    }

    /// A file over the cap is never handed to `git add`. It used to be written into the object
    /// store and then unstaged, so the cap cost the disk it was written to save (#930).
    #[test]
    fn a_file_over_the_cap_never_enters_the_object_store() {
        if !git_available() {
            return;
        }
        let work = Temp::new("cap-blob");
        let cp = Checkpoints::new(&cfg_with(20, 1, 0), work.0.join(".store"), work.0.clone());
        let file = work.0.join("small.txt");
        fs::write(&file, "kept\n").unwrap();
        fs::write(work.0.join("big.bin"), vec![7u8; 2 * 1024 * 1024]).unwrap();
        assert!(cp.capture_file(&file, "first"));

        let objects = cp.store().join("objects");
        assert!(
            dir_size(&objects) < 1024 * 1024,
            "the 2 MB file never became a blob ({} bytes)",
            dir_size(&objects)
        );
        let entries = cp.list(&work.0);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].skipped, vec!["big.bin".to_string()]);
    }

    /// Two snapshots at once. The shared temp index name and the pid-only ledger temp used to make
    /// one of them fail with `ENOENT` (#931).
    #[test]
    fn two_snapshots_taken_at_once_do_not_collide() {
        if !git_available() {
            return;
        }
        let work = Temp::new("concurrent");
        let cp = Arc::new(Checkpoints::new(
            &cfg_with(20, 10, 0),
            work.0.join(".store"),
            work.0.clone(),
        ));
        fs::write(work.0.join("a.txt"), "a\n").unwrap();
        fs::write(work.0.join("b.txt"), "b\n").unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for tag in ["one", "two"] {
            let cp = Arc::clone(&cp);
            let dir = work.0.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                cp.take(&dir, tag, now_secs())
            }));
        }
        for handle in handles {
            match handle.join().expect("thread") {
                Ok(()) => {}
                // `git add -A` cannot tell the two apart, so "no changes" is a correct answer; a
                // colliding index or a lost temp file is not.
                Err(why) => assert_eq!(why, "no changes since the last snapshot"),
            }
        }
        assert!(!cp.list(&work.0).is_empty());
    }

    /// A symlink is hashed as the link it is. Hashing through it made a link and its target look
    /// the same to the safe-restore check (#932).
    #[cfg(unix)]
    #[test]
    fn a_symlink_is_hashed_as_a_link_not_its_target() {
        let work = Temp::new("symlink-hash");
        let target = work.0.join("real.txt");
        fs::write(&target, "the bytes behind the link\n").unwrap();
        let link = work.0.join("pointer.txt");
        std::os::unix::fs::symlink("real.txt", &link).unwrap();

        let link_digest = sha256_file(&link).expect("link digest");
        assert_ne!(link_digest, sha256_file(&target).expect("target digest"));
        assert_eq!(
            sha256_file(&link).unwrap(),
            link_digest,
            "stable across reads"
        );
    }

    /// A restore that cannot record what it did fails: the next safe restore would otherwise read
    /// a ledger describing a tree it is not looking at (#932).
    #[cfg(unix)]
    #[test]
    fn a_restore_that_cannot_write_its_ledger_fails() {
        use std::os::unix::fs::PermissionsExt;
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("ledger-fail");
        let file = work.0.join("notes.md");
        fs::write(&file, "original\n").unwrap();
        assert!(cp.capture_file(&file, "before patch"));
        fs::write(&file, "changed\n").unwrap();

        let ledgers = cp.base.join("ledgers");
        fs::create_dir_all(&ledgers).unwrap();
        let before = fs::metadata(&ledgers).unwrap().permissions();
        let mut locked = before.clone();
        locked.set_mode(0o500);
        fs::set_permissions(&ledgers, locked).unwrap();
        let result = cp.restore(&work.0, "1", None, true);
        fs::set_permissions(&ledgers, before).unwrap();

        let why = result.expect_err("a restore that cannot record what it did must fail");
        assert!(why.contains("ledgers"), "{why}");
    }

    /// `#1695`: a deletion that failed part-way returned before the ledger was saved, so the disk
    /// came back rolled back while the ledger still described the tree as it was — and the next
    /// safe restore read its own work as somebody's hand-edit and skipped it. What was done is what
    /// gets recorded, and the failure is still a failure.
    #[cfg(unix)]
    #[test]
    fn a_rollback_that_cannot_finish_deleting_records_the_deletions_it_made() {
        use std::os::unix::fs::PermissionsExt;
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("restore-partial");
        let dir = &work.0;
        fs::write(dir.join("a.txt"), "one\n").unwrap();
        cp.take(dir, "first", now_secs()).expect("first");
        // Two files written after the snapshot, both the agent's: a `--all` rollback deletes both.
        fs::write(dir.join("b.txt"), "two\n").unwrap();
        cp.record_agent_write(&dir.join("b.txt"));
        let locked = dir.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("c.txt"), "three\n").unwrap();
        cp.record_agent_write(&locked.join("c.txt"));

        // The directory refuses the unlink: `b.txt` goes, `locked/c.txt` cannot.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let result = cp.restore(dir, "1", None, true);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        let why = result.expect_err("a deletion that cannot happen is an error");
        assert!(why.contains("c.txt"), "{why}");
        assert!(!dir.join("b.txt").exists(), "the first deletion happened");
        assert!(
            !cp.load_ledger(dir).contains_key("b.txt"),
            "and the ledger says so, or the next safe restore reads its own deletion as a hand \
             edit: {:?}",
            cp.load_ledger(dir)
        );
    }

    /// A completed snapshot leaves no index behind, and one a killed run abandoned is swept
    /// (#933).
    #[test]
    fn a_temp_index_is_never_left_behind() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("temp-index");
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        assert!(cp.capture_file(&file, "first"));

        let indexes = cp.base.join("indexes");
        let left: Vec<_> = fs::read_dir(&indexes).unwrap().flatten().collect();
        assert!(
            left.is_empty(),
            "a finished snapshot keeps no index: {left:?}"
        );

        let stale = indexes.join(".dead-beef.1.2.000000000.tmp");
        fs::write(&stale, "an index from a killed run").unwrap();
        let handle = fs::File::options().write(true).open(&stale).unwrap();
        handle
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(2 * 86_400))
            .unwrap();
        drop(handle);
        cp.init().expect("init");
        assert!(!stale.exists(), "an abandoned index is swept at init");
    }

    /// `#1987`: the project record's temp is written under `store/projects/`, so that is where the
    /// sweep has to look — it scanned `base/projects/`, which nothing creates, and an orphan from a
    /// killed `record_project` stayed there for good.
    #[test]
    fn an_abandoned_project_record_is_swept_from_the_store() {
        let (_work, cp) = store_for("temp-project");
        let projects = cp.store().join("projects");
        fs::create_dir_all(&projects).unwrap();
        let orphan = projects.join(".project.1.2.3.000000000.tmp");
        fs::write(&orphan, "{\"workdir\":\"/half").unwrap();
        let handle = fs::File::options().write(true).open(&orphan).unwrap();
        handle
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(2 * 86_400))
            .unwrap();
        drop(handle);
        let record = projects.join("deadbeef.json");
        fs::write(&record, "{}").unwrap();

        cp.init().expect("init");

        assert!(
            !orphan.exists(),
            "an abandoned project temp is swept at init"
        );
        assert!(record.exists(), "a finished record is not a temp");
    }

    /// A git failure is not "no difference". The empty stdout used to exit 0 and print that the
    /// tree agreed with the snapshot (#934).
    #[test]
    fn a_diff_that_git_cannot_compute_is_an_error() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("diff-fail");
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        assert!(cp.capture_file(&file, "first"));
        let commit = cp.list(&work.0)[0].hash.clone();

        // Remove the blob, not the commit: the revision still resolves, so the failure lands in
        // `git diff` rather than in the listing.
        let rev = format!("{commit}:a.txt");
        let out = git(&cp.store(), &work.0, None, &["rev-parse", rev.as_str()]).unwrap();
        let blob = String::from_utf8_lossy(&out.stdout).trim().to_string();
        fs::remove_file(cp.store().join("objects").join(&blob[..2]).join(&blob[2..])).unwrap();

        let why = cp
            .diff(&work.0, &commit, None)
            .expect_err("a missing object is an error, not an empty diff");
        assert!(!why.is_empty());
    }

    /// The helper every checked call goes through: a spawn failure and a non-zero exit are both
    /// errors, and the message names the command and carries its stderr (#970).
    #[test]
    fn a_git_outcome_carries_the_command_and_its_stderr() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("git-outcome");
        cp.init().expect("init");
        let why = git_ok(
            &cp.store(),
            &work.0,
            None,
            &["cat-file", "-e", "no-such-object"],
        )
        .expect_err("a missing object is a failure");
        assert!(
            why.starts_with("git cat-file -e no-such-object: "),
            "the command is named: {why}"
        );
        assert!(
            why.len() > "git cat-file -e no-such-object: ".len(),
            "the stderr is in the message: {why}"
        );
    }

    /// `take` and `restore` both read their tree from a throwaway index. A `read-tree` that did not
    /// run used to leave that index empty: the snapshot described a tree the project never had and
    /// the rollback diffed every file as changed (#970).
    #[test]
    fn a_read_tree_that_git_cannot_run_is_an_error() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("read-tree-fail");
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        assert!(cp.capture_file(&file, "first"));
        let commit = cp.list(&work.0)[0].hash.clone();

        // The commit stays readable, which is what `rev-parse` and `log` go through; its tree does
        // not, which is exactly what `read-tree` needs.
        let out = git(
            &cp.store(),
            &work.0,
            None,
            &[
                "--no-pager",
                "log",
                "--format=%T",
                "-n",
                "1",
                commit.as_str(),
            ],
        )
        .unwrap();
        assert!(out.status.success());
        let tree = String::from_utf8_lossy(&out.stdout).trim().to_string();
        fs::remove_file(cp.store().join("objects").join(&tree[..2]).join(&tree[2..])).unwrap();

        let why = cp
            .take(&work.0, "second", now_secs())
            .expect_err("a snapshot needs the tree it is based on");
        assert!(why.contains("read-tree"), "{why}");

        let why = cp
            .restore(&work.0, "1", None, true)
            .expect_err("a rollback needs the tree it is restoring");
        assert!(why.contains("read-tree"), "{why}");
    }

    /// `drop_oversize` is the assertion #930 left behind. Read as "nothing oversize", a failed
    /// `ls-files` passed it; read as success, a failed `rm --cached` left the file staged and
    /// committed (#970).
    #[cfg(unix)]
    #[test]
    fn an_oversize_drop_that_git_cannot_run_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("oversize-fail");
        // Two megabytes: under `store_for`'s ten, over the one megabyte used below.
        fs::write(work.0.join("big.bin"), vec![b'x'; 2 * 1024 * 1024]).unwrap();
        let store = cp.store();
        cp.init().expect("init");
        let dirs = cp.base.join("indexes");
        fs::create_dir_all(&dirs).unwrap();
        let index = dirs.join("oversize-probe");
        let out = git(&store, &work.0, Some(&index), &["add", "-A", "--", "."]).unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            drop_oversize(&store, &work.0, &index, 10).is_ok(),
            "nothing is over ten megabytes"
        );

        // A corrupt index is a `ls-files` that cannot answer.
        fs::write(&index, "not an index").unwrap();
        let why = drop_oversize(&store, &work.0, &index, 10)
            .expect_err("a corrupt index is a failure, not an empty list");
        assert!(why.contains("ls-files"), "{why}");

        // A valid index, over the cap, in a directory git cannot write its lock into.
        fs::remove_file(&index).unwrap();
        let out = git(&store, &work.0, Some(&index), &["add", "-A", "--", "."]).unwrap();
        assert!(out.status.success(), "{out:?}");
        let before = fs::metadata(&dirs).unwrap().permissions();
        let mut locked = before.clone();
        locked.set_mode(0o500);
        fs::set_permissions(&dirs, locked).unwrap();
        let result = drop_oversize(&store, &work.0, &index, 1);
        fs::set_permissions(&dirs, before).unwrap();

        let why = result.expect_err("a file that cannot be unstaged has not been unstaged");
        assert!(why.contains("rm"), "{why}");
    }

    /// The sweep's `gc --prune=now` is store-wide. A snapshot's blobs are unreachable until its
    /// `update-ref` lands, so a gc that ignores an in-flight snapshot can delete them; the store
    /// lock is what keeps it off them (#971).
    #[cfg(unix)]
    #[test]
    fn a_sweep_does_not_prune_objects_a_snapshot_is_still_writing() {
        if !git_available() {
            return;
        }
        let work = Temp::new("store-lock");
        let base = work.0.join(".store");
        let cfg = |max_snapshots: usize| CheckpointsConfig {
            enabled: true,
            max_snapshots,
            max_total_size_mb: 0,
            max_file_size_mb: 10,
            retention_days: 0,
            min_interval_hours: 0,
        };
        // Two handles over one store: one that keeps five snapshots to build a chain, one with a
        // cap of one, which is what makes `prune` drop something and reach its `gc`.
        let five = Arc::new(Checkpoints::new(&cfg(5), base.clone(), work.0.clone()));
        let one = Arc::new(Checkpoints::new(&cfg(1), base.clone(), work.0.clone()));
        let file = work.0.join("a.txt");
        for i in 0..3 {
            fs::write(&file, format!("{i}\n")).unwrap();
            assert!(five.capture_file(&file, "snapshot"), "snapshot {i}");
            five.new_turn();
        }
        assert_eq!(five.list(&work.0).len(), 3);

        // An object nothing references, the shape of the blobs a snapshot has written but not yet
        // named.
        let loose = |name: &str, body: &str| {
            let path = work.0.join(name);
            fs::write(&path, body).unwrap();
            let out = git(&one.store(), &work.0, None, &["hash-object", "-w", name]).unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let first = loose("loose-one.txt", "unreachable one\n");
        assert!(in_store(&one.store(), &work.0, &first), "the blob is there");

        // Control: with nothing in flight the sweep's gc reclaims it, which is what makes the
        // assertion below mean something.
        assert_eq!(one.prune().0, 2);
        assert!(
            !in_store(&one.store(), &work.0, &first),
            "an unheld sweep does reclaim unreachable objects"
        );

        // Two more snapshots, so `prune` has something to drop again.
        for i in 3..5 {
            fs::write(&file, format!("{i}\n")).unwrap();
            assert!(five.capture_file(&file, "snapshot"), "snapshot {i}");
            five.new_turn();
        }
        let second = loose("loose-two.txt", "unreachable two\n");
        assert!(in_store(&one.store(), &work.0, &second));

        // A snapshot in flight: it holds the store lock shared between `add` and `update-ref`.
        let held = StoreLock::acquire(&one.base, LockMode::Shared).expect("store lock");
        assert_eq!(
            one.prune().0,
            2,
            "the sweep still drops what retention says"
        );
        assert!(
            in_store(&one.store(), &work.0, &second),
            "a gc must not run while a snapshot is writing objects"
        );
        drop(held);
    }

    /// A store is not initialised until its excludes are on disk. Trusting `HEAD` made a second
    /// process stage a tree with no excludes, `.env` and all (#972).
    #[test]
    fn a_half_initialised_store_is_finished_before_anything_is_staged() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("exclude-window");
        cp.init().expect("init");
        // The window the winner is in: `git init` has written `HEAD`, `info/exclude` is not there.
        fs::remove_file(cp.store().join("info").join("exclude")).unwrap();
        let secret = work.0.join(".env");
        fs::write(&secret, "TOKEN=secret\n").unwrap();
        fs::write(work.0.join("a.txt"), "one\n").unwrap();

        assert!(cp.capture_file(&work.0.join("a.txt"), "first"));

        let entry = cp.list(&work.0).pop().expect("a snapshot");
        let out = git(
            &cp.store(),
            &work.0,
            None,
            &["ls-tree", "-r", "--name-only", entry.hash.as_str()],
        )
        .unwrap();
        let tree = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(out.status.success(), "{tree}");
        assert!(!tree.contains(".env"), "a secret is never staged: {tree}");
        assert!(
            !in_store(&cp.store(), &work.0, &blob_of(&secret)),
            "no blob of the secret may reach the store"
        );
    }

    /// Two first snapshots of a fresh store, at the same moment: whichever wins the init, neither
    /// may stage the `.env` that was in the tree before an exclude file existed (#972).
    #[test]
    fn two_first_snapshots_at_once_stage_no_secret() {
        if !git_available() {
            return;
        }
        let work = Temp::new("first-init");
        let cfg = CheckpointsConfig {
            enabled: true,
            max_snapshots: 20,
            max_total_size_mb: 0,
            max_file_size_mb: 10,
            retention_days: 0,
            min_interval_hours: 0,
        };
        let base = work.0.join(".store");
        let secret = work.0.join(".env");
        fs::write(&secret, "TOKEN=secret\n").unwrap();
        fs::write(work.0.join("a.txt"), "one\n").unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let cp = Arc::new(Checkpoints::new(&cfg, base.clone(), work.0.clone()));
                let barrier = barrier.clone();
                let dir = work.0.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    cp.take(&dir, "first", now_secs())
                })
            })
            .collect();
        let mut landed = 0;
        for handle in handles {
            match handle.join().expect("thread") {
                Ok(()) => landed += 1,
                Err(why) => assert_eq!(why, "no changes since the last snapshot"),
            }
        }
        assert!(landed >= 1, "one of the two first snapshots must land");

        let cp = Checkpoints::new(&cfg, base, work.0.clone());
        assert!(!cp.list(&work.0).is_empty(), "a snapshot landed");
        assert!(
            !in_store(&cp.store(), &work.0, &blob_of(&secret)),
            "a concurrent first init must not stage the secret"
        );
    }

    /// A project record is replaced by a rename, never written in place: a run killed mid-write
    /// leaves the old record or the new one, and a record a person made read-only is still
    /// replaceable — which only a rename can do (#973).
    #[cfg(unix)]
    #[test]
    fn a_project_record_is_replaced_not_written_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let (work, cp) = store_for("project-record");
        let hash = project_hash(&work.0);
        let path = cp.store().join("projects").join(format!("{hash}.json"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A complete record from an older run, and a file a plain `fs::write` cannot truncate.
        let old = json!({
            "workdir": work.0.to_string_lossy(),
            "ref": format!("refs/eclipse/{hash}"),
            "updated_at": 7,
        });
        fs::write(&path, old.to_string()).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o444);
        fs::set_permissions(&path, perms).unwrap();

        cp.record_project(&work.0, &hash);

        let text = fs::read_to_string(&path).expect("a record");
        let value: Value = serde_json::from_str(&text).expect("a record that parses");
        assert_ne!(
            value.get("updated_at").and_then(Value::as_i64),
            Some(7),
            "the new record must land over a read-only one: {text}"
        );
        assert_eq!(cp.projects().len(), 1, "and stay readable");
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a rename leaves no temp file behind: {leftovers:?}"
        );
    }

    /// `take` decides its exclusions before git reads anything; `restore` now does too, so a
    /// rollback cannot hash an oversize untracked artefact into the store whose cap exists to keep
    /// it out (#974).
    #[test]
    fn a_rollback_never_hashes_an_oversize_untracked_file() {
        if !git_available() {
            return;
        }
        let work = Temp::new("restore-oversize");
        let cfg = CheckpointsConfig {
            enabled: true,
            max_snapshots: 20,
            max_total_size_mb: 0,
            max_file_size_mb: 1,
            retention_days: 0,
            min_interval_hours: 0,
        };
        let cp = Arc::new(Checkpoints::new(
            &cfg,
            work.0.join(".store"),
            work.0.clone(),
        ));
        let small = work.0.join("notes.md");
        fs::write(&small, "original\n").unwrap();
        assert!(cp.capture_file(&small, "before patch"));

        // An artefact the cap exists to keep out, untracked, so a staging restore sees a new file.
        let big = work.0.join("model.bin");
        fs::write(&big, vec![b'x'; 2 * 1024 * 1024]).unwrap();
        let blob = blob_of(&big);

        cp.restore(&work.0, "1", None, true).expect("rollback");

        assert_eq!(fs::read_to_string(&small).unwrap(), "original\n");
        assert!(
            !in_store(&cp.store(), &work.0, &blob),
            "a rollback must not hash an oversize file into the store"
        );
        assert!(
            big.exists(),
            "a file the snapshot never held is not a file a rollback removes"
        );
    }

    /// A rollback to an older snapshot was refused whenever the tree matched the newest one: the
    /// `before rollback` snapshot answered "no changes since the last snapshot" and `restore` read
    /// that as "nothing was changed". So going back was impossible exactly when nothing had been
    /// touched since the last snapshot — which is the usual case (#1364).
    #[test]
    fn a_rollback_to_an_older_snapshot_works_when_nothing_changed_since_the_newest() {
        if !git_available() {
            return;
        }
        let work = Temp::new("restore-unchanged");
        let cp = Checkpoints::new(&cfg_with(20, 10, 0), work.0.join(".store"), work.0.clone());
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        cp.take(&work.0, "first", now_secs()).expect("first");
        fs::write(&file, "two\n").unwrap();
        cp.take(&work.0, "second", now_secs()).expect("second");
        // Nothing has been edited since `second`, so the newest snapshot already holds this tree.
        // `2` is the older one: `list` is newest first.
        let report = cp
            .restore(&work.0, "2", None, false)
            .expect("the older snapshot is the whole point of a rollback");
        assert_eq!(report.restored, vec!["a.txt".to_string()]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "one\n");
    }

    /// `rev` hands git the directory under inspection as its `current_dir`. It used `&self.workspace`
    /// instead, so a workspace that was gone by the time a snapshot was taken made every
    /// `rev-parse` fail with `ENOENT` — no snapshot, and no per-project prune, for a project whose
    /// history was perfectly readable (#1365).
    #[test]
    fn a_project_is_snapshotted_even_when_the_nets_own_workspace_is_gone() {
        if !git_available() {
            return;
        }
        let work = Temp::new("rev-workdir");
        let project = work.0.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("a.txt"), "one\n").unwrap();
        // A workspace that does not exist: built for a directory removed since, the shape a stale
        // `Checkpoints` in a long-lived process has.
        let cp = Checkpoints::new(
            &cfg_with(20, 10, 0),
            work.0.join(".store"),
            work.0.join("gone"),
        );
        cp.take(&project, "first", now_secs())
            .expect("a snapshot of the project it was pointed at");
        // The second one has to read the ref the first wrote, which is the call that failed.
        fs::write(project.join("a.txt"), "two\n").unwrap();
        cp.take(&project, "second", now_secs())
            .expect("and the next one reads the ref it just wrote");
        assert_eq!(cp.list(&project).len(), 2);
    }

    /// `#1562`: `prune` handed git `self.workspace` as its working directory for the orphan ref
    /// deletion and for the `gc`, so a net whose workspace was gone failed both with `ENOENT` —
    /// and the orphans of a removed project are exactly the case `prune` exists for.
    #[test]
    fn a_prune_drops_the_orphans_and_reclaims_the_store_with_the_workspace_gone() {
        if !git_available() {
            return;
        }
        // The store lives outside the project, so the project can go without taking it along.
        let store = Temp::new("prune-store");
        let work = Temp::new("prune-workdir");
        fs::write(work.0.join("a.txt"), "one\n").unwrap();
        let cp = Checkpoints::new(
            &cfg_with(20, 10, 0),
            store.0.join(".store"),
            // A workspace that does not exist: the shape a stale `Checkpoints` has.
            work.0.join("gone"),
        );
        cp.take(&work.0, "first", now_secs()).expect("first");
        fs::write(work.0.join("a.txt"), "two\n").unwrap();
        cp.take(&work.0, "second", now_secs()).expect("second");
        // The project is removed: its record is an orphan, and its ref names objects nothing else
        // can reach. Only `prune` drops either.
        fs::remove_dir_all(&work.0).unwrap();
        assert!(
            !cp.orphans().is_empty(),
            "the fixture needs an orphan to prune"
        );

        let (dropped, problems) = cp.prune();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(dropped >= 1, "nothing was dropped: {dropped}");
        assert!(
            cp.orphans().is_empty(),
            "the record goes with the ref it named"
        );
    }

    /// `#1565`: the ledger was rewritten only when a rollback put something back, so a `--all`
    /// rollback that only deletes left its entries in the ledger for files that are gone.
    #[test]
    fn a_rollback_that_only_deletes_takes_its_entries_out_of_the_ledger() {
        if !git_available() {
            return;
        }
        let (work, cp) = store_for("restore-ledger");
        let dir = &work.0;
        fs::write(dir.join("a.txt"), "one\n").unwrap();
        cp.take(dir, "first", now_secs()).expect("first");
        // Written after the snapshot, and recorded as the agent's — so it is a deletion the
        // rollback may make, and one the ledger has a row for.
        fs::write(dir.join("b.txt"), "two\n").unwrap();
        cp.record_agent_write(&dir.join("b.txt"));
        assert!(cp.load_ledger(dir).contains_key("b.txt"), "the fixture");

        let report = cp
            .restore(dir, "1", None, true)
            .expect("a rollback to the snapshot that predates `b.txt`");
        assert_eq!(report.removed, vec!["b.txt".to_string()]);
        assert!(report.restored.is_empty(), "{:?}", report.restored);
        assert!(!dir.join("b.txt").exists());
        assert!(
            !cp.load_ledger(dir).contains_key("b.txt"),
            "a file the rollback deleted is not one the ledger still holds: {:?}",
            cp.load_ledger(dir)
        );
    }

    /// `#1793`: a path the rollback skipped — one that is now a directory — was never deleted, so
    /// the ledger must keep its entry. The decision is what the loop records; this pins it.
    #[test]
    fn a_directory_is_skipped_rather_than_recorded_as_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let replaced = dir.path().join("now-a-dir");
        fs::create_dir(&replaced).unwrap();
        assert_eq!(
            removal_outcome(&replaced),
            Removal::Skipped,
            "a directory is not a deletion"
        );

        let file = dir.path().join("gone.txt");
        fs::write(&file, "x\n").unwrap();
        assert_eq!(removal_outcome(&file), Removal::Done);
        assert!(!file.exists());
        assert_eq!(
            removal_outcome(&file),
            Removal::Done,
            "gone already is what the caller asked for"
        );
    }

    /// `#2224`: `EXCLUDES` is what `before_write` and `count_files` honour, and two of its entries
    /// are prefix patterns (`.env.*`, `agent-browser-chrome-*/`). Compared as exact names they
    /// excluded nothing: an existing `.env.production` was read as `Before::Absent` — an overwrite
    /// drawn as all additions — and a browser profile was walked into `MAX_FILES`.
    #[test]
    fn the_prefix_patterns_in_excludes_are_matched() {
        assert!(excluded(".env.production"));
        assert!(excluded(".env.local"));
        assert!(excluded(".env"));
        assert!(excluded("agent-browser-chrome-131.0"));
        assert!(excluded("chrome_cdp_profile"));
        // The entries that are not prefix patterns still behave.
        assert!(excluded("build.log"));
        assert!(excluded(".DS_Store"));
        assert!(!excluded(".environment"));
        assert!(!excluded("browser-chrome-131.0"));
    }

    /// `#2225`: the snapshot a rollback takes of the tree it is about to overwrite used to prune.
    /// With `max_snapshots = 1` that dropped the commit being checked out from the ref, and the
    /// sweep behind it `gc --prune=now`'d the object, so `git checkout` failed on a rollback whose
    /// whole point was a snapshot that was still on disk.
    #[test]
    fn a_rollback_checks_out_the_snapshot_the_prune_would_have_dropped() {
        if !git_available() {
            return;
        }
        let work = Temp::new("restore-prune-target");
        let cfg = CheckpointsConfig {
            enabled: true,
            max_snapshots: 1,
            max_total_size_mb: 0,
            max_file_size_mb: 10,
            retention_days: 7,
            // The sweep is due immediately: the throttle is what would otherwise hide the bug.
            min_interval_hours: 0,
        };
        let cp = Checkpoints::new(&cfg, work.0.join(".store"), work.0.clone());
        let file = work.0.join("a.txt");
        fs::write(&file, "one\n").unwrap();
        cp.take(&work.0, "first", now_secs()).expect("first");
        fs::write(&file, "two\n").unwrap();

        // `1` is the only snapshot, so the rollback's own `before rollback` snapshot is the one a
        // prune keeps, and the target is the one it drops.
        let report = cp
            .restore(&work.0, "1", None, false)
            .expect("a rollback to the snapshot the prune must not drop");
        assert_eq!(report.restored, vec!["a.txt".to_string()]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "one\n");
    }
}
