//! `eclipse cron`: prompts that run on a timer.
//!
//! Three files, all under one root: `<root>/cron/jobs.toml` says what should run and when,
//! `<root>/state/cron.json` remembers what did, and `<root>/cron/runs/<job>/<ms>.md` is what came
//! back. The jobs file is yours to edit — the tool and the CLI write the same format — and a
//! hand-edit is never lost: nothing here rewrites blocks it was not asked to touch.
//!
//! Time is the hard part. A schedule of "daily 07:30" means 07:30 where the person is, not
//! 07:30 UTC, and the project takes no date-time dependency, so local time comes from `libc`
//! (offset at an instant, and the civil calendar) with a pure-Rust civil-date conversion that is
//! also what the tests use. An interval schedule never consults a calendar at all.
//!
//! Nothing here runs an agent: [`due`] decides, and the caller runs. That keeps the decision
//! testable with a clock the test controls, and keeps the core free of a dependency cycle
//! (runtime depends on this, not the other way round).

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

/// Where jobs live: `<root>/cron/jobs.toml`.
pub fn jobs_path(root: &Path) -> PathBuf {
    root.join("cron").join("jobs.toml")
}

/// Where a job's run history goes: `<root>/cron/runs/<name>/`.
/// Every job's run logs: `<root>/cron/runs`, before a job name is appended.
pub fn runs_root(root: &Path) -> PathBuf {
    root.join("cron").join("runs")
}

pub fn runs_dir(root: &Path, name: &str) -> PathBuf {
    root.join("cron").join("runs").join(name)
}

/// Where `<root>/state/cron.json` — the record of what ran — lives.
pub fn state_path(root: &Path) -> PathBuf {
    root.join("state").join("cron.json")
}

/// A named job: what to say, when to say it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub name: String,
    pub schedule: Schedule,
    /// The instructions, for a job that runs an agent. Empty exactly when `script` is not.
    pub prompt: String,
    /// argv run without a shell, for a job that is only a command (`#1189`): no model, no session,
    /// and its stdout is the answer. Exactly one of this and `prompt` is non-empty.
    pub script: Vec<String>,
    /// What decides whether this job runs at all (`#1189`). Read every tick, for nothing; the job
    /// only starts when the reading moves.
    pub monitor: Option<Monitor>,
    /// Jobs whose most recent run this job is given, by name (`#1189`). A chain is two logs, not a
    /// session that has to be kept warm.
    pub context_from: Vec<String>,
    /// Whether this job is given its own previous run (`#1189`).
    pub continuity: bool,
    pub enabled: bool,
    /// Run this route and no other. `None` follows the config's chain.
    pub route: Option<String>,
    /// This job's workspace: the file tools are confined to it, `shell` runs in it, and the
    /// `AGENT.md` walk begins there. `None` keeps whatever `[tools] workspace_root` says. The
    /// directory is checked at `add`; `~/` is expanded at both ends.
    pub workdir: Option<String>,
    /// Skills to load before the prompt runs.
    pub skills: Vec<String>,
    /// Write the reply here too (`/abs/path` or `~/path`). `None` writes only the run log.
    pub deliver: Option<String>,
    /// Demand a shape: a path to a JSON schema, or the schema itself. `None` falls back to
    /// `[agent] output_schema`. The schema rides in the request as `response_format`; a reply
    /// that is not a JSON document fails the job, which is what `run --schema` does too.
    pub schema: Option<String>,
    /// `#3004`: a ceiling on this job's turns, `RunOptions::max_iterations`. `None` inherits
    /// `[agent] max_iterations` — a job that is supposed to be cheap can now say so, and one
    /// that says nothing behaves exactly as it did.
    pub max_iterations: Option<usize>,
    /// `#3004`: the session this job **resumes** rather than starting cold on every tick, so a
    /// daily "what changed since yesterday" job carries its own history.
    ///
    /// A name, not a row that must already exist: the first tick creates it. The row is owned by
    /// the job and never a `native` conversation — [`Job::session_origin`] is how the tick tells
    /// the two apart, and a job naming a session the person wrote is refused at load rather than
    /// quietly writing into their transcript.
    pub session: Option<String>,
}

impl Job {
    /// `#3004`: the `origin` a job's own session carries, which is what makes it recognisable as
    /// the job's rather than the person's.
    ///
    /// It is `bot:cron:<job>` — the `bot:` family is already the archive's word for "the agent's
    /// own lane, not somebody's conversation", so `sessions search` and the recall ranking both
    /// leave it out without a new rule.
    pub fn session_origin(&self) -> String {
        format!("bot:cron:{}", self.name)
    }
}

/// When a job fires.
///
/// Deliberately small: four shapes a person can hold in their head, and no cron syntax to
/// mis-remember. `every 30m` is an interval; the rest name a moment in local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    /// Every N seconds, counted from the last start.
    Every(u64),
    Daily {
        hour: u32,
        minute: u32,
    },
    /// `weekday` is 0 = Sunday, matching `localtime`'s `tm_wday`.
    Weekly {
        weekday: u32,
        hour: u32,
        minute: u32,
    },
    /// One moment, in local time, and then the job is done (`#1189`). Not a relative `in 40m`:
    /// the schedule file should say a moment, because that is the thing a reader can check.
    Once {
        at_ms: i64,
    },
}

/// A minute is the floor: anything finer is a busy loop wearing a schedule's clothes, and the
/// timer that drives these ticks wakes once a minute anyway.
pub const MIN_EVERY_SECS: u64 = 60;

const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// `#2662`: how long a `monitor = ["…"]` command may run before the tick gives up on it and kills
/// it. The URL arm already had this budget (`http::get`'s 20 s); the script arm had none, so a
/// command that hung held `cron.lock` forever and no later tick could run.
const MONITOR_SCRIPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

impl Schedule {
    /// What the file said, as someone would write it back.
    pub fn describe(&self) -> String {
        match self {
            Schedule::Every(secs) if *secs % 3600 == 0 => format!("every {}h", secs / 3600),
            Schedule::Every(secs) if *secs % 60 == 0 => format!("every {}m", secs / 60),
            Schedule::Every(secs) => format!("every {secs}s"),
            Schedule::Daily { hour, minute } => format!("daily {hour:02}:{minute:02}"),
            Schedule::Weekly {
                weekday,
                hour,
                minute,
            } => format!(
                "weekly {} {hour:02}:{minute:02}",
                WEEKDAYS[(*weekday as usize).min(6)]
            ),
            // The one shape that keeps its date: `describe` is what `parse` accepts back, and a
            // moment that lost its day would be a different job on the next edit.
            Schedule::Once { at_ms } => {
                let (y, mo, d, h, mi) = local_parts(*at_ms);
                format!("once {y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}")
            }
        }
    }

    pub fn parse(text: &str) -> Result<Schedule> {
        let t = text.trim();
        let lower = t.to_ascii_lowercase();
        if lower == "hourly" {
            return Ok(Schedule::Every(3600));
        }
        if let Some(rest) = lower.strip_prefix("every ") {
            return parse_every(rest.trim(), text);
        }
        if let Some(rest) = lower.strip_prefix("daily ") {
            let (hour, minute) = parse_clock(rest.trim(), text)?;
            return Ok(Schedule::Daily { hour, minute });
        }
        // The original, not the lowercased copy: `T` is part of the moment's shape, and folding
        // the whole string first turned the separator into `t` and made every timestamp
        // unparseable.
        if lower.starts_with("once ") {
            return parse_once(t[5..].trim(), text);
        }
        if let Some(rest) = lower.strip_prefix("weekly ") {
            let mut parts = rest.split_whitespace();
            let day = parts.next().unwrap_or("");
            let clock = parts.next().unwrap_or("");
            if parts.next().is_some() {
                return Err(bad_schedule(text));
            }
            let weekday = WEEKDAYS
                .iter()
                .position(|d| *d == day)
                .ok_or_else(|| bad_schedule(text))? as u32;
            let (hour, minute) = parse_clock(clock, text)?;
            return Ok(Schedule::Weekly {
                weekday,
                hour,
                minute,
            });
        }
        Err(bad_schedule(text))
    }

    /// The first moment this schedule fires strictly after `after_ms`, in epoch milliseconds.
    ///
    /// For an interval this is arithmetic. For a named moment it is a search in local time,
    /// which is why it can take up to eight days: a weekly job whose moment passed a minute ago
    /// is due next week, not now.
    pub fn next_due(&self, after_ms: i64) -> i64 {
        match *self {
            // Saturating rather than wrapping: the parse above refuses an interval that cannot be
            // multiplied out, but a `next_due` that reported a negative moment would be worse than
            // one that reported the end of time (`#406`).
            Schedule::Every(secs) => after_ms.saturating_add((secs as i64).saturating_mul(1000)),
            Schedule::Daily { hour, minute } => next_matching(after_ms, None, hour, minute),
            Schedule::Weekly {
                weekday,
                hour,
                minute,
            } => next_matching(after_ms, Some(weekday), hour, minute),
            // A moment does not move. `due` is what decides it has been and gone; answering the
            // moment again is what makes a missed tick late rather than never.
            Schedule::Once { at_ms } => at_ms,
        }
    }
}

fn bad_schedule(text: &str) -> Error {
    Error::Config(format!(
        "unrecognised schedule {text:?}. Write `every 30m`, `hourly`, `daily 07:30`, \
         `weekly mon 09:00` or `once 2026-12-09T07:30`"
    ))
}

/// `once 2026-12-09T07:30` — a date and a clock in local time.
///
/// The day is checked by round-tripping through `local_moment_ms`: `2026-02-30` parses as three
/// integers and means nothing, and a job scheduled for a day that does not exist would sit in the
/// file looking correct for ever.
fn parse_once(rest: &str, original: &str) -> Result<Schedule> {
    let split = rest
        .find(['T', 't'])
        .ok_or_else(|| bad_schedule(original))?;
    let (date, clock) = (&rest[..split], &rest[split + 1..]);
    let mut day = date.split('-');
    let (Some(y), Some(mo), Some(d), None) = (day.next(), day.next(), day.next(), day.next())
    else {
        return Err(bad_schedule(original));
    };
    let y: i32 = y.parse().map_err(|_| bad_schedule(original))?;
    let mo: u32 = mo.parse().map_err(|_| bad_schedule(original))?;
    let d: u32 = d.parse().map_err(|_| bad_schedule(original))?;
    let (hour, minute) = parse_clock(clock, original)?;
    let at_ms = local_moment_ms(y, mo, d, hour, minute);
    if local_parts(at_ms) != (y, mo, d, hour, minute) {
        return Err(Error::Config(format!(
            "{original:?}: {} does not name a day and a time in local time",
            rest
        )));
    }
    Ok(Schedule::Once { at_ms })
}

fn parse_every(rest: &str, original: &str) -> Result<Schedule> {
    let (number, unit) = match rest.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => rest.split_at(i),
        None => (rest, ""),
    };
    let n: u64 = number.parse().map_err(|_| bad_schedule(original))?;
    // `#406`: unchecked multiplication, and a release build has no overflow checks —
    // `every 144115188075855873d` wrapped to exactly 86_400 seconds and passed as `every 1d`.
    // A debug build panicked instead. Both are the same bug seen from two builds.
    let per_second = match unit {
        "s" => 1u64,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return Err(bad_schedule(original)),
    };
    let secs = n.checked_mul(per_second).ok_or_else(|| {
        Error::Config(format!(
            "`every {rest}` is longer than this machine can count; the longest interval is \
             `every {}d`",
            i64::MAX as u64 / 1000 / 86_400
        ))
    })?;
    // `next_due` multiplies seconds by 1000 in an `i64`; past this the schedule could not be
    // represented, and `cron list` is one of the callers.
    if secs > i64::MAX as u64 / 1000 {
        return Err(Error::Config(format!(
            "`every {rest}` is longer than this machine can count; the longest interval is \
             `every {}d`",
            i64::MAX as u64 / 1000 / 86_400
        )));
    }
    if secs < MIN_EVERY_SECS {
        return Err(Error::Config(format!(
            "`every {rest}` is finer than a minute, which is a busy loop rather than a schedule; \
             the shortest interval is `every 1m`"
        )));
    }
    Ok(Schedule::Every(secs))
}

fn parse_clock(text: &str, original: &str) -> Result<(u32, u32)> {
    let (h, m) = text.split_once(':').ok_or_else(|| bad_schedule(original))?;
    let hour: u32 = h.trim().parse().map_err(|_| bad_schedule(original))?;
    let minute: u32 = m.trim().parse().map_err(|_| bad_schedule(original))?;
    if hour > 23 || minute > 59 || h.trim().len() > 2 || m.trim().len() > 2 {
        return Err(Error::Config(format!(
            "{text:?} is not a time of day; write it as HH:MM in 24 hours, e.g. `07:30`"
        )));
    }
    Ok((hour, minute))
}

/// The next local wall-clock moment of `hour:minute`, on `weekday` when one is named.
///
/// Walks forward a day at a time in the civil calendar rather than adding 86_400_000ms, so that
/// a day with 23 or 25 hours in it (a DST boundary) lands on the same wall-clock time instead of
/// drifting an hour. Eight days covers "this weekday, an instant ago" plus a DST shift.
fn next_matching(after_ms: i64, weekday: Option<u32>, hour: u32, minute: u32) -> i64 {
    let (y, mo, d, ..) = local_parts(after_ms);
    for skip in 0..=8 {
        let (yy, mm, dd) = civil_add_days(y, mo, d, skip);
        let candidate = local_moment_ms(yy, mm, dd, hour, minute);
        if candidate <= after_ms {
            continue;
        }
        if let Some(want) = weekday {
            if weekday_of(candidate) != want {
                continue;
            }
        }
        return candidate;
    }
    // Unreachable in practice: eight consecutive days contain every weekday, and the candidate
    // for a day at least two ahead is always in the future.
    after_ms + 7 * 86_400_000
}

// ---------------------------------------------------------------------------------------------
// Local time
// ---------------------------------------------------------------------------------------------

/// Offset of local time from UTC at an instant, in seconds east. Zero without a C library.
#[cfg(unix)]
fn local_offset_secs(ms: i64) -> i64 {
    let secs = ms.div_euclid(1000) as libc::time_t;
    // SAFETY: `localtime_r` writes into the `tm` we hand it and reads nothing else; the pointer
    // is valid for the call.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return 0;
        }
        tm.tm_gmtoff as i64
    }
}

#[cfg(not(unix))]
fn local_offset_secs(_ms: i64) -> i64 {
    0
}

/// `(year, month, day, hour, minute)` in local time.
pub fn local_parts(ms: i64) -> (i32, u32, u32, u32, u32) {
    let offset = local_offset_secs(ms);
    let local_secs = ms.div_euclid(1000) + offset;
    let days = local_secs.div_euclid(86_400);
    let rem = local_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32)
}

/// Epoch milliseconds for a local wall-clock moment.
///
/// Two passes: guess the offset at the naive instant, then re-read the offset at the guessed
/// instant. They differ only across a DST change, and the second pass is what makes "07:30"
/// mean 07:30 on both sides of one.
fn local_moment_ms(y: i32, mo: u32, d: u32, hour: u32, minute: u32) -> i64 {
    let naive = days_from_civil(y, mo, d) * 86_400 + hour as i64 * 3600 + minute as i64 * 60;
    let first = naive - local_offset_secs(naive * 1000);
    let second = naive - local_offset_secs(first * 1000);
    second * 1000
}

/// Which day of the week a local instant falls on: 0 = Sunday.
pub fn weekday_of(ms: i64) -> u32 {
    let offset = local_offset_secs(ms);
    let days = (ms.div_euclid(1000) + offset).div_euclid(86_400);
    // 1970-01-01 was a Thursday.
    (days + 4).rem_euclid(7) as u32
}

/// Days since the Unix epoch for a proleptic Gregorian date (Howard Hinnant's algorithm, which
/// every date library ends up reimplementing).
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The inverse of [`days_from_civil`]; `pub(crate)` because the install record writes its
/// timestamp in the same calendar rather than carrying a second copy of it.
pub(crate) fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if m <= 2 { y + 1 } else { y }) as i32, m, d)
}

fn civil_add_days(y: i32, m: u32, d: u32, days: i64) -> (i32, u32, u32) {
    civil_from_days(days_from_civil(y, m, d) + days)
}

// ---------------------------------------------------------------------------------------------
// The jobs file
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default, rename = "job")]
    jobs: Vec<RawJob>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJob {
    name: String,
    schedule: String,
    #[serde(default)]
    prompt: String,
    /// `script = ["./nightly.sh"]` — argv, not a shell line, so quoting is not a thing a job has
    /// to survive.
    #[serde(default)]
    script: Vec<String>,
    /// `monitor = "https://…"` or `monitor = ["prog", "arg"]`.
    #[serde(default)]
    monitor: Option<Monitor>,
    /// `context_from = ["digest"]` — job names, defined above this block.
    #[serde(default)]
    context_from: Vec<String>,
    /// `continuity = true` — hand this job its own previous run.
    #[serde(default)]
    continuity: bool,
    enabled: Option<bool>,
    route: Option<String>,
    workdir: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    deliver: Option<String>,
    schema: Option<String>,
    /// `#3004`: a ceiling on this job's turns. `None` inherits `[agent] max_iterations`.
    #[serde(default)]
    max_iterations: Option<usize>,
    /// `#3004`: the session this job resumes rather than starting a fresh one each tick.
    #[serde(default)]
    session: Option<String>,
}

/// Read `<root>/cron/jobs.toml`. A missing file is not an error: it is a machine with no jobs.
pub fn load(root: &Path) -> Result<Vec<Job>> {
    Ok(load_reporting(root)?.0)
}

/// Read `<root>/cron/jobs.toml` and say which blocks are unusable.
///
/// `#405`: one malformed block used to be an `Err` for the whole file, so a typo in a job nobody
/// was looking at stopped every other job, and a failed systemd unit was the only trace. The docs
/// invite hand-editing, so a bad block is skipped and named instead. The *file* still has to parse:
/// a TOML syntax error is the file's shape, not one job's, and the parse error already names a
/// line number.
pub fn load_reporting(root: &Path) -> Result<(Vec<Job>, Vec<String>)> {
    let path = jobs_path(root);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(Error::io(&path, e)),
    };
    let raw: RawFile = toml::from_str(&text).map_err(|e| Error::Parse {
        path: path.clone(),
        message: e.to_string(),
    })?;
    let mut jobs: Vec<Job> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    for r in raw.jobs {
        // The name is what a reader needs to find the block again, and it is the one field that is
        // allowed to be missing — say `job 3` then, rather than a bare `""`.
        let label = if r.name.trim().is_empty() {
            format!("job #{}", jobs.len() + problems.len() + 1)
        } else {
            format!("job `{}`", r.name)
        };
        match build_job(r, &jobs) {
            Ok(job) => jobs.push(job),
            Err(e) => problems.push(format!("{label} was skipped: {e}")),
        }
    }
    Ok((jobs, problems))
}

/// Every name in `context_from` must be a job defined above this one.
///
/// A chain that names nothing is a chain that silently hands over no context, and the run looks
/// exactly like a run whose source was empty (`#1189`). The message says which name is missing.
///
/// `#1290`: the rule used to run only when the file was read, so a writer could append a block no
/// later load could read — and `#405`'s "one malformed block is skipped" then quietly stopped the
/// whole chain from loading while the file still looked fine. Requiring "exists above me" also
/// makes a cycle unrepresentable: a job may only name blocks that precede it, so the chain always
/// walks backwards.
fn check_context_from(name: &str, context_from: &[String], jobs: &[Job]) -> Result<()> {
    for from in context_from {
        if from == name {
            return Err(Error::Config(format!(
                "`{name}` asks for its own context; that is `continuity = true`"
            )));
        }
        if !jobs.iter().any(|j| &j.name == from) {
            return Err(Error::Config(format!(
                "`{name}` wants the context of `{from}`, and no job above it has that name"
            )));
        }
    }
    Ok(())
}

/// One `[[job]]` block, or the reason it cannot be run. Split out so a bad block can be skipped
/// with its own message instead of failing the file (`#405`).
fn build_job(r: RawJob, jobs: &[Job]) -> Result<Job> {
    if r.name.trim().is_empty() {
        return Err(Error::Config("it has an empty name".into()));
    }
    validate_job_name(&r.name)?;
    let has_prompt = !r.prompt.trim().is_empty();
    let has_script = !r.script.is_empty();
    if has_prompt && has_script {
        return Err(Error::Config(format!(
            "`{}` has both a prompt and a script; a job runs an agent or a command, not both — \
             delete one of the two",
            r.name
        )));
    }
    if matches!(&r.monitor, Some(Monitor::Script(argv)) if argv.is_empty()) {
        return Err(Error::Config(format!(
            "`{}` has an empty `monitor`; a gate that never reads anything would fail on every \
             tick",
            r.name
        )));
    }
    check_context_from(&r.name, &r.context_from, jobs)?;
    if !has_prompt && !has_script {
        return Err(Error::Config(format!(
            "`{}` has an empty prompt; a timer with nothing to say is not a job",
            r.name
        )));
    }
    if jobs.iter().any(|j: &Job| j.name == r.name) {
        return Err(Error::Config(format!(
            "another job is already named `{}`; the name is how a run is recorded and how you \
             refer to it",
            r.name
        )));
    }
    // The schedule error names the job it came from, because a list of twelve blocks and one
    // `unrecognised schedule "evry 5m"` is a search (`#405`).
    let schedule =
        Schedule::parse(&r.schedule).map_err(|e| Error::Config(format!("`{}`: {e}", r.name)))?;
    Ok(Job {
        name: r.name,
        schedule,
        prompt: r.prompt,
        script: r.script,
        monitor: r.monitor,
        context_from: r.context_from,
        continuity: r.continuity,
        enabled: r.enabled.unwrap_or(true),
        route: r.route,
        workdir: r.workdir,
        skills: r.skills,
        deliver: r.deliver,
        schema: r.schema,
        max_iterations: r.max_iterations,
        session: r.session,
    })
}

/// Names become directory names, so they are held to the same alphabet as profile names.
pub fn validate_job_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "invalid job name {name:?}: letters, digits, `-` and `_`, because it names a \
             directory the runs are kept in"
        )))
    }
}

fn block_for(job: &Job) -> String {
    let mut s = String::from("[[job]]\n");
    s.push_str(&format!("name = {}\n", quote(&job.name)));
    s.push_str(&format!("schedule = {}\n", quote(&job.schedule.describe())));
    if !job.script.is_empty() {
        let argv: Vec<String> = job.script.iter().map(|a| quote(a)).collect();
        s.push_str(&format!("script = [{}]\n", argv.join(", ")));
    }
    if !job.context_from.is_empty() {
        let list: Vec<String> = job.context_from.iter().map(|s| quote(s)).collect();
        s.push_str(&format!("context_from = [{}]\n", list.join(", ")));
    }
    if job.continuity {
        s.push_str("continuity = true\n");
    }
    if let Some(monitor) = &job.monitor {
        match monitor {
            Monitor::Url(url) => s.push_str(&format!("monitor = {}\n", quote(url))),
            Monitor::Script(argv) => {
                let args: Vec<String> = argv.iter().map(|a| quote(a)).collect();
                s.push_str(&format!("monitor = [{}]\n", args.join(", ")));
            }
        }
    }
    if !job.enabled {
        s.push_str("enabled = false\n");
    }
    if let Some(route) = &job.route {
        s.push_str(&format!("route = {}\n", quote(route)));
    }
    if let Some(workdir) = &job.workdir {
        s.push_str(&format!("workdir = {}\n", quote(workdir)));
    }
    if !job.skills.is_empty() {
        let list: Vec<String> = job.skills.iter().map(|s| quote(s)).collect();
        s.push_str(&format!("skills = [{}]\n", list.join(", ")));
    }
    if let Some(deliver) = &job.deliver {
        s.push_str(&format!("deliver = {}\n", quote(deliver)));
    }
    if let Some(schema) = &job.schema {
        s.push_str(&format!("schema = {}\n", quote(schema)));
    }
    // `#3004`: both are written only when set, so a job that names neither renders byte for byte
    // what it rendered before.
    if let Some(max_iterations) = job.max_iterations {
        s.push_str(&format!("max_iterations = {max_iterations}\n"));
    }
    if let Some(session) = &job.session {
        s.push_str(&format!("session = {}\n", quote(session)));
    }
    if job.script.is_empty() {
        s.push_str(&format!("prompt = {}\n", quote(&job.prompt)));
    }
    s
}

/// A TOML basic string, escaped. Enough for names, paths and prompts; the file is meant to be
/// read by a person, so multi-line prompts still come out as one long line and are edited by
/// hand when they need to be.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            // TOML basic strings refuse the rest of the control range, and one such byte in a
            // pasted prompt (an ESC from terminal colours) made the whole file unparseable.
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04X}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Refuse to write a file the loader would then fail on: a job list that does not parse stops
/// every job, so the text is parsed before it replaces the one that works.
fn ensure_parses(path: &Path, text: &str) -> Result<()> {
    toml::from_str::<RawFile>(text)
        .map(drop)
        .map_err(|e| Error::Parse {
            path: path.to_path_buf(),
            message: format!("the new job list would not parse, so nothing was written: {e}"),
        })
}

/// `#3209`: semantic check for `replace_job` so an invalid edit (duplicate name, broken
/// `context_from` ordering, empty prompt, prompt+script conflict) is rejected before writing.
fn validate_jobs_text(path: &Path, text: &str) -> Result<()> {
    let raw: RawFile = toml::from_str(text).map_err(|e| Error::Parse {
        path: path.to_path_buf(),
        message: format!("the new job list would not parse, so nothing was written: {e}"),
    })?;
    let mut validated: Vec<Job> = Vec::with_capacity(raw.jobs.len());
    let mut names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in raw.jobs {
        if !names.insert(r.name.clone()) {
            return Err(Error::Config(format!(
                "duplicate job name `{}` in job list",
                r.name
            )));
        }
        let built = build_job(r, &validated)?;
        validated.push(built);
    }
    Ok(())
}

/// Append a job to the file, creating it with a one-line explanation if it does not exist.
///
/// Appending never touches what is already there, so comments and hand-formatting survive a
/// job being added by the tool.
pub fn append_job(root: &Path, job: &Job) -> Result<()> {
    validate_job_name(&job.name)?;
    let existing = load(root)?;
    if existing.iter().any(|j| j.name == job.name) {
        return Err(Error::Config(format!(
            "a job named `{}` already exists; remove it first, or pick another name",
            job.name
        )));
    }
    // `#1290`: the block being appended sits below every job already in the file, so "exists
    // above me" is exactly this list. Checked here as well as in `to_job_in` because this is the
    // function that writes: a surface that only knows the shape cannot leave a file no later
    // `load` can read.
    check_context_from(&job.name, &job.context_from, &existing)?;
    let path = jobs_path(root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::io_write(dir, e))?;
    }
    let mut text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(Error::io(&path, e)),
    };
    if text.trim().is_empty() {
        text.push_str("# Prompts that run on a timer. `eclipse cron list` reads this file,\n");
        text.push_str("# `eclipse cron run` is what the systemd timer invokes.\n");
    } else if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push('\n');
    text.push_str(&block_for(job));
    ensure_parses(&path, &text)?;
    // `#408`: `jobs.toml` is hand-edited, so a half-written one is somebody's work lost and a job
    // list that no longer parses. Write beside and rename.
    crate::atomic::write_file_atomically(&path, &text).map_err(|e| Error::io_write(&path, e))?;
    // A name is only ever added once, so an entry under it belongs to a job that is gone: removed
    // while a tick held an older copy of the state, or deleted by hand-editing the file. Its
    // anchor would make a `daily` job overdue the moment it is created.
    if let Ok(mut state) = load_state(root) {
        if state.jobs.remove(&job.name).is_some() {
            let _ = save_state(root, &state);
        }
    }
    Ok(())
}

/// Remove a job by name, leaving every other block exactly as it was.
pub fn remove_job(root: &Path, name: &str) -> Result<bool> {
    let path = jobs_path(root);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io(&path, e)),
    };
    let kept = drop_block(&text, name);
    match kept {
        None => Ok(false),
        Some(new_text) => {
            crate::atomic::write_file_atomically(&path, &new_text)
                .map_err(|e| Error::io_write(&path, e))?;
            // The record goes with the job (#771): `state/cron.json` is keyed by name, and a job
            // added again under the same name used to inherit the old one's `last_started_ms` — so
            // a `daily` job was measured from a run that belonged to a different job and fired on
            // the next tick that found it overdue. Best effort on purpose: the job file is gone by
            // now, and failing the call over the cleanup would report a deletion that did happen.
            if let Ok(mut state) = load_state(root) {
                if state.jobs.remove(name).is_some() {
                    let _ = save_state(root, &state);
                }
            }
            Ok(true)
        }
    }
}

/// Replace a job's `[[job]]` block in place, leaving every other byte of the file alone.
///
/// This is what `pause` and `resume` need: rewriting the whole file from the parsed jobs would
/// be correct and would also delete the comments and formatting a person put next to their
/// other jobs.
///
/// A retimed job is re-anchored (#771, #2361). `every 30m` counts from its last run, so moving it
/// to `daily 07:30` kept an anchor the calendar meaning never had: the job was due the moment it
/// was edited, and one whose entry had no anchor at all (`every`, never run) could never fall due
/// again — `due` answers "not yet" for a calendar job with no anchor, forever.
///
/// `#2361`: every schedule change re-anchors, not only a move between an interval and a calendar.
/// A `daily` job moved to another clock time kept a `last_started_ms` its new moment had never
/// seen (so it fired on the next tick), and a re-armed `once` whose new moment was at or before
/// that stale start never fired at all. A calendar job is anchored at the edit; `every` counts
/// from its last run and a `once` is anchored by its own moment, so both go back to no anchor.
pub fn replace_job(root: &Path, job: &Job) -> Result<()> {
    let path = jobs_path(root);
    let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let updated = with_block_replaced(&text, job)
        .ok_or_else(|| Error::Config(format!("no job named `{}`", job.name)))?;
    ensure_parses(&path, &updated)?;
    // `#3209`: validate the updated file semantically (names, duplicates, prompt/script rules,
    // `context_from` order) before atomically replacing `jobs.toml`, matching `append_job`.
    validate_jobs_text(&path, &updated)?;
    let before = load(root)
        .ok()
        .and_then(|jobs| jobs.into_iter().find(|j| j.name == job.name));
    crate::atomic::write_file_atomically(&path, &updated).map_err(|e| Error::io_write(&path, e))?;
    let Some(before) = before else { return Ok(()) };
    if before.schedule == job.schedule {
        return Ok(());
    }
    let Ok(mut state) = load_state(root) else {
        return Ok(());
    };
    let anchor = match job.schedule {
        Schedule::Every(_) | Schedule::Once { .. } => None,
        _ => Some(crate::session::now_ms() as i64),
    };
    let touched = match state.jobs.get_mut(&job.name) {
        Some(entry) => {
            entry.last_started_ms = anchor;
            true
        }
        // No entry yet: `seed_first_seen` anchors it on the next tick, which is the same rule.
        None => false,
    };
    if touched {
        let _ = save_state(root, &state);
    }
    Ok(())
}

/// Whether `line` is the `name = "…"` line that names `name`.
///
/// The value is compared, not the line: `contains` read an earlier job's
/// `name = "other" # replaces "target"` as the target's own line, so `remove_job` deleted that
/// block and `replace_job` overwrote it (`#1934`). A comment after the value is allowed; anything
/// else after it is another line's business.
fn names_job(line: &str, name: &str) -> bool {
    let Some(rest) = line.trim_start().strip_prefix("name") else {
        return false;
    };
    let Some(rest) = rest.trim_start().strip_prefix('=') else {
        return false;
    };
    // `#2482`: `load` parses TOML, where a single-quoted `name = '...'` is a literal string too.
    // Valid job names are `[A-Za-z0-9_-]` (`validate_job_name`), so no escaping is in play.
    let body = rest.trim_start();
    let after = body
        .strip_prefix(quote(name).as_str())
        .or_else(|| body.strip_prefix(format!("'{name}'").as_str()));
    let Some(after) = after else {
        return false;
    };
    let after = after.trim_start();
    after.is_empty() || after.starts_with('#')
}

fn with_block_replaced(text: &str, job: &Job) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut found = false;
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim() == "[[job]]" {
            let mut end = i + 1;
            while end < lines.len() && lines[end].trim() != "[[job]]" {
                end += 1;
            }
            let block = &lines[i..end];
            let is_ours = block.iter().any(|l| names_job(l, &job.name));
            if is_ours && !found {
                found = true;
                for line in block_for(job).lines() {
                    out.push(line.to_string());
                }
            } else {
                out.extend(block.iter().map(|l| l.to_string()));
            }
            i = end;
            continue;
        }
        out.push(lines[i].to_string());
        i += 1;
    }
    if !found {
        return None;
    }
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    Some(s)
}

/// The file with `name`'s `[[job]]` block cut out, or `None` when it holds no such block.
///
/// Blocks are found by the `[[job]]` line that opens them and the `name = "…"` line inside, so a
/// comment above a block stays with the block that follows it rather than orphaning onto the
/// next one.
fn drop_block(text: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut found = false;
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim() == "[[job]]" {
            let mut end = i + 1;
            while end < lines.len() && lines[end].trim() != "[[job]]" {
                end += 1;
            }
            let block = &lines[i..end];
            let is_ours = block.iter().any(|l| names_job(l, name));
            if is_ours {
                found = true;
                // Swallow the blank line that separated it from the block below, if any.
                let mut stop = end;
                while stop < lines.len() && lines[stop].trim().is_empty() {
                    stop += 1;
                }
                i = stop;
                continue;
            }
            out.extend_from_slice(block);
            i = end;
            continue;
        }
        out.push(lines[i]);
        i += 1;
    }
    if !found {
        return None;
    }
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    Some(s)
}

// ---------------------------------------------------------------------------------------------
// What ran
// ---------------------------------------------------------------------------------------------

/// What tells a `monitor` job whether anything moved (`#1189`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Monitor {
    /// A URL, fetched with GET; the body is what is compared.
    Url(String),
    /// argv, no shell — the same rule a `script` job lives by, so a check is a command rather than
    /// a line somebody has to quote correctly.
    Script(Vec<String>),
}

impl Monitor {
    pub fn describe(&self) -> String {
        match self {
            Monitor::Url(url) => url.clone(),
            Monitor::Script(argv) => argv.join(" "),
        }
    }
}

/// A stable fingerprint of a monitor's output.
///
/// FNV-1a rather than `DefaultHasher`: the standard hasher is seeded per process, so the same body
/// hashes differently in the tick that reads it and the tick that compares it. A gate that always
/// says "changed" is worse than no gate — it costs every token a run costs and looks like it works.
pub fn fingerprint(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// `text`, cut to at most `max` bytes on a character boundary, with a line saying it was cut.
pub fn crop(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n[cut at {max} bytes]", &text[..cut])
}

/// The most bytes one monitor reading may hold (`#2395`).
///
/// A reading is kept whole to be fingerprinted (`#1291`), and the endpoint or command chooses how
/// big it is, so a monitor is the one place an unbounded body would sit in memory and in the
/// state file. The figure is the ceiling `stream::MAX_STREAM_BYTES` puts on a reply, for the same
/// reason; past it the reading is an error the job's note carries, not a body.
pub const MONITOR_CAP_BYTES: usize = 8 * 1024 * 1024;

/// Read the thing a monitor watches: a URL's body, or a command's stdout.
///
/// Whole, not cropped (`#1291`): the fingerprint that decides whether the job runs is one pass
/// over these bytes, and cropping to 256 KiB first meant a change past that point hashed the same
/// and the job was recorded `skipped, unchanged` for ever. The 8 KiB a run is *shown* is
/// `cron_cli`'s crop of this, which is a window on the reading and not the thing compared.
///
/// `#2395`: the target is a URL a job block names, and `cronjob_manage` is an `ask` tool, so a
/// monitor reaches the network under the policy `fetch` and `browser` use — public hosts only,
/// no redirect followed — and reads no more than [`MONITOR_CAP_BYTES`] from either arm.
pub async fn monitor_text(monitor: &Monitor, cwd: &std::path::Path) -> Result<String> {
    monitor_text_capped(monitor, cwd, MONITOR_CAP_BYTES).await
}

/// [`monitor_text`] with a caller-chosen ceiling, so a test can prove the refusal without
/// sending 8 MiB through a pipe.
async fn monitor_text_capped(
    monitor: &Monitor,
    cwd: &std::path::Path,
    cap: usize,
) -> Result<String> {
    match monitor {
        Monitor::Url(url) => {
            let parsed = reqwest::Url::parse(url)
                .map_err(|e| Error::Monitor(format!("`{url}` is not a URL: {e}")))?;
            // `#2395`: one GET, through the function the `fetch` tool uses, so the SSRF policy is
            // the same one and a `Location` header is not followed either.
            let mut response = crate::http::get(
                &parsed,
                std::time::Duration::from_secs(20),
                crate::http::Reach::Public,
                &[],
            )
            .await
            .map_err(|e| Error::Monitor(format!("`{url}`: {e}")))?;
            let status = response.status();
            if !status.is_success() {
                return Err(Error::Monitor(format!("`{url}` answered {status}")));
            }
            let mut body: Vec<u8> = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| Error::Monitor(format!("`{url}`: {e}")))?
            {
                if body.len() + chunk.len() > cap {
                    return Err(Error::Monitor(format!(
                        "`{url}` sent more than the {cap} bytes a monitor reading may hold"
                    )));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(String::from_utf8_lossy(&body).into_owned())
        }
        Monitor::Script(argv) => {
            let (program, args) = argv
                .split_first()
                .ok_or_else(|| Error::Monitor("an empty `monitor` command".to_string()))?;
            let mut cmd = tokio::process::Command::new(program);
            // `#3210`: scrub the parent environment before spawning external monitor scripts so
            // provider API keys and secrets are never leaked to monitor subprocesses.
            crate::childenv::scrub(&mut cmd);
            let mut child = cmd
                .args(args)
                .current_dir(cwd)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| Error::Monitor(format!("`{program}`: {e}")))?;
            let mut stdout = child.stdout.take().expect("stdout is piped");
            let mut stderr = child.stderr.take().expect("stderr is piped");
            // Both pipes are drained at once: a child that fills stderr while stdout is being
            // read would block on the write, and the wait below would never return.
            let read_stdout = async {
                let mut out = Vec::new();
                (&mut stdout)
                    .take(cap.saturating_add(1) as u64)
                    .read_to_end(&mut out)
                    .await
                    .map(|_| out)
            };
            let read_stderr = async {
                // `#2852`: stdout is capped at `cap` (`#2395`), and this was a plain `read_to_end`
                // — a command flooding stderr inside the 20 s window grew the tick's memory with no
                // ceiling. The pipe still has to be *drained* or the child blocks on a full one, so
                // the first `cap` bytes are kept for the failure sentence and the rest is read into
                // a scratch buffer and thrown away: bounded memory, no stalled child.
                let mut err = Vec::new();
                let mut scratch = [0u8; 8192];
                loop {
                    match stderr.read(&mut scratch).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let room = cap.saturating_sub(err.len());
                            let keep = n.min(room);
                            err.extend_from_slice(&scratch[..keep]);
                        }
                    }
                }
                Ok::<Vec<u8>, std::io::Error>(err)
            };
            let (out, err) = match tokio::time::timeout(MONITOR_SCRIPT_TIMEOUT, async {
                tokio::join!(read_stdout, read_stderr)
            })
            .await
            {
                Ok(pair) => pair,
                // `#2662`: the URL arm above has a 20 s deadline; this one had none — a command
                // that hung, or one that never closed its pipes, held the cron lock forever.
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(Error::Monitor(format!(
                        "`{program}` did not finish within {} s",
                        MONITOR_SCRIPT_TIMEOUT.as_secs()
                    )));
                }
            };
            let out = out.map_err(|e| Error::Monitor(format!("`{program}`: {e}")))?;
            let err = err.map_err(|e| Error::Monitor(format!("`{program}`: {e}")))?;
            if out.len() > cap {
                // The rest of the output is never read, so the child is still writing into a pipe
                // nobody drains: leaving it there would hold the tick.
                let _ = child.kill().await;
                return Err(Error::Monitor(format!(
                    "`{program}` printed more than the {cap} bytes a monitor reading may hold"
                )));
            }
            let status = match tokio::time::timeout(MONITOR_SCRIPT_TIMEOUT, child.wait()).await {
                Ok(status) => status.map_err(|e| Error::Monitor(format!("`{program}`: {e}")))?,
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(Error::Monitor(format!(
                        "`{program}` did not exit within {} s",
                        MONITOR_SCRIPT_TIMEOUT.as_secs()
                    )));
                }
            };
            if !status.success() {
                return Err(Error::Monitor(format!(
                    "`{program}` exited {}: {}",
                    status
                        .code()
                        .map_or("by a signal".to_string(), |c| format!("{c}")),
                    String::from_utf8_lossy(&err).trim()
                )));
            }
            Ok(String::from_utf8_lossy(&out).into_owned())
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_started_ms: Option<i64>,
    /// The fingerprint of the monitor's last reading (`#1189`). `None` is "never read", which is
    /// why the first tick after a job gains a monitor always runs: comparing against nothing would
    /// swallow the change that was there before the job learned to look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_hash: Option<String>,
    /// The body that fingerprint was taken over, so a run that follows a change can say what moved
    /// without reading the monitor twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finished_ms: Option<i64>,
    /// `ok`, or the first line of what went wrong.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<String>,
    #[serde(default)]
    pub runs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub jobs: BTreeMap<String, JobState>,
}

impl State {
    pub fn get(&self, name: &str) -> JobState {
        self.jobs.get(name).cloned().unwrap_or_default()
    }
}

pub fn load_state(root: &Path) -> Result<State> {
    let path = state_path(root);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
        Err(e) => return Err(Error::io(&path, e)),
    };
    if text.trim().is_empty() {
        return Ok(State::default());
    }
    serde_json::from_str(&text).map_err(|e| Error::Parse {
        path,
        message: e.to_string(),
    })
}

pub fn save_state(root: &Path, state: &State) -> Result<()> {
    let path = state_path(root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::io_write(dir, e))?;
    }
    let text = serde_json::to_string_pretty(state)
        .map_err(|e| Error::Config(format!("cannot encode cron state: {e}")))?;
    // Write beside and rename: a tick that dies mid-write must not leave the record half a
    // record, because the next tick reads it to decide what is due. The scratch name used to be a
    // fixed `state.json.tmp`, which two ticks share (`#408`).
    crate::atomic::write_file_atomically(&path, &text).map_err(|e| Error::io_write(&path, e))
}

/// Write one job's entry into the state file, and leave every other entry as the file has it.
///
/// A tick holds its copy of the whole state for the length of a run, which can be minutes, and
/// writing that copy back undid anything that landed in the window: a `cron remove` mid-tick was
/// reverted, and the removed job's `last_started_ms` came back — so a job later added under the
/// same name was overdue on the next tick (#865). Only this job's entry is written now; every
/// other one is re-read from the file, so a removal or a hand edit is the later word and stays.
///
/// The entry itself is the tick's, whole: the tick owns this job's record, and writing half of it
/// over an older half is how a start that was never re-read disappears.
///
/// The read-modify-write is not atomic against another process doing the same thing, which is why
/// the caller that can afford to hold the tick lock does — but it no longer spans a whole run.
pub fn put_job_state(root: &Path, name: &str, entry: &JobState) -> Result<()> {
    let mut state = load_state(root)?;
    state.jobs.insert(name.to_string(), entry.clone());
    save_state(root, &state)
}

/// The jobs that should run now.
///
/// A job that has never run is due immediately when its schedule is an interval — the timer was
/// just installed, and waiting half an hour to prove it works is not useful — and at its next
/// named moment otherwise, so that installing a timer at noon does not execute a 07:30 briefing
/// on the spot.
///
/// That second case needs an anchor, and asking every caller to remember [`seed_first_seen`] is how
/// a `daily` job came to never fire at all (`#561`). So the first sighting is seeded here: a job
/// this tick has no history for is anchored at this tick, `due` still answers "not yet", and the
/// next tick has something to measure from. The state is `&mut` for that reason alone.
pub fn due<'a>(jobs: &'a [Job], state: &mut State, now_ms: i64) -> Vec<&'a Job> {
    seed_first_seen(jobs, state, now_ms);
    jobs.iter()
        .filter(|j| j.enabled)
        .filter(|j| {
            let entry = state.jobs.get(&j.name);
            let last = entry.and_then(|e| e.last_started_ms);
            match (last, j.schedule) {
                (None, Schedule::Every(_)) => true,
                // `#1189`: a job added for a moment that has already passed is late, not never.
                (None, Schedule::Once { at_ms }) => now_ms >= at_ms,
                (None, _) => false,
                // Once it has started, its moment is spent — the retirement below is the record,
                // but a tick that died before writing it must not fire the job again.
                (Some(last), Schedule::Once { at_ms }) => last < at_ms && now_ms >= at_ms,
                (Some(last), schedule) => now_ms >= schedule.next_due(last),
            }
        })
        .collect()
}

/// Give every job a state entry the first time a tick sees it (`#561`).
///
/// A calendar schedule is due *relative to its last fire*, and a job added a minute ago has none —
/// so `due` answered "never" for `daily`, `weekly` and cron jobs, `cron add` and the dashboard's
/// form both produced a job that could not run, and `next_due_for` kept promising a next time that
/// rolled forward on every tick. The first sighting is the seed: an unrun calendar job is anchored
/// at the moment it was first seen, so its next named moment is its first fire and a 07:30 briefing
/// installed at noon runs tomorrow morning rather than never.
///
/// An interval job is left with no anchor on purpose: `due` fires it at once, which is the rule for
/// a schedule that only needs "now" to be meaningful.
///
/// Returns the names it seeded — the tick has to *save* the state for this to hold, and saying so
/// is also how the caller knows whether there is anything to write at all.
pub fn seed_first_seen(jobs: &[Job], state: &mut State, now_ms: i64) -> Vec<String> {
    let mut seeded = Vec::new();
    for job in jobs.iter().filter(|j| j.enabled) {
        if state.jobs.contains_key(&job.name) {
            continue;
        }
        let mut entry = JobState::default();
        // `#1189`: a `once` job is anchored by its own moment, and seeding one with "seen now"
        // would be a start that never happened — which `due` reads as spent.
        if !matches!(job.schedule, Schedule::Every(_) | Schedule::Once { .. }) {
            entry.last_started_ms = Some(now_ms);
        }
        state.jobs.insert(job.name.clone(), entry);
        seeded.push(job.name.clone());
    }
    seeded
}

/// When a job fires next, given what has run. `None` for a disabled job.
pub fn next_due_for(job: &Job, state: &State, now_ms: i64) -> Option<i64> {
    if !job.enabled {
        return None;
    }
    match state.jobs.get(&job.name).and_then(|e| e.last_started_ms) {
        None => match job.schedule {
            Schedule::Every(_) => Some(now_ms),
            schedule => Some(schedule.next_due(now_ms)),
        },
        Some(last) => {
            // A `once` job that has already started has no next time: `due` never fires it again
            // (`last < at_ms` is false), so a past moment here promised something nothing would
            // keep (`#1991`). It is `None`, not the moment it already spent.
            if matches!(job.schedule, Schedule::Once { at_ms } if last >= at_ms) {
                return None;
            }
            let mut next = job.schedule.next_due(last);
            // A tick that was missed while the machine was off is due at the next tick, not a
            // burst of catch-up runs: one prompt per job per tick.
            if next < now_ms && matches!(job.schedule, Schedule::Every(_)) {
                next = now_ms;
            }
            Some(next)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The tick lock
// ---------------------------------------------------------------------------------------------

/// How long a lock may be ignored before it is taken as abandoned.
///
/// A run that hangs cannot be waited on forever by a timer that fires every minute; after this
/// the next tick takes the lock and says so in its output. Long enough that a slow model call
/// is not cut off, short enough that a wedged one does not go unnoticed for a day.
///
/// `#566`: the lock is an OS `flock` now, so this is no longer what decides between two live
/// ticks — the kernel does, and a holder that dies releases it by dying. It still names the age at
/// which a takeover is *reported*, because a lock file that old is nearly always a leftover.
pub const STALE_LOCK_MS: u64 = 30 * 60 * 1000;

/// Held for the duration of one tick, so two timers (a systemd one and a hand-run one) cannot
/// run the same job twice.
pub struct Lock {
    path: PathBuf,
    /// True when this tick took over a lock file old enough to be a leftover, so it can say so.
    pub took_over_stale: bool,
    /// What this holder last wrote. The file's mtime is the staleness signal and its content is
    /// "this holder is still here", so a `Drop` that removes the file has to know whether the file
    /// is still the one it wrote (`#407`).
    stamp: String,
    /// The open file the kernel lock lives on (`#566`). Held only so the `flock` outlives the tick
    /// — dropping it is what releases the lock.
    _file: std::fs::File,
}

impl Lock {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Say this tick is still working, between jobs.
    ///
    /// `#407`: staleness is judged from the file's mtime, which was set once and never refreshed,
    /// so a tick that legitimately ran past `STALE_LOCK_MS` was taken for an abandoned one — the
    /// next minute's tick took the lock and ran the jobs this one had not reached yet, in both.
    /// Returns false when the file is no longer ours, which means another tick has taken over and
    /// this one must stop rather than fight over jobs.
    pub fn touch(&mut self, now_ms: i64) -> bool {
        if std::fs::read_to_string(&self.path).ok().as_deref() != Some(self.stamp.as_str()) {
            return false;
        }
        let next = format!("{now_ms}\n");
        if std::fs::write(&self.path, &next).is_err() {
            return false;
        }
        self.stamp = next;
        true
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Only the lock this tick still holds. A tick whose lock was taken over used to delete the
        // new holder's file on the way out, which let a third tick start beside it (`#407`).
        if std::fs::read_to_string(&self.path).ok().as_deref() == Some(self.stamp.as_str()) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub fn lock(root: &Path, now_ms: i64) -> Result<Option<Lock>> {
    let path = root.join("state").join("cron.lock");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::io_write(dir, e))?;
    }
    // `#566`: the file is opened once, kept, and an OS `flock` decides who holds it. Age and a
    // plain `write` were a check-then-act — two ticks in the same millisecond both saw an old
    // file, both wrote it, and both ran every due job, while each one's `Drop` could delete the
    // other's lock because their stamps were identical. The kernel's lock is exclusive per open
    // file description and is released by the holder dying, which a stamp file cannot do.
    #[cfg(not(unix))]
    let refused = path.exists() && age_ms(&path, now_ms) < STALE_LOCK_MS;
    // A holder unlinks the path as it releases, so a tick that opened the old file just before
    // that can win the `flock` on an inode nobody else will ever open. Once locked, the file must
    // still be the one the path names; if it is not, open again.
    let mut held = None;
    for _ in 0..8 {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // Not truncated on open: the content is only cleared once the lock is ours, so a tick
            // that loses the race leaves the holder's stamp untouched.
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::io_write(&path, e))?;
        #[cfg(not(unix))]
        if refused {
            return Ok(None);
        }
        if !try_lock_exclusive(&file) {
            return Ok(None);
        }
        if is_the_file_at(&file, &path) {
            held = Some(file);
            break;
        }
    }
    let Some(mut file) = held else {
        return Ok(None);
    };
    let age = age_ms(&path, now_ms);
    let stamp = format!("{now_ms}\n");
    {
        use std::io::Write;
        file.set_len(0).map_err(|e| Error::io_write(&path, e))?;
        write!(file, "{stamp}").map_err(|e| Error::io_write(&path, e))?;
    }
    Ok(Some(Lock {
        path,
        _file: file,
        took_over_stale: age >= STALE_LOCK_MS,
        stamp,
    }))
}

/// Whether `file` is still what `path` names: the lock is only worth holding on the inode the next
/// opener will find.
#[cfg(unix)]
fn is_the_file_at(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_the_file_at(_: &std::fs::File, _: &Path) -> bool {
    true
}

/// How long ago the lock file was written, in milliseconds, clamped at zero (`#407`: a file a few
/// milliseconds ahead of our clock used to read as 584 years old).
fn age_ms(path: &Path, now_ms: i64) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| now_ms.saturating_sub(d.as_millis() as i64).max(0) as u64)
        .unwrap_or(0)
}

/// Ask the kernel whether anyone else holds this file; a refusal is the answer, not an error.
#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> bool {
    use std::os::unix::io::AsRawFd;
    // SAFETY: the fd belongs to this live `File`, the call takes no pointers, and `LOCK_NB` makes
    // it a question rather than a wait. The lock lives as long as the file description does.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Without `flock` the stamp protocol is all there is; `refused` above decides.
#[cfg(not(unix))]
fn try_lock_exclusive(_file: &std::fs::File) -> bool {
    true
}

/// The run log for one execution: `<root>/cron/runs/<job>/<ms>.md`.
pub fn write_run(root: &Path, job: &str, started_ms: i64, body: &str) -> Result<PathBuf> {
    let dir = runs_dir(root, job);
    std::fs::create_dir_all(&dir).map_err(|e| Error::io_write(&dir, e))?;
    let path = dir.join(format!("{started_ms}.md"));
    std::fs::write(&path, body).map_err(|e| Error::io_write(&path, e))?;
    Ok(path)
}

/// The newest run of `job`, cut to `max` bytes — what a chained job is handed (`#1189`).
pub fn last_run_text(root: &Path, job: &str, max: usize) -> Option<String> {
    let path = recent_runs(root, job, 1).into_iter().next()?;
    let text = std::fs::read_to_string(path).ok()?;
    Some(crop(&text, max))
}

/// The most recent runs of a job, newest first.
pub fn recent_runs(root: &Path, job: &str, limit: usize) -> Vec<PathBuf> {
    let dir = runs_dir(root, job);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|e| e == "md").unwrap_or(false))
        .collect();
    paths.sort();
    paths.reverse();
    paths.truncate(limit);
    paths
}

// ---------------------------------------------------------------------------------------------
// A job as a surface reads it
// ---------------------------------------------------------------------------------------------

/// How much of a run's text a surface is handed. A job that answers in ten thousand words is a
/// job whose log is an essay; the page shows the beginning and says the rest is on disk in
/// `path`, rather than shipping a megabyte of JSON to a browser to render four lines of it.
pub const RUN_TEXT_CAP: usize = 4000;

/// How much of a run's first line fits in a table: enough to know what happened, short enough to
/// sit in one row. The rest is in [`RunView::text`].
pub const ANSWER_CAP: usize = 160;

/// One job, plus what has run and when it fires next.
///
/// This is the shape `cron list --json` prints and the dashboard renders. It is deliberately not
/// the file's shape: the store's keys (`[[job]]` in TOML) stay where they are so a field renamed
/// for a page cannot move a key in a file somebody wrote by hand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobView {
    pub name: String,
    /// As [`Schedule::parse`] accepts it back — the same string an editor shows and submits, so a
    /// page never has to know that `hourly` and `every 1h` are one schedule.
    pub schedule: String,
    pub enabled: bool,
    pub prompt: String,
    /// The argv of a `script` job; empty for one that runs an agent.
    pub script: Vec<String>,
    /// The monitor as it is written in the file: a URL, or a command line for a display.
    pub monitor: Option<String>,
    /// Jobs this one is given the last output of.
    pub context_from: Vec<String>,
    /// Whether it is given its own.
    pub continuity: bool,
    pub route: Option<String>,
    pub workdir: Option<String>,
    pub skills: Vec<String>,
    pub deliver: Option<String>,
    pub schema: Option<String>,
    /// `#3004`: this job's own turn ceiling, `None` when it inherits `[agent] max_iterations`.
    pub max_iterations: Option<usize>,
    /// `#3004`: the session it resumes between ticks, `None` when each tick starts cold.
    pub session: Option<String>,
    /// The next fire, or `None` for a disabled job.
    pub next_ms: Option<i64>,
    pub last_started_ms: Option<i64>,
    pub last_finished_ms: Option<i64>,
    /// `ok`, `failed`, or the first line of what went wrong.
    pub last_outcome: Option<String>,
    pub runs: u64,
}

pub fn view(job: &Job, state: &State, now_ms: i64) -> JobView {
    let s = state.get(&job.name);
    JobView {
        name: job.name.clone(),
        schedule: job.schedule.describe(),
        enabled: job.enabled,
        prompt: job.prompt.clone(),
        script: job.script.clone(),
        monitor: job.monitor.as_ref().map(Monitor::describe),
        context_from: job.context_from.clone(),
        continuity: job.continuity,
        route: job.route.clone(),
        workdir: job.workdir.clone(),
        skills: job.skills.clone(),
        deliver: job.deliver.clone(),
        schema: job.schema.clone(),
        max_iterations: job.max_iterations,
        session: job.session.clone(),
        next_ms: next_due_for(job, state, now_ms),
        last_started_ms: s.last_started_ms,
        last_finished_ms: s.last_finished_ms,
        last_outcome: s.last_outcome,
        runs: s.runs,
    }
}

/// Every job, in the order the file has them, as a surface reads them.
pub fn views(root: &Path, now_ms: i64) -> Result<Vec<JobView>> {
    let state = load_state(root)?;
    Ok(load(root)?
        .iter()
        .map(|job| view(job, &state, now_ms))
        .collect())
}

/// One run of a job, as a surface reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunView {
    pub at_ms: i64,
    /// The same moment for a person, in local time.
    pub at: String,
    /// The first non-empty line of the answer — what a table column shows.
    pub answer: String,
    /// The whole text, capped at [`RUN_TEXT_CAP`] characters.
    pub text: String,
    /// How long the whole text is, so a truncated `text` says so instead of just stopping.
    pub chars: usize,
    pub truncated: bool,
    pub path: String,
}

/// `2026-11-29 07:30`, in local time.
pub fn iso_local(ms: i64) -> String {
    let (y, mo, d, h, mi) = local_parts(ms);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}")
}

/// The newest runs of one job, read off the files the tick wrote.
pub fn runs(root: &Path, job: &str, limit: usize) -> Vec<RunView> {
    recent_runs(root, job, limit)
        .into_iter()
        .map(|path| {
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            let at_ms = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            // Everything after the first `---` is the answer; before it is the header the tick
            // wrote (`# name — when`, the schedule, the route it took).
            // One line, short enough to sit in a table cell: a job whose answer opens with a
            // paragraph of prose still has to fit beside a schedule and a date. What is cut is
            // marked, and the whole thing is in `text`.
            let first = body
                .split_once("---\n")
                .map(|(_, rest)| rest)
                .unwrap_or(&body)
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("(no output)")
                .trim();
            let answer = if first.chars().count() > ANSWER_CAP {
                let mut cut: String = first.chars().take(ANSWER_CAP).collect();
                cut.push('…');
                cut
            } else {
                first.to_string()
            };
            let chars = body.chars().count();
            let text: String = if chars > RUN_TEXT_CAP {
                body.chars().take(RUN_TEXT_CAP).collect()
            } else {
                body.clone()
            };
            RunView {
                at_ms,
                at: iso_local(at_ms),
                answer,
                text,
                chars,
                truncated: chars > RUN_TEXT_CAP,
                path: path.display().to_string(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// What a surface may write
// ---------------------------------------------------------------------------------------------

fn yes() -> bool {
    true
}

/// A job as a surface submits it: `cron add`'s arguments, or a page's form.
///
/// One struct and one set of checks, because the two front ends must not disagree about what a job
/// is. `enabled` is the only field a create does not have to mention; everything else is the
/// caller's, and the errors are the parsers' own words so the two surfaces say the same sentence.
#[derive(Debug, Clone, Deserialize)]
pub struct Draft {
    pub name: String,
    pub schedule: String,
    #[serde(default)]
    pub prompt: String,
    /// argv for a job that is a command rather than a prompt (`#1189`).
    #[serde(default)]
    pub script: Vec<String>,
    /// A URL or an argv whose output decides whether the job runs (`#1189`).
    #[serde(default)]
    pub monitor: Option<Monitor>,
    /// Other jobs whose last output this one is given (`#1189`).
    #[serde(default)]
    pub context_from: Vec<String>,
    /// Whether the job is given its own previous output (`#1189`).
    #[serde(default)]
    pub continuity: bool,
    #[serde(default)]
    pub deliver: Option<String>,
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub schema: Option<String>,
    /// `#3004`: a ceiling on this job's turns. `None` inherits `[agent] max_iterations`.
    #[serde(default)]
    pub max_iterations: Option<usize>,
    /// `#3004`: the session this job resumes rather than starting cold every tick.
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            name: String::new(),
            schedule: String::new(),
            prompt: String::new(),
            script: Vec::new(),
            monitor: None,
            context_from: Vec::new(),
            continuity: false,
            deliver: None,
            route: None,
            workdir: None,
            skills: Vec::new(),
            schema: None,
            max_iterations: None,
            session: None,
            enabled: true,
        }
    }
}

impl Draft {
    /// The job this describes, or why it does not describe one.
    ///
    /// A prompt is required and a schedule is parsed here rather than at 07:30 in a log nobody
    /// reads; a `workdir` is checked to be a directory for the same reason — a workspace that is a
    /// typo is a job whose files land somewhere else, or nowhere.
    pub fn to_job(&self) -> Result<Job> {
        validate_job_name(&self.name)?;
        let has_prompt = !self.prompt.trim().is_empty();
        if has_prompt && !self.script.is_empty() {
            return Err(Error::Config(
                "a job runs an agent or a command, not both: give it a prompt or a `script`"
                    .to_string(),
            ));
        }
        if !has_prompt && self.script.is_empty() {
            return Err(Error::Config(
                "a job needs a prompt or a `script`".to_string(),
            ));
        }
        // `#1299`: `monitor = []` used to be accepted and became `Monitor::Script(vec![])`, a gate
        // that can only fail; the tick then reported "an empty monitor command" every minute,
        // which reads as a broken scheduler rather than a job that was written wrong.
        if let Some(Monitor::Script(argv)) = &self.monitor {
            if argv.is_empty() {
                return Err(Error::Config(
                    "a `monitor` needs a URL or a command; an empty one would fail on every tick"
                        .to_string(),
                ));
            }
        }
        let schedule = Schedule::parse(&self.schedule)?;
        if let Some(dir) = &self.workdir {
            let path = expand_tilde(dir);
            if !path.is_dir() {
                return Err(Error::Config(format!(
                    "`{dir}` is not a directory, so the job would have no workspace"
                )));
            }
        }
        Ok(Job {
            name: self.name.clone(),
            schedule,
            prompt: self.prompt.clone(),
            script: self.script.clone(),
            monitor: self.monitor.clone(),
            context_from: self.context_from.clone(),
            continuity: self.continuity,
            enabled: self.enabled,
            route: self.route.clone(),
            workdir: self.workdir.clone(),
            skills: self.skills.clone(),
            deliver: self.deliver.clone(),
            schema: self.schema.clone(),
            max_iterations: self.max_iterations,
            session: self.session.clone(),
        })
    }

    /// The same job, with `context_from` proved against the jobs already on disk (`#1290`).
    ///
    /// [`to_job`](Self::to_job) is the shape check a surface can make with no root at hand. This
    /// is the half that needs one, and every writer that has a root calls it before
    /// [`append_job`], so `add` cannot write a block that makes the next `load` fail.
    pub fn to_job_in(&self, root: &Path) -> Result<Job> {
        let job = self.to_job()?;
        check_context_from(&job.name, &job.context_from, &load(root)?)?;
        Ok(job)
    }

    /// The same job as [`Draft`], for editing: what an editor loads into its form.
    pub fn from_job(job: &Job) -> Self {
        Self {
            name: job.name.clone(),
            schedule: job.schedule.describe(),
            prompt: job.prompt.clone(),
            script: job.script.clone(),
            monitor: job.monitor.clone(),
            context_from: job.context_from.clone(),
            continuity: job.continuity,
            deliver: job.deliver.clone(),
            route: job.route.clone(),
            workdir: job.workdir.clone(),
            skills: job.skills.clone(),
            schema: job.schema.clone(),
            max_iterations: job.max_iterations,
            session: job.session.clone(),
            enabled: job.enabled,
        }
    }
}

/// `~/x`, `$HOME/x`, a bare `~` or `$HOME` as the path they mean.
///
/// The tick resolves a job's own directory with this function (`cron_cli::expand_path` delegates
/// here), so a `workdir` that is a directory when it is checked is a directory when it is used.
/// A `$HOME` that is part of a longer name (`$HOMEDIR`, `~user`) is not a home and is left alone.
pub fn expand_tilde(text: &str) -> PathBuf {
    if let Some(home) = crate::config::process_env("HOME") {
        if let Some(rest) = text
            .strip_prefix("~/")
            .or_else(|| text.strip_prefix("$HOME/"))
        {
            return PathBuf::from(home).join(rest);
        }
        if text == "~" || text == "$HOME" {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(text)
}

/// Turn a job on or off, in place. `false` when no job has that name.
pub fn set_enabled(root: &Path, name: &str, enabled: bool) -> Result<Option<Job>> {
    let jobs = load(root)?;
    let Some(mut job) = jobs.into_iter().find(|j| j.name == name) else {
        return Ok(None);
    };
    if job.enabled == enabled {
        return Ok(Some(job));
    }
    job.enabled = enabled;
    replace_job(root, &job)?;
    // Loading it back is the check that the file it wrote is a file this build can read.
    Ok(load(root)?.into_iter().find(|j| j.name == name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, schedule: &str) -> Job {
        Job {
            name: name.into(),
            schedule: Schedule::parse(schedule).unwrap(),
            prompt: "say something".into(),
            script: Vec::new(),
            monitor: None,
            context_from: Vec::new(),
            continuity: false,
            enabled: true,
            route: None,
            workdir: None,
            skills: Vec::new(),
            deliver: None,
            schema: None,
            max_iterations: None,
            session: None,
        }
    }

    /// A directory no other test in this run can be using, removed when the test ends.
    fn temp_root() -> crate::scratch::Scratch<PathBuf> {
        // Unique by construction: `tempfile` picks the name. It used to be
        // `eclipse-cron-test-<pid>-<ms>-<n>` because parallel threads of one process could hand two
        // tests the same name and they would delete each other's files; a `TempDir` gives the same
        // guarantee and removes itself, which the hand-built path did not — one directory per cron
        // test, each with a `cron/jobs.toml`, was left in `$TMPDIR` after every run.
        crate::scratch::Scratch::dir("eclipse-cron-test-")
    }

    /// `#1189`: a chain that names nothing hands over no context, and the run looks exactly like a
    /// run whose source was empty — so the name is checked when the file is read.
    #[test]
    fn a_chain_names_a_job_that_exists_above_it_and_never_itself() {
        let digest = job("digest", "every 1h");
        let consumer = |ctx: &str| {
            let text = format!(
                "[[job]]\nname = \"brief\"\nschedule = \"daily 07:30\"\nprompt = \"summarise\"\ncontext_from = [{ctx}]\n"
            );
            let file: RawFile = toml::from_str(&text).unwrap();
            file.jobs.into_iter().next().unwrap()
        };
        let selfref = build_job(consumer("\"brief\""), std::slice::from_ref(&digest)).unwrap_err();
        assert!(
            selfref.to_string().contains("continuity = true"),
            "{selfref}"
        );
        let missing = build_job(consumer("\"nope\""), std::slice::from_ref(&digest)).unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("no job above it has that name"),
            "{missing}"
        );
        let ok = build_job(consumer("\"digest\""), &[digest]).unwrap();
        assert_eq!(ok.context_from, ["digest".to_string()]);
        assert!(!ok.continuity);
        let reread: RawFile = toml::from_str(&block_for(&ok)).unwrap();
        assert_eq!(reread.jobs[0].context_from, ok.context_from);
    }

    /// `#1189`: a chained job is handed the newest run, and a job that never ran is told so rather
    /// than handed the string of an empty read.
    #[test]
    fn a_chained_job_is_handed_the_newest_run() {
        let root = std::env::temp_dir().join(format!("eclipse-cron-chain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert!(last_run_text(&root, "digest", 8 * 1024).is_none());
        write_run(&root, "digest", 1_000, "first").unwrap();
        write_run(&root, "digest", 2_000, "second").unwrap();
        let text = last_run_text(&root, "digest", 8 * 1024).unwrap();
        assert!(text.starts_with("second"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#1189`: the gate compares two processes' readings of the same body, so the fingerprint has
    /// to be stable across processes. `DefaultHasher` is seeded per process and would pass an
    /// in-process test while making every tick say "changed"; the constant is the proof.
    #[test]
    fn a_fingerprint_is_stable_and_moves_only_with_the_body() {
        assert_eq!(fingerprint("hello"), "a430d84680aabd0b");
        assert_eq!(fingerprint(""), "cbf29ce484222325");
        assert_eq!(fingerprint("a"), fingerprint("a"));
        assert_ne!(fingerprint("a"), fingerprint("b"));
        assert_ne!(fingerprint("a"), fingerprint("a "));
    }

    /// `#1189`: a monitor is a URL or an argv, told apart by the shape of the TOML value, and
    /// written back in the shape it was read.
    #[test]
    fn a_monitor_is_a_url_or_an_argv_and_round_trips() {
        let raw = |monitor: &str| {
            let text = format!(
                "[[job]]\nname = \"m\"\nschedule = \"every 1h\"\nprompt = \"look\"\n{monitor}\n"
            );
            let file: RawFile = toml::from_str(&text).unwrap();
            build_job(file.jobs.into_iter().next().unwrap(), &[]).unwrap()
        };
        let url = raw("monitor = \"https://example.com/feed\"");
        assert_eq!(
            url.monitor,
            Some(Monitor::Url("https://example.com/feed".to_string()))
        );
        let cmd = raw("monitor = [\"/bin/cat\", \"watch.txt\"]");
        assert_eq!(
            cmd.monitor,
            Some(Monitor::Script(vec![
                "/bin/cat".to_string(),
                "watch.txt".to_string()
            ]))
        );
        assert_eq!(
            cmd.monitor.as_ref().unwrap().describe(),
            "/bin/cat watch.txt"
        );
        let reread: RawFile = toml::from_str(&block_for(&cmd)).unwrap();
        assert_eq!(reread.jobs[0].monitor, cmd.monitor);
    }

    /// `#1189`: a job is an agent or a command — never both, never neither — and the block written
    /// back is one this build can read again.
    /// `#3004`: a job may cap its own turns and may resume a session between ticks. Both are
    /// optional; a job that names neither is byte for byte what it was, and a file written by an
    /// older build (no such keys) still loads with today's behaviour.
    #[test]
    fn a_job_can_cap_its_turns_and_resume_its_own_session() {
        let root = temp_root();
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(
            jobs_path(&root),
            "[[job]]\nname = \"brief\"\nschedule = \"daily 07:30\"\nprompt = \"say it\"\n\
             max_iterations = 5\nsession = \"daily-brief\"\n",
        )
        .unwrap();
        let jobs = load(&root).unwrap();
        assert_eq!(jobs.len(), 1, "the block reads back: {jobs:?}");
        assert_eq!(jobs[0].max_iterations, Some(5), "the ceiling is kept");
        assert_eq!(jobs[0].session.as_deref(), Some("daily-brief"));
        // `#3004`: the job's own lane, so the session it resumes is never the person's.
        assert_eq!(jobs[0].session_origin(), "bot:cron:brief");

        // A file from an older build — neither key — keeps today's behaviour exactly.
        std::fs::write(
            jobs_path(&root),
            "[[job]]\nname = \"old\"\nschedule = \"daily 07:30\"\nprompt = \"say it\"\n",
        )
        .unwrap();
        let old = load(&root).unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].max_iterations, None, "no ceiling, as before");
        assert_eq!(old[0].session, None, "a fresh session each tick, as before");

        // And the block `block_for` writes round-trips both: a job naming them reads back naming
        // them, and one naming neither writes neither line.
        let mut with = job("capped", "every 1h");
        with.max_iterations = Some(3);
        with.session = Some("mine-brief".into());
        let text = block_for(&with);
        assert!(text.contains("max_iterations = 3"), "{text}");
        assert!(text.contains("session = \"mine-brief\""), "{text}");
        let plain = block_for(&job("plain", "every 1h"));
        assert!(
            !plain.contains("max_iterations") && !plain.contains("session"),
            "a job that names neither writes neither: {plain}"
        );
    }

    #[test]
    fn a_job_runs_a_prompt_or_a_script_and_never_both() {
        let raw = |prompt: &str, script: Vec<&str>| RawJob {
            name: "mix".into(),
            schedule: "every 1h".into(),
            prompt: prompt.into(),
            script: script.into_iter().map(str::to_string).collect(),
            monitor: None,
            context_from: Vec::new(),
            continuity: false,
            enabled: None,
            route: None,
            workdir: None,
            skills: Vec::new(),
            deliver: None,
            schema: None,
            max_iterations: None,
            session: None,
        };
        let both = build_job(raw("say it", vec!["true"]), &[]).unwrap_err();
        assert!(
            both.to_string().contains("both a prompt and a script"),
            "{both}"
        );
        let neither = build_job(raw("", vec![]), &[]).unwrap_err();
        assert!(neither.to_string().contains("empty prompt"), "{neither}");
        let only = build_job(raw("", vec!["/bin/echo", "hi"]), &[]).unwrap();
        assert_eq!(only.script, ["/bin/echo".to_string(), "hi".to_string()]);
        let reread: RawFile = toml::from_str(&block_for(&only)).unwrap();
        assert_eq!(reread.jobs[0].script, only.script);
        assert!(reread.jobs[0].prompt.trim().is_empty());
    }

    /// `#1189`: `once` is a moment, so it must round-trip through the file, refuse a day that does
    /// not exist, and answer the same moment however far past it a tick asks.
    #[test]
    fn a_once_schedule_round_trips_and_does_not_move() {
        let schedule = Schedule::parse("once 2026-12-09T07:30").expect("a valid moment");
        assert_eq!(schedule.describe(), "once 2026-12-09T07:30");
        let at = match schedule {
            Schedule::Once { at_ms } => at_ms,
            other => panic!("parsed as {other:?}"),
        };
        assert_eq!(local_parts(at), (2026, 12, 9, 7, 30));
        assert_eq!(schedule.next_due(at - 60_000), at);
        assert_eq!(schedule.next_due(at + 86_400_000), at);
    }

    #[test]
    fn a_date_that_does_not_exist_is_refused_rather_than_parsed() {
        for bad in [
            "once 2026-02-30T07:30",
            "once 2026-12-09",
            "once 2026-12-09T25:00",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad} parsed");
        }
    }

    /// `#1189`: due from its moment until it has started once, and never again after that — the
    /// second half is what makes a tick that died before writing the retirement harmless.
    #[test]
    fn a_once_job_fires_at_its_moment_and_only_once() {
        let at = local_moment_ms(2026, 12, 9, 7, 30);
        let one = job("one", "once 2026-12-09T07:30");
        assert_eq!(one.schedule, Schedule::Once { at_ms: at });
        let mut state = State::default();
        assert!(due(std::slice::from_ref(&one), &mut state, at - 60_000).is_empty());
        // A moment needs no anchor: seeding must not invent a start that never happened.
        assert_eq!(state.get("one").last_started_ms, None);
        assert_eq!(
            due(std::slice::from_ref(&one), &mut state, at + 1_000).len(),
            1
        );
        state.jobs.get_mut("one").unwrap().last_started_ms = Some(at + 1_000);
        assert!(due(&[one], &mut state, at + 61_000).is_empty());
    }

    /// `#1991`: once a `once` job has started, there is no next time. The view answered the past
    /// moment, which `due` would never fire again — a next time nothing was going to keep.
    #[test]
    fn a_once_job_that_has_started_has_no_next_time() {
        let at = local_moment_ms(2026, 12, 9, 7, 30);
        let one = job("one", "once 2026-12-09T07:30");

        let mut started = State::default();
        started.jobs.insert(
            "one".into(),
            JobState {
                last_started_ms: Some(at + 1_000),
                ..Default::default()
            },
        );
        assert_eq!(next_due_for(&one, &started, at + 2_000), None);

        // Before it starts, its moment is still ahead of it.
        let mut waiting = State::default();
        waiting.jobs.insert("one".into(), JobState::default());
        assert_eq!(next_due_for(&one, &waiting, at - 60_000), Some(at));

        // An anchor that predates the moment does not spend it either.
        let mut early = State::default();
        early.jobs.insert(
            "one".into(),
            JobState {
                last_started_ms: Some(at - 60_000),
                ..Default::default()
            },
        );
        assert_eq!(next_due_for(&one, &early, at - 30_000), Some(at));
    }

    #[test]
    fn the_four_shapes_of_a_schedule_round_trip() {
        for (text, want) in [
            ("every 30m", Schedule::Every(1800)),
            ("every 2h", Schedule::Every(7200)),
            ("hourly", Schedule::Every(3600)),
            (
                "daily 07:30",
                Schedule::Daily {
                    hour: 7,
                    minute: 30,
                },
            ),
            (
                "weekly mon 09:00",
                Schedule::Weekly {
                    weekday: 1,
                    hour: 9,
                    minute: 0,
                },
            ),
        ] {
            let parsed = Schedule::parse(text).unwrap();
            assert_eq!(parsed, want, "{text}");
            assert_eq!(Schedule::parse(&parsed.describe()).unwrap(), want);
        }
    }

    #[test]
    fn a_schedule_that_is_not_one_says_what_ones_exist() {
        for bad in [
            "",
            "30m",
            "every",
            "every 30",
            "every 30x",
            "daily",
            "daily 7",
            "daily 25:00",
            "weekly 9am",
        ] {
            let err = Schedule::parse(bad).unwrap_err().to_string();
            assert!(
                err.contains("unrecognised schedule") || err.contains("not a time of day"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn a_sub_minute_interval_is_refused_as_a_busy_loop() {
        let err = Schedule::parse("every 30s").unwrap_err().to_string();
        assert!(err.contains("shortest interval is `every 1m`"), "{err}");
    }

    #[test]
    fn a_daily_schedule_lands_on_that_wall_clock_time_tomorrow_at_the_latest() {
        let now = 1_700_000_000_000i64; // 2023-11-14T22:13:20Z
        let s = Schedule::parse("daily 07:30").unwrap();
        let next = s.next_due(now);
        assert!(next > now);
        assert!(next - now <= 86_400_000, "within a day: {}", next - now);
        let (_, _, _, hour, minute) = local_parts(next);
        assert_eq!((hour, minute), (7, 30), "it fires at 07:30 local, not UTC");
    }

    #[test]
    fn a_weekly_schedule_lands_on_the_named_day() {
        let now = 1_700_000_000_000i64;
        let s = Schedule::parse("weekly wed 09:00").unwrap();
        let next = s.next_due(now);
        assert!(next > now);
        assert!(next - now <= 8 * 86_400_000);
        assert_eq!(weekday_of(next), 3, "a Wednesday");
        let (_, _, _, hour, minute) = local_parts(next);
        assert_eq!((hour, minute), (9, 0));
    }

    #[test]
    fn civil_dates_survive_leap_days_and_month_ends() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(
            days_from_civil(2024, 2, 29) + 1,
            days_from_civil(2024, 3, 1)
        );
        assert_eq!(civil_add_days(2024, 2, 28, 1), (2024, 2, 29));
        assert_eq!(civil_add_days(2024, 12, 31, 1), (2025, 1, 1));
        for d in [-1000i64, -1, 0, 1, 20_000, 30_000] {
            let (y, m, day) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, day), d, "round trip at {d}");
        }
    }

    #[test]
    fn a_new_interval_job_runs_at_once_and_a_new_named_job_waits_for_its_hour() {
        let mut state = State::default();
        let now = 1_700_000_000_000i64;
        let every = job("tick", "every 30m");
        let daily = job("brief", "daily 07:30");
        let jobs = vec![every, daily];
        let due_now = due(&jobs, &mut state, now);
        assert_eq!(due_now.len(), 1, "only the interval job");
        assert_eq!(due_now[0].name, "tick");
    }

    #[test]
    fn an_interval_job_is_due_again_only_after_its_interval() {
        let mut state = State::default();
        let now = 1_700_000_000_000i64;
        let jobs = vec![job("tick", "every 30m")];
        state.jobs.insert(
            "tick".into(),
            JobState {
                last_started_ms: Some(now - 29 * 60 * 1000),
                ..Default::default()
            },
        );
        assert!(
            due(&jobs, &mut state, now).is_empty(),
            "29 minutes is not 30"
        );
        state.jobs.insert(
            "tick".into(),
            JobState {
                last_started_ms: Some(now - 31 * 60 * 1000),
                ..Default::default()
            },
        );
        assert_eq!(due(&jobs, &mut state, now).len(), 1);
    }

    /// `#561`: a `daily` job that had never run was due *never*. `due` wanted a `last_started_ms`,
    /// nothing wrote one for a job that had not run, and the only writer was the runner — which
    /// could not run a job that was never due. Every job added by `cron add` or by the dashboard's
    /// form was dead, while `cron list` promised a next time that rolled forward on each tick.
    #[test]
    fn a_new_daily_job_fires_at_its_next_named_moment() {
        let mut state = State::default();
        let now = 1_700_000_000_000i64;
        let jobs = vec![job("brief", "daily 07:30")];
        let next = jobs[0].schedule.next_due(now);
        assert!(next > now, "the next 07:30 is ahead of this moment");

        assert!(due(&jobs, &mut state, now).is_empty(), "not on the spot");
        assert!(
            due(&jobs, &mut state, next - 1).is_empty(),
            "not a millisecond early"
        );
        let fired = due(&jobs, &mut state, next);
        assert_eq!(
            fired.len(),
            1,
            "the job fires at the moment `cron list` promised"
        );
        assert_eq!(fired[0].name, "brief");
    }

    /// The anchor is written once. A seed recomputed on every tick would move it forward each time
    /// and the job would still never fire — the shape this bug actually had.
    #[test]
    fn the_anchor_a_new_job_is_given_is_not_moved_by_a_later_tick() {
        let mut state = State::default();
        let jobs = vec![job("brief", "daily 07:30")];
        due(&jobs, &mut state, 1_000_000_000_000);
        assert_eq!(
            state.get("brief").last_started_ms,
            Some(1_000_000_000_000),
            "the first sighting is the anchor"
        );
        due(&jobs, &mut state, 1_500_000_000_000);
        assert_eq!(
            state.get("brief").last_started_ms,
            Some(1_000_000_000_000),
            "a later tick left it alone"
        );
        assert_eq!(
            next_due_for(&jobs[0], &state, 1_500_000_000_000),
            Some(jobs[0].schedule.next_due(1_000_000_000_000))
        );
    }

    #[test]
    fn a_disabled_job_is_never_due_and_has_no_next_time() {
        let mut state = State::default();
        let mut j = job("tick", "every 1m");
        j.enabled = false;
        state.jobs.insert(
            "tick".into(),
            JobState {
                last_started_ms: Some(0),
                ..Default::default()
            },
        );
        let jobs = vec![j.clone()];
        assert!(due(&jobs, &mut state, 1_700_000_000_000).is_empty());
        assert_eq!(next_due_for(&j, &state, 1_700_000_000_000), None);
    }

    #[test]
    fn a_jobs_schema_survives_the_file_it_is_written_to() {
        let root = temp_root();
        let mut shaped = job("shaped", "daily 07:30");
        // An inline schema, TOML-quoted: the same string `--schema` and the `cronjob_manage` tool
        // hand over, and the one the runner then hands to `resolve_schema`.
        shaped.schema = Some(r#"{"type":"object","required":["headline"]}"#.into());
        shaped.deliver = Some("~/notes/shaped.json".into());
        append_job(&root, &shaped).unwrap();

        let text = std::fs::read_to_string(jobs_path(&root)).unwrap();
        assert!(
            text.contains("schema = \"{\\\"type\\\":\\\"object\\\""),
            "the schema is a TOML string, escaped: {text}"
        );

        let jobs = load(&root).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].schema, shaped.schema);
        // And a block without one still reads: `schema` is optional, not a new requirement.
        assert_eq!(job("plain", "every 1m").schema, None);
    }

    #[test]
    fn the_jobs_file_is_appended_to_and_a_block_cut_out_without_touching_the_rest() {
        let root = temp_root();
        let first = job("first", "every 1m");
        let mut second = job("second", "daily 08:00");
        second.deliver = Some("~/notes/brief.md".into());
        second.skills = vec!["release-check".into()];
        append_job(&root, &first).unwrap();
        append_job(&root, &second).unwrap();

        let text = std::fs::read_to_string(jobs_path(&root)).unwrap();
        assert!(text.contains("[[job]]"));
        assert!(text.contains("deliver = \"~/notes/brief.md\""));

        let jobs = load(&root).unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1].skills, ["release-check"]);
        assert_eq!(jobs[1].schedule, Schedule::Daily { hour: 8, minute: 0 });

        assert!(remove_job(&root, "first").unwrap());
        let jobs = load(&root).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "second");
        assert!(!remove_job(&root, "nope").unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn replacing_a_block_keeps_the_file_around_it() {
        let root = temp_root();
        append_job(&root, &job("one", "every 1m")).unwrap();
        append_job(&root, &job("two", "every 2m")).unwrap();
        let path = jobs_path(&root);
        let before = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{before}\n# keep me\n")).unwrap();

        let mut paused = job("one", "every 1m");
        paused.enabled = false;
        replace_job(&root, &paused).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"), "the comment survives");
        assert!(text.contains("enabled = false"), "the change landed");
        let jobs = load(&root).unwrap();
        assert!(!jobs[0].enabled);
        assert!(jobs[1].enabled);
        assert!(replace_job(&root, &job("ghost", "every 1m")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn two_jobs_cannot_share_a_name() {
        let root = temp_root();
        append_job(&root, &job("same", "every 1m")).unwrap();
        let err = append_job(&root, &job("same", "every 2m"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("already exists"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_job_with_an_empty_prompt_is_refused() {
        let root = temp_root();
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(
            jobs_path(&root),
            "[[job]]\nname = \"x\"\nschedule = \"every 1m\"\nprompt = \"  \"\n",
        )
        .unwrap();
        // A job that cannot run is refused, not invented — and since `#405` one such block is a
        // skipped job with a report rather than a failure for the whole file.
        let (jobs, problems) = load_reporting(&root).unwrap();
        assert!(jobs.is_empty(), "a job with nothing to say is not a job");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("empty prompt"), "{problems:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unknown_key_is_refused_rather_than_silently_ignored() {
        let root = temp_root();
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(
            jobs_path(&root),
            "[[job]]\nname = \"x\"\nschedule = \"every 1m\"\nprompt = \"p\"\nsechdule = \"every 2m\"\n",
        )
        .unwrap();
        assert!(load(&root).is_err(), "a typo in a key must not pass");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn state_round_trips_and_a_missing_file_is_empty_state() {
        let root = temp_root();
        assert!(load_state(&root).unwrap().jobs.is_empty());
        let mut state = State::default();
        state.jobs.insert(
            "tick".into(),
            JobState {
                last_started_ms: Some(5),
                last_finished_ms: Some(6),
                last_outcome: Some("ok".into()),
                runs: 1,
                ..Default::default()
            },
        );
        save_state(&root, &state).unwrap();
        let back = load_state(&root).unwrap();
        assert_eq!(back.get("tick").runs, 1);
        assert_eq!(back.get("tick").last_outcome.as_deref(), Some("ok"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#1934`: a `name` line was matched on `contains`, so an earlier job's
    /// `name = "other" # replaces "target"` read as the target's own line and `remove_job` /
    /// `replace_job` hit the wrong block. The value is compared now, not the line.
    #[test]
    fn a_comment_quoting_another_jobs_name_does_not_claim_its_block() {
        let root = temp_root();
        let path = jobs_path(&root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "[[job]]\nname = \"other\" # replaces \"target\"\nschedule = \"every 1m\"\n\
             prompt = \"say something\"\n\n\
             [[job]]\nname = \"target\"\nschedule = \"every 2m\"\nprompt = \"say something\"\n",
        )
        .unwrap();

        let mut renamed = job("target", "every 5m");
        renamed.prompt = "say something else".into();
        replace_job(&root, &renamed).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("name = \"other\" # replaces \"target\"") && after.contains("every 1m"),
            "the other job's block is untouched: {after}"
        );
        assert!(
            after.contains("every 5m") && !after.contains("every 2m"),
            "the target's block is the one replaced: {after}"
        );

        assert!(remove_job(&root, "target").unwrap());
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("name = \"other\"") && after.contains("every 1m"),
            "only the target's block went: {after}"
        );
    }

    /// `#771`: a deleted job's `state/cron.json` entry used to survive, so a job re-added under the
    /// same name inherited the old anchor and fired on the next tick that found it overdue, rather
    /// than at its first named moment.
    #[test]
    fn removing_a_job_forgets_the_anchor_it_had() {
        let root = temp_root();
        append_job(&root, &job("brief", "daily 07:30")).unwrap();
        let mut state = State::default();
        state.jobs.insert(
            "brief".into(),
            JobState {
                last_started_ms: Some(1_000),
                ..Default::default()
            },
        );
        save_state(&root, &state).unwrap();
        assert!(remove_job(&root, "brief").unwrap());
        assert!(
            !load_state(&root).unwrap().jobs.contains_key("brief"),
            "a removed job left its anchor behind for the next job of that name"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A prompt pasted with terminal colour codes carries ESC, form feed and DEL. TOML basic
    /// strings reject them, so the one job made `jobs.toml` unparseable and stopped every job.
    #[test]
    fn a_prompt_with_control_characters_leaves_the_job_file_loadable() {
        let root = temp_root();
        append_job(&root, &job("first", "every 1m")).unwrap();
        let mut dirty = job("dirty", "every 2m");
        dirty.prompt = "\u{1b}[31mred\u{1b}[0m\u{c}\u{0}\u{7f} and \"quoted\"\n".into();
        append_job(&root, &dirty).unwrap();

        let jobs = load(&root).expect("the file still parses");
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1].prompt, dirty.prompt, "the prompt survives the file");

        dirty.prompt = "\u{1}\u{1f}".into();
        replace_job(&root, &dirty).unwrap();
        assert_eq!(load(&root).unwrap()[1].prompt, dirty.prompt);
    }

    /// `#865`: a tick holds the whole state for the length of a run, and writing that copy back
    /// undid a `cron remove` that landed in the window. A write that touches one entry must leave
    /// every other entry as the file has it — including a job that is no longer there at all.
    #[test]
    fn a_tick_write_does_not_put_a_removed_job_back() {
        let root = temp_root();
        append_job(&root, &job("gone", "every 5m")).unwrap();
        append_job(&root, &job("stays", "every 5m")).unwrap();
        // What the tick loaded when it took the lock: both jobs, with their anchors.
        let mut seeded = State::default();
        seeded.jobs.insert(
            "gone".into(),
            JobState {
                last_started_ms: Some(1_000),
                ..Default::default()
            },
        );
        seeded.jobs.insert(
            "stays".into(),
            JobState {
                last_started_ms: Some(999),
                ..Default::default()
            },
        );
        save_state(&root, &seeded).unwrap();
        let stale = load_state(&root).unwrap();
        assert!(remove_job(&root, "gone").unwrap());

        // What the tick does for the job it is running, with the copy it loaded before the removal.
        let entry = JobState {
            last_started_ms: Some(5_000),
            runs: 1,
            ..Default::default()
        };
        put_job_state(&root, "stays", &entry).unwrap();

        let after = load_state(&root).unwrap();
        assert!(
            !after.jobs.contains_key("gone"),
            "the tick's write resurrected a removed job: {after:?}"
        );
        assert_eq!(
            after.get("stays"),
            entry,
            "the tick owns this job's entry, all of it"
        );
        // The stale copy is what used to be written; the merge is the reason it is not.
        assert!(stale.jobs.contains_key("gone"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A job removed while a tick held an older copy of the state gets its anchor written back.
    /// The next job of that name must not inherit it.
    #[test]
    fn a_new_job_does_not_inherit_a_stale_anchor_under_its_name() {
        let root = temp_root();
        let mut state = State::default();
        state.jobs.insert(
            "brief".into(),
            JobState {
                last_started_ms: Some(1_000),
                runs: 7,
                ..Default::default()
            },
        );
        save_state(&root, &state).unwrap();
        append_job(&root, &job("brief", "daily 07:30")).unwrap();
        assert!(
            !load_state(&root).unwrap().jobs.contains_key("brief"),
            "the new job was measured from a run that belonged to another"
        );
    }

    /// `#771`: retiming a job from an interval to a named moment kept the interval's anchor, so a
    /// job moved to `daily 07:30` after noon was due at once; an entry with no anchor at all (an
    /// `every` job that never ran) could never fire as a calendar job at all.
    #[test]
    fn a_job_retimed_to_a_named_moment_is_anchored_at_the_edit() {
        let root = temp_root();
        append_job(&root, &job("brief", "every 30m")).unwrap();
        let now = crate::session::now_ms() as i64;
        let mut state = State::default();
        state.jobs.insert(
            "brief".into(),
            JobState {
                last_started_ms: Some(now - 10 * 24 * 3600 * 1000),
                ..Default::default()
            },
        );
        save_state(&root, &state).unwrap();
        replace_job(&root, &job("brief", "daily 07:30")).unwrap();
        let mut after = load_state(&root).unwrap();
        let anchor = after
            .get("brief")
            .last_started_ms
            .expect("a calendar job needs an anchor");
        assert!(
            anchor >= now - 5_000,
            "the anchor must be the edit, not the interval's last run: {anchor} vs {now}"
        );
        let jobs = load(&root).unwrap();
        assert!(
            due(&jobs, &mut after, now).is_empty(),
            "a job retimed to 07:30 at noon is not due now"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#2361`: retiming *inside* the calendar is a retime too. A `daily` job moved from 07:30 to
    /// 09:45 kept the start of its old moment, so the new one read as already overdue and the job
    /// fired on the next tick.
    #[test]
    fn a_daily_job_retimed_to_another_clock_time_is_anchored_at_the_edit() {
        let root = temp_root();
        append_job(&root, &job("brief", "daily 07:30")).unwrap();
        let now = crate::session::now_ms() as i64;
        let mut state = State::default();
        state.jobs.insert(
            "brief".into(),
            JobState {
                last_started_ms: Some(now - 3 * 3600 * 1000),
                ..Default::default()
            },
        );
        save_state(&root, &state).unwrap();
        replace_job(&root, &job("brief", "daily 09:45")).unwrap();
        let mut after = load_state(&root).unwrap();
        let anchor = after
            .get("brief")
            .last_started_ms
            .expect("a calendar job needs an anchor");
        assert!(
            anchor >= now - 5_000,
            "the anchor must be the edit, not the old clock time: {anchor} vs {now}"
        );
        let jobs = load(&root).unwrap();
        assert!(
            due(&jobs, &mut after, now).is_empty(),
            "a job retimed to a later clock time is not due on the next tick"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#2361`: a `once` job re-armed to a new moment kept the start it had run at, so a moment at
    /// or before that start never fired — `due` asks `last < at_ms`, and the stale start was later
    /// than the moment itself.
    #[test]
    fn a_once_job_rearmed_to_a_new_moment_fires_at_it() {
        let root = temp_root();
        let now = crate::session::now_ms() as i64;
        let first = now + 60_000;
        append_job(
            &root,
            &job("ping", &Schedule::Once { at_ms: first }.describe()),
        )
        .unwrap();
        let mut state = State::default();
        state.jobs.insert(
            "ping".into(),
            JobState {
                // A run recorded later than the moment the job is moved to, which is what a job
                // that ran late (or a clock that moved) leaves behind.
                last_started_ms: Some(first + 3_600_000),
                ..Default::default()
            },
        );
        save_state(&root, &state).unwrap();
        let rearmed = Schedule::Once {
            at_ms: now + 10 * 60 * 1000,
        };
        replace_job(&root, &job("ping", &rearmed.describe())).unwrap();

        let mut after = load_state(&root).unwrap();
        assert_eq!(
            after.get("ping").last_started_ms,
            None,
            "a once job is anchored by its own moment, not by the run it replaced"
        );
        let jobs = load(&root).unwrap();
        let at_ms = match jobs.iter().find(|j| j.name == "ping").unwrap().schedule {
            Schedule::Once { at_ms } => at_ms,
            other => panic!("expected `once`, got `{}`", other.describe()),
        };
        assert!(
            due(&jobs, &mut after, at_ms - 1_000).is_empty(),
            "a once job does not fire before its moment"
        );
        assert!(
            due(&jobs, &mut after, at_ms)
                .iter()
                .any(|j| j.name == "ping"),
            "the re-armed job fires at its new moment"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#405`: one malformed block used to be an `Err` for the whole file, so a typo in a job
    /// nobody was looking at stopped every other job — and the only trace was a failed systemd
    /// unit. A bad block is skipped, named, and the rest still run. The schedule error has to carry
    /// the job's own name: `unrecognised schedule "evry 5m"` in a file of twelve blocks is a hunt.
    #[test]
    fn a_broken_job_is_skipped_and_named_instead_of_stopping_every_job() {
        let root = temp_root();
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(
            jobs_path(&root),
            "[[job]]\nname = \"good\"\nschedule = \"every 1h\"\nprompt = \"say something\"\n\n\
             [[job]]\nname = \"typo\"\nschedule = \"evry 5m\"\nprompt = \"never mind\"\n",
        )
        .unwrap();

        let (jobs, problems) = load_reporting(&root).unwrap();
        assert_eq!(jobs.len(), 1, "the good job still loads: {problems:?}");
        assert_eq!(jobs[0].name, "good");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("typo"),
            "the problem names the job, not just the schedule: {problems:?}"
        );
        assert!(
            problems[0].contains("evry 5m"),
            "and quotes what it could not parse: {problems:?}"
        );
        // The plain reader is the same list, without the report.
        assert_eq!(load(&root).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#406`: `every <N>d` multiplied without checking, and a release build has no overflow
    /// checks — `every 144115188075855873d` wrapped to exactly 86 400 seconds and passed as
    /// `every 1d`, i.e. a schedule somebody wrote as "never" silently ran daily.
    #[test]
    fn an_interval_too_large_to_count_is_refused_not_wrapped() {
        assert!(
            Schedule::parse("every 144115188075855873d").is_err(),
            "an interval that wraps is refused"
        );
        assert!(Schedule::parse("every 99999999999999999999d").is_err());
        assert_eq!(
            Schedule::parse("every 2h").unwrap(),
            Schedule::Every(7_200),
            "an ordinary interval still parses"
        );
        // And the arithmetic that would have wrapped is saturating, so a `next_due` on an
        // interval nobody can represent reports the end of time rather than a moment in the past.
        let unrepresentable = Schedule::Every(i64::MAX as u64 / 1000 + 1);
        assert_eq!(unrepresentable.next_due(0), i64::MAX);
        assert_eq!(
            Schedule::Every(3_600).next_due(0),
            3_600_000,
            "and is exact for a real one"
        );
    }

    /// `#407`: staleness is the lock file's mtime, which was written once and never refreshed, so
    /// a tick that legitimately ran past the stale mark was taken for an abandoned one. The next
    /// minute's tick then started with its own list and ran the jobs the first had not reached —
    /// and when the first finished, its `Drop` deleted the *second* tick's file.
    #[test]
    fn a_long_tick_stays_alive_and_a_tick_that_lost_the_lock_does_not_delete_it() {
        let root = temp_root();
        let now = crate::session::now_ms() as i64;
        let mut tick = lock(&root, now).unwrap().expect("first tick takes it");
        let path = tick.path().to_path_buf();

        // Proof of life keeps it fresh: the file's mtime moves and the content is still ours.
        assert!(tick.touch(now + 60_000), "a live tick can say so");
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).unwrap();
        let fresh = std::time::SystemTime::now()
            .duration_since(modified)
            .expect("the file is not from the future");
        assert!(
            fresh.as_secs() < 60,
            "touching refreshes the mtime, which is what staleness reads"
        );

        // Another tick takes the lock over. Ours is now a stale view of a file it does not own:
        // it cannot touch it, and its `Drop` must leave the new holder's file alone.
        std::fs::write(&path, "999999999999\n").unwrap();
        assert!(!tick.touch(now + 120_000), "a taken-over tick stops");
        drop(tick);
        assert!(
            path.exists(),
            "the new holder's lock survives the old tick's Drop"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `#566`: taking a stale lock over was a check-then-act — read the age, decide, then write
    /// the file. Two ticks at the same instant both saw an old file and both held it, and because
    /// their stamps were the same string, neither `Drop` could tell it was deleting the other's
    /// lock. The kernel holds it now, so a holder is displaced only by ending.
    #[test]
    fn a_lock_that_looks_old_is_still_held_by_the_tick_that_wrote_it() {
        let root = temp_root();
        let now = crate::session::now_ms() as i64;
        let held = lock(&root, now).unwrap().expect("first tick takes it");
        let path = root.join("state").join("cron.lock");

        // A live holder that has not reached a job boundary: its file ages past the stale mark
        // without a `touch`.
        let old =
            std::time::SystemTime::now() - std::time::Duration::from_millis(STALE_LOCK_MS + 5_000);
        filetime_set(&path, old);

        assert!(
            lock(&root, now).unwrap().is_none(),
            "a second tick took the lock from a holder that is still running"
        );
        drop(held);
        assert!(
            lock(&root, now).unwrap().is_some(),
            "and it is free the moment that holder ends"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The lock is only worth holding on the inode the path still names. A tick that opened the
    /// file before the holder unlinked it locked a file no later opener would find. The window
    /// between `open` and `flock` cannot be hit from a test, so this pins the check that closes it.
    #[cfg(unix)]
    #[test]
    fn a_lock_on_an_unlinked_file_is_not_the_file_at_the_path() {
        let root = temp_root();
        let path = root.join("cron.lock");
        let open = |p: &Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(p)
                .unwrap()
        };
        let file = open(&path);
        assert!(is_the_file_at(&file, &path));
        std::fs::remove_file(&path).unwrap();
        assert!(!is_the_file_at(&file, &path), "a missing path");
        let _fresh = open(&path);
        assert!(
            !is_the_file_at(&file, &path),
            "a different file at the path"
        );
    }

    #[test]
    fn a_second_tick_does_not_take_the_lock_and_an_abandoned_one_does() {
        let root = temp_root();
        let now = crate::session::now_ms() as i64;
        let held = lock(&root, now).unwrap().expect("first tick takes it");
        assert!(lock(&root, now).unwrap().is_none(), "second tick waits");
        drop(held);
        assert!(
            lock(&root, now).unwrap().is_some(),
            "the lock is released when the tick ends"
        );

        // Pretend the process died holding it: age the file past the stale mark.
        let path = root.join("state").join("cron.lock");
        drop(std::fs::File::create(&path).unwrap());
        let old =
            std::time::SystemTime::now() - std::time::Duration::from_millis(STALE_LOCK_MS + 5_000);
        filetime_set(&path, old);
        let taken = lock(&root, now)
            .unwrap()
            .expect("a stale lock is taken over");
        assert!(taken.took_over_stale);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn filetime_set(path: &Path, when: std::time::SystemTime) {
        // No dependency for this: `utimensat` through libc, unix only. Elsewhere the test is a
        // no-op and the stale-lock path is covered by the branch above.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            let times = [
                libc::timespec {
                    tv_sec: when
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0),
                    tv_nsec: 0,
                },
                libc::timespec {
                    tv_sec: when
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0),
                    tv_nsec: 0,
                },
            ];
            // SAFETY: a valid C string and an array of exactly two timespecs, as the call
            // requires.
            unsafe {
                libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0);
            }
        }
        #[cfg(not(unix))]
        let _ = (path, when);
    }

    #[test]
    fn runs_are_written_newest_first() {
        let root = temp_root();
        for ms in [1, 2, 3] {
            write_run(&root, "tick", ms, "hello").unwrap();
        }
        let runs = recent_runs(&root, "tick", 10);
        assert_eq!(runs.len(), 3);
        assert!(runs[0].to_string_lossy().contains("3.md"), "newest first");
        assert_eq!(recent_runs(&root, "nothing", 10).len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_job_name_becomes_a_directory_so_it_is_held_to_an_alphabet() {
        for bad in ["..", "a/b", "with space", ""] {
            assert!(validate_job_name(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(validate_job_name("nightly-backup_2").is_ok());
    }

    #[test]
    fn a_view_carries_the_next_fire_and_what_last_ran() {
        let root = temp_root();
        let job = job("brief", "every 30m");
        append_job(&root, &job).unwrap();
        let now = 1_700_000_000_000_i64;

        let fresh = views(&root, now).unwrap();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].schedule, "every 30m");
        // Never run and an interval: due immediately, which is what `due` says too.
        assert_eq!(fresh[0].next_ms, Some(now));
        assert_eq!(fresh[0].last_outcome, None);
        assert_eq!(fresh[0].runs, 0);

        let mut state = load_state(&root).unwrap();
        let entry = state.jobs.entry("brief".into()).or_default();
        entry.last_started_ms = Some(now);
        entry.last_finished_ms = Some(now + 1000);
        entry.last_outcome = Some("ok".into());
        entry.runs = 3;
        save_state(&root, &state).unwrap();

        let after = views(&root, now + 1000).unwrap();
        assert_eq!(after[0].runs, 3);
        assert_eq!(after[0].last_outcome.as_deref(), Some("ok"));
        assert_eq!(after[0].next_ms, Some(now + 30 * 60 * 1000));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_schedule_a_job_is_shown_with_is_the_one_an_editor_can_submit_back() {
        for text in [
            "every 30m",
            "every 2h",
            "hourly",
            "daily 07:30",
            "weekly mon 09:00",
        ] {
            let draft = Draft {
                name: "brief".into(),
                schedule: text.into(),
                prompt: "p".into(),
                ..Default::default()
            };
            let job = draft.to_job().unwrap();
            // What the view shows is what comes back to `to_job` as the same schedule.
            let shown = Draft::from_job(&job);
            assert_eq!(shown.schedule, job.schedule.describe());
            let again = shown.to_job().unwrap();
            assert_eq!(again.schedule, job.schedule, "{text} did not round-trip");
        }
        // And the one that means an hour twice says so once: `hourly` is `every 1h`.
        let hourly = Schedule::parse("hourly").unwrap();
        assert_eq!(hourly.describe(), "every 1h");
    }

    #[test]
    fn a_draft_refuses_a_job_nothing_could_run() {
        let base = Draft {
            name: "brief".into(),
            schedule: "hourly".into(),
            prompt: "p".into(),
            ..Default::default()
        };
        assert!(base.to_job().is_ok());

        let empty_prompt = Draft {
            prompt: "  \n ".into(),
            ..base.clone()
        };
        assert!(empty_prompt
            .to_job()
            .unwrap_err()
            .to_string()
            .contains("prompt"));

        let bad_schedule = Draft {
            schedule: "every tuesday".into(),
            ..base.clone()
        };
        assert_eq!(
            bad_schedule.to_job().unwrap_err().to_string(),
            Schedule::parse("every tuesday").unwrap_err().to_string(),
            "the parser's own sentence, not a paraphrase"
        );

        let bad_name = Draft {
            name: "a/b".into(),
            ..base.clone()
        };
        assert!(bad_name.to_job().is_err());

        let missing_dir = Draft {
            workdir: Some("/nonexistent/eclipse-cron-test".into()),
            ..base
        };
        let why = missing_dir.to_job().unwrap_err().to_string();
        assert!(why.contains("not a directory"), "{why}");
    }

    /// `#1367`: the doc has always said `~/x` and `$HOME/x`, and only the first expanded. A `workdir`
    /// of `$HOME/project` is the directory `~/project` is, and `to_job` rejected it as "not a
    /// directory" because it checked the literal string.
    #[test]
    fn a_workdir_written_with_dollar_home_is_the_directory_it_names() {
        let home = crate::config::process_env("HOME").expect("the test host has a HOME");
        let home = PathBuf::from(home);
        assert_eq!(expand_tilde("~/project"), home.join("project"));
        assert_eq!(expand_tilde("$HOME/project"), home.join("project"));
        assert_eq!(expand_tilde("~"), home, "a bare tilde is the home itself");
        assert_eq!(expand_tilde("$HOME"), home);
        // Not a home: a name that merely starts with the same letters is left as it was typed.
        assert_eq!(expand_tilde("$HOMEDIR/x"), PathBuf::from("$HOMEDIR/x"));
        assert_eq!(expand_tilde("~user/x"), PathBuf::from("~user/x"));
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));

        // The check a submitted draft runs takes the same view of it.
        let draft = Draft {
            name: "brief".into(),
            schedule: "hourly".into(),
            prompt: "p".into(),
            workdir: Some("$HOME".into()),
            ..Default::default()
        };
        let job = draft.to_job().expect("the home is a directory");
        assert_eq!(
            job.workdir.as_deref(),
            Some("$HOME"),
            "the job keeps what was typed; only the check expands it"
        );
    }

    #[test]
    fn a_draft_keeps_being_enabled_unless_it_says_otherwise() {
        // A create that says nothing about `enabled` gets a job that fires: the default belongs in
        // the shared struct, not in whichever front end remembered to set it.
        let draft: Draft = serde_json::from_value(serde_json::json!({
            "name": "brief",
            "schedule": "hourly",
            "prompt": "p",
        }))
        .unwrap();
        assert!(draft.enabled);
        assert!(draft.to_job().unwrap().enabled);
    }

    #[test]
    fn a_run_reads_back_with_its_answer_and_how_much_more_there_is() {
        let root = temp_root();
        let header = "# brief — 2026-11-30 07:30\n\nschedule every 30m\n\n---\n\n";
        write_run(
            &root,
            "brief",
            1_700_000_000_000,
            &format!("{header}it ran\n"),
        )
        .unwrap();

        let long = format!("{header}{}", "x".repeat(RUN_TEXT_CAP + 500));
        write_run(&root, "brief", 1_700_000_100_000, &long).unwrap();

        let runs = runs(&root, "brief", 5);
        assert_eq!(runs.len(), 2);
        // Newest first, and the answer is the first line after the tick's header.
        assert_eq!(runs[0].at_ms, 1_700_000_100_000);
        assert_eq!(
            runs[0].answer.chars().count(),
            ANSWER_CAP + 1,
            "the answer is the first line, cut at the cap and marked"
        );
        assert!(runs[0].answer.ends_with('…'), "{}", runs[0].answer);
        assert!(runs[0].answer.starts_with("xxx"));
        assert!(runs[0].truncated, "a capped text must say it is capped");
        assert_eq!(runs[0].chars, long.chars().count());
        assert_eq!(runs[0].text.chars().count(), RUN_TEXT_CAP);

        assert_eq!(runs[1].answer, "it ran");
        assert!(!runs[1].truncated);
        assert_eq!(runs[1].at, iso_local(1_700_000_000_000));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_job_switched_off_leaves_its_prompt_and_schedule_where_they_were() {
        let root = temp_root();
        append_job(&root, &job("brief", "every 30m")).unwrap();
        let off = set_enabled(&root, "brief", false)
            .unwrap()
            .expect("the job");
        assert!(!off.enabled);

        let on_disk = load(&root).unwrap();
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].prompt, "say something");
        assert_eq!(on_disk[0].schedule, Schedule::parse("every 30m").unwrap());
        assert!(!on_disk[0].enabled);
        // A disabled job is not due and has no next fire, which is what the pane shows.
        assert!(due(&on_disk, &mut State::default(), 1_700_000_000_000).is_empty());
        assert_eq!(
            next_due_for(&on_disk[0], &State::default(), 1_700_000_000_000),
            None
        );

        assert!(set_enabled(&root, "nothing", false).unwrap().is_none());
        assert!(set_enabled(&root, "brief", true).unwrap().unwrap().enabled);
        let _ = std::fs::remove_dir_all(&root);
    }
    /// `#1299`: `monitor = []` used to load as a gate that could only fail, so every tick said
    /// "an empty monitor command" and read as a broken scheduler rather than a job written wrong.
    #[test]
    fn a_monitor_that_names_nothing_is_refused_at_load_and_at_add() {
        let text = "[[job]]\nname = \"m\"\nschedule = \"every 1h\"\nprompt = \"p\"\nmonitor = []\n";
        let file: RawFile = toml::from_str(text).unwrap();
        let err = build_job(file.jobs.into_iter().next().unwrap(), &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty `monitor`"), "{err}");

        let draft = Draft {
            name: "m".into(),
            schedule: "every 1h".into(),
            prompt: "p".into(),
            monitor: Some(Monitor::Script(Vec::new())),
            ..Default::default()
        };
        let err = draft.to_job().unwrap_err().to_string();
        assert!(
            err.contains("a `monitor` needs a URL or a command"),
            "{err}"
        );
    }
    /// `#1290`: `add` copied `context_from` through and the reference rule ran only on load, so the
    /// write produced a file whose every later load failed — and the only way out was editing
    /// `jobs.toml` by hand while the tick and the dashboard were both broken.
    #[test]
    fn a_context_reference_that_names_nothing_is_refused_before_it_is_written() {
        let root = temp_root();
        std::fs::create_dir_all(&root).unwrap();
        append_job(&root, &job("digest", "every 1h")).unwrap();

        let draft = Draft {
            name: "brief".into(),
            schedule: "every 2h".into(),
            prompt: "summarise".into(),
            context_from: vec!["digest".into()],
            ..Default::default()
        };
        // A valid upstream job still writes and loads.
        let ok = draft.to_job_in(&root).unwrap();
        append_job(&root, &ok).unwrap();
        assert_eq!(load(&root).unwrap().len(), 2);
        let written = std::fs::read_to_string(jobs_path(&root)).unwrap();
        assert!(written.contains("context_from = [\"digest\"]"), "{written}");

        // A missing name is named, and nothing is written.
        let missing = Draft {
            name: "other".into(),
            context_from: vec!["nope".into()],
            ..draft.clone()
        };
        let err = missing.to_job_in(&root).unwrap_err().to_string();
        assert!(err.contains("`nope`"), "{err}");
        assert!(err.contains("no job above it has that name"), "{err}");
        assert_eq!(
            std::fs::read_to_string(jobs_path(&root)).unwrap(),
            written,
            "a refused add touched the file"
        );

        // A job that names itself is the same mistake as `continuity = true`.
        let itself = Draft {
            name: "brief".into(),
            context_from: vec!["brief".into()],
            ..draft.clone()
        };
        assert!(itself.to_job_in(&root).is_err());

        // The page builds a `Draft` with no root and calls the shape check only: the write still
        // refuses, because `append_job` is the last gate before the file.
        let bypass = Draft {
            name: "page".into(),
            context_from: vec!["ghost".into()],
            ..draft
        };
        let shaped = bypass.to_job().expect("shape-only passes");
        let err = append_job(&root, &shaped).unwrap_err().to_string();
        assert!(err.contains("`ghost`"), "{err}");
        assert_eq!(load(&root).unwrap().len(), 2);
    }
    /// `#1291`: the reading used to be cropped to 256 KiB before it was hashed, so a change past
    /// that crop produced the same fingerprint and the job was recorded `skipped, unchanged` for
    /// ever. The fingerprint has to cover the body as it arrived.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_reading_that_moves_past_the_old_crop_moves_the_fingerprint() {
        let root = temp_root();
        let path = root.join("feed.txt");
        let mut body = "x".repeat(300 * 1024);
        body.push_str("tail-one");
        std::fs::write(&path, &body).unwrap();
        let monitor = Monitor::Script(vec!["/bin/cat".to_string(), path.display().to_string()]);

        let first = monitor_text(&monitor, &root).await.unwrap();
        assert_eq!(
            first.len(),
            body.len(),
            "the reading is the body as it arrived"
        );

        let mut changed = body.clone();
        changed.pop();
        changed.push('2');
        std::fs::write(&path, &changed).unwrap();
        let second = monitor_text(&monitor, &root).await.unwrap();
        assert_eq!(
            first[..256 * 1024],
            second[..256 * 1024],
            "the change is past the old 256 KiB crop"
        );
        assert_ne!(
            fingerprint(&first),
            fingerprint(&second),
            "a change at 300 KiB must start a run"
        );
    }

    /// `#2395`: a monitor is a URL a job block names, and `cronjob_manage` is an `ask` tool, so
    /// the target was reachable by a model writing a job. It is vetted like a `fetch` target now:
    /// an IP literal is refused before a connection is made.
    #[tokio::test]
    async fn a_monitor_url_that_names_an_internal_address_is_refused() {
        let root = temp_root();
        let monitor = Monitor::Url("http://127.0.0.1:9/status".to_string());
        let err = monitor_text(&monitor, &root).await.unwrap_err().to_string();
        assert!(err.contains("blocked"), "{err}");
        assert!(err.contains("127.0.0.1"), "{err}");

        let localhost = Monitor::Url("http://localhost:9/status".to_string());
        let err = monitor_text(&localhost, &root)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("localhost"), "{err}");
    }

    /// `#2395`: the endpoint or command chooses how many bytes arrive, and the reading is held
    /// whole to be fingerprinted — so a reading past the cap is a failure the note carries, not a
    /// body that grows until the tick dies.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_reading_past_the_cap_is_an_error_rather_than_a_body() {
        let root = temp_root();
        let path = root.join("big.txt");
        std::fs::write(&path, "x".repeat(64)).unwrap();
        let monitor = Monitor::Script(vec!["/bin/cat".to_string(), path.display().to_string()]);

        // Under the cap it is the body as it arrived.
        let exact = monitor_text_capped(&monitor, &root, 64).await.unwrap();
        assert_eq!(exact.len(), 64);

        let err = monitor_text_capped(&monitor, &root, 63)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("63 bytes"), "{err}");
        assert!(err.contains("/bin/cat"), "{err}");
    }

    /// `#2852`: `Monitor::Script` capped `stdout` at `cap` (`#2395`) and left `stderr` a plain
    /// `read_to_end` — so a command flooding stderr inside the 20 s window grew the tick's memory
    /// with no ceiling. The pipe still has to be drained or the child blocks on a full one, so the
    /// fix keeps the first `cap` bytes for the failure sentence and discards the rest. The error
    /// sentence is the observable: it carries `err`, and it must stay small.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_that_floods_stderr_is_bounded_to_the_cap_in_the_failure_sentence() {
        let root = temp_root();
        // 200 KiB to stderr, then a non-zero exit so the sentence carries what was kept.
        let monitor = Monitor::Script(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "yes EEEEEEEEEEEE | head -c 204800 >&2; exit 3".to_string(),
        ]);
        let err = monitor_text_capped(&monitor, &root, 1024)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("exited") || err.contains("exited 3"),
            "the failure is the exit status: {err}"
        );
        assert!(
            err.len() < 4_000,
            "the failure sentence kept the whole 200 KiB of stderr: {} bytes",
            err.len()
        );
        assert!(
            err.len() > 100,
            "and some of the stderr was kept for the sentence: {} bytes",
            err.len()
        );

        // The other side: a command that floods stderr and *succeeds* still returns its stdout, so
        // the drain did not stall the child on a full pipe.
        let ok = Monitor::Script(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "yes EEEEEEEEEEEE | head -c 204800 >&2; printf fine".to_string(),
        ]);
        let text = monitor_text_capped(&ok, &root, 1024).await.unwrap();
        assert_eq!(
            text, "fine",
            "the child was not blocked on a full stderr pipe"
        );
    }
}
