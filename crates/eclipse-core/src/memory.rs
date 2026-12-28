//! `MEMORY.md`: the durable facts the agent learned, and the budget that keeps them honest.
//!
//! The file is a flat list of entries separated by a line holding `§`:
//!
//! ```text
//! the model server is on the LAN
//! §
//! Max prefers local inference over cloud
//! §
//! Max prefers local inference over cloud
//! ```
//!
//! Nothing here is clever. An entry is free text, it may span lines, and a memory that needs
//! a date carries it in the text — no timestamps are stored, because the file is also meant
//! to be read and edited by hand.
//!
//! Two writers (the CLI and the dashboard) can be alive at once, so every mutation takes an
//! advisory `flock` on `<file>.lock` and replaces the file atomically (`write` to a temp file
//! in the same directory, then `rename`). A reader therefore never sees half a file, and a
//! crash cannot leave one.

use crate::error::{Error, Result};
use std::path::{Path, PathBuf};

/// Ceiling on the rendered file, in characters, unless the config says otherwise.
pub const DEFAULT_BUDGET_CHARS: usize = 3000;
/// The line that separates two entries.
pub const SEPARATOR: &str = "§";
/// How long a writer waits for a concurrent one before giving up.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(40);

/// What a mutation did, in words worth showing the person watching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The file changed: the entry, and the room left afterwards.
    Changed {
        entry: String,
        chars: usize,
        budget: usize,
    },
    /// The change would not fit. The current entries come back so the next attempt can prune
    /// instead of guessing.
    Full {
        chars: usize,
        budget: usize,
        entries: Vec<String>,
    },
    /// Nothing matched, so nothing changed.
    NotFound(String),
    /// Nothing to do: the text is already there.
    Unchanged(String),
}

impl Outcome {
    pub fn changed(&self) -> bool {
        matches!(self, Outcome::Changed { .. })
    }

    /// One line for the CLI and for the model.
    pub fn describe(&self) -> String {
        match self {
            Outcome::Changed {
                entry,
                chars,
                budget,
            } => format!(
                "memory: {} — {char_chars} chars used of {budget}",
                clip(entry, 80),
                char_chars = chars
            ),
            Outcome::Full {
                chars,
                budget,
                entries,
            } => format!(
                "memory is full ({chars} of {budget} chars): remove or shorten an entry first. \
                 Current entries:\n{}",
                entries
                    .iter()
                    .enumerate()
                    .map(|(i, e)| format!("{}. {}", i + 1, clip(e, 120)))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
            Outcome::NotFound(text) => format!("no memory entry matches {:?}", clip(text, 60)),
            Outcome::Unchanged(entry) => {
                format!("memory already says {:?}", clip(entry, 60))
            }
        }
    }
}

fn clip(text: &str, max: usize) -> String {
    let first_line = text.lines().next().unwrap_or("").trim();
    let mut out: String = first_line.chars().take(max).collect();
    if first_line.chars().count() > max || text.lines().count() > 1 {
        out.push('…');
    }
    out
}

/// One profile's memory file.
#[derive(Debug, Clone)]
pub struct Memory {
    path: PathBuf,
    budget_chars: usize,
}

impl Memory {
    pub fn new(path: impl Into<PathBuf>, budget_chars: usize) -> Self {
        Self {
            path: path.into(),
            budget_chars,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn budget(&self) -> usize {
        self.budget_chars
    }

    fn lock_path(&self) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".lock");
        PathBuf::from(name)
    }

    /// The entries, in file order. A missing file is an empty memory, not an error.
    pub fn read(&self) -> Result<Vec<String>> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => Ok(parse(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(Error::io(&self.path, e)),
        }
    }

    /// Characters the rendered file occupies — what the budget actually measures.
    pub fn size(&self) -> Result<usize> {
        Ok(render(&self.read()?).chars().count())
    }

    /// Append an entry, refusing past the budget.
    pub fn add(&self, text: &str) -> Result<Outcome> {
        let entry = text.trim();
        if entry.is_empty() {
            return Ok(Outcome::NotFound("(empty)".into()));
        }
        self.mutate(|entries| {
            if entries.iter().any(|e| same(e, entry)) {
                return Ok(Change::Keep(Outcome::Unchanged(entry.to_string())));
            }
            let mut next = entries.to_vec();
            next.push(entry.to_string());
            Ok(Change::Write {
                entries: next,
                entry: entry.to_string(),
            })
        })
    }

    /// Rewrite the first entry that contains `old`, keeping everything else.
    pub fn patch(&self, old: &str, new: &str) -> Result<Outcome> {
        let new = new.trim();
        if old.trim().is_empty() {
            return Ok(Outcome::NotFound("(empty)".into()));
        }
        if new.is_empty() {
            return self.remove(old);
        }
        self.mutate(|entries| {
            let Some(at) = entries.iter().position(|e| e.contains(old.trim())) else {
                return Ok(Change::Keep(Outcome::NotFound(old.to_string())));
            };
            let mut next = entries.to_vec();
            next[at] = new.to_string();
            Ok(Change::Write {
                entries: next,
                entry: new.to_string(),
            })
        })
    }

    /// Drop the first entry that contains `text`.
    pub fn remove(&self, text: &str) -> Result<Outcome> {
        let needle = text.trim().to_string();
        if needle.is_empty() {
            return Ok(Outcome::NotFound("(empty)".into()));
        }
        self.mutate(|entries| {
            let Some(at) = entries.iter().position(|e| e.contains(&needle)) else {
                return Ok(Change::Keep(Outcome::NotFound(needle.clone())));
            };
            let mut next = entries.to_vec();
            let dropped = next.remove(at);
            Ok(Change::Write {
                entries: next,
                entry: dropped,
            })
        })
    }

    /// Put the entries back as they were — for `eclipse memory prune`, which decides what to
    /// drop itself.
    pub fn replace(&self, entries: Vec<String>) -> Result<Outcome> {
        // Nothing single to report: this rewrites the whole file, so the outcome describes the
        // file rather than claiming one of its entries changed (`#1427`).
        let said = describes(&entries);
        self.mutate(|_old| {
            Ok(Change::Write {
                entries: entries.clone(),
                entry: said,
            })
        })
    }

    /// The one path every mutation goes through: lock, read, decide, check the budget, write
    /// atomically, unlock.
    fn mutate(&self, decide: impl FnOnce(&[String]) -> Result<Change>) -> Result<Outcome> {
        let _guard = self.lock()?;
        let entries = self.read()?;
        let (next, entry) = match decide(&entries)? {
            Change::Keep(outcome) => return Ok(outcome),
            Change::Write { entries, entry } => (entries, entry),
        };
        let text = render(&next);
        let chars = text.chars().count();
        // `#2850`: the ceiling is on *growth*, not on the file's size. A `MEMORY.md` hand-edited
        // past the budget (the module doc invites hand-editing) could not be pruned one entry at a
        // time: every `remove` and every shortening `patch` answered `Outcome::Full` while the
        // total was still over. A mutation that makes the file smaller is always allowed.
        let before = render(&entries).chars().count();
        if self.budget_chars > 0 && chars > self.budget_chars && chars >= before {
            return Ok(Outcome::Full {
                chars,
                budget: self.budget_chars,
                entries,
            });
        }
        self.write_atomically(&text, &next)?;
        Ok(Outcome::Changed {
            entry,
            chars,
            budget: self.budget_chars,
        })
    }

    fn write_atomically(&self, text: &str, entries: &[String]) -> Result<()> {
        crate::atomic::write_file_atomically(&self.path, text)
            .map_err(|e| Error::io_write(&self.path, e))?;
        // A memory tool that wrote nothing would look like a bug in the transcript.
        if entries.is_empty() {
            std::fs::remove_file(&self.path).ok();
        }
        Ok(())
    }

    fn lock(&self) -> Result<LockGuard> {
        let path = self.lock_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io_write(parent, e))?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&path).map_err(|e| Error::io_write(&path, e))?;
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        loop {
            match try_lock(&file) {
                Ok(true) => return Ok(LockGuard { _file: file }),
                Ok(false) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(LOCK_POLL);
                }
                Ok(false) => {
                    return Err(Error::Config(format!(
                        "another eclipse is writing {} (waited {}s); try again",
                        self.path.display(),
                        LOCK_WAIT.as_secs()
                    )))
                }
                Err(e) => return Err(Error::io_write(&path, e)),
            }
        }
    }
}

enum Change {
    /// Nothing to write, and what to say about it.
    Keep(Outcome),
    /// Write these entries, and the text this change is about: the entry that was added or
    /// rewritten, or, for a `remove`, the text that was dropped.
    ///
    /// `#1427`: the confirmation used to name `next.last()`, so a `patch` of entry 1 of 5 reported
    /// entry 5, and a `remove` confirmed a memory that was still in the file.
    Write { entries: Vec<String>, entry: String },
}

/// What a whole-file rewrite reports: the file, not one of its entries (`#1427`).
fn describes(entries: &[String]) -> String {
    match entries.len() {
        0 => "the memory file is now empty".to_string(),
        1 => "the file now holds 1 entry".to_string(),
        n => format!("the file now holds {n} entries"),
    }
}

struct LockGuard {
    _file: std::fs::File,
}

#[cfg(unix)]
fn try_lock(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EWOULDBLOCK) => Ok(false),
        _ => Err(err),
    }
}

#[cfg(not(unix))]
fn try_lock(_file: &std::fs::File) -> std::io::Result<bool> {
    // No portable advisory lock without another dependency; the atomic rename is what keeps
    // the file whole here (documented in the limits).
    Ok(true)
}

fn same(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Entries out of the file text: a line holding `§` separates them, blank lines around it and
/// at the ends are dropped, and anything else (including blank lines inside an entry) is kept.
pub fn parse(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim() == SEPARATOR || line.trim() == "§§" {
            push_entry(&mut out, &mut current);
            continue;
        }
        current.push(line);
    }
    push_entry(&mut out, &mut current);
    out
}

fn push_entry(out: &mut Vec<String>, current: &mut Vec<&str>) {
    let text = current.join("\n").trim().to_string();
    current.clear();
    if !text.is_empty() {
        out.push(text);
    }
}

/// Entries back into the file text, ending with a newline so appends stay one-per-block.
pub fn render(entries: &[String]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            out.push_str(SEPARATOR);
            out.push('\n');
        }
        out.push_str(entry.trim());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(dir: &Path, budget: usize) -> Memory {
        Memory::new(dir.join("MEMORY.md"), budget)
    }

    #[test]
    fn entries_round_trip_through_the_separator() {
        let entries = vec![
            "one line".to_string(),
            "two\nlines in one entry".to_string(),
            "third".to_string(),
        ];
        let text = render(&entries);
        assert_eq!(text, "one line\n§\ntwo\nlines in one entry\n§\nthird\n");
        assert_eq!(parse(&text), entries);
        assert_eq!(parse(""), Vec::<String>::new());
        assert_eq!(parse("§\n§\n"), Vec::<String>::new());
    }

    #[test]
    fn add_read_patch_remove_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 1000);
        assert!(m.add("the fleet is two servers").unwrap().changed());
        assert!(m.add("Max prefers local inference").unwrap().changed());
        assert_eq!(m.read().unwrap().len(), 2);

        // Adding the same thing twice is not a change.
        assert_eq!(
            m.add("  the fleet is two servers ").unwrap(),
            Outcome::Unchanged("the fleet is two servers".into())
        );

        assert!(m
            .patch("two servers", "the fleet is a server and two desktops")
            .unwrap()
            .changed());
        assert_eq!(
            m.read().unwrap()[0],
            "the fleet is a server and two desktops"
        );

        assert!(m.remove("prefers local").unwrap().changed());
        assert_eq!(
            m.read().unwrap(),
            ["the fleet is a server and two desktops"]
        );

        assert_eq!(
            m.remove("nothing like this").unwrap(),
            Outcome::NotFound("nothing like this".into())
        );
    }

    /// `#1427`: `patch` and `remove` confirmed the file's *last* entry whoever was touched, so a
    /// `remove` of entry 2 of 5 told the model entry 5 had changed — and that the removed fact was
    /// still there.
    #[test]
    fn a_patch_and_a_remove_name_the_entry_they_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 1000);
        for entry in ["first fact", "second fact", "third fact"] {
            m.add(entry).unwrap();
        }

        let changed = |outcome: &Outcome| match outcome {
            Outcome::Changed { entry, .. } => entry.clone(),
            other => panic!("expected Changed, got {other:?}"),
        };

        // `add` reports the entry it appended.
        assert_eq!(changed(&m.add("fourth fact").unwrap()), "fourth fact");

        // A patch of the *first* entry names that entry, not the newest one in the file.
        let patched = m.patch("first", "first fact, corrected").unwrap();
        assert_eq!(changed(&patched), "first fact, corrected");
        let said = patched.describe();
        assert!(said.contains("first fact, corrected"), "{said}");
        assert!(
            !said.contains("fourth fact"),
            "the confirmation invented a different entry: {said}"
        );

        // A remove names the text it dropped, which is the one thing that is no longer in the file.
        let removed = m.remove("second").unwrap();
        assert_eq!(changed(&removed), "second fact");
        assert!(removed.describe().contains("second fact"));
        assert!(
            !m.read().unwrap().iter().any(|e| e == "second fact"),
            "the reported entry is the one that left"
        );
        assert!(
            !removed.describe().contains("fourth fact"),
            "the file's last entry was not the one removed: {}",
            removed.describe()
        );

        // `replace` rewrites the whole file, so it describes the file and claims no entry changed.
        let replaced = m.replace(vec!["only fact".to_string()]).unwrap();
        assert_eq!(changed(&replaced), "the file now holds 1 entry");
    }

    #[test]
    fn the_budget_refuses_the_write_and_hands_back_what_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 60);
        assert!(m.add(&"a".repeat(30)).unwrap().changed());
        let outcome = m.add(&"b".repeat(30)).unwrap();
        match outcome {
            Outcome::Full {
                chars,
                budget,
                entries,
            } => {
                assert_eq!(budget, 60);
                assert!(chars > 60, "{chars}");
                assert_eq!(
                    entries.len(),
                    1,
                    "the current entries, so the next try can prune"
                );
            }
            other => panic!("expected Full, got {other:?}"),
        }
        // Nothing was written.
        assert_eq!(m.read().unwrap().len(), 1);
        // ...and the refusal says how to fix it.
        assert!(m
            .add(&"b".repeat(30))
            .unwrap()
            .describe()
            .contains("memory is full"));
    }

    /// `#2850`: a `MEMORY.md` hand-edited past the budget is still prunable one entry at a time.
    /// Every `remove` and every shortening `patch` used to answer `Outcome::Full` while the total
    /// was over, so the only way back under the ceiling was a bulk `replace`.
    #[test]
    fn an_over_budget_memory_can_still_be_pruned_one_entry_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 100);
        // Hand-edited past the ceiling: three 60-char entries against a budget of 100. Written
        // straight to the file, because that is what "hand-edited" means and no mutation could
        // have produced it once the budget was in force.
        std::fs::write(
            m.path(),
            render(&["a".repeat(60), "b".repeat(60), "c".repeat(60)]),
        )
        .unwrap();
        assert!(m.size().unwrap() > 100);
        // Removing one entry shrinks the file, so it is allowed even though the total is still
        // over the budget.
        let removed = m.remove("a".repeat(60).as_str()).unwrap();
        assert!(removed.changed(), "{removed:?}");
        assert_eq!(m.read().unwrap().len(), 2);
        // The same for a patch that shortens an entry.
        let patched = m
            .patch("c".repeat(60).as_str(), "c".repeat(5).as_str())
            .unwrap();
        assert!(patched.changed(), "{patched:?}");
        // Growth is still refused while over: that is what the ceiling is for.
        let grew = m.add(&"d".repeat(60)).unwrap();
        assert!(
            matches!(grew, Outcome::Full { .. }),
            "an over-budget memory still refuses to grow: {grew:?}"
        );
    }

    #[test]
    fn a_zero_budget_means_no_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 0);
        assert!(m.add(&"x".repeat(5000)).unwrap().changed());
        assert_eq!(m.size().unwrap(), 5001);
    }

    #[test]
    fn the_file_is_replaced_atomically_and_reads_as_a_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 1000);
        m.add("first").unwrap();
        // No temp files are left behind.
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(m.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn two_writers_in_a_row_never_lose_an_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("MEMORY.md");
        let a = Memory::new(&path, 10_000);
        let b = Memory::new(&path, 10_000);
        for i in 0..10 {
            a.add(&format!("a{i}")).unwrap();
            b.add(&format!("b{i}")).unwrap();
        }
        let entries = a.read().unwrap();
        assert_eq!(entries.len(), 20, "{entries:?}");
        assert!(entries.iter().any(|e| e == "a9"));
        assert!(entries.iter().any(|e| e == "b9"));
    }

    #[test]
    fn a_missing_file_is_an_empty_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 100);
        assert_eq!(m.read().unwrap(), Vec::<String>::new());
        assert_eq!(m.size().unwrap(), 0);
    }

    #[test]
    fn removing_the_last_entry_removes_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 100);
        m.add("only").unwrap();
        assert!(m.path().exists());
        m.remove("only").unwrap();
        assert!(
            !m.path().exists(),
            "an empty MEMORY.md is not worth keeping"
        );
        assert_eq!(m.read().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_multi_line_entry_survives_the_separator_format() {
        let tmp = tempfile::tempdir().unwrap();
        let m = memory(tmp.path(), 1000);
        m.add("first line\nsecond line").unwrap();
        m.add("another").unwrap();
        assert_eq!(m.read().unwrap(), ["first line\nsecond line", "another"]);
    }
}
