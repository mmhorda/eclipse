//! `[[worker]]`: hand one job to a program that is not this one (`#1188`).
//!
//! Everything Eclipse could run before this was itself — `delegate` and `flares` start child
//! [`Agent`](crate::runtime::Agent)s, which are this binary, these tools and this loop. A worker is
//! a different program: Pi, Copilot, Antigravity, anything speaking the Agent Client Protocol.
//!
//! Three rules shape the file:
//!
//! - **One place owns the process.** [`Worker`] starts it, [`Worker::stop`] ends it, and its `Drop`
//!   is the last resort, so a run that is abandoned — a cancelled turn, a panic, a dropped future —
//!   leaves no orphan. The child is in its own process group and the group goes down with it, which
//!   is the lesson `mcp::Pipe::drop` already learned (`#418`).
//! - **A protocol is an adapter, not a special case.** [`Adapter`] is the whole boundary: bytes in,
//!   [`Event`]s out, plus how to answer a permission request and how to ask it to stop. `jsonl` and
//!   `acp` are two implementations of it; no call site learns which one it has.
//! - **A worker that dies is a failure.** The exit status decides, not the last event it managed to
//!   emit. This is the trap that bit the Hermes `pi_worker`, whose RPC emits `agent_end` even when
//!   the provider failed, so a wrapper reported success for a run that never answered.
//!
//! What a worker *cannot* do is as deliberate: it picks its own model, it owns its own context, and
//! one session belongs to one Eclipse turn. Those are out of scope in the issue, and nothing here
//! grows them.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::approvals::{Decision, Pending};
use crate::cancel::Cancel;
use crate::config::Policy;
use crate::runtime::AgentEvent;
use crate::tools::Approver;

/// The window a worker gets when its `[[worker]]` entry states none.
pub const DEFAULT_TIMEOUT_SECS: u64 = 900;

/// How often a blocked read looks at the cancel flag and the clock.
const TICK: Duration = Duration::from_millis(50);

/// Lines of a worker's stderr kept for the failure sentence.
const STDERR_LINES: usize = 40;

/// The most bytes one line of a worker's output may hold (`#1280`).
///
/// `BufReader::lines()` allocated for whatever it found before a newline, so one line with no
/// newline in it was a whole resident heap, and the stderr tail grew the same way. `mcp.rs` learned
/// this lesson first (`#418`, `MAX_LINE`); this is the same ceiling for the same reason.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// How many of a worker's lines may wait between its reader thread and [`Worker::drive`] (`#1280`).
///
/// The queue was unbounded, so a worker that flooded lines while `drive` sat in `gate.ask()` queued
/// every one of them. A full queue now stops the reader, and a stopped reader stops the worker on
/// its next write: back-pressure instead of growth.
const LINE_QUEUE: usize = 64;

/// Where a worker's events go: the same sink a turn's own events ride (`#1188`).
///
/// A newtype only because [`crate::tools::RunScope`] carries it and a bare `Arc<dyn Fn>` is the
/// shape clippy calls a type complexity.
pub type Sink = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Which wire protocol a worker speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// The line protocol documented in `docs/TECHNICAL.md`: one JSON object per line, both ways.
    #[default]
    Jsonl,
    /// The Agent Client Protocol (`agentclientprotocol.com`), JSON-RPC 2.0 over stdio.
    Acp,
}

fn asks() -> Policy {
    Policy::Ask
}

/// One `[[worker]]` entry.
///
/// `env` is a list of *names* to copy, never `KEY=VALUE` pairs: the point is that a third-party
/// program does not inherit this process's provider keys just because this process started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// What `delegate` and `flares` name: `worker = "pi"`.
    pub name: String,
    /// argv, run without a shell. `command[0]` is resolved through `PATH`.
    pub command: Vec<String>,
    #[serde(default)]
    pub protocol: Protocol,
    /// Environment variable *names* to pass through, on top of the scrubbed baseline.
    #[serde(default)]
    pub env: Vec<String>,
    /// How long the whole job may take, in seconds. Clamped to 5..=3600.
    pub timeout_secs: Option<u64>,
    /// What a worker's edit-like request may do without asking. `ask` is the default, because a
    /// worker being a different program is not a reason to stop asking.
    #[serde(default = "asks")]
    pub policy: Policy,
    #[serde(default)]
    pub disabled: bool,
}

impl Spec {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(
            self.timeout_secs
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(5, 3_600),
        )
    }

    /// Why this entry cannot be used, if it cannot. Checked once, where the config is read.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("a `[[worker]]` needs a `name`".to_string());
        }
        if self.command.is_empty() {
            return Err(format!("worker `{}` has no `command`", self.name));
        }
        Ok(())
    }
}

/// The workers a configuration declares, by name.
#[derive(Debug, Clone, Default)]
pub struct Set {
    specs: Vec<Spec>,
    problems: Vec<String>,
}

impl Set {
    pub fn from_config(specs: &[Spec]) -> Self {
        let mut set = Self::default();
        for spec in specs {
            if let Err(why) = spec.validate() {
                set.problems.push(why);
                continue;
            }
            if set.specs.iter().any(|s| s.name == spec.name) {
                set.problems.push(format!(
                    "worker `{}` is declared twice; the second entry was ignored",
                    spec.name
                ));
                continue;
            }
            set.specs.push(spec.clone());
        }
        set
    }

    pub fn get(&self, name: &str) -> Option<&Spec> {
        self.specs.iter().find(|s| s.name == name && !s.disabled)
    }

    /// The names a tool description may offer: `` `pi` (acp) ``, `` `local` (jsonl) ``.
    pub fn described(&self) -> Vec<String> {
        self.specs
            .iter()
            .filter(|s| !s.disabled)
            .map(|s| {
                let protocol = match s.protocol {
                    Protocol::Jsonl => "jsonl",
                    Protocol::Acp => "acp",
                };
                format!("`{}` ({protocol})", s.name)
            })
            .collect()
    }

    pub fn problems(&self) -> &[String] {
        &self.problems
    }
}

/// What a worker told us, in this build's vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A call it is about to make. `name` is an Eclipse tool name when the adapter could map one
    /// (`read_file`, `write_file`, `patch`, `shell`, `search_files`, `fetch`), so the phrase table
    /// draws a worker's read exactly like a builtin's.
    Call {
        id: String,
        name: String,
        arguments: Value,
    },
    /// How that call went.
    Result {
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    /// Something it said. Rides the turn's delta stream, like a model's own words.
    Text(String),
    /// It wants permission. `id` is what a reply has to name.
    Permission {
        id: String,
        tool: String,
        summary: String,
        arguments: Value,
    },
    /// It says it is finished. Not proof of success — see [`run`].
    Done { text: String },
    /// It says it failed. Fails the call whatever the exit status turns out to be.
    Failed { why: String },
}

/// What an adapter wants done with a line it just read: report it, or write something back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    Event(Event),
    Write(String),
}

/// One protocol, behind one boundary.
///
/// An implementation owns the wire shape and nothing else: it never spawns, never kills, and never
/// asks anybody anything. Everything it cannot answer alone comes back as an [`Event`].
pub trait Adapter: Send {
    /// Lines to write once the process is up, before the job.
    fn opening(&mut self) -> Vec<String>;

    /// Lines that hand the job over. Empty when the prompt has to wait for a session id.
    fn prompt(&mut self, text: &str) -> Vec<String>;

    /// One line from the worker, as events and as answers.
    fn read(&mut self, line: &str) -> Result<Vec<Out>, String>;

    /// How to answer a permission request.
    fn answer(&mut self, id: &str, decision: &Decision) -> Option<String>;

    /// How to ask it to stop.
    fn cancel(&mut self) -> Option<String>;
}

/// The adapter for `protocol = "jsonl"`.
///
/// Both directions are one JSON object per line, and the worker names Eclipse's own tools in
/// `call`, so no mapping happens here. The protocol is documented beside the plugin example in
/// `docs/USER.md`.
#[derive(Debug, Default)]
pub struct Jsonl {
    stopping: bool,
}

impl Adapter for Jsonl {
    fn opening(&mut self) -> Vec<String> {
        Vec::new()
    }

    fn prompt(&mut self, text: &str) -> Vec<String> {
        vec![json!({"type": "prompt", "text": text}).to_string()]
    }

    fn read(&mut self, line: &str) -> Result<Vec<Out>, String> {
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("the worker wrote a line that is not JSON: {e}"))?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let event = match kind {
            "call" => Event::Call {
                id: text_of(&value, "id"),
                name: text_of(&value, "name"),
                arguments: value.get("arguments").cloned().unwrap_or(Value::Null),
            },
            "result" => Event::Result {
                id: text_of(&value, "id"),
                name: text_of(&value, "name"),
                output: text_of(&value, "output"),
                is_error: value.get("ok").and_then(Value::as_bool) == Some(false),
            },
            "text" => Event::Text(text_of(&value, "text")),
            "permission" => Event::Permission {
                id: text_of(&value, "id"),
                tool: text_of(&value, "tool"),
                summary: text_of(&value, "summary"),
                arguments: value.get("arguments").cloned().unwrap_or(Value::Null),
            },
            "done" => Event::Done {
                text: text_of(&value, "text"),
            },
            "error" => Event::Failed {
                why: text_of(&value, "message"),
            },
            other => {
                return Err(format!(
                    "the worker wrote `{other}`, which the jsonl protocol does not define"
                ))
            }
        };
        Ok(vec![Out::Event(event)])
    }

    fn answer(&mut self, id: &str, decision: &Decision) -> Option<String> {
        let (allow, reason) = match decision {
            Decision::Allow => (true, String::new()),
            Decision::Deny(reason) => (false, reason.clone()),
            Decision::Defer => (
                false,
                "nobody answered this request, so it was refused".to_string(),
            ),
        };
        Some(json!({"type": "decision", "id": id, "allow": allow, "reason": reason}).to_string())
    }

    fn cancel(&mut self) -> Option<String> {
        if self.stopping {
            return None;
        }
        self.stopping = true;
        Some(json!({"type": "stop"}).to_string())
    }
}

/// The adapter for `protocol = "acp"`: the Agent Client Protocol, v1, JSON-RPC 2.0 over stdio.
///
/// The handshake is `initialize` → `session/new` → `session/prompt`; the agent streams
/// `session/update` notifications and may ask for permission with `session/request_permission`;
/// the turn ends with the `session/prompt` response and its `stopReason`.
///
/// **Proven against a fake only.** No ACP-speaking agent is installed on the machine this was built
/// on, so these shapes come from the published v1 schema and were exercised by the fake worker in
/// this file's tests — not by Pi, Copilot, Antigravity or anything else. The first real one is the
/// real test.
pub struct Acp {
    next_id: i64,
    /// Which of our requests each id is, so a response can be routed.
    waiting: HashMap<String, Kind>,
    session: Option<String>,
    /// The job, held until `session/new` has answered with an id to send it to.
    queued: Option<String>,
    /// `toolCallId` → the Eclipse tool name it was drawn as, for the update that closes it.
    names: HashMap<String, String>,
    /// Permission request id → what a reply needs: the id as it arrived, and the option a yes
    /// would select. A reply that changes the id's type (`99` to `"99"`) is a different request to
    /// a JSON-RPC peer, so the original value is kept.
    options: HashMap<String, Permission>,
    /// Every `agent_message_chunk` so far: the answer is their concatenation, not the response.
    text: String,
    /// `session/new` wants an absolute path.
    cwd: PathBuf,
    stopping: bool,
}

/// One outstanding permission request, as a reply needs it.
#[derive(Debug, Clone)]
struct Permission {
    reply_to: Value,
    allow: Option<String>,
}

/// What one of our ACP requests was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Initialize,
    NewSession,
    Prompt,
}

impl Acp {
    pub fn new(cwd: &Path) -> Self {
        Self {
            next_id: 1,
            waiting: HashMap::new(),
            session: None,
            queued: None,
            names: HashMap::new(),
            options: HashMap::new(),
            text: String::new(),
            cwd: cwd.to_path_buf(),
            stopping: false,
        }
    }

    /// A JSON-RPC request: an id we remember, so the answer can be routed.
    fn request(&mut self, method: &str, params: Value, kind: Kind) -> String {
        let id = self.next_id;
        self.next_id += 1;
        self.waiting.insert(id.to_string(), kind);
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
    }

    /// One `session/update`. `tool_call` opens a row, `tool_call_update` closes it, and the chunk
    /// kinds are the worker's words.
    fn update(&mut self, params: &Value) -> Vec<Out> {
        let update = params.get("update").cloned().unwrap_or(Value::Null);
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "agent_message_chunk" => {
                let text = chunk_text(&update);
                self.text.push_str(&text);
                vec![Out::Event(Event::Text(text))]
            }
            // Reasoning is the worker's own business; it is not shown as the answer.
            "agent_thought_chunk"
            | "user_message_chunk"
            | "plan"
            | "plan_update"
            | "current_mode_update"
            | "config_option_update" => Vec::new(),
            "tool_call" => {
                let id = text_of(&update, "toolCallId");
                let name = eclipse_name(&update);
                self.names.insert(id.clone(), name.clone());
                vec![Out::Event(Event::Call {
                    id,
                    name,
                    arguments: call_arguments(&update),
                })]
            }
            "tool_call_update" => {
                let status = update.get("status").and_then(Value::as_str).unwrap_or("");
                if status != "completed" && status != "failed" {
                    // `pending`/`in_progress` is the same row still running: a second row would
                    // show one call twice.
                    return Vec::new();
                }
                let id = text_of(&update, "toolCallId");
                let name = self
                    .names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "worker".to_string());
                vec![Out::Event(Event::Result {
                    id,
                    name,
                    output: tool_output(&update),
                    is_error: status == "failed",
                })]
            }
            other => vec![Out::Event(Event::Text(format!(
                "(the worker sent an update `{other}` this build does not draw)"
            )))],
        }
    }

    /// A permission request, put to Eclipse's gate as a [`Pending`].
    fn permission(&mut self, value: &Value, params: &Value) -> Vec<Out> {
        let id = value
            .get("id")
            .map(|id| id.to_string().trim_matches('"').to_string())
            .unwrap_or_default();
        let call = params.get("toolCall").cloned().unwrap_or(Value::Null);
        let allow = select_option(params, "allow");
        if allow.is_none() {
            // `#1296`: the agent offered no way to say yes, so a card could only be answered
            // `cancelled` whatever the person pressed. Refuse here, in the protocol's own words,
            // and never put the question to anybody.
            let reply = json!({
                "jsonrpc": "2.0",
                "id": value.get("id").cloned().unwrap_or(Value::Null),
                "result": {"outcome": {"outcome": "cancelled"}},
            });
            return vec![Out::Write(reply.to_string())];
        }
        self.options.insert(
            id.clone(),
            Permission {
                reply_to: value.get("id").cloned().unwrap_or(Value::Null),
                allow,
            },
        );
        vec![Out::Event(Event::Permission {
            id,
            tool: eclipse_name(&call),
            summary: call
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| "a tool call".to_string()),
            arguments: call_arguments(&call),
        })]
    }
}

impl Adapter for Acp {
    fn opening(&mut self) -> Vec<String> {
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false,
            },
            "clientInfo": {"name": "eclipse", "version": env!("CARGO_PKG_VERSION")},
        });
        vec![self.request("initialize", params, Kind::Initialize)]
    }

    fn prompt(&mut self, text: &str) -> Vec<String> {
        self.queued = Some(text.to_string());
        Vec::new()
    }

    fn read(&mut self, line: &str) -> Result<Vec<Out>, String> {
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("the worker wrote a line that is not JSON-RPC: {e}"))?;
        // A notification or a request *from* the agent: it has a method.
        if let Some(method) = value.get("method").and_then(Value::as_str) {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            return match method {
                "session/update" => Ok(self.update(&params)),
                "session/request_permission" => Ok(self.permission(&value, &params)),
                other => Err(format!(
                    "the worker asked for `{other}`, which this build does not answer"
                )),
            };
        }
        // A response to one of our requests.
        let id = value
            .get("id")
            .map(|id| id.to_string().trim_matches('"').to_string())
            .unwrap_or_default();
        let Some(kind) = self.waiting.remove(&id) else {
            return Ok(Vec::new());
        };
        if let Some(error) = value.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message");
            return Ok(vec![Out::Event(Event::Failed {
                why: format!("the worker refused a request: {message}"),
            })]);
        }
        let result = value.get("result").cloned().unwrap_or(Value::Null);
        match kind {
            Kind::Initialize => {
                let version = result
                    .get("protocolVersion")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if version != 1 {
                    return Ok(vec![Out::Event(Event::Failed {
                        why: format!(
                            "the worker speaks ACP version {version}; this build speaks 1"
                        ),
                    })]);
                }
                let params = json!({"cwd": self.cwd.display().to_string(), "mcpServers": []});
                Ok(vec![Out::Write(self.request(
                    "session/new",
                    params,
                    Kind::NewSession,
                ))])
            }
            Kind::NewSession => {
                let Some(session) = result.get("sessionId").and_then(Value::as_str) else {
                    return Ok(vec![Out::Event(Event::Failed {
                        why: "the worker created a session without an id".to_string(),
                    })]);
                };
                let session = session.to_string();
                self.session = Some(session.clone());
                let Some(text) = self.queued.take() else {
                    return Ok(Vec::new());
                };
                let params = json!({
                    "sessionId": session,
                    "prompt": [{"type": "text", "text": text}],
                });
                Ok(vec![Out::Write(self.request(
                    "session/prompt",
                    params,
                    Kind::Prompt,
                ))])
            }
            Kind::Prompt => {
                let stop = result
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let text = std::mem::take(&mut self.text);
                let event = match stop {
                    "end_turn" => Event::Done { text },
                    "cancelled" => Event::Failed {
                        why: "the worker was cancelled before it answered".to_string(),
                    },
                    "refusal" => Event::Failed {
                        why: "the worker refused the job".to_string(),
                    },
                    "max_tokens" | "max_turn_requests" => Event::Failed {
                        why: format!("the worker stopped at `{stop}` before it answered"),
                    },
                    other => Event::Failed {
                        why: format!("the worker stopped for an unknown reason `{other}`"),
                    },
                };
                Ok(vec![Out::Event(event)])
            }
        }
    }
    fn answer(&mut self, id: &str, decision: &Decision) -> Option<String> {
        let asked = self.options.remove(id)?;
        let allow = asked.allow;
        // A denial falls back to `cancelled`, which the protocol defines as "do not do it" and
        // which every agent understands. An allow with no matching option is never sent as a yes:
        // there is nothing to select, and inventing an option id would be a lie about what the
        // agent offered.
        let outcome = match (decision, allow) {
            (Decision::Allow, Some(option)) => {
                json!({"outcome": {"outcome": "selected", "optionId": option}})
            }
            _ => json!({"outcome": {"outcome": "cancelled"}}),
        };
        Some(json!({"jsonrpc": "2.0", "id": asked.reply_to, "result": outcome}).to_string())
    }

    fn cancel(&mut self) -> Option<String> {
        if self.stopping {
            return None;
        }
        self.stopping = true;
        let session = self.session.clone()?;
        Some(
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}})
                .to_string(),
        )
    }
}

/// The option id an allow should select, if the agent offered one.
///
/// `#1296`: `allow_once` wins over `allow_always`. An approval a person gave once must not become a
/// standing one because the agent happened to list its standing option first — the order of the
/// agent's list is not a statement about what the person agreed to. Any other `allow*` comes next,
/// in the agent's own order.
fn select_option(params: &Value, family: &str) -> Option<String> {
    let options = params.get("options").and_then(Value::as_array)?;
    let mut best: Option<(u8, &Value)> = None;
    for option in options {
        let Some(kind) = option.get("kind").and_then(Value::as_str) else {
            continue;
        };
        if !kind.starts_with(family) {
            continue;
        }
        let rank = match kind {
            "allow_once" => 0,
            "allow_always" => 2,
            _ => 1,
        };
        let better = match best {
            Some((kept, _)) => rank < kept,
            None => true,
        };
        if better {
            best = Some((rank, option));
        }
    }
    best.and_then(|(_, option)| option.get("optionId"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The Eclipse tool name a worker's call is drawn as.
///
/// ACP names the *kind* of work (`read`, `edit`, `execute`, …) and leaves the tool name to the
/// agent, so the adapter maps a kind onto the builtin whose call line already exists. A worker's
/// "read file" then reads like `read_file`, and no surface needs a second table.
fn eclipse_name(call: &Value) -> String {
    let kind = call.get("kind").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "read" => "read_file",
        "edit" if call_arguments(call).get("content").is_some() => "write_file",
        "edit" => "patch",
        "execute" => "shell",
        "search" => "search_files",
        "fetch" => "fetch",
        "delete" => "delete_file",
        "move" => "move_file",
        _ => call
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("worker call"),
    }
    .to_string()
}

/// The arguments a call is drawn with: `rawInput` when the agent sent one, with the file a
/// `locations` entry names filled in, so `read_file` can put a path in its sentence.
fn call_arguments(call: &Value) -> Value {
    let mut args = call.get("rawInput").cloned().unwrap_or(Value::Null);
    let named = call
        .get("locations")
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(|first| first.get("path"))
        .and_then(Value::as_str);
    if let Some(path) = named {
        if let Value::Object(map) = &mut args {
            map.entry("path").or_insert_with(|| json!(path));
        } else {
            args = json!({"path": path});
        }
    }
    args
}

/// The text of a chunk, which may be a `content` block or a bare `text`.
fn chunk_text(update: &Value) -> String {
    if let Some(text) = update
        .get("content")
        .and_then(|content| content.get("text"))
        .and_then(Value::as_str)
    {
        return text.to_string();
    }
    text_of(update, "text")
}

/// What a finished call produced, as text.
fn tool_output(update: &Value) -> String {
    if let Some(out) = update.get("rawOutput") {
        if let Some(text) = out.as_str() {
            return text.to_string();
        }
        if !out.is_null() {
            return out.to_string();
        }
    }
    let said: Vec<String> = update
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("content"))
                .filter_map(|inner| inner.get("text").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    said.join("\n")
}

fn text_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// One line off a pipe, or the fact that it was too long to keep.
enum Line {
    Text(String),
    TooLong(usize),
}

/// Read one `\n`-terminated line without ever holding more than `max` bytes of it.
///
/// `read_until` and `lines()` both grow a `Vec` to whatever the writer sent; this consumes the
/// buffer as it goes and keeps counting past the cap, so a worker that writes a gigabyte without a
/// newline costs a counter rather than the machine's memory (`#1280`).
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

/// Why a worker run ended badly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub why: String,
    pub exit: Option<i32>,
}

/// How the drain ended, before the exit status is read.
#[derive(Debug, Default)]
struct Ending {
    done: Option<String>,
    failure: Option<Failure>,
}

/// One worker, its process, and everything needed to end it.
///
/// The struct owns the child: [`stop`](Self::stop) is the polite ending, `Drop` the guarantee, and
/// both address the process *group*, so a worker started through `npx` or `sh -c` takes its
/// grandchildren with it.
pub struct Worker {
    name: String,
    child: Child,
    /// `None` once the worker has been told to stop: closing it is the end of the session for a
    /// line protocol, and a worker that only ends on EOF (most of them) needs it.
    stdin: Option<ChildStdin>,
    /// What the reader thread sends: a line, or the sentence that says why there will be no more.
    lines: Receiver<Result<String, String>>,
    stderr: Arc<Mutex<Vec<String>>>,
    adapter: Box<dyn Adapter>,
    /// `toolCallId` → name, so a result the protocol left unnamed still draws as the call did.
    names: HashMap<String, String>,
    timeout: Duration,
    /// `#1278`: what this entry says a permission request may do without asking, carried from the
    /// `[[worker]]` it was started from so the card is not always the answer.
    policy: Policy,
    stopped: bool,
    /// `#1679`: whether a `stop()` had to send `SIGKILL`. Remembered because `next_line` ends a
    /// worker on cancellation, and the `stop()` that reaps it afterwards sees `stopped` and used to
    /// answer `false` — so a worker we killed was reported as one that crashed on signal 9.
    killed: bool,
}

impl Worker {
    /// Start one worker in `workspace`, in its own process group.
    pub fn start(spec: &Spec, workspace: &Path) -> Result<Self, String> {
        spec.validate()?;
        let (program, args) = spec
            .command
            .split_first()
            .ok_or_else(|| format!("worker `{}` has no `command`", spec.name))?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The scrubbed baseline every child of this process gets, plus the names this entry asks
        // for — never this process's provider keys (`#842`).
        crate::childenv::scrub(&mut cmd);
        for name in &spec.env {
            if let Ok(value) = std::env::var(name) {
                cmd.env(name, value);
            }
        }
        #[cfg(unix)]
        {
            // `#418`: its own group, so the whole tree can be addressed at once.
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start worker `{}`: {e}", spec.name))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("worker `{}` has no stdin", spec.name))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("worker `{}` has no stdout", spec.name))?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let (tx, lines) = std::sync::mpsc::sync_channel(LINE_QUEUE);
        let who = spec.name.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_line_capped(&mut reader, MAX_LINE_BYTES) {
                    Ok(Some(Line::Text(line))) => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    // `#1280`: a line this build cannot hold is a run it cannot finish. Saying so
                    // names the ceiling instead of the heap that would have held the line.
                    Ok(Some(Line::TooLong(bytes))) => {
                        let _ = tx.send(Err(format!(
                            "worker `{who}` printed {bytes} bytes with no newline in one line; \
                             the ceiling is {MAX_LINE_BYTES} bytes, so the run was stopped"
                        )));
                        break;
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx.send(Err(format!("could not read from worker `{who}`: {e}")));
                        break;
                    }
                }
            }
        });
        if let Some(mut err) = child.stderr.take() {
            let tail = Arc::clone(&stderr);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(&mut err);
                let keep = |line: String| {
                    if let Ok(mut held) = tail.lock() {
                        held.push(line);
                        if held.len() > STDERR_LINES {
                            held.remove(0);
                        }
                    }
                };
                loop {
                    match read_line_capped(&mut reader, MAX_LINE_BYTES) {
                        Ok(Some(Line::Text(line))) => keep(line),
                        // The tail is a failure sentence, not a log: a line this build cannot hold
                        // is dropped in place rather than buffered (`#1280`).
                        Ok(Some(Line::TooLong(bytes))) => {
                            keep(format!("[{bytes} bytes of stderr on one line, dropped]"))
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            });
        }
        let adapter: Box<dyn Adapter> = match spec.protocol {
            Protocol::Jsonl => Box::new(Jsonl::default()),
            Protocol::Acp => Box::new(Acp::new(workspace)),
        };
        Ok(Self {
            name: spec.name.clone(),
            child,
            stdin: Some(stdin),
            lines,
            stderr,
            adapter,
            names: HashMap::new(),
            timeout: spec.timeout(),
            policy: spec.policy,
            stopped: false,
            killed: false,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The tail of what it wrote to stderr, for a failure sentence.
    pub fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .map(|held| held.join("\n").trim().to_string())
            .unwrap_or_default()
    }

    fn write(&mut self, line: &str) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            // Already told to stop: a late event has nowhere to go and nothing to say.
            return Ok(());
        };
        writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("could not write to worker `{}`: {e}", self.name))
    }

    fn write_all(&mut self, lines: Vec<String>) -> Result<(), String> {
        for line in lines {
            self.write(&line)?;
        }
        Ok(())
    }

    /// The next line, or `None` once the worker's stdout has closed. Bounded by `deadline` and by
    /// `cancel`, so neither a silent worker nor a cancelled turn can hold the thread.
    fn next_line(&mut self, deadline: Instant, cancel: &Cancel) -> Result<Option<String>, Failure> {
        loop {
            if cancel.is_cancelled() {
                self.stop();
                return Err(Failure {
                    why: format!("worker `{}` was cancelled", self.name),
                    exit: None,
                });
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let secs = self.timeout.as_secs();
                self.stop();
                return Err(Failure {
                    why: format!(
                        "worker `{}` did not finish within its {secs} s window and was stopped",
                        self.name
                    ),
                    exit: None,
                });
            }
            match self.lines.recv_timeout(left.min(TICK)) {
                Ok(Ok(line)) => return Ok(Some(line)),
                Ok(Err(why)) => return Err(Failure { why, exit: None }),
                Err(RecvTimeoutError::Timeout) => continue,
                // The reader thread is gone: stdout closed.
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }

    /// Hand the job over and drain the worker until it ends.
    fn drive(
        &mut self,
        prompt: &str,
        deadline: Instant,
        cancel: &Cancel,
        gate: &Gate,
        sink: Option<&Sink>,
        calls: &mut usize,
    ) -> Ending {
        let mut ending = Ending::default();
        // Both taken before either write: `opening` and `prompt` borrow the adapter mutably, and
        // `write_all` borrows the worker.
        let mut opening = self.adapter.opening();
        opening.extend(self.adapter.prompt(prompt));
        if let Err(why) = self.write_all(opening) {
            ending.failure = Some(Failure { why, exit: None });
            return ending;
        }
        loop {
            let line = match self.next_line(deadline, cancel) {
                Ok(Some(line)) => line,
                Ok(None) => return ending,
                Err(why) => {
                    ending.failure = Some(why);
                    return ending;
                }
            };
            let outs = match self.adapter.read(&line) {
                Ok(outs) => outs,
                Err(why) => {
                    ending.failure = Some(Failure { why, exit: None });
                    return ending;
                }
            };
            for out in outs {
                match out {
                    Out::Write(line) => {
                        if let Err(why) = self.write(&line) {
                            ending.failure = Some(Failure { why, exit: None });
                            return ending;
                        }
                    }
                    Out::Event(event) => self.report(event, gate, sink, calls, &mut ending),
                }
            }
            if ending.done.is_some() || ending.failure.is_some() {
                // One job per process: the turn is over, and the caller's thread is waiting to
                // read the exit status. Draining further would only wait for a prompt nobody sends.
                return ending;
            }
        }
    }

    /// One event, onto the turn's stream, into the ending, or to the gate.
    fn report(
        &mut self,
        event: Event,
        gate: &Gate,
        sink: Option<&Sink>,
        calls: &mut usize,
        ending: &mut Ending,
    ) {
        match event {
            Event::Call {
                id,
                name,
                arguments,
            } => {
                *calls += 1;
                self.names.insert(id.clone(), name.clone());
                if let Some(sink) = sink {
                    sink(AgentEvent::ToolCall {
                        call_id: id,
                        name,
                        arguments: arguments.to_string(),
                    });
                }
            }
            Event::Result {
                id,
                name,
                output,
                is_error,
            } => {
                let name = if name.is_empty() {
                    self.names.get(&id).cloned().unwrap_or_default()
                } else {
                    name
                };
                if let Some(sink) = sink {
                    sink(AgentEvent::ToolResult {
                        call_id: id,
                        name,
                        output,
                        is_error,
                    });
                }
            }
            Event::Text(text) => {
                if let Some(sink) = sink {
                    sink(AgentEvent::Delta(text));
                }
            }
            Event::Permission {
                id,
                tool,
                summary,
                arguments,
            } => {
                // `#1279`: the identity a card shows is this build's, not the worker's. The
                // protocol's own id is kept for `answer` — a reply has to name the request the
                // worker made — while the card names the program that is asking, and its id
                // cannot collide with a builtin's when `approvals::Recorded` replays it.
                let summary = format!("worker `{}`: {summary}", self.name);
                let pending = Pending::new(
                    format!("{}:{}", self.name, id),
                    tool,
                    summary,
                    arguments.to_string(),
                );
                // `#1278`: what the entry says happens before the gate is consulted. `ask` is the
                // default because a worker being a different program is not a reason to stop
                // asking; `deny` and `allow` are the operator having answered already.
                let decision = match self.policy {
                    Policy::Deny => Decision::Deny(format!(
                        "worker `{}` is declared with `policy = \"deny\"`, so its requests are \
                         refused without asking anybody",
                        self.name
                    )),
                    Policy::Allow => Decision::Allow,
                    Policy::Ask => gate.ask(pending),
                };
                let line = self.adapter.answer(&id, &decision);
                if let Some(line) = line {
                    if let Err(why) = self.write(&line) {
                        ending.failure = Some(Failure { why, exit: None });
                    }
                }
            }
            Event::Done { text } => ending.done = Some(text),
            Event::Failed { why } => ending.failure = Some(Failure { why, exit: None }),
        }
    }

    /// End it: the protocol's own stop, a moment for it, then the group.
    ///
    /// The answer is whether this call had to *kill* it. That is the one thing the caller cannot see
    /// afterwards — a `SIGKILL` and a worker that died on its own both come back as signal 9 — and
    /// it is what separates "we ended a worker that had already said `done`" from "the worker
    /// crashed" (`#1517`).
    pub fn stop(&mut self) -> bool {
        if self.stopped {
            return self.killed;
        }
        self.stopped = true;
        // Bound first: `cancel` borrows the adapter mutably, `write` borrows the worker mutably.
        let goodbye = self.adapter.cancel();
        if let Some(line) = goodbye {
            let _ = self.write(&line);
        }
        // EOF is the polite end: nearly every CLI worker is `for line in stdin`, so closing the
        // pipe is what makes it exit instead of waiting for a prompt that will never come.
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                // `#1296`: the child is gone, but a worker that backgrounded a daemon left it in
                // the group this worker owned, and the group outlives its leader. This is the one
                // call that ends it — returning here left the daemon running with the pipe.
                #[cfg(unix)]
                crate::tools::pgroup::kill_now(self.child.id());
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        #[cfg(unix)]
        crate::tools::pgroup::kill_now(self.child.id());
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.killed = true;
        true
    }
}

impl Drop for Worker {
    /// The one guarantee: whoever holds a `Worker` cannot leave a live child behind it.
    fn drop(&mut self) {
        if !self.stopped {
            self.stop();
        }
    }
}

/// The bridge from the worker's blocking thread to the run's async approval gate.
#[derive(Clone)]
struct Gate {
    tx: tokio::sync::mpsc::Sender<Asked>,
}

/// A permission request on its way to the gate, and the channel its answer comes back on.
struct Asked {
    pending: Pending,
    reply: std::sync::mpsc::Sender<Decision>,
}

impl Gate {
    /// Ask the gate and wait. Called from the worker's own thread, which is why the wait is a plain
    /// channel receive: the async side does the awaiting.
    fn ask(&self, pending: Pending) -> Decision {
        let (tx, rx) = std::sync::mpsc::channel();
        if self.tx.blocking_send(Asked { pending, reply: tx }).is_err() {
            return Decision::Deny("the approval gate closed before the request arrived".into());
        }
        rx.recv().unwrap_or_else(|_| {
            Decision::Deny("the approval gate closed before it answered".into())
        })
    }
}

/// What a finished worker produced.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub answer: Result<String, String>,
    /// How many calls it announced, for the caller's footer.
    pub calls: usize,
    pub exit: Option<i32>,
}

impl Outcome {
    pub fn failed(&self) -> bool {
        self.answer.is_err()
    }
}

/// What the blocking thread hands back: no process, just what happened to it.
struct Finished {
    ending: Ending,
    exit: Option<i32>,
    /// `#1373`: `code()` is `None` when a signal killed the process, so `exit` alone cannot tell a
    /// clean exit from a `SIGKILL` — the status's own answer is kept beside it.
    success: bool,
    /// The signal that ended it, where the platform has them.
    signal: Option<i32>,
    /// `#1517`: this process ended it, rather than watching it end. A signal we sent after the
    /// worker said `done` is the ending that was asked for, not a crash.
    killed: bool,
    stderr: String,
    calls: usize,
}

/// Run one worker to its final answer.
///
/// The rule that matters: **the exit status decides.** A worker that says `done` and then exits
/// non-zero has failed, and the sentence names the status rather than returning the text it printed
/// on the way out. An `error` event fails the call too, even on exit 0 — the two halves of the
/// Hermes trap.
pub async fn run(
    spec: &Spec,
    prompt: &str,
    workspace: &Path,
    approver: &dyn Approver,
    cancel: &Cancel,
    sink: Option<&Sink>,
) -> Outcome {
    let name = spec.name.clone();
    // `#2779`: a token already cancelled when `run` is called — a flare job whose `job_cancel` was
    // set by `watch_cancel` while it waited on the semaphore permit in `flares::gated` — used to
    // spawn the worker binary and write `opening` + `prompt` to its stdin before the first
    // `next_line` noticed. A run that is already over costs nothing.
    if cancel.is_cancelled() {
        return Outcome {
            answer: Err(format!("worker `{name}` was cancelled before it started")),
            calls: 0,
            exit: None,
        };
    }
    let mut worker = match Worker::start(spec, workspace) {
        Ok(worker) => worker,
        Err(why) => {
            return Outcome {
                answer: Err(why),
                calls: 0,
                exit: None,
            }
        }
    };
    let deadline = Instant::now() + spec.timeout();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Asked>(4);
    let gate = Gate { tx };
    let sink = sink.cloned();
    let prompt = prompt.to_string();
    // Two clones: one for the thread that drives the worker, one for the gate below, which has to
    // see `/stop` while it is waiting for an answer (`#1296`).
    let worker_cancel = cancel.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let mut calls = 0usize;
        let ending = worker.drive(
            &prompt,
            deadline,
            &worker_cancel,
            &gate,
            sink.as_ref(),
            &mut calls,
        );
        // Ended first — a `done` leaves the worker waiting for a prompt that will never come —
        // then reaped, so the status is this worker's own and not a group's.
        let killed = worker.stop();
        let status = worker
            .child
            .try_wait()
            .ok()
            .flatten()
            .or_else(|| worker.child.wait().ok());
        let exit = status.as_ref().and_then(|s| s.code());
        let success = status.as_ref().is_some_and(|s| s.success());
        let signal = status.as_ref().and_then(signal_of);
        let stderr = worker.stderr_tail();
        Finished {
            ending,
            exit,
            success,
            signal,
            killed,
            stderr,
            calls,
        }
    });

    // The gate is awaited here, on the run's own thread — the one place allowed to block on a
    // person — while the worker waits on its own thread for the answer.
    //
    // `#1296`: a question is raced against `/stop` and against the deadline rather than awaited
    // inside the branch that receives it. Awaiting it there meant neither could reach a person who
    // had walked away from the card until they came back and pressed something — the worker held
    // its thread, and the turn held the run.
    let mut handle = handle;
    let mut gate_closed = false;
    let answer_deadline = tokio::time::Instant::from_std(deadline);
    let mut asking: Option<Pending> = None;
    let mut reply: Option<std::sync::mpsc::Sender<Decision>> = None;
    let finished = loop {
        if let Some(pending) = asking.take() {
            let decision = tokio::select! {
                decision = approver.decide(&pending) => decision,
                // Nobody answered: the worker is told no, and the run ends the way a cancel always
                // does — with the request refused rather than hanging on a card nobody is reading.
                _ = cancel.cancelled() => Decision::Deny(
                    format!("the run was cancelled before anyone answered worker `{name}`"),
                ),
                _ = tokio::time::sleep_until(answer_deadline) => Decision::Deny(format!(
                    "worker `{name}` asked for permission and nobody answered within its {} s \
                     window, so the request was refused",
                    spec.timeout().as_secs()
                )),
                joined = &mut handle => break joined,
            };
            if let Some(reply) = reply.take() {
                let _ = reply.send(decision);
            }
            continue;
        }
        tokio::select! {
            next = rx.recv(), if !gate_closed => {
                match next {
                    Some(asked) => {
                        asking = Some(asked.pending);
                        reply = Some(asked.reply);
                    }
                    None => gate_closed = true,
                }
            }
            joined = &mut handle => break joined,
        }
    };
    let finished = match finished {
        Ok(finished) => finished,
        Err(e) => {
            return Outcome {
                answer: Err(format!("the worker thread `{name}` failed: {e}")),
                calls: 0,
                exit: None,
            }
        }
    };
    verdict(&name, finished)
}

/// The signal that killed a process, where the platform has them.
#[cfg(unix)]
fn signal_of(status: &std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(status)
}

#[cfg(not(unix))]
fn signal_of(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// The verdict, and the only place it is decided.
fn verdict(name: &str, finished: Finished) -> Outcome {
    let Finished {
        ending,
        exit,
        success,
        signal,
        killed,
        stderr,
        calls,
    } = finished;
    // A run that did not end cleanly is a failure, whatever the worker claimed on the way out:
    // what it said is not an answer, and saying it was would be the Hermes bug.
    //
    // `#1373`: the test used to be `exit.filter(|code| *code != 0)`, and `code()` is `None` for a
    // process a signal killed — so a worker with `SIGSEGV`, or one that hung until `Worker::stop()`
    // sent `SIGKILL`, had already said `done` and was recorded as a success. The status's own
    // answer decides now; `exit` only supplies the number when there is one.
    //
    // `#1517`: but a signal *this process* sent, after the worker said `done`, is not the crash
    // `#1373` was about — it is `stop`'s own 300 ms deadline running out on a worker that was
    // tearing a session down, and reading it as a death threw its answer away. A kill we did not
    // send (`killed == false`) still fails here, whatever it said first.
    // `#1774`: a kill this process sent on cancellation or deadline is the *reason* the run
    // ended, not a crash to report on top of it. A `failure` was already recorded by whoever
    // cancelled, and it is the sentence the reader needs.
    if !success && !(killed && (ending.done.is_some() || ending.failure.is_some())) {
        let how = match (exit, signal) {
            (Some(code), _) => format!("exited with status {code}"),
            (None, Some(number)) => format!("was killed by signal {number}"),
            (None, None) => "ended without an exit status".to_string(),
        };
        let said = ending
            .failure
            .map(|f| format!(": {}", f.why))
            .unwrap_or_default();
        let tail = if stderr.is_empty() {
            String::new()
        } else {
            format!("\n{stderr}")
        };
        return Outcome {
            answer: Err(format!("worker `{name}` {how}{said}{tail}")),
            calls,
            exit,
        };
    }
    if let Some(failure) = ending.failure {
        return Outcome {
            answer: Err(failure.why),
            calls,
            exit,
        };
    }
    let answer = match ending.done {
        Some(text) if !text.trim().is_empty() => Ok(text),
        Some(_) => Err(format!(
            "worker `{name}` finished without any text to return"
        )),
        None => Err(format!(
            "worker `{name}` exited without saying it had finished"
        )),
    };
    Outcome {
        answer,
        calls,
        exit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    fn python() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Write a fake worker and describe it. A fake is the only honest way to test a protocol that
    /// no installed binary speaks.
    fn fake(dir: &Path, name: &str, body: &str, protocol: Protocol) -> Spec {
        let script = dir.join(format!("{name}.py"));
        std::fs::write(&script, body).unwrap();
        Spec {
            name: name.to_string(),
            command: vec!["python3".to_string(), script.display().to_string()],
            protocol,
            env: vec!["PATH".into(), "HOME".into()],
            timeout_secs: Some(20),
            policy: Policy::Ask,
            disabled: false,
        }
    }

    /// The gate, as a test sees it: what it was asked, and the one answer it gives.
    struct Recorder {
        seen: Mutex<Vec<Pending>>,
        answer: Decision,
    }

    impl Recorder {
        fn new(answer: Decision) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                answer,
            }
        }

        fn asked(&self) -> Vec<Pending> {
            self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    #[async_trait]
    impl Approver for Recorder {
        async fn decide(&self, call: &Pending) -> Decision {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(call.clone());
            self.answer.clone()
        }
    }

    /// Collects the turn's stream, so a test can read the rows a surface would draw.
    fn rows() -> (Sink, Arc<Mutex<Vec<AgentEvent>>>) {
        let seen: Arc<Mutex<Vec<AgentEvent>>> = Arc::default();
        let held = Arc::clone(&seen);
        let sink: Sink = Arc::new(move |event| {
            held.lock().unwrap_or_else(|e| e.into_inner()).push(event);
        });
        (sink, seen)
    }

    /// A worker that reports three calls, in order, and answers.
    const THREE_CALLS: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    def say(obj):
        sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()
    say({"type": "call", "id": "c1", "name": "read_file", "arguments": {"path": "src/main.rs"}})
    say({"type": "result", "id": "c1", "ok": True, "name": "read_file", "output": "fn main() {}"})
    say({"type": "call", "id": "c2", "name": "patch", "arguments": {"path": "src/main.rs"}})
    say({"type": "result", "id": "c2", "ok": True, "name": "patch", "output": "patched"})
    say({"type": "call", "id": "c3", "name": "shell", "arguments": {"command": "cargo test"}})
    say({"type": "result", "id": "c3", "ok": True, "name": "shell", "output": "ok"})
    say({"type": "text", "text": "done with the job"})
    say({"type": "done", "text": "finished: three calls"})
"#;

    #[tokio::test]
    async fn a_worker_session_streams_events_as_calls() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(tmp.path(), "three", THREE_CALLS, Protocol::Jsonl);
        let (sink, seen) = rows();
        let outcome = run(
            &spec,
            "do the job",
            tmp.path(),
            &Recorder::new(Decision::Allow),
            &Cancel::new(),
            Some(&sink),
        )
        .await;
        assert_eq!(outcome.answer.as_deref(), Ok("finished: three calls"));
        assert_eq!(outcome.calls, 3);

        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let names: Vec<String> = seen
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolCall { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["read_file", "patch", "shell"], "{seen:#?}");
        // The same three rows the dashboard and the terminal already draw: a worker's read is a
        // builtin's read, not a second table with a second set of words.
        let phrases: Vec<String> = seen
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolCall {
                    name, arguments, ..
                } => Some(crate::present::call(name, arguments, None).words),
                _ => None,
            })
            .collect();
        assert_eq!(
            phrases,
            ["Reading src/main.rs", "Editing src/main.rs", "Running"],
            "{phrases:?}"
        );
        let results = seen
            .iter()
            .filter(|event| matches!(event, AgentEvent::ToolResult { .. }))
            .count();
        assert_eq!(results, 3, "every call row is closed: {seen:#?}");
    }

    /// The trap, in its exact shape: the worker says it finished, and then exits non-zero.
    const DIES_AFTER_DONE: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    sys.stdout.write(json.dumps({"type": "done", "text": "everything worked"}) + "\n")
    sys.stdout.flush()
    sys.stderr.write("provider returned 500\n")
    sys.exit(1)
"#;

    #[tokio::test]
    async fn a_worker_that_dies_mid_run_is_an_error() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(tmp.path(), "dies", DIES_AFTER_DONE, Protocol::Jsonl);
        let outcome = run(
            &spec,
            "do the job",
            tmp.path(),
            &Recorder::new(Decision::Allow),
            &Cancel::new(),
            None,
        )
        .await;
        let why = outcome
            .answer
            .expect_err("a worker that exited 1 must not report success");
        assert!(
            why.contains("exited with status 1"),
            "the sentence names the exit code: {why}"
        );
        assert!(
            !why.contains("everything worked"),
            "the last thing it printed is not an answer: {why}"
        );
        assert!(
            why.contains("provider returned 500"),
            "stderr is kept: {why}"
        );
        assert_eq!(outcome.exit, Some(1));
    }

    /// `#1373`: the same trap one shape further along — the worker says `done`, and is then killed
    /// by a signal. `status.code()` is `None` for a signal death, so the old
    /// `exit.filter(|code| *code != 0)` had nothing to test and reported a crashed worker as a
    /// pass. The pause after the `done` line is the point: the run has read it before the kill.
    ///
    /// The pause is short on purpose (`#1517`): this is the case where *nobody here* sent the
    /// signal, so the death has to land inside `stop`'s 300 ms grace — otherwise the parent's own
    /// kill wins the race and the test would be asserting the opposite rule.
    #[cfg(unix)]
    const KILLED_AFTER_DONE: &str = r#"#!/usr/bin/env python3
import json, os, signal, sys, time

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    sys.stdout.write(json.dumps({"type": "done", "text": "everything worked"}) + "\n")
    sys.stdout.flush()
    time.sleep(0.05)
    os.kill(os.getpid(), signal.SIGKILL)
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_killed_by_a_signal_is_not_a_pass() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(tmp.path(), "killed", KILLED_AFTER_DONE, Protocol::Jsonl);
        let outcome = run(
            &spec,
            "do the job",
            tmp.path(),
            &Recorder::new(Decision::Allow),
            &Cancel::new(),
            None,
        )
        .await;
        let why = outcome
            .answer
            .expect_err("a worker killed by SIGKILL must not report success");
        assert!(
            why.contains("was killed by signal 9"),
            "the sentence names the signal: {why}"
        );
        assert!(
            !why.contains("everything worked"),
            "what it printed on the way out is not an answer: {why}"
        );
        assert_eq!(outcome.exit, None, "there is no exit code to report");
    }

    /// `#1517`: says `done`, then needs longer than `stop`'s 300 ms to shut down (an `npx` teardown,
    /// a session flush). The answer is already read; the kill is ours.
    const SLOW_AFTER_DONE: &str = r#"#!/usr/bin/env python3
import json, sys, time

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    sys.stdout.write(json.dumps({"type": "done", "text": "everything worked"}) + "\n")
    sys.stdout.flush()
    time.sleep(1.5)
"#;

    /// `#1517`: a kill *this process* sent, after the worker said `done`, is the ending that was
    /// asked for — not the crash `#1373` is about.
    #[tokio::test]
    async fn a_kill_we_sent_after_a_worker_said_done_keeps_its_answer() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(tmp.path(), "slow", SLOW_AFTER_DONE, Protocol::Jsonl);
        let outcome = run(
            &spec,
            "do the job",
            tmp.path(),
            &Recorder::new(Decision::Allow),
            &Cancel::new(),
            None,
        )
        .await;
        assert_eq!(
            outcome.answer.as_deref(),
            Ok("everything worked"),
            "a worker that said `done` and then took its time lost its answer: {outcome:?}"
        );
        assert!(
            !outcome.failed(),
            "a shut-down we ended ourselves is not a hard failure: {outcome:?}"
        );
    }

    /// The other half, and the reason the two cannot be one rule: an `error` event fails the call
    /// even when the process was killed by us afterwards.
    #[tokio::test]
    async fn a_kill_we_sent_does_not_rescue_a_worker_that_reported_a_failure() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(
            tmp.path(),
            "slow-error",
            &SLOW_AFTER_DONE.replace(
                r#"{"type": "done", "text": "everything worked"}"#,
                r#"{"type": "error", "message": "the provider rejected the request"}"#,
            ),
            Protocol::Jsonl,
        );
        let outcome = run(
            &spec,
            "do the job",
            tmp.path(),
            &Recorder::new(Decision::Allow),
            &Cancel::new(),
            None,
        )
        .await;
        let why = outcome
            .answer
            .expect_err("a worker that said it failed has failed, whatever ended it");
        assert!(
            why.contains("the provider rejected the request"),
            "the reason it gave is the answer: {why}"
        );
    }

    /// The other half: exit 0, but the worker says it failed.
    const ERROR_EVENT: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    sys.stdout.write(json.dumps({"type": "call", "id": "c1", "name": "shell", "arguments": {"command": "true"}}) + "\n")
    sys.stdout.write(json.dumps({"type": "error", "message": "the provider rejected the request"}) + "\n")
    sys.stdout.flush()
"#;

    #[tokio::test]
    async fn an_error_event_fails_the_call_on_a_zero_exit() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(tmp.path(), "erring", ERROR_EVENT, Protocol::Jsonl);
        let outcome = run(
            &spec,
            "do the job",
            tmp.path(),
            &Recorder::new(Decision::Allow),
            &Cancel::new(),
            None,
        )
        .await;
        let why = outcome.answer.expect_err("an error event is a failure");
        assert_eq!(why, "the provider rejected the request");
        assert_eq!(outcome.exit, Some(0), "the status was not what failed it");
    }

    /// An ACP worker: a full handshake, one call, one permission request, and the deny coming back.
    const ACP_WORKER: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

session = None
prompt_id = None
for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": msg["id"],
              "result": {"sessionId": "sess-1"}})
    elif method == "session/prompt":
        session, prompt_id = msg["params"]["sessionId"], msg["id"]
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session, "update": {
                "sessionUpdate": "tool_call", "toolCallId": "t1",
                "title": "Edit src/main.rs", "kind": "edit",
                "status": "in_progress", "locations": [{"path": "src/main.rs"}]}}})
        send({"jsonrpc": "2.0", "id": 99, "method": "session/request_permission",
              "params": {"sessionId": session,
                         "toolCall": {"toolCallId": "t1", "title": "Edit src/main.rs",
                                      "kind": "edit", "status": "pending"},
                         "options": [
                             {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                             {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}})
    elif msg.get("id") == 99:
        with open(sys.argv[1], "w") as f:
            f.write(json.dumps(msg))
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session, "update": {
                "sessionUpdate": "tool_call_update", "toolCallId": "t1",
                "status": "failed", "rawOutput": "permission refused"}}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session, "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "I could not edit the file"}}}})
        send({"jsonrpc": "2.0", "id": prompt_id,
              "result": {"stopReason": "end_turn"}})
"#;

    #[tokio::test]
    async fn a_workers_permission_request_reaches_the_gate() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let answer_file = tmp.path().join("answer.json");
        let mut spec = fake(tmp.path(), "acp", ACP_WORKER, Protocol::Acp);
        spec.command.push(answer_file.display().to_string());
        let gate = Recorder::new(Decision::Deny("that file is not ours".to_string()));
        let (sink, seen) = rows();
        let outcome = run(
            &spec,
            "edit the file",
            tmp.path(),
            &gate,
            &Cancel::new(),
            Some(&sink),
        )
        .await;
        assert_eq!(
            outcome.answer.as_deref(),
            Ok("I could not edit the file"),
            "{outcome:?}"
        );

        let asked = gate.asked();
        assert_eq!(asked.len(), 1, "one request, one card: {asked:#?}");
        assert_eq!(
            asked[0].tool, "patch",
            "an edit is drawn as the builtin patch"
        );
        assert_eq!(asked[0].summary, "worker `acp`: Edit src/main.rs");

        // The deny reached the worker, in the protocol's own words: `cancelled`, not a yes.
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&answer_file).unwrap()).unwrap();
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "cancelled",
            "{reply:#?}"
        );
        assert!(
            reply["result"]["outcome"].get("optionId").is_none(),
            "a denial must not name an option: {reply:#?}"
        );

        // The row the refusal produced is a failed call, named as the worker named it.
        let failed = seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolResult { is_error: true, .. }));
        assert!(failed, "the refused call is drawn as a failure");
    }

    /// `#1278` and `#1279`: the entry's policy decides before anybody is asked, the card names the
    /// program that is asking, and the protocol's own id is still what the worker is answered on.
    #[tokio::test]
    async fn a_workers_policy_decides_and_the_card_names_the_worker() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();

        // `ask` — the default — still puts one card, and that card says whose request it is.
        let answer_file = tmp.path().join("asked.json");
        let mut spec = fake(tmp.path(), "acp-asked", ACP_WORKER, Protocol::Acp);
        spec.command.push(answer_file.display().to_string());
        let gate = Recorder::new(Decision::Deny("that file is not ours".to_string()));
        let outcome = run(
            &spec,
            "edit the file",
            tmp.path(),
            &gate,
            &Cancel::new(),
            None,
        )
        .await;
        assert_eq!(outcome.answer.as_deref(), Ok("I could not edit the file"));
        let asked = gate.asked();
        assert_eq!(asked.len(), 1, "one request, one card: {asked:#?}");
        assert_eq!(
            asked[0].call_id, "acp-asked:99",
            "the id a card carries names the worker, so a replay cannot answer a builtin's call"
        );
        assert_eq!(
            asked[0].summary, "worker `acp-asked`: Edit src/main.rs",
            "the card says which program is asking"
        );
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&answer_file).unwrap()).unwrap();
        assert_eq!(
            reply["id"], 99,
            "the raw protocol id is still what the adapter answers: {reply:#?}"
        );

        // `allow`: answered without a card, and the worker gets its own protocol's yes.
        let allowed_file = tmp.path().join("allowed.json");
        let mut spec = fake(tmp.path(), "acp-allowed", ACP_WORKER, Protocol::Acp);
        spec.command.push(allowed_file.display().to_string());
        spec.policy = Policy::Allow;
        let gate = Recorder::new(Decision::Deny("this answer is never asked for".to_string()));
        let outcome = run(
            &spec,
            "edit the file",
            tmp.path(),
            &gate,
            &Cancel::new(),
            None,
        )
        .await;
        assert_eq!(outcome.answer.as_deref(), Ok("I could not edit the file"));
        assert!(
            gate.asked().is_empty(),
            "`policy = \"allow\"` answers without a card: {:#?}",
            gate.asked()
        );
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&allowed_file).unwrap()).unwrap();
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "yes",
            "an allow selects the protocol's own option: {reply:#?}"
        );

        // `deny`: refused without a card, with a sentence that names the entry.
        let denied_file = tmp.path().join("denied.json");
        let mut spec = fake(tmp.path(), "acp-denied", ACP_WORKER, Protocol::Acp);
        spec.command.push(denied_file.display().to_string());
        spec.policy = Policy::Deny;
        let gate = Recorder::new(Decision::Allow);
        let outcome = run(
            &spec,
            "edit the file",
            tmp.path(),
            &gate,
            &Cancel::new(),
            None,
        )
        .await;
        assert_eq!(outcome.answer.as_deref(), Ok("I could not edit the file"));
        assert!(
            gate.asked().is_empty(),
            "`policy = \"deny\"` refuses without a card: {:#?}",
            gate.asked()
        );
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&denied_file).unwrap()).unwrap();
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "cancelled",
            "a refusal is the protocol's `cancelled`, never a yes: {reply:#?}"
        );
    }

    /// `#1280`: one line with no newline in it is not a line this build can hold.
    const ONE_LONG_LINE: &str = r#"#!/usr/bin/env python3
import sys

for line in sys.stdin:
    if not line.strip():
        continue
    chunk = b"x" * (1024 * 1024)
    for _ in range(9):
        sys.stdout.buffer.write(chunk)
    sys.stdout.buffer.flush()
    sys.stdout.write("\n")
    sys.stdout.flush()
"#;

    #[tokio::test]
    async fn an_over_long_line_fails_the_worker() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(tmp.path(), "longline", ONE_LONG_LINE, Protocol::Jsonl);
        let outcome = run(
            &spec,
            "do the job",
            tmp.path(),
            &Recorder::new(Decision::Allow),
            &Cancel::new(),
            None,
        )
        .await;
        let why = outcome
            .answer
            .expect_err("a worker that printed nine megabytes without a newline must fail");
        assert!(
            why.contains("the ceiling is 8388608 bytes"),
            "the sentence names the ceiling: {why}"
        );
    }

    /// `#1280`: a worker that floods while nobody is reading must be stopped by the queue, not by
    /// the heap. The counter file is the proof: with an unbounded channel the reader drains every
    /// line into memory and the worker runs to its end.
    /// A worker that will not end when asked: it reads no stdin and ignores `SIGTERM`.
    const STUBBORN: &str = r#"#!/usr/bin/env python3
import signal, time

signal.signal(signal.SIGTERM, signal.SIG_IGN)
while True:
    time.sleep(0.05)
"#;

    const FLOODER: &str = r#"#!/usr/bin/env python3
import sys

counter = sys.argv[1]
line = "y" * 400 + "\n"
for _ in range(20000):
    sys.stdout.write(line)
    sys.stdout.flush()
with open(counter, "a") as f:
    f.write("END\n")
"#;

    /// `#1679`: `next_line` ends a worker on cancellation, and the `stop()` that reaps it
    /// afterwards saw `stopped` and answered `false` — so a worker this process had killed was
    /// reported as one that crashed on signal 9, with "was cancelled" as the only clue.
    #[test]
    fn a_stop_that_had_to_kill_says_so_to_every_later_caller() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(tmp.path(), "stubborn", STUBBORN, Protocol::Jsonl);
        let mut worker = Worker::start(&spec, tmp.path()).unwrap();
        assert!(
            worker.stop(),
            "a worker that ignores its stdin and its TERM has to be killed"
        );
        assert!(
            worker.stop(),
            "and the caller that reaps it afterwards is told what happened, not `false`"
        );
    }

    #[test]
    fn a_flooding_worker_blocks_on_the_queue() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let counter = tmp.path().join("counter");
        let mut spec = fake(tmp.path(), "flood", FLOODER, Protocol::Jsonl);
        spec.command.push(counter.display().to_string());
        let mut worker = Worker::start(&spec, tmp.path()).unwrap();
        // Nobody drains: `drive()` would be parked in `gate.ask()` here.
        std::thread::sleep(Duration::from_secs(2));
        let written = std::fs::read_to_string(&counter).unwrap_or_default();
        worker.stop();
        assert!(
            !written.contains("END"),
            "the worker wrote all eight megabytes while nobody was reading, so the queue grew \
             with it: {written:?}"
        );
    }

    /// `#1296`: an approval the person gave once must not become a standing one because the agent
    /// listed `allow_always` first, and a request with no way to say yes must not put a card in
    /// front of somebody only to answer `cancelled` whatever they press.
    const ACP_ALLOW_ALWAYS_FIRST: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

session = None
prompt_id = None
for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"sessionId": "sess-1"}})
    elif method == "session/prompt":
        session, prompt_id = msg["params"]["sessionId"], msg["id"]
        send({"jsonrpc": "2.0", "id": 77, "method": "session/request_permission",
              "params": {"sessionId": session,
                         "toolCall": {"toolCallId": "t1", "title": "Run the tests",
                                      "kind": "execute", "status": "pending"},
                         "options": OPTIONS}})
    elif msg.get("id") == 77:
        with open(sys.argv[1], "w") as f:
            f.write(json.dumps(msg))
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session, "update": {"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "ran the tests"}}}})
        send({"jsonrpc": "2.0", "id": prompt_id, "result": {"stopReason": "end_turn"}})
"#;

    fn acp_with_options(options: &str) -> String {
        ACP_ALLOW_ALWAYS_FIRST.replace("OPTIONS", options)
    }

    #[tokio::test]
    async fn an_allow_once_is_preferred_over_a_standing_allow() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let body = acp_with_options(
            r#"[{"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                {"optionId": "once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "no", "name": "Reject", "kind": "reject_once"}]"#,
        );
        let reply_file = tmp.path().join("reply.json");
        let mut spec = fake(tmp.path(), "acp-always", &body, Protocol::Acp);
        spec.command.push(reply_file.display().to_string());
        let gate = Recorder::new(Decision::Allow);
        let outcome = run(&spec, "run them", tmp.path(), &gate, &Cancel::new(), None).await;
        assert_eq!(
            outcome.answer.as_deref(),
            Ok("ran the tests"),
            "{outcome:?}"
        );
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&reply_file).unwrap()).unwrap();
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "once",
            "one approval is `allow_once`, whatever order the agent listed its options in: \
             {reply:#?}"
        );
    }

    #[tokio::test]
    async fn a_request_with_no_way_to_allow_is_refused_without_a_card() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let body =
            acp_with_options(r#"[{"optionId": "no", "name": "Reject", "kind": "reject_once"}]"#);
        let reply_file = tmp.path().join("reply.json");
        let mut spec = fake(tmp.path(), "acp-noallow", &body, Protocol::Acp);
        spec.command.push(reply_file.display().to_string());
        let gate = Recorder::new(Decision::Allow);
        let outcome = run(&spec, "run them", tmp.path(), &gate, &Cancel::new(), None).await;
        assert!(
            gate.asked().is_empty(),
            "there was nothing a person could approve, so nobody was asked: {:#?}",
            gate.asked()
        );
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&reply_file).unwrap()).unwrap();
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "cancelled",
            "{reply:#?}"
        );
        assert_eq!(outcome.answer.as_deref(), Ok("ran the tests"));
    }

    /// `#1296`: a worker that backgrounds something and exits inside the grace still leaves the
    /// process group behind when `stop` takes the fast path.
    const BACKGROUNDS_A_SLEEPER: &str = r#"#!/usr/bin/env python3
import json, subprocess, sys

sleeper = subprocess.Popen(["sleep", "293.7"])
with open(sys.argv[1], "w") as f:
    f.write(str(sleeper.pid))
for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") != "prompt":
        continue
    sys.stdout.write(json.dumps({"type": "done", "text": "started it"}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
"#;

    #[tokio::test]
    async fn a_worker_that_backgrounds_a_daemon_and_exits_leaves_nothing() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("sleeper");
        let mut spec = fake(
            tmp.path(),
            "backgrounds",
            BACKGROUNDS_A_SLEEPER,
            Protocol::Jsonl,
        );
        spec.command.push(pid_file.display().to_string());
        let outcome = run(
            &spec,
            "do the job",
            tmp.path(),
            &Recorder::new(Decision::Allow),
            &Cancel::new(),
            None,
        )
        .await;
        assert_eq!(outcome.answer.as_deref(), Ok("started it"), "{outcome:?}");
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap_or_default()
            .trim()
            .to_string();
        assert!(!pid.is_empty(), "the fake never started its daemon");
        let pid: i32 = pid.parse().unwrap();
        let mut gone = false;
        for _ in 0..100 {
            // SAFETY: signal 0 only asks whether the pid exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !gone {
            // Do not leave a sleeper behind if this is the run that proved the bug.
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status();
        }
        assert!(
            gone,
            "pid {pid} outlived the group the worker that owned it left behind"
        );
    }

    /// A worker that asks for permission and then waits for the answer.
    const ASKS_PERMISSION: &str = r#"#!/usr/bin/env python3
import json, sys

def say(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if msg.get("type") == "prompt":
        say({"type": "permission", "id": "p1", "tool": "patch",
             "summary": "Edit src/main.rs", "arguments": {"path": "src/main.rs"}})
    elif msg.get("type") == "decision":
        say({"type": "done", "text": "answered"})
"#;

    /// A person who takes their time: the shape of a card nobody has looked at yet.
    struct Slow(u64);

    #[async_trait]
    impl Approver for Slow {
        async fn decide(&self, _call: &Pending) -> Decision {
            tokio::time::sleep(Duration::from_millis(self.0)).await;
            Decision::Allow
        }
    }

    /// `#2779`: `run` spawned the worker binary and wrote `opening` + `prompt` to its stdin before
    /// any `cancel.is_cancelled()` check — so a token already cancelled (a flare job whose
    /// `job_cancel` was set by `watch_cancel` while it waited on the semaphore permit in
    /// `flares::gated`) still paid the spawn and whatever side effects the program has. The
    /// sleeper's pid file is the evidence: it is written by the program itself, so its absence
    /// proves nothing started.
    #[tokio::test]
    async fn an_already_cancelled_run_never_starts_the_worker_program() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let mut spec = fake(tmp.path(), "sleeper", SLEEPER, Protocol::Jsonl);
        spec.command.push(pid_file.display().to_string());
        let cancel = Cancel::new();
        cancel.cancel();

        let outcome = run(&spec, "do the job", tmp.path(), &Slow(500), &cancel, None).await;
        assert!(
            outcome.answer.is_err(),
            "a run that never started cannot report an answer: {outcome:?}"
        );
        assert!(
            outcome
                .answer
                .as_ref()
                .err()
                .is_some_and(|why| why.contains("cancelled")),
            "and it says it was cancelled: {outcome:?}"
        );
        assert_eq!(outcome.calls, 0);
        assert!(
            !pid_file.exists(),
            "the worker program was spawned for a run that was already cancelled"
        );
    }

    /// `#1296`: `/stop` and the deadline have to reach a question nobody has answered yet.
    #[tokio::test]
    async fn a_cancel_reaches_a_pending_approval() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let spec = fake(tmp.path(), "asks", ASKS_PERMISSION, Protocol::Jsonl);
        let cancel = Cancel::new();
        let fire = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            fire.cancel();
        });
        let started = Instant::now();
        let outcome = run(&spec, "do the job", tmp.path(), &Slow(5_000), &cancel, None).await;
        let took = started.elapsed();
        assert!(
            outcome.answer.is_err(),
            "a cancelled run cannot report the answer the worker would have given: {outcome:?}"
        );
        assert!(
            took < Duration::from_millis(2_500),
            "the cancel waited out the approval instead of reaching it: {took:?}"
        );
    }

    /// A worker that would sit forever if nobody killed it, and that says where it lives.
    const SLEEPER: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

with open(sys.argv[1], "w") as f:
    f.write(str(os.getpid()))
sys.stdout.write(json.dumps({"type": "call", "id": "c1", "name": "shell", "arguments": {}}) + "\n")
sys.stdout.flush()
time.sleep(120)
"#;

    /// Start/stop is owned in one place: dropping the [`Worker`] is what ends the process, so a
    /// run that is abandoned leaves nothing behind.
    #[test]
    fn a_worker_that_is_abandoned_is_killed() {
        if !python() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let mut spec = fake(tmp.path(), "sleeper", SLEEPER, Protocol::Jsonl);
        spec.command.push(pid_file.display().to_string());
        let worker = Worker::start(&spec, tmp.path()).unwrap();
        // It reports its pid before it sleeps, on a thread of its own.
        let mut pid = String::new();
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                pid = text.trim().to_string();
                if !pid.is_empty() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid.is_empty(), "the fake never started");
        drop(worker);
        // SIGKILL to the group is immediate; give the kernel a moment to reap it.
        let mut gone = false;
        for _ in 0..100 {
            // SAFETY: signal 0 only asks whether the pid exists.
            let alive = unsafe { libc::kill(pid.parse::<i32>().unwrap(), 0) } == 0;
            if !alive {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(gone, "pid {pid} outlived the worker that owned it");
    }

    /// `#1774`: a worker this process had to `SIGKILL` because the run was cancelled reports the
    /// cancellation, not the signal we sent it. `#1679` made `stop()` remember the kill; the crash
    /// branch still read it as a death because a cancelled worker never said `done`.
    #[test]
    fn a_kill_we_sent_reports_the_cancellation_not_the_signal() {
        let finished = Finished {
            ending: Ending {
                done: None,
                failure: Some(Failure {
                    why: "the run was cancelled".to_string(),
                    exit: None,
                }),
            },
            exit: None,
            success: false,
            signal: Some(9),
            killed: true,
            stderr: String::new(),
            calls: 0,
        };
        let outcome = verdict("worker", finished);
        assert_eq!(
            outcome
                .answer
                .expect_err("a cancelled run is not an answer"),
            "the run was cancelled"
        );
    }
}
