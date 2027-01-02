//! `eclipse upgrade` and `eclipse upgrade --check`: bring a self-hosted install up to date
//! without a manual clone, and say what changed.
//!
//! What an upgrade replaces is the binaries. Config and sessions are never opened for writing.
//! Which half runs is the install record's decision, not a guess from the disk: a `source`
//! install is rebuilt from the checkout it names, through the same `install.sh` that put it
//! there; a `release` install is handed to [`crate::release`], which downloads and verifies a
//! tag's tarball. A checkout with local edits is refused before anything is fetched: there is
//! no `stash`, no `reset --hard`, no `checkout` over a file here.
//!
//! Every process this module starts goes through [`Runner`], so the tests can watch exactly what
//! a `--dry-run` runs (nothing that changes anything) without a real build.

use crate::ui::Style;
use anyhow::{bail, Result};
use eclipse_core::config::{Track, UpdateConfig};
use eclipse_core::session::{held_locks, HeldLock};
use eclipse_core::update::{Channel, InstallMarker};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Commits listed before "and N more". Twenty fits a terminal beside its header, keeps a cron
/// mail short, and the count line above the list is always the true total.
pub const LOG_CAP: usize = 20;

#[derive(Debug, Clone, Copy, Default)]
pub struct Opts {
    /// Report only; exit status says whether an upgrade would take anything.
    pub check: bool,
    /// Print every command that would run and run none that changes anything.
    pub dry_run: bool,
    /// Leave the gateway process alone. It holds the old build in memory, so without this the
    /// upgrade ends with one command that the person did not have to remember to run.
    pub no_restart: bool,
    /// Wait this many seconds for live runs to end before anything moves, instead of refusing on
    /// the first lock it finds (`#1612`). Only `/upgrade` sets it: the command runs inside the
    /// gateway's own detached unit, where the turns it is waiting for belong to other people and
    /// nothing is asking a person to try again later.
    pub wait_for_idle: u64,
}

/// Where the facts live, resolved by the caller so tests can point them anywhere.
pub struct Setup {
    pub marker: PathBuf,
    /// Every directory a run could hold a session lock in.
    pub session_dirs: Vec<PathBuf>,
    /// Where the release channel asks for a newer tag. Unused by the source channel, kept here
    /// so both channels read one place.
    pub update: UpdateConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing to take.
    Current,
    /// `--check` found commits (or a stale build) an upgrade would take.
    Behind,
    /// The binaries were replaced.
    Upgraded,
    /// `--dry-run` printed its plan.
    Planned,
}

/// One process to start.
#[derive(Debug, Clone)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub dir: Option<PathBuf>,
    /// Let the child write to this terminal (the build), instead of capturing its output.
    pub stream: bool,
    /// Do not let git stop and ask for a password: for the unattended `--check`.
    pub no_prompt: bool,
}

impl Cmd {
    fn git(ws: &Path, args: &[&str]) -> Cmd {
        let mut full = vec!["-C".to_string(), ws.display().to_string()];
        full.extend(args.iter().map(|a| a.to_string()));
        Cmd {
            program: "git".into(),
            args: full,
            dir: None,
            stream: false,
            no_prompt: false,
        }
    }

    pub fn display(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, Clone, Default)]
pub struct Out {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub trait Runner {
    fn run(&self, cmd: &Cmd) -> std::io::Result<Out>;

    /// Run `cmd` with an explicit timeout (`#3184`), defaulting to [`Runner::run`] for test fakes.
    fn run_within(&self, cmd: &Cmd, _timeout: std::time::Duration) -> std::io::Result<Out> {
        self.run(cmd)
    }
}

/// How long a non-streaming child may run before it is killed. A stuck fetch or a stuck
/// `sha256sum` is indistinguishable from a slow one at the start, but it is not a pin the
/// whole upgrade hangs on.
pub const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, cmd: &Cmd) -> std::io::Result<Out> {
        let mut c = Command::new(&cmd.program);
        c.args(&cmd.args).stdin(Stdio::null());
        if let Some(dir) = &cmd.dir {
            c.current_dir(dir);
        }
        if cmd.no_prompt {
            c.env("GIT_TERMINAL_PROMPT", "0");
        }
        if cmd.stream {
            // The build is the one command that may legitimately run for many minutes.
            let status = c.status()?;
            return Ok(Out {
                success: status.success(),
                ..Out::default()
            });
        }
        run_with_timeout(&mut c, COMMAND_TIMEOUT)
    }

    fn run_within(&self, cmd: &Cmd, timeout: std::time::Duration) -> std::io::Result<Out> {
        let mut c = Command::new(&cmd.program);
        c.args(&cmd.args).stdin(Stdio::null());
        if let Some(dir) = &cmd.dir {
            c.current_dir(dir);
        }
        if cmd.no_prompt {
            c.env("GIT_TERMINAL_PROMPT", "0");
        }
        run_with_timeout(&mut c, timeout)
    }
}

/// Run a non-streaming child with a deadline. A child that outlives it is killed and
/// reported as `TimedOut`; its stdout/stderr are discarded.
fn run_with_timeout(c: &mut Command, timeout: std::time::Duration) -> std::io::Result<Out> {
    use std::io::Read;
    c.stdout(Stdio::piped());
    c.stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    // The child is dead; the reader threads may still be blocked on a
                    // grandchild that inherited the pipes, so they are left to finish on their
                    // own and the output is discarded.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("command did not finish within {timeout:?}"),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(Out {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// The directories to look for live runs in: the configured sessions directory (when the config
/// could be read), the default profile's, and every named profile's — `<root>/profiles/<name>/state
/// /sessions`, beside that profile's config — because the binary being replaced is shared by all of
/// them.
///
/// `#376`: this used to build `<state>/profiles/<name>/sessions` from the *state* directory, a
/// layout that stopped existing when a profile became `<root>/profiles/<name>` with its own
/// `state/` inside. The guard that stops an upgrade replacing the binary under a live turn
/// therefore saw only the profile the upgrade itself was run from, and silently did nothing for
/// every other one. The test made the old shape by hand, so it passed while the real one was
/// uncovered.
pub fn session_dirs(root: &Path, configured: Option<PathBuf>) -> Vec<PathBuf> {
    // One implementation, in core: `/restart` counts the turns it is about to drop with the same
    // walk, and a count that disagrees with this guard is worse than no count (`#1613`).
    eclipse_core::maintenance::session_dirs(root, configured)
}

pub struct Term<'a> {
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub style: Style,
    pub err_style: Style,
}

fn short(id: &str) -> &str {
    id.get(..7).unwrap_or(id)
}

/// A checkout, as the git commands see it.
struct Repo<'a> {
    runner: &'a dyn Runner,
    ws: &'a Path,
    no_prompt: bool,
}

impl Repo<'_> {
    fn cmd(&self, args: &[&str]) -> Cmd {
        let mut c = Cmd::git(self.ws, args);
        c.no_prompt = self.no_prompt;
        c
    }

    fn output(&self, args: &[&str]) -> Result<Out> {
        let cmd = self.cmd(args);
        self.runner
            .run(&cmd)
            .map_err(|e| anyhow::anyhow!("could not run `{}`: {e}", cmd.display()))
    }

    /// Untrimmed stdout of a git command that must succeed; its own words if it does not.
    fn capture_raw(&self, args: &[&str]) -> Result<String> {
        let out = self.output(args)?;
        if !out.success {
            bail!("`git {}` failed: {}", args.join(" "), out.stderr.trim());
        }
        Ok(out.stdout)
    }

    fn capture(&self, args: &[&str]) -> Result<String> {
        Ok(self.capture_raw(args)?.trim().to_string())
    }

    fn count(&self, range: &str) -> Result<usize> {
        let text = self.capture(&["rev-list", "--count", range])?;
        text.parse()
            .map_err(|_| anyhow::anyhow!("`git rev-list --count {range}` printed {text:?}"))
    }
}

/// Tracked files with local changes, as `XY path`. Untracked files are not edits to lose, and
/// git itself refuses a pull that would overwrite one.
fn dirty_files(repo: &Repo) -> Result<Vec<String>> {
    let out = repo.capture_raw(&["status", "--porcelain", "-z", "--untracked-files=no"])?;
    let mut files = Vec::new();
    let mut entries = out.split('\0').filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        let (code, path) = entry.split_at(entry.len().min(2));
        files.push(format!("{code} {}", path.trim_start()));
        // A rename or copy carries its source as a second entry.
        if code.contains('R') || code.contains('C') {
            entries.next();
        }
    }
    Ok(files)
}

/// The install record, or the refusal that says how to make one.
fn load_marker(setup: &Setup) -> Result<InstallMarker> {
    match InstallMarker::load(&setup.marker)? {
        Some(m) => Ok(m),
        None => bail!(
            "no install record at {}: `eclipse upgrade` only upgrades an install made by \
             install.sh, which writes that file. Run install.sh once from your checkout (with \
             --prefix DIR if you used one) and try again",
            setup.marker.display()
        ),
    }
}

/// The checkout a source install is rebuilt from. Checked before anything is fetched: a record
/// that points at a tree which is gone is a refusal, not a reason to install somewhere new.
fn locate_checkout(setup: &Setup, marker: &InstallMarker) -> Result<PathBuf> {
    let Some(workspace) = marker.workspace.clone() else {
        bail!(
            "{} does not say which checkout the install was built from (it was written by an \
             older install.sh). Run install.sh once from your checkout to record it",
            setup.marker.display()
        );
    };
    if !workspace.join("install.sh").is_file() {
        bail!(
            "{} says the install was built from {}, but there is no install.sh there any more. \
             Run install.sh from the checkout you use now to record it",
            setup.marker.display(),
            workspace.display()
        );
    }
    Ok(workspace)
}

/// `#3018`: the swap lock, held by the upgrade for the length of the swap.
///
/// `no_run_in_progress` below is a snapshot; this is the other half that closes the window. A run
/// about to start asks [`eclipse_core::session::upgrade_in_progress`], so neither side can slip
/// through the other's check.
pub(crate) fn take_swap_locks(setup: &Setup) -> Result<Vec<eclipse_core::session::UpgradeLock>> {
    let mut locks = Vec::new();
    for dir in &setup.session_dirs {
        // A directory that does not exist holds nothing to swap under: a run creating it later
        // would then start during the swap, so it is created and locked rather than skipped.
        match eclipse_core::session::UpgradeLock::take(dir)? {
            Some(lock) => locks.push(lock),
            None => bail!(
                "an upgrade is already swapping the binaries under {} — wait for it to finish, \
                 then run `eclipse upgrade` again",
                dir.display()
            ),
        }
    }
    Ok(locks)
}

/// Refuse while a run holds a session: replacing the binary under it could lose the session.
pub(crate) fn no_run_in_progress(setup: &Setup) -> Result<()> {
    let runs: Vec<HeldLock> = setup
        .session_dirs
        .iter()
        .flat_map(|d| held_locks(d))
        .collect();
    if let Some(first) = runs.first() {
        bail!(
            "a run is in progress (session {} is held by {}): replacing the binary under it \
             could lose the session. Wait for it to finish, or stop it, then run \
             `eclipse upgrade` again",
            first.id,
            first.holder
        );
    }
    Ok(())
}

/// The same guard, waiting instead of refusing (`#1612`).
///
/// `/upgrade` runs inside the gateway's detached unit, so a refusal there reaches nobody: the chat
/// was told an upgrade is happening and then nothing would. So the queued unit waits for the turns
/// that are in flight to end — theirs, not its own, since the turn that asked has already ended —
/// and gives up after `secs` with a sentence, because a wait with no end is a hang with a nicer
/// name.
///
/// It never overrides a lock: that lock is what keeps a session from being written by two
/// processes, and "the person asked for an upgrade" is not a reason to risk it.
pub(crate) fn wait_for_idle(setup: &Setup, secs: u64, term: &mut Term) -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut announced = 0usize;
    loop {
        let runs: Vec<HeldLock> = setup
            .session_dirs
            .iter()
            .flat_map(|d| held_locks(d))
            .collect();
        if runs.is_empty() {
            if announced > 0 {
                writeln!(
                    term.out,
                    "{} the runs in flight have ended; carrying on",
                    term.style.green("clear:")
                )?;
            }
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            let first = &runs[0];
            bail!(
                "gave up after {secs}s waiting for the runs in flight to end (session {} is held \
                 by {}). The binary was not replaced and the gateway is unchanged; the next \
                 `/upgrade` tries again, or stop the run first",
                first.id,
                first.holder
            );
        }
        // Said once per count, not on every pass: a line a second is noise in a journal.
        if announced != runs.len() {
            announced = runs.len();
            writeln!(
                term.out,
                "waiting for {} run{} to end before replacing the binary (up to {secs}s){}",
                runs.len(),
                if runs.len() == 1 { "" } else { "s" },
                term.style
                    .dim(&format!(": session {} is held", first_of(&runs)))
            )?;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

fn first_of(runs: &[HeldLock]) -> &str {
    runs.first().map(|h| h.id.as_str()).unwrap_or("?")
}

/// Which lock check an upgrade does: wait when the caller asked to, refuse otherwise.
///
/// `#1612`: the queued unit waits for the runs in flight; a person at a prompt is told to try
/// again later, because they can do something about it.
///
/// `#2209`: one decision, because there are two checks — before anything moves and again after the
/// fetch, since a session started during the fetch must not have the binary replaced under it. The
/// second one used to refuse outright, so `/upgrade --wait-for-idle` waited for the first lock and
/// then bailed on the one that appeared during the fetch, in the unit nobody is reading.
fn wait_or_refuse(setup: &Setup, opts: &Opts, term: &mut Term) -> Result<()> {
    match opts.wait_for_idle {
        0 => no_run_in_progress(setup),
        secs => wait_for_idle(setup, secs, term),
    }
}

/// The branch an upgrade follows, and the refusal when the checkout is not on it.
///
/// The ref comes from `[update] track`, never from `@{u}`: a checkout parked on a feature branch
/// has an upstream too, and pulling it would make that branch an update channel nobody chose.
/// Nothing is fetched or pulled before this returns.
fn followed_branch(repo: &Repo, workspace: &Path, track: Track) -> Result<String> {
    let wanted = track.branch();
    let out = repo.output(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    let found = out.stdout.trim();
    if !out.success || found.is_empty() {
        bail!(
            "could not tell which branch the checkout at {} is on ({}). `eclipse upgrade` \
             follows `{wanted}`, and it will not pull into a checkout it cannot identify",
            workspace.display(),
            out.stderr.trim()
        );
    }
    if found != wanted {
        let on = if found == "HEAD" {
            "a detached HEAD (not on a branch)".to_string()
        } else {
            format!("`{found}`")
        };
        bail!(
            "the checkout at {} is on {on}, and `eclipse upgrade` follows `{wanted}` — the only \
             branch it ever pulls. Nothing was fetched. Check the checkout out onto it \
             (`git -C {} switch {wanted}`), or clone `{wanted}` afresh and install from that",
            workspace.display(),
            workspace.display()
        );
    }
    Ok(found.to_string())
}

/// Run `eclipse upgrade` (or `--check`). The returned verdict decides the exit status; an `Err`
/// is a refusal or a failure whose message is the whole explanation.
///
/// Two channels, one entry point: a checkout is pulled and rebuilt, a release tarball is
/// downloaded and swapped. The choice is the marker's, never a guess from what is on disk.
pub fn run(opts: &Opts, setup: &Setup, runner: &dyn Runner, term: &mut Term) -> Result<Verdict> {
    let marker = load_marker(setup)?;
    // `#2409`: the facts the final line reports — what was serving, when the request arrived and
    // what the upgrade will disturb.
    let started = std::time::Instant::now();
    let started_at = eclipse_core::maintenance::now();
    let from_version = installed_version();
    let from_shape = config_shape();
    let turns = live_turns(setup);
    let sessions = session_count(setup);
    let binary = marker.prefix.join("bin").join("eclipse");
    if !binary.is_file() {
        bail!(
            "{} says eclipse was installed under {}, but {} does not exist. Nothing was \
             changed, and nothing will be installed anywhere new: if the install was moved or \
             removed, run install.sh again (with --prefix DIR for the new place) to record it",
            setup.marker.display(),
            marker.prefix.display(),
            binary.display()
        );
    }
    if marker.channel == Channel::Release {
        return crate::release::run(opts, setup, &marker, runner, term);
    }
    let workspace = locate_checkout(setup, &marker)?;
    let repo = Repo {
        runner,
        ws: &workspace,
        no_prompt: opts.check,
    };

    let inside = repo.output(&["rev-parse", "--is-inside-work-tree"])?;
    if !inside.success {
        bail!(
            "{} is not a git checkout ({}), so there is nothing to fetch. Run install.sh from \
             a clone of github.com/mmhorda/eclipse to record one",
            workspace.display(),
            inside.stderr.trim()
        );
    }

    let dirty = dirty_files(&repo)?;
    if !dirty.is_empty() {
        let list = dirty
            .iter()
            .map(|f| format!("  {f}"))
            .collect::<Vec<_>>()
            .join("\n");
        if !opts.check {
            bail!(
                "{} has local changes, and an upgrade will not stash, reset or check out over \
                 them. Commit or discard these, then run it again:\n{list}",
                workspace.display()
            );
        }
        writeln!(
            term.err,
            "{} {} has local changes ({} file(s)); `eclipse upgrade` would refuse until they are \
             committed or discarded:\n{list}",
            term.err_style.yellow("warning:"),
            workspace.display(),
            dirty.len()
        )?;
    }

    if !opts.check {
        // `#1612`: the queued unit waits for the runs in flight; a person at a prompt is told to
        // try again later, because they can do something about it.
        wait_or_refuse(setup, opts, term)?;
    }

    let branch = followed_branch(&repo, &workspace, setup.update.track)?;
    let target = format!("origin/{branch}");

    let mut install = vec![
        workspace.join("install.sh").display().to_string(),
        "--upgrade".to_string(),
        "--prefix".to_string(),
        marker.prefix.display().to_string(),
    ];
    if marker.build.as_deref() == Some("debug") {
        install.push("--debug".to_string());
    }
    let install_cmd = Cmd {
        program: install.remove(0),
        args: install,
        dir: Some(workspace.clone()),
        stream: true,
        no_prompt: false,
    };

    let head_range = format!("HEAD..{target}");
    let log_cmd = repo.cmd(&["log", "--oneline", "-n", &LOG_CAP.to_string(), &head_range]);

    if opts.dry_run {
        // `#3018`: a plan that cannot say *what* it would take is a guess. The fetch is a read —
        // the same GET `--check` makes — so a dry run makes it, says that it did, and names the
        // commits or the tag it would land on. Everything after it that changes anything still
        // does not run.
        writeln!(
            term.out,
            "dry run: fetching {} to find out what is new (a request, nothing is changed)",
            target
        )?;
        let fetched = repo.output(&["fetch"])?;
        if !fetched.success {
            bail!(
                "could not fetch {} for the checkout at {}: {}. The remote may be unreachable; \
                 nothing was changed",
                target,
                workspace.display(),
                fetched.stderr.trim()
            );
        }
        let to_take = repo.count(&head_range)?;
        if to_take == 0 {
            writeln!(
                term.out,
                "{} nothing to take: {} is already in the checkout",
                term.style.green("dry run:"),
                target
            )?;
        } else {
            writeln!(
                term.out,
                "dry run: an upgrade would take {} new commit{} from {target}:",
                to_take,
                if to_take == 1 { "" } else { "s" }
            )?;
            let log =
                repo.capture(&["log", "--oneline", "-n", &LOG_CAP.to_string(), &head_range])?;
            for line in log.lines() {
                writeln!(term.out, "  {line}")?;
            }
            if to_take > LOG_CAP {
                writeln!(
                    term.out,
                    "  \u{2026} and {} more (`git -C {} log --oneline {head_range}`)",
                    to_take - LOG_CAP,
                    workspace.display()
                )?;
            }
        }
        let mut plan = vec![
            log_cmd,
            repo.cmd(&["merge", "--ff-only", &target]),
            install_cmd,
        ];
        // A plan that stops at the install would leave out the half of the upgrade the reader
        // has to notice: the process that keeps the old build until it is restarted.
        if !opts.no_restart && crate::gateway_cli::installed_unit().is_some() {
            plan.push(systemctl(&["restart", crate::gateway_cli::SERVICE_NAME]));
        }
        writeln!(
            term.out,
            "dry run: nothing below is run. An upgrade would run:"
        )?;
        for c in &plan {
            writeln!(term.out, "  {}", c.display())?;
        }
        writeln!(
            term.out,
            "Sessions are never touched. The config's values are not changed either: \
             `config migrate` runs afterwards to add a setting this build reads, and \
             `eclipse config migrate --dry-run` shows that list before you upgrade."
        )?;
        return Ok(Verdict::Planned);
    }

    let fetch = repo.output(&["fetch"])?;
    if !fetch.success {
        bail!(
            "could not fetch {} for the checkout at {}: {}. The remote may be unreachable; \
             nothing was changed",
            target,
            workspace.display(),
            fetch.stderr.trim()
        );
    }
    // The fetch brought the remote's branches; `main` has to be among them. A checkout fed by a
    // remote that is not called `origin`, or one that does not carry `main`, has nothing to
    // follow — naming the ref is better than pulling one that is not there.
    if !repo
        .output(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{target}^{{commit}}"),
        ])?
        .success
    {
        bail!(
            "the checkout at {} has no `{target}` after `git fetch`, so there is nothing to \
             follow. Its remote may carry no {branch}, or may not be called \
             `origin`; `git -C {} fetch origin {branch}` creates it",
            workspace.display(),
            workspace.display()
        );
    }

    let head = repo.capture(&["rev-parse", "HEAD"])?;
    let installed = marker.commit.clone().filter(|c| !c.is_empty());
    // What the install is missing is measured from the build that is installed, not from the
    // checkout: after a manual `git pull`, or a build that failed halfway through an upgrade,
    // the checkout is current and the binaries are not.
    let stale = installed.as_deref().is_some_and(|c| c != head);
    let base = installed
        .as_deref()
        .filter(|c| {
            repo.output(&["cat-file", "-e", &format!("{c}^{{commit}}")])
                .is_ok_and(|o| o.success)
        })
        .unwrap_or("HEAD")
        .to_string();
    let range = format!("{base}..{target}");
    let incoming = repo.count(&range)?;
    let to_pull = repo.count(&head_range)?;

    if to_pull == 0 && !stale {
        writeln!(
            term.out,
            "{} {} on {target}",
            term.style.green("already up to date:"),
            short(&head)
        )?;
        // Nothing to install, but the config can still be a shape behind: a machine upgraded by
        // `install.sh` (or one that took a build before this command existed) has the new binaries
        // and the old file. Without this, the only way to migrate is to remember `config migrate`,
        // and an upgrade is the moment a person expects their file to catch up. `--check` stays a
        // read-only question and does not.
        if !opts.check {
            migrate_config(term, &marker.prefix)?;
            refresh_manual(term, &marker.prefix)?;
            // `#2715`: the config can be a shape behind with no binary moved, and that is exactly
            // what `doctor` names. `--check` stays a question and writes nothing.
            if !opts.dry_run {
                let version = marker.version.clone().unwrap_or_default();
                doctor_after_upgrade(term, &marker.prefix, &version, sessions_dir(setup))?;
            }
        }
        return Ok(Verdict::Current);
    }

    if incoming > 0 {
        writeln!(
            term.out,
            "{incoming} new commit{} on {target}:",
            if incoming == 1 { "" } else { "s" }
        )?;
        let log = repo.capture(&["log", "--oneline", "-n", &LOG_CAP.to_string(), &range])?;
        for line in log.lines() {
            writeln!(term.out, "  {line}")?;
        }
        if incoming > LOG_CAP {
            writeln!(
                term.out,
                "  \u{2026} and {} more (`git -C {} log --oneline {range}`)",
                incoming - LOG_CAP,
                workspace.display()
            )?;
        }
    }
    if stale {
        writeln!(
            term.out,
            "the installed build ({}) is not the checkout ({}); `eclipse upgrade` rebuilds it",
            short(installed.as_deref().unwrap_or("?")),
            short(&head)
        )?;
    }
    if opts.check {
        return Ok(Verdict::Behind);
    }

    writeln!(
        term.out,
        "{}",
        term.style.dim(
            "Sessions are never touched. The config's values are not changed either: \
             `config migrate` runs afterwards to add a setting this build reads, and \
             `eclipse config migrate --dry-run` shows that list before you upgrade."
        )
    )?;
    if to_pull > 0 {
        let pull = repo.output(&["merge", "--ff-only", &target])?;
        if !pull.success {
            bail!(
                "`git merge --ff-only {target}` failed in {}: {}. An upgrade only ever \
                 fast-forwards: it will not merge or rebase your commits. Nothing was installed; \
                 resolve the checkout by hand and run `eclipse upgrade` again",
                workspace.display(),
                pull.stderr.trim()
            );
        }
    }
    let now = repo.capture(&["rev-parse", "HEAD"])?;
    writeln!(
        term.out,
        "checkout at {}; rebuilding and reinstalling",
        short(&now)
    )?;
    term.out.flush()?;
    // Re-check here, not only before the fetch: a session started during the fetch or the
    // build must not be replaced out from under it — and it is the same decision as the first
    // check, so `--wait-for-idle` waits here too (`#2209`).
    if !opts.check {
        wait_or_refuse(setup, opts, term)?;
    }
    // `#3018`: that check was a snapshot — a run that started a moment after it was not stopped,
    // and the binary it was running from was replaced underneath it. This lock is held for the
    // whole swap and `upgrade_in_progress` is what a run about to start asks, so the window
    // between the check and the swap is closed from both ends. Taken per sessions directory,
    // because that is where runs look.
    let _swap_locks = take_swap_locks(setup)?;
    let built = runner
        .run(&install_cmd)
        .map_err(|e| anyhow::anyhow!("could not run `{}`: {e}", install_cmd.display()))?;
    if !built.success {
        bail!(
            "`{}` failed (its output is above). The checkout is at {} but the installed \
             binaries are still the old ones; fix the build and run `eclipse upgrade` again, \
             which rebuilds from the checkout",
            install_cmd.display(),
            short(&now)
        );
    }
    let took = started.elapsed().as_secs();
    let new_version = installed_version();
    let from_label = if from_version.is_empty() {
        short(installed.as_deref().unwrap_or(&head)).to_string()
    } else {
        from_version.clone()
    };
    let to_label = if new_version.is_empty() {
        short(&now).to_string()
    } else {
        new_version.clone()
    };
    writeln!(
        term.out,
        "{} {from_label} \u{2192} {to_label} in {took} s.",
        term.style.green("upgraded:")
    )?;
    // The binaries are new; the process is not. Say it and do it — the line that used to stand
    // here told the reader to remember to restart, which is the one thing a command should not do.
    // `#404`: a restart that cannot run is a warning, not a failed upgrade.
    //
    // `#2409`: migration runs before the restart so the gateway comes up on the new shape and the
    // back line can name the move.
    let moved = migrate_config(term, &marker.prefix)?;
    let to_shape = config_shape();
    let shape_line = match (from_shape, to_shape, moved) {
        (Some(a), Some(b), true) if a != b => {
            format!("config shape {a} \u{2192} {b} (migrated)")
        }
        (None, Some(b), true) => format!("config shape \u{2192} {b} (migrated)"),
        (_, Some(b), false) => format!("config shape unchanged ({b})"),
        _ => "config shape unchanged".to_string(),
    };
    writeln!(term.out, "  {shape_line}")?;
    let turn_word = if turns == 1 { "turn" } else { "turns" };
    // `#3060`: `1 session(s) intact` — the plural was a suffix rather than a word.
    let session_word = if sessions == 1 { "session" } else { "sessions" };
    writeln!(
        term.out,
        "  {sessions} {session_word} intact, {turns} live {turn_word} finished first"
    )?;
    let facts = eclipse_core::maintenance::Facts {
        from: from_version.clone(),
        from_shape: from_shape.unwrap_or(0),
        to_shape: to_shape.unwrap_or(0),
        turns,
        started: started_at,
    };
    if let Err(e) = after_the_binaries(term, runner, opts, &facts) {
        writeln!(
            term.out,
            "{}",
            term.style
                .dim(&format!("the gateway was not restarted ({e})"))
        )?;
    }
    refresh_manual(term, &marker.prefix)?;
    // `#2715`: after the swap, say whether the install is healthy. Never fatal — the binaries are
    // in place and the upgrade has succeeded whatever `doctor` finds.
    //
    // `#2828`: the notice is filed under `upgrade:<version>:doctor`, and `marker.version` is the
    // version that was installed *before* the swap (it is read at the top and never rewritten in
    // this scope) — so the notice named the release we just left, and collided with any notice an
    // earlier upgrade to that same version had already filed. `new_version` is what the swapped-in
    // binaries answered, read back after the build.
    doctor_after_upgrade(term, &marker.prefix, &new_version, sessions_dir(setup))?;
    Ok(Verdict::Upgraded)
}

/// Run the install's own binary with a deadline through [`Runner`] and null stdin (`#2830`, `#3184`).
fn run_install_binary_with(
    runner: &dyn Runner,
    binary: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::io::Result<Out> {
    let cmd = Cmd {
        program: binary.to_string_lossy().into_owned(),
        args: args.iter().map(|s| (*s).to_string()).collect(),
        dir: None,
        stream: false,
        no_prompt: false,
    };
    runner.run_within(&cmd, timeout)
}

fn run_install_binary(
    binary: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::io::Result<Out> {
    run_install_binary_with(&SystemRunner, binary, args, timeout)
}

/// `#2715`: after the swap, ask whether the install is now *healthy* — and say so.
///
/// `eclipse upgrade` migrated the config and rewrote the manual; neither of those is a check.
/// The two commands that would answer are the two a person has to remember to run (`eclipse
/// config check --strict`, `eclipse doctor`), and a release that retires a key or bumps the shape
/// is exactly the moment the install can be in a state `doctor` would call unhealthy.
///
/// Through the **new** binary, the way `migrate_config` is: the process running this is the build
/// being replaced, and a finding its own `doctor` invented says nothing about the build now
/// installed. `--offline` because an upgrade must not wait on a down endpoint, and `--json` so the
/// rows are read rather than guessed at from prose.
///
/// Never fatal: an upgrade whose binaries were swapped has succeeded. `--check` and `--dry-run`
/// call nothing — a question is not a run (`#601`).
pub(crate) fn doctor_after_upgrade(
    term: &mut Term,
    prefix: &Path,
    version: &str,
    sessions: &Path,
) -> Result<usize> {
    doctor_after_upgrade_within(term, prefix, version, sessions, COMMAND_TIMEOUT)
}

/// [`doctor_after_upgrade`] with the deadline handed in, so a test can prove a hung `doctor` is cut
/// off (`#2830`) without waiting two minutes for it.
pub(crate) fn doctor_after_upgrade_within(
    term: &mut Term,
    prefix: &Path,
    version: &str,
    sessions: &Path,
    timeout: std::time::Duration,
) -> Result<usize> {
    let binary = prefix.join("bin").join("eclipse");
    if !binary.is_file() {
        return Ok(0);
    }
    // `#2830`: through the deadline, like every other process this module starts. A `doctor` that
    // hangs on a wedged endpoint or a slow filesystem used to hold `eclipse upgrade` for ever; the
    // module's own `//!` rule is that every child goes through [`Runner`] and `COMMAND_TIMEOUT`.
    let out = match run_install_binary(&binary, &["doctor", "--json", "--offline"], timeout) {
        Ok(out) => out,
        Err(e) => {
            writeln!(
                term.out,
                "{} could not run {} doctor: {e}",
                term.style.yellow("warning:"),
                binary.display()
            )?;
            return Ok(0);
        }
    };
    // Any exit code is read: `doctor` answers `1` when it has a problem to report, and the JSON
    // body is what says what it found. A build that answers something else (a binary that cannot
    // run its own `doctor`, an older one that has no `--offline`) is not a finding of this
    // upgrade — the upgrade already succeeded.
    let body = out.stdout.clone();
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body.trim()) else {
        return Ok(0);
    };
    let findings = parsed
        .get("findings")
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    // Only what a `doctor` run can act on: `ok` and `note` carry no `fix:`, and a post-upgrade
    // screen that printed thirty of them is one nobody reads.
    let loud: Vec<&serde_json::Value> = findings
        .iter()
        .filter(|f| {
            matches!(
                f.get("level").and_then(|l| l.as_str()),
                Some("warn") | Some("problem")
            )
        })
        .collect();
    if loud.is_empty() {
        writeln!(
            term.out,
            "  {} nothing to report",
            term.style.dim("doctor:")
        )?;
        return Ok(0);
    }
    writeln!(
        term.out,
        "  {} {} finding(s):",
        term.style.yellow("doctor:"),
        loud.len()
    )?;
    for f in &loud {
        let level = f.get("level").and_then(|l| l.as_str()).unwrap_or("warn");
        let area = f.get("area").and_then(|a| a.as_str()).unwrap_or("");
        let detail = f.get("detail").and_then(|d| d.as_str()).unwrap_or("");
        let coloured = if level == "problem" {
            term.style.red("problem")
        } else {
            term.style.yellow("warn")
        };
        writeln!(term.out, "    {coloured}  {area:<10} {detail}")?;
    }
    writeln!(
        term.out,
        "    {} `eclipse doctor` for every finding, `eclipse doctor --fix` for the repairs that          are safe unattended",
        term.style.dim("fix:")
    )?;
    // The notice is what a person who was not watching the terminal sees: one row per upgraded
    // version, because that is the identity of the fact (`#2705`).
    raise_doctor_notice(
        sessions,
        version,
        loud.len(),
        loud.iter()
            .any(|f| f.get("level").and_then(|l| l.as_str()) == Some("problem")),
    );
    Ok(loud.len())
}

/// Where this install keeps its sessions, from the setup the caller resolved.
fn sessions_dir(setup: &Setup) -> &Path {
    setup
        .session_dirs
        .first()
        .map(PathBuf::as_path)
        .unwrap_or_else(|| Path::new(""))
}

/// Raise the `upgrade:<version>:doctor` notice, best effort.
///
/// One notice per upgraded version, deduped by the id: `raise_notices` folds a second raise into
/// the first row rather than adding one. Nothing is written on a box with no store, for the same
/// reason a cron tick leaves `state/` as it found it.
fn raise_doctor_notice(sessions: &Path, version: &str, count: usize, problem: bool) {
    use eclipse_core::notice::{Notice, Severity, SOURCE_UPGRADE};
    // The store the caller already resolved, never the host's config: `upgrade` runs with the
    // caller's environment and a test's scratch home must stay untouched.
    let dir = sessions.to_path_buf();
    if !eclipse_core::session::db_path(&dir).exists() {
        return;
    }
    let severity = if problem {
        Severity::Bad
    } else {
        Severity::Warn
    };
    let notice = Notice::new(
        format!("upgrade:{version}:doctor"),
        severity,
        SOURCE_UPGRADE,
        format!(
            "Upgrade to {version} left {count} {} in `eclipse doctor`",
            if count == 1 { "finding" } else { "findings" }
        ),
        eclipse_core::maintenance::now() * 1000,
    );
    let _ = eclipse_core::session::SessionStore::new(dir).raise_notices(vec![notice]);
}

/// Bring the config forward, with the **new** binary.
///
/// It has to be a subprocess: the process running this function is the build being replaced, and a
/// migration decided by the old binary would add the old build's settings to a file the new build
/// is about to read. `<prefix>/bin/eclipse config migrate` is both the honest version and the one
/// command `doctor` names when an install was upgraded by `install.sh` instead of by `eclipse
/// upgrade` — the two paths converge on one implementation.
///
/// Never fatal: an upgrade that swapped the binaries has succeeded, and a config that is one shape
/// behind still loads. A failure is reported in the output and the exit code stays 0.
pub(crate) fn migrate_config(term: &mut Term, prefix: &std::path::Path) -> Result<bool> {
    let binary = prefix.join("bin").join("eclipse");
    if !binary.is_file() {
        return Ok(false);
    }
    // `#2830`: through the deadline, like every other process this module starts.
    let output = run_install_binary(&binary, &["config", "migrate"], COMMAND_TIMEOUT);
    let moved = match output {
        Ok(out) if out.success => {
            let text = out.stdout;
            // Only say something when the file actually moved: "already current" every time makes
            // an upgrade's output noise, and this runs on every upgrade.
            let moved = text.contains("migrated:");
            if moved {
                for line in text.lines().filter(|l| !l.trim().is_empty()) {
                    writeln!(term.out, "  {line}")?;
                }
            }
            moved
        }
        Ok(out) => {
            writeln!(
                term.out,
                "{} `config migrate` failed; the config is unchanged and still loads: {}",
                term.style.yellow("warning:"),
                out.stderr.trim()
            )?;
            false
        }
        Err(e) => {
            writeln!(
                term.out,
                "{} could not run {} config migrate: {e}",
                term.style.yellow("warning:"),
                binary.display()
            )?;
            false
        }
    };
    Ok(moved)
}

/// Rewrite the manual beside the config, because it describes *this* build and the build just
/// changed. Written whether or not a page is already there: the manual ships with the install, and
/// an install old enough to predate it (`~/.eclipse/docs/` did not exist before 0.10) is the one that
/// needs it most — it is the model on that box that has to answer "what does this key accept", and
/// expecting it to know that `config docs` exists first is the wrong way round.
///
/// Best effort by design — an upgrade that swapped the binaries must not report a failure because
/// a documentation page could not be written.
pub(crate) fn refresh_manual(term: &mut Term, prefix: &std::path::Path) -> Result<()> {
    let binary = prefix.join("bin").join("eclipse");
    if !binary.is_file() {
        return Ok(());
    }
    // `#602`: through the subprocess, exactly like `config migrate`. Run in-process this wrote the
    // manual with the **old** build's `CARGO_PKG_VERSION` and the old build's catalogue, so the page
    // describing the new binary was written by the one it replaced — and the release channel, which
    // never called this at all, left the page the tarball shipped with.
    let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
    let page =
        eclipse_core::config::config_path(&env).map(|config| crate::docs_cli::page_path(&config));
    // `#2830`: through the deadline, like every other process this module starts.
    let docs = run_install_binary(&binary, &["config", "docs"], COMMAND_TIMEOUT);
    match docs {
        Ok(out) if out.success => {
            if let Some(page) = page {
                writeln!(term.out, "{} {}", term.style.dim("manual:"), page.display())?;
            }
        }
        Ok(out) => writeln!(
            term.out,
            "{} `config docs` failed; the manual is the one the last install wrote: {}",
            term.style.yellow("warning:"),
            out.stderr.trim()
        )?,
        Err(e) => writeln!(
            term.out,
            "{} could not run {} config docs: {e}",
            term.style.yellow("warning:"),
            binary.display()
        )?,
    }
    Ok(())
}

/// `systemctl --user …` for the gateway, in the shape the rest of this module runs commands in.
pub(crate) fn systemctl(args: &[&str]) -> Cmd {
    let mut full: Vec<String> = vec!["--user".to_string()];
    full.extend(args.iter().map(|a| a.to_string()));
    Cmd {
        program: "systemctl".into(),
        args: full,
        dir: None,
        stream: false,
        no_prompt: false,
    }
}

/// The version the install record now names — the build that is about to serve.
///
/// Read from `install.json`, which the upgrade has just rewritten (both channels write it before
/// anything restarts), rather than by running the new binary: an extra spawn here would be a second
/// process in the middle of a swap, and the record is the same fact.
///
/// Best effort. The marker's version is only used to refuse announcing a build the gateway is not
/// running, and an empty one falls back to the marker's age — a worse question, never a wrong
/// answer.
fn installed_version() -> String {
    eclipse_core::update::InstallMarker::path(&eclipse_core::config::process_env)
        .and_then(|path| {
            eclipse_core::update::InstallMarker::load(&path)
                .ok()
                .flatten()
        })
        .and_then(|marker| marker.version)
        .unwrap_or_default()
}

/// Leave the marker a gateway reads on its way up (`#1612`, `#1613`) — written only when a detached
/// unit asked for this, so a hand-typed `eclipse upgrade` says nothing to a chat nobody asked from.
fn note_maintenance(facts: &eclipse_core::maintenance::Facts) {
    let _ = eclipse_core::maintenance::note_before_restart_with(
        &eclipse_core::config::process_env,
        &installed_version(),
        eclipse_core::maintenance::now(),
        facts,
    );
}

/// The `config_version` line currently in the config file (`#2409`).
fn config_shape() -> Option<u32> {
    eclipse_core::maintenance::config_shape(&eclipse_core::config::process_env)
}

/// How many stored sessions the upgrade leaves intact (`#2409`).
fn session_count(setup: &Setup) -> usize {
    setup
        .session_dirs
        .first()
        .map(|dir| {
            eclipse_core::session::SessionStore::new(dir.clone())
                .list()
                .map(|rows| rows.len())
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// Live turns across every session directory when the upgrade was asked for (`#2409`).
fn live_turns(setup: &Setup) -> usize {
    setup.session_dirs.iter().map(|d| held_locks(d).len()).sum()
}

/// Take that marker back when the restart it describes did not happen (`#2083`). Nothing to remove
/// is the common case (a hand-typed run wrote no marker), and a failure here is not worth a line.
fn clear_maintenance(env: eclipse_core::config::EnvFn) {
    let Some(state) = env(eclipse_core::maintenance::ENV_STATE) else {
        return;
    };
    eclipse_core::maintenance::clear_marker(std::path::Path::new(&state));
}

/// The gateway's main pid, asked of systemd after the restart (`#2409`).
fn gateway_pid(runner: &dyn Runner) -> Option<u32> {
    let out = runner
        .run(&systemctl(&[
            "show",
            "-p",
            "MainPID",
            "--value",
            crate::gateway_cli::SERVICE_NAME,
        ]))
        .ok()?;
    if !out.success {
        return None;
    }
    let pid: u32 = out.stdout.trim().parse().ok()?;
    (pid > 0).then_some(pid)
}

/// What an upgrade owes the machine once the binaries are in place: the gateway process holds the
/// old build in memory, and nothing else is going to replace it.
pub(crate) fn after_the_binaries(
    term: &mut Term,
    runner: &dyn Runner,
    opts: &Opts,
    facts: &eclipse_core::maintenance::Facts,
) -> Result<()> {
    if crate::gateway_cli::installed_unit().is_none() {
        // No unit, no daemon to be stale — the common case on a machine that only runs the CLI,
        // and it should say nothing at all.
        return Ok(());
    }
    if opts.no_restart {
        writeln!(
            term.out,
            "{}",
            term.style.dim(
                "--no-restart: the gateway still holds the old build; `eclipse gateway restart` \
                 when you want it on the new one"
            )
        )?;
        return Ok(());
    }
    // `#2083`: the marker announces a restart that is about to happen, so it is written once the
    // unit is known to be *active* and immediately before the restart — not before the question.
    // An installed-but-inactive unit used to leave a marker on disk for a restart that never
    // happened, and the next start announced it.
    //
    // `#1612`: it is still written *before* the restart — the gateway reads it on its way up, so a
    // marker written afterwards would describe a restart that had already happened.
    let active = runner.run(&systemctl(&["is-active", crate::gateway_cli::SERVICE_NAME]))?;
    if !(active.success && crate::gateway_cli::is_active_text(&active.stdout)) {
        writeln!(
            term.out,
            "{}",
            term.style.dim(
                "the gateway is installed but not running; `eclipse gateway start` brings up the \
                 new build"
            )
        )?;
        return Ok(());
    }
    note_maintenance(facts);
    let restart_started = std::time::Instant::now();
    let restarted = runner.run(&systemctl(&["restart", crate::gateway_cli::SERVICE_NAME]))?;
    if !restarted.success {
        // The restart did not happen, so the line it would have announced must not be left for the
        // next start to say (`#2083`).
        clear_maintenance(&eclipse_core::config::process_env);
        // The upgrade itself succeeded, so this is a warning and not a failure: the binaries are
        // in place and the next restart picks them up. Failing here would report an upgrade that
        // did happen as one that did not.
        writeln!(
            term.err,
            "{} the gateway did not restart ({}). It is still serving the old build; \
             `eclipse gateway restart` says why",
            term.err_style.yellow("warning:"),
            restarted.stderr.trim()
        )?;
        return Ok(());
    }
    let took = restart_started.elapsed().as_secs();
    let pid = gateway_pid(runner);
    let pid_part = pid
        .map(|p| format!("active (pid {p})"))
        .unwrap_or_else(|| "active".to_string());
    writeln!(
        term.out,
        "{} the new binary is the one serving now (restarted in {took} s, gateway {pid_part})",
        term.style.green("gateway restarted:")
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// A non-streaming child that outlives its deadline is killed and reported, not waited on.
    #[test]
    fn a_command_that_outlives_the_deadline_is_killed() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 5"]);
        let err = run_with_timeout(&mut cmd, std::time::Duration::from_millis(50)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    /// A child that finishes inside the deadline returns its output, as before.
    #[test]
    fn a_command_that_finishes_inside_the_deadline_is_not_killed() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "printf hello"]);
        let out = run_with_timeout(&mut cmd, std::time::Duration::from_secs(10)).unwrap();
        assert!(out.success);
        assert_eq!(out.stdout, "hello");
    }

    /// `#2830`: the three post-swap helpers — `doctor`, `config migrate`, `config docs` — spawned
    /// `std::process::Command` directly, ignoring the module's own rule that every process goes
    /// through [`Runner`] and `COMMAND_TIMEOUT`. A `doctor` that hangs on a wedged endpoint or a
    /// slow filesystem therefore held `eclipse upgrade` for ever instead of being cut off with a
    /// warning. The deadline is handed in here so the test does not wait the real 120 s.
    #[test]
    fn a_hung_doctor_is_cut_off_at_the_deadline_instead_of_holding_the_upgrade() {
        let _serial = crate::repl::serial();
        let dir = std::env::temp_dir().join(format!("eclipse-hungdoctor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let script = dir.join("bin").join("eclipse");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut term = Term {
            out: &mut out,
            err: &mut err,
            style: Style::plain(),
            err_style: Style::plain(),
        };
        let started = std::time::Instant::now();
        let count = doctor_after_upgrade_within(
            &mut term,
            &dir,
            "0.41.9",
            &dir.join("sessions"),
            std::time::Duration::from_millis(200),
        )
        .expect("a hung doctor is a warning, never a failure");
        let took = started.elapsed();
        assert_eq!(count, 0, "nothing was found, because nothing answered");
        assert!(
            took < std::time::Duration::from_secs(5),
            "the upgrade did not wait the child out: {took:?}"
        );
        let said = String::from_utf8_lossy(&out).to_string();
        assert!(
            said.contains("could not run") && said.contains("did not finish within"),
            "the warning says the child was cut off: {said}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;
    use std::cell::RefCell;

    /// `#602`: the manual is rewritten by the binary that was just installed, not by the process
    /// doing the installing. Run in-process it carried the old build's version and catalogue, and
    /// the release channel never rewrote it at all.
    ///
    /// `#906`: it failed about once in a full-suite run and passed alone. Two harness hazards,
    /// both named rather than guessed at: a directory made during another test's brief restrictive
    /// umask window (the reason `repl::serial` exists, and this test makes two directories), and a
    /// sibling test forking while this script's write handle was still open, which leaves a child
    /// holding it so the very next `exec` answers `ETXTBSY` once. The lock closes the first, the
    /// bounded retry closes the second, and the assertion now names what the product said instead of
    /// reporting a bare `NotFound`.
    #[test]
    fn the_manual_is_written_by_the_binary_that_was_just_installed() {
        let _serial = crate::repl::serial();
        // A directory named by the process id collides across the tests that share one process —
        // the trap the release tests already paid for once. The stamp is what makes it this test's.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("eclipse-manual-{}-{stamp}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let said = dir.join("args.txt");
        let script = dir.join("bin").join("eclipse");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$@\" > {}\necho \"wrote the page\"\n",
                said.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let (mut out, mut err) = (Vec::new(), Vec::new());
        // The retry is the harness's, not the product's: an upgrade that cannot run the new binary
        // must keep saying so, and the test must not teach it otherwise.
        let mut attempts = 0;
        while !said.try_exists().unwrap_or(false) {
            out.clear();
            err.clear();
            let mut term = Term {
                out: &mut out,
                err: &mut err,
                style: Style::plain(),
                err_style: Style::plain(),
            };
            refresh_manual(&mut term, &dir).expect("best effort");
            attempts += 1;
            if attempts == 3 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25 * attempts as u64));
        }

        let wrote = std::fs::read_to_string(&said).unwrap_or_else(|e| {
            panic!(
                "the stub binary never wrote {} ({}); refresh_manual said: out={:?} err={:?}",
                said.display(),
                e,
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&err)
            )
        });
        assert_eq!(
            wrote.trim(),
            "config docs",
            "the new binary is the one that writes the page"
        );
        assert!(
            String::from_utf8_lossy(&out).contains("manual:"),
            "and the page it wrote is named: {}",
            String::from_utf8_lossy(&out)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stub install whose `eclipse` answers `doctor --json --offline` with the given body, and
    /// writes its arguments to `<dir>/args.txt` so the test can see what was asked.
    fn stub_install(stamp: &str, doctor_json: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eclipse-doctor-{}-{stamp}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let body = dir.join("doctor.json");
        std::fs::write(&body, doctor_json).unwrap();
        let script = dir.join("bin").join("eclipse");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\ncat {}\nexit 0\n",
                dir.join("args.txt").display(),
                body.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    /// `#2715`: an upgrade used to swap the binaries, migrate and stop. Nothing asked whether the
    /// install it left was healthy — and the two commands that answer are the two a person has to
    /// remember. `doctor` is run after the swap, through the new binary, and only what carries a
    /// fix is printed: a screen of `note` rows is one nobody reads.
    #[test]
    fn the_upgrade_asks_doctor_after_the_swap_and_prints_only_what_it_can_fix() {
        let _serial = crate::repl::serial();
        let stamp = "a";
        let dir = stub_install(
            stamp,
            r#"{"findings":[
                {"level":"ok","area":"config","detail":"loads","fix":null},
                {"level":"note","area":"layout","detail":"a directory is missing","fix":null},
                {"level":"warn","area":"config","detail":"config_version 39 is behind this build",
                 "fix":"eclipse config migrate"},
                {"level":"problem","area":"plugins","detail":"`pdf-tools` declares api = 1",
                 "fix":"eclipse plugins update pdf-tools"}
            ]}"#,
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut term = Term {
            out: &mut out,
            err: &mut err,
            style: Style::plain(),
            err_style: Style::plain(),
        };
        let sessions = dir.join("sessions");
        let count = doctor_after_upgrade(&mut term, &dir, "0.41.9", &sessions).expect("asked");
        let said = String::from_utf8_lossy(&out).to_string();
        assert_eq!(
            count, 2,
            "warn and problem are the findings with a fix: {said}"
        );
        assert!(
            said.contains("doctor:") && said.contains("2 finding(s)"),
            "{said}"
        );
        assert!(said.contains("config_version 39"), "{said}");
        assert!(said.contains("pdf-tools"), "{said}");
        assert!(
            !said.contains("a directory is missing"),
            "a `note` has no fix and is not worth a line: {said}"
        );
        assert!(
            said.contains("eclipse doctor --fix"),
            "the way to the repairs is named: {said}"
        );
        // Asked of the new binary, and asked offline: an upgrade must not wait on an endpoint.
        let asked = std::fs::read_to_string(dir.join("args.txt")).unwrap_or_default();
        assert_eq!(asked.trim(), "doctor --json --offline", "{asked}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#2715`: a healthy install says so in one line, and an upgrade that finds nothing to
    /// report still succeeds — a doctor finding never turns a swap into a failure.
    #[test]
    fn a_doctor_run_that_finds_nothing_loud_says_so_and_raises_no_notice() {
        let _serial = crate::repl::serial();
        let dir = stub_install(
            "b",
            r#"{"findings":[{"level":"ok","area":"config","detail":"loads","fix":null}]}"#,
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut term = Term {
            out: &mut out,
            err: &mut err,
            style: Style::plain(),
            err_style: Style::plain(),
        };
        let count =
            doctor_after_upgrade(&mut term, &dir, "0.41.9", &dir.join("sessions")).expect("asked");
        assert_eq!(count, 0);
        let said = String::from_utf8_lossy(&out).to_string();
        assert!(said.contains("nothing to report"), "{said}");
        // No store, so no notice — and the call is still not a failure.
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#2715`: a binary that cannot answer its own `doctor` is not a failed upgrade. The swap
    /// happened; the check is a courtesy.
    #[test]
    fn a_doctor_that_cannot_run_does_not_fail_the_upgrade() {
        let _serial = crate::repl::serial();
        let dir = std::env::temp_dir().join(format!("eclipse-doctor-c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // No binary at all: nothing to ask, nothing written, no error.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut term = Term {
            out: &mut out,
            err: &mut err,
            style: Style::plain(),
            err_style: Style::plain(),
        };
        let count = doctor_after_upgrade(&mut term, &dir, "0.41.9", &dir.join("sessions"))
            .expect("never fatal");
        assert_eq!(count, 0);
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#2715`: the notice is raised for the version that was installed, deduped by id, and only
    /// when there is a store to write to.
    #[test]
    fn the_doctor_notice_is_raised_for_the_version_and_deduped_by_id() {
        let _serial = crate::repl::serial();
        let dir = std::env::temp_dir().join(format!("eclipse-docnotice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sessions = dir.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let store = eclipse_core::session::SessionStore::new(sessions.clone());
        // The store opens lazily; this read is what creates the file a notice can go into.
        assert!(store.notices().expect("the store opens").is_empty());

        raise_doctor_notice(&sessions, "0.41.9", 2, false);
        raise_doctor_notice(&sessions, "0.41.9", 2, false);
        let feed = store.notices().expect("the feed reads");
        assert_eq!(feed.len(), 1, "one notice per upgraded version: {feed:?}");
        assert_eq!(feed[0].id, "upgrade:0.41.9:doctor");
        assert_eq!(feed[0].severity, eclipse_core::notice::Severity::Warn);
        assert_eq!(feed[0].source, eclipse_core::notice::SOURCE_UPGRADE);
        // The second raise is the same notice, not a second row. `raise_notices` only moves the
        // count on a genuinely newer occurrence, and both calls landed in the same millisecond.
        assert!(feed[0].count >= 1, "{:?}", feed[0]);

        raise_doctor_notice(&sessions, "0.42.0", 1, true);
        let feed = store.notices().expect("the feed reads");
        assert_eq!(feed.len(), 2, "a new version is a new fact");
        let problem = feed
            .iter()
            .find(|n| n.id == "upgrade:0.42.0:doctor")
            .unwrap();
        assert_eq!(problem.severity, eclipse_core::notice::Severity::Bad);

        // A box with no store writes nothing, and says nothing about it.
        raise_doctor_notice(&dir.join("nope"), "0.43.0", 1, true);
        assert!(!dir.join("nope").exists(), "no store, no file created");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs everything for real and remembers what it ran, in order.
    struct Recording {
        calls: RefCell<Vec<String>>,
    }

    impl Recording {
        fn new() -> Self {
            Recording {
                calls: RefCell::new(Vec::new()),
            }
        }
        fn ran(&self, needle: &str) -> bool {
            self.calls.borrow().iter().any(|c| c.contains(needle))
        }
    }

    impl Runner for Recording {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Out> {
            self.calls.borrow_mut().push(cmd.display());
            SystemRunner.run(cmd)
        }
    }

    /// Set an environment variable for the length of a test and put it back afterwards — the same
    /// guard `config.rs` uses for `ECLIPSE_HOME`, because `installed_version()` reads the record
    /// through `process_env` and the variable is process-wide.
    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &Path) -> Self {
            let previous = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn sh(dir: &Path, program: &str, args: &[&str]) -> String {
        let out = Command::new(program)
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(out.status.success(), "{program} {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A bare `origin`, a checkout cloned from it (holding a stub `install.sh` that records how
    /// it was called), an install prefix with an `eclipse` in it, and a marker tying them
    /// together. Nothing here touches the network or a real build.
    struct Fixture {
        _root: tempfile::TempDir,
        _serial: std::sync::MutexGuard<'static, ()>,
        origin: PathBuf,
        ws: PathBuf,
        prefix: PathBuf,
        marker: PathBuf,
        state: PathBuf,
        /// The install root: `<root>/state` is `state`, and a profile's sessions are
        /// `<root>/profiles/<name>/state/sessions` — which is what `session_dirs` now takes.
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Fixture {
            let serial = crate::repl::serial();
            let root = tempfile::tempdir().unwrap();
            let base = root.path().to_path_buf();
            let origin = base.join("origin.git");
            let seed = base.join("seed");
            let ws = base.join("checkout");
            let prefix = base.join("prefix");
            let state = base.join("state");
            std::fs::create_dir_all(&origin).unwrap();
            std::fs::create_dir_all(&seed).unwrap();
            std::fs::create_dir_all(prefix.join("bin")).unwrap();
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(prefix.join("bin/eclipse"), "old binary").unwrap();

            sh(&origin, "git", &["init", "-q", "--bare", "-b", "main"]);
            sh(&seed, "git", &["init", "-q", "-b", "main"]);
            // The stub fails while `fail-build` exists, and otherwise records its arguments.
            std::fs::write(
                seed.join("install.sh"),
                "#!/bin/sh\ncd \"$(dirname \"$0\")\"\n\
                 [ ! -e fail-build ] || { echo 'cargo exploded' >&2; exit 1; }\n\
                 echo \"$@\" >> install-calls\n",
            )
            .unwrap();
            std::fs::write(seed.join("README"), "one\n").unwrap();
            sh(&seed, "chmod", &["+x", "install.sh"]);
            sh(&seed, "git", &["add", "."]);
            sh(&seed, "git", &["commit", "-q", "-m", "first"]);
            sh(
                &seed,
                "git",
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
            sh(&seed, "git", &["push", "-q", "origin", "main"]);
            sh(
                &base,
                "git",
                &["clone", "-q", origin.to_str().unwrap(), "checkout"],
            );

            let f = Fixture {
                _root: root,
                _serial: serial,
                origin,
                ws,
                prefix,
                marker: state.join("install.json"),
                state,
                root: base.clone(),
            };
            f.write_marker("source", Some(&f.head()), None);
            f
        }

        fn head(&self) -> String {
            sh(&self.ws, "git", &["rev-parse", "HEAD"])
        }

        fn write_marker(&self, channel: &str, commit: Option<&str>, build: Option<&str>) {
            self.write_marker_version(channel, commit, build, None);
        }

        /// [`Fixture::write_marker`] with an explicit `version` in the record (`#2828`).
        ///
        /// `None` leaves the key out entirely — the record an `install.sh` from before the marker
        /// carried a version writes, which one test needs to be exactly that.
        fn write_marker_version(
            &self,
            channel: &str,
            commit: Option<&str>,
            build: Option<&str>,
            version: Option<&str>,
        ) {
            let mut json = serde_json::json!({
                "channel": channel,
                "prefix": self.prefix,
                "workspace": self.ws,
                "commit": commit,
                "installed_at": "2026-01-01T00:00:00Z",
                "build": build,
            });
            if let Some(version) = version {
                json["version"] = serde_json::json!(version);
            }
            std::fs::write(&self.marker, json.to_string()).unwrap();
        }

        /// A commit on the remote that the checkout has not fetched.
        fn publish(&self, subject: &str) {
            let seed = self.ws.parent().unwrap().join("seed");
            sh(
                &seed,
                "git",
                &["commit", "-q", "--allow-empty", "-m", subject],
            );
            sh(&seed, "git", &["push", "-q", "origin", "main"]);
        }

        /// Publish a new `install.sh` on the remote (`#2828`): what the upgrade runs after the
        /// fast-forward, so a stub that records the version it installed is a commit, not a local
        /// edit the upgrade would refuse for being uncommitted.
        fn publish_install_sh(&self, body: &str, subject: &str) {
            let seed = self.ws.parent().unwrap().join("seed");
            std::fs::write(seed.join("install.sh"), body).unwrap();
            sh(&seed, "git", &["add", "install.sh"]);
            sh(&seed, "git", &["commit", "-q", "-m", subject]);
            sh(&seed, "git", &["push", "-q", "origin", "main"]);
        }

        /// The facts a run reads, with the default (and only) update track in force.
        fn setup(&self) -> Setup {
            Setup {
                marker: self.marker.clone(),
                session_dirs: session_dirs(&self.root, None),
                update: UpdateConfig::default(),
            }
        }

        fn go(&self, opts: Opts, runner: &dyn Runner) -> (Result<Verdict>, String, String) {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let verdict = run(
                &opts,
                &self.setup(),
                runner,
                &mut Term {
                    out: &mut out,
                    err: &mut err,
                    style: Style::plain(),
                    err_style: Style::plain(),
                },
            );
            (
                verdict,
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&err).into_owned(),
            )
        }
    }

    const UPGRADE: Opts = Opts {
        check: false,
        dry_run: false,
        no_restart: false,
        wait_for_idle: 0,
    };
    const CHECK: Opts = Opts {
        check: true,
        dry_run: false,
        no_restart: false,
        wait_for_idle: 0,
    };

    fn refusal(r: Result<Verdict>) -> String {
        format!("{:#}", r.expect_err("expected a refusal"))
    }

    #[test]
    fn a_missing_marker_is_refused_naming_the_path_it_looked_for() {
        let f = Fixture::new();
        std::fs::remove_file(&f.marker).unwrap();
        let run = Recording::new();
        let msg = refusal(f.go(UPGRADE, &run).0);
        assert!(msg.contains(f.marker.to_str().unwrap()), "{msg}");
        assert!(
            msg.contains("install.sh") && msg.contains("--prefix"),
            "{msg}"
        );
        assert!(run.calls.borrow().is_empty(), "nothing ran");
    }

    #[test]
    fn a_release_marker_is_never_upgraded_from_its_checkout_and_says_what_recorded_it() {
        let f = Fixture::new();
        // Written by an install.sh from before the marker carried a version: a release install
        // with nothing to compare a tag against.
        f.write_marker("release", None, None);
        let run = Recording::new();
        let msg = refusal(f.go(UPGRADE, &run).0);
        assert!(msg.contains("does not say which version"), "{msg}");
        assert!(
            msg.contains("install.sh"),
            "the refusal says what records it: {msg}"
        );
        assert!(
            run.calls.borrow().is_empty(),
            "a release install runs no git and no build: {:?}",
            run.calls.borrow()
        );
    }

    /// `#2828`: `doctor_after_upgrade` was handed `marker.version` — the version that was installed
    /// *before* the swap, since `load_marker` reads the record at the top and nothing rewrites the
    /// in-memory copy. The notice it then filed was `upgrade:<old>:doctor` with "Upgrade to <old>",
    /// deduping against any notice an earlier upgrade to that same version had raised. The new
    /// version is what the swapped-in binaries answered (`installed_version()` at line 718).
    #[test]
    fn a_doctor_finding_after_a_source_upgrade_is_filed_under_the_installed_version() {
        let f = Fixture::new();
        // The record says `0.9.0`; the stub `install.sh` rewrites it to `1.0.0` on the way through,
        // and `installed_version()` reads `$ECLIPSE_HOME/state/install.json` — which is this
        // fixture's own record once `ECLIPSE_HOME` names the root.
        f.write_marker_version("source", Some(&f.head()), None, Some("0.9.0"));
        let _home = EnvGuard::set("ECLIPSE_HOME", &f.root);
        // `<prefix>/bin/eclipse` has to be a real program: `doctor_after_upgrade` runs it.
        let script = f.prefix.join("bin/eclipse");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             if [ \"$1\" = doctor ]; then\n\
               printf '%s\\n' '{\"findings\":[{\"level\":\"warn\",\"area\":\"config\",\
             \"detail\":\"a key is behind\",\"fix\":\"eclipse config migrate\"}]}'\n\
               exit 1\n\
             fi\n\
             exit 0\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // And the notice needs a store to land in, at the sessions dir the setup resolves.
        let sessions = f.root.join("state").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let store = eclipse_core::session::SessionStore::new(sessions);
        assert!(store.notices().expect("the store opens").is_empty());
        // The stub `install.sh` writes the version the new build reports, the way the real one
        // rewrites the record after a build. It goes in as a commit: a local edit would be a
        // checkout the upgrade refuses to touch.
        let marker = f.marker.clone();
        f.publish_install_sh(
            &format!(
                "#!/bin/sh\ncd \"$(dirname \"$0\")\"\n\
                 echo \"$@\" >> install-calls\n\
                 python3 -c \"import json,sys; p=sys.argv[1]; d=json.load(open(p)); \
                 d['version']='1.0.0'; json.dump(d,open(p,'w'))\" {}\n",
                marker.display()
            ),
            "record the version the rebuild installed",
        );

        let (verdict, out, _) = f.go(UPGRADE, &SystemRunner);
        assert_eq!(verdict.unwrap(), Verdict::Upgraded, "{out}");
        let feed = store.notices().expect("the feed reads");
        assert_eq!(feed.len(), 1, "one notice: {feed:?}");
        assert_eq!(
            feed[0].id, "upgrade:1.0.0:doctor",
            "filed under the version that was installed, not the one we came from: {:?}",
            feed[0]
        );
        assert!(
            feed[0].title.contains("Upgrade to 1.0.0"),
            "and the sentence names it too: {:?}",
            feed[0].title
        );
    }

    #[test]
    fn a_prefix_with_no_binary_is_refused_rather_than_installed_somewhere_new() {
        let f = Fixture::new();
        std::fs::remove_file(f.prefix.join("bin/eclipse")).unwrap();
        let run = Recording::new();
        let msg = refusal(f.go(UPGRADE, &run).0);
        let bin = f.prefix.join("bin/eclipse");
        assert!(msg.contains(bin.to_str().unwrap()), "{msg}");
        assert!(
            msg.contains("nothing will be installed anywhere new"),
            "{msg}"
        );
        assert!(run.calls.borrow().is_empty(), "nothing ran");
    }

    #[test]
    fn a_dirty_tree_is_refused_naming_the_files_and_nothing_is_fetched_or_changed() {
        let f = Fixture::new();
        f.publish("second");
        std::fs::write(f.ws.join("README"), "my local edit\n").unwrap();
        let before = f.head();
        let run = Recording::new();
        let msg = refusal(f.go(UPGRADE, &run).0);
        assert!(
            msg.contains("README") && msg.contains("local changes"),
            "{msg}"
        );
        assert!(!run.ran(" fetch") && !run.ran(" pull") && !run.ran("install.sh"));
        assert_eq!(f.head(), before);
        assert_eq!(
            std::fs::read_to_string(f.ws.join("README")).unwrap(),
            "my local edit\n",
            "the edit survives"
        );
        assert!(!f.ws.join("install-calls").exists());
    }

    #[test]
    fn check_is_current_when_nothing_is_new_and_prints_one_line() {
        let f = Fixture::new();
        let (verdict, out, err) = f.go(CHECK, &SystemRunner);
        assert_eq!(verdict.unwrap(), Verdict::Current);
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(
            out.contains("already up to date") && err.is_empty(),
            "{out} / {err}"
        );
    }

    /// `#877`: the release channel rewrites the manual when there is nothing to install, and the
    /// source channel did not, so a stale page stayed stale after "already up to date".
    #[cfg(unix)]
    #[test]
    fn an_up_to_date_source_upgrade_refreshes_the_manual_like_the_release_channel_does() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let said = f.prefix.join("said.txt");
        let script = f.prefix.join("bin/eclipse");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"$@\" >> {}\n", said.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (verdict, out, _) = f.go(UPGRADE, &SystemRunner);

        assert_eq!(verdict.unwrap(), Verdict::Current, "{out}");
        let ran = std::fs::read_to_string(&said).unwrap();
        assert!(ran.contains("config migrate"), "{ran}");
        assert!(
            ran.contains("config docs"),
            "the manual was not rewritten: {ran}"
        );
    }

    #[test]
    fn check_is_behind_and_lists_the_commits_when_the_remote_has_a_new_one() {
        let f = Fixture::new();
        f.publish("teach the agent to sing");
        let (verdict, out, _) = f.go(CHECK, &SystemRunner);
        assert_eq!(verdict.unwrap(), Verdict::Behind);
        assert!(
            out.contains("1 new commit") && out.contains("teach the agent to sing"),
            "{out}"
        );
        assert_eq!(
            sh(&f.ws, "git", &["log", "--oneline"]).lines().count(),
            1,
            "check fetches but never pulls"
        );
    }

    #[test]
    fn check_reports_an_unreachable_remote_as_an_error() {
        let f = Fixture::new();
        std::fs::remove_dir_all(&f.origin).unwrap();
        let msg = refusal(f.go(CHECK, &SystemRunner).0);
        assert!(
            msg.contains("could not fetch") && msg.contains("nothing was changed"),
            "{msg}"
        );
    }

    #[test]
    fn check_on_a_dirty_tree_warns_on_stderr_and_still_reports_what_is_behind() {
        let f = Fixture::new();
        f.publish("second");
        std::fs::write(f.ws.join("README"), "edited\n").unwrap();
        let (verdict, out, err) = f.go(CHECK, &SystemRunner);
        assert_eq!(
            verdict.unwrap(),
            Verdict::Behind,
            "a dirty tree is not an error here"
        );
        assert!(
            err.contains("README") && err.contains("local changes"),
            "{err}"
        );
        assert!(out.contains("second"), "{out}");
    }

    #[test]
    fn check_caps_a_long_list_and_still_prints_the_true_count() {
        let f = Fixture::new();
        for i in 0..(LOG_CAP + 5) {
            f.publish(&format!("change {i}"));
        }
        let (verdict, out, _) = f.go(CHECK, &SystemRunner);
        assert_eq!(verdict.unwrap(), Verdict::Behind);
        assert!(
            out.contains(&format!("{} new commits", LOG_CAP + 5)),
            "{out}"
        );
        assert!(out.contains("and 5 more"), "{out}");
        assert_eq!(out.matches("change ").count(), LOG_CAP);
    }

    #[test]
    fn dry_run_prints_every_command_and_runs_nothing_that_changes_anything() {
        let f = Fixture::new();
        f.publish("second");
        let before = f.head();
        let run = Recording::new();
        let opts = Opts {
            check: false,
            dry_run: true,
            no_restart: false,
            wait_for_idle: 0,
        };
        let (verdict, out, _) = f.go(opts, &run);
        assert_eq!(verdict.unwrap(), Verdict::Planned);
        for needle in [
            "log --oneline",
            "merge --ff-only origin/main",
            "install.sh --upgrade --prefix",
        ] {
            assert!(
                out.contains(needle),
                "{needle} missing from the plan:\n{out}"
            );
        }
        for mutating in [" pull", "install.sh", "cargo"] {
            assert!(
                !run.ran(mutating),
                "dry run ran {mutating}: {:?}",
                run.calls.borrow()
            );
        }
        assert_eq!(f.head(), before);
        assert!(!f.ws.join("install-calls").exists());
    }

    /// `#3018`: a dry run that cannot say what it would take is a guess. It fetches — a read, the
    /// same GET `--check` makes — says that it did, and names the commits it would land on; the
    /// checkout itself does not move and nothing is installed.
    #[test]
    fn a_dry_run_fetches_says_so_and_names_the_commits_it_would_take() {
        let f = Fixture::new();
        f.publish("add the second thing");
        f.publish("and the third");
        let before = f.head();
        let run = Recording::new();
        let opts = Opts {
            check: false,
            dry_run: true,
            no_restart: false,
            wait_for_idle: 0,
        };
        let (verdict, out, _) = f.go(opts, &run);
        assert_eq!(verdict.unwrap(), Verdict::Planned);

        // What it would take is named, not guessed.
        assert!(
            out.contains("2 new commits") && out.contains("from origin/main"),
            "{out}"
        );
        assert!(
            out.contains("add the second thing") && out.contains("and the third"),
            "the commits themselves are listed: {out}"
        );
        // And it says it made a request.
        assert!(
            out.contains("fetching origin/main") && out.contains("a request"),
            "a dry run has to say it went to the network: {out}"
        );

        // It changed nothing: the checkout is where it was, nothing was merged or installed.
        assert_eq!(f.head(), before, "the checkout did not move");
        assert!(!run.ran(" merge") && !run.ran(" pull") && !run.ran("install.sh"));
        assert!(!f.ws.join("install-calls").exists());

        // The fetch DID happen — `origin/main` now names the published tip, which it could not
        // have without one (the fixture publishes after the clone, so nothing had fetched it).
        let tracking = sh(&f.ws, "git", &["rev-parse", "origin/main"]);
        assert_ne!(tracking, before, "the ref was fetched");
    }

    /// `#3018`: a dry run with nothing to take says that, and still does not move anything.
    #[test]
    fn a_dry_run_with_nothing_new_says_so_and_still_changes_nothing() {
        let f = Fixture::new();
        let before = f.head();
        let run = Recording::new();
        let opts = Opts {
            check: false,
            dry_run: true,
            no_restart: false,
            wait_for_idle: 0,
        };
        let (verdict, out, _) = f.go(opts, &run);
        assert_eq!(verdict.unwrap(), Verdict::Planned);
        assert!(
            out.contains("nothing to take") && out.contains("already in the checkout"),
            "{out}"
        );
        assert!(!run.ran(" merge") && !run.ran("install.sh"));
        assert_eq!(f.head(), before);
    }

    /// `#3018`: the held-run check was a snapshot. An upgrade holds a swap lock for the length of
    /// the swap, and a run about to start asks about it — so neither side can slip through the
    /// other's check.
    #[cfg(unix)]
    #[test]
    fn the_swap_lock_is_held_for_the_whole_swap_and_a_run_asks_about_it() {
        let f = Fixture::new();
        let sessions = f.state.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // Nothing swapping: a run's question answers "no".
        assert!(
            !eclipse_core::session::upgrade_in_progress(&sessions).unwrap(),
            "no swap lock, no swap in progress"
        );
        // Even with no directory at all, the answer is "no", not an error.
        assert!(
            !eclipse_core::session::upgrade_in_progress(&f.state.join("absent")).unwrap(),
            "a directory that does not exist holds no swap"
        );

        // An upgrade takes the swap lock.
        let held = eclipse_core::session::UpgradeLock::take(&sessions)
            .unwrap()
            .expect("nothing else holds it");

        // A lock file in the sessions directory would be read as a RUN by `held_locks`; it is
        // not one, and this is the proof: the dot-name is refused by `validate_id`, so
        // `held_locks` skips it and the upgrade's own snapshot check sees no run.
        assert!(
            eclipse_core::session::held_locks(&sessions).is_empty(),
            "the swap lock is not a session lock: {:?}",
            eclipse_core::session::held_locks(&sessions)
        );

        // A run asking now is told an upgrade is swapping.
        assert!(
            eclipse_core::session::upgrade_in_progress(&sessions).unwrap(),
            "the swap lock is visible to the run that would slip through"
        );

        // Dropping it clears the question, and the file does not linger as litter.
        let path = held.path().to_path_buf();
        drop(held);
        assert!(
            !eclipse_core::session::upgrade_in_progress(&sessions).unwrap(),
            "a released swap lock is not a swap in progress"
        );
        assert!(!path.exists(), "the drop unlinked its own file");
    }

    #[test]
    fn an_upgrade_takes_the_commits_rebuilds_through_install_sh_and_says_config_is_untouched() {
        let f = Fixture::new();
        f.publish("add the thing");
        let old = f.head();
        let (verdict, out, _) = f.go(UPGRADE, &SystemRunner);
        assert_eq!(verdict.unwrap(), Verdict::Upgraded, "{out}");
        assert!(
            out.contains("1 new commit") && out.contains("add the thing"),
            "{out}"
        );
        // The promise is narrower than it was before #294 and has to be exactly as narrow: the
        // values are untouched, but the migration after the install may add a key.
        assert_eq!(
            out.matches("Sessions are never touched").count(),
            1,
            "{out}"
        );
        assert!(out.contains("config migrate --dry-run"), "{out}");
        assert_ne!(f.head(), old, "the checkout moved");
        let calls = std::fs::read_to_string(f.ws.join("install-calls")).unwrap();
        assert_eq!(calls.lines().count(), 1, "{calls}");
        assert!(
            calls.contains(&format!("--upgrade --prefix {}", f.prefix.display())),
            "{calls}"
        );
        assert!(
            !calls.contains("--no-build"),
            "--no-build would install the OLD build: {calls}"
        );
    }

    #[test]
    fn a_second_upgrade_has_nothing_to_do() {
        let f = Fixture::new();
        f.publish("add the thing");
        assert_eq!(f.go(UPGRADE, &SystemRunner).0.unwrap(), Verdict::Upgraded);
        // install.sh would have recorded the new commit; the stub does not, so do it here.
        f.write_marker("source", Some(&f.head()), None);
        let (verdict, out, _) = f.go(UPGRADE, &SystemRunner);
        assert_eq!(verdict.unwrap(), Verdict::Current);
        assert!(out.contains("already up to date"), "{out}");
        let calls = std::fs::read_to_string(f.ws.join("install-calls")).unwrap();
        assert_eq!(calls.lines().count(), 1, "no second rebuild: {calls}");
    }

    #[test]
    fn a_debug_install_is_rebuilt_as_a_debug_install() {
        let f = Fixture::new();
        f.write_marker("source", Some(&f.head()), Some("debug"));
        f.publish("x");
        assert_eq!(f.go(UPGRADE, &SystemRunner).0.unwrap(), Verdict::Upgraded);
        let calls = std::fs::read_to_string(f.ws.join("install-calls")).unwrap();
        assert!(calls.contains("--debug"), "{calls}");
    }

    #[test]
    fn a_failed_build_is_reported_and_the_next_upgrade_rebuilds_even_though_the_checkout_is_current(
    ) {
        let f = Fixture::new();
        f.publish("breaks the build");
        std::fs::write(f.ws.join("fail-build"), "").unwrap();
        let msg = refusal(f.go(UPGRADE, &SystemRunner).0);
        assert!(
            msg.contains("still the old ones") && msg.contains("run `eclipse upgrade` again"),
            "{msg}"
        );

        // The marker still names the old commit, so the checkout being current is not "done".
        std::fs::remove_file(f.ws.join("fail-build")).unwrap();
        let (verdict, out, _) = f.go(UPGRADE, &SystemRunner);
        assert_eq!(verdict.unwrap(), Verdict::Upgraded, "{out}");
        assert!(out.contains("installed build"), "{out}");
        assert!(f.ws.join("install-calls").exists());
    }

    #[test]
    fn a_checkout_that_cannot_fast_forward_is_refused_without_merging() {
        let f = Fixture::new();
        sh(
            &f.ws,
            "git",
            &["commit", "-q", "--allow-empty", "-m", "mine"],
        );
        f.write_marker("source", Some(&f.head()), None);
        f.publish("theirs");
        let mine = f.head();
        let msg = refusal(f.go(UPGRADE, &SystemRunner).0);
        assert!(msg.contains("will not merge or rebase"), "{msg}");
        assert_eq!(f.head(), mine, "the checkout is where it was");
        assert!(!f.ws.join("install-calls").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_upgrade_inside_a_run_is_refused_and_names_the_session() {
        use std::os::unix::io::AsRawFd;
        let f = Fixture::new();
        f.publish("second");
        let sessions = f.state.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let lock = std::fs::File::create(sessions.join("busy-1.lock")).unwrap();
        // SAFETY: `lock` owns a valid descriptor; this is the lock a real run takes.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);

        let run = Recording::new();
        let msg = refusal(f.go(UPGRADE, &run).0);
        assert!(
            msg.contains("a run is in progress") && msg.contains("busy-1"),
            "{msg}"
        );
        assert!(!run.ran(" fetch") && !run.ran("install.sh"));

        // `--check` only reads, so a run in progress does not stop it.
        assert_eq!(f.go(CHECK, &SystemRunner).0.unwrap(), Verdict::Behind);
        drop(lock);
    }

    /// `#2209`: `--wait-for-idle` is the queued `/upgrade`'s answer to a lock at *every* check —
    /// the one before the fetch and the one after it. The second used to refuse outright, and in
    /// the gateway's detached unit that refusal reached nobody.
    #[cfg(unix)]
    #[test]
    fn a_queued_upgrade_waits_at_the_post_fetch_check_instead_of_refusing() {
        use std::os::unix::io::AsRawFd;
        let f = Fixture::new();
        let sessions = f.state.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let lock = std::fs::File::create(sessions.join("busy-1.lock")).unwrap();
        // SAFETY: `lock` owns a valid descriptor; this is the lock a real run takes.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut term = Term {
            out: &mut out,
            err: &mut err,
            style: Style::plain(),
            err_style: Style::plain(),
        };
        let opts = Opts {
            wait_for_idle: 1,
            ..UPGRADE
        };
        let msg = format!(
            "{:#}",
            wait_or_refuse(&f.setup(), &opts, &mut term).unwrap_err()
        );
        assert!(msg.contains("gave up after 1s"), "{msg}");
        assert!(
            !msg.contains("a run is in progress"),
            "the check waited, it did not refuse: {msg}"
        );
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("waiting for 1 run"),
            "and the wait was said out loud, because a silent wait is a hang"
        );
        drop(lock);
    }

    /// `#2083`: the marker announces a restart that is about to happen. A restart that failed left
    /// it behind, and the next `eclipse gateway start` inside the ten-minute window would announce
    /// "back on X" for a restart nobody made. The state directory comes from the same variable the
    /// writer reads, so the two cannot disagree about which file to remove.
    #[test]
    fn a_restart_that_did_not_happen_leaves_no_marker_behind() {
        use eclipse_core::maintenance;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();
        let env = move |key: &str| -> Option<String> {
            (key == maintenance::ENV_STATE).then(|| state.display().to_string())
        };
        maintenance::write_marker(
            dir.path(),
            &maintenance::Marker {
                verb: "upgrade".into(),
                version: "0.38.0".into(),
                at: maintenance::now(),
                front: "telegram".into(),
                chat: Some("7".into()),
                bot: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(maintenance::read_marker(dir.path()).is_some());

        clear_maintenance(&env);
        assert!(
            maintenance::read_marker(dir.path()).is_none(),
            "the marker would announce a restart that never happened"
        );
        // A hand-typed run carries no state directory: nothing to clear, and no panic.
        clear_maintenance(&|_| None);
    }

    #[test]
    fn profiles_sessions_are_searched_for_runs_too() {
        let _serial = crate::repl::serial();
        let tmp = tempfile::tempdir().unwrap();
        // The *real* layout: a profile is `<root>/profiles/<name>` with its own `state/` inside,
        // not `<root>/state/profiles/<name>`. The old test built the second shape by hand, which is
        // why it passed while the guard saw nothing on a real install (`#376`).
        std::fs::create_dir_all(tmp.path().join("profiles/work/state/sessions")).unwrap();
        let dirs = session_dirs(tmp.path(), None);
        assert!(
            dirs.contains(&tmp.path().join("profiles/work/state/sessions")),
            "{dirs:?}"
        );
        assert!(
            dirs.contains(&tmp.path().join("state/sessions")),
            "{dirs:?}"
        );
        assert!(
            !dirs.contains(&tmp.path().join("profiles/work/sessions")),
            "the pre-0.9 shape is not a place to look: {dirs:?}"
        );
        // And a configured directory that *is* the default one is not listed twice.
        let dirs = session_dirs(Path::new("/s"), Some(PathBuf::from("/s/state/sessions")));
        assert_eq!(dirs, [PathBuf::from("/s/state/sessions")], "{dirs:?}");
    }

    /// A checkout on a branch the track does not name is refused, not pulled. The one track
    /// follows `main`, and a leftover `develop` checkout is exactly the branch this used to
    /// follow — the refusal has to name `main` and the command, not fetch anything.
    #[test]
    fn a_checkout_on_another_branch_is_refused_instead_of_being_pulled() {
        let f = Fixture::new();
        f.publish("tomorrow's commit");
        sh(&f.ws, "git", &["fetch", "-q", "origin"]);
        sh(&f.ws, "git", &["checkout", "-q", "-b", "feat/whatever"]);
        sh(&f.ws, "git", &["branch", "--set-upstream-to=origin/main"]);
        let before = f.head();
        let run = Recording::new();
        let msg = refusal(f.go(UPGRADE, &run).0);
        assert!(msg.contains("feat/whatever"), "{msg}");
        assert!(
            msg.contains("`main`") && msg.contains("switch main"),
            "the refusal names the track's branch and the command: {msg}"
        );
        assert!(
            !run.ran(" fetch") && !run.ran(" merge") && !run.ran("install.sh"),
            "nothing was fetched, merged or built: {:?}",
            run.calls.borrow()
        );
        assert_eq!(f.head(), before);
    }

    /// A checkout still sitting on the `develop` branch of the old two-branch model is refused
    /// too: one branch is followed, and the refusal does not hint at a track that no longer
    /// exists.
    #[test]
    fn a_checkout_left_on_develop_is_refused_naming_main_alone() {
        let f = Fixture::new();
        sh(&f.ws, "git", &["checkout", "-q", "-b", "develop"]);
        f.publish("tomorrow's commit");
        let run = Recording::new();
        let msg = refusal(f.go(UPGRADE, &run).0);
        assert!(msg.contains("on `develop`"), "{msg}");
        assert!(msg.contains("follows `main`"), "{msg}");
        assert!(
            !msg.contains("track = \"develop\""),
            "there is no develop track to name any more: {msg}"
        );
        assert!(
            !run.ran(" fetch") && !run.ran(" merge") && !run.ran("install.sh"),
            "{:?}",
            run.calls.borrow()
        );
    }

    /// A remote that carries no `main` has nothing to follow: the refusal names the ref it
    /// looked for rather than pulling one that is not there.
    #[test]
    fn a_remote_with_no_main_names_the_ref_it_could_not_find() {
        let f = Fixture::new();
        sh(&f.origin, "git", &["branch", "-D", "main"]);
        sh(
            &f.ws,
            "git",
            &["update-ref", "-d", "refs/remotes/origin/main"],
        );
        let run = Recording::new();
        let msg = refusal(f.go(CHECK, &run).0);
        assert!(msg.contains("origin/main"), "{msg}");
        assert!(
            msg.contains("fetch origin main"),
            "the refusal names the command that creates the ref: {msg}"
        );
        assert!(!run.ran(" merge") && !run.ran("install.sh"));
    }
}
