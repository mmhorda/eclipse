//! Interactive line editing and persistent history for the REPL.
//!
//! On a terminal the REPL reads with `rustyline` (cursor movement, Emacs keys, up/down
//! history, Ctrl-R search). Without a TTY (a pipe, a file, CI) it falls back to plain
//! line reading, exactly as before, and touches no history file.
//!
//! History lives in `<state_dir>/history` (default `~/.local/state/rust-agent/history`),
//! owner-only (`0600`) because prompts can contain sensitive text. It keeps the most
//! recent [`MAX_HISTORY`] entries and skips consecutive duplicates.

use agent_core::config::{state_dir, EnvFn};
use rustyline::error::ReadlineError;
use rustyline::{Config, DefaultEditor};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

pub const MAX_HISTORY: usize = 1000;

pub fn history_path(env: EnvFn) -> Option<PathBuf> {
    state_dir(env).map(|d| d.join("history"))
}

/// What one attempt to read a line produced.
pub enum Input {
    Line(String),
    /// Ctrl-C at the prompt: discard the line and prompt again.
    Interrupted,
    /// End of input (Ctrl-D or closed stdin).
    Eof,
}

/// A line reader with history; see the module docs.
pub enum LineReader {
    Editing(Box<Editing>),
    Plain,
}

pub struct Editing {
    editor: DefaultEditor,
    path: Option<PathBuf>,
}

impl LineReader {
    /// Interactive editing when both stdin and stdout are terminals, else plain reads.
    pub fn detect(history: Option<PathBuf>) -> LineReader {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            match Editing::new(history) {
                Ok(e) => return LineReader::Editing(Box::new(e)),
                Err(e) => eprintln!("warning: line editing unavailable ({e}); using plain input"),
            }
        }
        LineReader::Plain
    }

    /// Print `prompt` and read one line. `plain_prompt` is shown by the plain reader
    /// (it may carry colour codes, which the line editor cannot measure).
    pub fn read(&mut self, prompt: &str, plain_prompt: &str) -> std::io::Result<Input> {
        match self {
            LineReader::Plain => {
                print!("{plain_prompt}");
                std::io::stdout().flush()?;
                let mut line = String::new();
                if std::io::stdin().lock().read_line(&mut line)? == 0 {
                    return Ok(Input::Eof);
                }
                Ok(Input::Line(line))
            }
            LineReader::Editing(e) => {
                // Blocking terminal I/O: tell the runtime so other tasks keep running.
                match tokio::task::block_in_place(|| e.editor.readline(prompt)) {
                    Ok(line) => Ok(Input::Line(line)),
                    Err(ReadlineError::Interrupted) => Ok(Input::Interrupted),
                    Err(ReadlineError::Eof) => Ok(Input::Eof),
                    Err(e) => Err(std::io::Error::other(e)),
                }
            }
        }
    }

    /// Remember an accepted line (no-op for the plain reader). Saved immediately, so a
    /// crash or kill does not lose the session's history.
    pub fn remember(&mut self, line: &str) {
        if let LineReader::Editing(e) = self {
            e.remember(line);
        }
    }
}

impl Editing {
    pub fn new(path: Option<PathBuf>) -> Result<Self, ReadlineError> {
        let config = Config::builder()
            .max_history_size(MAX_HISTORY)?
            .history_ignore_dups(true)?
            .auto_add_history(false)
            .build();
        let mut editor = DefaultEditor::with_config(config)?;
        if let Some(p) = &path {
            if let Err(e) = load_history(&mut editor, p) {
                eprintln!("warning: cannot read history {}: {e}", p.display());
            }
        }
        Ok(Self { editor, path })
    }

    fn remember(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        if self.editor.add_history_entry(line).is_err() {
            return;
        }
        if let Some(p) = &self.path {
            if let Err(e) = save_history(&mut self.editor, p) {
                eprintln!("warning: cannot write history {}: {e}", p.display());
            }
        }
    }

    #[cfg(test)]
    fn entries(&self) -> Vec<String> {
        self.editor.history().iter().cloned().collect()
    }
}

/// Load `path` into the editor; a missing file is an empty history.
pub fn load_history(editor: &mut DefaultEditor, path: &Path) -> rustyline::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    editor.load_history(path)
}

/// Write the history to `path`, creating the directory and keeping the file `0600`.
pub fn save_history(editor: &mut DefaultEditor, path: &Path) -> rustyline::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !path.exists() {
        // Create it owner-only before any text is written to it.
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(path)?;
    }
    editor.save_history(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    /// rustyline editors manage terminal file descriptors; creating them from several
    /// test threads at once was observed to produce spurious EACCES errors in the
    /// sandboxed test environment, so tests that build one run one at a time.
    static EDITOR_LOCK: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        EDITOR_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn history_path_is_under_the_state_dir() {
        let env = |k: &str| (k == "HOME").then(|| "/home/u".to_string());
        assert_eq!(
            history_path(&env).unwrap(),
            PathBuf::from("/home/u/.local/state/rust-agent/history")
        );
        let env = |k: &str| (k == "XDG_STATE_HOME").then(|| "/x".to_string());
        assert_eq!(
            history_path(&env).unwrap(),
            PathBuf::from("/x/rust-agent/history")
        );
        assert!(history_path(&|_: &str| None).is_none());
    }

    #[test]
    fn history_round_trips_through_the_file() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/rust-agent/history");
        let mut first = Editing::new(Some(path.clone())).unwrap();
        assert!(
            first.entries().is_empty(),
            "a missing file is an empty history"
        );
        for line in ["hello", "/help", "two  words", "hello", "hello", "   "] {
            first.remember(line);
        }
        // Consecutive duplicates and blank lines are not recorded.
        assert_eq!(first.entries(), ["hello", "/help", "two  words", "hello"]);
        assert!(path.exists());

        let second = Editing::new(Some(path.clone())).unwrap();
        assert_eq!(second.entries(), first.entries());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn history_is_capped_and_multiline_entries_survive() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let mut e = Editing::new(Some(path.clone())).unwrap();
        for i in 0..MAX_HISTORY + 5 {
            e.editor.add_history_entry(format!("line {i}")).unwrap();
        }
        e.remember("a\nb");
        let reloaded = Editing::new(Some(path)).unwrap().entries();
        assert_eq!(reloaded.len(), MAX_HISTORY);
        assert_eq!(reloaded.last().unwrap(), "a\nb");
        assert_eq!(reloaded[0], "line 6");
    }

    #[test]
    fn an_unreadable_history_file_does_not_stop_the_repl() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        std::fs::write(&path, [0xff, 0xfe, 0x00, b'\n']).unwrap();
        let e = Editing::new(Some(path)).unwrap();
        assert!(e.entries().len() <= 1);
    }
}
