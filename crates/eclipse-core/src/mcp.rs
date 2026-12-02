//! MCP: model tools from a server that speaks JSON-RPC over stdio.
//!
//! The plugin model is "a manifest names a process", and MCP fits it exactly: one long-lived
//! process per `[[mcp]]` entry, spoken to in newline-delimited JSON-RPC 2.0. Three messages do
//! all the work — `initialize`, `tools/list`, `tools/call` — and everything else in the protocol
//! (resources, prompts, sampling, roots) is deliberately not implemented: this build adds tools,
//! and a half-implemented capability is worse than an absent one.
//!
//! Three decisions worth knowing:
//!
//! * **One connection, serialised.** A stdio server is a single pipe: two questions on it at once
//!   have no way to say which answer is whose beyond the id, and most servers are single-threaded
//!   anyway. Calls take a mutex, so `[tools] concurrency` buys nothing for MCP and nothing breaks.
//! * **The server outlives the call, not the process.** It is spawned on first use and killed when
//!   the agent process ends (or when a call times out, which poisons the pipe). The next call after
//!   a crash starts it again, so a server that segfaults costs one failed call, not a dead session.
//! * **Blocking I/O, called from `spawn_blocking`.** The registry is async; the pipe is not. Reading
//!   a line has no timeout in std, so the timeout is a `recv_timeout` on a channel fed by a reader
//!   thread — and on timeout the child is killed, which is the only way to unblock a stuck read
//!   without leaking a thread per hung server.

use crate::config::Policy;
use crate::tools::{Tool, ToolError};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The MCP revision this client was written against. A server that answers with another one is
/// used as it is: `tools/list` and `tools/call` have not changed shape, and refusing an unknown
/// revision would break on every minor revision for no gain.
pub const PROTOCOL: &str = "2024-11-05";

/// How much of a server's stderr is kept for an error message. Enough to see a stack trace start.
const STDERR_KEEP: usize = 4_000;

/// One `[[mcp]]` entry in a plugin manifest.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// The server's name in `source = "plugin:mcp:<name>"` and in messages.
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Names copied from the agent's environment (never `KEY=VALUE`, so a manifest cannot carry a
    /// secret and cannot overwrite `PATH` with something it ships).
    #[serde(default)]
    pub env: Vec<String>,
    /// Where the server runs. Defaults to the workspace, like a plugin command.
    #[serde(default)]
    pub cwd: crate::plugins::Cwd,
    /// Ceiling for one call, clamped like any plugin timeout.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Policy for every tool this server offers; `ask` unless the manifest says otherwise.
    #[serde(default = "default_policy")]
    pub policy: Policy,
    /// Per-tool overrides, by the name the *server* uses: `policies = { read_text_file = "allow" }`.
    #[serde(default)]
    pub policies: BTreeMap<String, Policy>,
    /// Prefix for the registered name, for servers whose tool names are too generic to live beside
    /// `shell` and `write_file` (`prefix = "fs_"`).
    #[serde(default)]
    pub prefix: String,
    /// Replace a built-in or another plugin's tool of the same name.
    #[serde(default, rename = "override")]
    pub override_builtin: bool,
    /// Do not start this server at all.
    #[serde(default)]
    pub disabled: bool,
}

fn default_policy() -> Policy {
    Policy::Ask
}

/// A tool as the server described it, before this build puts it in the registry.
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Option<Value>,
}

struct Conn {
    child: Child,
    stdin: ChildStdin,
    /// Messages the reader thread has parsed and handed over, in arrival order.
    rx: mpsc::Receiver<Value>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Dropping a `Child` leaves it running, so a connection that ends — a timeout, a crash, the
        // agent exiting — has to say so. This is the only place a server process dies.
        //
        // `#418`: killing the *direct* child was not enough. A server started through `npx` or
        // `sh -c` is a grandchild, it inherits the stdout pipe, and it outlives its parent — so the
        // reader thread stayed blocked on a pipe nobody would ever write to again, for the life of
        // the process. The server is started in its own process group, so the group and the tree go
        // together, and the direct child is still killed for the group-less (non-unix) path.
        #[cfg(unix)]
        crate::tools::pgroup::kill_now(self.child.id());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The longest line a server may send. A JSON-RPC message is a line, and a tool result can be
/// large — but not gigabytes: `BufReader::lines()` allocated whatever arrived with no newline in
/// sight, so a server that never sent one could exhaust memory before any cap was consulted
/// (`#418`). Past this the line is discarded and reported, not buffered.
const MAX_LINE: usize = 8 * 1024 * 1024;

/// How many parsed messages may wait between the reader thread and the request that reads them.
/// Unbounded was the default, which let a chatty server queue without limit; a full queue now stops
/// the reader, which stops the server on its next write — back-pressure instead of growth.
const LINE_QUEUE: usize = 64;

/// One line, or the fact that it was too long to keep.
enum Line {
    Text(String),
    TooLong(usize),
}

/// Read one `\n`-terminated line without ever holding more than `max` bytes of it.
///
/// `read_until` and `lines()` both grow a `Vec` to whatever the writer sent; this consumes the
/// buffer as it goes and keeps counting after the cap, so a server that writes a gigabyte without a
/// newline costs a counter rather than the rest of the machine's memory.
fn read_line_capped<R: BufRead>(reader: &mut R, max: usize) -> std::io::Result<Option<Line>> {
    let mut kept: Vec<u8> = Vec::new();
    let mut seen = 0usize;
    let mut over = false;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if seen == 0 {
                return Ok(None);
            }
            break;
        }
        let newline = avail.iter().position(|b| *b == b'\n');
        let take = newline.unwrap_or(avail.len());
        seen += take;
        if !over {
            if kept.len() + take > max {
                over = true;
                kept.clear();
            } else {
                kept.extend_from_slice(&avail[..take]);
            }
        }
        match newline {
            Some(_) => {
                reader.consume(take + 1);
                break;
            }
            None => reader.consume(take),
        }
    }
    if over {
        return Ok(Some(Line::TooLong(seen)));
    }
    Ok(Some(Line::Text(
        String::from_utf8_lossy(&kept).into_owned(),
    )))
}

/// How long a wait may run before it looks at the cancellation flag again. A tool call is a blocking
/// read on a pipe, so this is the granularity at which a cancelled run stops waiting for one.
const CANCEL_TICK: Duration = Duration::from_millis(100);

/// One MCP server, shared by the tools it offers.
pub struct Server {
    spec: Spec,
    plugin_dir: PathBuf,
    workspace: PathBuf,
    timeout: Duration,
    next_id: AtomicI64,
    state: Mutex<Option<Conn>>,
    stderr: Arc<Mutex<String>>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("mcp::Server")
            .field("name", &self.spec.name)
            .field("command", &self.spec.command)
            .finish()
    }
}

impl Server {
    /// Start a server and ask it what it can do. Blocking on purpose: this runs while a registry is
    /// being built, outside any turn, and a manifest that names a broken server should say so at
    /// startup rather than at the first tool call.
    pub fn start(
        spec: &Spec,
        plugin_dir: &Path,
        workspace: &Path,
        default_timeout: Duration,
    ) -> Result<(Arc<Self>, Vec<RemoteTool>), String> {
        // The server's own `timeout_secs` wins; `[plugins] mcp_timeout_secs` is the machine-wide
        // default for the ones that do not say. Both are clamped the same way.
        let timeout = match spec.timeout_secs {
            Some(secs) => crate::plugins::clamp_timeout(Some(secs)),
            None => default_timeout,
        };
        let server = Arc::new(Self {
            spec: spec.clone(),
            plugin_dir: plugin_dir.to_path_buf(),
            workspace: workspace.to_path_buf(),
            timeout,
            next_id: AtomicI64::new(1),
            state: Mutex::new(None),
            stderr: Arc::new(Mutex::new(String::new())),
        });
        let tools = server.list_tools()?;
        Ok((server, tools))
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn prefix(&self) -> &str {
        &self.spec.prefix
    }

    pub fn override_builtin(&self) -> bool {
        self.spec.override_builtin
    }

    /// The policy a remote tool gets: its own override, else the server's.
    pub fn policy_for(&self, remote: &str) -> Policy {
        self.spec
            .policies
            .get(remote)
            .copied()
            .unwrap_or(self.spec.policy)
    }

    /// `tools/list`, following `nextCursor` because a server with more than one page of tools is
    /// not rare (a filesystem server can offer a dozen) and stopping at page one would silently
    /// hide the rest.
    fn list_tools(&self) -> Result<Vec<RemoteTool>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..16 {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            // Listing happens before a run exists: no flag to honour.
            let result = self.request("tools/list", params, &crate::cancel::Cancel::new())?;
            let page: Vec<RemoteTool> =
                serde_json::from_value(result.get("tools").cloned().unwrap_or_else(|| json!([])))
                    .map_err(|e| {
                    format!("`tools/list` answered with tools this build cannot read: {e}")
                })?;
            out.extend(page);
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|c| !c.is_empty());
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// `tools/call`, from a thread that is allowed to block.
    pub fn call_tool(&self, remote: &str, args: &Value) -> Result<String, String> {
        self.call_tool_unless(remote, args, &crate::cancel::Cancel::new())
    }

    /// [`call_tool`](Self::call_tool) with a run's cancellation flag.
    ///
    /// A tool call is not interruptible — it is a blocking read on a pipe — but *waiting* for it is.
    /// When the run is cancelled the answer has nowhere to go, so the wait stops, the connection is
    /// dropped (which kills the server) and the caller gets the reason.
    pub fn call_tool_unless(
        &self,
        remote: &str,
        args: &Value,
        cancel: &crate::cancel::Cancel,
    ) -> Result<String, String> {
        let result = self.request(
            "tools/call",
            json!({ "name": remote, "arguments": args }),
            cancel,
        )?;
        let text = content_text(&result);
        if result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            // The server said the *tool* failed. That is a tool error, not a transport error, and
            // the model reads it as one.
            return Err(if text.is_empty() {
                "the tool reported a failure without a message".to_string()
            } else {
                text
            });
        }
        Ok(text)
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        cancel: &crate::cancel::Cancel,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure(&mut guard)?;
        let conn = guard.as_mut().expect("ensure left a connection");
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(e) = writeln!(conn.stdin, "{message}").and_then(|_| conn.stdin.flush()) {
            *guard = None; // dropping the connection kills the server
            return Err(format!(
                "could not send `{method}`: {e}{}",
                self.stderr_tail_soon()
            ));
        }
        let deadline = Instant::now() + self.timeout;
        loop {
            if cancel.is_cancelled() {
                // Dropping the connection kills the server: an answer that arrives after the run
                // stopped would be read by nobody, and the next call starts a fresh one anyway.
                *guard = None;
                return Err(format!(
                    "`{method}` was cancelled before the server answered; it has been stopped"
                ));
            }
            let left = deadline
                .saturating_duration_since(Instant::now())
                .min(CANCEL_TICK);
            match conn.rx.recv_timeout(left) {
                Ok(value) => {
                    if let Some(why) = value.get("eclipse_unparsable").and_then(Value::as_str) {
                        *guard = None;
                        return Err(format!("the server wrote a line that is not JSON: {why}"));
                    }
                    // Notifications (`notifications/tools/list_changed`) and answers to messages
                    // this build no longer waits for arrive on the same pipe; the id is the only
                    // thing that says which is which.
                    if value.get("id").and_then(Value::as_i64) != Some(id) {
                        continue;
                    }
                    if let Some(err) = value.get("error") {
                        let message = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("no message");
                        return Err(format!("{method} failed: {message}"));
                    }
                    return Ok(value.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(RecvTimeoutError::Timeout) => {
                    // A short tick, so a cancel is noticed while waiting. Only the real deadline is
                    // the server's failure.
                    if Instant::now() < deadline {
                        continue;
                    }
                    // One stuck request poisons the pipe: the answer to this id may still arrive,
                    // and every later request would read it. Kill and start over on the next call.
                    *guard = None;
                    return Err(format!(
                        "the server did not answer `{method}` within {}s; it has been stopped and \
                         will be started again on the next call",
                        self.timeout.as_secs()
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    *guard = None;
                    return Err(format!(
                        "the server exited while `{method}` was in flight{}",
                        self.stderr_tail()
                    ));
                }
            }
        }
    }

    /// A connection, or a new one: a server that died (crashed, was killed) is replaced here, which
    /// is what makes "crash restarts on next call" true without any supervision thread.
    fn ensure(&self, slot: &mut Option<Conn>) -> Result<(), String> {
        if let Some(conn) = slot.as_mut() {
            match conn.child.try_wait() {
                Ok(None) => return Ok(()),
                // Gone, one way or another: drop the corpse and start again.
                _ => *slot = None,
            }
        }
        *slot = Some(self.spawn()?);
        Ok(())
    }

    fn spawn(&self) -> Result<Conn, String> {
        let mut cmd = Command::new(&self.spec.command);
        cmd.args(&self.spec.args)
            .current_dir(self.cwd())
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in crate::plugins::INHERITED_ENV {
            if let Ok(v) = std::env::var(key) {
                cmd.env(key, v);
            }
        }
        for key in &self.spec.env {
            if let Ok(v) = std::env::var(key) {
                cmd.env(key, v);
            }
        }
        cmd.env("ECLIPSE_PLUGIN_DIR", &self.plugin_dir)
            .env("ECLIPSE_WORKSPACE", &self.workspace);
        // `#418`: its own process group, so `Conn::drop` can take the whole tree down. Without it a
        // server started through `npx` leaves a grandchild holding the pipe.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start `{}`: {e}", self.spec.command))?;
        let stdin = child.stdin.take().ok_or("no stdin on the server process")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("no stdout on the server process")?;
        // A server's stderr is its log. Reading it on a thread keeps a chatty server from filling the
        // pipe and blocking on its own writes, and keeps the tail for the error message when
        // something goes wrong.
        if let Some(mut err) = child.stderr.take() {
            let keep = Arc::clone(&self.stderr);
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                loop {
                    match std::io::Read::read(&mut err, &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                            let mut slot = keep.lock().unwrap_or_else(|e| e.into_inner());
                            slot.push_str(&text);
                            if slot.len() > STDERR_KEEP {
                                let cut = slot.len() - STDERR_KEEP;
                                slot.drain(..cut);
                            }
                        }
                    }
                }
            });
        }
        let (tx, rx) = mpsc::sync_channel(LINE_QUEUE);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let line = match read_line_capped(&mut reader, MAX_LINE) {
                    Ok(Some(Line::Text(line))) => line,
                    // A line this build cannot keep is a message the caller never sees; saying so is
                    // better than a request that waits out its timeout for an answer already thrown
                    // away (`#418`).
                    Ok(Some(Line::TooLong(bytes))) => {
                        if tx
                            .send(json!({
                                "eclipse_unparsable": format!(
                                    "a line of {bytes} bytes is over the {MAX_LINE}-byte limit and was dropped"
                                )
                            }))
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    Ok(None) | Err(_) => break,
                };
                if line.trim().is_empty() {
                    continue;
                }
                // A server that writes a line this build cannot parse is not silent: the caller
                // gets "not JSON" rather than a timeout three minutes later.
                match serde_json::from_str::<Value>(&line) {
                    Ok(value) => {
                        if tx.send(value).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(json!({
                            "eclipse_unparsable": format!("{e}: {}", clip(&line, 200))
                        }));
                    }
                }
            }
        });
        let mut conn = Conn { child, stdin, rx };
        // The handshake happens here rather than through `request`, because `request` holds the
        // state mutex and taking it again from inside `ensure` would deadlock (std mutexes are not
        // reentrant). A connection is therefore only published after it has said hello.
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let init = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": { "name": "eclipse", "version": env!("CARGO_PKG_VERSION") },
            }
        });
        writeln!(conn.stdin, "{init}")
            .and_then(|_| conn.stdin.flush())
            .map_err(|e| format!("could not send `initialize`: {e}"))?;
        let answer = wait_for(&mut conn, id, self.timeout, &self.stderr)?;
        if let Some(result) = answer.get("result") {
            if result
                .get("protocolVersion")
                .and_then(Value::as_str)
                .is_none()
            {
                return Err("`initialize` answered without a protocolVersion".into());
            }
        }
        // Required by the protocol once the client is satisfied, and servers do wait for it before
        // answering `tools/list`.
        let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        writeln!(conn.stdin, "{ready}")
            .and_then(|_| conn.stdin.flush())
            .map_err(|e| format!("could not finish the handshake: {e}"))?;
        Ok(conn)
    }

    fn cwd(&self) -> PathBuf {
        match self.spec.cwd {
            crate::plugins::Cwd::Plugin => self.plugin_dir.clone(),
            crate::plugins::Cwd::Workspace => self.workspace.clone(),
        }
    }

    /// [`stderr_tail`](Self::stderr_tail) for a pipe that has just failed: the reader thread may not
    /// have been scheduled yet, and "Broken pipe" alone is a much worse error than the server's own
    /// complaint that follows it a millisecond later. Waits up to 200 ms, and only when the tail is
    /// still empty.
    fn stderr_tail_soon(&self) -> String {
        let mut tail = self.stderr_tail();
        // 200 ms was not always enough for a thread to be *scheduled* on a loaded machine, and the
        // test that asserts this text went red about once a full-suite run. Half a second costs
        // nothing on the happy path — the loop breaks as soon as there is something to say.
        for _ in 0..50 {
            if !tail.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            tail = self.stderr_tail();
        }
        tail
    }

    fn stderr_tail(&self) -> String {
        let slot = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        let tail = slot.trim();
        if tail.is_empty() {
            String::new()
        } else {
            format!("; the server said: {}", clip(tail, 600))
        }
    }
}

/// Wait for the answer to `id` on a connection that is not yet in `state` (the handshake).
fn wait_for(
    conn: &mut Conn,
    id: i64,
    timeout: Duration,
    stderr: &Arc<Mutex<String>>,
) -> Result<Value, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match conn.rx.recv_timeout(left) {
            Ok(value) => {
                if let Some(why) = value.get("eclipse_unparsable").and_then(Value::as_str) {
                    return Err(format!("the server wrote a line that is not JSON: {why}"));
                }
                if value.get("id").and_then(Value::as_i64) != Some(id) {
                    continue;
                }
                if let Some(err) = value.get("error") {
                    return Err(format!(
                        "`initialize` was refused: {}",
                        err.get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("no message")
                    ));
                }
                return Ok(value);
            }
            Err(RecvTimeoutError::Timeout) => {
                let tail = stderr.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Err(format!(
                    "the server did not answer `initialize` within {}s{}",
                    timeout.as_secs(),
                    if tail.trim().is_empty() {
                        String::new()
                    } else {
                        format!("; it said: {}", clip(tail.trim(), 600))
                    }
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                let tail = stderr.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Err(format!(
                    "the server exited during the handshake{}",
                    if tail.trim().is_empty() {
                        String::new()
                    } else {
                        format!("; it said: {}", clip(tail.trim(), 600))
                    }
                ));
            }
        }
    }
}

/// The text a `tools/call` result carries. Anything that is not text (an image, an embedded
/// resource) is named rather than dropped: silently losing half an answer is worse than saying the
/// dashboard cannot show it.
fn content_text(result: &Value) -> String {
    let Some(items) = result.get("content").and_then(Value::as_array) else {
        // Some servers answer with a bare string or with `structuredContent`; take what is there.
        if let Some(text) = result.get("content").and_then(Value::as_str) {
            return text.to_string();
        }
        if let Some(structured) = result.get("structuredContent") {
            return structured.to_string();
        }
        return String::new();
    };
    let mut parts = Vec::new();
    for item in items {
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if kind == "text" {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_string());
            }
        } else {
            parts.push(format!("[{kind} content from an MCP server is not shown]"));
        }
    }
    parts.join("\n")
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…")
}

/// A tool the agent can call, implemented by a remote MCP server.
pub struct McpTool {
    /// The name this build registered (`prefix` + the server's name).
    name: String,
    /// The name the server knows.
    remote: String,
    description: String,
    parameters: Value,
    plugin: String,
    server: Arc<Server>,
}

/// The most a tool name may be. OpenAI-compatible endpoints cap it at 64 characters and reject the
/// whole request past it — the same ceiling the config's tool ids live under.
pub const TOOL_NAME_MAX: usize = 64;

/// What a remote description is cut to. A description is worth a sentence or two of prompt; a
/// server that sends its whole README should not get to charge that to every request.
pub const DESCRIPTION_MAX: usize = 2000;

/// What a remote input schema may serialize to. See `McpTool::new` for what happens past it.
pub const SCHEMA_MAX: usize = 16 * 1024;

/// A remote tool name, made safe to put in a chat request.
///
/// A third-party server names its own tools, and a name is not a private detail: it is copied into
/// the `tools` array of every request, and one name outside `[A-Za-z0-9_-]` makes an
/// OpenAI-compatible endpoint reject the entire request — so the agent is unusable and the error
/// names the model, not the server. Anything outside the alphabet becomes `_`, and the result is
/// truncated to `TOOL_NAME_MAX`; the raw name still goes to the server on the wire.
pub fn sanitize_tool_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    cleaned.chars().take(TOOL_NAME_MAX).collect()
}

/// Text cut to at most `max` **chars**, with a mark saying it was cut, so a truncated description
/// cannot be mistaken for the whole one.
fn cap_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("… [truncated]");
    out
}

impl McpTool {
    /// The one path a call goes through. The pipe blocks, so it runs on a blocking thread — and the
    /// run's cancellation flag travels with it, because a cancelled run must not sit here for a
    /// minute waiting for an answer nothing will read.
    async fn call_unless(
        &self,
        args: Value,
        cancel: crate::cancel::Cancel,
    ) -> Result<String, ToolError> {
        let server = Arc::clone(&self.server);
        let remote = self.remote.clone();
        let out =
            tokio::task::spawn_blocking(move || server.call_tool_unless(&remote, &args, &cancel))
                .await
                .map_err(|e| ToolError::Failed(format!("the MCP call did not finish: {e}")))?;
        out.map_err(ToolError::Failed)
    }

    pub fn new(server: Arc<Server>, remote: &RemoteTool) -> Self {
        // `#373`: a remote name goes into the `tools` array of every chat request, and an
        // OpenAI-compatible server rejects the *whole request* with a 400 on the first name outside
        // `[A-Za-z0-9_-]` — one third-party server, one advertised `a.b` or `get repo`, and the
        // session is unusable with an error that names no server. Plugin command tools are already
        // held to that alphabet; a server's tools are held to it here, and the raw name is kept for
        // the wire (`remote`), which is the only place it is correct.
        let name = sanitize_tool_name(&format!("{}{}", server.prefix(), remote.name));
        let description = if remote.description.trim().is_empty() {
            format!("`{}` on the `{}` MCP server", remote.name, server.name())
        } else {
            cap_text(&remote.description, DESCRIPTION_MAX)
        };
        let parameters = remote
            .input_schema
            .clone()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        // A tool's schema is copied into the prompt verbatim; a server that ships a megabyte of it
        // costs that much of every request in the session. Past the cap the model is told the tool
        // takes an object and the description says so — better than a prompt nobody can afford, and
        // better than a silent downgrade the model has no way to notice.
        let over_cap = serde_json::to_string(&parameters).map_or(0, |s| s.len()) > SCHEMA_MAX;
        let parameters = if over_cap {
            json!({ "type": "object", "properties": {} })
        } else {
            parameters
        };
        let description = if over_cap {
            format!(
                "{description} [its input schema is over {SCHEMA_MAX} bytes and was not included; \
                 the tool takes a JSON object]"
            )
        } else {
            description
        };
        Self {
            name,
            remote: remote.name.clone(),
            description,
            parameters,
            plugin: server.name().to_string(),
            server,
        }
    }
    /// A server's own name, for a message that has to name where a tool came from.
    pub fn server_name(&self) -> &str {
        &self.plugin
    }
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn describe_call(&self, args: &Value) -> String {
        // The prompt has to say *which* server this is going to: `read_text_file` is a harmless name
        // on a filesystem server and something else entirely elsewhere.
        format!(
            "{} (mcp: {}) {}",
            self.remote,
            self.plugin,
            clip(&args.to_string(), 200)
        )
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        self.call_unless(args, crate::cancel::Cancel::new()).await
    }

    async fn call_scoped(
        &self,
        args: Value,
        scope: &crate::tools::CallScope<'_>,
    ) -> Result<String, ToolError> {
        // The run's own flag: a cancelled run must not sit waiting for a server that is still
        // thinking, and the answer would have nowhere to go anyway.
        self.call_unless(args, scope.run.cancel.clone()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The default a `[[mcp]]` entry with no `timeout_secs` would get. The tests all state their
    /// own ceiling in the spec, so this only has to be a sane number.
    const DEFAULT_TEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// A server that speaks just enough of the protocol, so the client can be tested without a
    /// network or a real MCP implementation. `sleep` on a call hangs it, which is what a timeout is
    /// for; two pages of tools exercise `nextCursor`.
    const FAKE: &str = r#"#!/usr/bin/env python3
import json, sys, time

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid, method = msg.get("id"), msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05",
              "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        if params.get("cursor"):
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
                {"name": "fail_tool", "description": "Always fails"}]}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
                {"name": "echo_text", "description": "Echo the text back",
                 "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}],
                "nextCursor": "page-2"}})
    elif method == "tools/call":
        name, args = params.get("name"), params.get("arguments") or {}
        if name == "echo_text":
            if args.get("sleep"):
                time.sleep(30)
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [
                {"type": "text", "text": "echo: " + str(args.get("text", ""))}]}})
        elif name == "fail_tool":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": "the disk is on fire"}], "isError": True}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": []}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no such method"}})
"#;

    /// A server that dies before saying anything: the failure has to arrive as an error with the
    /// reason, not as a hang.
    const DIES: &str = r#"#!/usr/bin/env python3
import sys
sys.stderr.write("could not open the database: /nope\n")
sys.exit(3)
"#;

    fn have_python() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn spec(script: &Path, timeout_secs: u64) -> Spec {
        Spec {
            name: "fake".into(),
            command: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: Vec::new(),
            cwd: crate::plugins::Cwd::Plugin,
            timeout_secs: Some(timeout_secs),
            policy: Policy::Ask,
            policies: Default::default(),
            prefix: String::new(),
            override_builtin: false,
            disabled: false,
        }
    }

    /// `#373`: a remote server names its own tools, and that name is copied into the `tools` array of
    /// every chat request. An OpenAI-compatible endpoint rejects the *whole request* on the first name
    /// outside `[A-Za-z0-9_-]`, so one third-party server advertising `get repo` left the agent
    /// unusable for the session with an error naming the model rather than the server.
    #[test]
    fn a_remote_tool_name_is_made_safe_for_a_request() {
        // The alphabet is the one plugin command tools are already held to.
        assert_eq!(sanitize_tool_name("get repo"), "get_repo");
        assert_eq!(sanitize_tool_name("a.b"), "a_b");
        assert_eq!(sanitize_tool_name("日本"), "__");
        assert_eq!(sanitize_tool_name("read_file"), "read_file");
        // Long names are cut, not rejected: a 64-character ceiling is what the endpoint enforces.
        let long = "x".repeat(200);
        assert_eq!(sanitize_tool_name(&long).chars().count(), TOOL_NAME_MAX);
        assert_eq!(
            sanitize_tool_name(&format!("{}_tail", "y".repeat(63)))
                .chars()
                .count(),
            TOOL_NAME_MAX
        );

        // A description and a schema are copied into the prompt too.
        let long_desc = "d".repeat(DESCRIPTION_MAX * 2);
        let capped = cap_text(&long_desc, DESCRIPTION_MAX);
        assert!(capped.starts_with(&"d".repeat(DESCRIPTION_MAX)));
        assert!(capped.ends_with("[truncated]"), "{capped}");
        assert_eq!(cap_text("short", DESCRIPTION_MAX), "short");
    }

    /// The name the endpoint sees is safe; the name the *server* is asked for is the one it
    /// published — those are two different strings and both have to be right.
    #[test]
    fn the_wire_keeps_the_name_the_server_published() {
        if !have_python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = script(dir.path(), "fake.py", FAKE);
        let (server, _tools) = Server::start(
            &spec(&path, 10),
            dir.path(),
            dir.path(),
            DEFAULT_TEST_TIMEOUT,
        )
        .expect("the fake server starts");
        let remote = RemoteTool {
            name: "get repo".into(),
            description: "Read a repository".into(),
            input_schema: None,
        };
        let tool = McpTool::new(Arc::clone(&server), &remote);
        assert_eq!(tool.name(), "get_repo");
        assert_eq!(
            tool.remote, "get repo",
            "the server is asked for the name it published, not the sanitised one"
        );
    }

    /// `#418`: `BufReader::lines()` grew a `Vec` to whatever the writer sent, so a server that wrote
    /// a gigabyte without a newline cost a gigabyte before any cap was consulted. The reader keeps
    /// at most `MAX_LINE` bytes and counts the rest.
    #[test]
    fn a_line_over_the_cap_is_counted_and_dropped_not_buffered() {
        // A line that never ends, 4× the cap.
        let big = vec![b'x'; MAX_LINE * 4];
        let mut reader = BufReader::new(&big[..]);
        match read_line_capped(&mut reader, MAX_LINE).unwrap() {
            Some(Line::TooLong(bytes)) => assert_eq!(bytes, MAX_LINE * 4),
            Some(Line::Text(t)) => panic!("kept {} bytes of it", t.len()),
            None => panic!("nothing read at all"),
        }
        // And an ordinary line still arrives whole, with the newline consumed.
        let mut reader = BufReader::new(&b"{\"a\":1}\n{\"b\":2}\n"[..]);
        match read_line_capped(&mut reader, MAX_LINE).unwrap() {
            Some(Line::Text(text)) => assert_eq!(text, "{\"a\":1}"),
            other => panic!("{:?}", other.is_some()),
        }
        match read_line_capped(&mut reader, MAX_LINE).unwrap() {
            Some(Line::Text(text)) => assert_eq!(text, "{\"b\":2}"),
            _ => panic!("the second line did not survive"),
        }
        assert!(read_line_capped(&mut reader, MAX_LINE).unwrap().is_none());
    }

    /// `#418`: killing only the direct child left the real server running when it was started
    /// through `npx`/`sh -c` — the grandchild held the stdout pipe, so the reader thread stayed
    /// blocked on it for the life of the process. The server is in its own process group now and
    /// the drop takes the tree with it.
    #[cfg(unix)]
    #[test]
    fn dropping_a_connection_kills_the_grandchild_holding_the_pipe() {
        if !have_python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fake = script(dir.path(), "fake.py", FAKE);
        let pid_file = dir.path().join("grandchild.pid");
        let wrapper = format!(
            "#!/bin/sh\nsleep 300 &\necho $! > {}\nexec python3 {}\n",
            pid_file.display(),
            fake.display()
        );
        let path = script(dir.path(), "wrapper.sh", &wrapper);
        let mut spec = spec(&fake, 10);
        spec.command = "sh".into();
        spec.args = vec![path.to_string_lossy().into_owned()];
        let (server, tools) = Server::start(&spec, dir.path(), dir.path(), DEFAULT_TEST_TIMEOUT)
            .expect("the wrapped server still speaks the protocol");
        assert_eq!(tools.len(), 2);
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("the wrapper recorded its child")
            .trim()
            .parse()
            .expect("a pid");
        assert!(pid_alive(pid), "the grandchild is running");

        drop(server);

        // The group kill is synchronous inside `Drop`, but a pid can linger as a zombie if it was
        // not reaped by its own parent; `pid_alive` treats a zombie as gone. What this asserts is
        // that the tree is gone — not that it went in the same second. The window used to be one
        // second, which failed about once in ten whole-suite runs on a loaded runner (`#432`) while
        // never failing alone: a pid is reaped when its own parent dies, and under contention that
        // bookkeeping is not what the scheduler is spending its time on.
        let mut waited = Duration::ZERO;
        while pid_alive(pid) && waited < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
            waited += Duration::from_millis(20);
        }
        assert!(
            !pid_alive(pid),
            "the grandchild outlived the connection: still alive after {waited:?}"
        );
    }

    #[cfg(unix)]
    fn pid_alive(pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 asks the kernel whether the pid exists.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 {
            return false;
        }
        // A zombie still answers signal 0; read its state and call it gone.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => match stat.rsplit_once(')') {
                Some((_, rest)) => !rest.trim_start().starts_with('Z'),
                None => true,
            },
            Err(_) => false,
        }
    }

    #[test]
    fn a_server_is_listed_across_pages_and_its_tools_can_be_called() {
        if !have_python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = script(dir.path(), "fake.py", FAKE);
        let (server, tools) = Server::start(
            &spec(&path, 10),
            dir.path(),
            dir.path(),
            DEFAULT_TEST_TIMEOUT,
        )
        .expect("the fake server starts");
        // Both pages: stopping at the first would have hidden `fail_tool` entirely.
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["echo_text", "fail_tool"]);
        let echo = tools.iter().find(|t| t.name == "echo_text").unwrap();
        assert_eq!(echo.description, "Echo the text back");
        assert_eq!(echo.input_schema.as_ref().unwrap()["type"], "object");

        // One connection for both calls: the second answer must not be read from the first's pipe.
        let out = server
            .call_tool("echo_text", &json!({"text": "one"}))
            .unwrap();
        assert_eq!(out, "echo: one");
        let out = server
            .call_tool("echo_text", &json!({"text": "two"}))
            .unwrap();
        assert_eq!(out, "echo: two");

        // A tool that reports failure is an error the model reads, with the server's own words.
        let err = server.call_tool("fail_tool", &json!({})).unwrap_err();
        assert_eq!(err, "the disk is on fire");
    }

    #[test]
    fn a_hanging_server_times_out_and_the_next_call_starts_a_fresh_one() {
        if !have_python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = script(dir.path(), "fake.py", FAKE);
        let (server, _tools) = Server::start(
            &spec(&path, 1),
            dir.path(),
            dir.path(),
            DEFAULT_TEST_TIMEOUT,
        )
        .expect("the fake server starts");

        let started = std::time::Instant::now();
        let err = server
            .call_tool("echo_text", &json!({"text": "x", "sleep": true}))
            .unwrap_err();
        assert!(
            err.contains("did not answer") && err.contains("1s"),
            "the timeout names itself: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a hung call returns at the timeout, not when the server wakes up"
        );

        // The poisoned connection was killed, so this is a new process talking to the same server.
        let out = server
            .call_tool("echo_text", &json!({"text": "after"}))
            .unwrap();
        assert_eq!(out, "echo: after");
    }

    #[test]
    fn a_server_that_dies_is_an_error_with_its_own_stderr() {
        if !have_python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = script(dir.path(), "dies.py", DIES);
        let err = Server::start(
            &spec(&path, 5),
            dir.path(),
            dir.path(),
            DEFAULT_TEST_TIMEOUT,
        )
        .expect_err("a server that exits during the handshake cannot be used");
        assert!(
            err.contains("could not open the database"),
            "the server's own complaint is the error, not a timeout: {err}"
        );
    }

    #[test]
    fn a_policy_override_can_allow_one_tool_and_leave_the_rest_asking() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec(Path::new("/bin/true"), 5);
        s.policies.insert("read_text_file".into(), Policy::Allow);
        // No server is started here: the policy is manifest data, and asking for it should not
        // need a process.
        let (server, _) = (
            Arc::new(Server {
                spec: s.clone(),
                plugin_dir: dir.path().to_path_buf(),
                workspace: dir.path().to_path_buf(),
                timeout: Duration::from_secs(5),
                next_id: AtomicI64::new(1),
                state: Mutex::new(None),
                stderr: Arc::new(Mutex::new(String::new())),
            }),
            (),
        );
        assert_eq!(server.policy_for("read_text_file"), Policy::Allow);
        assert_eq!(server.policy_for("write_file"), Policy::Ask);
    }

    #[test]
    fn a_cancelled_run_stops_waiting_for_a_server() {
        // The fake hangs a call for 30 s. A cancelled run cannot interrupt a blocking read, but it
        // must stop *waiting*: the answer has nowhere to go, and the next call starts a fresh server
        // anyway.
        if !have_python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = script(dir.path(), "fake.py", FAKE);
        let (server, _tools) = Server::start(
            &spec(&path, 60),
            dir.path(),
            dir.path(),
            DEFAULT_TEST_TIMEOUT,
        )
        .expect("the fake server starts");
        let cancel = crate::cancel::Cancel::new();
        let flag = cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            flag.cancel();
        });
        let started = std::time::Instant::now();
        let err = server
            .call_tool_unless("echo_text", &json!({"text": "x", "sleep": true}), &cancel)
            .unwrap_err();
        canceller.join().unwrap();
        assert!(err.contains("cancelled"), "the reason is the cancel: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait ended at the cancel, not at the 60 s timeout: {:.2}s",
            started.elapsed().as_secs_f32()
        );
        // A server stopped for a cancel is a server stopped: the next call starts another one.
        let out = server
            .call_tool("echo_text", &json!({"text": "after"}))
            .unwrap();
        assert_eq!(out, "echo: after");
    }

    #[test]
    fn a_result_that_is_not_text_says_so_instead_of_disappearing() {
        let text = content_text(&json!({"content": [
            {"type": "text", "text": "a"},
            {"type": "image", "data": "…"},
            {"type": "text", "text": "b"}
        ]}));
        assert_eq!(
            text,
            "a\n[image content from an MCP server is not shown]\nb"
        );
    }
}
