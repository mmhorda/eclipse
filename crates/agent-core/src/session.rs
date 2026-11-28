//! Append-only JSONL session storage: one file per session, one record per line.

use crate::error::{Error, Result};
use crate::message::{Message, Role};
use serde::{Deserialize, Serialize};
use std::io::Write;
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
        let mut f = opts.open(&path).map_err(|e| Error::io(&path, e))?;
        f.write_all(line.as_bytes())
            .map_err(|e| Error::io(&path, e))
    }

    pub fn load_records(&self, id: &str) -> Result<Vec<Record>> {
        let path = self.path(id)?;
        let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let mut out = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let rec: Record = serde_json::from_str(line)
                .map_err(|e| Error::Session(format!("{}:{}: {e}", path.display(), i + 1)))?;
            out.push(rec);
        }
        Ok(out)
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
            let Ok(records) = self.load_records(id) else {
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

    #[test]
    fn new_ids_are_unique() {
        let store = SessionStore::new("/nonexistent");
        assert_ne!(store.new_id(), store.new_id());
    }
}
