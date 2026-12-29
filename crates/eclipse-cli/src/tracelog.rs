//! `#2566`: where the CLI's tracing records go while the full-screen interface owns the terminal.
//!
//! `main` installs one subscriber for the whole process, writing to stderr. That is right for a
//! command that prints and exits, and wrong for the interface that draws on the same terminal: a
//! record written mid-frame lands on the frame and stays there until something else repaints those
//! rows, because ratatui only emits diffs against its own back buffer. So the interface hands the
//! terminal over (`own_screen`) while it is up: records then go to `<state>/log/tui.log` (dropped
//! when there is no state directory to put them in) and nothing outside the frame's own drawing
//! reaches the screen. The guard puts the writer back on stderr when it drops, so a record emitted
//! after the interface exits — an error line before the process ends — still reaches a terminal,
//! a pipe or a journal.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use eclipse_core::config::{process_env, state_dir_for};

/// Whether the full-screen interface owns the terminal right now.
static OWNED: AtomicBool = AtomicBool::new(false);

/// Where records go while `OWNED`: `<state>/log/tui.log`, or `None` when no state directory could
/// be resolved — then they are dropped rather than written onto the frame.
static LOG: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The file records are appended to while the screen is owned.
fn log_path() -> Option<PathBuf> {
    LOG.lock().ok().and_then(|slot| slot.clone())
}

/// Hand the terminal to the full-screen interface. The returned guard gives it back on drop.
///
/// `profile` is the profile this process runs under, because the state directory differs per
/// profile — the same rule the tool log follows (`App::tool_log_path`).
pub fn own_screen(profile: Option<&str>) -> ScreenGuard {
    let path = state_dir_for(&process_env, profile).map(|state| state.join("log").join("tui.log"));
    own_screen_at(path)
}

/// The half of [`own_screen`] that takes the file directly, so a test does not have to own the
/// process's environment (`ECLIPSE_HOME`, `HOME`) to exercise it.
fn own_screen_at(path: Option<PathBuf>) -> ScreenGuard {
    if let Ok(mut slot) = LOG.lock() {
        *slot = path;
    }
    OWNED.store(true, Ordering::SeqCst);
    ScreenGuard
}

/// Puts the writer back on stderr when the interface leaves.
pub struct ScreenGuard;

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        OWNED.store(false, Ordering::SeqCst);
    }
}

/// The `MakeWriter` the CLI's subscriber is installed with: stderr normally, the state log while
/// the interface owns the terminal.
#[derive(Clone, Copy, Default)]
pub struct Sink;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
    type Writer = Output;

    fn make_writer(&'a self) -> Self::Writer {
        Output
    }
}

/// One write of a formatted record.
pub struct Output;

/// How large `<state>/log/tui.log` may grow before it is rotated (`#2826`).
///
/// The file is appended to on every record for as long as the interface owns the screen, and a
/// long-lived or verbose (`RUST_LOG=debug`) session had no ceiling at all. One rotation keeps the
/// current file bounded and the previous one at most the same size again, so the log cannot fill a
/// disk — the same shape a syslog or journal keeps.
pub const LOG_CAP_BYTES: u64 = 4 * 1024 * 1024;

impl Output {
    /// Best effort: a log directory that cannot be created must not take the turn down, and the
    /// record must not fall back to the screen either way.
    fn append(&self, buf: &[u8]) {
        use std::io::Write as _;
        let Some(path) = log_path() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        rotate_if_over(&path);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = file.write_all(buf);
        }
    }
}

/// Move `path` to `path.1` when it has passed [`LOG_CAP_BYTES`], so the next append starts a fresh
/// file (`#2826`).
///
/// Best effort like everything else here: a rotation that cannot happen leaves the log growing,
/// which is what it did before, and is never a reason to fail a write or a frame.
fn rotate_if_over(path: &std::path::Path) {
    let over = std::fs::metadata(path)
        .map(|m| m.len() >= LOG_CAP_BYTES)
        .unwrap_or(false);
    if !over {
        return;
    }
    let mut previous = path.as_os_str().to_owned();
    previous.push(".1");
    // `rename` replaces the old `.1`, which is what keeps this bounded to two files.
    let _ = std::fs::rename(path, std::path::PathBuf::from(previous));
}

impl std::io::Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if OWNED.load(Ordering::SeqCst) {
            self.append(buf);
            return Ok(buf.len());
        }
        std::io::stderr().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if OWNED.load(Ordering::SeqCst) {
            return Ok(());
        }
        std::io::stderr().flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#2566`: while the interface owns the terminal a record lands in the state log and not on
    /// the screen; once the guard drops the writer is back on stderr. The subscriber is built the
    /// way `main` builds it, so the `MakeWriter` wiring is what is under test, not just `Output`.
    ///
    /// One test owns the process-global flag and path, so there is nothing here for a parallel
    /// test to race with.
    #[test]
    fn a_record_written_while_the_screen_is_owned_lands_in_the_log_not_on_the_terminal() {
        // Both tests in this module touch the process-global `OWNED`/`LOG`, so they may not run
        // in parallel with each other.
        let _serial = crate::repl::serial();
        let dir = std::env::temp_dir().join(format!("eclipse-tracelog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("tui.log");

        {
            let _guard = own_screen_at(Some(path.clone()));
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
                .with_ansi(false)
                .with_writer(Sink)
                .finish();
            let _scope = tracing::subscriber::set_default(subscriber);
            tracing::info!(
                target: "eclipse_core::runtime",
                "route pick: tui (default)/(none) -> (default)/probe (session s1)"
            );
        }

        let logged = std::fs::read_to_string(&path).expect("the record was written to the log");
        assert!(
            logged.contains("route pick: tui"),
            "the record is in the state log: {logged:?}"
        );

        // The guard has dropped: a record written now goes to stderr, so the file does not grow.
        let mut out = Output;
        std::io::Write::write_all(&mut out, b"after the interface left\n").unwrap();
        let after = std::fs::read_to_string(&path).expect("still there");
        assert_eq!(
            after, logged,
            "once the interface leaves, the writer is back on stderr"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#2826`: `tui.log` was appended to with no ceiling, so a long-lived or verbose session grew
    /// it without bound. Past `LOG_CAP_BYTES` the file is rotated to `tui.log.1` and the next record
    /// starts a fresh one — two files, the newest bounded, the previous at most the same size.
    ///
    /// Everything goes through `Output`'s write path, which is what `main` installs: the rotation
    /// is only real if the record that follows it lands in a new file.
    #[test]
    fn a_log_past_the_cap_is_rotated_instead_of_growing_without_bound() {
        let _serial = crate::repl::serial();
        let dir = std::env::temp_dir().join(format!("eclipse-tracelog-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tui.log");
        let previous = dir.join("tui.log.1");
        let _guard = own_screen_at(Some(path.clone()));
        let mut out = Output;

        // One byte under the cap: the record lands in this same file, nothing is rotated.
        std::fs::write(&path, vec![b'a'; LOG_CAP_BYTES as usize - 1]).unwrap();
        std::io::Write::write_all(&mut out, b"under the cap\n").unwrap();
        assert!(
            !previous.exists(),
            "under the cap there is nothing to rotate"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            LOG_CAP_BYTES - 1 + "under the cap\n".len() as u64,
            "the record was appended to the same file"
        );

        // At the cap: the file moves aside and this record starts a fresh one.
        std::fs::write(&path, vec![b'b'; LOG_CAP_BYTES as usize]).unwrap();
        std::io::Write::write_all(&mut out, b"the first record of a new file\n").unwrap();
        assert!(previous.exists(), "the full file moved to .1");
        assert_eq!(
            std::fs::metadata(&previous).unwrap().len(),
            LOG_CAP_BYTES,
            "the rotated file is the one that filled up"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "the first record of a new file\n",
            "the record that triggered the rotation is in the new file, not appended to the old one"
        );

        // A second rotation replaces `.1` rather than keeping a third file, so the pair is bounded.
        std::fs::write(&path, vec![b'c'; LOG_CAP_BYTES as usize]).unwrap();
        std::io::Write::write_all(&mut out, b"again\n").unwrap();
        assert_eq!(
            std::fs::metadata(&previous).unwrap().len(),
            LOG_CAP_BYTES,
            "the previous file was replaced, not added to"
        );
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["tui.log", "tui.log.1"], "two files, never three");
        drop(_guard);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
