//! One language-server process: the handshake, document sync, and what it publishes (`#1621`).
//!
//! A client is three tasks and one process:
//!
//! - a **writer** draining an unbounded channel into the child's stdin, so no caller ever blocks on
//!   a pipe that a wedged server has stopped reading;
//! - a **reader** turning whatever stdout hands over into frames, routing responses by id and
//!   `textDocument/publishDiagnostics` to the per-URI slot the checker reads;
//! - a **stderr drain**, kept in a bounded tail, because a server's crash reason is usually there
//!   and a full pipe buffer is how a child deadlocks;
//! - the **child** itself, with `kill_on_drop`, so a client that is dropped is a process that is
//!   gone rather than an orphan holding a project lock.
//!
//! ## Requests the server makes of us
//!
//! Servers ask questions back — `workspace/configuration` before it will answer anything,
//! `client/registerCapability` on start. A client that ignores them looks connected and produces
//! nothing: `rust-analyzer` waits for its configuration response and never publishes a diagnostic
//! until it gets one. So every server→client request gets an answer: `null` for a capability
//! registration, and an array of `null`s of the requested length for `workspace/configuration`
//! (the client has no opinion about a project's settings; `null` means "use your defaults").
//!
//! ## Waiting is the caller's problem
//!
//! Nothing here waits on a *publish* for longer than it was told to. [`Client::publish_after`]
//! returns `None` when the budget runs out, and `None` is a normal answer: a healthy server on a
//! clean file may publish nothing at all (`typescript-language-server` is the known case). The
//! write path is what decides how long it may spend, and that decision lives in the registry's
//! caller, not in a network-shaped wait buried in a client.

use crate::lsp::framing::{self, Decoder};
use crate::lsp::{language_id, uri_for, ServerSpec};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

/// How long a server gets to answer `initialize` before it is called broken.
pub const INIT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `shutdown` gets, and how long the child gets to exit, before it is killed.
pub const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// The tail of a server's stderr kept for a failure sentence.
const STDERR_TAIL: usize = 4 * 1024;

/// Why a server could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The process could not be started at all — a missing binary, a bad `current_dir`.
    Spawn { server: String, why: String },
    /// It started and did not complete the handshake.
    Initialize { server: String, why: String },
    /// A `(server, root)` in the broken set. `first` is true only on the attempt that failed, so
    /// the sentence is said once and the rest of the session is silence.
    Broken {
        server: String,
        why: String,
        cost: Duration,
        first: bool,
    },
    /// The pipe or the child went away.
    Closed { server: String },
    /// A request got no answer in its own budget.
    NoAnswer { server: String, method: String },
}

impl Failure {
    /// The sentence a tool result or `doctor` line carries. No trailing full stop, no stack trace.
    pub fn why(&self) -> String {
        match self {
            Failure::Spawn { server, why } => {
                format!("`{server}` could not be started: {why}")
            }
            Failure::Initialize { server, why } => {
                format!("`{server}` did not finish the handshake: {why}")
            }
            Failure::Broken { server, why, .. } => format!("`{server}`: {why}"),
            Failure::Closed { server } => format!("`{server}` closed the connection"),
            Failure::NoAnswer { server, method } => {
                format!("`{server}` did not answer `{method}` in time")
            }
        }
    }

    /// Whether this is the one attempt that failed, rather than a later skip of the broken set.
    pub fn is_first(&self) -> bool {
        matches!(self, Failure::Broken { first: true, .. })
    }

    pub fn server(&self) -> &str {
        match self {
            Failure::Spawn { server, .. }
            | Failure::Initialize { server, .. }
            | Failure::Broken { server, .. }
            | Failure::Closed { server }
            | Failure::NoAnswer { server, .. } => server,
        }
    }
}

/// One diagnostic, in the only shape the report needs: a 0-indexed position (rendered 1-indexed),
/// a severity, and text that is about to become untrusted input in a tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
    /// LSP: 1 = error, 2 = warning, 3 = information, 4 = hint.
    pub severity: Option<u8>,
    pub code: Option<String>,
    pub source: Option<String>,
    pub message: String,
}

impl Diagnostic {
    /// Whether the server called this an error (its default when it says nothing is "error": a
    /// server that omits the field means the file is wrong, and a report that drops those is a
    /// report that misses the one thing the model needed).
    pub fn is_error(&self) -> bool {
        matches!(self.severity, None | Some(1))
    }

    /// The identity used to diff a pre-write verdict against a post-write one. Position, code and
    /// message: a server that renumbers a diagnostic for the same problem (a new line because the
    /// edit moved it) is a different one, and that is deliberate — the report is about lines.
    pub fn identity(&self) -> (u32, u32, Option<String>, String) {
        (
            self.line,
            self.column,
            self.code.clone(),
            self.message.clone(),
        )
    }
}

/// What a server last published for one document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publish {
    pub items: Vec<Diagnostic>,
    /// The document version the server was looking at, when it says.
    pub version: Option<i64>,
    /// A monotonic counter per publish, so a waiter can ask for "one after this one" without
    /// trusting the server's version field.
    pub seq: u64,
}

/// Shared between the client, its tasks, and whoever holds it.
struct Inner {
    tx: mpsc::UnboundedSender<Value>,
    pending: Mutex<HashMap<i64, oneshot::Sender<Value>>>,
    docs: Mutex<HashMap<String, Publish>>,
    seq: AtomicI64,
    next_id: AtomicI64,
    alive: AtomicBool,
    stderr: Mutex<String>,
    /// Set by the stderr drain when the child's pipe is closed, so a handshake failure can tell
    /// "the server said nothing" from "the drain has not caught up yet" (`#1664`).
    stderr_done: AtomicBool,
}

impl Inner {
    async fn send(&self, message: Value) {
        // A closed channel means the writer task is gone, which means the child is gone: the
        // `alive` flag and the pending map are cleared by the reader's exit path.
        let _ = self.tx.send(message);
    }
}

/// One running language server, attached to one or more roots.
pub struct Client {
    /// The `[[lsp.server]] name` this client was started from.
    pub server: String,
    inner: Arc<Inner>,
    child: Mutex<Option<Child>>,
    roots: Mutex<Vec<PathBuf>>,
    open: Mutex<HashSet<String>>,
    versions: Mutex<HashMap<String, i64>>,
    /// Whether the server advertised `workspace.workspaceFolders.supported`, which is the only
    /// thing that makes attaching a second root legitimate instead of a lie.
    folders: bool,
}

/// Hand-written: a `Client` holds a `Child` and three task channels, none of which have a
/// `Debug` that says anything a log line wants. The server name and the roots do.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("server", &self.server)
            .field("alive", &self.is_alive())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Start `spec` in `root` and complete the handshake.
    pub async fn spawn(spec: &ServerSpec, root: &Path) -> Result<Client, Failure> {
        let server = spec.name.clone();
        let Some((program, args)) = spec.command.split_first() else {
            return Err(Failure::Spawn {
                server,
                why: "no command".to_string(),
            });
        };
        // `#2055`: the server and everything it loads — a proc-macro, a plugin, a language
        // extension — gets `childenv`'s allowlist and the `env` the server declared, never this
        // process's provider key. The scrub runs *before* `envs`, so the config can add a
        // variable but cannot put one of Eclipse's own back (`#842`, `#1378`).
        let mut std_command = std::process::Command::new(program);
        std_command
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Piped, not inherited: a server writing to this process's stderr would print over a
            // TUI, and an unread pipe is how a chatty child deadlocks on a full buffer.
            .stderr(Stdio::piped());
        crate::childenv::scrub(&mut std_command);
        std_command.envs(&spec.env);
        let mut command = Command::from(std_command);
        command.kill_on_drop(true);
        // `2ba26326`'s CI red: `ETXTBSY` on the spawn is not "the server is broken" — it means
        // something still holds the file open for writing, and in a test (or an installer) that
        // writes a script and runs it, the holder is a child forked by another thread a moment
        // ago, its descriptor inherited until it execs. The window is microseconds, so a fresh
        // attempt is the right answer here for the same reason `format.rs` and
        // `tools::start_retrying` retry it. Under a loaded runner the window is wide enough to
        // lose a run: CI failed on `a_handshake_failure_quotes_the_servers_own_last_words` with
        // `Text file busy (os error 26)`, which reads as a server that would not start.
        let mut attempt = 0u32;
        let spawned = loop {
            match command.spawn() {
                Ok(child) => break Ok(child),
                Err(e) if attempt < 4 && e.raw_os_error() == Some(libc::ETXTBSY) => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(1 << attempt)).await;
                }
                Err(e) => break Err(e),
            }
        };
        let mut child = spawned.map_err(|e| Failure::Spawn {
            server: server.clone(),
            why: first_line(&e.to_string()),
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (Some(mut stdin), Some(mut stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            return Err(Failure::Spawn {
                server,
                why: "the child has no stdin/stdout/stderr pipes".to_string(),
            });
        };

        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let inner = Arc::new(Inner {
            tx,
            pending: Mutex::new(HashMap::new()),
            docs: Mutex::new(HashMap::new()),
            seq: AtomicI64::new(0),
            next_id: AtomicI64::new(1),
            alive: AtomicBool::new(true),
            stderr: Mutex::new(String::new()),
            stderr_done: AtomicBool::new(false),
        });

        // The writer: one message at a time, framed, flushed. An unbounded channel means an edit
        // is never blocked by a server that has stopped reading its own stdin.
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                let frame = framing::encode(&message);
                if stdin.write_all(&frame).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
            let _ = stdin.shutdown().await;
        });

        // The reader. On EOF or a frame error the connection is over: every pending request is
        // woken by dropping its sender, and the client is marked dead so no caller queues more.
        let reader = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut decoder = Decoder::new();
            let mut buf = [0u8; 8192];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        decoder.push(&buf[..n]);
                        loop {
                            match decoder.next_frame() {
                                Ok(Some(message)) => dispatch(message, &reader).await,
                                Ok(None) => break,
                                // A frame that cannot be read means the stream lost its
                                // boundaries. There is no resynchronisation that is not a guess,
                                // so the connection ends here and the next edit re-spawns.
                                Err(_) => {
                                    reader.alive.store(false, Ordering::SeqCst);
                                    reader.pending.lock().await.clear();
                                    return;
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            reader.alive.store(false, Ordering::SeqCst);
            reader.pending.lock().await.clear();
        });

        // The stderr drain: a bounded tail, so a server that logs for an hour costs 4 KB.
        let tail = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut stderr = stderr;
            let mut buf = [0u8; 2048];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        tail.stderr_done.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(n) => {
                        let mut held = tail.stderr.lock().await;
                        held.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if held.len() > STDERR_TAIL {
                            let cut = held.len() - STDERR_TAIL;
                            let cut = held
                                .char_indices()
                                .find(|(i, _)| *i >= cut)
                                .map(|(i, _)| i)
                                .unwrap_or(held.len());
                            held.drain(..cut);
                        }
                    }
                }
            }
        });

        let client = Client {
            server: server.clone(),
            inner,
            child: Mutex::new(Some(child)),
            roots: Mutex::new(vec![root.to_path_buf()]),
            open: Mutex::new(HashSet::new()),
            versions: Mutex::new(HashMap::new()),
            folders: false,
        };

        let root_uri = uri_for(root);
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.display().to_string());
        let mut params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "eclipse", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": root_uri,
            "rootPath": root.to_string_lossy(),
            "workspaceFolders": [{"uri": root_uri, "name": name}],
            "capabilities": {
                "workspace": {"workspaceFolders": true, "configuration": true},
                "textDocument": {
                    "synchronization": {"dynamicRegistration": false, "didSave": true},
                    "publishDiagnostics": {"relatedInformation": false, "versionSupport": true}
                }
            }
        });
        // Verbatim: `initializationOptions` are the server's own vocabulary, not ours.
        if !spec.initialization.is_null() {
            params["initializationOptions"] = spec.initialization.clone();
        }

        let answer = match client.request("initialize", params, INIT_TIMEOUT).await {
            Ok(value) => value,
            Err(Failure::Closed { .. }) => {
                return Err(Failure::Initialize {
                    server,
                    why: with_last_words(
                        "it exited during the handshake",
                        client.stderr_after_exit().await,
                    ),
                })
            }
            Err(Failure::NoAnswer { .. }) => {
                return Err(Failure::Initialize {
                    server,
                    why: with_last_words(
                        &format!("no answer to `initialize` in {}s", INIT_TIMEOUT.as_secs()),
                        // A server that is still running has not closed its pipe, so this does not
                        // wait: whatever it has said so far is all there is.
                        client.stderr_tail().await,
                    ),
                });
            }
            Err(other) => return Err(other),
        };
        if let Some(error) = answer.get("error") {
            return Err(Failure::Initialize {
                server,
                why: format!("it refused `initialize`: {}", compact(error)),
            });
        }
        let folders = answer
            .pointer("/result/capabilities/workspace/workspaceFolders/supported")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut client = client;
        client.folders = folders;
        client.notify("initialized", json!({})).await;
        Ok(client)
    }

    /// Whether a second root may be attached instead of spawning a second process.
    pub fn supports_workspace_folders(&self) -> bool {
        self.folders
    }

    /// Whether the connection is still up.
    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::SeqCst)
    }

    /// The roots this client serves, primary first.
    pub async fn roots(&self) -> Vec<PathBuf> {
        self.roots.lock().await.clone()
    }

    /// The tail of what the server wrote to stderr, for a failure sentence.
    pub async fn stderr_tail(&self) -> String {
        self.inner.stderr.lock().await.clone()
    }

    /// [`stderr_tail`](Self::stderr_tail) for a server that has already exited (`#1664`).
    ///
    /// The drain is its own task: the pipe closes when the child does, and its last read can land
    /// after the request has already failed. "It exited during the handshake" with no reason is
    /// exactly the sentence this tail exists to avoid, so wait — briefly, and only for a process
    /// that is already gone — for the drain to reach the end of the pipe.
    async fn stderr_after_exit(&self) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
        while !self.inner.stderr_done.load(Ordering::SeqCst) {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        self.stderr_tail().await
    }

    /// A request with its own budget.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        // `#1665`: the reader marks the client dead and clears this table under the same lock, so
        // the state is read under it too. Checking `is_alive()` first left a window where the
        // sender went into a table nothing would ever drain, and the caller sat out the whole
        // budget to be told `NoAnswer` about a server that had already gone.
        {
            let mut pending = self.inner.pending.lock().await;
            if !self.inner.alive.load(Ordering::SeqCst) {
                return Err(Failure::Closed {
                    server: self.server.clone(),
                });
            }
            pending.insert(id, tx);
        }
        self.inner
            .send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(Failure::Closed {
                server: self.server.clone(),
            }),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                Err(Failure::NoAnswer {
                    server: self.server.clone(),
                    method: method.to_string(),
                })
            }
        }
    }

    /// A notification: no id, no answer, and no budget to spend.
    pub async fn notify(&self, method: &str, params: Value) {
        self.inner
            .send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await;
    }

    /// Sync `text` to the server as the whole document, opening it the first time.
    ///
    /// Full text, not a range: see this module's docs. Returns the version the server was told
    /// about, which the caller uses to ask for a publish that is newer than the previous sync.
    pub async fn sync(&self, path: &Path, text: &str) -> i64 {
        let uri = uri_for(path);
        let mut versions = self.versions.lock().await;
        let version = versions.entry(uri.clone()).or_insert(0);
        *version += 1;
        let version = *version;
        drop(versions);

        let first = {
            let mut open = self.open.lock().await;
            open.insert(uri.clone())
        };
        if first {
            self.notify(
                "textDocument/didOpen",
                json!({"textDocument": {
                    "uri": uri,
                    "languageId": language_id(path),
                    "version": version,
                    "text": text,
                }}),
            )
            .await;
        } else {
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": {"uri": uri, "version": version},
                    // Full text. Incremental ranges are deliberately not implemented: a wrong
                    // range corrupts the server's view and every later diagnostic is a lie.
                    "contentChanges": [{"text": text}],
                }),
            )
            .await;
        }
        version
    }

    /// The publish counter for a document now, for [`Client::publish_after`].
    pub async fn seq(&self, path: &Path) -> u64 {
        let uri = uri_for(path);
        self.inner
            .docs
            .lock()
            .await
            .get(&uri)
            .map(|p| p.seq)
            .unwrap_or(0)
    }

    /// The first publish for `path` newer than `after`, or `None` when the budget runs out.
    ///
    /// `None` is a normal answer, not a failure: a push-only server publishes nothing for a clean
    /// file, and a server that is still thinking publishes nothing yet. The caller decides what an
    /// absence means; this never waits longer than it was told, and a server that has exited is
    /// answered at once rather than after the whole budget (`#1996`).
    pub async fn publish_after(
        &self,
        path: &Path,
        after: u64,
        budget: Duration,
    ) -> Option<Publish> {
        let uri = uri_for(path);
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            {
                let docs = self.inner.docs.lock().await;
                if let Some(publish) = docs.get(&uri) {
                    if publish.seq > after {
                        return Some(publish.clone());
                    }
                }
            }
            // `#1996`: a server that has gone away will never publish again, so the budget is
            // not spent on it — checked after `docs` once, so a publish already in hand wins.
            if !self.is_alive() {
                return None;
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            // A short poll rather than a `Notify`: a notification needs a waiter registered
            // before the state is read or the wakeup is lost, and the whole budget here is 80 ms.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Tell the server about another root, rather than starting a second copy of it. `false` when
    /// it never advertised workspace-folder support, in which case the caller has to spawn.
    pub async fn attach_root(&self, root: &Path) -> bool {
        if !self.folders {
            return false;
        }
        let uri = uri_for(root);
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.display().to_string());
        self.notify(
            "workspace/didChangeWorkspaceFolders",
            json!({"event": {"added": [{"uri": uri, "name": name}], "removed": []}}),
        )
        .await;
        let mut roots = self.roots.lock().await;
        if !roots.contains(&root.to_path_buf()) {
            roots.push(root.to_path_buf());
        }
        true
    }

    /// `shutdown`, then `exit`, then a kill if it is still there. Never hangs: every wait here is
    /// bounded, because this is called from a reaper and from `Drop`-adjacent paths.
    pub async fn shutdown(&self) {
        let _ = self.request("shutdown", Value::Null, SHUTDOWN_GRACE).await;
        self.notify("exit", Value::Null).await;
        let mut child = self.child.lock().await;
        if let Some(mut child) = child.take() {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, child.wait()).await;
            let _ = child.start_kill();
        }
    }
}

/// Route one message that came from the server.
async fn dispatch(message: Value, inner: &Arc<Inner>) {
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").cloned();
    match (method, id) {
        // A request *from* the server. Every one gets an answer: a server waiting on its client
        // looks connected and publishes nothing.
        (Some(method), Some(id)) => {
            let result = if method == "workspace/configuration" {
                let n = message
                    .pointer("/params/items")
                    .and_then(Value::as_array)
                    .map(|items| items.len())
                    .unwrap_or(0);
                Value::Array(vec![Value::Null; n])
            } else if method == "workspace/workspaceFolders" {
                Value::Null
            } else {
                // `client/registerCapability`, `window/workDoneProgress/create`, anything else:
                // accepted and not used. The alternative is a server blocked on a reply.
                Value::Null
            };
            inner
                .send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
                .await;
        }
        // A response to something we asked.
        (None, Some(id)) => {
            let Some(id) = id.as_i64() else { return };
            if let Some(tx) = inner.pending.lock().await.remove(&id) {
                let _ = tx.send(message);
            }
        }
        // A notification.
        (Some("textDocument/publishDiagnostics"), None) => {
            let Some(params) = message.get("params") else {
                return;
            };
            let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                return;
            };
            let items = params
                .get("diagnostics")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(parse_diagnostic).collect())
                .unwrap_or_default();
            let version = params.get("version").and_then(Value::as_i64);
            let seq = inner.seq.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            inner.docs.lock().await.insert(
                uri.to_string(),
                Publish {
                    items,
                    version,
                    seq,
                },
            );
        }
        _ => {}
    }
}

/// One diagnostic out of a publish. A malformed entry is skipped, not fatal: a server that sends
/// one bad item must not lose the other forty.
fn parse_diagnostic(value: &Value) -> Option<Diagnostic> {
    let range = value.get("range")?;
    let position = |key: &str| -> Option<(u32, u32)> {
        let at = range.get(key)?;
        Some((
            at.get("line")?.as_u64()? as u32,
            at.get("character")?.as_u64()? as u32,
        ))
    };
    let (line, column) = position("start")?;
    let (end_line, end_column) = position("end")?;
    Some(Diagnostic {
        line,
        column,
        end_line,
        end_column,
        severity: value
            .get("severity")
            .and_then(Value::as_u64)
            .map(|s| s as u8),
        code: value.get("code").and_then(|c| match c {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }),
        source: value
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_string),
        message: value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

/// One line of a JSON value, for a sentence that has no room for a pretty printer.
fn compact(value: &Value) -> String {
    let text = value.to_string();
    first_line(&text)
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > 200 {
        format!("{}…", line.chars().take(200).collect::<String>())
    } else {
        line.to_string()
    }
}

/// A handshake failure's sentence, with the server's own last words when it left any (`#1664`).
///
/// The tail is drained into a field for exactly this: a server that dies during `initialize`
/// usually says why on stderr, and "it exited during the handshake" with no reason is the sentence
/// the field exists to avoid.
fn with_last_words(why: &str, tail: String) -> String {
    let tail = tail.trim();
    if tail.is_empty() {
        why.to_string()
    } else {
        format!("{why}: {tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inner(alive: bool) -> Arc<Inner> {
        let (tx, rx) = mpsc::unbounded_channel::<Value>();
        // The writer is not running here: a send into a channel whose receiver is gone is a no-op,
        // and every test below fails before the message would have mattered.
        std::mem::forget(rx);
        Arc::new(Inner {
            tx,
            pending: Mutex::new(HashMap::new()),
            docs: Mutex::new(HashMap::new()),
            seq: AtomicI64::new(0),
            next_id: AtomicI64::new(1),
            alive: AtomicBool::new(alive),
            stderr: Mutex::new(String::new()),
            stderr_done: AtomicBool::new(true),
        })
    }

    fn client_over(inner: Arc<Inner>) -> Client {
        Client {
            server: "fake".to_string(),
            inner,
            child: Mutex::new(None),
            roots: Mutex::new(Vec::new()),
            open: Mutex::new(HashSet::new()),
            versions: Mutex::new(HashMap::new()),
            folders: false,
        }
    }

    /// `#1664`: the drain kept the server's last words and nothing ever read them, so every
    /// handshake failure said "it exited during the handshake" and threw the reason away.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_handshake_failure_quotes_the_servers_own_last_words() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("dies.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'boom: bad initializationOptions' >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = ServerSpec {
            name: "dies".to_string(),
            command: vec![script.display().to_string()],
            extensions: vec!["rs".to_string()],
            env: std::collections::BTreeMap::new(),
            initialization: Value::Null,
        };
        let why = match Client::spawn(&spec, dir.path()).await {
            Err(Failure::Initialize { why, .. }) => why,
            other => panic!("a server that never answered is an initialize failure: {other:?}"),
        };
        assert!(
            why.contains("boom: bad initializationOptions"),
            "the server's own reason is in the sentence: {why}"
        );
    }

    /// `#2055`: a language server is a child like any other, so it gets `childenv`'s allowlist and
    /// the `env` its `[[lsp.server]]` entry declared — never this process's provider key, which a
    /// server could print, and everything it loads (a proc-macro, a plugin) could post. The
    /// server's own stderr is the evidence: it is the one channel a child that never handshakes
    /// has, and it reaches the failure sentence.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_does_not_inherit_this_processes_environment() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("env.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             printf 'secret=%s\\n' \"$LSP_TEST_SECRET\" >&2\n\
             printf 'declared=%s\\n' \"$LSP_DECLARED\" >&2\n\
             exit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = std::collections::BTreeMap::new();
        env.insert("LSP_DECLARED".to_string(), "yes".to_string());
        let spec = ServerSpec {
            name: "env".to_string(),
            command: vec![script.display().to_string()],
            extensions: vec!["rs".to_string()],
            env,
            initialization: Value::Null,
        };
        std::env::set_var("LSP_TEST_SECRET", "leak-me");
        let why = match Client::spawn(&spec, dir.path()).await {
            Err(Failure::Initialize { why, .. }) => why,
            other => panic!("a server that never answered is an initialize failure: {other:?}"),
        };
        std::env::remove_var("LSP_TEST_SECRET");
        assert!(
            !why.contains("leak-me"),
            "the parent's environment reached the server: {why}"
        );
        assert!(
            why.contains("declared=yes"),
            "the server's own `env` was dropped by the scrub: {why}"
        );
    }

    /// `#1665`: `request` read `is_alive()` before taking the table the reader clears, so a
    /// connection that died in between was told `NoAnswer` after the full budget instead of
    /// `Closed`. The window is forced here by holding the table across the reader's exit.
    #[tokio::test]
    async fn a_request_that_races_the_reader_hears_closed_not_a_timeout() {
        let shared = inner(true);
        let call = {
            let client = client_over(Arc::clone(&shared));
            tokio::spawn(async move {
                client
                    .request("initialize", json!({}), Duration::from_millis(400))
                    .await
            })
        };
        // The reader's exit path, holding the table the way it does: mark dead, clear, release.
        let mut pending = shared.pending.lock().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        shared.alive.store(false, Ordering::SeqCst);
        pending.clear();
        drop(pending);

        let started = std::time::Instant::now();
        let heard = call.await.expect("the request task did not panic");
        assert_eq!(
            heard,
            Err(Failure::Closed {
                server: "fake".to_string()
            }),
            "a connection that went away is closed, not slow"
        );
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "and it is said at once, not after the budget: {:?}",
            started.elapsed()
        );
    }

    /// `#1996`: `publish_after` polled for the whole budget without asking whether the server was
    /// still there, so a crash between `didOpen` and `didChange` stalled the check for five
    /// seconds to learn what the dead flag already said.
    #[tokio::test]
    async fn a_publish_wait_on_a_dead_server_returns_at_once() {
        let client = client_over(inner(false));
        let started = std::time::Instant::now();
        let seen = client
            .publish_after(Path::new("/tmp/x.rs"), 0, Duration::from_secs(5))
            .await;
        assert!(seen.is_none(), "a dead server publishes nothing");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "and it is not waited for: {:?}",
            started.elapsed()
        );
    }
}
