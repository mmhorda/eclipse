//! What a `shell` command can reach once it runs.
//!
//! Approvals and `shell_allowlist` answer *whether* a command runs. This answers a different
//! question: once it does, what can it touch — the machine's files, its network, and the daemons
//! it leaves behind. M8 called that gap the biggest one left, and the honest answer used to be
//! "it is your machine, you asked for it".
//!
//! The mechanism is bubblewrap (`bwrap`): one binary, no daemon, no setuid bit, no configuration
//! file, packaged by every mainstream distribution because Flatpak is built on it. It is never
//! bundled with eclipse. It is looked for once, on `PATH`, and a mode that needs it **refuses**
//! when it is missing rather than running without it — a security promise that degrades silently
//! is worse than one that was never made.
//!
//! - `process` — a private PID namespace, filesystem untouched. Nothing the command starts
//!   outlives the call: when the run ends, PID 1 of that namespace dies and the kernel takes the
//!   rest with it. That closes the hole the cancellation work could not reach (a daemon that
//!   double-forks and is reparented to init) without a cgroup, and it costs one `clone`.
//! - `fs` — the same namespace plus a read-only filesystem: `/` read-only, a fresh `/tmp`, the
//!   workspace and the scripts directory writable, `shell_isolate_hide` paths replaced by an
//!   empty directory — or, for a file (`.netrc`, `.git-credentials`, a `.env`), bound over with a
//!   zero-byte file, because a file cannot be emptied and a hidden file has to *read* as empty
//!   rather than fail to open (#903) — and the network optional. A build that
//!   writes outside the workspace
//!   (cargo into `~/.cargo`, pip into `~/.cache`) needs that path in `shell_isolate_writable`;
//!   that is a real cost, and the reason this mode is not the default.
//!
//! Both modes are the same argv with different mount flags, so the argument list is built in one
//! place and can be asserted in a test without bubblewrap installed — the argv tests hand the
//! sandbox a `bwrap` path with `Sandbox::with_bwrap` rather than looking for one on `PATH` (#2112).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::cgroup::{CgroupLimits, CgroupProbe};
use crate::config::{
    ShellIsolate, ToolsConfig, DEFAULT_SHELL_MEMORY_MAX_MB, DEFAULT_SHELL_PIDS_MAX,
};
use crate::tools::ToolError;

/// Result of attempting to place a command invocation into a per-call cgroup v2.
pub enum CgroupAttachment {
    /// `shell_isolate = "off"`: cgroups are disabled by request.
    Disabled,
    /// The command will run inside this fresh per-call leaf cgroup.
    Active(crate::cgroup::CallCgroup),
    /// Isolation is enabled, but no writable cgroup v2 hierarchy was usable; the call runs as
    /// before and appends one sentence naming the missing mechanism.
    Unavailable(String),
}

/// The program and arguments a run should actually invoke: the intended command, wrapped in
/// bubblewrap when isolation is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub program: OsString,
    pub args: Vec<OsString>,
}

/// Clonable because two places run under the same policy without being able to share one
/// value: the agent's tool registry and the interface's `!command`.
#[derive(Debug, Clone)]
pub struct Sandbox {
    mode: ShellIsolate,
    workspace: PathBuf,
    scripts_dir: Option<PathBuf>,
    /// Extra paths bound read-write in `fs` mode, with `~` already expanded.
    writable: Vec<PathBuf>,
    /// Paths replaced by an empty directory in `fs` mode, with `~` already expanded.
    hide: Vec<PathBuf>,
    /// The hides the build suggests (`default_hidden_paths`), expanded the same way, so a
    /// suggestion this machine does not have can be told from a path a person wrote and misspelled
    /// (#552).
    suggested_hides: Vec<PathBuf>,
    network: bool,
    /// Where `bwrap` was found, if it was. `None` in a mode that needs it is a refusal, not a
    /// fallback.
    bwrap: Option<PathBuf>,
    /// Resource ceilings applied to each per-call cgroup when cgroups v2 is writable.
    limits: CgroupLimits,
    /// Result of probing cgroups v2 once at startup (`None` when `mode == ShellIsolate::Off`).
    cgroup: Option<CgroupProbe>,
}

impl Sandbox {
    pub fn new(cfg: &ToolsConfig, workspace: &Path, scripts_dir: Option<&Path>) -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::with_home(cfg, workspace, scripts_dir, home)
    }

    /// Like `new`, but resolves `~` against the given home instead of the process environment.
    /// Used by `doctor`, whose whole job is to check a config against the `HOME` it was loaded
    /// with rather than the shell's.
    pub fn with_home(
        cfg: &ToolsConfig,
        workspace: &Path,
        scripts_dir: Option<&Path>,
        home: Option<PathBuf>,
    ) -> Self {
        let mode = cfg.shell_isolate;
        let limits = CgroupLimits {
            memory_max_mb: cfg.shell_memory_max_mb,
            pids_max: cfg.shell_pids_max,
        };
        let bwrap = need_bwrap(mode).then(find_bwrap).flatten();
        let cgroup = (mode != ShellIsolate::Off).then(crate::cgroup::probe);
        if mode != ShellIsolate::Off {
            match &cgroup {
                Some(CgroupProbe::Available(root)) => {
                    tracing::info!(
                        mode = %mode,
                        cgroup = %root.parent().display(),
                        memory_max_mb = limits.memory_max_mb,
                        pids_max = limits.pids_max,
                        "shell isolation cgroups v2 available"
                    );
                }
                Some(CgroupProbe::Unavailable(why)) => {
                    tracing::warn!(
                        mode = %mode,
                        reason = %why,
                        "shell isolation cgroups v2 unavailable; commands run without memory/pids limits"
                    );
                }
                None => {}
            }
        }
        Self {
            mode,
            workspace: workspace.to_path_buf(),
            scripts_dir: scripts_dir.map(Path::to_path_buf),
            writable: cfg
                .shell_isolate_writable
                .iter()
                .map(|p| expand(p, home.as_deref()))
                .collect(),
            hide: cfg
                .shell_isolate_hide
                .iter()
                .map(|p| expand(p, home.as_deref()))
                .collect(),
            suggested_hides: crate::config::default_hidden_paths()
                .iter()
                .map(|p| expand(p, home.as_deref()))
                .collect(),
            network: cfg.shell_isolate_network,
            bwrap,
            limits,
            cgroup,
        }
    }

    /// A sandbox that does nothing. Tests of the process-group kill (and anything else that
    /// wants the plain child) use this, so the two mechanisms stay separately testable.
    pub fn off() -> Self {
        Self {
            mode: ShellIsolate::Off,
            workspace: PathBuf::new(),
            scripts_dir: None,
            writable: Vec::new(),
            hide: Vec::new(),
            suggested_hides: Vec::new(),
            network: true,
            bwrap: None,
            limits: CgroupLimits {
                memory_max_mb: DEFAULT_SHELL_MEMORY_MAX_MB,
                pids_max: DEFAULT_SHELL_PIDS_MAX,
            },
            cgroup: None,
        }
    }

    /// A sandbox in `mode` that has not found a `bwrap`, so the refusal can be tested on a
    /// machine where bubblewrap is installed.
    #[cfg(test)]
    pub fn without_bwrap(mode: ShellIsolate) -> Self {
        let mut sb = Self::off();
        sb.mode = mode;
        sb.cgroup = (mode != ShellIsolate::Off)
            .then(|| CgroupProbe::Unavailable("no writable cgroup v2 hierarchy".into()));
        sb
    }

    /// Give this sandbox a `bwrap` path without looking for one, so a test asserting the argv runs
    /// on a machine where bubblewrap is not installed (#2112).
    #[cfg(test)]
    pub fn with_bwrap(mut self, path: impl Into<PathBuf>) -> Self {
        self.bwrap = Some(path.into());
        self
    }

    /// A sandbox in `mode` with `bwrap` absent but cgroups v2 probed for real, so tests can prove
    /// `cgroup.kill` stops double-forked daemons even without a private PID namespace.
    #[cfg(test)]
    pub fn without_bwrap_with_probed_cgroup(mode: ShellIsolate, cfg: &ToolsConfig) -> Self {
        let mut sb = Self::new(cfg, Path::new("/"), None);
        sb.mode = mode;
        sb.bwrap = None;
        sb.cgroup = (mode != ShellIsolate::Off).then(crate::cgroup::probe);
        sb
    }

    /// A sandbox in `mode` whose cgroup v2 probe reported unavailable, so the degraded tool
    /// result can be tested on a machine that does have writable cgroups.
    #[cfg(test)]
    pub fn without_cgroup(cfg: &ToolsConfig, workspace: &Path, reason: impl Into<String>) -> Self {
        let mut sb = Self::new(cfg, workspace, None);
        if sb.is_on() {
            sb.cgroup = Some(CgroupProbe::Unavailable(reason.into()));
        }
        sb
    }

    pub fn mode(&self) -> ShellIsolate {
        self.mode
    }

    /// Configured resource ceilings for per-call cgroups.
    pub fn cgroup_limits(&self) -> CgroupLimits {
        self.limits
    }

    /// Result of the startup cgroup v2 probe (`None` when `shell_isolate = "off"`).
    pub fn cgroup_probe(&self) -> Option<&CgroupProbe> {
        self.cgroup.as_ref()
    }

    /// Whether cgroups v2 is writable and active for this sandbox.
    pub fn cgroup_available(&self) -> bool {
        matches!(self.cgroup, Some(CgroupProbe::Available(_)))
    }

    /// Whether isolation is on but no writable cgroup v2 hierarchy was found.
    pub fn cgroup_degraded(&self) -> bool {
        matches!(self.cgroup, Some(CgroupProbe::Unavailable(_)))
    }

    /// Create a fresh per-call cgroup for a command run when isolation is on and cgroups v2 is
    /// available.
    pub fn enter_cgroup(&self) -> CgroupAttachment {
        if !self.is_on() {
            return CgroupAttachment::Disabled;
        }
        match &self.cgroup {
            Some(CgroupProbe::Available(root)) => match root.enter(self.limits) {
                Ok(cg) => CgroupAttachment::Active(cg),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to create per-call cgroup; falling back to plain execution"
                    );
                    CgroupAttachment::Unavailable(format!("cannot create cgroup ({err})"))
                }
            },
            Some(CgroupProbe::Unavailable(why)) => CgroupAttachment::Unavailable(why.clone()),
            None => CgroupAttachment::Disabled,
        }
    }

    /// The bracketed sentence appended to a command result when isolation degraded or when a
    /// backgrounded command was stopped on return.
    pub fn afterwards_note(
        &self,
        looks_backgrounded: bool,
        cgroup_unavailable: Option<&str>,
    ) -> Option<String> {
        if !self.is_on() {
            return None;
        }
        let bwrap_missing = self.degraded();
        let cg_missing = cgroup_unavailable.or_else(|| {
            self.cgroup
                .as_ref()
                .and_then(CgroupProbe::unavailable_reason)
        });
        match (bwrap_missing, cg_missing) {
            (true, Some(why)) => Some(format!(
                "[shell_isolate = \"process\": bubblewrap (`bwrap`) is not on PATH and no \
                 writable cgroup v2 hierarchy is available ({why}), so this command ran \
                 uncontained and without memory ({} MiB) or process-count ({}) ceilings — with \
                 your files, your network, and anything it started still running after it \
                 returned. Installing bubblewrap contains it.]",
                self.limits.memory_max_mb, self.limits.pids_max
            )),
            (true, None) => Some(
                "[shell_isolate = \"process\": bubblewrap (`bwrap`) is not on PATH, so this \
                 command ran without a private PID namespace — cgroups v2 still bounded memory \
                 and process count and stopped child processes on exit. Installing bubblewrap \
                 adds the namespace.]"
                    .to_string(),
            ),
            (false, Some(why)) => {
                let mut note = format!(
                    "[shell_isolate = \"{}\": no writable cgroup v2 hierarchy is available \
                     ({why}), so this command ran without memory ({} MiB) or process-count ({}) \
                     ceilings.]",
                    self.mode, self.limits.memory_max_mb, self.limits.pids_max
                );
                if looks_backgrounded {
                    note.push_str(&format!(
                        "\n\n[shell_isolate = \"{}\": anything this command started in the \
                         background was stopped when it returned, because the run's PID namespace \
                         dies with it. Set [tools] shell_isolate = \"off\" for this profile if a \
                         process has to outlive the call.]",
                        self.mode
                    ));
                }
                Some(note)
            }
            (false, None) => looks_backgrounded.then(|| {
                format!(
                    "[shell_isolate = \"{}\": anything this command started in the background was \
                     stopped when it returned, because the run's PID namespace and cgroup end \
                     with it. Set [tools] shell_isolate = \"off\" for this profile if a process \
                     has to outlive the call.]",
                    self.mode
                )
            }),
        }
    }

    /// Whether a command runs inside a namespace at all.
    pub fn is_on(&self) -> bool {
        self.mode != ShellIsolate::Off
    }

    /// Whether a mode that promised containment will refuse instead of running at all. True only
    /// for `fs` without bubblewrap; `process` degrades instead.
    pub fn refuses(&self) -> bool {
        self.refusal().is_some()
    }

    /// The refusal a mode owes when it cannot be honoured, as the error the tool returns, or
    /// `None` when a command may run. One place, because three tools now ask it: `shell`,
    /// `script` and `execute_code` all start a process and all answer to the same policy (#550).
    pub fn refusal(&self) -> Option<ToolError> {
        (self.mode == ShellIsolate::Fs && self.bwrap.is_none()).then(|| {
            ToolError::Failed(
                "[tools] shell_isolate = \"fs\" makes the filesystem read-only, and that needs \
                 bubblewrap, which is not on PATH, so the command was not run. Install it \
                 (Debian/Ubuntu: `sudo apt install bubblewrap`, Fedora: `sudo dnf install \
                 bubblewrap`, Arch: `sudo pacman -S bubblewrap`), or use shell_isolate = \
                 \"process\" for a namespace without the filesystem scoping. Running uncontained \
                 instead is not something this profile asked for."
                    .to_string(),
            )
        })
    }

    /// Whether isolation was asked for and could not be given: the run happens anyway, and the
    /// result says so. Only `process` degrades; `fs` refuses in [`Sandbox::plan`], because a
    /// read-only promise is not one to keep halfway.
    pub fn degraded(&self) -> bool {
        self.mode == ShellIsolate::Process && self.bwrap.is_none()
    }

    /// What `config check` and the docs print: the mode, and whether the mechanism is there.
    pub fn status(&self) -> String {
        if !self.is_on() {
            return "off — a command runs as you, with your files, your network and your daemons"
                .to_string();
        }
        // Only the hide that lost to the workspace is worth a sentence here: it is the one where
        // the entry is right and the run still sees the file. A path that is not there is a typo,
        // and `config check` names it as the warning it is rather than padding out a status line.
        let skipped = self
            .skipped_hides()
            .into_iter()
            .filter(|(_, why)| *why == HideSkip::ContainsWritable)
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        let note = if skipped.is_empty() {
            String::new()
        } else {
            format!(
                "; not hiding {}: it contains a path the run must write",
                skipped
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let cgroup_note = match &self.cgroup {
            Some(CgroupProbe::Available(root)) => format!(
                "; cgroups v2 at {} (memory.max {} MiB, pids.max {})",
                root.parent().display(),
                self.limits.memory_max_mb,
                self.limits.pids_max
            ),
            Some(CgroupProbe::Unavailable(why)) => format!(
                "; cgroups v2 NOT available ({why}) — commands run without memory/pids limits"
            ),
            None => String::new(),
        };
        match (&self.bwrap, self.mode) {
            (Some(path), _) => format!(
                "{} — bubblewrap at {}{cgroup_note}{note}",
                self.mode,
                path.display()
            ),
            (None, ShellIsolate::Process) => format!(
                "process — bubblewrap is NOT on PATH, so commands run uncontained and say so: \
                 install bubblewrap to contain them{cgroup_note}{note}"
            ),
            (None, _) => format!(
                "{} — bubblewrap is NOT on PATH, so `shell` will refuse to run: install \
                 bubblewrap, or set [tools] shell_isolate = \"off\"{cgroup_note}{note}",
                self.mode
            ),
        }
    }

    /// The program and arguments to run instead of `program` itself.
    ///
    /// `cwd` is passed to bubblewrap rather than left to the caller so the directory is resolved
    /// inside the namespace, which is the only place it is guaranteed to mean the same thing.
    pub fn plan(&self, program: &OsStr, args: &[OsString], cwd: &Path) -> Result<Plan, ToolError> {
        self.plan_with(program, args, cwd, &[])
    }

    /// [`Sandbox::plan`] with extra directories bound read-write at their own path under `fs`.
    ///
    /// The tool bridge is why this exists: its socket is created after the sandbox is built, so a
    /// contained child can only reach it if the run binds the socket's directory (#550). Under
    /// `process` the whole filesystem is already there, and under `off` nothing is wrapped.
    pub fn plan_with(
        &self,
        program: &OsStr,
        args: &[OsString],
        cwd: &Path,
        extra_rw: &[PathBuf],
    ) -> Result<Plan, ToolError> {
        if !self.is_on() {
            return Ok(Plan {
                program: program.to_owned(),
                args: args.to_vec(),
            });
        }
        // `fs` promises that the machine is read-only, and a promise like that is worth a
        // refusal: running the command anyway would be the one outcome the mode exists to
        // prevent. `process` promises only what it can — the run still happens, and
        // `degraded()` makes the caller say so in the result rather than in a comment.
        if let Some(why) = self.refusal() {
            return Err(why);
        }
        let Some(bwrap) = &self.bwrap else {
            // `process` without the package: run it plainly. The caller appends the note.
            return Ok(Plan {
                program: program.to_owned(),
                args: args.to_vec(),
            });
        };

        let mut a: Vec<OsString> = Vec::with_capacity(32);
        a.push("--die-with-parent".into());
        a.push("--unshare-pid".into());
        match self.mode {
            // The filesystem is left exactly as it is; only the process tree is scoped.
            ShellIsolate::Process => {
                a.push("--dev-bind".into());
                a.push("/".into());
                a.push("/".into());
                a.push("--proc".into());
                a.push("/proc".into());
            }
            ShellIsolate::Fs => {
                a.push("--ro-bind".into());
                a.push("/".into());
                a.push("/".into());
                a.push("--proc".into());
                a.push("/proc".into());
                a.push("--dev".into());
                a.push("/dev".into());
                a.push("--tmpfs".into());
                a.push("/tmp".into());
                if !self.network {
                    a.push("--unshare-net".into());
                }
                for dir in self.writable_paths() {
                    if dir.is_dir() {
                        a.push("--bind".into());
                        a.push(dir.as_os_str().to_owned());
                        a.push(dir.as_os_str().to_owned());
                    }
                }
                // Paths the caller created after the sandbox was built — the tool bridge's socket
                // directory, in practice. The child is told the path by environment variable, so
                // the mount has to be at the same path it was told (#550).
                for dir in extra_rw.iter().filter(|d| d.is_dir()) {
                    a.push("--bind".into());
                    a.push(dir.as_os_str().to_owned());
                    a.push(dir.as_os_str().to_owned());
                }
                // Bound first, emptied after: mounts stack, so a bind of a parent would cover a
                // tmpfs put over its child. The hide list wins even inside the workspace, which
                // is exactly the case a careless `shell_isolate_hide` produces.
                //
                // A directory is emptied; a file cannot be, so a zero-byte file is bound over it
                // (#903). It used to be `/dev/null`, on the strength of "the device that reads as
                // nothing" — which it is not: `--ro-bind` remounts with `nodev`, and an open of a
                // character device from a `nodev` mount fails with `EACCES` instead of returning
                // EOF. So a hidden file did not look empty, it looked like a permissions problem,
                // and the programs the hide exists to starve — `git` for `~/.git-credentials`,
                // `eclipse` itself for its `.env` — died instead of seeing nothing.
                let blank = empty_placeholder().map(Path::to_path_buf);
                for (_, resolved) in self.applied_hides() {
                    if resolved.is_dir() {
                        a.push("--tmpfs".into());
                    } else {
                        a.push("--ro-bind".into());
                        // No placeholder means no writable temp directory to make one in. The
                        // device is still *a* hide — unreadable is at least withheld — so the
                        // fallback keeps the secret and only the diagnostic is worse.
                        a.push(
                            blank
                                .as_ref()
                                .map(|p| p.as_os_str().to_owned())
                                .unwrap_or_else(|| OsString::from("/dev/null")),
                        );
                    }
                    a.push(resolved.into_os_string());
                }
            }
            ShellIsolate::Off => unreachable!("handled above"),
        }
        a.push("--chdir".into());
        a.push(cwd.as_os_str().to_owned());
        a.push("--".into());
        a.push(program.to_owned());
        a.extend(args.iter().cloned());
        Ok(Plan {
            program: bwrap.as_os_str().to_owned(),
            args: a,
        })
    }

    /// The hides that will be mounted, each with where it resolved to.
    ///
    /// Resolved, because the comparison is between paths that come from three places — a profile
    /// (`~/.netrc`), a canonicalised workspace, and the filesystem — and a lexical `starts_with`
    /// between those answers the wrong question the moment `/home/me` is a symlink: hiding
    /// `/home/me` "would" leave a canonical `/data/me/work` untouched, so the tmpfs went over the
    /// workspace itself and every run lost it (#552).
    ///
    /// A path that is not there resolves to nothing and is reported by [`Self::skipped_hides`]:
    /// there is nothing to hide, and silence is how someone ends up believing their `.env` was
    /// withheld when in fact it was a typo.
    fn applied_hides(&self) -> Vec<(PathBuf, PathBuf)> {
        let writes: Vec<PathBuf> = self
            .writable_paths()
            .iter()
            .map(|w| std::fs::canonicalize(w).unwrap_or_else(|_| w.clone()))
            .collect();
        self.hide
            .iter()
            .filter_map(|declared| {
                let resolved = std::fs::canonicalize(declared).ok()?;
                // A hide containing something the run may write is dropped: emptying it would
                // delete the workspace the command was given, and a setting that silently broke
                // every run would be worse than the gap it closes.
                if writes.iter().any(|w| w.starts_with(&resolved)) {
                    return None;
                }
                Some((declared.clone(), resolved))
            })
            .collect()
    }

    /// Whether `path` is one of the hides the build suggests rather than one a person wrote.
    pub fn is_suggested_hide(&self, path: &Path) -> bool {
        self.suggested_hides.iter().any(|s| s == path)
    }

    /// The hides a profile asked for that will not be applied, and why — for `config check` and
    /// the docs to name, rather than leave someone believing a path is hidden when it is not.
    pub fn skipped_hides(&self) -> Vec<(&PathBuf, HideSkip)> {
        let applied: Vec<PathBuf> = self
            .applied_hides()
            .into_iter()
            .map(|(declared, _)| declared)
            .collect();
        self.hide
            .iter()
            .filter(|h| !applied.contains(h))
            .map(|h| match std::fs::canonicalize(h) {
                Err(_) => (h, HideSkip::Missing),
                Ok(_) => (h, HideSkip::ContainsWritable),
            })
            .collect()
    }

    /// Everything `fs` mode leaves writable, in the order it is bound. The workspace is first so
    /// it wins if an extra path is a parent of it.
    fn writable_paths(&self) -> Vec<PathBuf> {
        let mut out = vec![self.workspace.clone()];
        for path in self.scripts_dir.iter().chain(self.writable.iter()) {
            if !out.contains(path) {
                out.push(path.clone());
            }
        }
        out
    }
}

/// Why a `shell_isolate_hide` entry is not hiding anything.
///
/// Two reasons, because they are fixed differently: a path that does not exist is a typo to
/// correct, and a path that contains something writable is a choice to make — the run keeps its
/// workspace, and the file the entry names stays visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HideSkip {
    /// Nothing is at that path.
    Missing,
    /// The path contains something the run is allowed to write, so emptying it would take the
    /// workspace with it.
    ContainsWritable,
}

impl HideSkip {
    pub fn why(self) -> &'static str {
        match self {
            Self::Missing => "no such path",
            Self::ContainsWritable => "contains something the run may write",
        }
    }
}

/// `~` and `~/x` mean the given home directory; anything else is taken as written.
fn expand(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.to_path_buf();
    };
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

fn need_bwrap(mode: ShellIsolate) -> bool {
    mode != ShellIsolate::Off
}

/// The zero-byte file bound over a hidden *file*, made once per process and kept for as long as
/// the process lives — it has to exist, unchanged and unreaped, while a child reads it (#903).
///
/// A directory hide is a `tmpfs`, which is empty because it is new. A file cannot be emptied, so
/// something empty is bound over it, and it has to be an ordinary file: an open of the `/dev/null`
/// this used to bind fails on the read-only mount bubblewrap remounts (`ro,nosuid,nodev`), because
/// a character device on a `nodev` mount answers `EACCES` — not `EOF`. A program that needed the
/// hidden file then crashed on a permission error instead of seeing nothing, which is the opposite
/// of hiding it.
///
/// The file lives in a directory of its own with an unguessable name, because `/tmp` is
/// world-writable: a predictable path could be occupied first, and a bind of somebody else's file
/// (or a symlink to a real secret) over a hidden path would be worse than the leak it prevents.
///
/// It also cannot live under `/tmp` at all: `fs` mode replaces `/tmp` with an empty tmpfs before
/// the hides are bound, so a source there would be gone by the time bubblewrap resolved it. The
/// candidates are the runtime dir and `/var/tmp`, and `None` if neither can hold it.
///
/// `None` means the caller falls back to the device, which is a worse diagnostic but still
/// withholds the bytes.
fn empty_placeholder() -> Option<&'static Path> {
    static BLANK: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BLANK
        .get_or_init(|| {
            let bases = [
                std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
                Some(PathBuf::from("/var/tmp")),
            ];
            bases.into_iter().flatten().find_map(|base| blank_in(&base))
        })
        .as_ref()
        .map(PathBuf::as_path)
}

/// A zero-byte file in `base`, in a private directory of its own, or `None` when `base` cannot
/// hold one.
fn blank_in(base: &Path) -> Option<PathBuf> {
    if base.starts_with("/tmp") {
        return None;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or(0);
    let dir = base.join(format!("eclipse-hide-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    }
    let path = dir.join("empty");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    Some(path)
}

/// `bwrap` from `PATH`, executable and not a directory.
fn find_bwrap() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("bwrap"))
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|m| {
                m.is_file() && {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        m.permissions().mode() & 0o111 != 0
                    }
                    #[cfg(not(unix))]
                    {
                        true
                    }
                }
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(mode: ShellIsolate) -> ToolsConfig {
        ToolsConfig {
            shell_isolate: mode,
            ..ToolsConfig::default()
        }
    }

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// The path the argv tests pretend `bwrap` was found at. It need not exist: only `plan`'s
    /// string is under test, and `with_bwrap` is what keeps the assertion from depending on the
    /// host's `PATH` (#2112).
    fn fake_bwrap() -> PathBuf {
        PathBuf::from("/usr/bin/bwrap")
    }

    #[test]
    fn off_is_the_command_itself_and_nothing_else() {
        let sb = Sandbox::new(&cfg(ShellIsolate::Off), Path::new("/w"), None);
        assert!(!sb.is_on());
        let plan = sb
            .plan(
                OsStr::new("sh"),
                &["-c".into(), "echo hi".into()],
                Path::new("/w"),
            )
            .unwrap();
        assert_eq!(plan.program, OsString::from("sh"));
        assert_eq!(strings(&plan.args), vec!["-c", "echo hi"]);
    }

    #[test]
    fn fs_refuses_without_bubblewrap_and_process_degrades_out_loud() {
        // `fs` promised a read-only machine, so it refuses rather than run uncontained.
        let fs = Sandbox::without_bwrap(ShellIsolate::Fs);
        let err = fs
            .plan(OsStr::new("sh"), &["-c".into()], Path::new("/w"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("read-only"), "{err}");
        assert!(err.contains("not run"), "{err}");
        assert!(err.contains("bubblewrap"), "{err}");
        assert!(!fs.degraded());

        // `process` promised only a namespace, so it runs plainly and says what it could not do.
        let process = Sandbox::without_bwrap(ShellIsolate::Process);
        let plan = process
            .plan(OsStr::new("sh"), &["-c".into()], Path::new("/w"))
            .unwrap();
        assert_eq!(plan.program, OsString::from("sh"));
        assert!(process.degraded());
        assert!(
            process.status().contains("uncontained"),
            "{}",
            process.status()
        );
    }

    #[test]
    fn process_mode_scopes_the_pid_namespace_and_leaves_the_filesystem_alone() {
        let sb = Sandbox::new(&cfg(ShellIsolate::Process), Path::new("/w"), None)
            .with_bwrap(fake_bwrap());
        let plan = sb
            .plan(
                OsStr::new("sh"),
                &["-c".into(), "echo hi".into()],
                Path::new("/w"),
            )
            .unwrap();
        assert!(plan.program.to_string_lossy().ends_with("bwrap"));
        let a = strings(&plan.args);
        assert!(a.starts_with(&["--die-with-parent".into(), "--unshare-pid".into()]));
        assert!(a.contains(&"--dev-bind".to_string()));
        assert!(
            !a.contains(&"--ro-bind".to_string()),
            "process mode must not scope files"
        );
        assert!(!a.contains(&"--unshare-net".to_string()));
        assert_eq!(
            &a[a.len() - 6..],
            &["--chdir", "/w", "--", "sh", "-c", "echo hi"]
        );
    }

    #[test]
    fn fs_mode_is_read_only_with_the_workspace_bound_back() {
        let sb = Sandbox::new(
            &cfg(ShellIsolate::Fs),
            Path::new("/w"),
            Some(Path::new("/s")),
        )
        .with_bwrap(fake_bwrap());
        let plan = sb
            .plan(OsStr::new("sh"), &["-c".into()], Path::new("/w"))
            .unwrap();
        let a = strings(&plan.args);
        assert!(a.contains(&"--ro-bind".to_string()));
        assert!(a.contains(&"/tmp".to_string()));
        // The workspace and the scripts directory are the two writes that always survive.
        let binds: Vec<&String> = a
            .windows(3)
            .filter(|w| {
                w[0] == "--bind" && {
                    let p = Path::new(&w[1]);
                    p.is_dir()
                }
            })
            .map(|w| &w[1])
            .collect();
        assert!(binds.iter().any(|p| *p == "/w") || !Path::new("/w").is_dir());
        assert!(a.contains(&"--unshare-pid".to_string()));
    }

    #[test]
    fn a_path_the_caller_added_is_bound_read_write_in_fs_mode() {
        // The tool bridge creates its socket after the sandbox does, so the run has to be able to
        // bind that directory: without it the child is told a path that does not exist where it
        // runs, and `eclipse tool` inside a script has no bridge to call (#550).
        let extra = tempfile::tempdir().unwrap();
        let sb =
            Sandbox::new(&cfg(ShellIsolate::Fs), Path::new("/w"), None).with_bwrap(fake_bwrap());
        let plan = sb
            .plan_with(
                OsStr::new("sh"),
                &[],
                extra.path(),
                &[extra.path().to_path_buf()],
            )
            .unwrap();
        let a = strings(&plan.args);
        assert!(
            a.windows(3).any(|w| {
                w[0] == "--bind"
                    && Path::new(&w[1]) == extra.path()
                    && Path::new(&w[2]) == extra.path()
            }),
            "the extra directory is bound at its own path: {a:?}"
        );
    }

    #[test]
    fn fs_mode_can_drop_the_network() {
        let mut c = cfg(ShellIsolate::Fs);
        c.shell_isolate_network = false;
        let sb = Sandbox::new(&c, Path::new("/w"), None).with_bwrap(fake_bwrap());
        let plan = sb.plan(OsStr::new("sh"), &[], Path::new("/w")).unwrap();
        assert!(strings(&plan.args).contains(&"--unshare-net".to_string()));
    }

    fn hidden(mode: ShellIsolate, workspace: &Path, hide: Vec<PathBuf>) -> Sandbox {
        let mut c = cfg(mode);
        c.shell_isolate_hide = hide;
        Sandbox::new(&c, workspace, None)
    }

    #[test]
    fn a_hide_is_expanded_and_applied_whether_it_is_a_file_or_a_directory() {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        let netrc = home.path().join(".netrc");
        std::fs::write(&netrc, "machine example login me password hunter2\n").unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();

        let sb = hidden(
            ShellIsolate::Fs,
            &workspace,
            vec![
                netrc.clone(),
                ssh.clone(),
                PathBuf::from("~/.eclipse-never-exists"),
            ],
        )
        .with_bwrap(fake_bwrap());
        assert_eq!(
            sb.hide[2],
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".eclipse-never-exists"),
            "`~` is home"
        );
        let applied = sb.applied_hides();
        let resolved: Vec<PathBuf> = applied.iter().map(|(_, r)| r.clone()).collect();
        assert_eq!(
            resolved,
            vec![
                std::fs::canonicalize(&netrc).unwrap(),
                std::fs::canonicalize(&ssh).unwrap()
            ],
            "a file is not dropped for not being a directory (#552)"
        );

        let plan = sb.plan(OsStr::new("sh"), &[], &workspace).unwrap();
        let a = strings(&plan.args);
        let netrc_at = std::fs::canonicalize(&netrc).unwrap().display().to_string();
        let ssh_at = std::fs::canonicalize(&ssh).unwrap().display().to_string();
        // A directory is emptied; a file cannot be, so an empty *file* goes over it. A device
        // would be cheaper and wrong: bubblewrap remounts this bind `ro,nosuid,nodev`, and opening
        // a device node there fails with `EACCES` rather than reading as nothing (#903).
        assert!(
            a.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == ssh_at),
            "{a:?}"
        );
        let source = a
            .windows(3)
            .find(|w| w[0] == "--ro-bind" && w[2] == netrc_at)
            .map(|w| PathBuf::from(&w[1]))
            .unwrap_or_else(|| panic!("no bind over the hidden file: {a:?}"));
        assert_ne!(
            source,
            PathBuf::from("/dev/null"),
            "a device on a `nodev` mount does not read as empty: {a:?}"
        );
        let meta = std::fs::metadata(&source).expect("the placeholder exists");
        assert!(
            meta.is_file(),
            "the placeholder is an ordinary file: {source:?}"
        );
        assert_eq!(meta.len(), 0, "the placeholder is empty: {source:?}");
        assert!(
            !a.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == netrc_at),
            "a file cannot be tmpfs'd: {a:?}"
        );
        // A path that is not there is not bound at all: a mount over nothing fails the whole run.
        assert!(
            !a.iter().any(|w| w.contains(".eclipse-never-exists")),
            "{a:?}"
        );
    }

    /// `#903`: a hidden file is *emptied*, not made unopenable. The regression is one `cat`: the
    /// `/dev/null` this used to bind answers `EACCES` on the read-only `nodev` mount bubblewrap
    /// makes of it, so a program that needed the file — `git` for `~/.git-credentials`, `eclipse`
    /// itself for its `.env` — died on a permission error instead of seeing nothing.
    #[test]
    fn a_hidden_file_reads_as_empty_instead_of_failing_to_open() {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        let secret = home.path().join(".env");
        std::fs::write(&secret, "ECLIPSE_API_KEY=\n").unwrap();
        let sb = hidden(ShellIsolate::Fs, &workspace, vec![secret.clone()]);
        if sb.bwrap.is_none() {
            // `fs` refuses without bubblewrap, and this test is about what the mount does.
            return;
        }
        let at = std::fs::canonicalize(&secret)
            .unwrap()
            .display()
            .to_string();
        let plan = sb
            .plan(OsStr::new("cat"), &[OsString::from(&at)], &workspace)
            .unwrap();
        let out = std::process::Command::new(&plan.program)
            .args(&plan.args)
            .output()
            .expect("bubblewrap runs");
        assert_eq!(
            out.status.code(),
            Some(0),
            "cat of a hidden file failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "a hidden file reads as nothing, not as its bytes: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[test]
    fn a_hide_that_does_not_exist_is_reported_rather_than_dropped_silently() {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        let typo = home.path().join(".netrcc");
        let sb = hidden(ShellIsolate::Fs, &workspace, vec![typo.clone()]);
        assert!(sb.applied_hides().is_empty());
        let skipped = sb.skipped_hides();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, &typo);
        assert_eq!(skipped[0].1, HideSkip::Missing);
        assert!(
            !sb.status().contains(".netrcc"),
            "a typo is `config check`'s finding, not a sentence in the status line: {}",
            sb.status()
        );
    }

    #[test]
    fn a_hide_that_reaches_the_workspace_through_a_symlink_is_skipped() {
        // The profile names a parent by a symlink; the workspace the run is given is canonical.
        // Lexically the two do not overlap, so the `--tmpfs` used to land on the workspace itself
        // and every run lost it (#552).
        let real = tempfile::tempdir().unwrap();
        let workspace = real.path().join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("keep.txt"), "keep me\n").unwrap();
        let link = real.path().join("home-by-another-name");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        let sb = hidden(ShellIsolate::Fs, &workspace, vec![link]);
        assert!(
            sb.applied_hides().is_empty(),
            "the workspace is inside it once both are resolved"
        );
        let skipped = sb.skipped_hides();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].1, HideSkip::ContainsWritable);
    }

    #[test]
    fn status_says_which_mechanism_and_whether_it_is_there() {
        let off = Sandbox::new(&cfg(ShellIsolate::Off), Path::new("/w"), None);
        assert!(off.status().starts_with("off"));
        let on = Sandbox::new(&cfg(ShellIsolate::Process), Path::new("/w"), None);
        let text = on.status();
        assert!(text.starts_with("process"));
        assert!(text.contains("bubblewrap"), "{text}");
        assert!(text.contains("cgroups v2"), "{text}");
    }

    #[test]
    fn sandbox_status_names_cgroup_availability_and_limits() {
        let mut c = cfg(ShellIsolate::Process);
        c.shell_memory_max_mb = 256;
        c.shell_pids_max = 64;
        let degraded = Sandbox::without_cgroup(&c, Path::new("/w"), "read-only /sys/fs/cgroup");
        assert!(degraded.cgroup_degraded());
        assert!(!degraded.cgroup_available());
        let text = degraded.status();
        assert!(text.contains("cgroups v2 NOT available"), "{text}");
        assert!(text.contains("read-only /sys/fs/cgroup"), "{text}");
        let note = degraded
            .afterwards_note(false, None)
            .expect("missing cgroups produces a note");
        assert!(note.contains("cgroup v2"), "{note}");
        assert!(note.contains("256 MiB"), "{note}");
        assert!(note.contains("64"), "{note}");
    }
}
