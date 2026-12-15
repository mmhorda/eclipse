//! The `PATH` the person has, not the one the process was started with.
//!
//! Under a systemd user unit the process inherits
//! `PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin` — the systemd default — and nothing of
//! the person's own: `~/.local/bin`, `~/.cargo/bin`, `~/.npm-global/bin` are not on it. `PATH` is
//! on [`crate::childenv::KEPT`] and is inherited *from this process*, so every child Eclipse started
//! saw that narrower world. A live run on the reporting host asked `which node`, got nothing, and
//! told the person "no JS runtime on this box" while `node` sat in `~/.local/bin` — and then
//! shipped a page it could not check (#1109).
//!
//! The fix is here rather than in the unit file, deliberately: an `Environment=PATH=…` line
//! snapshots the installing shell's value and goes stale on the next toolchain, and it fixes one
//! surface while `cron run` under a timer stays blind in exactly the same way.
//!
//! One resolution per process, bounded, falling back to the inherited value on every failure. The
//! ask is made with no lock held (a spawn can wait out the whole timeout) and only an *answer* is
//! remembered (a timeout is not a fact about the shell). A login shell that blocks is a hang:
//! `fish` waits ten seconds for a device-attribute answer when it believes it is interactive, which
//! is why the invocation is `-lc` — login, not interactive — and why the wait is bounded.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long the login shell gets to answer. A few hundred milliseconds measured on both lab hosts
/// (bash 4 ms, fish 59 ms); long enough for a shell that reads a big rc file, short enough that a
/// shell waiting for a terminal cannot hold a tool call.
const TIMEOUT: Duration = Duration::from_secs(3);

/// The most of `env`'s answer that is read, in bytes.
///
/// `env` prints every exported variable, and on a host with a large environment that is a few
/// hundred kilobytes — well past any pipe buffer, which is why it is drained while the child runs.
/// It is not unbounded, though: the writer of the largest answer is the shell's own rc file, and a
/// read that only it can size is an allocation nobody chose (`#2097`). A megabyte is far more than
/// the 200 KiB the widest test host prints and far less than a runaway `yes` loop would take.
const MAX_ENV_BYTES: u64 = 1 << 20;

/// The command run *inside* the login shell, so the answer does not depend on that shell's own
/// quoting: in `fish`, `"$PATH"` is a space-joined list and `printf %s "$PATH"` would answer
/// something no `PATH` parser accepts. `env` prints the colon-joined variable it exported.
const QUERY: &str = "env";

/// How often a `spawn` that lost to `ETXTBSY` is retried, and how long apart.
///
/// A program somebody is writing cannot be executed — the kernel answers "Text file busy" rather
/// than waiting for the writer. Ten tries over 200 ms is far longer than any writer holds a shell
/// open in practice and short enough to cost a tool call nothing (#1454).
const BUSY_RETRIES: usize = 10;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(20);

/// Whether a failed `spawn` means "not right now" rather than "not a shell" (#1454).
///
/// `ETXTBSY` is the only errno retried: it is the one a concurrent writer produces, and the one
/// this ask used to report as a shell that gave no `PATH` — 107 µs of "output" that was never a
/// timeout at all.
fn momentarily_busy(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ETXTBSY)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// The last answer, keyed on the two things that decide it — the shell and the home — so a process
/// asks once, and a test that has just changed either gets an answer for the machine it built.
static CACHE: Mutex<Option<Keyed>> = Mutex::new(None);

struct Keyed {
    shell: OsString,
    home: Option<OsString>,
    /// Only an answer is ever stored. A `None` is not a fact about the shell — it is one ask that
    /// did not work out (a shell that waited on a terminal, a run before `~/.local/bin` existed) —
    /// and remembering it turned a transient failure into a permanent one.
    value: OsString,
}

/// The person's login `PATH`, asked of their own `$SHELL` once per process.
///
/// `None` when there is no `$SHELL` to ask or the shell did not answer usably; the caller falls
/// back to the inherited value, which is what it had before.
pub fn login_path() -> Option<OsString> {
    let shell = std::env::var_os("SHELL")?;
    login_path_for(&shell, std::env::var_os("HOME"))
}

/// The login `PATH` `shell` reports for `home`, asked once per process and remembered on success.
///
/// The ask happens with the cache lock *not* held. A cold resolve can spend up to [`TIMEOUT`] in a
/// subprocess spawn, and it used to do that holding a `std::sync::Mutex` every other thread that
/// builds a child also needs — `path_floor()` runs on a tokio worker for each tool call, so one
/// slow shell stalled all of them. Two callers arriving during the same ask both spawn, which is
/// bounded, idempotent and rare; making them wait on each other is neither.
fn login_path_for(shell: &OsStr, home: Option<OsString>) -> Option<OsString> {
    if let Some(value) = remembered(shell, home.as_deref()) {
        return Some(value);
    }
    let value = resolve_with(shell, TIMEOUT)?;
    remember(shell, home, &value);
    Some(value)
}

/// The answer already cached for exactly this shell and home, if there is one.
fn remembered(shell: &OsStr, home: Option<&OsStr>) -> Option<OsString> {
    let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let entry = cache.as_ref()?;
    (entry.shell.as_os_str() == shell && entry.home.as_deref() == home).then(|| entry.value.clone())
}

fn remember(shell: &OsStr, home: Option<OsString>, value: &OsString) {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *cache = Some(Keyed {
        shell: shell.to_os_string(),
        home,
        value: value.clone(),
    });
}

/// The `PATH` a child gets: the person's login `PATH`, widened by this process's own and
/// de-duplicated, in that order.
///
/// The inherited value is a *floor*, not the truth: a service may legitimately have been given a
/// directory the login shell does not have, and dropping it would trade one blind spot for another.
pub fn path_floor() -> Option<OsString> {
    floor_of(std::env::var_os("PATH"), login_path())
}

/// The floor with its fallback made explicit (#1148).
///
/// `merge` answers nothing in two cases — neither side held a directory, or one of them cannot be
/// written into a `PATH` — and its own comment has always said the inherited value is the safe
/// answer there. The caller used to discard that: with `clear_env()` already run, a `None` left the
/// child with **no `PATH` variable at all**, so every command was "not found" rather than "not on
/// the service PATH" — a rare trigger with a total failure.
fn floor_of(inherited: Option<OsString>, login: Option<OsString>) -> Option<OsString> {
    let fallback = inherited.clone();
    merge(inherited, login).or(fallback)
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
    // `#1454`: a shell being rewritten under this fork is not a shell that has no `PATH`. The ask
    // is repeated while the kernel says the program is busy, and every other errno is the answer.
    let mut busy = 0;
    let mut child = loop {
        match Command::new(shell)
            .arg("-lc")
            .arg(QUERY)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => break child,
            Err(error) if momentarily_busy(&error) && busy < BUSY_RETRIES => {
                busy += 1;
                std::thread::sleep(BUSY_RETRY_DELAY);
            }
            Err(_) => return None,
        }
    };
    // Drain as it arrives. Reading *after* the child exits deadlocks the moment its output is
    // larger than the pipe buffer: `env` on a runner with a big environment blocks on write, never
    // exits, and the ask ends at the deadline with the answer sitting in the pipe (CI measured the
    // whole three seconds and a backgrounded command looked like it held the composer).
    //
    // `#2097`: bytes, not a `String`, and bounded. `env` prints whatever the person exported, and
    // one variable that is not UTF-8 used to fail `read_to_string` and throw the whole answer away
    // — the `PATH` in it included, so every child fell back to the service `PATH`. The cap is the
    // other half: the only thing that can size this read is the shell's own rc file.
    let pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = pipe.take(MAX_ENV_BYTES).read_to_end(&mut out);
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

/// The `PATH` entry out of `env`'s output.
///
/// The **last** one wins, not the first: the shell runs the person's rc files before it runs `env`,
/// so anything they print beginning `PATH=` lands earlier in the output and shadowed the real
/// answer. Nothing is trimmed either — a directory may legitimately hold a space. `env -0`'s
/// NUL-separated form is read the same way, so a future change of [`QUERY`] cannot break the parse.
///
/// `#2097`: the answer is read as bytes, because `env` holds whatever the person exported and one
/// variable that is not UTF-8 is not a reason to lose the `PATH` beside it. Only the value is
/// decoded — lossily, since an `OsString` is what the caller wants and a `PATH` has no other
/// spelling here.
fn parse_env(out: &[u8]) -> Option<OsString> {
    let separator = if out.contains(&0) { 0 } else { b'\n' };
    let value = out
        .split(|byte| *byte == separator)
        .filter_map(|entry| entry.strip_prefix(&b"PATH="[..]))
        .next_back()?;
    if value.is_empty() {
        return None;
    }
    Some(OsString::from(String::from_utf8_lossy(value).into_owned()))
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

/// Wait for `path` to appear, up to `within` — the test seam for "the ask is in flight".
#[cfg(test)]
fn wait_for(path: &std::path::Path, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    path.exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in `$SHELL`: `body` is what it runs for `-lc env`.
    ///
    /// Installed by `rename`, never written at the exec path. `fs::write` on a path another thread
    /// is `execve`-ing fails `ETXTBSY`, and between the create and the `chmod` the path is a file
    /// no `spawn` can run — both reach `resolve_with` as `spawn().ok()?` and are reported as a
    /// shell that answered no `PATH`, which is the flake in #1454.
    fn fake_shell(dir: &std::path::Path, body: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = dir.join("fake-shell");
        let scratch = dir.join(format!(
            "fake-shell.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&scratch, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(&scratch, &path).unwrap();
        path
    }

    /// The answer survives the fixture being rebuilt underneath it (#1454).
    ///
    /// Two arms of one race, both of which reach `resolve_with` as `spawn().ok()?` — a shell that
    /// answered no `PATH`:
    ///
    /// - `fake_shell` used to write the script *at* the exec path and `chmod` it afterwards, so the
    ///   path spent the whole write non-executable and part of it without a shebang, `fs::write`
    ///   lost to `ETXTBSY` when a spawn was already executing it, and a `spawn` in that window got
    ///   `EACCES`/`ENOEXEC`/`ETXTBSY`.
    /// - Even after the install became a `rename` — which removes every partial-file arm and the
    ///   installer's own `ETXTBSY` — a spawn still loses to `ETXTBSY` about once in 400 while the
    ///   path's inode is replaced under it. Measured, not assumed: that is why the resolver retries
    ///   it rather than the fixture being expected to make it impossible.
    #[test]
    fn an_answer_survives_the_fixture_being_rebuilt_under_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let shell = fake_shell(dir.path(), "echo PATH=/a:/b");
        let stop = Arc::new(AtomicBool::new(false));
        // As many installers as a cargo run has test threads writing fixtures at once.
        let installers: Vec<_> = (0..6)
            .map(|_| {
                let at = dir.path().to_path_buf();
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        fake_shell(&at, "echo PATH=/a:/b");
                    }
                })
            })
            .collect();

        let mut lost = 0;
        for _ in 0..500 {
            if resolve_with(shell.as_os_str(), Duration::from_secs(3)).as_deref()
                != Some(std::ffi::OsStr::new("/a:/b"))
            {
                lost += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        for installer in installers {
            installer.join().unwrap();
        }
        assert_eq!(
            lost, 0,
            "{lost} of 500 asks lost the PATH while the fixture was being reinstalled"
        );
    }

    /// A shell somebody is writing is waited for, not reported as missing (#1454).
    ///
    /// Holding the script open for writing is exactly what a fixture install in a sibling thread
    /// does, and `execve` refuses a program that has a writer — `ETXTBSY`, at once. The ask used to
    /// collapse that into "this shell gave no `PATH`" within 107 µs, which is the failure message
    /// the flaky test was reading as a timeout. It now waits the writer out.
    #[test]
    fn a_shell_held_open_for_writing_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let shell = fake_shell(dir.path(), "echo PATH=/held/bin:/usr/bin");
        let held = std::fs::OpenOptions::new()
            .write(true)
            .open(&shell)
            .unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        let asked = resolve_with(shell.as_os_str(), Duration::from_secs(3));
        writer.join().unwrap();
        assert_eq!(
            asked.as_deref().map(|p| p.to_string_lossy().to_string()),
            Some("/held/bin:/usr/bin".to_string()),
            "a shell held open for writing is not a shell that gave no PATH"
        );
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
        // ~200 KiB of filler, then the line that matters: well past any pipe buffer. The filler is
        // a literal run of zeros because the `$(printf …)` this used to call forks a subshell per
        // line — 2000 of them, measured at 1.0–1.4 s on an idle 32-core box, against the 2 s this
        // test allows itself. The bound therefore failed under any load while the concurrent reader
        // it is actually about was working perfectly (#1454).
        let pad = "0".repeat(100);
        let shell = fake_shell(
            dir.path(),
            &format!(
                "i=0; while [ $i -lt 2000 ]; do echo \"PAD_$i={pad}\"; i=$((i+1)); done; \
                 echo PATH=/big/env/bin:/usr/bin"
            ),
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

    /// `#1149`: the spawn used to happen under a held `std::sync::Mutex`. `path_floor()` runs on
    /// the thread that builds every child, so one cold resolve stalled each of those threads for up
    /// to three seconds and every other caller queued behind the same lock. The ask is made with
    /// the lock free, which this test reads directly while the shell is provably still running.
    #[test]
    fn asking_the_login_shell_does_not_hold_the_cache_lock() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("asking");
        let shell = fake_shell(
            dir.path(),
            &format!(
                ": > {}\nsleep 2\necho PATH=/late/bin:/usr/bin",
                started.display()
            ),
        );
        let asked_in_thread = shell.clone();
        let asking = std::thread::spawn(move || login_path_for(asked_in_thread.as_os_str(), None));
        assert!(
            wait_for(&started, Duration::from_secs(5)),
            "the fake shell never ran, so nothing was proved"
        );
        // A transient hold from another test's cache read is not the finding; a two-second one is.
        // The window is a fraction of the shell's own sleep, so this does not race a loaded box.
        let window = Instant::now() + Duration::from_millis(300);
        let mut free = CACHE.try_lock().is_ok();
        while !free && Instant::now() < window {
            std::thread::sleep(Duration::from_millis(5));
            free = CACHE.try_lock().is_ok();
        }
        assert!(
            free,
            "the cache lock is held while the login shell is asked: every child builder waits"
        );
        assert_eq!(
            asking
                .join()
                .unwrap()
                .map(|p| p.to_string_lossy().to_string()),
            Some("/late/bin:/usr/bin".into())
        );
    }

    /// `#1149`: the `Option` was stored unconditionally, so one timeout — or one ask made before
    /// `~/.local/bin` existed — disabled the widening for the life of the process. Only an answer
    /// is remembered now, so the next ask tries again.
    #[test]
    fn a_failure_is_not_cached_so_the_next_ask_tries_again() {
        let dir = tempfile::tempdir().unwrap();
        let shell = fake_shell(dir.path(), "exit 7");
        assert_eq!(login_path_for(shell.as_os_str(), None), None);
        let cached = {
            let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .as_ref()
                .map(|entry| entry.shell.as_os_str() == shell.as_os_str() && entry.home.is_none())
                .unwrap_or(false)
        };
        assert!(!cached, "a failed ask was written to the cache");
        // Same shell, same cache key, and now it answers: the failure was not a fact.
        std::fs::write(&shell, "#!/bin/sh\necho PATH=/second/try/bin\n").unwrap();
        assert_eq!(
            login_path_for(shell.as_os_str(), None).map(|p| p.to_string_lossy().to_string()),
            Some("/second/try/bin".into()),
            "a failure is not a cached answer"
        );
    }

    /// `#1149`: the person's rc files run before `env`, so a line they print beginning `PATH=`
    /// arrived first and shadowed the real answer. And a directory may hold a space, so the value
    /// is not trimmed.
    #[test]
    fn the_last_path_line_is_the_one_the_shell_exported() {
        let out = b"PATH=/shadowed/by/rc\nEDITOR=vi\nPATH=/opt/my dir/bin:/usr/bin\n";
        assert_eq!(
            parse_env(out).map(|p| p.to_string_lossy().to_string()),
            Some("/opt/my dir/bin:/usr/bin".into())
        );
        // The NUL-separated form `env -0` would answer, read the same way.
        assert_eq!(
            parse_env(b"PATH=/shadowed\0FOO=1\0PATH=/real/bin\0")
                .map(|p| p.to_string_lossy().to_string()),
            Some("/real/bin".into())
        );
        assert_eq!(
            parse_env(b"PATH=\n"),
            None,
            "an empty value is not an answer"
        );
    }

    /// `#2097`: `env` answers bytes — whatever the person exported — and one variable that is not
    /// UTF-8 used to fail the read and discard the whole answer, `PATH` and all, so every child
    /// fell back to the service `PATH`. Asserted both on the parse and through a real shell.
    #[test]
    fn a_non_utf8_variable_does_not_discard_the_path() {
        assert_eq!(
            parse_env(b"JUNK=\xff\xfe\nPATH=/opt/bin:/usr/bin\n")
                .map(|p| p.to_string_lossy().to_string()),
            Some("/opt/bin:/usr/bin".into()),
            "a variable beside the PATH decided the PATH"
        );
        let dir = tempfile::tempdir().unwrap();
        let shell = fake_shell(
            dir.path(),
            "printf 'JUNK=\\377\\376\\nPATH=/odd/env/bin:/usr/bin\\n'",
        );
        assert_eq!(
            resolve_with(shell.as_os_str(), Duration::from_secs(3))
                .as_deref()
                .map(|p| p.to_string_lossy().to_string()),
            Some("/odd/env/bin:/usr/bin".into()),
            "a non-UTF-8 variable threw away the login PATH"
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
