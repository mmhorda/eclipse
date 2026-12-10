//! Background tasks: a run that outlives the prompt (#225).
//!
//! `/bg <prompt>` starts the same run `eclipse run` would — same workspace, same config, same
//! profile, same tool policy — in a detached process with its own session id, and returns to the
//! composer at once. Two verbs read one registry: `/tasks` lists it, and `eclipse doctor` looks at
//! it for entries whose process is gone.
//!
//! **The registry is one directory**: `<state>/tasks/`, one `<session>.json` per task, written by
//! the parent when it spawns (state `starting`, with the child's pid) and by the child at start and
//! after each turn. Beside it sits `<session>.log` — the child's own stdout and stderr, which is
//! where a failure explains itself without the registry having to guess.
//!
//! **The state is read through the pid, not trusted from the file.** A process that was killed
//! writes no final line, so a file that says `running` beside a pid that is gone is `died`: the
//! honest answer, and the one that stops a stale entry from claiming to be alive all day. The pid
//! is paired with the kernel's start time for that process so a recycled pid cannot make an old
//! entry look alive again.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::runtime::AgentEvent;
use crate::session::{ago_words, now_ms, validate_id};

/// The directory, under the state directory, that holds the registry.
pub const DIR: &str = "tasks";

/// The word that starts a background run.
pub const BG: &str = "/bg";

/// The word that lists them.
pub const TASKS: &str = "/tasks";

/// How much of a prompt a row carries. The whole prompt is in the file and in the session; a list
/// is for telling two rows apart, not for reading a paragraph.
const PROMPT_CHARS: usize = 60;

/// Where a task is.
///
/// `Starting` and `Running` are the two that are only true while a process is alive; everything
/// else is what the child wrote on its way out, and stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Spawned, and the child has not written its first line yet.
    Starting,
    /// The child is working.
    Running,
    /// The turn finished.
    Done,
    /// The run stopped with an error, or its process ended without saying why.
    Failed,
    /// Stopped on purpose — a signal, or a `Ctrl-C` in a terminal the person still had.
    Stopped,
    /// The run parked on an approval nobody was there to answer.
    Waiting,
    /// The file says it is running and the process is gone. Never written: always derived.
    Died,
}

impl State {
    /// The word the list and `/tasks` print.
    pub fn word(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Running => "running",
            State::Done => "done",
            State::Failed => "failed",
            State::Stopped => "stopped",
            State::Waiting => "waiting",
            State::Died => "died",
        }
    }

    /// Whether the state is true only while a process is alive.
    ///
    /// This is the whole of the pid rule: a task in one of these two states has to have a live
    /// process behind it, and one that does not is [`State::Died`].
    pub fn alive_only(self) -> bool {
        matches!(self, State::Starting | State::Running)
    }
}

/// One background run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// The task is identified by the session it runs in: one run, one transcript, and
    /// `eclipse --plain -s <id>` opens it without a second id to remember.
    pub session: String,
    /// The process doing the work. Read through, never trusted: see [`Task::state_now`].
    pub pid: u32,
    /// The kernel's start time for that pid, in clock ticks since boot. With the pid this is
    /// what makes "the same process" a question with an answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_since: Option<u64>,
    /// When the task was spawned.
    pub started_ms: u64,
    /// The last write: when it started, what it last did, or how it ended.
    pub updated_ms: u64,
    /// The question it was given, cut to something a row can hold.
    pub prompt: String,
    pub state: State,
    /// The last thing it did, in one line: `tool shell`, `replied`, `turn 3 · 4.1K tok`.
    pub last: String,
    /// Why it ended, when ending needs a reason.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

impl Task {
    /// The entry the parent writes the moment the child is spawned.
    ///
    /// Written by the parent, not the child, so `/tasks` straight after `/bg` already has a row:
    /// a run that is invisible for its first hundred milliseconds is a run someone will ask
    /// twice about.
    pub fn spawned(session: &str, pid: u32, prompt: &str) -> Task {
        let now = now_ms();
        Task {
            session: session.to_string(),
            pid,
            pid_since: pid_since(pid),
            started_ms: now,
            updated_ms: now,
            prompt: clip_words(prompt, PROMPT_CHARS),
            state: State::Starting,
            last: "starting".to_string(),
            detail: String::new(),
        }
    }

    /// The entry the child writes for itself once it is running.
    pub fn begun(session: &str, prompt: &str) -> Task {
        let mut task = Task::spawned(session, std::process::id(), prompt);
        task.state = State::Running;
        task.last = "thinking".to_string();
        task
    }

    /// The state this entry is honestly in *now*.
    ///
    /// A stored `running` whose process is gone is [`State::Died`]. Everything else is what the
    /// child wrote, because a finished task has no process left to ask.
    pub fn state_now(&self) -> State {
        if self.state.alive_only() && !pid_live(self.pid, self.pid_since) {
            return State::Died;
        }
        self.state
    }

    /// `running · 2m ago`, or `died · 6h ago` — the two words a row is read for.
    pub fn headline(&self) -> String {
        format!(
            "{} · {}",
            self.state_now().word(),
            ago_words(self.updated_ms)
        )
    }

    /// Whether this entry is finished in any sense, including died.
    pub fn settled(&self) -> bool {
        !self.state_now().alive_only()
    }

    /// A died entry: its process is gone and no final line was written.
    pub fn died(&self) -> bool {
        self.state_now() == State::Died
    }
}

/// How much of a failure's text a task keeps.
const MAX_DETAIL_CHARS: usize = 300;

/// Cut `text` to `max` characters on a word boundary, with an ellipsis: a row, not a paragraph.
fn clip_words(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max).collect();
    if let Some(at) = out.rfind(' ') {
        out.truncate(at);
    }
    out.push('…');
    out
}

/// `/proc/<pid>/stat`, as (the process state, the kernel's start time in clock ticks since boot).
///
/// The comm field can hold spaces and parentheses, so the split starts after the *last* `)`.
/// Field 3 is the state and field 22 is the start time, which is index 0 and 19 after that split.
#[cfg(target_os = "linux")]
fn proc_stat(pid: u32) -> Option<(char, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let since = fields.nth(18)?.parse().ok()?;
    Some((state, since))
}

/// The kernel's start time for `pid`. `None` when there is no `/proc` to read, or the process is
/// already gone.
#[cfg(target_os = "linux")]
fn pid_since(pid: u32) -> Option<u64> {
    proc_stat(pid).map(|(_, since)| since)
}

#[cfg(not(target_os = "linux"))]
fn pid_since(_pid: u32) -> Option<u64> {
    None
}

/// Whether the process has exited but not been reaped yet. A zombie still answers `kill(pid, 0)`
/// and is not running, so a task whose process is a zombie is `died`, not `running`.
#[cfg(target_os = "linux")]
fn uncollected(pid: u32) -> bool {
    matches!(proc_stat(pid), Some(('Z', _)))
}

#[cfg(not(target_os = "linux"))]
fn uncollected(_pid: u32) -> bool {
    false
}

/// Whether `pid` is that same process, still running.
///
/// A signal of 0 sends nothing and only tests for the process. `EPERM` means it exists and belongs
/// to somebody else, which is still alive. When both start times are known they have to agree: a
/// recycled pid with a different start time is a different process, and an entry that says
/// `running` about it would be the stale claim this whole module is written to avoid.
#[cfg(unix)]
fn pid_live(pid: u32, since: Option<u64>) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: signal 0 is a permission and existence probe; it delivers nothing.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        let err = std::io::Error::last_os_error().raw_os_error();
        if err != Some(libc::EPERM) {
            return false;
        }
    }
    if uncollected(pid) {
        return false;
    }
    match (since, pid_since(pid)) {
        (Some(wanted), Some(found)) => wanted == found,
        _ => true,
    }
}

#[cfg(not(unix))]
fn pid_live(pid: u32, _since: Option<u64>) -> bool {
    // There is no portable probe here, and pretending a process is gone is worse than a row that
    // waits for `/tasks` to say `died`: the file the child writes on the way out is the fallback.
    pid != 0
}

/// One row of the task list, as every surface draws it (`#713`).
///
/// Built by [`Registry::rows`] and by nothing else: the interface's panel, the REPL's table and the
/// dashboard's table are three renderings of this value, so they cannot disagree about the state
/// word, the age or the last line of the same entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    pub session: String,
    /// `starting`, `running`, `done`, `failed`, `stopped`, `waiting`, or the derived `died`.
    pub state: &'static str,
    /// True only while a process is behind the row.
    pub alive: bool,
    /// The process doing the work: the handle `stop` signals while the row is alive.
    pub pid: u32,
    /// `2m`, `6h` — the column, with the " ago" taken off.
    pub age: String,
    /// The last thing it did, with `detail` folded in when there is one.
    pub last: String,
    /// The question it was given, cut to something a row can hold.
    pub prompt: String,
    /// Why it ended, when ending needs a reason.
    pub detail: String,
}

/// What asking a task to stop did (`#713`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped {
    /// `SIGTERM` went to a live process. The row still reads what the child last wrote: it says
    /// `stopped` once the child has written that, not when the button was clicked.
    Signalled { pid: u32 },
    /// There was no process left to signal.
    AlreadySettled,
    /// No such task.
    Unknown,
    /// The kernel refused the signal, with its reason.
    Refused(String),
}

/// The registry: one directory, one file per task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registry {
    dir: PathBuf,
}

/// Distinguishes the scratch names one process's `write_new` calls hand to each other.
static NEW_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Registry {
    /// `state_dir` is the state directory itself (`~/.eclipse/state`), not the `tasks/` inside it:
    /// the caller already knows where its state lives, and this module owns the subdirectory name.
    pub fn new(state_dir: impl AsRef<Path>) -> Registry {
        Registry {
            dir: state_dir.as_ref().join(DIR),
        }
    }

    /// A registry that has never written anything, for a surface that must not care where the
    /// state directory is (`/tasks` before the first `/bg`).
    pub fn none() -> Registry {
        Registry {
            dir: PathBuf::new(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `<id>.json`.
    pub fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// `<id>.log`: what the child printed. Kept beside the entry because a failure that only ever
    /// existed on a terminal that is gone is a failure nobody can read.
    pub fn log_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.log"))
    }

    /// Whether anything has ever been registered. `/tasks` says one line and stops when not.
    pub fn is_empty(&self) -> bool {
        self.list().is_empty()
    }

    /// Write an entry. Atomic (a sibling `.tmp` then a rename), because `/tasks` may be reading
    /// while a child is writing and half a JSON document is not a state.
    pub fn write(&self, task: &Task) -> std::io::Result<()> {
        validate_id(&task.session).map_err(|e| std::io::Error::other(e.to_string()))?;
        std::fs::create_dir_all(&self.dir)?;
        let body = serde_json::to_string_pretty(task).map_err(std::io::Error::other)?;
        // The scratch name belongs to `crate::atomic`, which takes the pid *and* a counter. A fixed
        // `.<session>.json.tmp` was one name for the whole process, so the parent's `starting` and
        // the child's `running` for one session shared it: one rename published the other's half a
        // document, or failed with ENOENT once the other had already moved it away (#773).
        crate::atomic::write_file_atomically(&self.path(&task.session), &(body + "\n"))
    }

    /// Register a task the child has not announced yet, and only then. The child writes `running`
    /// the moment it starts, which can be before this process gets its entry on disk; a plain
    /// `write` would put `starting` back over a live task (`#585`).
    ///
    /// The check and the write are one step. `load` and then `write` left the window `#585` only
    /// narrowed: the child's `running` could land between the two and be overwritten by
    /// `starting`. A link to a finished body either takes the name or finds it taken, and either
    /// way the file that appears is whole (#773).
    pub fn write_new(&self, task: &Task) -> std::io::Result<()> {
        validate_id(&task.session).map_err(|e| std::io::Error::other(e.to_string()))?;
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path(&task.session);
        let body = serde_json::to_string_pretty(task).map_err(std::io::Error::other)?;
        let tmp = self.dir.join(format!(
            ".{}.{}.{}.json.tmp",
            task.session,
            std::process::id(),
            NEW_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        crate::atomic::write_file_atomically(&tmp, &(body + "\n"))?;
        let linked = std::fs::hard_link(&tmp, &path);
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(()),
            // Somebody else's entry: the old `load` answered the same way, and the caller's job is
            // done either way.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// One entry, as stored.
    pub fn load(&self, id: &str) -> Option<Task> {
        validate_id(id).ok()?;
        let text = std::fs::read_to_string(self.path(id)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Every entry, newest activity first. A file that does not parse is skipped rather than
    /// reported: it is a half-written temp file at worst, and `/tasks` is not a JSON validator.
    pub fn list(&self) -> Vec<Task> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut tasks: Vec<Task> = entries
            .flatten()
            .filter(|e| {
                e.path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".json") && !n.starts_with('.'))
            })
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter_map(|text| serde_json::from_str::<Task>(&text).ok())
            .collect();
        tasks.sort_by(|a, b| {
            b.updated_ms
                .cmp(&a.updated_ms)
                .then_with(|| a.session.cmp(&b.session))
        });
        tasks
    }

    /// What the last turn did, for the row. A no-op when nothing changed, so a long run does not
    /// rewrite the same line for every event it emits.
    pub fn touch(&self, id: &str, last: &str) -> std::io::Result<()> {
        let Some(mut task) = self.load(id) else {
            return Ok(());
        };
        if task.state != State::Running || task.last == last {
            return Ok(());
        }
        task.last = last.to_string();
        task.updated_ms = now_ms();
        self.write(&task)
    }

    /// How it ended. The one line a killed task never gets to write, which is why the pid is
    /// read instead of believed.
    pub fn finish(&self, id: &str, state: State, detail: &str) -> std::io::Result<()> {
        let Some(mut task) = self.load(id) else {
            return Ok(());
        };
        task.state = state;
        // A provider error body can be a whole HTML page, and this string goes into the task file
        // and every row built from it.
        let detail = match detail.char_indices().nth(MAX_DETAIL_CHARS) {
            Some((at, _)) => format!("{}…", &detail[..at]),
            None => detail.to_string(),
        };
        task.detail = detail;
        // `last` keeps what the run last *did*, and the row folds the detail in beside it
        // (`replied (turn 3 · 4.1K tok)`, `thinking (the model refused the shape)`). Writing the
        // detail over `last` printed it twice — `<detail> (<detail>)` — for every task that failed
        // (#1368), and an empty detail already keeps `last` by falling through.
        task.updated_ms = now_ms();
        self.write(&task)
    }

    /// The rows `/tasks` prints: a header, then one line per task, or one line saying there are
    /// none. Shared by both front ends so the REPL and the interface cannot disagree about what a
    /// task is called.
    /// The rows every surface draws (`#713`).
    ///
    /// One function computes the state word, the age and the `last` line, and the terminal's table,
    /// the interface's panel and the dashboard's table all render what it returns. That is the
    /// whole point: three surfaces reading one registry can still disagree if each computes its
    /// own "2m ago", and a row that says `running` about a recycled pid is the stale claim this
    /// module exists to avoid.
    ///
    /// `ago` has its " ago" stripped because it sits in a column; `last` already folds the detail
    /// in, the way the table prints `replied (turn 3 · 4.1K tok)`.
    pub fn rows(&self) -> Vec<Row> {
        self.list()
            .into_iter()
            .map(|t| {
                let state = t.state_now();
                let age = ago_words(t.updated_ms);
                let age = age.strip_suffix(" ago").map(str::to_string).unwrap_or(age);
                // `last` and the detail are two different facts, and the row says both: what the run
                // was doing, then why it ended. A task that never got as far as a `last` line still
                // says why it failed rather than printing an empty row (#1368).
                let last = match (t.last.is_empty(), t.detail.is_empty()) {
                    (true, _) => t.detail.clone(),
                    (false, true) => t.last.clone(),
                    (false, false) => format!("{} ({})", t.last, t.detail),
                };
                Row {
                    alive: state.alive_only(),
                    state: state.word(),
                    session: t.session,
                    pid: t.pid,
                    age,
                    last,
                    prompt: t.prompt,
                    detail: t.detail,
                }
            })
            .collect()
    }

    /// The table `/tasks` prints, from [`Registry::rows`] and nothing else.
    pub fn report(&self) -> String {
        let rows = self.rows();
        if rows.is_empty() {
            return "no background tasks — `/bg <prompt>` starts one".to_string();
        }
        let id_width = rows
            .iter()
            .map(|r| r.session.len())
            .max()
            .unwrap_or(0)
            .max("id".len());
        let state_width = rows
            .iter()
            .map(|r| r.state.len())
            .max()
            .unwrap_or(0)
            .max("state".len());
        let mut lines = vec![format!(
            "{:<id_width$}  {:<state_width$}  {:<7}  {}",
            "id", "state", "age", "last"
        )];
        for r in &rows {
            lines.push(format!(
                "{:<id_width$}  {:<state_width$}  {:<7}  {}",
                r.session,
                r.state,
                r.age,
                clip_words(&r.last, 70)
            ));
            // The pid is printed while it means something: it is the handle for stopping a run,
            // and once the task is finished the number may belong to anything.
            let under = if r.alive {
                format!("pid {} · {}", r.pid, r.prompt)
            } else {
                r.prompt.clone()
            };
            lines.push(format!(
                "{:<id_width$}  {:<state_width$}  {:<7}  {}",
                "",
                "",
                "",
                clip_words(&under, 70)
            ));
        }
        lines.join("\n")
    }

    /// Ask one task to stop (`#713`).
    ///
    /// `SIGTERM`, not `SIGKILL`: the child is a run loop that cancels at its next boundary and
    /// writes `stopped` on the way out, which is what makes the row's word a fact rather than a
    /// guess about a button. A pid the registry has already seen die — or a start time that no
    /// longer matches the one stored — is left alone, because the number may by now be somebody
    /// else's process.
    pub fn stop(&self, id: &str) -> Stopped {
        let Some(task) = self.load(id) else {
            return Stopped::Unknown;
        };
        if task.settled() {
            return Stopped::AlreadySettled;
        }
        // SAFETY: a plain signal to a pid this registry has just checked is alive, and whose start
        // time still matches the one recorded when it was spawned.
        let refused = unsafe { libc::kill(task.pid as libc::pid_t, libc::SIGTERM) };
        if refused == 0 {
            Stopped::Signalled { pid: task.pid }
        } else {
            Stopped::Refused(std::io::Error::last_os_error().to_string())
        }
    }
}

/// The prompt behind a `/bg` line, or `None` when the line is not one.
///
/// `/bg` is a word, not a prefix: `/bgfoo` is a prompt for the model, the same way `fix!` is.
/// An empty answer is still `Some("")` — "you typed the word and nothing else" is a usage error
/// the caller can say out loud, not a question to send.
pub fn bg_prompt(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix(BG)?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim())
}

/// Why `/bg` is not a thing on `surface`.
///
/// The registry is a directory and the return-to-the-composer is a keyboard; a headless caller has
/// neither, and a scheduled job that spawns background jobs is a fork bomb with a schedule.
pub fn bg_refusal(surface: &str) -> String {
    format!(
        "`{BG}` starts a task that outlives the prompt, and {surface} has no prompt to return to — \
         the line was not run. Run it from `eclipse`, or send the question as a prompt."
    )
}

/// The one place a child turns an [`AgentEvent`] into the row's `last` line.
///
/// It lives here rather than in the loop because two things need the same words: the child writing
/// its own registry entry, and nothing else — but a second copy of this mapping would drift from
/// the states the list shows.
pub fn describe_event(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::ToolCall { name, .. } => Some(format!("tool {name}")),
        AgentEvent::ToolResult { name, is_error, .. } => Some(if *is_error {
            format!("tool {name} failed")
        } else {
            format!("tool {name} ok")
        }),
        AgentEvent::Message(_) => Some("replied".to_string()),
        _ => None,
    }
}

/// A task's entry, kept up to date by the process doing the work.
///
/// Cheap to clone (a path and an id) and safe to share: the last written line is compared under a
/// lock so a turn that emits twenty events writes the file once.
#[derive(Debug, Clone)]
pub struct Tracker {
    registry: Registry,
    id: String,
    wrote: std::sync::Arc<Mutex<String>>,
}

impl Tracker {
    pub fn new(registry: Registry, id: impl Into<String>) -> Tracker {
        Tracker {
            registry,
            id: id.into(),
            wrote: std::sync::Arc::new(Mutex::new(String::new())),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Follow one event, if it says something a row can carry. Errors are nobody's business here:
    /// a registry that cannot be written must not stop the run it is describing.
    pub fn event(&self, event: &AgentEvent) {
        if let Some(line) = describe_event(event) {
            self.say(&line);
        }
    }

    /// Write `last`, once per distinct line.
    pub fn say(&self, line: &str) {
        let mut wrote = match self.wrote.lock() {
            Ok(w) => w,
            Err(e) => e.into_inner(),
        };
        if *wrote == line {
            return;
        }
        if self.registry.touch(&self.id, line).is_ok() {
            *wrote = line.to_string();
        }
    }

    /// How it ended. Always written when the process got this far.
    pub fn finish(&self, state: State, detail: &str) {
        let _ = self.registry.finish(&self.id, state, detail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Message;

    fn scratch() -> (tempfile::TempDir, Registry) {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let registry = Registry::new(dir.path());
        (dir, registry)
    }

    fn task(id: &str, state: State) -> Task {
        let mut t = Task::spawned(id, std::process::id(), "count the files");
        t.state = state;
        t
    }

    #[test]
    fn an_entry_is_written_read_and_listed_newest_first() {
        let (_dir, registry) = scratch();
        assert!(registry.list().is_empty());
        assert!(registry.is_empty());

        let mut older = task("100-1-0", State::Done);
        older.updated_ms = 1_000;
        older.last = "replied".into();
        let mut newer = task("200-2-0", State::Running);
        newer.updated_ms = 2_000;
        newer.last = "tool shell".into();
        registry.write(&older).unwrap();
        registry.write(&newer).unwrap();

        let listed = registry.list();
        assert_eq!(
            listed
                .iter()
                .map(|t| t.session.as_str())
                .collect::<Vec<_>>(),
            ["200-2-0", "100-1-0"],
            "newest activity first"
        );
        assert_eq!(registry.load("100-1-0"), Some(older));
        assert_eq!(registry.load("nope"), None);
        assert!(!registry.is_empty());
    }

    /// `#713`: stopping is a signal to a live process, and it says so honestly — a settled task is
    /// not signalled, and an unknown id is not a task at all.
    #[test]
    fn stopping_a_live_task_signals_it_and_leaves_the_settled_ones_alone() {
        let (_dir, registry) = scratch();
        let mut child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("spawn");
        let pid = child.id();
        let mut live = Task::spawned("500-5-0", pid, "a long one");
        live.state = State::Running;
        registry.write(&live).unwrap();

        assert_eq!(registry.stop("500-5-0"), Stopped::Signalled { pid });
        // The child is a plain `sleep`, so it exits on the signal; wait so nothing is left behind.
        child.wait().expect("reap");
        assert!(pid_since(pid).is_none(), "the process is gone");

        // Nothing left to signal, and no such task.
        let mut done = task("600-6-0", State::Done);
        done.updated_ms = 0;
        registry.write(&done).unwrap();
        assert_eq!(registry.stop("600-6-0"), Stopped::AlreadySettled);
        assert_eq!(registry.stop("nope"), Stopped::Unknown);
        // And a `running` row whose pid is already gone is not signalled either.
        assert_eq!(registry.stop("500-5-0"), Stopped::AlreadySettled);
    }

    /// `#713`: the table and the rows are one value. Every surface draws `rows()`; if `report` ever
    /// computes its own age or state again, this fixture says so.
    #[test]
    fn the_table_and_the_rows_agree_line_for_line() {
        let (_dir, registry) = scratch();
        let mut alive = Task::spawned("111-1-0", std::process::id(), "count the files");
        alive.state = State::Running;
        alive.last = "tool shell".into();
        alive.detail = String::new();
        alive.updated_ms = 0;
        let mut done = task("222-2-0", State::Done);
        done.last = "replied".into();
        done.detail = "turn 3 · 4.1K tok".into();
        done.updated_ms = 0;
        registry.write(&alive).unwrap();
        registry.write(&done).unwrap();

        let rows = registry.rows();
        assert_eq!(rows.len(), 2, "one row per entry");
        // The first row is the live one: the pid is printed while it means something.
        let live = rows
            .iter()
            .find(|r| r.session == "111-1-0")
            .expect("the live row");
        assert!(live.alive);
        assert_eq!(live.state, "running");
        assert_eq!(live.pid, std::process::id());
        // The finished one folds its detail into the last line, which is what the table prints.
        let settled = rows
            .iter()
            .find(|r| r.session == "222-2-0")
            .expect("the row");
        assert!(!settled.alive);
        assert_eq!(settled.state, "done");
        assert_eq!(settled.last, "replied (turn 3 · 4.1K tok)");

        // And the table is those very values, laid out — no second computation.
        let table = registry.report();
        for row in &rows {
            assert!(
                table.contains(&row.session) && table.contains(row.state),
                "the table carries this row's own values: {table}"
            );
            assert!(
                table.contains(&row.age),
                "the age is the row's, not a fresh reading of the clock: {table}"
            );
        }
        assert!(
            table.contains("pid "),
            "the live row carries its handle: {table}"
        );
        assert!(table.contains("replied (turn 3 · 4.1K tok)"), "{table}");
    }

    #[test]
    fn a_running_entry_whose_process_is_gone_is_died_not_running() {
        let (_dir, registry) = scratch();
        // A pid that has certainly exited: a child of this test, waited for.
        let mut child = std::process::Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        child.wait().expect("reap");
        assert!(
            pid_since(pid).is_none(),
            "the process is gone: nothing to read"
        );

        let mut entry = Task::spawned("300-3-0", pid, "a question");
        entry.state = State::Running;
        registry.write(&entry).unwrap();
        assert_eq!(
            registry.load("300-3-0").unwrap().state_now(),
            State::Died,
            "a pid that is gone cannot be running"
        );
        assert!(registry.list()[0].died());
        assert!(registry.list()[0].settled());

        // A finished entry stays finished: there is no process left to ask about.
        let done = task("400-4-0", State::Done);
        registry.write(&done).unwrap();
        assert_eq!(registry.load("400-4-0").unwrap().state_now(), State::Done);
    }

    /// The pid is paired with the kernel's start time, so a recycled pid cannot resurrect an old
    /// entry. Simulated by writing a start time that is not the live process's.
    #[test]
    fn a_recycled_pid_with_a_different_start_time_is_not_the_same_task() {
        let (_dir, registry) = scratch();
        let mut entry = task("500-5-0", State::Running);
        entry.pid = std::process::id();
        entry.pid_since = pid_since(std::process::id()).map(|ticks| ticks.wrapping_add(1));
        registry.write(&entry).unwrap();
        assert_eq!(
            registry.load("500-5-0").unwrap().state_now(),
            State::Died,
            "same number, different process"
        );

        let mut ours = task("600-6-0", State::Running);
        ours.pid = std::process::id();
        ours.pid_since = pid_since(std::process::id());
        registry.write(&ours).unwrap();
        assert_eq!(
            registry.load("600-6-0").unwrap().state_now(),
            State::Running,
            "the live process is the one this entry names"
        );
    }

    #[test]
    fn a_tracker_writes_each_distinct_line_once_and_finishes_with_a_reason() {
        let (_dir, registry) = scratch();
        let entry = Task::begun("700-7-0", "do the thing");
        registry.write(&entry).unwrap();
        let tracker = Tracker::new(registry.clone(), "700-7-0");

        tracker.event(&AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "shell".into(),
            arguments: "{}".into(),
        });
        assert_eq!(registry.load("700-7-0").unwrap().last, "tool shell");
        tracker.event(&AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "shell".into(),
            output: "ok".into(),
            is_error: true,
        });
        assert_eq!(
            registry.load("700-7-0").unwrap().last,
            "tool shell failed",
            "a failed tool says so"
        );
        tracker.event(&AgentEvent::Message("the answer".into()));
        assert_eq!(registry.load("700-7-0").unwrap().last, "replied");
        // Nothing to say about this one: the row keeps what it had.
        tracker.event(&AgentEvent::Delta("half".into()));
        assert_eq!(registry.load("700-7-0").unwrap().last, "replied");

        tracker.finish(State::Failed, "the model refused the shape");
        let ended = registry.load("700-7-0").unwrap();
        assert_eq!(ended.state, State::Failed);
        assert_eq!(ended.detail, "the model refused the shape");
        assert_eq!(
            ended.last, "replied",
            "the reason is the detail; `last` keeps what the run last did (#1368)"
        );

        // A clean finish keeps what the run last *did*: the row already says `done`, and
        // `done` beside `done` is the same word twice.
        let clean = Task::begun("701-7-1", "do the thing");
        registry.write(&clean).unwrap();
        Tracker::new(registry.clone(), "701-7-1").finish(State::Done, "");
        let finished = registry.load("701-7-1").unwrap();
        assert_eq!(finished.state, State::Done);
        assert_eq!(finished.last, "thinking", "what it was doing when it ended");
        assert!(finished.detail.is_empty());
    }

    /// `#1368`: `finish` wrote the detail over `last`, and `rows` folds the detail in beside `last` —
    /// so every finished task that had a reason printed it twice, `<detail> (<detail>)`.
    #[test]
    fn a_reason_appears_once_in_the_row_that_carries_it() {
        let (_dir, registry) = scratch();
        registry.write(&Task::begun("703-7-3", "x")).unwrap();
        registry
            .finish("703-7-3", State::Failed, "the model refused the shape")
            .unwrap();
        let row = registry
            .rows()
            .into_iter()
            .find(|r| r.session == "703-7-3")
            .expect("a row");
        assert_eq!(
            row.last, "thinking (the model refused the shape)",
            "what it was doing, then why it ended"
        );
        assert_eq!(
            row.last.matches("the model refused the shape").count(),
            1,
            "the reason is said once: {}",
            row.last
        );

        // A run that never got as far as a line of its own still says why it failed rather than
        // printing an empty row.
        let mut bare = Task::begun("704-7-4", "x");
        bare.last = String::new();
        registry.write(&bare).unwrap();
        registry
            .finish("704-7-4", State::Failed, "the provider refused")
            .unwrap();
        let row = registry
            .rows()
            .into_iter()
            .find(|r| r.session == "704-7-4")
            .expect("a row");
        assert_eq!(row.last, "the provider refused");
    }

    #[test]
    fn a_task_keeps_a_bounded_detail_of_a_huge_error_body() {
        let (_dir, registry) = scratch();
        registry.write(&Task::begun("702-7-2", "x")).unwrap();
        let page = format!("<html>{}</html>", "é".repeat(50_000));
        registry.finish("702-7-2", State::Failed, &page).unwrap();
        let ended = registry.load("702-7-2").unwrap();
        assert!(ended.detail.chars().count() <= MAX_DETAIL_CHARS + 1);
        assert!(ended.last.chars().count() <= MAX_DETAIL_CHARS + 1);
        assert!(
            ended.detail.starts_with("<html>"),
            "the start is what is kept"
        );
    }

    #[test]
    fn the_report_names_the_state_the_age_and_what_it_last_did() {
        let (_dir, registry) = scratch();
        assert_eq!(
            registry.report(),
            "no background tasks — `/bg <prompt>` starts one"
        );

        let mut running = Task::begun("800-8-0", "summarise every issue");
        running.last = "tool search_files".into();
        registry.write(&running).unwrap();
        let report = registry.report();
        assert!(report.starts_with("id"), "{report}");
        assert!(report.contains("800-8-0"), "{report}");
        assert!(report.contains("running"), "{report}");
        assert!(report.contains("tool search_files"), "{report}");
        assert!(report.contains("summarise every issue"), "{report}");
        assert!(
            report.contains(&format!("pid {}", std::process::id())),
            "a live task prints the pid that stops it: {report}"
        );
        assert!(
            report.contains("just now") || report.contains("now"),
            "{report}"
        );
    }

    #[test]
    fn a_bg_line_is_the_word_and_the_question_behind_it() {
        assert_eq!(bg_prompt("/bg count the files"), Some("count the files"));
        assert_eq!(bg_prompt("  /bg   two  spaces "), Some("two  spaces"));
        assert_eq!(bg_prompt("/bg"), Some(""));
        assert_eq!(bg_prompt("/bgfoo"), None, "a prefix is not the word");
        assert_eq!(bg_prompt("what does /bg do?"), None, "not at the start");
        assert_eq!(bg_prompt("hello"), None);
    }

    #[test]
    fn the_refusal_says_where_it_does_work() {
        let said = bg_refusal("`eclipse run`");
        assert!(said.contains("/bg"), "{said}");
        assert!(said.contains("eclipse run"), "{said}");
        assert!(said.contains("from `eclipse`"), "{said}");
    }

    #[test]
    fn a_long_prompt_is_cut_on_a_word_boundary() {
        let long = "one two three four five six seven eight nine ten";
        let cut = clip_words(long, 20);
        assert!(cut.chars().count() <= 21, "{cut}");
        assert!(cut.ends_with('…'), "{cut}");
        assert!(!cut.contains("  "), "{cut}");
        assert_eq!(clip_words("short", 20), "short");
        // Whitespace in the prompt is flattened: a row is one line.
        assert_eq!(clip_words("a\n  b", 20), "a b");
    }

    #[test]
    fn the_two_live_states_are_the_only_ones_that_need_a_pid() {
        let live: Vec<State> = [State::Starting, State::Running]
            .into_iter()
            .filter(|s| s.alive_only())
            .collect();
        assert_eq!(live.len(), 2);
        for state in [
            State::Done,
            State::Failed,
            State::Stopped,
            State::Waiting,
            State::Died,
        ] {
            assert!(!state.alive_only(), "{state:?}");
        }
    }

    #[test]
    fn an_id_with_a_slash_in_it_is_refused() {
        let (_dir, registry) = scratch();
        let mut bad = task("../escape", State::Running);
        bad.session = "../escape".into();
        assert!(registry.write(&bad).is_err());
        assert!(registry.load("../escape").is_none());
    }

    #[test]
    fn a_file_that_does_not_parse_is_skipped_rather_than_reported() {
        let (dir, registry) = scratch();
        std::fs::create_dir_all(registry.dir()).unwrap();
        std::fs::write(registry.dir().join("broken.json"), "{ not json").unwrap();
        std::fs::write(registry.dir().join(".900.json.tmp"), "{}").unwrap();
        registry.write(&task("901-9-0", State::Done)).unwrap();
        let listed = registry.list();
        assert_eq!(listed.len(), 1, "only the real entry: {listed:?}");
        assert_eq!(listed[0].session, "901-9-0");
        assert!(dir.path().exists());
    }

    #[test]
    fn touching_an_entry_that_is_already_finished_changes_nothing() {
        let (_dir, registry) = scratch();
        let mut finished = task("902-9-0", State::Done);
        finished.last = "replied".into();
        finished.updated_ms = 5_000;
        registry.write(&finished).unwrap();
        registry.touch("902-9-0", "tool shell").unwrap();
        let after = registry.load("902-9-0").unwrap();
        assert_eq!(
            after.last, "replied",
            "a finished task does not start again"
        );
        assert_eq!(after.updated_ms, 5_000);
    }

    #[test]
    fn a_message_event_carries_no_prompt_text_into_the_registry() {
        // The row says what kind of thing happened, never what was said: the prompt is in the
        // session, and a registry that copies answers is a second place to leak them.
        let line = describe_event(&AgentEvent::Message("the secret is hunter2".into()));
        assert_eq!(line.as_deref(), Some("replied"));
        let _ = Message::user("x");
    }

    /// `#773`: `write` named its temp file `.<session>.json.tmp`, one name per entry for the whole
    /// process — so the parent's `starting` and the child's `running` (or two tools in one turn)
    /// wrote the same file, and one rename published the other's half a document or failed with
    /// ENOENT because the other had already moved it.
    #[test]
    fn two_writers_of_one_entry_do_not_share_a_temp_name() {
        let (_dir, registry) = scratch();
        let registry = std::sync::Arc::new(registry);
        let body = "x".repeat(1024 * 1024);
        let writer = |state: State, last: &'static str| {
            let registry = std::sync::Arc::clone(&registry);
            let body = body.clone();
            std::thread::spawn(move || {
                for _ in 0..40 {
                    let mut entry = task("123-4-5", state);
                    entry.prompt = body.clone();
                    entry.last = last.into();
                    registry
                        .write(&entry)
                        .unwrap_or_else(|e| panic!("a write failed on a shared temp name: {e}"));
                }
            })
        };
        let one = writer(State::Running, "tool shell");
        let two = writer(State::Starting, "starting");
        one.join().unwrap();
        two.join().unwrap();
        let entry = registry
            .load("123-4-5")
            .expect("the entry must still be a whole JSON document");
        assert_eq!(entry.prompt.len(), body.len(), "a rename moved a torn body");
    }
}
