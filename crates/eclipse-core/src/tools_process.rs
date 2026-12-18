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

use crate::tools::{call_timeout, str_arg, Drain, Tool, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A table of background processes started by `shell`.
pub struct ProcessTable {
    inner: Mutex<Table>,
    next: AtomicU64,
}

struct Table {
    jobs: HashMap<String, Job>,
    order: Vec<String>,
}

struct Job {
    command: String,
    started: Instant,
    pgid: u32,
    /// `Some("exit code: N")` once the child has been reaped; `None` while it runs.
    exit: Option<String>,
    out: Drain,
    err: Drain,
}

/// How long a `process` wait poll sleeps before re-checking for exit.
const WAIT_POLL: Duration = Duration::from_millis(50);

impl Default for ProcessTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessTable {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Table {
                jobs: HashMap::new(),
                order: Vec::new(),
            }),
            next: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start `cmd` in its own process group and return the job id.
    ///
    /// Output is drained through [`Drain`], which bounds each stream at `max_bytes` and keeps the
    /// child from blocking on a full pipe. The child is not killed when the tool call returns.
    pub fn spawn(
        self: &Arc<Self>,
        mut cmd: tokio::process::Command,
        command: String,
        max_bytes: usize,
    ) -> Result<String, ToolError> {
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::Failed(crate::tools_script::start_error(&e)))?;
        let pgid = child.id().unwrap_or(0);
        let out = Drain::start(child.stdout.take(), max_bytes);
        let err = Drain::start(child.stderr.take(), max_bytes);
        let id = format!("p{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
        {
            let mut table = self.lock();
            table.jobs.insert(
                id.clone(),
                Job {
                    command,
                    started: Instant::now(),
                    pgid,
                    exit: None,
                    out,
                    err,
                },
            );
            table.order.push(id.clone());
        }
        let table = Arc::clone(self);
        let watched = id.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            let exit = match status {
                Ok(status) => format!(
                    "exit code: {}",
                    status
                        .code()
                        .map_or_else(|| "signal".to_string(), |c| c.to_string())
                ),
                Err(e) => format!("wait failed: {e}"),
            };
            let mut guard = table.lock();
            if let Some(job) = guard.jobs.get_mut(&watched) {
                job.exit = Some(exit);
            }
        });
        Ok(id)
    }

    fn list(&self) -> String {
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
        text.trim_end().to_string()
    }

    fn find(&self, id: &str) -> Result<JobSnapshot, ToolError> {
        let table = self.lock();
        let Some(job) = table.jobs.get(id) else {
            return Err(ToolError::Failed(format!(
                "no background process `{id}`; `{{\"action\": \"list\"}}` names the ones running"
            )));
        };
        let (out, out_cut) = job.out.take();
        let (err, err_cut) = job.err.take();
        Ok(JobSnapshot {
            id: id.to_string(),
            command: job.command.clone(),
            elapsed: job.started.elapsed(),
            pgid: job.pgid,
            exit: job.exit.clone(),
            out,
            out_cut,
            err,
            err_cut,
        })
    }
}

struct JobSnapshot {
    id: String,
    command: String,
    elapsed: Duration,
    pgid: u32,
    exit: Option<String>,
    out: String,
    out_cut: bool,
    err: String,
    err_cut: bool,
}

impl JobSnapshot {
    fn render(&self) -> String {
        let state = self.exit.as_deref().unwrap_or("running");
        let note = |cut: bool| if cut { "\n[truncated]" } else { "" };
        format!(
            "process {} ({state}, {}s)\ncommand: {}\nstdout:\n{}{}\nstderr:\n{}{}",
            self.id,
            self.elapsed.as_secs(),
            self.command,
            self.out,
            note(self.out_cut),
            self.err,
            note(self.err_cut)
        )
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
}

impl ProcessTool {
    pub fn new(table: Arc<ProcessTable>, timeout: Duration) -> Self {
        Self { table, timeout }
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
         as long as this Eclipse process does: a gateway restart loses them."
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
            return Ok(self.table.list());
        }
        let id = str_arg(&args, "id")?;
        match action {
            "status" => Ok(self.table.find(id)?.render()),
            "kill" => {
                let snap = self.table.find(id)?;
                if snap.exit.is_some() {
                    return Ok(format!(
                        "process {} has already exited ({})",
                        snap.id,
                        snap.exit.unwrap_or_default()
                    ));
                }
                // `pgid == 0` means the child never got an id; nothing to signal then.
                if snap.pgid != 0 {
                    crate::tools::kill_process_group(snap.pgid);
                }
                Ok(format!(
                    "sent SIGKILL to process {} and its children ({}s elapsed)",
                    snap.id,
                    snap.elapsed.as_secs()
                ))
            }
            "wait" => {
                let timeout = call_timeout(&args, self.timeout)?;
                let deadline = Instant::now() + timeout;
                let mut snap = self.table.find(id)?;
                while snap.exit.is_none() && Instant::now() < deadline {
                    tokio::time::sleep(WAIT_POLL).await;
                    snap = self.table.find(id)?;
                }
                let elapsed = snap.elapsed.as_secs();
                let mut text = snap.render();
                if snap.exit.is_none() {
                    text.push_str(&format!(
                        "\n[still running after {elapsed}s; the wait limit was {}s — call `wait` again or use `background: true` for an even longer job]",
                        timeout.as_secs()
                    ));
                }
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

    #[tokio::test]
    async fn a_background_job_runs_past_the_call_and_its_output_is_readable() {
        let table = Arc::new(ProcessTable::new());
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo started; sleep 0.2; echo done"]);
        let id = table
            .spawn(cmd, "echo started; sleep 0.2; echo done".into(), 4096)
            .unwrap();
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(ProcessTool::new(table.clone(), Duration::from_secs(5))),
            crate::config::Policy::Allow,
        );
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
            .spawn(cmd, "echo half; sleep 30".into(), 4096)
            .unwrap();
        let mut r = ToolRegistry::new(4096);
        r.register(
            Arc::new(ProcessTool::new(table.clone(), Duration::from_secs(5))),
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
}
