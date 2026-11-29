//! The `cronjob_manage` tool: the agent scheduling work for later.
//!
//! The tool manages the same `cron/jobs.toml` the CLI writes, through the same
//! [`crate::cron`] functions, so a job the agent creates is a job you can read, edit and delete
//! by hand — and one you did not want is one line to remove.
//!
//! It deliberately cannot *run* a job. Running one starts another agent, inside this one, on a
//! timer's authority instead of yours; that belongs to the tick the systemd timer invokes, where
//! there is a lock and a log file. `run_now` here means "when the next tick comes", and says so.

use crate::cron::{self, Job, Schedule, State};
use crate::tools::{str_arg, Tool, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::PathBuf;

pub struct CronTool {
    root: PathBuf,
}

impl CronTool {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn describe_job(job: &Job, state: &State, now: i64) -> String {
        let s = state.get(&job.name);
        let mut line = format!("{} ({})", job.name, job.schedule.describe());
        if !job.enabled {
            line.push_str(" [disabled]");
        }
        match cron::next_due_for(job, state, now) {
            None => line.push_str(" — never"),
            Some(ms) => {
                let (y, mo, d, h, mi) = cron::local_parts(ms);
                line.push_str(&format!(" — next {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}"));
            }
        }
        match (&s.last_outcome, s.last_started_ms) {
            (Some(outcome), Some(_)) => {
                line.push_str(&format!(", last {} ({} runs)", outcome, s.runs))
            }
            (None, _) => line.push_str(", never run"),
            (Some(outcome), None) => line.push_str(&format!(", last {outcome}")),
        }
        if let Some(deliver) = &job.deliver {
            line.push_str(&format!(", writes {deliver}"));
        }
        line
    }
}

#[async_trait]
impl Tool for CronTool {
    fn name(&self) -> &str {
        "cronjob_manage"
    }

    fn description(&self) -> &str {
        "Schedule prompts to run later, on a timer: list what is scheduled, add a job, remove \
one, or pause one. Jobs live in cron/jobs.toml and run when the systemd timer ticks — this \
does not execute a job now, it decides what will run. Schedules are local time: `every 30m`, \
`hourly`, `daily 07:30`, `weekly mon 09:00`. Use it for recurring work the user asked to have \
happen without them (a morning summary, a nightly check); not for a one-off task, which is \
just this conversation."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "add", "remove", "pause", "resume"],
                    "description": "list what is scheduled; add a job; remove one; pause or resume one"
                },
                "name": {
                    "type": "string",
                    "description": "The job's name: letters, digits, `-` and `_`. Required for everything but list."
                },
                "schedule": {
                    "type": "string",
                    "description": "For add: `every 30m`, `hourly`, `daily 07:30` or `weekly mon 09:00`, in local time."
                },
                "prompt": {
                    "type": "string",
                    "description": "For add: the instructions the job runs. It starts a fresh conversation each time, so it must stand alone — say where any context comes from."
                },
                "deliver": {
                    "type": "string",
                    "description": "For add: also write the reply to this file, e.g. `~/notes/brief.md`. Without it the reply goes only to the run log."
                },
                "route": {
                    "type": "string",
                    "description": "For add: pin the job to one route instead of following the config's fallback chain."
                },
                "workdir": {
                    "type": "string",
                    "description": "For add: the directory the job starts in, when it needs to touch files."
                },
                "skills": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "For add: skills the job loads before it starts."
                },
                "schema": {
                    "type": "object",
                    "description": "For add: a JSON schema the reply must be shaped like. It goes into the request as `response_format`, and a reply that is not a JSON document fails the job — useful when something downstream parses the log."
                }
            },
            "required": ["action"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let action = args["action"].as_str().unwrap_or("?");
        let name = args["name"].as_str().unwrap_or("");
        match action {
            "add" => format!(
                "cronjob_manage add {name} ({})",
                args["schedule"].as_str().unwrap_or("?")
            ),
            _ => format!("cronjob_manage {action} {name}")
                .trim_end()
                .to_string(),
        }
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let action = str_arg(&args, "action")?;
        let fail = |e: crate::Error| ToolError::Failed(e.to_string());
        let now = crate::session::now_ms() as i64;
        match action {
            "list" => {
                let jobs = cron::load(&self.root).map_err(fail)?;
                let state = cron::load_state(&self.root).map_err(fail)?;
                if jobs.is_empty() {
                    return Ok(format!(
                        "no jobs are scheduled ({} does not exist yet)",
                        cron::jobs_path(&self.root).display()
                    ));
                }
                let mut out = format!(
                    "{} jobs in {}:\n",
                    jobs.len(),
                    cron::jobs_path(&self.root).display()
                );
                for job in &jobs {
                    out.push_str(&format!("- {}\n", Self::describe_job(job, &state, now)));
                }
                Ok(out)
            }
            "add" => {
                let name = str_arg(&args, "name")?;
                let schedule = str_arg(&args, "schedule")?;
                let prompt = str_arg(&args, "prompt")?;
                let parsed = Schedule::parse(schedule).map_err(fail)?;
                let skills = args["skills"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let job = Job {
                    name: name.to_string(),
                    schedule: parsed,
                    prompt: prompt.to_string(),
                    enabled: true,
                    route: args["route"].as_str().map(|s| s.to_string()),
                    workdir: args["workdir"].as_str().map(|s| s.to_string()),
                    skills,
                    deliver: args["deliver"].as_str().map(|s| s.to_string()),
                    // The tool takes the schema as an object and keeps its compact JSON: the job
                    // file is text, and this is the one form both it and `--schema` accept.
                    schema: args
                        .get("schema")
                        .filter(|v| v.is_object())
                        .map(|v| v.to_string()),
                };
                cron::append_job(&self.root, &job).map_err(fail)?;
                // Read it back before claiming it: a file this tool wrote is a file `list` must
                // be able to read.
                let jobs = cron::load(&self.root).map_err(fail)?;
                let state = cron::load_state(&self.root).map_err(fail)?;
                let stored = jobs.iter().find(|j| j.name == job.name).ok_or_else(|| {
                    ToolError::Failed("the job did not survive being written".into())
                })?;
                Ok(format!(
                    "added {}\nIt runs when the timer ticks (a minute at most of slack). \
                     `eclipse cron run {}` runs it now, by hand.",
                    Self::describe_job(stored, &state, now),
                    job.name
                ))
            }
            "remove" => {
                let name = str_arg(&args, "name")?;
                if cron::remove_job(&self.root, name).map_err(fail)? {
                    Ok(format!(
                        "removed {name}. Its run logs are still in {}",
                        cron::runs_dir(&self.root, name).display()
                    ))
                } else {
                    Err(ToolError::Failed(format!("no job named `{name}`")))
                }
            }
            "pause" | "resume" => {
                let name = str_arg(&args, "name")?;
                let mut jobs = cron::load(&self.root).map_err(fail)?;
                let job = jobs
                    .iter_mut()
                    .find(|j| j.name == name)
                    .ok_or_else(|| ToolError::Failed(format!("no job named `{name}`")))?;
                let want = action == "resume";
                if job.enabled == want {
                    return Ok(format!(
                        "{name} is already {}",
                        if want { "running" } else { "paused" }
                    ));
                }
                job.enabled = want;
                let job = job.clone();
                // Rewrite the one block, rather than the whole file: a rewrite would drop the
                // comments a person wrote next to their other jobs.
                cron::replace_job(&self.root, &job).map_err(fail)?;
                Ok(format!(
                    "{name} is now {}. {}",
                    if want { "enabled" } else { "paused" },
                    if want {
                        "The next tick will pick it up."
                    } else {
                        "Its history and logs stay."
                    }
                ))
            }
            other => Err(ToolError::InvalidArgs(format!(
                "unknown action {other:?}: use list, add, remove, pause or resume"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::Tool;

    fn tool() -> (CronTool, PathBuf) {
        // The counter, not just pid and millisecond: these tests run in parallel threads of one
        // process, and two of them sharing a root delete each other's files.
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "eclipse-cron-tool-{}-{}-{n}",
            std::process::id(),
            crate::session::now_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        (CronTool::new(root.clone()), root)
    }

    #[tokio::test]
    async fn adding_a_job_writes_it_and_listing_shows_it() {
        let (t, root) = tool();
        let out = t
            .call(json!({
                "action": "add",
                "name": "brief",
                "schedule": "daily 07:30",
                "prompt": "Summarise the overnight changes",
                "deliver": "~/notes/brief.md"
            }))
            .await
            .unwrap();
        assert!(out.contains("added brief (daily 07:30)"), "{out}");
        let listed = t.call(json!({"action": "list"})).await.unwrap();
        assert!(listed.contains("brief (daily 07:30)"), "{listed}");
        assert!(listed.contains("never run"), "{listed}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pausing_rewrites_one_block_and_leaves_the_others_alone() {
        let (t, root) = tool();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            for name in ["one", "two"] {
                t.call(json!({
                    "action": "add", "name": name, "schedule": "every 30m", "prompt": "p"
                }))
                .await
                .unwrap();
            }
        });
        std::fs::write(
            cron::jobs_path(&root),
            format!(
                "{}\n# a comment a person wrote\n",
                std::fs::read_to_string(cron::jobs_path(&root)).unwrap()
            ),
        )
        .unwrap();
        rt.block_on(async {
            let out = t
                .call(json!({"action": "pause", "name": "one"}))
                .await
                .unwrap();
            assert!(out.contains("paused"), "{out}");
        });
        let text = std::fs::read_to_string(cron::jobs_path(&root)).unwrap();
        assert!(
            text.contains("# a comment a person wrote"),
            "comments survive"
        );
        let jobs = cron::load(&root).unwrap();
        assert!(!jobs[0].enabled, "one is paused");
        assert!(jobs[1].enabled, "two is untouched");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_bad_schedule_says_what_schedules_exist() {
        let (t, root) = tool();
        let err = t
            .call(json!({"action": "add", "name": "x", "schedule": "every tuesday", "prompt": "p"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unrecognised schedule"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn removing_something_that_is_not_there_says_so() {
        let (t, root) = tool();
        let err = t
            .call(json!({"action": "remove", "name": "ghost"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no job named `ghost`"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
