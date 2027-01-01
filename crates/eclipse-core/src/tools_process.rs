//! The `process` tool and the table behind `shell`'s background calls (`#2378`).
//!
//! A foreground `shell` call is bounded by `[tools] shell_timeout_secs`, and a broad scan can
//! outrun any reasonable ceiling. `background: true` hands the command to this table instead: it
//! is started in its own process group, its output is drained into a bounded buffer, and the
//! model gets a job id back immediately. The `process` tool then polls or waits on that id, reads
//! what it has printed, or kills it.
//!
//! The table lives for the life of the process, not the turn: a background job outlives the tool
//! call that started it, which is the point. A gateway restart drops the table and the jobs with
//! it, and the `shell` description says so rather than promising persistence across a restart.
//! What it does not do is grow without bound: finished jobs are evicted oldest-first past
//! [`MAX_JOBS`], and a table of live jobs refuses a new one (`#2385`).

use crate::tools::{
    call_timeout, cap_lines, sanitize_terminal_output, str_arg, Tool, ToolError, DRAIN_GRACE,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Minimum rolling tail retained per background stream (`#3255`) so jobs producing more than
/// `max_bytes` keep draining without `SIGPIPE` and always preserve their newest output.
const PROCESS_TAIL_FLOOR: usize = 256 * 1024;

struct RollingBuf {
    /// Rolling tail of the newest `<= cap` bytes.
    data: Vec<u8>,
    /// Total bytes ever received from this pipe (monotonic).
    total_bytes: u64,
}

/// Continuously drains a background child's pipe to EOF without closing it (avoiding `SIGPIPE`),
/// retaining the newest `cap` bytes in memory so `process status`/`wait` can serve incremental
/// deltas and always see the job's tail (`#3255`).
struct RollingStream {
    buf: Arc<Mutex<RollingBuf>>,
    task: tokio::task::JoinHandle<()>,
    done: tokio::sync::watch::Receiver<bool>,
}

impl RollingStream {
    fn start<R: AsyncRead + Unpin + Send + 'static>(pipe: Option<R>, cap: usize) -> Self {
        let keep = cap.max(PROCESS_TAIL_FLOOR);
        let buf = Arc::new(Mutex::new(RollingBuf {
            data: Vec::new(),
            total_bytes: 0,
        }));
        let (done, done_rx) = tokio::sync::watch::channel(false);
        let task = {
            let buf = Arc::clone(&buf);
            tokio::spawn(async move {
                if let Some(mut pipe) = pipe {
                    let mut chunk = [0u8; 8192];
                    loop {
                        match pipe.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let mut state = buf.lock().unwrap_or_else(|e| e.into_inner());
                                state.total_bytes += n as u64;
                                state.data.extend_from_slice(&chunk[..n]);
                                if state.data.len() > keep {
                                    let drop_n = state.data.len() - keep;
                                    state.data.drain(..drop_n);
                                }
                            }
                        }
                    }
                }
                let _ = done.send(true);
            })
        };
        Self {
            buf,
            task,
            done: done_rx,
        }
    }

    fn eof(&self) -> tokio::sync::watch::Receiver<bool> {
        self.done.clone()
    }

    /// Return only bytes produced since `*cursor`, advancing `*cursor` to `total_bytes`.
    /// Returns `(sanitized_text, total_bytes, skipped_bytes)` where `skipped_bytes > 0` means the
    /// stream produced more than the rolling window since the last read.
    fn take_delta(&self, cursor: &mut u64) -> (String, u64, u64) {
        let state = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        let start = *cursor;
        let end = state.total_bytes;
        *cursor = end;
        if end <= start {
            return (String::new(), end, 0);
        }
        let avail_start = end.saturating_sub(state.data.len() as u64);
        let skipped = avail_start.saturating_sub(start);
        let from = start.max(avail_start);
        let offset = (from - avail_start) as usize;
        let raw = String::from_utf8_lossy(&state.data[offset..]);
        (sanitize_terminal_output(&raw), end, skipped)
    }
}

impl Drop for RollingStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// How many jobs the table tracks at once.
///
/// A finished job's buffers are the only copy of what it printed, so eviction is oldest-first and
/// only ever of jobs that have already reported an exit. Past this many *running* jobs a new
/// `shell` call is refused with a sentence saying so, rather than forking a child whose output
/// nothing would keep (`#2385`).
const MAX_JOBS: usize = 32;

/// A table of background processes started by `shell`.
pub struct ProcessTable {
    inner: Mutex<Table>,
    next: AtomicU64,
}

struct Table {
    jobs: HashMap<String, Job>,
    order: Vec<String>,
    /// `#2455`: slots promised to a `spawn` that is between `make_room` and its insert. Counted
    /// against `MAX_JOBS` alongside `jobs.len()`, so two concurrent spawns cannot both pass the
    /// check while the fork is outside the lock.
    reserved: usize,
}

/// A slot in the table promised under the lock (`#2455`), handed back on drop unless the job was
/// actually inserted. A failed `cmd.spawn()` therefore releases its reservation and does not
/// shrink the table.
struct Reservation<'a> {
    table: &'a ProcessTable,
    held: bool,
}

impl Reservation<'_> {
    /// The job is in the table: the promised slot is now a real entry, so nothing is handed back.
    fn keep(&mut self) {
        self.held = false;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.held {
            let mut table = self.table.lock();
            table.reserved = table.reserved.saturating_sub(1);
        }
    }
}

struct Job {
    command: String,
    started: Instant,
    pgid: u32,
    /// `Some("exit code: N")` once the child has been reaped *and* its readers have settled;
    /// `None` while it runs.
    exit: Option<String>,
    /// Set the moment the child is reaped, before its readers get `DRAIN_GRACE` to reach the end
    /// of the pipe. `kill` must not signal a process group the kernel has taken back (`#2383`).
    reaped: bool,
    /// The per-call cgroup this job was started in, when isolation was active. Torn down when
    /// the job is killed or exits, so `memory.max`, `pids.max` and `cgroup.kill` hold for a
    /// background job exactly as they do for a foreground call (`#2384`).
    cgroup: Option<crate::cgroup::CallCgroup>,
    out: RollingStream,
    err: RollingStream,
    /// Byte offset already delivered to the model by previous `status`/`wait` polls (`#3255`).
    out_cursor: u64,
    err_cursor: u64,
    polled: bool,
}

/// How long a `process` wait poll sleeps before re-checking for exit.
const WAIT_POLL: Duration = Duration::from_millis(50);

impl Default for ProcessTable {
    fn default() -> Self {
        Self::new()
    }
}

impl Table {
    /// Drop the oldest finished jobs until at most `keep` remain, returning how many went. A job
    /// that is still running is never evicted: its id is a promise to whoever started it, and its
    /// buffers are the only copy of what it has printed (`#2385`).
    fn evict_finished(&mut self, keep: usize) -> usize {
        let mut dropped = 0;
        while self.jobs.len() > keep {
            let Some(id) = self
                .order
                .iter()
                .find(|id| self.jobs.get(*id).is_some_and(|job| job.exit.is_some()))
                .cloned()
            else {
                break;
            };
            self.order.retain(|other| other != &id);
            self.jobs.remove(&id);
            dropped += 1;
        }
        dropped
    }
}

impl ProcessTable {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Table {
                jobs: HashMap::new(),
                order: Vec::new(),
                reserved: 0,
            }),
            next: AtomicU64::new(0),
        }
    }

    /// `#2622`: the one table this process shares.
    ///
    /// The module's own doc says the table "lives for the life of the process, not the turn", and
    /// a registry was built per agent — so a rebuilt agent (a config write on the dashboard, a
    /// child registry, a subagent) got an empty table and could not see, wait on or kill a job
    /// its own shell had started. One table, handed to every registry that does not bring its own.
    pub fn shared() -> Arc<Self> {
        static SHARED: std::sync::OnceLock<Arc<ProcessTable>> = std::sync::OnceLock::new();
        Arc::clone(SHARED.get_or_init(|| Arc::new(ProcessTable::new())))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make room for one more job, or say why there is none.
    ///
    /// Checked before the child is forked: a table that is full of live jobs has nothing to evict
    /// and no business starting a process it could not follow.
    ///
    /// `#2455`: the check and the insertion are separated by `cmd.spawn()`, which cannot hold the
    /// mutex (it is a blocking fork). So a slot is *reserved* under the same lock that does the
    /// counting, and handed back if the spawn fails. Without the reservation two concurrent
    /// `background: true` spawns both saw 31 live jobs, both forked, and both inserted — past
    /// `MAX_JOBS`.
    fn make_room(&self) -> Result<Reservation<'_>, ToolError> {
        let mut table = self.lock();
        if table.jobs.len() + table.reserved < MAX_JOBS {
            table.reserved += 1;
            return Ok(Reservation {
                table: self,
                held: true,
            });
        }
        // One place has to be free for the job about to be inserted, and the slots already
        // promised to other in-flight spawns are not free: the eviction target counts them.
        let keep = (MAX_JOBS - 1).saturating_sub(table.reserved);
        table.evict_finished(keep);
        if table.jobs.len() + table.reserved < MAX_JOBS {
            table.reserved += 1;
            return Ok(Reservation {
                table: self,
                held: true,
            });
        }
        Err(ToolError::Failed(format!(
            "{MAX_JOBS} background processes are already tracked and none has exited; \
             `{{\"action\": \"kill\"}}` or `\"wait\"` on one of them before starting another"
        )))
    }

    /// Start `cmd` in its own process group and return the job id.
    ///
    /// Output is drained through [`Drain`], which bounds each stream at `max_bytes` and keeps the
    /// child from blocking on a full pipe. The child is not killed when the tool call returns.
    /// `cgroup` is the per-call cgroup the child is forked into, when isolation gave us one
    /// (`#2384`).
    pub fn spawn(
        self: &Arc<Self>,
        mut cmd: tokio::process::Command,
        command: String,
        max_bytes: usize,
        mut cgroup: Option<crate::cgroup::CallCgroup>,
    ) -> Result<String, ToolError> {
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0);
        if let Some(cg) = &cgroup {
            cg.attach(&mut cmd);
        }
        let mut slot = self.make_room()?;
        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::Failed(crate::tools_script::start_error(&e)))?;
        if let Some(cg) = &mut cgroup {
            cg.after_spawn();
        }
        let pgid = child.id().unwrap_or(0);
        let out = RollingStream::start(child.stdout.take(), max_bytes);
        let err = RollingStream::start(child.stderr.take(), max_bytes);
        // Taken now, while the readers are still here: the table never lends its stream out
        // across an `.await` (`#2382`).
        let mut out_eof = out.eof();
        let mut err_eof = err.eof();
        let id = format!("p{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
        {
            let mut table = self.lock();
            // The reservation made in `make_room` is spent here: the slot it promised is
            // this entry, so the count goes back to jobs alone before the insert.
            table.reserved = table.reserved.saturating_sub(1);
            table.evict_finished(MAX_JOBS - 1);
            table.jobs.insert(
                id.clone(),
                Job {
                    command,
                    started: Instant::now(),
                    pgid,
                    exit: None,
                    reaped: false,
                    cgroup,
                    out,
                    err,
                    out_cursor: 0,
                    err_cursor: 0,
                    polled: false,
                },
            );
            table.order.push(id.clone());
        }
        // The promised slot is a real entry now (`#2455`): dropping the reservation must not hand
        // the slot back.
        slot.keep();
        let table = Arc::clone(self);
        let watched = id.clone();
        tokio::spawn(async move {
            // `try_wait` *under the table lock*, not `child.wait()` beside it: `kill` takes the
            // same lock, so the reap and the signal can never interleave and no SIGKILL is ever
            // sent to a group id the kernel has already handed out again (`#2383`).
            let exit = loop {
                tokio::time::sleep(WAIT_POLL).await;
                let mut guard = table.lock();
                match child.try_wait() {
                    Ok(None) => {}
                    Ok(Some(status)) => {
                        if let Some(job) = guard.jobs.get_mut(&watched) {
                            job.reaped = true;
                        }
                        break exit_text(status.code());
                    }
                    Err(e) => {
                        if let Some(job) = guard.jobs.get_mut(&watched) {
                            job.reaped = true;
                        }
                        break format!("wait failed: {e}");
                    }
                }
            };
            // The child is reaped; its readers may not be. A cgroup goes first: `cgroup.kill`
            // stops anything it left behind and closes the write end a double-forked descendant
            // inherited. Without one, the readers get the same `DRAIN_GRACE` a foreground call
            // gives them (`#2382`) — a real drain has nothing left to read once the child is
            // gone, and only an inherited write end keeps it open.
            let cgroup = table
                .lock()
                .jobs
                .get_mut(&watched)
                .and_then(|job| job.cgroup.take());
            if let Some(mut cg) = cgroup {
                cg.kill_and_remove_async().await;
            }
            let _ = tokio::time::timeout(DRAIN_GRACE, async {
                let _ = out_eof.wait_for(|done| *done).await;
                let _ = err_eof.wait_for(|done| *done).await;
            })
            .await;
            let mut guard = table.lock();
            if let Some(job) = guard.jobs.get_mut(&watched) {
                job.exit = Some(exit);
            }
            guard.evict_finished(MAX_JOBS);
        });
        Ok(id)
    }

    fn list(&self, max: usize) -> String {
        let table = self.lock();
        if table.order.is_empty() {
            return "no background processes".to_string();
        }
        let mut text = String::new();
        for id in &table.order {
            let Some(job) = table.jobs.get(id) else {
                continue;
            };
            let state = job.exit.as_deref().unwrap_or("running");
            text.push_str(&format!(
                "{id}  {state}  {}s  {}\n",
                job.started.elapsed().as_secs(),
                first_line(&job.command)
            ));
        }
        // `#2385`: the listing is this tool's own answer, so it is bounded here instead of being
        // allocated in full and cut by the caller wherever `tools.max_output_bytes` falls.
        let mut text = text.trim_end().to_string();
        cap_lines(&mut text, max);
        text
    }

    /// Exit state and elapsed time, without touching the buffers.
    ///
    /// What a `wait` polls: re-copying up to `2 * max_bytes` twenty times a second made a slow
    /// job's wait cost more than the job (`#2385`).
    fn state(&self, id: &str) -> Result<(Option<String>, Duration), ToolError> {
        let table = self.lock();
        let Some(job) = table.jobs.get(id) else {
            return Err(no_such_job(id));
        };
        Ok((job.exit.clone(), job.started.elapsed()))
    }

    fn find(&self, id: &str) -> Result<JobSnapshot, ToolError> {
        let mut table = self.lock();
        let Some(job) = table.jobs.get_mut(id) else {
            return Err(no_such_job(id));
        };
        let is_delta = job.polled;
        job.polled = true;
        let (out, out_total, out_skipped) = job.out.take_delta(&mut job.out_cursor);
        let (err, err_total, err_skipped) = job.err.take_delta(&mut job.err_cursor);
        Ok(JobSnapshot {
            id: id.to_string(),
            command: job.command.clone(),
            elapsed: job.started.elapsed(),
            exit: job.exit.clone(),
            out,
            out_cut: out_skipped > 0,
            err,
            err_cut: err_skipped > 0,
            is_delta,
            out_skipped,
            err_skipped,
            total_bytes: out_total + err_total,
        })
    }

    /// Stop `id` and everything it started, or say it has already gone.
    ///
    /// The state check and the signal happen under one lock, and the child is only ever reaped
    /// under that same lock, so a group id the kernel has taken back is never signalled (`#2383`).
    fn stop(&self, id: &str) -> Result<String, ToolError> {
        let cgroup;
        let message = {
            let mut table = self.lock();
            let Some(job) = table.jobs.get_mut(id) else {
                return Err(no_such_job(id));
            };
            if let Some(exit) = &job.exit {
                return Ok(format!("process {id} has already exited ({exit})"));
            }
            if job.reaped {
                return Ok(format!(
                    "process {id} has exited; its output is still being collected — \
                     `{{\"action\": \"wait\", \"id\": \"{id}\"}}` returns it"
                ));
            }
            // `pgid == 0` means the child never got an id; nothing to signal then.
            if job.pgid != 0 {
                crate::tools::kill_process_group(job.pgid);
            }
            // The group signal cannot see a `setsid` descendant; `cgroup.kill` can (`#2384`).
            cgroup = job.cgroup.take();
            format!(
                "sent SIGKILL to process {id} and its children ({}s elapsed)",
                job.started.elapsed().as_secs()
            )
        };
        // `CallCgroup::drop` writes `cgroup.kill` and removes the leaf directory.
        drop(cgroup);
        Ok(message)
    }
}

fn no_such_job(id: &str) -> ToolError {
    ToolError::Failed(format!(
        "no background process `{id}`; `{{\"action\": \"list\"}}` names the ones running"
    ))
}

/// The state line a finished job renders: the same wording `Running::finish` uses.
fn exit_text(code: Option<i32>) -> String {
    format!(
        "exit code: {}",
        code.map_or_else(|| "signal".to_string(), |c| c.to_string())
    )
}

struct JobSnapshot {
    id: String,
    command: String,
    elapsed: Duration,
    exit: Option<String>,
    out: String,
    out_cut: bool,
    err: String,
    err_cut: bool,
    is_delta: bool,
    out_skipped: u64,
    err_skipped: u64,
    total_bytes: u64,
}

/// Keep the tail of `s` within `budget` bytes on a UTF-8 char boundary, snapping to a newline if
/// nearby, so long background job deltas show the newest lines rather than the stale prefix.
fn tail_slice(s: &str, budget: usize) -> (&str, bool) {
    if s.len() <= budget {
        return (s, false);
    }
    let mut start = s.len().saturating_sub(budget);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    if let Some(nl) = s[start..].find('\n') {
        if nl < budget / 4 && start + nl < s.len() {
            start += nl + 1;
        }
    }
    (&s[start..], true)
}

impl JobSnapshot {
    /// The job's result (or incremental delta on repeat polls, `#3255`), bounded at `max` bytes.
    ///
    /// `command` plus two drained streams could be `1 + 2 * max_bytes` long, and the caller's cut
    /// would land wherever it fell (`#2385`). This is the tool's own ceiling, with the notice
    /// every truncated answer ends with.
    fn render(&self, max: usize) -> String {
        let state = self.exit.as_deref().unwrap_or("running");
        if self.is_delta
            && self.out.is_empty()
            && self.err.is_empty()
            && self.out_skipped == 0
            && self.err_skipped == 0
        {
            let mut msg = format!(
                "process {} ({state}, {}s) — no new output ({} bytes total)",
                self.id,
                self.elapsed.as_secs(),
                self.total_bytes
            );
            cap_lines(&mut msg, max);
            return msg;
        }
        let note = |cut: bool, skipped: u64| {
            if skipped > 0 {
                format!("\n[skipped {skipped} older bytes]")
            } else if cut {
                "\n[truncated]".to_string()
            } else {
                String::new()
            }
        };
        let marker = crate::tools::TRUNCATION_MARKER.len();
        let room = max.saturating_sub(marker);
        let mut text = String::new();
        let mut cut = false;

        let header = if self.is_delta {
            format!(
                "process {} ({state}, {}s, incremental, {} bytes total)\n",
                self.id,
                self.elapsed.as_secs(),
                self.total_bytes
            )
        } else {
            format!(
                "process {} ({state}, {}s)\ncommand: {}\n",
                self.id,
                self.elapsed.as_secs(),
                self.command
            )
        };

        // Keep the newest tail when stdout/stderr exceeds the remaining room so long builds report
        // their ending/errors instead of a frozen prefix (`#3255`).
        let stream_budget = room.saturating_sub(header.len()).saturating_sub(48);
        let (out_view, out_tailed) = tail_slice(&self.out, stream_budget);
        let out_prefix = if out_tailed {
            "[earlier output omitted; showing tail]\n"
        } else {
            ""
        };
        let (err_view, err_tailed) = tail_slice(&self.err, stream_budget);
        let err_prefix = if err_tailed {
            "[earlier stderr omitted; showing tail]\n"
        } else {
            ""
        };

        let parts = [
            header,
            format!(
                "stdout:\n{out_prefix}{out_view}{}\n",
                note(self.out_cut, self.out_skipped)
            ),
            format!(
                "stderr:\n{err_prefix}{err_view}{}",
                note(self.err_cut, self.err_skipped)
            ),
        ];
        for part in parts {
            let left = room.saturating_sub(text.len());
            if part.len() <= left {
                text.push_str(&part);
                continue;
            }
            let mut at = left.min(part.len());
            while at > 0 && !part.is_char_boundary(at) {
                at -= 1;
            }
            text.push_str(&part[..at]);
            cut = true;
            break;
        }
        if cut && marker <= max {
            text.push_str(crate::tools::TRUNCATION_MARKER);
        }
        text
    }
}

fn first_line(command: &str) -> String {
    let line = command.lines().next().unwrap_or(command);
    let mut chars = line.chars();
    let kept: String = chars.by_ref().take(100).collect();
    if chars.next().is_some() {
        format!("{kept}...")
    } else {
        line.to_string()
    }
}

/// `process`: inspect, wait on or stop a job started by `shell` with `background: true`.
pub struct ProcessTool {
    table: Arc<ProcessTable>,
    timeout: Duration,
    /// The same per-tool ceiling `shell` uses. `list` and a job's rendered output are this tool's
    /// own answers, so they are bounded here rather than left to the caller's cut (`#2385`).
    max_bytes: usize,
}

impl ProcessTool {
    pub fn new(table: Arc<ProcessTable>, timeout: Duration, max_bytes: usize) -> Self {
        Self {
            table,
            timeout,
            max_bytes,
        }
    }
}

#[async_trait]
impl Tool for ProcessTool {
    fn name(&self) -> &str {
        "process"
    }

    fn description(&self) -> &str {
        "Inspect, wait on or stop a background process started by `shell` with `background: true`. \
         `action` is `list` (all jobs), `status` (one job's state and output), `wait` (block until \
         it exits or `timeout` seconds pass) or `kill` (stop it and its children). Jobs live for \
         as long as this Eclipse process does: a gateway restart loses them, and the oldest \
         finished jobs are dropped once more than 32 are tracked."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "status", "wait", "kill"],
                    "description": "What to do with the background job."
                },
                "id": {
                    "type": "string",
                    "description": "Job id returned by `shell` with `background: true` (required for status, wait and kill)."
                },
                "timeout": {
                    "type": "number",
                    "description": "Seconds `wait` may block before returning (capped by `[tools] shell_timeout_secs`)."
                }
            },
            "required": ["action"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let action = args["action"].as_str().unwrap_or("?");
        match args["id"].as_str() {
            Some(id) => format!("process {action} {id}"),
            None => format!("process {action}"),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        false
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let action = str_arg(&args, "action")?;
        if action == "list" {
            return Ok(self.table.list(self.max_bytes));
        }
        let id = str_arg(&args, "id")?;
        match action {
            "status" => Ok(self.table.find(id)?.render(self.max_bytes)),
            "kill" => self.table.stop(id),
            "wait" => {
                let timeout = call_timeout(&args, self.timeout)?;
                let deadline = Instant::now() + timeout;
                // Poll the state, not the buffers: the text is taken once, when the job is done
                // or the wait gives up (`#2385`).
                while self.table.state(id)?.0.is_none() && Instant::now() < deadline {
                    tokio::time::sleep(WAIT_POLL).await;
                }
                let snap = self.table.find(id)?;
                let elapsed = snap.elapsed.as_secs();
                // `#2454`: the still-running notice is part of the answer, so it is formatted
                // *before* the render and its length is taken off the ceiling. Appending it after
                // `render(self.max_bytes)` pushed the result past the tool's own bound, and the
                // runtime's `truncate` then cut the tail — replacing the notice with the marker.
                let notice = if snap.exit.is_none() {
                    format!(
                        "\n[still running after {elapsed}s; the wait limit was {}s — call `wait` again or use `background: true` for an even longer job]",
                        timeout.as_secs()
                    )
                } else {
                    String::new()
                };
                let mut text = snap.render(self.max_bytes.saturating_sub(notice.len()));
                text.push_str(&notice);
                Ok(text)
            }
            other => Err(ToolError::InvalidArgs(format!(
                "unknown process action `{other}`; use `list`, `status`, `wait` or `kill`"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{AllowAll, ToolRegistry};

    fn registry(table: Arc<ProcessTable>, max_bytes: usize) -> ToolRegistry {
        let mut r = ToolRegistry::new(max_bytes);
        r.register(
            Arc::new(ProcessTool::new(table, Duration::from_secs(10), max_bytes)),
            crate::config::Policy::Allow,
        );
        r
    }

    #[tokio::test]
    async fn a_background_job_runs_past_the_call_and_its_output_is_readable() {
        let table = Arc::new(ProcessTable::new());
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo started; sleep 0.2; echo done"]);
        let id = table
            .spawn(cmd, "echo started; sleep 0.2; echo done".into(), 4096, None)
            .unwrap();
        let r = registry(table.clone(), 4096);
        let out = r
            .dispatch("process", &json!({"action": "list"}).to_string(), &AllowAll)
            .await;
        assert!(out.output.contains(&id), "{}", out.output);
        let waited = r
            .dispatch(
                "process",
                &json!({"action": "wait", "id": id}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(!waited.is_error, "{}", waited.output);
        assert!(waited.output.contains("exit code: 0"), "{}", waited.output);
        assert!(waited.output.contains("started"), "{}", waited.output);
        assert!(waited.output.contains("done"), "{}", waited.output);
    }

    #[tokio::test]
    async fn wait_returns_what_a_slow_job_printed_when_its_timeout_runs_out() {
        let table = Arc::new(ProcessTable::new());
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo half; sleep 30"]);
        let id = table
            .spawn(cmd, "echo half; sleep 30".into(), 4096, None)
            .unwrap();
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(ProcessTool::new(
                table.clone(),
                Duration::from_secs(5),
                4096,
            )),
            crate::config::Policy::Allow,
        );
        let out = r
            .dispatch(
                "process",
                &json!({"action": "wait", "id": id, "timeout": 1}).to_string(),
                &AllowAll,
            )
            .await;
        let _ = r
            .dispatch(
                "process",
                &json!({"action": "kill", "id": id}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(out.output.contains("still running"), "{}", out.output);
        assert!(out.output.contains("half"), "{}", out.output);
    }

    /// `#2382`: the child is reaped before its readers have taken the kernel's pipe buffers, so
    /// the first snapshot that saw `exit` came back with the exit line and half the text.
    #[tokio::test]
    async fn a_jobs_reported_exit_carries_every_line_its_readers_had_left() {
        let table = Arc::new(ProcessTable::new());
        // Builtins only: no `seq` on a minimal image, and a shell loop is enough to fill the
        // pipe past what the kernel buffers.
        let script = "i=1; while [ $i -le 20000 ]; do echo $i; i=$((i+1)); done";
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", script]);
        // 100 kB of output: more than a pipe holds, so at the moment of the reap some of it is
        // still in the kernel's buffers and not yet in `Drain`'s.
        let id = table.spawn(cmd, script.into(), 1 << 20, None).unwrap();
        let r = registry(table.clone(), 1 << 20);
        let waited = r
            .dispatch(
                "process",
                &json!({"action": "wait", "id": id}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(!waited.is_error, "{}", waited.output);
        assert!(waited.output.contains("exit code: 0"), "{}", waited.output);
        assert!(waited.output.contains("\n19999\n"), "{}", waited.output);
        assert!(waited.output.contains("\n20000\n"), "{}", waited.output);
    }

    /// `#2383`: `sh -c 'sleep 2 & exit 0'` is reaped at once while the `sleep` it left behind
    /// holds the pipe, so the job sits in the window between "reaped" and "exit known". `kill`
    /// used to signal the group in that window, which is a group id the kernel may already have
    /// handed to someone else.
    #[tokio::test]
    async fn kill_refuses_a_group_whose_child_has_already_been_reaped() {
        let table = Arc::new(ProcessTable::new());
        let script = "sleep 2 & exit 0";
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", script]);
        let id = table.spawn(cmd, script.into(), 4096, None).unwrap();
        let r = registry(table.clone(), 4096);
        // One watcher poll reaps the child; `DRAIN_GRACE` then gives the readers 500 ms, so this
        // lands inside the window rather than after it.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let killed = r
            .dispatch(
                "process",
                &json!({"action": "kill", "id": id}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(!killed.is_error, "{}", killed.output);
        assert!(
            killed.output.contains("has exited"),
            "a reaped job must not be signalled: {}",
            killed.output
        );
        assert!(
            !killed.output.contains("sent SIGKILL"),
            "the group id was already the kernel's to reuse: {}",
            killed.output
        );
    }

    /// `#2385`: finished jobs are evicted oldest-first, so a long-lived gateway does not keep
    /// every buffer it ever drained and `list` does not grow with the process's history.
    #[tokio::test]
    async fn finished_jobs_are_evicted_so_the_table_stays_bounded() {
        let table = Arc::new(ProcessTable::new());
        let mut ids = Vec::new();
        for _ in 0..MAX_JOBS {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "exit 0"]);
            ids.push(table.spawn(cmd, "exit 0".into(), 4096, None).unwrap());
        }
        // Let every job be reaped and settled, so the next spawn has something to evict.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "exit 0"]);
        let newest = table.spawn(cmd, "exit 0".into(), 4096, None).unwrap();
        let r = registry(table.clone(), 4096);
        let listed = r
            .dispatch("process", &json!({"action": "list"}).to_string(), &AllowAll)
            .await;
        assert!(!listed.is_error, "{}", listed.output);
        // Line-wise, not `contains`: `p3` is a substring of `p30`.
        let named = |output: &str, id: &str| {
            output
                .lines()
                .any(|line| line.split_whitespace().next() == Some(id))
        };
        assert!(named(&listed.output, &newest), "{}", listed.output);
        assert!(
            !named(&listed.output, &ids[0]),
            "the oldest finished job should have been dropped: {}",
            listed.output
        );
        assert_eq!(
            listed.output.lines().count(),
            MAX_JOBS,
            "the table holds {} jobs: {}",
            MAX_JOBS,
            listed.output
        );
    }

    /// `#2385`: `list` and a job's rendered output are bounded by the tool's own ceiling, not by
    /// wherever the caller's cut happens to fall.
    /// `#2767`: `render` formatted the whole snapshot into one `String` and only then capped it,
    /// so the answer was allocated in full first. Under a ceiling the parts are appended to the
    /// room that is left, and the answer ends with the marker.
    ///
    /// What this pins is the answer's **shape and ceiling** — including `max = 0`, where the old
    /// `cap_lines` emitted the 19-byte marker under a zero-byte ceiling. It cannot prove the
    /// intermediate `String` is gone: both versions return the same text for a normal `max`, so
    /// no black-box test can tell the allocation order apart. That half rests on the code.
    #[test]
    fn a_snapshot_render_is_bounded_by_its_ceiling_and_says_when_it_cut() {
        let snap = JobSnapshot {
            id: "1".into(),
            command: "x".repeat(500),
            elapsed: Duration::from_secs(1),
            exit: None,
            out: "o".repeat(500),
            out_cut: false,
            err: "e".repeat(500),
            err_cut: false,
            is_delta: false,
            out_skipped: 0,
            err_skipped: 0,
            total_bytes: 1000,
        };
        let whole = snap.render(usize::MAX / 2);
        assert!(whole.contains("command:"), "{whole}");
        assert!(whole.contains("stderr:"), "the whole answer is intact");

        let cut = snap.render(80);
        assert!(
            cut.len() <= 80,
            "an 80-byte ceiling gave {} bytes: {cut:?}",
            cut.len()
        );
        assert!(
            cut.ends_with(crate::tools::TRUNCATION_MARKER),
            "a cut answer ends with the marker: {cut:?}"
        );
        // Every `max` in a range keeps the contract, including a nonsensical one.
        for max in [0, 1, 5, 20, 40, 79, 80, 81] {
            let out = snap.render(max);
            assert!(
                out.len() <= max,
                "max {max} gave {} bytes: {out:?}",
                out.len()
            );
        }
    }

    #[tokio::test]
    async fn list_and_a_jobs_output_are_bounded_by_the_tools_ceiling() {
        let table = Arc::new(ProcessTable::new());
        let script = format!("echo {}; sleep 5", "x".repeat(500));
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", script.as_str()]);
        let id = table.spawn(cmd, script.clone(), 4096, None).unwrap();
        let r = registry(table.clone(), 80);
        let listed = r
            .dispatch("process", &json!({"action": "list"}).to_string(), &AllowAll)
            .await;
        assert!(!listed.is_error, "{}", listed.output);
        assert!(
            listed.output.len() <= 80,
            "list is {} bytes: {}",
            listed.output.len(),
            listed.output
        );
        // The command text alone is longer than the ceiling, so the listing says it was cut.
        assert!(listed.output.contains("truncated"), "{}", listed.output);
        let _ = r
            .dispatch(
                "process",
                &json!({"action": "kill", "id": id}).to_string(),
                &AllowAll,
            )
            .await;
    }

    /// `#3255`: repeated `status` / `wait` polls return only incremental output (or a compact
    /// "no new output" line when idle), and jobs producing past `max_bytes` keep draining without
    /// `SIGPIPE` so `wait` sees the tail.
    #[tokio::test]
    async fn repeated_polls_return_only_incremental_output_and_never_sigpipe() {
        let table = Arc::new(ProcessTable::new());
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo first-batch; sleep 0.35; echo second-batch"]);
        let id = table.spawn(cmd, "incremental".into(), 4096, None).unwrap();
        let r = registry(table.clone(), 4096);

        tokio::time::sleep(Duration::from_millis(120)).await;
        let p1 = r
            .dispatch(
                "process",
                &json!({"action": "status", "id": id}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(p1.output.contains("first-batch"), "{}", p1.output);

        let p2 = r
            .dispatch(
                "process",
                &json!({"action": "status", "id": id}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(
            p2.output.contains("no new output"),
            "idle repeat poll must not re-dump prior stdout: {}",
            p2.output
        );
        assert!(!p2.output.contains("first-batch"), "{}", p2.output);

        let waited = r
            .dispatch(
                "process",
                &json!({"action": "wait", "id": id}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(waited.output.contains("exit code: 0"), "{}", waited.output);
        assert!(waited.output.contains("second-batch"), "{}", waited.output);
        assert!(
            !waited.output.contains("first-batch"),
            "wait must not re-emit lines already delivered: {}",
            waited.output
        );

        // Noisy background job exceeding `max_bytes` must finish with exit 0 and show its tail.
        let mut big = tokio::process::Command::new("sh");
        big.args([
            "-c",
            "i=1; while [ $i -le 3000 ]; do echo \"row-$i-xxxxxxxxxxxx\"; i=$((i+1)); done; echo BG_TAIL_MARKER",
        ]);
        let big_id = table.spawn(big, "big-bg".into(), 2048, None).unwrap();
        let r_small = registry(table.clone(), 2048);
        let done = r_small
            .dispatch(
                "process",
                &json!({"action": "wait", "id": big_id}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(done.output.contains("exit code: 0"), "{}", done.output);
        assert!(
            done.output.contains("BG_TAIL_MARKER"),
            "background job tail must survive past max_bytes: {}",
            done.output
        );
    }
}
