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
use eclipse_core::cron::{self, Job, Schedule, State};
use eclipse_core::runtime::{Agent, AgentEvent};
use eclipse_core::session::now_ms;
use eclipse_core::tools::AllowAll;
use std::path::Path;

/// `eclipse cron list`: what is scheduled, what ran, and when it fires next.
pub fn list(cfg: &Config, root: &Path, style: &Style) -> Result<()> {
    let jobs = cron::load(root)?;
    let state = cron::load_state(root)?;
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
    style: &Style,
) -> Result<i32> {
    let jobs = cron::load(root)?;
    if jobs.is_empty() {
        if only.is_none() {
            println!("{}", style.dim("no jobs are scheduled; nothing to do"));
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
        if force || only.is_some() {
            println!("{}", style.dim("nothing to run"));
        }
        return Ok(0);
    }

    let Some(_lock) = cron::lock(root, now)? else {
        // A previous tick is still working. Not an error, and not worth a model call.
        println!(
            "{}",
            style.dim("a previous run still holds the lock; this tick does nothing")
        );
        return Ok(0);
    };

    let mut failures = 0usize;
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
            for problem in &problems {
                println!("{} {}", style.red("problem:"), problem);
            }
        }
        let entry = state.jobs.entry(job.name.clone()).or_default();
        entry.last_finished_ms = Some(now_ms() as i64);
        entry.last_outcome = Some(if failed {
            "failed".to_string()
        } else {
            "ok".to_string()
        });
        cron::save_state(root, &state)?;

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
    let parsed = Schedule::parse(schedule)?;
    // A job has nobody at a keyboard, so `!command` cannot run here — and a scheduled prompt that
    // looks like one is a wish to run a command on a timer, which this is not. Refused at `add`,
    // where the person typing can read the answer, rather than at 07:30 into a log.
    if let crate::bang::Line::Bang(_) = crate::bang::parse(prompt) {
        bail!(
            "{}",
            crate::bang::refusal(crate::bang::Surface::Cron).expect("a job has no keyboard")
        );
    }
    // A job's directory is checked now, not at 07:30 in a log nobody reads: a workspace that is a
    // typo is a job whose files land somewhere else, or nowhere.
    if let Some(dir) = workdir {
        let path = expand_path(dir);
        if !path.is_dir() {
            bail!("--workdir {} is not a directory", path.display());
        }
    }
    // Resolved here, so a schema that is a typo fails at `add` — not at 07:30 in a log nobody
    // reads. `None` leaves the job on `[agent] output_schema`, like every other run.
    if let Some(source) = schema {
        crate::read_schema(source)?;
    }
    let job = Job {
        name: name.to_string(),
        schedule: parsed,
        prompt: prompt.to_string(),
        enabled: true,
        route: route.map(|s| s.to_string()),
        workdir: workdir.map(|s| s.to_string()),
        skills,
        deliver: deliver.map(|s| s.to_string()),
        schema: schema.map(|s| s.to_string()),
    };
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

pub fn remove(root: &Path, name: &str, style: &Style) -> Result<()> {
    if cron::remove_job(root, name)? {
        println!("{} {}", style.green("removed"), name);
        Ok(())
    } else {
        bail!("no job named `{name}`")
    }
}

/// `eclipse cron logs NAME`: the run files, newest first, with their first line of answer.
pub fn logs(root: &Path, name: &str, limit: usize, style: &Style) -> Result<()> {
    let jobs = cron::load(root)?;
    if !jobs.iter().any(|j| j.name == name) {
        bail!("no job named `{name}`");
    }
    let runs = cron::recent_runs(root, name, limit);
    if runs.is_empty() {
        println!("{}", style.dim("no runs yet"));
        return Ok(());
    }
    for path in runs {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let stamp = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<i64>().ok())
            .map(iso_local)
            .unwrap_or_else(|| "?".to_string());
        let answer = text
            .split("---")
            .nth(1)
            .unwrap_or("")
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("(no output)")
            .trim()
            .chars()
            .take(100)
            .collect::<String>();
        println!("{}  {}", style.dim(&stamp), answer);
        println!("    {}", style.dim(&path.display().to_string()));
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

/// `2026-11-29 07:30`, in local time.
pub fn iso_local(ms: i64) -> String {
    let (y, mo, d, h, mi) = cron::local_parts(ms);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}")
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
