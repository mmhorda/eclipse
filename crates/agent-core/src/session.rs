//! Append-only JSONL session storage: one file per session, one record per line.

use crate::error::{Error, Result};
use crate::message::{Message, Role};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// Unix milliseconds.
    pub ts: u64,
    pub message: Message,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: String,
    pub messages: usize,
    /// Unix milliseconds of the last record (0 if empty/unknown).
    pub updated_ms: u64,
    /// First user message, truncated.
    pub preview: String,
    /// Name set with `rename`, if any.
    pub title: Option<String>,
}

impl SessionInfo {
    /// What to call the session in listings: its title, else the preview, else the id.
    pub fn label(&self) -> &str {
        match (&self.title, self.preview.is_empty()) {
            (Some(t), _) => t,
            (None, false) => &self.preview,
            (None, true) => &self.id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Markdown,
}

const MAX_TITLE_CHARS: usize = 200;

/// Pruning more sessions than this at once needs an explicit `--force` (manual prune) and
/// is refused outright by [`SessionStore::auto_prune`].
pub const PRUNE_CONFIRM_ABOVE: usize = 10;

/// Result of [`SessionStore::auto_prune`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoPrune {
    /// Both retention limits are 0: nothing to apply, nothing deleted.
    NoLimits,
    /// The policy selects no session.
    Nothing,
    /// Deleted `removed` sessions; `failed` could not be deleted.
    Pruned { removed: usize, failed: usize },
    /// The policy would remove `would_remove` sessions, more than
    /// [`PRUNE_CONFIRM_ABOVE`]: nothing was deleted.
    Skipped { would_remove: usize },
}

/// Sidecar file next to `<id>.jsonl`. Ids cannot contain '.', so it never collides with
/// another session, and `list` only reads `.jsonl` files.
#[derive(Serialize, Deserialize)]
struct Meta {
    title: String,
}

/// Longest memory summary accepted: [`crate::context::SUMMARY_MAX_CHARS`] plus the single
/// ellipsis `clean_summary` appends when it cuts.
pub const MEMORY_SUMMARY_MAX_CHARS: usize = crate::context::SUMMARY_MAX_CHARS + 1;
/// A memory file larger than this is ignored without being read.
const MAX_MEMORY_FILE_BYTES: u64 = 64 * 1024;

/// Per-session long-term memory, stored in `<id>.memory.json` beside the transcript: the
/// last model-written (approximate) summary of the turns that had to be trimmed, and how
/// much of the transcript's start it covers. It never replaces the transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub summary: String,
    /// Leading turns of the session the summary covers.
    pub covered_turns: usize,
    /// Leading messages of the session the summary covers.
    pub covered_messages: usize,
    /// Unix milliseconds when the summary was generated.
    pub generated_at_ms: u64,
    /// The summariser only saw a length-capped excerpt of the covered turns.
    #[serde(default)]
    pub input_cut: bool,
}

impl Memory {
    /// Why this memory must not be used, if so: empty or untrimmed-looking summary, over
    /// the length cap, or counts that make no sense.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.summary.trim().is_empty() {
            return Err("empty summary".into());
        }
        if self.summary.trim() != self.summary {
            return Err("summary is not trimmed".into());
        }
        if self.summary.chars().count() > MEMORY_SUMMARY_MAX_CHARS {
            return Err(format!(
                "summary is longer than {MEMORY_SUMMARY_MAX_CHARS} characters"
            ));
        }
        if self.covered_turns == 0 || self.covered_messages < self.covered_turns {
            return Err("inconsistent covered counts".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

/// How long a run waits for another *process* to release a session before giving up.
pub const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How often the wait re-tries the lock.
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// A held session lock. Dropping it releases the lock (the OS does the same if the
/// process dies, so a crash cannot leave a session permanently locked).
#[derive(Debug)]
pub struct SessionLock {
    id: String,
    /// The locked file: closing it drops the `flock`.
    _file: std::fs::File,
}

impl SessionLock {
    pub fn id(&self) -> &str {
        &self.id
    }
}

fn open_lock_file(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|e| Error::io(path, e))
}

/// Record who holds the lock, so a refusal elsewhere can name them. Best effort: a failed
/// write must not fail the lock.
fn write_lock_holder(file: &mut std::fs::File) {
    let text = format!("pid {}\n", std::process::id());
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = file.write_all(text.as_bytes());
    let _ = file.flush();
}

#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        // Another process holds it; anywhere else would be a real error.
        Some(libc::EWOULDBLOCK) => Ok(false),
        _ => Err(err),
    }
}

#[cfg(not(unix))]
fn try_lock_exclusive(_file: &std::fs::File) -> std::io::Result<bool> {
    // No portable advisory lock without extra dependencies; the per-process mutex in the
    // runtime is all there is here (see the docs' limitations).
    Ok(true)
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Ids become file names, so only a conservative character set is accepted.
pub fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(Error::Session(format!("invalid session id {id:?}")))
    }
}

impl SessionStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Sortable, unique-enough id: `<unix-ms>-<pid>-<counter>`.
    pub fn new_id(&self) -> String {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{}-{}-{}", now_ms(), std::process::id(), n)
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.dir.join(format!("{id}.jsonl")))
    }

    fn meta_path(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.dir.join(format!("{id}.meta.json")))
    }

    fn memory_path(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.dir.join(format!("{id}.memory.json")))
    }

    fn lock_path(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.dir.join(format!("{id}.lock")))
    }

    /// Take an exclusive lock on one session so two *processes* (the CLI and the
    /// dashboard, or two shells) cannot interleave their messages into the same
    /// transcript. Waits up to `wait` for a holder to finish. Dropping the guard releases
    /// it, and the OS releases it if the process dies, so a crashed run leaves nothing
    /// stuck.
    ///
    /// On non-Unix targets no cross-process lock is taken (the guard is inert); within one
    /// process the runtime's own per-session mutex still applies.
    pub async fn lock(&self, id: &str, wait: std::time::Duration) -> Result<SessionLock> {
        let path = self.lock_path(id)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| Error::io(&self.dir, e))?;
        let mut file = open_lock_file(&path)?;
        let started = std::time::Instant::now();
        loop {
            match try_lock_exclusive(&file) {
                Ok(true) => {
                    write_lock_holder(&mut file);
                    return Ok(SessionLock {
                        id: id.to_string(),
                        _file: file,
                    });
                }
                Ok(false) => {
                    if started.elapsed() >= wait {
                        let holder = std::fs::read_to_string(&path)
                            .ok()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "another process".to_string());
                        return Err(Error::Session(format!(
                            "session {id} is in use by {holder}; waited {}s",
                            wait.as_secs()
                        )));
                    }
                    tokio::time::sleep(LOCK_POLL).await;
                }
                Err(e) => return Err(Error::io(&path, e)),
            }
        }
    }

    pub fn exists(&self, id: &str) -> bool {
        self.path(id).map(|p| p.exists()).unwrap_or(false)
    }

    pub fn append(&self, id: &str, message: &Message) -> Result<()> {
        let path = self.path(id)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| Error::io(&self.dir, e))?;
        let record = Record {
            ts: now_ms(),
            message: message.clone(),
        };
        let mut line = serde_json::to_string(&record).map_err(|e| Error::Session(e.to_string()))?;
        line.push('\n');
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        Self::repair_tail(&path)?;
        let mut f = opts.open(&path).map_err(|e| Error::io(&path, e))?;
        f.write_all(line.as_bytes())
            .map_err(|e| Error::io(&path, e))
    }

    /// A crash mid-append can leave a final line without its newline. Appending to it
    /// would glue two records together and corrupt the session for good, so the partial
    /// line is cut off first (or just terminated, if it is in fact a complete record).
    fn repair_tail(path: &Path) -> Result<()> {
        let Ok(mut f) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        else {
            return Ok(());
        };
        let io = |e| Error::io(path, e);
        let len = f.metadata().map_err(io)?.len();
        if len == 0 {
            return Ok(());
        }
        let mut last = [0u8; 1];
        f.seek(SeekFrom::Start(len - 1)).map_err(io)?;
        f.read_exact(&mut last).map_err(io)?;
        if last[0] == b'\n' {
            return Ok(());
        }
        let mut bytes = Vec::new();
        f.seek(SeekFrom::Start(0)).map_err(io)?;
        f.read_to_end(&mut bytes).map_err(io)?;
        let start = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        if serde_json::from_slice::<Record>(&bytes[start..]).is_ok() {
            f.seek(SeekFrom::End(0)).map_err(io)?;
            f.write_all(b"\n").map_err(io)?;
        } else {
            eprintln!(
                "warning: {}: dropping {} bytes of a truncated trailing record before appending",
                path.display(),
                bytes.len() - start
            );
            f.set_len(start as u64).map_err(io)?;
        }
        Ok(())
    }

    /// Complete records plus an optional warning about a skipped truncated final line.
    ///
    /// Only an unterminated, unparseable *last* line is tolerated (an interrupted
    /// append); a bad line anywhere else is real corruption and stays an error.
    fn read_records(&self, id: &str) -> Result<(Vec<Record>, Option<String>)> {
        let path = self.path(id)?;
        let text = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        let text = String::from_utf8_lossy(&text);
        let terminated = text.ends_with('\n');
        let lines: Vec<&str> = text.lines().collect();
        let mut out = Vec::new();
        let mut warning = None;
        for (i, line) in lines.iter().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Record>(line) {
                Ok(rec) => out.push(rec),
                Err(_) if i + 1 == lines.len() && !terminated => {
                    warning = Some(format!(
                        "{}:{}: ignoring truncated trailing line ({} bytes)",
                        path.display(),
                        i + 1,
                        line.len()
                    ));
                }
                Err(e) => return Err(Error::Session(format!("{}:{}: {e}", path.display(), i + 1))),
            }
        }
        Ok((out, warning))
    }

    /// Load all complete records. A truncated trailing line is skipped with a warning
    /// on stderr.
    pub fn load_records(&self, id: &str) -> Result<Vec<Record>> {
        let (records, warning) = self.read_records(id)?;
        if let Some(w) = warning {
            eprintln!("warning: {w}");
        }
        Ok(records)
    }

    pub fn load(&self, id: &str) -> Result<Vec<Message>> {
        Ok(self
            .load_records(id)?
            .into_iter()
            .map(|r| r.message)
            .collect())
    }

    /// The name set with `rename`, if any.
    pub fn title(&self, id: &str) -> Result<Option<String>> {
        let path = self.meta_path(id)?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(&path, e)),
        };
        let meta: Meta = serde_json::from_str(&text)
            .map_err(|e| Error::Session(format!("{}: {e}", path.display())))?;
        Ok(Some(meta.title))
    }

    /// Give an existing session a title (trimmed; 1-200 characters, no control
    /// characters). The transcript file itself is left untouched.
    pub fn rename(&self, id: &str, title: &str) -> Result<()> {
        let path = self.path(id)?;
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::Session("title is empty".into()));
        }
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(Error::Session(format!(
                "title is longer than {MAX_TITLE_CHARS} characters"
            )));
        }
        if title.chars().any(char::is_control) {
            return Err(Error::Session("title contains control characters".into()));
        }
        if !path.exists() {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        let meta_path = self.meta_path(id)?;
        let body = serde_json::to_string(&Meta {
            title: title.to_string(),
        })
        .map_err(|e| Error::Session(e.to_string()))?;
        self.write_private(&meta_path, &format!("{id}.meta.json.tmp"), &body)
    }

    /// Write `body` to `path` through a `0600` temp file in the session directory.
    fn write_private(&self, path: &Path, tmp_name: &str, body: &str) -> Result<()> {
        std::fs::create_dir_all(&self.dir).map_err(|e| Error::io(&self.dir, e))?;
        let tmp = self.dir.join(tmp_name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let written = opts
            .open(&tmp)
            .and_then(|mut f| f.write_all(body.as_bytes()));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::io(&tmp, e));
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Error::io(path, e)
        })
    }

    /// The session's stored memory. `Ok(None)` if there is none; an error if the file is
    /// unreadable, too large or not valid JSON of the expected shape. The content is not
    /// validated here: see [`Memory::validate`] and [`usable_memory`](Self::usable_memory).
    pub fn memory(&self, id: &str) -> Result<Option<Memory>> {
        let path = self.memory_path(id)?;
        let mut f = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(&path, e)),
        };
        let len = f.metadata().map_err(|e| Error::io(&path, e))?.len();
        if len > MAX_MEMORY_FILE_BYTES {
            return Err(Error::Session(format!(
                "{}: larger than {MAX_MEMORY_FILE_BYTES} bytes",
                path.display()
            )));
        }
        let mut text = String::new();
        f.read_to_string(&mut text)
            .map_err(|e| Error::io(&path, e))?;
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| Error::Session(format!("{}: {e}", path.display())))
    }

    /// The stored memory if it exists and passes [`Memory::validate`]; a missing,
    /// unreadable, corrupt or invalid file is treated as no memory.
    pub fn usable_memory(&self, id: &str) -> Option<Memory> {
        self.memory(id)
            .ok()
            .flatten()
            .filter(|m| m.validate().is_ok())
    }

    /// Store `memory` for an existing session, replacing any earlier one (`0600`, written
    /// through a temp file and renamed). The transcript is never touched. Invalid memory
    /// is refused.
    pub fn save_memory(&self, id: &str, memory: &Memory) -> Result<()> {
        let path = self.memory_path(id)?;
        memory.validate().map_err(Error::Session)?;
        if !self.exists(id) {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        let body = serde_json::to_string(memory).map_err(|e| Error::Session(e.to_string()))?;
        self.write_private(&path, &format!("{id}.memory.json.tmp"), &body)
    }

    /// Remove a session's transcript, title and memory. Errors if it does not exist.
    pub fn delete(&self, id: &str) -> Result<()> {
        let path = self.path(id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::Session(format!("no such session {id:?}")))
            }
            Err(e) => return Err(Error::io(&path, e)),
        }
        for sidecar in [
            self.meta_path(id)?,
            self.memory_path(id)?,
            self.lock_path(id)?,
        ] {
            match std::fs::remove_file(&sidecar) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io(&sidecar, e)),
            }
        }
        Ok(())
    }

    /// Ids of sessions a retention policy would delete: those whose last activity is older than `keep_days` days, plus all but the newest
    /// `keep_count`. A limit of 0 is disabled; both 0 selects nothing. Last activity is
    /// the final record's timestamp, or the file's mtime if the file has no readable
    /// record (so corrupt transcripts can still be pruned). Nothing is deleted here.
    pub fn prune_candidates(
        &self,
        keep_days: u64,
        keep_count: usize,
        now_ms: u64,
    ) -> Result<Vec<String>> {
        if keep_days == 0 && keep_count == 0 {
            return Ok(Vec::new());
        }
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::io(&self.dir, e)),
        };
        let mut sessions: Vec<(u64, String)> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if validate_id(id).is_err() {
                continue;
            }
            let from_records = self
                .read_records(id)
                .ok()
                .and_then(|(r, _)| r.last().map(|r| r.ts));
            let last = from_records.unwrap_or_else(|| {
                entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as u64)
            });
            sessions.push((last, id.to_string()));
        }
        sessions.sort_by(|a, b| b.cmp(a));
        let cutoff = now_ms.saturating_sub(keep_days.saturating_mul(86_400_000));
        Ok(sessions
            .into_iter()
            .enumerate()
            .filter(|(i, (last, _))| {
                (keep_count > 0 && *i >= keep_count) || (keep_days > 0 && *last < cutoff)
            })
            .map(|(_, (_, id))| id)
            .collect())
    }

    /// Apply a retention policy unattended, as `[sessions] auto_prune` does at CLI startup.
    /// Mirrors the manual `--force` rule: it deletes only when the policy would remove at
    /// most [`PRUNE_CONFIRM_ABOVE`] sessions, otherwise it deletes nothing and reports
    /// how many it would have removed. With both limits 0 it never deletes. `protect`
    /// (the session about to be resumed) is never deleted, even if it is old.
    pub fn auto_prune(
        &self,
        keep_days: u64,
        keep_count: usize,
        now_ms: u64,
        protect: Option<&str>,
    ) -> Result<AutoPrune> {
        if keep_days == 0 && keep_count == 0 {
            return Ok(AutoPrune::NoLimits);
        }
        let doomed: Vec<String> = self
            .prune_candidates(keep_days, keep_count, now_ms)?
            .into_iter()
            .filter(|id| Some(id.as_str()) != protect)
            .collect();
        if doomed.is_empty() {
            return Ok(AutoPrune::Nothing);
        }
        if doomed.len() > PRUNE_CONFIRM_ABOVE {
            return Ok(AutoPrune::Skipped {
                would_remove: doomed.len(),
            });
        }
        let mut removed = 0;
        let mut failed = 0;
        for id in &doomed {
            match self.delete(id) {
                Ok(()) => removed += 1,
                Err(_) => failed += 1,
            }
        }
        Ok(AutoPrune::Pruned { removed, failed })
    }

    /// The full stored transcript: every request/response turn and tool call, in order.
    /// The system prompt is not stored in sessions, so it is not included. A truncated
    /// trailing line is skipped with a warning on stderr, as when loading.
    pub fn export(&self, id: &str, format: ExportFormat) -> Result<String> {
        let records = self.load_records(id)?;
        let title = self.title(id).ok().flatten();
        match format {
            ExportFormat::Json => export_json(id, title, &records),
            ExportFormat::Markdown => Ok(export_markdown(id, title.as_deref(), &records)),
        }
    }

    /// Sessions sorted newest first. Unreadable files are skipped.
    pub fn list(&self) -> Result<Vec<SessionInfo>> {
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::io(&self.dir, e)),
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok((records, _)) = self.read_records(id) else {
                continue;
            };
            let preview = records
                .iter()
                .find(|r| r.message.role == Role::User)
                .and_then(|r| r.message.content.as_deref())
                .map(|t| {
                    let one_line: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
                    one_line.chars().take(60).collect()
                })
                .unwrap_or_default();
            out.push(SessionInfo {
                title: self.title(id).ok().flatten(),
                id: id.to_string(),
                messages: records.len(),
                updated_ms: records.last().map(|r| r.ts).unwrap_or(0),
                preview,
            });
        }
        out.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(b.id.cmp(&a.id)));
        Ok(out)
    }
}

fn export_json(id: &str, title: Option<String>, records: &[Record]) -> Result<String> {
    let doc = serde_json::json!({
        "format": "rust-agent-session/1",
        "id": id,
        "title": title,
        "messages": records,
    });
    let mut out = serde_json::to_string_pretty(&doc).map_err(|e| Error::Session(e.to_string()))?;
    out.push('\n');
    Ok(out)
}

/// Fence long enough that nothing inside `text` can close it early.
fn fenced(info: &str, text: &str) -> String {
    let (mut run, mut longest) = (0usize, 0usize);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    let nl = if text.ends_with('\n') { "" } else { "\n" };
    format!("{fence}{info}\n{text}{nl}{fence}\n")
}

fn export_markdown(id: &str, title: Option<&str>, records: &[Record]) -> String {
    use std::collections::HashMap;
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "# {}\n", title.unwrap_or(id).replace('\n', " "));
    let _ = writeln!(out, "- Session: `{id}`");
    let _ = writeln!(out, "- Messages: {}", records.len());
    if let Some(first) = records.first() {
        let _ = writeln!(out, "- Started: {} UTC", format_utc(first.ts));
    }
    out.push_str(
        "\n_The system prompt is not stored in sessions, so it is not part of this transcript._\n",
    );

    let mut tool_names: HashMap<&str, &str> = HashMap::new();
    for r in records {
        for c in &r.message.tool_calls {
            tool_names.insert(&c.id, &c.function.name);
        }
    }
    let mut answered: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for r in records {
        if let Some(id) = r.message.tool_call_id.as_deref() {
            answered.insert(id);
        }
    }

    for (i, r) in records.iter().enumerate() {
        let m = &r.message;
        let who = match m.role {
            Role::System => "System".to_string(),
            Role::User => "User".to_string(),
            Role::Assistant => "Assistant".to_string(),
            Role::Tool => {
                let name = m
                    .tool_call_id
                    .as_deref()
                    .and_then(|c| tool_names.get(c).copied())
                    .unwrap_or("unknown tool");
                format!("Tool result: {name}")
            }
        };
        let _ = writeln!(out, "\n## {}. {who} ({} UTC)\n", i + 1, format_utc(r.ts));
        match (m.role, m.content.as_deref()) {
            (Role::Tool, content) => {
                out.push_str(&fenced("", content.unwrap_or("")));
            }
            (_, Some(text)) if !text.is_empty() => {
                out.push_str(text);
                out.push('\n');
            }
            _ => {}
        }
        for c in &m.tool_calls {
            let args = &c.function.arguments;
            let _ = writeln!(
                out,
                "\n**Tool call** `{}` (id `{}`){}\n",
                c.function.name.replace('`', "'"),
                c.id.replace('`', "'"),
                if answered.contains(c.id.as_str()) {
                    ""
                } else {
                    " - no result recorded"
                }
            );
            match serde_json::from_str::<serde_json::Value>(args) {
                Ok(v) => out.push_str(&fenced(
                    "json",
                    &serde_json::to_string_pretty(&v).unwrap_or_else(|_| args.clone()),
                )),
                Err(_) => out.push_str(&fenced("", args)),
            }
        }
    }
    out
}

/// Format unix milliseconds as `YYYY-MM-DD HH:MM` (UTC).
pub fn format_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{FunctionCall, ToolCall};

    #[test]
    fn append_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let id = store.new_id();
        assert!(!store.exists(&id));
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: "{\"path\":\"a\"}".into(),
            },
        };
        let msgs = vec![
            Message::user("hi\nthere"),
            Message::assistant_tool_calls(None, vec![call]),
            Message::tool_result("c1", "contents"),
            Message::assistant("done"),
        ];
        for m in &msgs {
            store.append(&id, m).unwrap();
        }
        assert!(store.exists(&id));
        assert_eq!(store.load(&id).unwrap(), msgs);
    }

    #[test]
    fn file_is_one_json_object_per_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.append("s1", &Message::user("a")).unwrap();
        store.append("s1", &Message::assistant("b")).unwrap();
        let raw = std::fs::read_to_string(dir.path().join("s1.jsonl")).unwrap();
        assert_eq!(raw.lines().count(), 2);
        for l in raw.lines() {
            serde_json::from_str::<serde_json::Value>(l).unwrap();
        }
    }

    #[test]
    fn list_orders_newest_first_with_preview() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        assert!(SessionStore::new(dir.path().join("missing"))
            .list()
            .unwrap()
            .is_empty());
        store
            .append("old", &Message::user("first  question"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        store.append("new", &Message::user("second")).unwrap();
        store.append("new", &Message::assistant("reply")).unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "x").unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "new");
        assert_eq!(list[0].messages, 2);
        assert_eq!(list[1].preview, "first question");
    }

    fn write_session(dir: &Path, id: &str, ts: u64) {
        let line = format!(r#"{{"ts":{ts},"message":{{"role":"user","content":"x"}}}}"#);
        std::fs::write(dir.join(format!("{id}.jsonl")), line + "\n").unwrap();
    }

    #[test]
    fn prune_candidates_by_age_and_count() {
        const DAY: u64 = 86_400_000;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let now = 100 * DAY;
        write_session(dir.path(), "fresh", now - DAY);
        write_session(dir.path(), "mid", now - 10 * DAY);
        write_session(dir.path(), "ancient", now - 60 * DAY);
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();

        assert!(store.prune_candidates(0, 0, now).unwrap().is_empty());
        assert_eq!(store.prune_candidates(30, 0, now).unwrap(), ["ancient"]);
        assert_eq!(
            store.prune_candidates(5, 0, now).unwrap(),
            ["mid", "ancient"]
        );
        assert_eq!(
            store.prune_candidates(0, 1, now).unwrap(),
            ["mid", "ancient"]
        );
        // Both limits: a session is removed if either one says so.
        assert_eq!(
            store.prune_candidates(30, 2, now).unwrap(),
            ["ancient"],
            "age and count overlap on the same session"
        );
        assert_eq!(
            store.prune_candidates(5, 3, now).unwrap(),
            ["mid", "ancient"]
        );
        assert!(SessionStore::new(dir.path().join("none"))
            .prune_candidates(1, 1, now)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn prune_candidates_fall_back_to_mtime_for_unreadable_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        std::fs::write(dir.path().join("bad.jsonl"), "not json\n").unwrap();
        let far_future = now_ms() + 365 * 86_400_000;
        assert_eq!(store.prune_candidates(1, 0, far_future).unwrap(), ["bad"]);
        assert!(store.prune_candidates(1, 0, now_ms()).unwrap().is_empty());
    }

    #[test]
    fn deleting_pruned_sessions_removes_sidecars_and_spares_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        write_session(dir.path(), "old", 1_000);
        write_session(dir.path(), "new", now_ms());
        store.rename("old", "Old one").unwrap();
        store.rename("new", "New one").unwrap();
        for id in store.prune_candidates(1, 0, now_ms()).unwrap() {
            store.delete(&id).unwrap();
        }
        assert!(!dir.path().join("old.jsonl").exists());
        assert!(!dir.path().join("old.meta.json").exists());
        assert!(dir.path().join("new.jsonl").exists());
        assert_eq!(store.title("new").unwrap().as_deref(), Some("New one"));
    }

    #[test]
    fn auto_prune_deletes_up_to_ten_sessions_and_refuses_more() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let now = now_ms();
        for i in 0..12 {
            write_session(dir.path(), &format!("s{i:02}"), now - i);
        }
        // keep 2 of 12: exactly 10 would go, which is allowed.
        assert_eq!(
            store.auto_prune(0, 2, now, None).unwrap(),
            AutoPrune::Pruned {
                removed: 10,
                failed: 0
            }
        );
        assert_eq!(store.list().unwrap().len(), 2);

        for i in 0..11 {
            write_session(dir.path(), &format!("t{i:02}"), now - 1000 - i);
        }
        // 13 sessions, keep 2: 11 would go, more than the limit, so nothing is deleted.
        assert_eq!(
            store.auto_prune(0, 2, now, None).unwrap(),
            AutoPrune::Skipped { would_remove: 11 }
        );
        assert_eq!(store.list().unwrap().len(), 13);
    }

    #[test]
    fn auto_prune_never_runs_without_a_limit_and_reports_nothing_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        write_session(dir.path(), "old", 1_000);
        assert_eq!(
            store.auto_prune(0, 0, now_ms(), None).unwrap(),
            AutoPrune::NoLimits
        );
        assert_eq!(
            store.auto_prune(0, 5, now_ms(), None).unwrap(),
            AutoPrune::Nothing
        );
        assert!(dir.path().join("old.jsonl").exists());
    }

    #[test]
    fn auto_prune_spares_the_protected_session_and_removes_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        write_session(dir.path(), "resume-me", 1_000);
        write_session(dir.path(), "stale", 2_000);
        store.rename("stale", "Stale").unwrap();
        assert_eq!(
            store.auto_prune(1, 0, now_ms(), Some("resume-me")).unwrap(),
            AutoPrune::Pruned {
                removed: 1,
                failed: 0
            }
        );
        assert!(dir.path().join("resume-me.jsonl").exists());
        assert!(!dir.path().join("stale.jsonl").exists());
        assert!(!dir.path().join("stale.meta.json").exists());
    }

    #[test]
    fn rejects_path_traversal_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        for bad in ["../x", "a/b", "", "a.b", "x y"] {
            assert!(store.append(bad, &Message::user("x")).is_err(), "{bad}");
            assert!(store.load(bad).is_err());
        }
    }

    #[test]
    fn corrupt_line_reports_location() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        std::fs::write(dir.path().join("bad.jsonl"), "not json\n").unwrap();
        let err = store.load("bad").unwrap_err().to_string();
        assert!(err.contains("bad.jsonl:1"), "{err}");
    }

    fn record_line(m: &Message) -> String {
        let r = Record {
            ts: 1,
            message: m.clone(),
        };
        format!("{}\n", serde_json::to_string(&r).unwrap())
    }

    #[test]
    fn truncated_trailing_line_is_skipped_and_session_loads() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let full = record_line(&Message::user("kept"));
        let cut = record_line(&Message::assistant("lost mid-write"));
        let partial = &cut[..cut.len() / 2];
        std::fs::write(dir.path().join("t.jsonl"), format!("{full}{partial}")).unwrap();
        let (records, warning) = store.read_records("t").unwrap();
        assert_eq!(records.len(), 1);
        assert!(warning.unwrap().contains("t.jsonl:2"));
        assert_eq!(store.load("t").unwrap(), vec![Message::user("kept")]);
        let info = store.list().unwrap();
        assert_eq!((info[0].messages, info[0].preview.as_str()), (1, "kept"));
    }

    #[test]
    fn appending_after_a_truncated_line_keeps_the_session_loadable() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let full = record_line(&Message::user("one"));
        let partial = "{\"ts\":2,\"message\":{\"role\":\"assi";
        std::fs::write(dir.path().join("t.jsonl"), format!("{full}{partial}")).unwrap();
        store.append("t", &Message::assistant("two")).unwrap();
        assert_eq!(
            store.load("t").unwrap(),
            vec![Message::user("one"), Message::assistant("two")]
        );
        assert!(store.read_records("t").unwrap().1.is_none());
    }

    #[test]
    fn complete_final_record_without_newline_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let line = record_line(&Message::user("a"));
        std::fs::write(dir.path().join("t.jsonl"), line.trim_end()).unwrap();
        assert_eq!(store.load("t").unwrap().len(), 1);
        store.append("t", &Message::assistant("b")).unwrap();
        assert_eq!(store.load("t").unwrap().len(), 2);
    }

    #[test]
    fn corruption_before_the_last_line_is_still_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let good = record_line(&Message::user("a"));
        std::fs::write(dir.path().join("t.jsonl"), format!("garbage\n{good}")).unwrap();
        assert!(store.load("t").is_err());
        // A malformed last line that *was* newline-terminated is not a truncated write.
        std::fs::write(dir.path().join("u.jsonl"), format!("{good}garbage\n")).unwrap();
        assert!(store.load("u").is_err());
    }

    #[test]
    fn new_ids_are_unique() {
        let store = SessionStore::new("/nonexistent");
        assert_ne!(store.new_id(), store.new_id());
    }

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    fn transcript(store: &SessionStore, id: &str) {
        for m in [
            Message::user("list the files"),
            Message::assistant_tool_calls(
                Some("looking".into()),
                vec![
                    call("c1", "shell", "{\"cmd\":\"ls\"}"),
                    call("c2", "never_ran", "not json"),
                ],
            ),
            Message::tool_result("c1", "a.txt\n```\nb.txt"),
            Message::assistant("two files"),
        ] {
            store.append(id, &m).unwrap();
        }
    }

    #[test]
    fn utc_formatting() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(1_709_210_096_000), "2024-02-29 12:34");
    }

    #[test]
    fn rename_sets_title_without_touching_the_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.append("s1", &Message::user("hello")).unwrap();
        let before = std::fs::read(dir.path().join("s1.jsonl")).unwrap();
        assert_eq!(store.title("s1").unwrap(), None);
        store.rename("s1", "  Trip planning  ").unwrap();
        store.rename("s1", "Trip planning 2").unwrap();
        assert_eq!(
            store.title("s1").unwrap().as_deref(),
            Some("Trip planning 2")
        );
        assert_eq!(std::fs::read(dir.path().join("s1.jsonl")).unwrap(), before);
        let info = &store.list().unwrap()[0];
        assert_eq!(info.title.as_deref(), Some("Trip planning 2"));
        assert_eq!(info.label(), "Trip planning 2");
        assert_eq!(info.preview, "hello");
        // Appending keeps the title.
        store.append("s1", &Message::assistant("hi")).unwrap();
        assert_eq!(
            store.list().unwrap()[0].title.as_deref(),
            Some("Trip planning 2")
        );
        assert_eq!(store.list().unwrap().len(), 1, "sidecar is not a session");
    }

    #[test]
    fn rename_rejects_bad_titles_and_unknown_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.append("s1", &Message::user("x")).unwrap();
        for bad in ["", "   ", "a\nb", "a\u{1b}[31m", &"x".repeat(201)] {
            assert!(store.rename("s1", bad).is_err(), "{bad:?}");
        }
        assert!(store.rename("missing", "t").is_err());
        assert!(!dir.path().join("missing.meta.json").exists());
        assert!(store.rename("../s1", "t").is_err());
        assert_eq!(store.title("s1").unwrap(), None);
    }

    #[test]
    fn delete_removes_transcript_and_title() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.append("s1", &Message::user("x")).unwrap();
        store.append("s2", &Message::user("y")).unwrap();
        store.rename("s1", "t").unwrap();
        store.delete("s1").unwrap();
        assert!(!store.exists("s1"));
        assert!(!dir.path().join("s1.meta.json").exists());
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(store.exists("s2"));
        assert!(store.delete("s1").is_err(), "already gone");
        assert!(store.delete("../s2").is_err());
        assert!(store.exists("s2"));
        // A new session reusing the id does not inherit the old title.
        store.append("s1", &Message::user("again")).unwrap();
        assert_eq!(store.title("s1").unwrap(), None);
    }

    #[test]
    fn json_export_is_the_complete_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        transcript(&store, "s1");
        store.rename("s1", "Files").unwrap();
        let text = store.export("s1", ExportFormat::Json).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["format"], "rust-agent-session/1");
        assert_eq!(v["id"], "s1");
        assert_eq!(v["title"], "Files");
        let msgs = v["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert!(msgs.iter().all(|m| m["ts"].as_u64().is_some()));
        assert_eq!(msgs[0]["message"]["role"], "user");
        assert_eq!(
            msgs[1]["message"]["tool_calls"][0]["function"]["name"],
            "shell"
        );
        assert_eq!(msgs[1]["message"]["tool_calls"][1]["id"], "c2");
        assert_eq!(msgs[2]["message"]["tool_call_id"], "c1");
        assert_eq!(msgs[2]["message"]["content"], "a.txt\n```\nb.txt");
        let parsed: Vec<Message> = msgs
            .iter()
            .map(|m| serde_json::from_value(m["message"].clone()).unwrap())
            .collect();
        assert_eq!(parsed, store.load("s1").unwrap());
    }

    #[test]
    fn markdown_export_shows_turns_calls_and_results() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        transcript(&store, "s1");
        let md = store.export("s1", ExportFormat::Markdown).unwrap();
        assert!(md.starts_with("# s1\n"), "{md}");
        assert!(md.contains("- Messages: 4"));
        assert!(md.contains("## 1. User (") && md.contains("list the files"));
        assert!(md.contains("## 2. Assistant (") && md.contains("looking"));
        assert!(md.contains("**Tool call** `shell` (id `c1`)\n"));
        assert!(md.contains("\"cmd\": \"ls\""));
        assert!(md.contains("## 3. Tool result: shell ("));
        assert!(md.contains("**Tool call** `never_ran` (id `c2`) - no result recorded"));
        assert!(md.contains("not json"));
        assert!(md.contains("## 4. Assistant (") && md.contains("two files"));
        // The result contains a ``` line, so its fence must be longer.
        assert!(md.contains("````\na.txt\n```\nb.txt\n````"), "{md}");
        assert!(md.contains("system prompt is not stored"));
    }

    #[test]
    fn markdown_export_uses_the_title_and_survives_a_truncated_tail() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.append("s1", &Message::user("kept")).unwrap();
        store.rename("s1", "My chat").unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("s1.jsonl"))
            .unwrap();
        f.write_all(b"{\"ts\":1,\"mess").unwrap();
        let md = store.export("s1", ExportFormat::Markdown).unwrap();
        assert!(md.starts_with("# My chat\n") && md.contains("kept"));
        assert!(md.contains("- Messages: 1"));
        assert!(store.export("nope", ExportFormat::Json).is_err());
    }

    fn memory(summary: &str, turns: usize, messages: usize) -> Memory {
        Memory {
            summary: summary.into(),
            covered_turns: turns,
            covered_messages: messages,
            generated_at_ms: 42,
            input_cut: false,
        }
    }

    #[test]
    fn memory_round_trips_in_its_documented_shape_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        assert_eq!(store.memory("s1").unwrap(), None);
        store.append("s1", &Message::user("x")).unwrap();
        let m = memory("they like tea", 2, 5);
        store.save_memory("s1", &m).unwrap();
        assert_eq!(store.memory("s1").unwrap(), Some(m.clone()));
        assert_eq!(store.usable_memory("s1"), Some(m));
        let raw: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("s1.memory.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["summary"], "they like tea");
        assert_eq!(raw["covered_turns"], 2);
        assert_eq!(raw["covered_messages"], 5);
        assert_eq!(raw["generated_at_ms"], 42);
        assert_eq!(store.list().unwrap().len(), 1, "sidecar is not a session");
        assert!(!dir.path().join("s1.memory.json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = dir.path().join("s1.memory.json").metadata().unwrap();
            assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        }
        store.save_memory("s1", &memory("newer", 3, 7)).unwrap();
        assert_eq!(store.usable_memory("s1").unwrap().summary, "newer");
    }

    #[test]
    fn memory_validation_caps_and_rejects_nonsense() {
        let long_ok = "a".repeat(MEMORY_SUMMARY_MAX_CHARS);
        assert!(memory(&long_ok, 1, 2).validate().is_ok());
        let too_long = "a".repeat(MEMORY_SUMMARY_MAX_CHARS + 1);
        assert!(memory(&too_long, 1, 2).validate().is_err());
        for bad in [
            memory("", 1, 2),
            memory("  \n", 1, 2),
            memory(" padded ", 1, 2),
            memory("ok", 0, 0),
            memory("ok", 3, 2),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.append("s1", &Message::user("x")).unwrap();
        assert!(store.save_memory("s1", &memory("", 1, 2)).is_err());
        assert!(store.save_memory("nope", &memory("ok", 1, 2)).is_err());
        assert!(store.save_memory("../s1", &memory("ok", 1, 2)).is_err());
        assert!(!dir.path().join("s1.memory.json").exists());
        assert!(!dir.path().join("nope.memory.json").exists());
    }

    #[test]
    fn invalid_or_corrupt_memory_files_are_not_usable() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let path = dir.path().join("s1.memory.json");
        let cases = [
            "not json".to_string(),
            r#"{"summary":"x"}"#.to_string(),
            r#"{"summary":"  ","covered_turns":1,"covered_messages":2,"generated_at_ms":1}"#
                .to_string(),
            format!(
                r#"{{"summary":"{}","covered_turns":1,"covered_messages":2,"generated_at_ms":1}}"#,
                "a".repeat(MEMORY_SUMMARY_MAX_CHARS + 1)
            ),
            " ".repeat(70 * 1024),
        ];
        for body in cases {
            std::fs::write(&path, body).unwrap();
            assert_eq!(store.usable_memory("s1"), None);
        }
        assert!(store.memory("../s1").is_err());
        assert_eq!(store.usable_memory("../s1"), None);
    }

    #[test]
    fn memory_is_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.append("a", &Message::user("x")).unwrap();
        store.append("b", &Message::user("y")).unwrap();
        store.save_memory("a", &memory("only a", 1, 2)).unwrap();
        assert!(store.usable_memory("a").is_some());
        assert_eq!(store.usable_memory("b"), None);
    }

    #[test]
    fn delete_and_prune_remove_the_memory_sidecar_too() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        write_session(dir.path(), "old", 1_000);
        write_session(dir.path(), "new", now_ms());
        write_session(dir.path(), "gone", now_ms());
        for id in ["old", "new", "gone"] {
            store.save_memory(id, &memory("m", 1, 2)).unwrap();
        }
        store.delete("gone").unwrap();
        assert!(!dir.path().join("gone.memory.json").exists());
        for id in store.prune_candidates(1, 0, now_ms()).unwrap() {
            store.delete(&id).unwrap();
        }
        assert!(!dir.path().join("old.jsonl").exists());
        assert!(!dir.path().join("old.memory.json").exists());
        assert!(dir.path().join("new.memory.json").exists());

        write_session(dir.path(), "auto", 1_000);
        store.save_memory("auto", &memory("m", 1, 2)).unwrap();
        store.auto_prune(1, 0, now_ms(), Some("new")).unwrap();
        assert!(!dir.path().join("auto.memory.json").exists());
        assert!(dir.path().join("new.memory.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_lock_excludes_a_second_holder_and_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            SessionStore::new(dir.path().join("s")),
            SessionStore::new(dir.path().join("s")),
        );
        let held = a.lock("shared", std::time::Duration::ZERO).await.unwrap();
        assert_eq!(held.id(), "shared");

        // A second holder (a separate open, so the kernel sees a different holder) is
        // refused at once with a zero wait, and the error names the pid holding it.
        let err = b
            .lock("shared", std::time::Duration::ZERO)
            .await
            .expect_err("the lock must not be handed out twice");
        let text = err.to_string();
        assert!(text.contains("in use by pid"), "{text}");
        assert!(text.contains(&std::process::id().to_string()), "{text}");

        // Released on drop.
        drop(held);
        let again = b
            .lock("shared", std::time::Duration::ZERO)
            .await
            .expect("the lock must be free again once dropped");
        drop(again);

        // Another session is unaffected.
        a.lock("other", std::time::Duration::ZERO).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_lock_gives_up_after_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            SessionStore::new(dir.path().join("s")),
            SessionStore::new(dir.path().join("s")),
        );
        let _held = a.lock("busy", std::time::Duration::ZERO).await.unwrap();
        let started = std::time::Instant::now();
        let err = b
            .lock("busy", std::time::Duration::from_millis(150))
            .await
            .expect_err("must time out");
        assert!(err.to_string().contains("waited 0s"), "{err}");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(150),
            "it must actually wait"
        );
    }

    #[tokio::test]
    async fn deleting_a_session_removes_its_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        write_session(dir.path(), "s1", now_ms());
        store.lock("s1", std::time::Duration::ZERO).await.unwrap();
        assert!(dir.path().join("s1.lock").exists());
        store.delete("s1").unwrap();
        assert!(!dir.path().join("s1.lock").exists());
        assert!(!dir.path().join("s1.jsonl").exists());
    }
}
