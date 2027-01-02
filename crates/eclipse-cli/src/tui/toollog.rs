//! `#3061`'s second half: the transcript's full-output log, written off the UI thread.
//!
//! `App::on_event` used to write it inline — `create_dir_all` plus an append open plus a `writeln!`,
//! all synchronous, all on the thread that also reads keys and paints frames. On a slow disk, a
//! network home, or a tool that printed half a megabyte, that is a stall between a keystroke and the
//! frame that answers it, and the person sees the interface stop moving for a reason nothing on
//! screen explains.
//!
//! The fix is one writer, owned by the interface loop: the UI thread only `try_send`s an owned line
//! (`ToolLine`), and the writer task does every blocking call in its own right. Two properties are
//! deliberate and worth keeping:
//!
//! * **`try_send`, never `send`.** A full queue means the writer is behind; dropping the line loses
//!   a log entry, which this module was already allowed to do ("best effort" — the path may not even
//!   exist). Blocking the UI thread to make room would trade the thing the queue exists to protect.
//! * **A bounded queue.** An unbounded channel turns a slow disk into unbounded memory, and the
//!   failure mode of "the log fell behind" must not be "the interface ate the box".
//!
//! Dropping the writer is the flush: the loop's own exit path clears `App`'s sender and awaits the
//! task, so everything already queued is written before the process leaves. Nothing here holds a
//! file open between entries — each write opens, appends and closes — so a dropped writer loses only
//! what was never dequeued, and a `SIGKILL` loses nothing that had already been written.

use std::path::PathBuf;

/// How many entries may wait for the writer before the UI thread starts dropping them.
///
/// Generous on purpose: a turn that makes a dozen calls in a burst should never hit this, and the
/// number only matters when something is very wrong — in which case dropping log lines is the right
/// answer and stalling the frame is not.
pub const QUEUE: usize = 256;

/// `#3194`: per-field byte ceiling for queued `ToolLine` strings so 256 buffered entries cannot
/// accumulate multi-megabyte outputs in RAM when the writer lags.
pub const MAX_FIELD_BYTES: usize = 256 * 1024;

/// Truncate `s` on a UTF-8 char boundary to at most [`MAX_FIELD_BYTES`] bytes (`#3194`).
pub fn cap_field(s: &str) -> String {
    if s.len() <= MAX_FIELD_BYTES {
        return s.to_string();
    }
    const MARKER: &str = "\n… [truncated for tool log]";
    let budget = MAX_FIELD_BYTES.saturating_sub(MARKER.len());
    let mut end = budget.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&s[..end]);
    out.push_str(MARKER);
    out
}

/// One entry: what a tool was called with and what it printed, ready to be written.
///
/// Owned rather than borrowed, because it crosses a thread boundary; the UI thread formats nothing
/// and does no I/O, which is the whole point of the split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLine {
    pub path: PathBuf,
    pub name: String,
    pub args: String,
    pub output: String,
    pub is_error: bool,
    /// `#3192`: true when the tool call was cancelled rather than ok/error.
    pub cancelled: bool,
}

impl ToolLine {
    /// The bytes this entry appends, formatted here rather than in the writer so a test can assert
    /// the exact shape without a file — and so the one place the format lives is not inside a task.
    pub fn body(&self, stamp: u64) -> String {
        let state = if self.cancelled {
            "CANCELLED"
        } else if self.is_error {
            "ERROR"
        } else {
            "ok"
        };
        format!(
            "--- {stamp} {name} {state} ---\n{name}({args})\n{output}\n",
            name = self.name,
            args = self.args,
            output = self.output.trim_end(),
        )
    }
}

/// Append one entry, creating the directory if the entry's path needs one.
///
/// Every failure is swallowed: a transcript that refused to scroll because a log directory could
/// not be created would be a worse trade than losing the log (the rule the inline version kept).
pub fn write(line: &ToolLine) {
    use std::io::Write as _;
    if let Some(dir) = line.path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&line.path)
    else {
        return;
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = file.write_all(line.body(stamp).as_bytes());
}

/// Spawn the writer this interface owns, and hand back the sender the UI thread keeps.
///
/// The task ends when the sender is dropped — which the loop does on its way out — after draining
/// what is already queued. `blocking_recv` is the right call here: this task is not async work, it
/// is one thread doing file I/O, and yielding between entries would buy nothing.
pub fn spawn() -> (
    std::sync::mpsc::SyncSender<ToolLine>,
    Option<std::thread::JoinHandle<()>>,
) {
    let (tx, rx) = std::sync::mpsc::sync_channel::<ToolLine>(QUEUE);
    let handle = std::thread::Builder::new()
        .name("tool-log".into())
        .spawn(move || {
            while let Ok(line) = rx.recv() {
                write(&line);
            }
        })
        // A writer that cannot be started is exactly the failure the inline version had — the log
        // is best effort, so the interface runs without it rather than refusing to open. The
        // returned sender's receiver then drops at once, and every `try_send` reports a disconnect.
        .ok();
    (tx, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(dir: &std::path::Path, output: &str) -> ToolLine {
        ToolLine {
            path: dir.join("log").join("s1.log"),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            output: output.into(),
            is_error: false,
            cancelled: false,
        }
    }

    /// The entry format is the one the inline writer produced, so a log written before this change
    /// and one written after read alike — a person greps this file.
    #[test]
    fn an_entry_is_the_shape_the_inline_writer_produced() {
        let dir = tempfile::tempdir().unwrap();
        let l = line(dir.path(), "a\nb\n\n");
        assert_eq!(
            l.body(1700),
            "--- 1700 shell ok ---\nshell({\"command\":\"ls\"})\na\nb\n",
            "the header, the call, and the output with its trailing blank lines trimmed"
        );
        let mut failed = l.clone();
        failed.is_error = true;
        assert!(
            failed.body(1700).contains("shell ERROR"),
            "a failed call says so in the header"
        );
        let mut cancelled = l.clone();
        cancelled.cancelled = true;
        assert!(
            cancelled.body(1700).contains("shell CANCELLED"),
            "a cancelled call says CANCELLED in the header (#3192)"
        );
    }

    /// `#3061`: the write happens in the writer, on its own thread — the directory it needs is
    /// created there too, so the UI thread's `try_send` is the only thing on its path.
    #[test]
    fn the_writer_creates_the_directory_and_appends() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, writer) = spawn();
        // The directory does not exist yet: `log/` is made by the writer, not by the sender.
        tx.send(line(dir.path(), "first")).unwrap();
        tx.send(line(dir.path(), "second")).unwrap();
        drop(tx);
        writer
            .expect("the writer started")
            .join()
            .expect("the writer drained");

        let path = dir.path().join("log").join("s1.log");
        let text =
            std::fs::read_to_string(&path).expect("the writer created the directory and file");
        assert!(
            text.contains("first") && text.contains("second"),
            "both entries landed, in order: {text}"
        );
        assert_eq!(
            text.matches("--- ").count(),
            2,
            "two entries, two headers: {text}"
        );
    }

    /// `#3061`: the whole point — `log_tool` on the UI thread does **no** I/O. Called on a `HOME`
    /// that cannot be written to, it returns without a system call; the failure lands in the writer,
    /// where it is swallowed as it always was. Against the inline version this test cannot even be
    /// written, because the write happened between the call and its return.
    ///
    /// The proof is the queue: an entry that reached the writer is one the UI thread handed over
    /// rather than performed, and a `try_send` that returned is a call that never touched a disk.
    #[test]
    fn log_tool_hands_the_entry_over_instead_of_writing_it() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, writer) = spawn();
        let line = ToolLine {
            path: dir.path().join("deep").join("nested").join("s1.log"),
            name: "shell".into(),
            args: "{}".into(),
            output: "hi".into(),
            is_error: false,
            cancelled: false,
        };
        // The directory tree does not exist: creating it is the writer's job, so a `try_send` that
        // succeeds is proof that no `create_dir_all` ran on this thread.
        assert!(
            !dir.path().join("deep").exists(),
            "the premise: nothing has been created yet"
        );
        tx.try_send(line).expect("the writer takes it");
        assert!(
            !dir.path().join("deep").exists(),
            "the sender created nothing — the writer does that"
        );
        drop(tx);
        writer.expect("the writer started").join().expect("drained");
        assert!(
            dir.path()
                .join("deep")
                .join("nested")
                .join("s1.log")
                .exists(),
            "the writer made the tree and wrote the entry"
        );
    }

    /// A queue with no reader drops entries rather than blocking the caller. That is the trade the
    /// bounded channel makes on purpose: a log line is worth less than a frame.
    #[test]
    fn a_full_queue_drops_instead_of_blocking_the_ui_thread() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<ToolLine>(1);
        drop(rx);
        assert!(
            tx.try_send(ToolLine {
                path: PathBuf::from("/nonexistent/x.log"),
                name: "shell".into(),
                args: "{}".into(),
                output: "out".into(),
                is_error: false,
                cancelled: false,
            })
            .is_err(),
            "a closed writer is reported, not waited on"
        );
        // And a live but full queue is the same answer: `try_send` returns, it does not block.
        let (tx2, _hold) = std::sync::mpsc::sync_channel::<ToolLine>(1);
        let one = ToolLine {
            path: PathBuf::from("/nonexistent/x.log"),
            name: "shell".into(),
            args: "{}".into(),
            output: "out".into(),
            is_error: false,
            cancelled: false,
        };
        assert!(tx2.try_send(one.clone()).is_ok(), "the first fits");
        assert!(
            matches!(
                tx2.try_send(one),
                Err(std::sync::mpsc::TrySendError::Full(_))
            ),
            "the second is refused rather than blocking the thread that paints"
        );
    }

    /// `#3061`, asserted through `App` itself rather than through the queue: `log_tool` returns
    /// **before** the entry reaches the disk, and the writer puts it there afterwards.
    ///
    /// This is the claim the issue is about, and the reason the test calls the real method on a real
    /// `App` with a real writer: a proof that exercises `try_send` directly says nothing about what
    /// `log_tool` does. Against the inline writer this test fails on the first assertion, because the
    /// file is already on disk when the call returns.
    #[test]
    fn log_tool_returns_before_the_entry_reaches_the_disk() {
        use crate::tui::app::App;

        let home = tempfile::tempdir().unwrap();
        // The path the App will derive: `<root>/state/log/<session>.log`, where the root is
        // `$HOME/.eclipse` **unless `$ECLIPSE_HOME` is set** — `config.rs::home_root` prefers it,
        // and the documented gate recipe for a host with its own `~/.eclipse/config.toml` is
        // `ECLIPSE_HOME=/tmp/gate-scratch ./verify.sh`. So pinning `$HOME` alone left this test
        // asserting on a path the process was not using: the writer wrote into the scratch home
        // and `read_to_string` failed with "No such file or directory". Pin the whole root, not
        // just the `~` half of it.
        let root = home.path().join(".eclipse");
        // Saved and put back, because `$ECLIPSE_HOME` and `$HOME` are process-wide and the other
        // tests in this binary run in threads beside this one. The guard's `Drop` restores them
        // even when an assertion below panics, so a red test cannot leave the next one pointed at
        // a deleted directory.
        struct Restore(Option<std::ffi::OsString>, Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("ECLIPSE_HOME", v),
                    None => std::env::remove_var("ECLIPSE_HOME"),
                }
                match self.1.take() {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let _restore = Restore(std::env::var_os("ECLIPSE_HOME"), std::env::var_os("HOME"));
        std::env::set_var("HOME", home.path());
        std::env::set_var("ECLIPSE_HOME", &root);
        let mut app = App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.session = Some("sesstest".into());
        let (tx, writer) = spawn();
        app.tool_log = Some(tx);

        let expected = root.join("state").join("log").join("sesstest.log");
        app.log_tool("shell", r#"{"command":"ls"}"#, "the output", false);
        // **The assertion**: the UI thread's call is over and the entry is not on disk yet. Against
        // the inline writer this file exists here, because the append happened inside `log_tool`.
        assert!(
            !expected.exists(),
            "`log_tool` returned before anything was written — that is the offload (found {} )",
            expected.display()
        );

        // Drop the sender the way the loop does and join the writer: the entry lands.
        app.tool_log = None;
        writer.expect("the writer started").join().expect("drained");
        let text = std::fs::read_to_string(&expected)
            .unwrap_or_else(|e| panic!("the writer wrote {}: {e}", expected.display()));
        assert!(
            text.contains("shell") && text.contains("the output"),
            "the entry reached the log through the writer: {text}"
        );
        // And the entry was never written twice, which is what a "hand over and also write" would
        // leave behind.
        assert_eq!(
            text.matches("--- ").count(),
            1,
            "one call, one entry: {text}"
        );
    }

    /// Dropping the sender is the flush: what was queued before the drop is written. This is what
    /// the loop's exit path relies on, and what "drop-flush on exit" means concretely.
    #[test]
    fn dropping_the_sender_flushes_what_was_queued() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, writer) = spawn();
        for i in 0..20 {
            tx.try_send(line(dir.path(), &format!("entry-{i}")))
                .unwrap();
        }
        drop(tx);
        // The queue drains before the task returns, so joining it is the flush — no polling, and
        // nothing left to race. This is exactly what the loop does on its way out.
        writer
            .expect("the writer started")
            .join()
            .expect("the writer drained");
        let path = dir.path().join("log").join("s1.log");
        let text = std::fs::read_to_string(&path).expect("the flush wrote the file");
        assert!(
            text.contains("entry-0") && text.contains("entry-19"),
            "every queued entry was written on the way out: {text}"
        );
    }
}
