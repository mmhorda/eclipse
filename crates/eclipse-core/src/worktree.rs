//! Git worktree isolation for write-capable flare runs (`#171` slice 3).
//!
//! Each write-capable flare gets its own git worktree and temporary branch cut from the base
//! branch's `HEAD`. Every file tool (`read_file`, `search_files`, `write_file`, `patch`) in that
//! flare is rooted at its worktree, so siblings never race on disk. When the run finishes, one
//! merge operation lands all disjoint flare branches back into the base branch, refusing (and
//! leaving the base branch untouched) whenever two flares touch the same file or a branch
//! conflicts with the base branch.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Named errors for every worktree and merge failure mode (`#171` slice 3).
#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    #[error("cannot create flare worktrees: no workspace path is configured for this flare tool")]
    NoWorkspace,
    #[error("cannot create flare worktrees: git is not available ({0})")]
    GitUnavailable(String),
    #[error("git {what} did not finish within {secs} s and was killed")]
    TimedOut { what: String, secs: u64 },
    #[error("cannot create flare worktrees: `{path}` is not inside a git repository ({detail})")]
    NotAGitRepo { path: PathBuf, detail: String },
    #[error("cannot create flare worktrees: `{repo}` has no commits yet")]
    NoCommits { repo: PathBuf },
    #[error(
        "cannot create flare worktrees: `{repo}` has a detached HEAD (no base branch to merge back into)"
    )]
    DetachedHead { repo: PathBuf },
    #[error("cannot create flare worktree for branch `{branch}` at `{path}`: {detail}")]
    CreateFailed {
        branch: String,
        path: PathBuf,
        detail: String,
    },
    #[error("flare {flare} ({branch}): failed to stage changes: {detail}")]
    StageFailed {
        flare: usize,
        branch: String,
        detail: String,
    },
    #[error("flare {flare} ({branch}): failed to commit changes: {detail}")]
    CommitFailed {
        flare: usize,
        branch: String,
        detail: String,
    },
    #[error("flare {flare} ({branch}): failed to inspect changed files: {detail}")]
    DiffFailed {
        flare: usize,
        branch: String,
        detail: String,
    },
    #[error("file collision: {}", format_collisions(.0))]
    Collisions(Vec<FileCollision>),
    #[error("merge conflict on base branch `{base_branch}` ({detail})")]
    MergeConflict {
        base_branch: String,
        files: Vec<String>,
        detail: String,
    },
    #[error("failed to merge flare branches into `{base_branch}`: {detail}")]
    MergeFailed { base_branch: String, detail: String },
}

/// Two flares modified the same path inside one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCollision {
    pub path: String,
    pub first_flare: usize,
    pub second_flare: usize,
}

impl FileCollision {
    /// Human-readable sentence naming the colliding path and both flares.
    pub fn sentence(&self) -> String {
        format!(
            "file collision on `{}`: flare {} modified a file already modified by flare {}",
            self.path, self.second_flare, self.first_flare
        )
    }
}

fn format_collisions(collisions: &[FileCollision]) -> String {
    collisions
        .iter()
        .map(FileCollision::sentence)
        .collect::<Vec<_>>()
        .join("; ")
}

/// One flare's isolated git worktree and branch.
#[derive(Debug, Clone)]
pub struct FlareWorktree {
    pub n: usize,
    pub branch: String,
    pub path: PathBuf,
    pub workspace: PathBuf,
}

/// What one flare changed in its worktree, committed onto its branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlareChanges {
    pub n: usize,
    pub branch: String,
    pub commit: Option<String>,
    pub files: Vec<String>,
}

/// What the single merge-back operation landed on the base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeSummary {
    pub base_branch: String,
    pub landed_flares: Vec<usize>,
    pub landed_files: Vec<String>,
}

/// Owns the temporary worktrees and branches for one write-capable flare run.
///
/// Cleanup is guaranteed on [`Drop`] as well as via [`Self::cleanup`], so a cancelled or dropped
/// future never leaks temporary worktrees or branches in the user's repository.
pub struct WorktreeRun {
    repo_root: PathBuf,
    base_branch: String,
    base_commit: String,
    run_id: String,
    staging_dir: PathBuf,
    worktrees: Vec<FlareWorktree>,
    cleaned: bool,
}

impl WorktreeRun {
    /// Create `count` isolated git worktrees + branches cut from `repo`'s current branch `HEAD`.
    ///
    /// Takes an explicit repository path — never relies on process CWD — and refuses with a named
    /// [`WorktreeError`] whenever `repo` is not a git repository, has no commits, has a detached
    /// `HEAD`, or any worktree fails to create (cleaning up any partial worktrees on failure).
    pub fn create(repo: &Path, run_id: &str, count: usize) -> Result<Self, WorktreeError> {
        // `#2020`: `exists()` is true for a regular file too, and `git` then failed inside
        // `current_dir` with ENOTDIR — reported as "git is unavailable" rather than "not a repo".
        if !repo.is_dir() {
            return Err(WorktreeError::NotAGitRepo {
                path: repo.to_path_buf(),
                detail: if repo.exists() {
                    "path is not a directory".to_string()
                } else {
                    "path does not exist".to_string()
                },
            });
        }
        let repo_canon = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
        let top = git_run(&repo_canon, &["rev-parse", "--show-toplevel"])?;
        if !top.status.success() {
            return Err(WorktreeError::NotAGitRepo {
                path: repo.to_path_buf(),
                detail: output_detail(&top),
            });
        }
        let top_raw = String::from_utf8_lossy(&top.stdout).trim().to_string();
        let repo_root = std::fs::canonicalize(&top_raw).unwrap_or_else(|_| PathBuf::from(&top_raw));

        let rel_workspace = repo_canon
            .strip_prefix(&repo_root)
            .map(Path::to_path_buf)
            .unwrap_or_default();

        // Check commits before detached HEAD: on an unborn branch `symbolic-ref --short HEAD`
        // succeeds (printing e.g. `main`) while `rev-parse --verify HEAD` fails.
        let head = git_run(&repo_root, &["rev-parse", "--verify", "HEAD"])?;
        if !head.status.success() {
            return Err(WorktreeError::NoCommits { repo: repo_root });
        }
        let base_commit = String::from_utf8_lossy(&head.stdout).trim().to_string();

        let sym = git_run(&repo_root, &["symbolic-ref", "--short", "HEAD"])?;
        if !sym.status.success() {
            return Err(WorktreeError::DetachedHead { repo: repo_root });
        }
        let base_branch = String::from_utf8_lossy(&sym.stdout).trim().to_string();

        let safe_run = sanitize_ref_component(run_id);
        let nonce =
            crate::token::random_hex(6).unwrap_or_else(|_| format!("pid{}", std::process::id()));
        let staging_dir = std::env::temp_dir().join(format!("eclipse-flare-{safe_run}-{nonce}"));
        std::fs::create_dir_all(&staging_dir).map_err(|e| WorktreeError::CreateFailed {
            branch: format!("eclipse/flare/{safe_run}"),
            path: staging_dir.clone(),
            detail: e.to_string(),
        })?;

        // Build the guard first so any failure partway through the loop cleans up earlier
        // worktrees and temporary branches via `Drop`.
        let mut me = Self {
            repo_root,
            base_branch,
            base_commit,
            run_id: safe_run.clone(),
            staging_dir,
            worktrees: Vec::with_capacity(count),
            cleaned: false,
        };

        for n in 1..=count {
            // `#2483`: the nonce names this run, not the staging dir only — a branch kept
            // by `keep()` would otherwise block the next run of the same id.
            let branch = format!("eclipse/flare/{safe_run}-{nonce}/{n}");
            let wt_path = me.staging_dir.join(format!("flare-{n}"));
            let wt_str = wt_path.to_string_lossy().into_owned();
            // `#2856`: `git worktree add -b` creates the branch ref *before* it checks the tree
            // out, so a failure (`fatal: '<path>' already exists`) or a timeout leaves
            // `refs/heads/<branch>` behind — and the guard's `Drop` cannot clean it, because this
            // worktree is pushed into `me.worktrees` only after the add succeeds.
            //
            // Only a branch this add *created* is ours to delete: if the name was taken before we
            // asked, git refused it and the existing ref is the person's, not debris.
            // `#3215`: three-way check — only exit code 1 ("ref does not exist") confirms the
            // branch was absent; rev-parse errors or timeouts must NOT trigger `branch -D`.
            let branch_was_absent = matches!(
                git_run(
                    &me.repo_root,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{branch}"),
                    ],
                ),
                Ok(out) if out.status.code() == Some(1)
            );
            let added = git_run(
                &me.repo_root,
                &["worktree", "add", "-b", &branch, &wt_str, &me.base_commit],
            );
            if branch_was_absent && !matches!(&added, Ok(out) if out.status.success()) {
                let _ = git_run(&me.repo_root, &["branch", "-D", &branch]);
            }
            let added = added?;
            if !added.status.success() {
                return Err(WorktreeError::CreateFailed {
                    branch,
                    path: wt_path,
                    detail: output_detail(&added),
                });
            }
            let wt_canon = std::fs::canonicalize(&wt_path).unwrap_or(wt_path);
            let workspace = if rel_workspace.as_os_str().is_empty() {
                wt_canon.clone()
            } else {
                let candidate = wt_canon.join(&rel_workspace);
                if candidate.is_dir() {
                    candidate
                } else {
                    wt_canon.clone()
                }
            };
            me.worktrees.push(FlareWorktree {
                n,
                branch,
                path: wt_canon,
                workspace,
            });
        }

        Ok(me)
    }

    pub fn base_branch(&self) -> &str {
        &self.base_branch
    }

    pub fn base_commit(&self) -> &str {
        &self.base_commit
    }

    pub fn worktrees(&self) -> &[FlareWorktree] {
        &self.worktrees
    }

    pub fn get(&self, n: usize) -> Option<&FlareWorktree> {
        self.worktrees.iter().find(|wt| wt.n == n)
    }

    /// Stage and commit any edits flare `n` made in its worktree onto its branch.
    ///
    /// Returns the exact repo-relative file paths touched by flare `n`, or `commit: None` when the
    /// flare left its worktree clean.
    pub fn commit_flare(&self, n: usize) -> Result<FlareChanges, WorktreeError> {
        let wt = self.get(n).ok_or_else(|| WorktreeError::DiffFailed {
            flare: n,
            // `#2483`: the fallback name must carry the nonce too, or a `keep()`ed branch is
            // re-issued and the next `git worktree add -b` refuses it. The nonce is not stored
            // on the struct, so the fallback rebuilds it from the staging dir's name.
            branch: format!(
                "eclipse/flare/{}/{}",
                self.staging_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|s| s.strip_prefix("eclipse-flare-"))
                    .unwrap_or(&self.run_id),
                n
            ),
            detail: "no worktree created for this flare".to_string(),
        })?;

        let status = git_run(
            &wt.path,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        )?;
        if !status.status.success() {
            return Err(WorktreeError::DiffFailed {
                flare: n,
                branch: wt.branch.clone(),
                detail: output_detail(&status),
            });
        }
        if status.stdout.is_empty() {
            return Ok(FlareChanges {
                n,
                branch: wt.branch.clone(),
                commit: None,
                files: Vec::new(),
            });
        }

        let staged = git_run(&wt.path, &["add", "-A"])?;
        if !staged.status.success() {
            return Err(WorktreeError::StageFailed {
                flare: n,
                branch: wt.branch.clone(),
                detail: output_detail(&staged),
            });
        }

        let diff = git_run(&wt.path, &["diff", "--cached", "--name-only", "-z"])?;
        if !diff.status.success() {
            return Err(WorktreeError::DiffFailed {
                flare: n,
                branch: wt.branch.clone(),
                detail: output_detail(&diff),
            });
        }
        let mut files = parse_nul_paths(&diff.stdout);
        files.sort();
        files.dedup();
        if files.is_empty() {
            return Ok(FlareChanges {
                n,
                branch: wt.branch.clone(),
                commit: None,
                files: Vec::new(),
            });
        }

        let mut args = git_identity_args(&wt.path);
        let msg = format!("flare {}/{n}", self.run_id);
        args.extend([
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-m",
            &msg,
        ]);
        let committed = git_run(&wt.path, &args)?;
        if !committed.status.success() {
            return Err(WorktreeError::CommitFailed {
                flare: n,
                branch: wt.branch.clone(),
                detail: output_detail(&committed),
            });
        }

        let sha = git_run(&wt.path, &["rev-parse", "HEAD"])?;
        if !sha.status.success() {
            return Err(WorktreeError::CommitFailed {
                flare: n,
                branch: wt.branch.clone(),
                detail: output_detail(&sha),
            });
        }

        Ok(FlareChanges {
            n,
            branch: wt.branch.clone(),
            commit: Some(String::from_utf8_lossy(&sha.stdout).trim().to_string()),
            files,
        })
    }

    /// Merge all non-empty flare branches back into the base branch in **one** operation.
    ///
    /// First verifies that no two flares touched the same file path; if any collision exists,
    /// refuses immediately with [`WorktreeError::Collisions`] and leaves the base branch
    /// untouched. Otherwise runs a single `git merge` (`--no-ff` for one branch, octopus merge for
    /// multiple branches), aborting cleanly if git reports a conflict against the base branch.
    pub fn merge_back(&self, changes: &[FlareChanges]) -> Result<MergeSummary, WorktreeError> {
        let mut ordered: Vec<&FlareChanges> = changes.iter().collect();
        ordered.sort_by_key(|c| c.n);

        // Collision check first: two flares touching the same file is ALWAYS refused before git
        // ever mutates the base branch — never silent last-writer-wins or silent line-level merge.
        let mut owner: BTreeMap<&str, usize> = BTreeMap::new();
        let mut collisions: Vec<FileCollision> = Vec::new();
        for change in &ordered {
            for path in &change.files {
                if let Some(&first_flare) = owner.get(path.as_str()) {
                    collisions.push(FileCollision {
                        path: path.clone(),
                        first_flare,
                        second_flare: change.n,
                    });
                } else {
                    owner.insert(path.as_str(), change.n);
                }
            }
        }
        if !collisions.is_empty() {
            return Err(WorktreeError::Collisions(collisions));
        }

        let active: Vec<&FlareChanges> = ordered
            .into_iter()
            .filter(|c| c.commit.is_some() && !c.files.is_empty())
            .collect();
        if active.is_empty() {
            return Ok(MergeSummary {
                base_branch: self.base_branch.clone(),
                landed_flares: Vec::new(),
                landed_files: Vec::new(),
            });
        }

        // Guard against the base repository switching branches mid-run.
        let current = git_run(&self.repo_root, &["symbolic-ref", "--short", "HEAD"])?;
        let current_branch = String::from_utf8_lossy(&current.stdout).trim().to_string();
        if !current.status.success() || current_branch != self.base_branch {
            return Err(WorktreeError::MergeFailed {
                base_branch: self.base_branch.clone(),
                detail: format!(
                    "HEAD moved from `{}` to `{}` during the run",
                    self.base_branch,
                    if current_branch.is_empty() {
                        "(detached)"
                    } else {
                        &current_branch
                    }
                ),
            });
        }

        let msg = if active.len() == 1 {
            format!("flare run {}: merge flare {}", self.run_id, active[0].n)
        } else {
            format!("flare run {}: merge {} flares", self.run_id, active.len())
        };

        let mut args = git_identity_args(&self.repo_root);
        args.extend([
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--no-ff",
            "--no-edit",
            "-m",
            &msg,
        ]);
        for change in &active {
            args.push(&change.branch);
        }

        let merged = git_run(&self.repo_root, &args)?;
        if !merged.status.success() {
            let unmerged = git_run(
                &self.repo_root,
                &["diff", "--name-only", "--diff-filter=U", "-z"],
            )
            .ok()
            .filter(|o| o.status.success())
            .map(|o| parse_nul_paths(&o.stdout))
            .unwrap_or_default();

            // Always leave the base repository clean rather than stuck in a half-merged state.
            if git_run(&self.repo_root, &["rev-parse", "--verify", "MERGE_HEAD"])
                .is_ok_and(|o| o.status.success())
            {
                let _ = git_run(&self.repo_root, &["merge", "--abort"]);
            }

            let detail = output_detail(&merged);
            let looks_like_conflict = !unmerged.is_empty()
                || detail.contains("CONFLICT")
                || detail.contains("Automatic merge failed")
                || detail.contains("would be overwritten")
                || detail.contains("Simple merge did not work")
                || detail.contains("Should not be doing an octopus");
            if looks_like_conflict {
                return Err(WorktreeError::MergeConflict {
                    base_branch: self.base_branch.clone(),
                    files: unmerged,
                    detail,
                });
            }
            return Err(WorktreeError::MergeFailed {
                base_branch: self.base_branch.clone(),
                detail,
            });
        }

        let landed_flares = active.iter().map(|c| c.n).collect();
        let mut landed_files: Vec<String> = active
            .iter()
            .flat_map(|c| c.files.iter().cloned())
            .collect();
        landed_files.sort();
        landed_files.dedup();

        Ok(MergeSummary {
            base_branch: self.base_branch.clone(),
            landed_flares,
            landed_files,
        })
    }

    /// Keep every worktree and flare branch instead of deleting them, and name what was kept.
    ///
    /// A refused merge leaves the work in the branches and nowhere else: each flare committed into
    /// its own branch, and `cleanup` force-removes that branch, so the only copy of the changes went
    /// with it (#784). Marking the run cleaned is what stops [`Drop`] from doing it anyway.
    pub fn keep(&mut self) -> Vec<String> {
        self.cleaned = true;
        self.worktrees.iter().map(|wt| wt.branch.clone()).collect()
    }

    /// Remove every temporary worktree, delete every temporary flare branch, and remove the
    /// staging directory. Idempotent and also called from [`Drop`].
    pub fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        for wt in &self.worktrees {
            let wt_str = wt.path.to_string_lossy().into_owned();
            let _ = git_run(&self.repo_root, &["worktree", "remove", "--force", &wt_str]);
            let _ = std::fs::remove_dir_all(&wt.path);
            let _ = git_run(&self.repo_root, &["branch", "-D", &wt.branch]);
        }
        let _ = git_run(&self.repo_root, &["worktree", "prune"]);
        let _ = std::fs::remove_dir_all(&self.staging_dir);
    }
}

impl Drop for WorktreeRun {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn sanitize_ref_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "run".to_string()
    } else {
        trimmed.to_string()
    }
}

/// How long one `git` call may take (`#757`).
///
/// A worktree phase runs up to sixteen of these back to back and any one of them can wait for
/// ever: a credential helper prompting with no terminal, a `merge` hook, an `index.lock` another
/// process left behind. Nothing inside a blocking `git` can be cancelled, so the deadline is the
/// only thing that ends it.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

fn git_run(dir: &Path, args: &[&str]) -> Result<Output, WorktreeError> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        // Never allow an outer hook's GIT_* env vars to redirect worktree commands to another repo.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_COMMON_DIR")
        .args(args);
    #[cfg(unix)]
    {
        // `#2021`: its own process group, so a merge hook's or credential helper's grandchild can
        // be addressed with `git` instead of outliving it on a pipe.
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    run_bounded(&mut cmd, GIT_TIMEOUT, args.join(" "))
}

/// Run `cmd` and give up on it after `timeout`.
///
/// `Command::output()` waits for ever. This reads both pipes on their own threads — a child that
/// fills a pipe while we wait for it would otherwise deadlock — and kills it at the deadline. The
/// reads are bounded by the same deadline, because a grandchild can hold a pipe open after its
/// parent is gone.
fn run_bounded(
    cmd: &mut Command,
    timeout: Duration,
    what: String,
) -> Result<Output, WorktreeError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| WorktreeError::GitUnavailable(e.to_string()))?;
    // `#2021`: the group `git_run` put the child in is ended wherever this function leaves, so a
    // grandchild holding the pipe open cannot outlive the call — that is exactly the `collect`
    // deadline below. Disarmed on the way out of a run that finished normally.
    #[cfg(unix)]
    let mut guard = crate::tools::pgroup::Guard::new(Some(child.id()));
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return Err(WorktreeError::GitUnavailable(e.to_string())),
        }
        if Instant::now() >= deadline {
            // `#2021`: `kill` alone left a `setsid` grandchild — and anything it started —
            // running past `GIT_TIMEOUT`, holding the pipes this call is about to abandon.
            #[cfg(unix)]
            crate::tools::pgroup::kill_now(child.id());
            let _ = child.kill();
            let _ = child.wait();
            return Err(WorktreeError::TimedOut {
                what,
                secs: timeout.as_secs(),
            });
        }
        thread::sleep(Duration::from_millis(10));
    };

    let stdout = collect(out, &deadline, &what, timeout)?;
    let stderr = collect(err, &deadline, &what, timeout)?;
    #[cfg(unix)]
    guard.disarm();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

type Drain = mpsc::Receiver<std::io::Result<Vec<u8>>>;

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> Drain {
    let (tx, rx) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = tx.send(pipe.read_to_end(&mut buf).map(|_| buf));
        });
    }
    rx
}

fn collect(
    rx: Drain,
    deadline: &Instant,
    what: &str,
    timeout: Duration,
) -> Result<Vec<u8>, WorktreeError> {
    let left = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(left.max(Duration::from_millis(50))) {
        Ok(Ok(buf)) => Ok(buf),
        Ok(Err(e)) => Err(WorktreeError::GitUnavailable(e.to_string())),
        Err(_) => Err(WorktreeError::TimedOut {
            what: what.to_string(),
            secs: timeout.as_secs(),
        }),
    }
}

fn git_identity_args(dir: &Path) -> Vec<&'static str> {
    let has_name = git_run(dir, &["config", "user.name"])
        .is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty());
    let has_email = git_run(dir, &["config", "user.email"])
        .is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty());
    let mut args = Vec::new();
    if !has_name {
        args.extend(["-c", "user.name=eclipse"]);
    }
    if !has_email {
        args.extend(["-c", "user.email=eclipse@local"]);
    }
    args
}

fn parse_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect()
}

fn output_detail(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    match (stderr.is_empty(), stdout.is_empty()) {
        (false, true) => stderr,
        (true, false) => stdout,
        (false, false) => format!("{stderr}; {stdout}"),
        (true, true) => format!("git exited with status {}", out.status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_COMMON_DIR")
            .args(args)
            .output()
            .expect("git must run in tests");
        assert!(
            out.status.success(),
            "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_repo_with_commit(dir: &Path, files: &[(&str, &str)]) {
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["config", "user.name", "Test User"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
        for (rel, body) in files {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&full, body).unwrap();
        }
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "initial"]);
    }

    #[test]
    fn a_non_git_directory_is_refused_with_a_named_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = match WorktreeRun::create(dir.path(), "r1", 2) {
            Ok(_) => panic!("expected non-git directory to fail"),
            Err(e) => e,
        };
        assert!(
            matches!(err, WorktreeError::NotAGitRepo { .. }),
            "expected NotAGitRepo, got: {err}"
        );
    }

    /// `#2020`: a regular file is not a repository either, and saying so by name beats a `git`
    /// that could not even be started in it (ENOTDIR, reported as "git is unavailable").
    #[test]
    fn a_regular_file_is_refused_as_not_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "not a repository\n").unwrap();
        let err = match WorktreeRun::create(&file, "r-file", 1) {
            Ok(_) => panic!("a regular file cannot hold worktrees"),
            Err(e) => e,
        };
        assert!(
            matches!(err, WorktreeError::NotAGitRepo { .. }),
            "expected NotAGitRepo, got: {err}"
        );
        assert!(
            err.to_string().contains("not a directory"),
            "it says why: {err}"
        );
    }

    /// `#2021`: the child's own process group is killed, not just the child. A grandchild that
    /// keeps running past the deadline is the leak this is about, so its pid is checked.
    #[cfg(unix)]
    #[test]
    fn a_timed_out_command_takes_its_grandchild_with_it() {
        use std::os::unix::process::CommandExt as _;
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            &format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
        ]);
        cmd.process_group(0);
        let err = run_bounded(&mut cmd, Duration::from_millis(300), "hang".into())
            .expect_err("a hanging command is a timeout");
        assert!(matches!(err, WorktreeError::TimedOut { .. }), "{err:?}");
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .expect("the grandchild wrote its pid before the deadline")
            .trim()
            .parse()
            .unwrap();
        // A killed process is reaped by its new parent, so the pid is probed rather than assumed.
        let mut alive = true;
        for _ in 0..50 {
            // SAFETY: signal 0 only asks whether this pid exists.
            alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive, "the grandchild outlived the deadline");
    }

    #[test]
    fn a_repo_with_no_commits_or_detached_head_is_refused_with_a_named_error() {
        let unborn = tempfile::tempdir().unwrap();
        git(unborn.path(), &["init", "-q", "-b", "main"]);
        let err = match WorktreeRun::create(unborn.path(), "r-unborn", 1) {
            Ok(_) => panic!("expected unborn repo to fail"),
            Err(e) => e,
        };
        assert!(
            matches!(err, WorktreeError::NoCommits { .. }),
            "expected NoCommits, got: {err}"
        );

        let detached = tempfile::tempdir().unwrap();
        init_repo_with_commit(detached.path(), &[("base.txt", "hello\n")]);
        let head = git(detached.path(), &["rev-parse", "HEAD"]);
        git(detached.path(), &["checkout", "-q", "--detach", &head]);
        let err = match WorktreeRun::create(detached.path(), "r-detached", 1) {
            Ok(_) => panic!("expected detached HEAD to fail"),
            Err(e) => e,
        };
        assert!(
            matches!(err, WorktreeError::DetachedHead { .. }),
            "expected DetachedHead, got: {err}"
        );
    }

    /// `#2856`: a `git worktree add -b` that fails leaves the branch ref it created behind — the
    /// guard's `Drop` only cleans the worktrees already in its list, and this one is pushed after
    /// the add succeeds. A nonce makes it unlikely to block the next run, but the ref is still
    /// debris in the person's repository.
    #[cfg(unix)]
    #[test]
    fn a_worktree_add_that_fails_does_not_leak_the_branch_it_created() {
        use std::os::unix::fs::PermissionsExt;
        let repo = tempfile::tempdir().unwrap();
        init_repo_with_commit(repo.path(), &[("base.txt", "base\n")]);

        // `git worktree add -b` creates the branch ref and *then* creates `.git/worktrees/<name>`.
        // Making that directory unwritable fails the add at exactly the step the audit describes —
        // after the ref exists, before the worktree is pushed into the guard's list — and unlike a
        // nonce we do not control, it fails every time.
        let wt_meta = repo.path().join(".git/worktrees");
        std::fs::create_dir_all(&wt_meta).unwrap();
        std::fs::set_permissions(&wt_meta, std::fs::Permissions::from_mode(0o555)).unwrap();

        let err = match WorktreeRun::create(repo.path(), "leak", 1) {
            Ok(_) => panic!("a worktree that cannot be created must fail"),
            Err(e) => e,
        };
        // git removes the `.git/worktrees` directory again when the add fails and it is left
        // empty, so the mode is only worth putting back if it survived — either way the temp dir
        // goes at the end of the test.
        let _ = std::fs::set_permissions(&wt_meta, std::fs::Permissions::from_mode(0o755));
        assert!(
            matches!(err, WorktreeError::CreateFailed { .. }),
            "expected CreateFailed, got: {err}"
        );

        let after = git(repo.path(), &["branch", "--list", "eclipse/flare/*"]);
        assert!(
            after.trim().is_empty(),
            "the failed add leaked the branch it had created: {after}"
        );
    }

    /// `#2856` and its converse: a branch that was already in the repository before the run must
    /// survive — only the ref this add *created* is debris. The branch a run creates carries a
    /// random nonce (`eclipse/flare/<run>-<nonce>/<n>`), so a collision cannot be constructed
    /// through this API and the test is of the guard's *shape*: a run whose name is free creates
    /// its branch, and a clean run's own branch is the only thing `cleanup` removes.
    #[test]
    fn a_clean_run_removes_only_the_branch_it_created() {
        let repo = tempfile::tempdir().unwrap();
        init_repo_with_commit(repo.path(), &[("base.txt", "base\n")]);
        git(repo.path(), &["branch", "eclipse/flare/unrelated/1"]);

        let mut wt = WorktreeRun::create(repo.path(), "kept", 1).unwrap_or_else(|e| {
            panic!("the run should still be able to make its own branch: {e}");
        });
        let mine = wt.get(1).unwrap().branch.clone();
        wt.cleanup();

        let listed = git(repo.path(), &["branch", "--list", "eclipse/flare/*"]);
        assert!(
            listed.contains("eclipse/flare/unrelated/1"),
            "a branch the run never created was deleted: {listed:?}"
        );
        assert!(
            !listed.contains(&mine),
            "the run's own branch outlived its cleanup: {listed:?}"
        );
    }

    #[test]
    fn two_worktrees_writing_different_files_both_land_in_one_merge() {
        let repo = tempfile::tempdir().unwrap();
        init_repo_with_commit(repo.path(), &[("base.txt", "base\n")]);
        let before_count: usize = git(repo.path(), &["rev-list", "--count", "HEAD"])
            .parse()
            .unwrap();

        let mut wt = WorktreeRun::create(repo.path(), "run-disjoint", 2).unwrap();
        assert_eq!(wt.base_branch(), "main");
        assert_eq!(wt.worktrees().len(), 2);

        let w1 = wt.get(1).unwrap().workspace.clone();
        let w2 = wt.get(2).unwrap().workspace.clone();
        assert_ne!(w1, w2);

        std::fs::write(w1.join("alpha.txt"), "from flare 1\n").unwrap();
        std::fs::write(w2.join("beta.txt"), "from flare 2\n").unwrap();

        // Neither write touched the base repo yet.
        assert!(!repo.path().join("alpha.txt").exists());
        assert!(!repo.path().join("beta.txt").exists());

        let c1 = wt.commit_flare(1).unwrap();
        let c2 = wt.commit_flare(2).unwrap();
        assert_eq!(c1.files, vec!["alpha.txt"]);
        assert_eq!(c2.files, vec!["beta.txt"]);

        let summary = wt.merge_back(&[c1, c2]).unwrap();
        assert_eq!(summary.base_branch, "main");
        assert_eq!(summary.landed_flares, vec![1, 2]);
        assert_eq!(summary.landed_files, vec!["alpha.txt", "beta.txt"]);

        wt.cleanup();

        // Disk state in base repo: both files landed and base.txt survived.
        assert_eq!(
            std::fs::read_to_string(repo.path().join("alpha.txt")).unwrap(),
            "from flare 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("beta.txt")).unwrap(),
            "from flare 2\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("base.txt")).unwrap(),
            "base\n"
        );

        // One merge commit on main's first-parent history.
        let after_first_parent: usize = git(
            repo.path(),
            &["rev-list", "--first-parent", "--count", "HEAD"],
        )
        .parse()
        .unwrap();
        assert_eq!(
            after_first_parent,
            before_count + 1,
            "one merge commit on the base branch"
        );

        // Cleanup removed every temporary worktree and branch.
        assert!(git(repo.path(), &["branch", "--list", "eclipse/flare/*"]).is_empty());
        assert_eq!(
            git(repo.path(), &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count(),
            1
        );
    }

    #[test]
    fn two_worktrees_writing_the_same_file_are_detected_and_the_merge_refuses() {
        let repo = tempfile::tempdir().unwrap();
        init_repo_with_commit(repo.path(), &[("shared.txt", "original\n")]);

        let mut wt = WorktreeRun::create(repo.path(), "run-collide", 2).unwrap();
        std::fs::write(wt.get(1).unwrap().workspace.join("shared.txt"), "flare 1\n").unwrap();
        std::fs::write(wt.get(2).unwrap().workspace.join("shared.txt"), "flare 2\n").unwrap();

        let c1 = wt.commit_flare(1).unwrap();
        let c2 = wt.commit_flare(2).unwrap();

        let err = wt.merge_back(&[c1, c2]).unwrap_err();
        match err {
            WorktreeError::Collisions(list) => {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].path, "shared.txt");
                assert_eq!(list[0].first_flare, 1);
                assert_eq!(list[0].second_flare, 2);
            }
            other => panic!("expected Collisions, got: {other}"),
        }

        wt.cleanup();

        // Disk state in base repo is untouched: never silent last-writer-wins.
        assert_eq!(
            std::fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
            "original\n"
        );
        assert!(git(repo.path(), &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn a_merge_conflicting_with_the_base_branch_refuses_and_leaves_the_repo_clean() {
        let repo = tempfile::tempdir().unwrap();
        init_repo_with_commit(repo.path(), &[("a.txt", "base\n")]);

        let mut wt = WorktreeRun::create(repo.path(), "run-conflict", 1).unwrap();
        std::fs::write(wt.get(1).unwrap().workspace.join("a.txt"), "from flare\n").unwrap();
        let c1 = wt.commit_flare(1).unwrap();

        // Advance the base branch on the same file to force a real git merge conflict.
        std::fs::write(repo.path().join("a.txt"), "from base\n").unwrap();
        git(repo.path(), &["add", "a.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "concurrent base edit"]);

        let err = wt.merge_back(&[c1]).unwrap_err();
        assert!(
            matches!(err, WorktreeError::MergeConflict { .. }),
            "expected MergeConflict, got: {err}"
        );

        wt.cleanup();

        assert_eq!(
            std::fs::read_to_string(repo.path().join("a.txt")).unwrap(),
            "from base\n"
        );
        assert!(!repo.path().join(".git/MERGE_HEAD").exists());
        assert!(git(repo.path(), &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn a_refused_merge_keeps_the_flare_branches_that_hold_the_work() {
        // `cleanup` force-removed every branch after a refused merge, so the only copy of what
        // each flare wrote went with it (#784). `keep` names them and stops `Drop` from deleting
        // them.
        let repo = tempfile::tempdir().unwrap();
        init_repo_with_commit(repo.path(), &[("a.txt", "base\n")]);

        let wt = WorktreeRun::create(repo.path(), "run-keep", 2).unwrap();
        let branches: Vec<String> = wt.worktrees.iter().map(|w| w.branch.clone()).collect();
        assert_eq!(branches.len(), 2);
        for (n, workspace) in wt.worktrees.iter().map(|w| (w.n, w.workspace.clone())) {
            std::fs::write(workspace.join(format!("f{n}.txt")), format!("flare {n}\n")).unwrap();
        }

        let mut wt = wt;
        let kept = wt.keep();
        assert_eq!(kept, branches);
        drop(wt);

        for branch in &kept {
            assert!(
                !git(repo.path(), &["branch", "--list", branch]).is_empty(),
                "branch {branch} was deleted by Drop after a refused merge"
            );
        }
    }

    #[test]
    fn dropping_a_worktree_run_removes_its_worktrees_and_branches() {
        let repo = tempfile::tempdir().unwrap();
        init_repo_with_commit(repo.path(), &[("base.txt", "base\n")]);

        let wt = WorktreeRun::create(repo.path(), "run-drop", 2).unwrap();
        assert_eq!(
            git(repo.path(), &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count(),
            3
        );
        drop(wt);

        assert_eq!(
            git(repo.path(), &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count(),
            1
        );
        assert!(git(repo.path(), &["branch", "--list", "eclipse/flare/*"]).is_empty());
    }
    /// `#757`: a `git` that never returns used to hold the caller for ever, because
    /// `Command::output()` has no deadline and no cancel. The deadline is what ends it now.
    #[test]
    fn a_command_that_never_returns_is_killed_at_the_deadline() {
        let started = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let err = run_bounded(&mut cmd, Duration::from_millis(200), "sleep 30".into())
            .expect_err("a 30 s command must not be reported as finished");
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(5),
            "the deadline was 200 ms and the call took {took:?}"
        );
        match err {
            WorktreeError::TimedOut { what, secs } => {
                assert_eq!(what, "sleep 30");
                assert_eq!(secs, 0, "200 ms rounds down to 0 whole seconds");
            }
            other => panic!("expected TimedOut, got {other:?}"),
        }
    }

    /// The other half: a command that finishes is still reported with its output, and a command
    /// that writes more than a pipe buffer does not deadlock on its own stdout.
    #[test]
    fn a_finished_command_keeps_its_status_and_both_pipes() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "yes eclipse | head -c 200000; echo boom >&2; exit 3"]);
        let out = run_bounded(&mut cmd, Duration::from_secs(30), "yes".into()).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout.len(), 200_000);
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "boom");
    }

    /// And a grandchild that keeps the pipe open after its parent exited cannot outlive the
    /// deadline either.
    #[test]
    fn a_pipe_held_by_a_grandchild_does_not_outlive_the_deadline() {
        let started = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "(sleep 30) & exit 0"]);
        let err = run_bounded(&mut cmd, Duration::from_millis(200), "orphan".into())
            .expect_err("the pipe stays open, so the call must not claim a clean finish");
        assert!(matches!(err, WorktreeError::TimedOut { .. }), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the pipe outlived the deadline: {:?}",
            started.elapsed()
        );
    }
    /// `#757`'s other half: even a call that must wait is not waited for *on the runtime thread*.
    /// A single-threaded runtime is what makes this a test rather than a hope — a blocking call
    /// left on it would stop the timer below, and five 50 ms sleeps would not all land.
    #[tokio::test(flavor = "current_thread")]
    async fn a_command_on_the_blocking_pool_leaves_the_runtime_running() {
        let started = Instant::now();
        let task = tokio::task::spawn_blocking(|| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 30"]);
            run_bounded(&mut cmd, Duration::from_secs(5), "sleep 30".into())
        });
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let err = task
            .await
            .expect("the blocking task finished")
            .expect_err("a 30 s command must not be reported as finished");
        assert!(matches!(err, WorktreeError::TimedOut { .. }), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the test waited longer than the command's own deadline: {:?}",
            started.elapsed()
        );
    }
}
