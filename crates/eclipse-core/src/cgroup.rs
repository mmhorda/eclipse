//! Per-call cgroup v2 containment for `shell`, `script` and `execute_code` (`#242`).
//!
//! Bubblewrap builds the namespaces (`--unshare-pid`, read-only `/`, hidden paths, optional
//! network). Cgroups v2 is the other half: it bounds what one call can consume (`memory.max`,
//! `pids.max`) and gives the exit path `cgroup.kill`, which stops every process the call started
//! — including a daemon that double-forked and was reparented to init — without walking `/proc`.
//!
//! Probed once at startup, the way `bwrap` is: present or absent, never bundled, never silent.
//! A machine without a writable cgroup v2 hierarchy (or a non-Linux host) degrades to today's
//! behaviour and appends one sentence to the tool result naming the missing mechanism.

use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU64, Ordering};

/// Configured resource ceilings for one command's cgroup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgroupLimits {
    /// Ceiling for `memory.max`, in MiB.
    pub memory_max_mb: u64,
    /// Ceiling for `pids.max`.
    pub pids_max: u64,
}

impl CgroupLimits {
    pub fn memory_max_bytes(self) -> u64 {
        self.memory_max_mb.saturating_mul(1024 * 1024)
    }
}

/// Result of probing the host's cgroup v2 hierarchy once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CgroupProbe {
    /// A writable cgroup v2 parent with `memory`, `pids` and `cgroup.kill` ready for per-call
    /// leaf cgroups.
    Available(CgroupRoot),
    /// No usable cgroup v2 hierarchy on this host, with the reason to report in status, `doctor`,
    /// and degraded tool results.
    Unavailable(String),
}

impl CgroupProbe {
    pub fn root(&self) -> Option<&CgroupRoot> {
        match self {
            Self::Available(root) => Some(root),
            Self::Unavailable(_) => None,
        }
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Available(_) => None,
            Self::Unavailable(why) => Some(why.as_str()),
        }
    }
}

/// A verified writable parent directory inside `/sys/fs/cgroup` where per-call leaf cgroups can be
/// created, configured with `memory.max` and `pids.max`, migrated into before `exec`, and stopped
/// with `cgroup.kill`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupRoot {
    parent: PathBuf,
    /// Whether `parent` is an ancestor of our own cgroup rather than our own cgroup itself (the
    /// normal systemd user-session case: our process lives in `app.slice/foo.scope` and per-call
    /// leaves are created beside it under `app.slice`). When true, per-call ceilings are clamped
    /// to our own cgroup's ceilings so a child can never receive a looser limit than our own
    /// scope.
    is_ancestor: bool,
    self_memory_max: Option<u64>,
    self_pids_max: Option<u64>,
}

impl CgroupRoot {
    /// The directory in `/sys/fs/cgroup` under which per-call leaf cgroups are created.
    pub fn parent(&self) -> &Path {
        &self.parent
    }

    /// Effective `(memory_bytes, memory_mb, pids)` written for `limits`, clamped to our own
    /// cgroup's limits when leaf cgroups sit under a shared ancestor.
    pub fn effective_limits(&self, limits: CgroupLimits) -> (u64, u64, u64) {
        let requested_bytes = limits.memory_max_bytes();
        let mem_bytes = if self.is_ancestor {
            match self.self_memory_max {
                Some(cap) => requested_bytes.min(cap),
                None => requested_bytes,
            }
        } else {
            requested_bytes
        };
        let mem_mb = (mem_bytes / (1024 * 1024)).max(1);
        let pids = if self.is_ancestor {
            match self.self_pids_max {
                Some(cap) => limits.pids_max.min(cap).max(1),
                None => limits.pids_max,
            }
        } else {
            limits.pids_max
        };
        (mem_bytes, mem_mb, pids)
    }

    /// Create and configure a fresh leaf cgroup for one command execution.
    #[cfg(target_os = "linux")]
    pub fn enter(&self, limits: CgroupLimits) -> std::io::Result<CallCgroup> {
        let seq = next_seq();
        let dir = self
            .parent
            .join(format!("eclipse-call-{}-{seq}", std::process::id()));
        std::fs::create_dir(&dir)?;

        let (mem_bytes, mem_mb, pids) = self.effective_limits(limits);
        let setup = (|| -> std::io::Result<std::fs::File> {
            std::fs::write(dir.join("memory.max"), mem_bytes.to_string())?;
            // Without `memory.swap.max = 0`, a host with swap lets an allocating command spill
            // onto disk instead of triggering OOM at `memory.max`. Best-effort: kernels built
            // without swap accounting do not expose the file.
            let _ = std::fs::write(dir.join("memory.swap.max"), "0");
            // Treat the call cgroup as one OOM unit so every child dies together if one hits the
            // memory ceiling. Best-effort for kernels or mounts without the knob.
            let _ = std::fs::write(dir.join("memory.oom.group"), "1");
            std::fs::write(dir.join("pids.max"), pids.to_string())?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join("cgroup.procs"))
        })();

        match setup {
            Ok(procs_file) => Ok(CallCgroup {
                dir,
                memory_max_mb: mem_mb,
                pids_max: pids,
                procs_file: Some(procs_file),
                cleaned: false,
                reaper_spawned: false,
            }),
            Err(err) => {
                let _ = std::fs::remove_dir(&dir);
                Err(err)
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn enter(&self, _limits: CgroupLimits) -> std::io::Result<CallCgroup> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cgroups v2 is Linux-only",
        ))
    }
}

/// Limit-exceeded counters read from `memory.events` and `pids.events` before tearing down a
/// call's cgroup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LimitEvents {
    pub memory_oom_kills: u64,
    pub pids_max_hits: u64,
    pub memory_max_mb: u64,
    pub pids_max: u64,
}

impl LimitEvents {
    pub fn hit_memory(&self) -> bool {
        self.memory_oom_kills > 0
    }

    pub fn hit_pids(&self) -> bool {
        self.pids_max_hits > 0
    }

    /// One bracketed sentence naming whichever ceiling(s) the call hit, or `None` when the call
    /// stayed within both.
    pub fn note(&self) -> Option<String> {
        match (self.hit_memory(), self.hit_pids()) {
            (true, true) => Some(format!(
                "[cgroup limit: killed after exceeding memory.max ({} MiB; [tools] \
                 shell_memory_max_mb) and process creation hit pids.max ({}; [tools] \
                 shell_pids_max)]",
                self.memory_max_mb, self.pids_max
            )),
            (true, false) => Some(format!(
                "[cgroup limit: killed after exceeding memory.max ({} MiB; [tools] \
                 shell_memory_max_mb)]",
                self.memory_max_mb
            )),
            (false, true) => Some(format!(
                "[cgroup limit: process creation rejected at pids.max ({}; [tools] \
                 shell_pids_max)]",
                self.pids_max
            )),
            (false, false) => None,
        }
    }
}

/// A live per-call leaf cgroup.
///
/// Dropping this value kills every process still inside the cgroup via `cgroup.kill` and removes
/// the directory, so a cancelled or timed-out call stops double-forked daemons even if they were
/// reparented to init.
pub struct CallCgroup {
    dir: PathBuf,
    memory_max_mb: u64,
    pids_max: u64,
    procs_file: Option<std::fs::File>,
    cleaned: bool,
    /// `#3216`: a reaper already owns this leaf's removal.
    ///
    /// `wait_empty_and_remove_async` hands a stubborn leaf to [`leave_to_reaper`] after its 2 s
    /// poll loop, and then the value is dropped: `Drop` saw `cleaned == false` and started a
    /// *second* `cgroup-reap` thread for the same directory, after spending another 25 ms of
    /// blocking sleep on the caller's thread. `cleaned` stays false — nothing was removed — so the
    /// hand-off is what `Drop` has to check.
    reaper_spawned: bool,
}

impl CallCgroup {
    /// Path of the per-call leaf directory in `/sys/fs/cgroup`.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Attach a `pre_exec` hook to `cmd` so the forked child migrates itself (`"0"`) into this
    /// cgroup before `execve`.
    ///
    /// Keeping `self` alive until `cmd.spawn()` returns keeps the `cgroup.procs` descriptor open
    /// across `fork`; call [`Self::after_spawn`] immediately after `spawn` to close the parent's
    /// handle.
    #[cfg(target_os = "linux")]
    pub fn attach(&self, cmd: &mut tokio::process::Command) {
        use std::os::unix::io::AsRawFd;
        if let Some(file) = &self.procs_file {
            let fd = file.as_raw_fd();
            // SAFETY: `write(2)` on an open descriptor is POSIX async-signal-safe, performs no
            // allocation, and moves the freshly forked child into the cgroup before `execve` so
            // `memory.max` and `pids.max` hold from the first instruction of the command.
            // `std::fs::OpenOptions` opens the file with `O_CLOEXEC`, so the exec'd program never
            // inherits the descriptor.
            unsafe {
                cmd.pre_exec(move || {
                    let rc = libc::write(fd, b"0".as_ptr().cast(), 1);
                    if rc < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn attach(&self, _cmd: &mut tokio::process::Command) {}

    /// Release the parent's `cgroup.procs` descriptor once `cmd.spawn()` has finished.
    pub fn after_spawn(&mut self) {
        self.procs_file = None;
    }

    /// Read `memory.events` and `pids.events` to learn whether this call hit either ceiling.
    pub fn read_events(&self) -> LimitEvents {
        let mem = std::fs::read_to_string(self.dir.join("memory.events")).unwrap_or_default();
        let pids = std::fs::read_to_string(self.dir.join("pids.events")).unwrap_or_default();
        let oom_kill = parse_key_value_u64(&mem, "oom_kill");
        let oom_group_kill = parse_key_value_u64(&mem, "oom_group_kill");
        LimitEvents {
            memory_oom_kills: oom_kill.saturating_add(oom_group_kill),
            pids_max_hits: parse_key_value_u64(&pids, "max"),
            memory_max_mb: self.memory_max_mb,
            pids_max: self.pids_max,
        }
    }

    /// Write `"1"` to `cgroup.kill` immediately without waiting for tasks to finish tearing down.
    /// Useful before `child.wait().await` on a timeout so the direct child can be reaped first.
    pub fn kill_now(&mut self) {
        self.procs_file = None;
        let _ = std::fs::write(self.dir.join("cgroup.kill"), "1");
    }

    /// Kill everything in this cgroup with `cgroup.kill`, wait until the kernel reports
    /// `populated 0` (so every process — including any double-forked daemon reparented to init —
    /// is gone by PID before this call returns), and remove the leaf directory.
    pub async fn kill_and_remove_async(&mut self) {
        if self.cleaned {
            return;
        }
        self.kill_now();
        self.wait_empty_and_remove_async().await;
    }

    /// Wait until `cgroup.events` reports `populated 0` and remove the directory.
    pub async fn wait_empty_and_remove_async(&mut self) {
        if self.cleaned {
            return;
        }
        // Polling at 5 ms up to 2 s: a `SIGKILL`ed tree normally tears down in < 5 ms, and
        // `rmdir` on a cgroup directory only succeeds once every task is gone.
        for _ in 0..400 {
            if !is_populated(&self.dir) {
                match std::fs::remove_dir(&self.dir) {
                    Ok(()) => {
                        self.cleaned = true;
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        self.cleaned = true;
                        return;
                    }
                    Err(_) => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // `#769`: only a removal that happened makes the cgroup cleaned. Claiming it after a failed
        // `remove_dir` leaked the directory with nothing left to retry.
        //
        // `#3216`: and the hand-off is recorded. `Drop` ran after this and started a second reaper
        // for the same leaf — two threads racing on one directory, after another 25 ms of blocking
        // sleep on the caller's thread — because nothing but `cleaned` was checked and nothing was
        // removed.
        match std::fs::remove_dir(&self.dir) {
            Ok(()) => self.cleaned = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.cleaned = true,
            Err(_) => {
                leave_to_reaper(&self.dir);
                self.reaper_spawned = true;
            }
        }
    }
}

/// Retry a cgroup directory's removal on a thread of its own (`#769`).
///
/// A cancelled call's processes can take longer than any budget `drop` may spend: it runs on a
/// tokio worker, and forty synchronous sleeps there cost 200 ms of other people's runtime. So
/// `drop` gives the kernel a moment, and anything still standing goes here.
///
/// `#2420`: retrying `remove_dir` alone cannot clear a cgroup that still holds tasks — `rmdir` on a
/// populated cgroup is always `EBUSY`, and only the kill makes it removable. So the reaper
/// re-issues `cgroup.kill` as it retries (the first write can fail with `EPERM` on a remounted or
/// delegated parent, `EIO`, or because systemd reaped the leaf under us), and if the leaf is still
/// standing after the whole budget it says so instead of returning silently — a process tree that
/// outlived a cancelled call is the thing this file exists to prevent.
fn leave_to_reaper(dir: &std::path::Path) {
    let dir = dir.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("cgroup-reap".into())
        .spawn({
            let dir = dir.clone();
            move || reap(&dir)
        });
    if let Err(e) = spawned {
        // `#2420`: `EAGAIN` at the process/thread ceiling was discarded, so the leaf leaked for the
        // lifetime of the hierarchy with nothing retrying it. Do the bounded retry inline instead —
        // a busy worker's thread is a smaller cost than a surviving process tree.
        tracing::warn!(
            cgroup = %dir.display(),
            error = %e,
            "could not spawn the cgroup reaper; retrying the teardown inline"
        );
        reap(&dir);
    }
}

/// The reaper's retry loop, shared by the thread and the inline fallback.
///
/// 200 × 50 ms ≈ 10 s. The kill is re-issued every 20th round (1 s) rather than on every one: the
/// write is a cgroupfs operation under the cgroup lock, and a task that is already dying needs the
/// milliseconds to finish tearing down, not another signal.
fn reap(dir: &Path) {
    use std::io::Write as _;
    let kill = dir.join("cgroup.kill");
    for i in 0..200 {
        if i % 20 == 0 {
            // No `create`: in a real leaf `cgroup.kill` is always there, and creating one in a
            // directory that is not a cgroup would only make the leaf harder to remove. `ENOENT`
            // is the good case (systemd or the kernel already took the leaf); the `remove_dir`
            // below sees `NotFound` and returns.
            let wrote = std::fs::OpenOptions::new()
                .write(true)
                .open(&kill)
                .and_then(|mut f| f.write_all(b"1"));
            if let Err(e) = wrote {
                if i == 0 && e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(cgroup = %dir.display(), error = %e, "cgroup.kill failed");
                }
            }
        }
        match std::fs::remove_dir(dir) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    // Still standing after ~10 s of kills and rmdirs: the processes outlived the call, which is the
    // failure this file exists to prevent. Say it out loud; the old code returned silently.
    let populated = is_populated(dir);
    tracing::warn!(
        cgroup = %dir.display(),
        populated,
        "cgroup teardown did not complete: the leaf is still there after 10 s of retries"
    );
}

impl Drop for CallCgroup {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        // `#3216`: a leaf the async wait already handed to the reaper is the reaper's now. Starting
        // a second one raced two threads on the same directory, and the 25 ms of blocking sleep
        // below bought nothing — the caller had already spent the 2 s poll loop.
        if self.reaper_spawned {
            return;
        }
        self.kill_now();
        // Synchronous bounded cleanup for a dropped/cancelled future: wait briefly for the
        // kernel to tear down killed tasks so the directory does not linger.
        // Five 5 ms steps, not forty: this is a tokio worker's thread, and 200 ms of it is other
        // people's work. A teardown that needs longer goes to the reaper instead.
        for _ in 0..5 {
            if !is_populated(&self.dir) {
                match std::fs::remove_dir(&self.dir) {
                    Ok(()) => {
                        self.cleaned = true;
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        self.cleaned = true;
                        return;
                    }
                    Err(_) => {}
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // `#769`: `cleaned` used to be set here whether or not anything was removed.
        leave_to_reaper(&self.dir);
    }
}

/// Probe the host for a writable cgroup v2 hierarchy with `memory`, `pids`, and `cgroup.kill`.
#[cfg(target_os = "linux")]
pub fn probe() -> CgroupProbe {
    probe_at(Path::new("/sys/fs/cgroup"), Path::new("/proc/self/cgroup"))
}

#[cfg(not(target_os = "linux"))]
pub fn probe() -> CgroupProbe {
    CgroupProbe::Unavailable("cgroups v2 is Linux-only".into())
}

#[cfg(target_os = "linux")]
fn probe_at(cgroup_fs: &Path, proc_cgroup: &Path) -> CgroupProbe {
    if !cgroup_fs.join("cgroup.controllers").is_file() {
        return CgroupProbe::Unavailable(format!(
            "cgroup v2 is not mounted at {}",
            cgroup_fs.display()
        ));
    }
    let Ok(proc_text) = std::fs::read_to_string(proc_cgroup) else {
        return CgroupProbe::Unavailable(format!("cannot read {}", proc_cgroup.display()));
    };
    let Some(rel) = parse_proc_cgroup_v2(&proc_text) else {
        return CgroupProbe::Unavailable(
            "process is not in a unified cgroup v2 hierarchy".to_string(),
        );
    };
    let self_cg = if rel.is_empty() {
        cgroup_fs.to_path_buf()
    } else {
        cgroup_fs.join(rel)
    };
    let self_memory_max = read_cgroup_limit(&self_cg.join("memory.max"));
    let self_pids_max = read_cgroup_limit(&self_cg.join("pids.max"));

    let mut saw_missing_controllers = false;
    let mut cur: Option<PathBuf> = Some(self_cg.clone());
    while let Some(dir) = cur {
        if !dir.starts_with(cgroup_fs) {
            break;
        }
        let is_ancestor = dir != self_cg;

        // Linux cgroup v2 delegation rule (`cgroup_procs_write_permission`): migrating a process
        // from `self_cg` into `dir/child` requires write access to `LCA(self_cg, dir/child)/cgroup.procs`
        // — which is `dir/cgroup.procs` itself — as well as `dir/child/cgroup.procs`. Checking
        // `dir/cgroup.procs` here prevents a false-positive probe that would fail in `pre_exec`.
        let lca_writable = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("cgroup.procs"))
            .is_ok();
        if lca_writable {
            let mut has_subtree = subtree_has_memory_and_pids(&dir);
            if !has_subtree && controllers_have_memory_and_pids(&dir) && cgroup_procs_empty(&dir) {
                let _ = std::fs::write(dir.join("cgroup.subtree_control"), "+memory +pids");
                has_subtree = subtree_has_memory_and_pids(&dir);
            }
            if has_subtree {
                if try_probe_leaf(&dir) {
                    return CgroupProbe::Available(CgroupRoot {
                        parent: dir,
                        is_ancestor,
                        self_memory_max,
                        self_pids_max,
                    });
                }
            } else if !controllers_have_memory_and_pids(&dir) {
                saw_missing_controllers = true;
            }
        }

        if dir == cgroup_fs {
            break;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }

    if saw_missing_controllers {
        CgroupProbe::Unavailable(
            "memory and pids controllers are not delegated to this process".to_string(),
        )
    } else {
        CgroupProbe::Unavailable(
            "no writable cgroup v2 hierarchy with memory, pids and cgroup.kill".to_string(),
        )
    }
}

#[cfg(target_os = "linux")]
fn try_probe_leaf(parent: &Path) -> bool {
    let probe_dir = parent.join(format!(
        "eclipse-probe-{}-{}",
        std::process::id(),
        next_seq()
    ));
    if std::fs::create_dir(&probe_dir).is_err() {
        return false;
    }
    let ok = ["memory.max", "pids.max", "cgroup.kill", "cgroup.procs"]
        .iter()
        .all(|name| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(probe_dir.join(name))
                .is_ok()
        });
    let _ = std::fs::remove_dir(&probe_dir);
    ok
}

#[cfg(target_os = "linux")]
fn next_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
fn has_both_controllers(text: &str) -> bool {
    let mut has_mem = false;
    let mut has_pids = false;
    for token in text.split_whitespace() {
        if token == "memory" {
            has_mem = true;
        } else if token == "pids" {
            has_pids = true;
        }
    }
    has_mem && has_pids
}

#[cfg(target_os = "linux")]
fn subtree_has_memory_and_pids(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("cgroup.subtree_control"))
        .is_ok_and(|s| has_both_controllers(&s))
}

#[cfg(target_os = "linux")]
fn controllers_have_memory_and_pids(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("cgroup.controllers")).is_ok_and(|s| has_both_controllers(&s))
}

#[cfg(target_os = "linux")]
fn cgroup_procs_empty(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("cgroup.procs")).is_ok_and(|s| s.trim().is_empty())
}

#[cfg(target_os = "linux")]
fn read_cgroup_limit(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_cgroup_limit(&text)
}

fn parse_cgroup_limit(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "max" {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

/// Extract the unified cgroup v2 relative path from `/proc/self/cgroup` (line `0::<path>`).
fn parse_proc_cgroup_v2(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| path.trim().trim_start_matches('/'))
}

fn is_populated(dir: &Path) -> bool {
    match std::fs::read_to_string(dir.join("cgroup.events")) {
        Ok(text) => parse_key_value_u64(&text, "populated") != 0,
        Err(_) => false,
    }
}

fn parse_key_value_u64(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let k = parts.next()?;
            let v = parts.next()?;
            (k == key).then(|| v.parse::<u64>().ok()).flatten()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#3216`: the tests below leave `cgroup-reap` threads running on purpose, and one of them
    /// counts them, so they take this in turn. A `tokio` mutex because one of them is a `#[tokio::test]`
    /// and a `std` guard held across an `await` is a lint error (and a real way to stall a runtime).
    static REAPER_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// How many live `cgroup-reap` threads this process has (`/proc/self/task/*/comm`).
    ///
    /// A thread's own name is the only thing the kernel keeps about it that a test can read from
    /// the outside, and `leave_to_reaper` names its thread for exactly this sort of check.
    #[cfg(target_os = "linux")]
    fn reaper_threads() -> usize {
        let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
            return 0;
        };
        tasks
            .filter_map(Result::ok)
            .filter(|entry| {
                std::fs::read_to_string(entry.path().join("comm"))
                    .map(|comm| comm.trim() == "cgroup-reap")
                    .unwrap_or(false)
            })
            .count()
    }

    #[test]
    fn proc_cgroup_parser_finds_the_unified_v2_line_and_strips_leading_slash() {
        let hybrid = "12:memory:/user.slice\n1:name=systemd:/user.slice\n0::/user.slice/user-1000.slice/user@1000.service/app.slice/x.scope\n";
        assert_eq!(
            parse_proc_cgroup_v2(hybrid),
            Some("user.slice/user-1000.slice/user@1000.service/app.slice/x.scope")
        );
        assert_eq!(parse_proc_cgroup_v2("0::/\n"), Some(""));
        assert_eq!(parse_proc_cgroup_v2("1:name=systemd:/foo\n"), None);
    }

    #[test]
    fn cgroup_event_and_limit_parsers_read_kernel_format() {
        let mem = "low 0\nhigh 2\nmax 10\noom 1\noom_kill 1\noom_group_kill 1\n";
        assert_eq!(parse_key_value_u64(mem, "oom_kill"), 1);
        assert_eq!(parse_key_value_u64(mem, "oom_group_kill"), 1);
        assert_eq!(parse_key_value_u64(mem, "missing"), 0);

        assert_eq!(parse_cgroup_limit("max\n"), None);
        assert_eq!(parse_cgroup_limit("4294967296\n"), Some(4_294_967_296));
        assert_eq!(parse_cgroup_limit(""), None);
    }

    #[test]
    fn limit_events_name_whichever_ceiling_was_hit() {
        let quiet = LimitEvents {
            memory_oom_kills: 0,
            pids_max_hits: 0,
            memory_max_mb: 64,
            pids_max: 32,
        };
        assert_eq!(quiet.note(), None);

        let mem = LimitEvents {
            memory_oom_kills: 1,
            pids_max_hits: 0,
            memory_max_mb: 64,
            pids_max: 32,
        };
        let mem_note = mem.note().unwrap();
        assert!(mem_note.contains("memory.max"), "{mem_note}");
        assert!(mem_note.contains("64 MiB"), "{mem_note}");
        assert!(mem_note.contains("shell_memory_max_mb"), "{mem_note}");

        let pids = LimitEvents {
            memory_oom_kills: 0,
            pids_max_hits: 3,
            memory_max_mb: 64,
            pids_max: 32,
        };
        let pids_note = pids.note().unwrap();
        assert!(pids_note.contains("pids.max"), "{pids_note}");
        assert!(pids_note.contains("32"), "{pids_note}");
        assert!(pids_note.contains("shell_pids_max"), "{pids_note}");
    }

    #[test]
    fn ancestor_root_clamps_limits_to_own_scope_ceilings() {
        let root = CgroupRoot {
            parent: PathBuf::from("/sys/fs/cgroup/user.slice/app.slice"),
            is_ancestor: true,
            self_memory_max: Some(1024 * 1024 * 1024), // 1024 MiB
            self_pids_max: Some(200),
        };
        // Configured limits higher than own scope are clamped down.
        let (bytes, mb, pids) = root.effective_limits(CgroupLimits {
            memory_max_mb: 4096,
            pids_max: 512,
        });
        assert_eq!(bytes, 1024 * 1024 * 1024);
        assert_eq!(mb, 1024);
        assert_eq!(pids, 200);

        // Configured limits below own scope stay as configured.
        let (bytes, mb, pids) = root.effective_limits(CgroupLimits {
            memory_max_mb: 64,
            pids_max: 32,
        });
        assert_eq!(bytes, 64 * 1024 * 1024);
        assert_eq!(mb, 64);
        assert_eq!(pids, 32);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_reports_unavailable_when_cgroup_v2_is_absent() {
        let fake = tempfile::tempdir().unwrap();
        let proc_file = fake.path().join("cgroup");
        std::fs::write(&proc_file, "0::/\n").unwrap();
        let res = probe_at(fake.path(), &proc_file);
        assert!(
            matches!(res, CgroupProbe::Unavailable(ref why) if why.contains("not mounted")),
            "{res:?}"
        );
    }
    /// `#3216`: a leaf the async wait already handed to the reaper is the reaper's — `drop` used to
    /// start a second `cgroup-reap` thread for the same directory, after another 25 ms of blocking
    /// sleep on the caller's thread that the 2 s poll loop had already earned nothing from.
    ///
    /// The count is the deterministic invariant: one leaf, one reaper thread.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_leaf_the_async_wait_gave_to_the_reaper_is_not_reaped_a_second_time() {
        let _serial = REAPER_SERIAL.lock().await;
        let root =
            std::env::temp_dir().join(format!("eclipse-cgroup-twice-{}", std::process::id()));
        let dir = root.join("call-1");
        std::fs::create_dir_all(dir.join("task")).expect("a leaf that cannot be removed yet");
        let mut cg = CallCgroup {
            dir: dir.clone(),
            memory_max_mb: 1,
            pids_max: 1,
            procs_file: None,
            cleaned: false,
            reaper_spawned: false,
        };
        // The tests above leave reapers running on purpose and their leaves are removed at the end
        // of each, so those threads exit within a poll of `remove_dir`. Wait for a quiet process
        // before counting anything: a leftover reaper starting or stopping mid-measurement is a
        // count that moves for a reason that has nothing to do with this test.
        for _ in 0..500 {
            if reaper_threads() == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            reaper_threads(),
            0,
            "no reaper of an earlier test's is still running: the count below has to mean this leaf"
        );
        // `remove_dir` cannot clear a directory holding `task`, so the async wait spends its whole
        // poll loop and hands the leaf over — the exact shape that used to be reaped twice.
        cg.wait_empty_and_remove_async().await;
        assert!(
            !cg.cleaned,
            "nothing was removed, so the record says so instead of claiming a cleanup"
        );
        // A spawned thread's own name is set by the runtime a moment after `spawn` returns, so the
        // count is waited for rather than read the instant the hand-off returns.
        for _ in 0..500 {
            if reaper_threads() == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            reaper_threads(),
            1,
            "the hand-off starts exactly one reaper"
        );
        drop(cg);
        // And `drop` must not start a second: give one a moment to appear if it were going to.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            reaper_threads(),
            1,
            "`drop` must not start a second reaper for a leaf the async wait already handed over"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#769`: `drop` ran on a tokio worker and could spend 200 ms of it in forty synchronous
    /// sleeps, then set `cleaned` whether or not the directory was removed. It now gives the kernel
    /// a moment, hands a leftover to the reaper, and claims nothing it did not do.
    #[test]
    fn a_populated_cgroup_is_left_to_the_reaper_instead_of_blocking_drop() {
        let _serial = REAPER_SERIAL.blocking_lock();
        let root = std::env::temp_dir().join(format!("eclipse-cgroup-{}", std::process::id()));
        let dir = root.join("call-1");
        std::fs::create_dir_all(dir.join("child")).expect("a leftover directory");
        let cg = CallCgroup {
            dir: dir.clone(),
            memory_max_mb: 1,
            pids_max: 1,
            procs_file: None,
            cleaned: false,
            reaper_spawned: false,
        };
        let started = std::time::Instant::now();
        drop(cg);
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_millis(150),
            "drop spent {took:?} on the caller's thread (the fix gives it 25 ms)"
        );
        // The reaper is still retrying, so the record is honest: the directory is still there.
        assert!(dir.exists(), "a directory it could not remove is not gone");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#2420`: the reaper retried `remove_dir` alone, which can never clear a cgroup that still
    /// holds a task (`rmdir` on a populated cgroup is always `EBUSY` — only the kill makes it
    /// removable). So a failed first `cgroup.kill` write meant ten seconds of retries that could
    /// not succeed and a process tree that outlived the cancelled call, with no word about it.
    #[test]
    fn the_reaper_re_issues_the_kill_it_needs_to_clear_a_populated_cgroup() {
        let _serial = REAPER_SERIAL.blocking_lock();
        let root = std::env::temp_dir().join(format!("eclipse-cgroup-reap-{}", std::process::id()));
        let dir = root.join("call-1");
        std::fs::create_dir_all(dir.join("task")).expect("a leaf that cannot be removed yet");
        let kill = dir.join("cgroup.kill");
        std::fs::write(&kill, "").unwrap();

        let reaper = std::thread::spawn({
            let dir = dir.clone();
            move || reap(&dir)
        });
        // The first round writes the kill before it ever sleeps, and the child keeps `remove_dir`
        // failing `EBUSY`-style — exactly the shape a surviving process tree has.
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(
            std::fs::read_to_string(&kill).unwrap_or_default(),
            "1",
            "the reaper has to re-issue cgroup.kill; retrying remove_dir alone cannot clear a \
             populated cgroup"
        );
        // Now let the leaf go the way the kernel does after a kill: empty it, and the next
        // `remove_dir` in the retry succeeds and the reaper returns.
        std::fs::remove_dir(dir.join("task")).unwrap();
        std::fs::remove_file(&kill).unwrap();
        reaper.join().expect("the reaper does not panic");
        assert!(!dir.exists(), "the reaper removed the leaf and stopped");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A leaf that cannot be cleared must not take the caller with it, and the inline fallback
    /// (`Builder::spawn` failing at the thread ceiling — the old code discarded that error with
    /// `let _ =`, so nothing retried at all) has to be a bounded, non-panicking retry.
    #[test]
    fn a_reaper_with_no_kill_file_and_no_way_to_remove_the_leaf_gives_up_quietly() {
        let _serial = REAPER_SERIAL.blocking_lock();
        let root = std::env::temp_dir().join(format!("eclipse-cgroup-keep-{}", std::process::id()));
        let dir = root.join("call-2");
        std::fs::create_dir_all(dir.join("task")).unwrap();
        // No `cgroup.kill` in the directory: the write fails ENOENT, which is the good case and
        // must not stop the loop or panic — the removal retry is what is left.
        let started = std::time::Instant::now();
        let reaper = std::thread::spawn({
            let dir = dir.clone();
            move || reap(&dir)
        });
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert!(dir.exists(), "a directory it could not remove is not gone");
        std::fs::remove_dir_all(&dir).unwrap();
        reaper.join().expect("a missing cgroup.kill is not fatal");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the reaper returned as soon as the leaf was gone"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
