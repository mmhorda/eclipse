//! `!command` on the composer: a shell command run for the person at the keyboard.
//!
//! The point is what does *not* happen. A line beginning with `!` never becomes a user message, so
//! there is no assistant reply to it, no tool result, and nothing written to the session store:
//! `!git status` costs no tokens, cannot break role alternation, and cannot invalidate a prompt
//! cache. It is a convenience at the prompt, not a turn.
//!
//! Three rules are load-bearing:
//!
//! - **Only a leading bang.** `fix the bug!` is a prompt and reaches the agent untouched; a
//!   trailing bang is prose. `!!` is one literal `!`, which is the shell's own history expansion
//!   and the reason anyone types it.
//! - **Only where there is a keyboard.** [`refusal`] is checked by the two interactive surfaces,
//!   and `eclipse run` calls it too: a `!`-line from a caller is refused rather than forwarded, so
//!   "run what the caller typed" never becomes remote execution with a friendlier name. Cron and
//!   the gateway never call this module; a `!`-line there is text for the model.
//! - **Not the model's allowlist.** `[tools] shell_allowlist` constrains what the *model* may run;
//!   the human at the prompt is not the model, and a `!` command is not filtered by it. What does
//!   apply is everything that protects the machine: [`risk::danger`] refuses the commands that
//!   cannot be undone, `[tools] shell_isolate` wraps the run when bubblewrap is present, and the
//!   environment is rebuilt rather than inherited, so no provider key reaches a command typed at
//!   the prompt.

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eclipse_core::risk;
use eclipse_core::sandbox::Sandbox;
use tokio::io::AsyncReadExt;

/// How long a `!` command may run before it is killed. This is interactive convenience, not a job
/// runner: anything that legitimately takes longer belongs in a terminal of its own, and a composer
/// that can be wedged by `!sleep 999` is a composer that cannot be trusted with the next keystroke.
pub const CEILING: Duration = Duration::from_secs(120);

/// How much output is kept. A command that prints a hundred thousand lines is not more useful than
/// the first sixty-four kilobytes of it, and the transcript is not the place to find out.
const KEPT: usize = 64 * 1024;

/// The longest prefix of `s` that fits `room` bytes and ends on a character boundary.
///
/// `KEPT` is a byte count and `String::from_utf8_lossy` can *widen* what it decodes: a read that
/// stops inside a multi-byte character becomes a three-byte `U+FFFD`, so text capped at `KEPT`
/// bytes before the decode could be pushed to `KEPT + 2` (`#2067`). The cap has to be applied
/// again, on a boundary, to the string that is actually kept.
fn on_a_char_boundary(s: &str, room: usize) -> &str {
    if s.len() <= room {
        return s;
    }
    let mut cut = room;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

/// Where a line was typed, because that decides whether `!` means anything.
///
/// **There is deliberately no `Web`.** The dashboard decided this in `#283`, and the decision is in
/// the code twice: this enum has no variant for it, and `eclipse-web`'s `verb::bang_refusal` answers
/// a `!` line with a refusal instead of forwarding it. The reason a browser is not a keyboard here
/// is not squeamishness about shells — it is that a bang is a promise that somebody is typing *and
/// watching* what it prints, and the dashboard is one token, one machine, and whoever holds it. A
/// `Web` variant is the change that decision forbids; if it is ever wanted, the issue says what has
/// to come first (a `[web] bang` key off by default, the key named on the startup line, the run
/// isolated and cancellable) before anyone writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The full-screen interface.
    Tui,
    /// The plain line-based REPL.
    Repl,
    /// `eclipse run`: one prompt, no human following along.
    Run,
    /// A cron job: a stored prompt, running with nobody watching.
    Cron,
}

impl Surface {
    /// True where a person is typing and watching.
    pub fn keyboard(self) -> bool {
        matches!(self, Surface::Tui | Surface::Repl)
    }
}

/// Why a bang line is not run here, in the words the caller prints. `None` means it may run.
pub fn refusal(surface: Surface) -> Option<&'static str> {
    if surface.keyboard() {
        return None;
    }
    Some(
        "`!command` runs a shell command for the person at the keyboard, and this session has \
         nobody at one — the line was not run. Send it to the model as a prompt, or run it in a \
         terminal.",
    )
}

/// A line that is a command for the shell rather than for the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bang {
    /// What to hand to `sh -c`, with the leading bang and any padding removed.
    pub script: String,
}

/// One typed line, classified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line<'a> {
    Bang(Bang),
    /// Anything else, borrowed rather than copied: the overwhelmingly common case.
    Prompt(&'a str),
}

/// Classify a line. A leading `!` (after any indentation) makes it a command; nothing else does.
pub fn parse(line: &str) -> Line<'_> {
    let trimmed = line.trim_start();
    let Some(rest) = trimmed.strip_prefix('!') else {
        return Line::Prompt(line);
    };
    // `!!` is a literal `!`: strip one bang and leave the other for the shell, which is what the
    // person typing `!!` meant. `!!ls` therefore runs `!ls`.
    let script = match rest.strip_prefix('!') {
        Some(after) => format!("!{after}"),
        None => rest.to_string(),
    };
    Line::Bang(Bang {
        script: script.trim().to_string(),
    })
}

/// How a bang command ended.
#[derive(Debug, Clone, Default)]
pub struct Ran {
    /// What it printed, stdout and stderr in the order they arrived, capped at [`KEPT`].
    pub output: String,
    /// The exit status; `None` when it was killed at the ceiling or never started.
    pub code: Option<i32>,
    /// It was still running at the ceiling and was killed.
    pub timed_out: bool,
    /// More was printed than was kept: the tail is missing, and the transcript says so.
    pub truncated: bool,
    /// It was not run, and why. Mutually exclusive with the fields above.
    pub refused: Option<String>,
}

impl Ran {
    /// The one line the transcript ends with: how it ended, and whether the output was cut.
    pub fn summary(&self) -> String {
        if let Some(why) = &self.refused {
            return format!("! not run: {why}");
        }
        if self.timed_out {
            return format!(
                "! killed after {}s — a bang command is for interactive use, not for jobs",
                CEILING.as_secs()
            );
        }
        let mut said = match self.code {
            Some(0) => "! exit 0".to_string(),
            Some(code) => format!("! exit {code}"),
            None => "! ended without an exit status".to_string(),
        };
        if self.truncated {
            said.push_str(" (output truncated at 64 KiB)");
        }
        said
    }
}

/// Run a bang command in `cwd`, under the sandbox and outside the model's allowances.
pub async fn run(script: &str, cwd: &Path, sandbox: &Sandbox) -> Ran {
    run_within(script, cwd, sandbox, CEILING).await
}

/// [`run`] with an explicit ceiling, so a test need not wait two minutes to prove one is enforced.
pub async fn run_within(script: &str, cwd: &Path, sandbox: &Sandbox, ceiling: Duration) -> Ran {
    if script.is_empty() {
        return Ran {
            refused: Some("usage: !command — everything after the bang goes to `sh -c`".into()),
            ..Ran::default()
        };
    }
    // The human typed it, so a confirmation prompt would be the interface arguing with its own
    // user. What cannot be undone is refused outright instead, with the reason: `!` is meant for
    // looking, and `!rm -rf /` is never something to discover afterwards.
    if let Some(why) = risk::danger(script) {
        return Ran {
            refused: Some(format!(
                "that {why}. Run it in your own shell if that is what you meant"
            )),
            ..Ran::default()
        };
    }

    let program = std::ffi::OsStr::new("sh");
    let args = [OsString::from("-c"), OsString::from(script)];
    let plan = match sandbox.plan(program, &args, cwd) {
        Ok(plan) => plan,
        Err(why) => {
            return Ran {
                refused: Some(why.to_string()),
                ..Ran::default()
            }
        }
    };

    let mut cmd = tokio::process::Command::new(&plan.program);
    cmd.args(&plan.args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Rebuilt, not inherited: a provider key in the environment is for the agent to use, not
    // for a command the person typed to read back. One list for every child (#842).
    eclipse_core::childenv::scrub(&mut cmd);
    // `PWD` names the directory the shell is in, so it is set from the one the command runs in.
    cmd.env("PWD", cwd);
    // `#583`: its own process group, so the ceiling can stop the command *and the children it
    // started*. `sh -c "sleep 30"` may fork rather than exec; killing `sh` alone left `sleep`
    // holding the write end of the pipe, and the readers then waited the full thirty seconds.
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    let mut cgroup = match sandbox.enter_cgroup() {
        eclipse_core::sandbox::CgroupAttachment::Active(cg) => {
            cg.attach(&mut cmd);
            Some(cg)
        }
        _ => None,
    };
    let mut child = match cmd.spawn() {
        Ok(child) => {
            if let Some(cg) = &mut cgroup {
                cg.after_spawn();
            }
            child
        }
        Err(why) => {
            return Ran {
                refused: Some(format!("could not start `sh`: {why}")),
                ..Ran::default()
            }
        }
    };

    // One buffer for both pipes, appended under a lock: interleaving is the point of a merged
    // stream, and two buffers read one after the other would put every error after every line.
    let seen = Arc::new(Mutex::new(String::new()));
    let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for pipe in [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let seen = Arc::clone(&seen);
        let cut = Arc::clone(&cut);
        readers.push(tokio::spawn(async move {
            let mut pipe = pipe;
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let Ok(mut text) = seen.lock() else { break };
                        let room = KEPT.saturating_sub(text.len());
                        if room == 0 {
                            // Still drained, never kept: a full pipe would block the command.
                            cut.store(true, std::sync::atomic::Ordering::Relaxed);
                            continue;
                        }
                        let take = n.min(room);
                        if take < n {
                            cut.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        // Lossy, because a command may print anything and the transcript is text.
                        // A read can stop inside a multi-byte character, and the replacement for
                        // that fragment is three bytes wide, so the decoded string can be longer
                        // than the room it was cut for: keep the longest boundary-aligned prefix
                        // that still fits (`#2067`).
                        let lossy = String::from_utf8_lossy(&buf[..take]);
                        let keep = on_a_char_boundary(&lossy, room);
                        if keep.len() < lossy.len() {
                            cut.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        text.push_str(keep);
                    }
                }
            }
        }));
    }

    let leader = child.id();
    let ended = tokio::time::timeout(ceiling, child.wait()).await;
    // `#583` / `#242`: stop it, *then* drain. With a cgroup, `cgroup.kill` stops every child on
    // exit or timeout (including any double-forked daemon reparented to init).
    let timed_out = if ended.is_err() {
        if let Some(mut cg) = cgroup.take() {
            cg.kill_now();
            let _ = child.wait().await;
            cg.wait_empty_and_remove_async().await;
        } else {
            stop(&mut child).await;
        }
        true
    } else {
        if let Some(mut cg) = cgroup.take() {
            cg.kill_and_remove_async().await;
        } else {
            // `#785`: `sh` exiting is not the pipes closing. `!sleep 999 &` leaves the grandchild
            // holding the inherited stdout, so `sh` returns at once and the readers wait for an
            // EOF that arrives when the *background* process ends — the composer froze for as
            // long as the command the user deliberately backgrounded. Nothing of the group is
            // ours to keep once `sh` has returned, so stop it and let the readers see the close.
            if let Some(pid) = leader {
                kill_group(pid);
            }
        }
        false
    };
    // Belt and braces: even a reader whose pipe is somehow still open must not hold the pane.
    //
    // One deadline for the set (`#1134`). `DRAIN_GRACE` is what the *person* waits, so spent per
    // reader it is two waits on any command that writes both streams: the loop below is a `for`,
    // and a broken drain therefore froze the composer for twice the window the constant names. A
    // reader gets whatever is left of the window, and the last one may get nothing — which is the
    // honest answer, because the pane is already late.
    let deadline = tokio::time::Instant::now() + DRAIN_GRACE;
    for reader in readers {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let _ = tokio::time::timeout(left, reader).await;
    }
    let output = seen.lock().map(|t| t.clone()).unwrap_or_default();
    let truncated = cut.load(std::sync::atomic::Ordering::Relaxed);

    match ended {
        Ok(Ok(status)) => Ran {
            output: trim_trailing(&output),
            code: status.code(),
            truncated,
            ..Ran::default()
        },
        Ok(Err(why)) => Ran {
            output: trim_trailing(&output),
            truncated,
            refused: Some(format!("`sh` could not be waited on: {why}")),
            ..Ran::default()
        },
        Err(_) => {
            // Already killed and reaped above, before the pipes were drained.
            debug_assert!(timed_out);
            Ran {
                output: trim_trailing(&output),
                timed_out: true,
                truncated,
                ..Ran::default()
            }
        }
    }
}

/// Kill the process group a finished command left behind (`#785`).
///
/// The leader is already reaped by the time this runs, so `child.id()` is gone and `stop()` would
/// find nothing to signal — the group is named by the pid the spawn handed us.
fn kill_group(pid: u32) {
    #[cfg(unix)]
    unsafe {
        // SAFETY: a negative pid names a process *group*, and this is the group the child led
        // (`process_group(0)` at the spawn). Nothing else of ours is in it.
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// How long the readers may take, together, to see EOF after the command's group has been
/// stopped. A pipe held open by something outside the group is not worth freezing the pane for,
/// and the window is shared rather than granted per pipe (`#1134`).
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Stop the command and everything it started, then reap it (`#583`).
async fn stop(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: a negative pid names a process *group*, and this group is the one the child
        // leads (see `process_group(0)` at the spawn). Nothing else of ours is in it.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

fn trim_trailing(text: &str) -> String {
    text.trim_end_matches(['\n', '\r']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script_of(line: &str) -> Option<String> {
        match parse(line) {
            Line::Bang(b) => Some(b.script),
            Line::Prompt(_) => None,
        }
    }

    /// `#283`: the surfaces are a closed list, and the dashboard is not on it. This test exists so
    /// that adding a variant is a decision somebody typed rather than a variant that arrived —
    /// `Surface::Web` would make `keyboard()` true for a browser behind one shared token.
    #[test]
    fn only_the_two_surfaces_with_a_person_at_them_have_a_keyboard() {
        assert!(Surface::Tui.keyboard());
        assert!(Surface::Repl.keyboard());
        assert!(!Surface::Run.keyboard());
        assert!(!Surface::Cron.keyboard());
        assert!(refusal(Surface::Tui).is_none());
        assert!(refusal(Surface::Repl).is_none());
        // ...and the refusal a script meets names the shell and points somewhere it can be typed.
        let said = refusal(Surface::Run).unwrap();
        assert!(said.contains("nobody at one"), "{said}");
        assert!(said.contains("terminal"), "{said}");
    }

    #[test]
    fn a_leading_bang_is_a_command_and_a_trailing_one_is_prose() {
        assert_eq!(script_of("!ls"), Some("ls".into()));
        assert_eq!(script_of("!git status"), Some("git status".into()));
        // Padding after the bang is not part of the command.
        assert_eq!(script_of("!  ls -la"), Some("ls -la".into()));
        // Indented, still a command: leading space is not a decision.
        assert_eq!(script_of("   !pwd"), Some("pwd".into()));
        // A trailing bang is the person's own punctuation, and the model gets the whole line.
        assert_eq!(script_of("fix the bug!"), None);
        assert_eq!(script_of("what does `rm -rf /` do?"), None);
        assert_eq!(script_of(""), None);
        assert_eq!(script_of("/status"), None);
    }

    #[test]
    fn a_double_bang_is_one_literal_bang() {
        // `!!` is a history expansion, so the shell has to see one bang, not two.
        assert_eq!(script_of("!!"), Some("!".into()));
        assert_eq!(script_of("!!ls -la"), Some("!ls -la".into()));
        // Three is not a special case: strip one, leave `!!` to the shell.
        assert_eq!(script_of("!!!ls"), Some("!!ls".into()));
    }

    #[test]
    fn only_a_keyboard_surface_runs_one() {
        assert!(refusal(Surface::Tui).is_none());
        assert!(refusal(Surface::Repl).is_none());
        for surface in [Surface::Run, Surface::Cron] {
            let why = refusal(surface).expect("refused without a keyboard");
            assert!(why.contains("!command"), "{why}");
            assert!(why.contains("not run"), "{why}");
        }
    }

    #[test]
    fn an_empty_bang_says_how_to_use_it() {
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run(
            "",
            Path::new("/tmp"),
            &Sandbox::off(),
        ));
        let why = ran.refused.expect("refused");
        assert!(why.contains("usage: !command"), "{why}");
    }

    #[test]
    fn a_destructive_command_is_refused_rather_than_obeyed() {
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run(
            "rm -rf /",
            Path::new("/tmp"),
            &Sandbox::off(),
        ));
        let why = ran.refused.expect("refused");
        assert!(why.contains("deletes the filesystem"), "{why}");
        assert!(ran.output.is_empty(), "and nothing ran: {:?}", ran.output);
    }

    #[test]
    fn a_command_runs_and_reports_its_exit_code() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ran = rt.block_on(run("echo hi", Path::new("/tmp"), &Sandbox::off()));
        assert_eq!(ran.output, "hi");
        assert_eq!(ran.code, Some(0));
        assert_eq!(ran.summary(), "! exit 0");

        let failed = rt.block_on(run("exit 3", Path::new("/tmp"), &Sandbox::off()));
        assert_eq!(failed.code, Some(3));
        assert!(failed.summary().contains("exit 3"), "{}", failed.summary());
    }

    #[test]
    fn both_streams_come_out_of_the_same_pipe() {
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run(
            "echo out; echo err >&2",
            Path::new("/tmp"),
            &Sandbox::off(),
        ));
        assert!(ran.output.contains("out"), "{:?}", ran.output);
        assert!(ran.output.contains("err"), "{:?}", ran.output);
    }

    #[test]
    fn a_hanging_command_is_killed_at_the_ceiling() {
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run_within(
            "sleep 5",
            Path::new("/tmp"),
            &Sandbox::off(),
            Duration::from_millis(200),
        ));
        assert!(ran.timed_out, "killed rather than waited for");
        assert_eq!(ran.code, None);
        assert!(ran.summary().contains("killed"), "{}", ran.summary());
    }

    /// `#583`: the kill happens *before* the pipes are drained. The test above proved only that a
    /// command which ends by itself is reported as killed; this one outlives its ceiling by thirty
    /// seconds and measures how long the call actually took.
    #[test]
    fn a_command_that_outlives_its_ceiling_is_stopped_there() {
        let started = std::time::Instant::now();
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run_within(
            "sleep 30",
            Path::new("/tmp"),
            &Sandbox::off(),
            Duration::from_millis(200),
        ));
        assert!(ran.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a 200 ms ceiling took {:?}: the readers were awaited before the child was stopped",
            started.elapsed()
        );
    }

    /// `#785`: `!sleep 999 &` returns from `sh` at once but the grandchild keeps the inherited
    /// stdout open, and the drain had no ceiling — so the composer waited for the *background*
    /// process. Measured, because "it returns" is the whole point: five seconds of background sleep
    /// under a ten-second ceiling must come back in well under a second.
    #[test]
    fn a_backgrounded_command_does_not_hold_the_composer() {
        let started = std::time::Instant::now();
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run_within(
            "sleep 5 & echo started",
            Path::new("/tmp"),
            &Sandbox::off(),
            Duration::from_secs(10),
        ));
        let took = started.elapsed();
        // Three seconds, not two (#1134). The sleeper is five seconds and the ceiling is ten, so
        // three still fails a drain that waits for the background process outright — and two was
        // a bound measured against a one-window worst case on an idle machine, where a loaded CI
        // runner came back at 2.14 s. What this test owns is "did not wait for the sleeper", not
        // "this box scheduled a subshell inside 900 ms".
        assert!(
            took < Duration::from_secs(3),
            "`sleep 5 &` held the call for {took:?}: the drain waited for the background process"
        );
        assert!(
            !ran.timed_out,
            "the ceiling was not the thing that ended it"
        );
        assert!(ran.output.contains("started"), "{:?}", ran.output);
    }

    #[test]
    fn provider_keys_do_not_reach_a_command_typed_at_the_prompt() {
        // Set in this process, and expected to be absent in the child: the environment is rebuilt
        // from an allowlist rather than inherited.
        std::env::set_var("DEEPSEEK_API_KEY", "sk-should-not-travel");
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run(
            "echo \"key=${DEEPSEEK_API_KEY:-none}\"",
            Path::new("/tmp"),
            &Sandbox::off(),
        ));
        assert_eq!(ran.output, "key=none", "{:?}", ran.output);
        std::env::remove_var("DEEPSEEK_API_KEY");
    }

    #[test]
    fn it_runs_in_the_directory_it_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run(
            "pwd",
            dir.path(),
            &Sandbox::off(),
        ));
        assert_eq!(
            std::fs::canonicalize(&ran.output).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[test]
    fn output_stops_at_the_cap_and_says_so() {
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run(
            "yes eclipse | head -c 200000",
            Path::new("/tmp"),
            &Sandbox::off(),
        ));
        assert!(ran.output.len() <= KEPT, "{} bytes kept", ran.output.len());
        assert!(ran.truncated, "and it says so");
        assert!(ran.summary().contains("truncated"), "{}", ran.summary());
    }

    /// `#2067`: the cap was applied to the bytes *read* before the lossy decode, and a read that
    /// ends inside a multi-byte character decodes to a three-byte replacement — so a command whose
    /// output straddles `KEPT` could push the kept text two bytes past the cap it promises. ASCII
    /// alone (the test above) cannot see it. The kept string is cut on a character boundary now.
    #[test]
    fn a_character_split_at_the_cap_does_not_grow_the_kept_text() {
        let ran = tokio::runtime::Runtime::new().unwrap().block_on(run(
            // 65 535 bytes of `a`, then a two-byte character whose first byte lands on 65 536.
            "head -c 65535 /dev/zero | tr '\\0' a; printf '\\303\\251'",
            Path::new("/tmp"),
            &Sandbox::off(),
        ));
        assert!(
            ran.truncated,
            "the tail is missing, so it has to say so: len={} refused={:?}",
            ran.output.len(),
            ran.refused
        );
        assert!(
            ran.output.len() <= KEPT,
            "kept {} bytes, and the cap is {KEPT}",
            ran.output.len()
        );
    }
}
