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
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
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
}
