//! The `PATH` the person has, not the one the process was started with.
//!
//! Under a systemd user unit the process inherits
//! `PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin` — the systemd default — and nothing of
//! the person's own: `~/.local/bin`, `~/.cargo/bin`, `~/.npm-global/bin` are not on it. `PATH` is
//! on [`crate::childenv::KEPT`] and is inherited *from this process*, so every child Eclipse starts
//! saw that narrower world. A live run on the reporting host asked `which node`, got nothing, and
//! told the person "no JS runtime on this box" while `node` sat in `~/.local/bin` — and then
//! shipped a page it could not check (#1109).
//!
//! The fix is here rather than in the unit file, deliberately: an `Environment=PATH=…` line
//! snapshots the installing shell's value and goes stale on the next toolchain, and it fixes one
//! surface while `cron run` under a timer stays blind in exactly the same way.
//!
//! One resolution per process, bounded, falling back to the inherited value on every failure. A
//! login shell that blocks is a hang: `fish` waits ten seconds for a device-attribute answer when
//! it believes it is interactive, which is why the invocation is `-lc` — login, not interactive —
//! and why the wait is bounded.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long the login shell gets to answer. A few hundred milliseconds measured on both lab hosts
/// (bash 4 ms, fish 59 ms); long enough for a shell that reads a big rc file, short enough that a
/// shell waiting for a terminal cannot hold a tool call.
const TIMEOUT: Duration = Duration::from_secs(3);

/// The command run *inside* the login shell, so the answer does not depend on that shell's own
/// quoting: in `fish`, `"$PATH"` is a space-joined list and `printf %s "$PATH"` would answer
/// something no `PATH` parser accepts. `env` prints the colon-joined variable it exported.
const QUERY: &str = "env";

/// The last answer, keyed on the two things that decide it — the shell and the home — so a process
/// asks once, and a test that has just changed either gets an answer for the machine it built.
static CACHE: Mutex<Option<Keyed>> = Mutex::new(None);

struct Keyed {
    shell: OsString,
    home: Option<OsString>,
    value: Option<OsString>,
}

/// The person's login `PATH`, asked of their own `$SHELL` once per process.
///
/// `None` when there is no `$SHELL` to ask or the shell did not answer usably; the caller falls
/// back to the inherited value, which is what it had before.
pub fn login_path() -> Option<OsString> {
    let shell = std::env::var_os("SHELL")?;
    let home = std::env::var_os("HOME");
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = cache.as_ref() {
        if entry.shell == shell && entry.home == home {
            return entry.value.clone();
        }
    }
    let value = resolve_with(&shell, TIMEOUT);
    *cache = Some(Keyed {
        shell,
        home,
        value: value.clone(),
    });
    value
}

/// The `PATH` a child gets: the person's login `PATH`, widened by this process's own and
/// de-duplicated, in that order.
///
/// The inherited value is a *floor*, not the truth: a service may legitimately have been given a
/// directory the login shell does not have, and dropping it would trade one blind spot for another.
pub fn path_floor() -> Option<OsString> {
    merge(std::env::var_os("PATH"), login_path())
}

/// Login first (so the person's own directories win), then anything the inherited value adds.
fn merge(inherited: Option<OsString>, login: Option<OsString>) -> Option<OsString> {
    let mut parts: Vec<PathBuf> = Vec::new();
    for source in [login, inherited] {
        for part in std::env::split_paths(&source.unwrap_or_default()) {
            if !part.as_os_str().is_empty() && !parts.contains(&part) {
                parts.push(part);
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    // A directory holding a `:` cannot be written into a `PATH`; the inherited value is still the
    // safe answer there, which is what `join_paths` refusing leaves the caller with.
    std::env::join_paths(parts).ok()
}

/// Ask `shell` for its `PATH`, bounded by `timeout`.
fn resolve_with(shell: &OsStr, timeout: Duration) -> Option<OsString> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(shell)
        .arg("-lc")
        .arg(QUERY)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drain as it arrives. Reading *after* the child exits deadlocks the moment its output is
    // larger than the pipe buffer: `env` on a runner with a big environment blocks on write, never
    // exits, and the ask ends at the deadline with the answer sitting in the pipe (CI measured the
    // whole three seconds and a backgrounded command looked like it held the composer).
    let mut pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = pipe.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().unwrap_or_default();
                if !status.success() {
                    return None;
                }
                return parse_env(&out);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // A shell that is waiting for a terminal will not answer; stop it rather than
                    // leave a process behind for the rest of the run. The reader is *not* joined: a
                    // shell killed mid-run can leave a grandchild holding the write end, and
                    // waiting for that would put the hang straight back into the deadline. The
                    // thread ends when the pipe finally closes.
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(reader);
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(reader);
                return None;
            }
        }
    }
}

/// The `PATH=` line out of `env`'s output.
fn parse_env(out: &str) -> Option<OsString> {
    let value = out.lines().find_map(|line| line.strip_prefix("PATH="))?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    Some(OsString::from(value))
}

/// `#1109`: warn when the `PATH` a child would get omits a directory that exists and holds
/// programs — `~/.local/bin` above all.
///
/// `Warn`, not `Problem`: a service legitimately runs without one, and this is an audit surface
/// rather than a load-time gate.
pub fn doctor_row(found: &mut Vec<crate::doctor::Finding>) {
    use crate::doctor::{Finding, Level};
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    let floor = path_floor().unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&floor).collect();
    let mut missing: Vec<String> = Vec::new();
    for name in [".local/bin", ".cargo/bin", ".npm-global/bin", "bin"] {
        let dir = home.join(name);
        if dirs.contains(&dir) || !dir.is_dir() {
            continue;
        }
        let programs = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_type().map(|t| t.is_file()).unwrap_or(false))
                    .count()
            })
            .unwrap_or(0);
        if programs > 0 {
            missing.push(format!("{} ({programs} file(s))", dir.display()));
        }
    }
    if missing.is_empty() {
        return;
    }
    found.push(
        Finding::new(
            Level::Warn,
            "shell",
            format!(
                "PATH does not reach {}: a program there reads as missing to an agent's `shell`, \
                 `script` and `execute_code`",
                missing.join(", ")
            ),
        )
        .fix(
            "eclipse asks $SHELL for the login PATH once, so check that $SHELL resolves (and that \
             the unit can spawn it); `eclipse doctor` run from a login shell shows the widened one",
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in `$SHELL`: `body` is what it runs for `-lc env`.
    fn fake_shell(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("fake-shell");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn a_login_shell_that_answers_gives_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let shell = fake_shell(dir.path(), "echo PATH=/opt/fixture/bin:/usr/bin");
        let asked = resolve_with(shell.as_os_str(), Duration::from_secs(3));
        assert_eq!(
            asked.as_deref().map(|p| p.to_string_lossy().to_string()),
            Some("/opt/fixture/bin:/usr/bin".to_string())
        );
    }

    /// The trap this bound exists for: a shell that never answers must not hold a tool call.
    #[test]
    fn a_login_shell_that_hangs_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let shell = fake_shell(dir.path(), "sleep 10");
        let started = Instant::now();
        assert_eq!(
            resolve_with(shell.as_os_str(), Duration::from_millis(250)),
            None
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the ask must return, not wait for the shell: {:?}",
            started.elapsed()
        );
    }

    /// CI's failure, in one test: an answer bigger than a pipe buffer must still be read. Before
    /// the reader thread this waited out the whole timeout and returned `None`, so every tool call
    /// on a host with a large environment paid three seconds and got the inherited PATH anyway.
    #[test]
    fn a_shell_whose_answer_fills_the_pipe_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        // ~200 KiB of filler, then the line that matters: well past any pipe buffer.
        let shell = fake_shell(
            dir.path(),
            "i=0; while [ $i -lt 2000 ]; do echo \"PAD_$i=$(printf '%0100d' 0)\"; \
             i=$((i+1)); done; echo PATH=/big/env/bin:/usr/bin",
        );
        let started = Instant::now();
        let asked = resolve_with(shell.as_os_str(), Duration::from_secs(3));
        let took = started.elapsed();
        assert_eq!(
            asked.as_deref().map(|p| p.to_string_lossy().to_string()),
            Some("/big/env/bin:/usr/bin".to_string()),
            "the PATH came after {took:?} of output"
        );
        assert!(
            took < Duration::from_secs(2),
            "a large answer is read, not timed out on: {took:?}"
        );
    }

    #[test]
    fn a_login_shell_that_fails_yields_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let shell = fake_shell(dir.path(), "exit 7");
        assert_eq!(
            resolve_with(shell.as_os_str(), Duration::from_secs(3)),
            None
        );
        let quiet = fake_shell(dir.path(), "exit 0");
        assert_eq!(
            resolve_with(quiet.as_os_str(), Duration::from_secs(3)),
            None,
            "a shell that prints no PATH is not an answer"
        );
    }

    /// The login value is the base and the inherited one is the floor: nothing the process had is
    /// lost, and a directory held by both appears once.
    #[test]
    fn the_login_path_widens_the_inherited_one_without_reordering() {
        let merged = merge(
            Some(OsString::from("/usr/bin:/opt/service/bin:/bin")),
            Some(OsString::from("/home/you/.local/bin:/usr/bin:/bin")),
        )
        .expect("a PATH");
        assert_eq!(
            merged.to_string_lossy(),
            "/home/you/.local/bin:/usr/bin:/bin:/opt/service/bin"
        );
    }

    #[test]
    fn one_side_being_absent_is_not_a_failure() {
        assert_eq!(
            merge(Some(OsString::from("/usr/bin")), None).map(|p| p.to_string_lossy().to_string()),
            Some("/usr/bin".into())
        );
        assert_eq!(
            merge(None, Some(OsString::from("/home/you/.local/bin")))
                .map(|p| p.to_string_lossy().to_string()),
            Some("/home/you/.local/bin".into())
        );
        assert_eq!(merge(None, None), None);
    }

    /// The floor is never narrower than what this process already had — that is the regression to
    /// avoid, and it does not depend on what the login shell says.
    #[test]
    fn the_floor_never_drops_a_directory_the_process_had() {
        let Some(floor) = path_floor() else { return };
        let floor: Vec<PathBuf> = std::env::split_paths(&floor).collect();
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            assert!(
                floor.contains(&dir),
                "{} was dropped from the child PATH: {floor:?}",
                dir.display()
            );
        }
    }
}
