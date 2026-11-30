//! `eclipse cron`: the commands behind the timer.
//!
//! `list` and `logs` read; `add`, `remove`, `install-timer` and `remove-timer` write; `run` is
//! what the systemd timer invokes, and it is the only one that spends a model call. Everything
//! it decides — which jobs are due — comes from [`eclipse_core::cron`], so the schedule logic is
//! tested without a clock or an agent.
//!
//! A run of a job is unattended by definition, so tools are approved up front: a prompt that
//! stops to ask a question at 07:30 has done nothing. What it costs is one session per run,
//! written the same way an interactive one is, and a log file under `cron/runs/<job>/`.

use crate::ui::Style;
use anyhow::{bail, Result};
use eclipse_core::config::{self, process_env, Config};
use eclipse_core::cron::{self, Job, State};
use eclipse_core::runtime::{Agent, AgentEvent};
use eclipse_core::session::now_ms;
use eclipse_core::tools::AllowAll;
use std::path::Path;

/// `eclipse cron list`: what is scheduled, what ran, and when it fires next.
///
/// `--json` prints the same `cron::JobView` the dashboard renders. One struct, two renderings: a
/// second formatting path would be a second place for "next" to mean something else.
pub fn list(cfg: &Config, root: &Path, json: bool, style: &Style) -> Result<()> {
    let jobs = cron::load(root)?;
    let state = cron::load_state(root)?;
    let now = now_ms() as i64;
    if json {
        let views = cron::views(root, now)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "now_ms": now,
                "jobs_file": cron::jobs_path(root).display().to_string(),
                "jobs": views,
            }))?
        );
        return Ok(());
    }
    if jobs.is_empty() {
        println!("{}", style.yellow("no jobs are scheduled."));
        println!(
            "  add one with `eclipse cron add --name brief --schedule \"daily 07:30\" \\\n\
             --prompt \"...\"`, or edit {}",
            cron::jobs_path(root).display()
        );
        return Ok(());
    }
    let now = now_ms() as i64;
    let name_w = jobs.iter().map(|j| j.name.len()).max().unwrap_or(4).max(4);
    println!(
        "{:<name_w$}  {:<18}  {:<20}  last",
        "job",
        "schedule",
        "next",
        name_w = name_w
    );
    for job in &jobs {
        let s = state.get(&job.name);
        let next = match cron::next_due_for(job, &state, now) {
            None => "— (disabled)".to_string(),
            Some(ms) => describe_when(ms, now),
        };
        let last = match (&s.last_outcome, s.last_started_ms) {
            (Some(outcome), Some(at)) => {
                format!("{} {}", describe_when_past(at, now), outcome)
            }
            (None, _) => "never".to_string(),
            (Some(outcome), None) => outcome.clone(),
        };
        println!(
            "{:<name_w$}  {:<18}  {:<20}  {}",
            job.name,
            job.schedule.describe(),
            next,
            last,
            name_w = name_w
        );
    }
    if cfg.route_pin.is_some() {
        println!(
            "\n{}",
            style.dim(
                "note: --route was given, so this listing is unaffected but `cron run` \
                       would pin every job to that route"
            )
        );
    }
    Ok(())
}

/// `eclipse cron run [NAME] [--force]`: one tick.
///
/// Without a name it runs the jobs that are due; with one it runs that job whether or not it is
/// due (an explicit ask beats a schedule, and `--force` is not needed for it). Exit code 1 if
/// any job failed, so a shell can tell.
pub async fn run(
    cfg: &Config,
    root: &Path,
    only: Option<&str>,
    force: bool,
    json: bool,
    style: &Style,
) -> Result<i32> {
    let jobs = cron::load(root)?;
    if jobs.is_empty() {
        if only.is_none() {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ran": 0,
                        "jobs": [],
                        "note": "no jobs are scheduled",
                    }))?
                );
            } else {
                println!("{}", style.dim("no jobs are scheduled; nothing to do"));
            }
            return Ok(0);
        }
        bail!("no jobs are scheduled");
    }
    let mut state: State = cron::load_state(root)?;
    let now = now_ms() as i64;

    let selected: Vec<Job> = match only {
        Some(name) => {
            let job = jobs
                .iter()
                .find(|j| j.name == name)
                .ok_or_else(|| {
                    anyhow::anyhow!("no job named `{name}`; `eclipse cron list` shows the names")
                })?
                .clone();
            vec![job]
        }
        None => {
            let mut due: Vec<Job> = cron::due(&jobs, &state, now).into_iter().cloned().collect();
            if force {
                due = jobs.iter().filter(|j| j.enabled).cloned().collect();
            }
            due
        }
    };
    if selected.is_empty() {
        // Silence is the normal case: the timer ticks every minute and most ticks have nothing
        // to do. Only a person asking for output gets a line.
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "ran": 0,
                    "jobs": [],
                    "note": "nothing to run",
                }))?
            );
        } else if force || only.is_some() {
            println!("{}", style.dim("nothing to run"));
        }
        return Ok(0);
    }

    let Some(_lock) = cron::lock(root, now)? else {
        // A previous tick is still working. Not an error, and not worth a model call.
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "ran": 0,
                    "jobs": [],
                    "note": "a previous run still holds the lock",
                }))?
            );
        } else {
            println!(
                "{}",
                style.dim("a previous run still holds the lock; this tick does nothing")
            );
        }
        return Ok(0);
    };

    let mut failures = 0usize;
    let mut records: Vec<serde_json::Value> = Vec::new();
    for job in &selected {
        let started = now_ms() as i64;
        state
            .jobs
            .entry(job.name.clone())
            .or_default()
            .last_started_ms = Some(started);
        state.jobs.entry(job.name.clone()).or_default().runs += 1;
        cron::save_state(root, &state)?;

        let outcome = run_one(cfg, job).await;
        let (body, failed) = match outcome {
            Ok((text, hops)) => {
                let mut body = format!(
                    "# {} — {}\n\nschedule {}\n\n",
                    job.name,
                    iso_local(started),
                    job.schedule.describe()
                );
                if let Some(line) = hops {
                    body.push_str(&format!("{line}\n\n"));
                }
                body.push_str("---\n\n");
                body.push_str(text.trim_end_matches('\n'));
                body.push('\n');
                (body, false)
            }
            Err(e) => {
                failures += 1;
                let body = format!(
                    "# {} — failed\n\nstarted {}\n\n---\n\n{}\n",
                    job.name,
                    iso_local(started),
                    e
                );
                (body, true)
            }
        };
        // The reply has already run and been paid for. A file this tick cannot write is a problem to
        // report, not a reason to abandon the rest of the tick: the `?` here used to skip every other
        // due job, and to lose this one's outcome, so `cron list` kept showing the run before it.
        let mut problems: Vec<String> = Vec::new();
        let path = match cron::write_run(root, &job.name, started, &body) {
            Ok(path) => Some(path),
            Err(e) => {
                failures += 1;
                problems.push(format!("the run log could not be written: {e}"));
                None
            }
        };
        if let Some(deliver) = &job.deliver {
            let target = expand_path(deliver);
            let written = match target.parent() {
                Some(dir) => std::fs::create_dir_all(dir)
                    .map_err(|e| format!("creating {}: {e}", dir.display())),
                None => Ok(()),
            }
            .and_then(|()| {
                let text = if failed {
                    format!(
                        "# {} failed at {}\n\n{}\n",
                        job.name,
                        iso_local(started),
                        body
                    )
                } else {
                    body.clone()
                };
                std::fs::write(&target, text)
                    .map_err(|e| format!("writing {}: {e}", target.display()))
            });
            if let Err(e) = written {
                failures += 1;
                problems.push(format!("the delivery to {deliver} failed: {e}"));
            }
        }
        if !problems.is_empty() {
            // Into the run log, where the next reader looks, and onto the terminal: the log is the
            // record, the line is so an unattended tick's damage is visible in a journal.
            if let Some(path) = &path {
                let mut text = String::from("\n");
                for problem in &problems {
                    text.push_str(&format!("- {problem}\n"));
                }
                if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) {
                    let _ = std::io::Write::write_all(&mut file, text.as_bytes());
                }
            }
            if !json {
                for problem in &problems {
                    println!("{} {}", style.red("problem:"), problem);
                }
            }
        }
        let finished = now_ms() as i64;
        {
            let entry = state.jobs.entry(job.name.clone()).or_default();
            entry.last_finished_ms = Some(finished);
            entry.last_outcome = Some(if failed {
                "failed".to_string()
            } else {
                "ok".to_string()
            });
        }
        cron::save_state(root, &state)?;

        if json {
            records.push(serde_json::json!({
                "name": job.name,
                "ok": !failed,
                "outcome": if failed { "failed" } else { "ok" },
                "started_ms": started,
                "finished_ms": finished,
                "log": path.as_ref().map(|p| p.display().to_string()),
                "problems": problems,
            }));
            continue;
        }
        let mark = if failed {
            style.red("failed")
        } else {
            style.green("ok")
        };
        println!(
            "{} {} {}",
            mark,
            job.name,
            style
                .dim(&path.map_or_else(|| "<no run log>".to_string(), |p| p.display().to_string()))
        );
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ran": records.len(),
                "failed": failures,
                "jobs": records,
            }))?
        );
    }
    Ok(if failures > 0 { 1 } else { 0 })
}

/// The config a job runs with: its own route pinned, and its own directory as the workspace.
///
/// `workdir` is "the directory the job starts in, when it needs to touch files", and in this agent
/// the workspace root is what that means: the file tools are confined to it, `shell` runs in it, and
/// the `AGENT.md` walk begins there. Applied through the same field the rest of the program uses, so
/// there is one rule for "where a tool may write" and not two.
fn job_config(cfg: &Config, job: &Job) -> Result<Config> {
    let mut job_cfg = cfg.clone();
    if let Some(route) = &job.route {
        job_cfg.pin_route(Some(route), &process_env)?;
    }
    if let Some(workdir) = &job.workdir {
        job_cfg.tools.workspace_root = Some(expand_path(workdir));
    }
    Ok(job_cfg)
}

/// Run one job and return its reply. The hop line is what the run said about fallback, if any.
async fn run_one(cfg: &Config, job: &Job) -> Result<(String, Option<String>)> {
    let job_cfg = job_config(cfg, job)?;
    let agent = Agent::from_config(&job_cfg)?;

    // A job may demand a shape, exactly as `run --schema` does: its own field wins, then the
    // machine-wide `[agent] output_schema`. The schema rides in the request as `response_format`,
    // and the same check M15 uses judges the reply — "is this a JSON document", not field-by-field
    // validation. Unattended is where that matters: a job whose answer came back as prose fails
    // and says so in its own log, rather than a consumer downstream finding out.
    let shape =
        crate::resolve_schema(job.schema.as_deref(), &job_cfg)?.map(crate::Shape::parse_json);

    let mut prompt = String::new();
    if !job.skills.is_empty() {
        let names: Vec<String> = job.skills.iter().map(|s| format!("`{s}`")).collect();
        prompt.push_str(&format!(
            "Load these skills with the skill_view tool before you start: {}.\n\n",
            names.join(", ")
        ));
    }
    prompt.push_str(&job.prompt);

    // Every assistant turn, in order. A job that used a tool has several, and the last one is
    // the answer; earlier ones are the model saying what it was about to do, which is worth
    // keeping in the log rather than dropping.
    let turns = std::sync::Mutex::new(Vec::<String>::new());
    let hop_line = std::sync::Mutex::new(None::<String>);
    let sink = |event: AgentEvent| {
        if let AgentEvent::Message(text) = event {
            if let Ok(mut v) = turns.lock() {
                v.push(text);
            }
        }
    };
    let run = agent
        .run_checked(
            None,
            &prompt,
            &AllowAll,
            &sink,
            &eclipse_core::cancel::Cancel::new(),
            &eclipse_core::runtime::RunOptions {
                output_schema: shape.as_ref().map(|s| s.schema.clone()),
                // A scheduled job runs in a process that is gone before a naming call could
                // return, and its session carries the name its opening message gave it.
                title: false,
                ..Default::default()
            },
            shape.as_ref().map(|s| &*s.check),
        )
        .await?;
    drop(hop_line);
    let hops = eclipse_core::router::describe_hops(&run.hops);
    let text = turns
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok((text, hops))
}

/// `eclipse cron add …` — one `[[job]]` block, appended.
#[allow(clippy::too_many_arguments)]
pub fn add(
    root: &Path,
    name: &str,
    schedule: &str,
    prompt: &str,
    deliver: Option<&str>,
    route: Option<&str>,
    workdir: Option<&str>,
    skills: Vec<String>,
    schema: Option<&str>,
    style: &Style,
) -> Result<()> {
    // Two checks the page does not make, because they are about this surface: `!command` is a
    // composer gesture, and `--schema` here is a path or an inline document that has to resolve
    // now rather than at 07:30 into a log nobody reads. Everything else is `Draft`'s rule, shared
    // with the dashboard so the two cannot disagree.
    if let crate::bang::Line::Bang(_) = crate::bang::parse(prompt) {
        bail!(
            "{}",
            crate::bang::refusal(crate::bang::Surface::Cron).expect("a job has no keyboard")
        );
    }
    // A schedule that spawns background jobs is a fork bomb with a schedule: a job has no
    // composer to return to, so the line is refused rather than stored to fail every tick.
    if eclipse_core::tasks::bg_prompt(prompt).is_some() {
        bail!("{}", eclipse_core::tasks::bg_refusal("a cron job"));
    }
    // `/yolo` is a mode this session is in, and a job is nobody's session: refused here rather
    // than stored to run with every approval pre-answered and nothing on screen saying so.
    if prompt.trim_start().starts_with("/yolo") {
        bail!("{}", crate::yolo::refusal("a cron job"));
    }
    if let Some(source) = schema {
        crate::read_schema(source)?;
    }
    let job = cron::Draft {
        name: name.to_string(),
        schedule: schedule.to_string(),
        prompt: prompt.to_string(),
        deliver: deliver.map(|s| s.to_string()),
        route: route.map(|s| s.to_string()),
        workdir: workdir.map(|s| s.to_string()),
        skills,
        schema: schema.map(|s| s.to_string()),
        enabled: true,
    }
    // One rule for both front ends: the page submits the same `Draft` and gets the same sentences.
    .to_job()?;
    // Validate by round-tripping through the loader, so `add` cannot write a file `list` would
    // refuse to read.
    cron::append_job(root, &job)?;
    cron::load(root)?;
    println!(
        "{} {} ({}) → {}",
        style.green("added"),
        job.name,
        job.schedule.describe(),
        cron::jobs_path(root).display()
    );
    println!(
        "{}",
        style.dim("`eclipse cron install-timer` makes it run without you")
    );
    Ok(())
}

/// `eclipse cron enable|disable NAME`: the same switch the dashboard's row carries.
///
/// A disabled job keeps its prompt, its schedule and its history; only `due` ignores it. Deleting
/// to silence something is the worse option, because the prompt is the part that was written.
pub fn toggle(root: &Path, name: &str, enabled: bool, style: &Style) -> Result<()> {
    match cron::set_enabled(root, name, enabled)? {
        Some(job) => {
            let word = if enabled { "enabled" } else { "disabled" };
            println!(
                "{} {} ({})",
                style.green(word),
                job.name,
                job.schedule.describe()
            );
            Ok(())
        }
        None => bail!("no job named `{name}`; `eclipse cron list` shows the names"),
    }
}

pub fn remove(root: &Path, name: &str, style: &Style) -> Result<()> {
    if cron::remove_job(root, name)? {
        println!("{} {}", style.green("removed"), name);
        Ok(())
    } else {
        bail!("no job named `{name}`")
    }
}

/// `eclipse cron logs NAME`: the run files, newest first, with their first line of answer.
///
/// `--json` hands the page the same `cron::RunView` — the answer, the beginning of the text and how
/// long the rest is — so neither surface has to parse a run file to know what happened.
pub fn logs(root: &Path, name: &str, limit: usize, json: bool, style: &Style) -> Result<()> {
    let jobs = cron::load(root)?;
    if !jobs.iter().any(|j| j.name == name) {
        bail!("no job named `{name}`");
    }
    let runs = cron::runs(root, name, limit);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "job": name,
                "runs_dir": cron::runs_dir(root, name).display().to_string(),
                "runs": runs,
            }))?
        );
        return Ok(());
    }
    if runs.is_empty() {
        println!("{}", style.dim("no runs yet"));
        return Ok(());
    }
    for run in runs {
        println!("{}  {}", style.dim(&run.at), run.answer);
        println!("    {}", style.dim(&run.path));
    }
    Ok(())
}

/// The systemd user units, written where `systemctl --user` looks for them.
const SERVICE_NAME: &str = "eclipse-cron.service";
const TIMER_NAME: &str = "eclipse-cron.timer";

fn units_dir() -> Result<std::path::PathBuf> {
    let home = process_env("HOME").ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    Ok(std::path::PathBuf::from(home)
        .join(".config")
        .join("systemd")
        .join("user"))
}

/// `eclipse cron install-timer`: write the units and enable the timer, as the current user.
///
/// No root: these are user units, which is the only kind an agent that lives in `~/.eclipse`
/// has any business installing.
pub fn install_timer(style: &Style) -> Result<()> {
    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("cannot find this program to point the unit at: {e}"))?;
    let dir = units_dir()?;
    std::fs::create_dir_all(&dir)?;
    let service = format!(
        "[Unit]\n\
         Description=Eclipse scheduled prompts (one tick)\n\
         Documentation=file:{}\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={} cron run\n\
         # A tick with nothing due exits in milliseconds; the timer wakes every minute.\n\
         Nice=5\n",
        cron::jobs_path(&config::home_root(&process_env).unwrap_or_default()).display(),
        crate::gateway_cli::systemd_word(&exe)
    );
    let timer = "[Unit]\n\
                 Description=Tick Eclipse's scheduled prompts every minute\n\
                 \n\
                 [Timer]\n\
                 OnBootSec=1min\n\
                 OnUnitActiveSec=1min\n\
                 AccuracySec=10s\n\
                 # Catch up once after the machine was off, rather than a burst per missed minute.\n\
                 Persistent=true\n\
                 \n\
                 [Install]\n\
                 WantedBy=timers.target\n";
    let service_path = dir.join(SERVICE_NAME);
    let timer_path = dir.join(TIMER_NAME);
    std::fs::write(&service_path, service)?;
    std::fs::write(&timer_path, timer)?;
    println!("{} {}", style.green("wrote"), service_path.display());
    println!("{} {}", style.green("wrote"), timer_path.display());

    let ran = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        && std::process::Command::new("systemctl")
            .args(["--user", "enable", "--now", TIMER_NAME])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    if ran {
        println!("{} {}", style.green("enabled"), TIMER_NAME);
        println!(
            "{}",
            style.dim(
                "  `systemctl --user list-timers eclipse-cron.timer` shows the next tick; \
                 `journalctl --user -u eclipse-cron.service` shows what ran"
            )
        );
        println!(
            "{}",
            style.dim(
                "  to run while you are logged out: loginctl enable-linger $USER (needs root)"
            )
        );
    } else {
        println!(
            "{}",
            style.yellow("systemctl did not take it; enable it by hand with:")
        );
        println!("  systemctl --user daemon-reload");
        println!("  systemctl --user enable --now {TIMER_NAME}");
        // Both files are on disk and nothing ticks: a half-install that used to exit 0.
        bail!(
            "the units are written to {} but systemctl did not enable the timer — run the two commands above",
            dir.display()
        );
    }
    Ok(())
}

pub fn remove_timer(style: &Style) -> Result<()> {
    let dir = units_dir()?;
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", TIMER_NAME])
        .status();
    let mut removed = false;
    for name in [TIMER_NAME, SERVICE_NAME] {
        let path = dir.join(name);
        if path.exists() {
            std::fs::remove_file(&path)?;
            removed = true;
            println!("{} {}", style.green("removed"), path.display());
        }
    }
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    if !removed {
        println!("{}", style.dim("no timer was installed"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Time, for people
// ---------------------------------------------------------------------------------------------

/// `2026-11-29 07:30`, in local time. The formatter itself lives in the store beside the run
/// reader, so `cron logs --json` and this line cannot disagree about what a moment looks like.
pub fn iso_local(ms: i64) -> String {
    cron::iso_local(ms)
}

/// The next time, plus how far away it is: `2026-11-29 07:30 (in 8h 12m)`.
fn describe_when(ms: i64, now: i64) -> String {
    let delta = ms - now;
    format!("{} ({})", short_when(ms, now), humanize(delta))
}

fn describe_when_past(ms: i64, now: i64) -> String {
    let delta = now - ms;
    if delta < 5_000 {
        return "just now".to_string();
    }
    format!("{} ago", span(delta))
}

/// Near times as a clock, far ones as a date: a listing that says `2026-11-29 07:30` for
/// something due in five minutes is harder to read than `08:42`.
fn short_when(ms: i64, now: i64) -> String {
    let delta = ms - now;
    if (0..86_400_000).contains(&delta) {
        let (_, _, _, h, m) = cron::local_parts(ms);
        format!("{h:02}:{m:02}")
    } else {
        iso_local(ms)[..10].to_string()
    }
}

fn humanize(delta_ms: i64) -> String {
    if delta_ms < 0 {
        return format!("{} ago", span(delta_ms));
    }
    if delta_ms < 5_000 {
        return "now".to_string();
    }
    format!("in {}", span(delta_ms))
}

fn span(delta_ms: i64) -> String {
    let secs = delta_ms.unsigned_abs() / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// `~/x` and `$HOME/x` into a path, without the config module's private helper.
fn expand_path(text: &str) -> std::path::PathBuf {
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = process_env("HOME") {
            return std::path::PathBuf::from(home).join(rest);
        }
    }
    std::path::PathBuf::from(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eclipse_core::cron::Schedule;

    fn job(workdir: Option<&str>) -> Job {
        Job {
            name: "brief".into(),
            schedule: Schedule::parse("every 1h").unwrap(),
            prompt: "summarise".into(),
            enabled: true,
            route: None,
            workdir: workdir.map(|s| s.to_string()),
            skills: Vec::new(),
            deliver: None,
            schema: None,
        }
    }

    /// The flag was stored and never read, so a job scoped to a directory wrote into the default
    /// workspace while the flag read as working.
    #[test]
    fn a_job_runs_in_the_workspace_it_was_given() {
        let cfg = Config::default();
        let scoped = job_config(&cfg, &job(Some("/srv/notes"))).unwrap();
        assert_eq!(
            scoped.tools.workspace_root,
            Some(std::path::PathBuf::from("/srv/notes"))
        );
    }

    /// No directory named, no change: the job keeps whatever the config already said.
    #[test]
    fn a_job_without_a_directory_keeps_the_configured_workspace() {
        let mut cfg = Config::default();
        cfg.tools.workspace_root = Some(std::path::PathBuf::from("/work"));
        let plain = job_config(&cfg, &job(None)).unwrap();
        assert_eq!(
            plain.tools.workspace_root,
            Some(std::path::PathBuf::from("/work"))
        );
    }

    /// `~/notes` is what a person types, and `add` accepts it — so `run` has to expand it too, or
    /// the flag means one thing when it is checked and another when the job runs.
    #[test]
    fn a_tilde_is_expanded_the_same_way_at_add_and_at_run() {
        let mut cfg = Config::default();
        cfg.tools.workspace_root = None;
        let scoped = job_config(&cfg, &job(Some("~/notes"))).unwrap();
        assert_eq!(
            scoped.tools.workspace_root,
            Some(expand_path("~/notes")),
            "one expansion, both ends"
        );
    }
}
