//! Asking before a gated tool runs.
//!
//! One decision, three answers, two shapes. The menu exists because of the middle answer:
//! "allow this tool for the rest of the session" is what makes a local agent usable — `date`
//! should not cost a decision every time, and `rm` should.
//!
//! An arrow-key menu is drawn when both ends of the terminal belong to a person. A pipe, a
//! script or a test gets the plain `[y/s/N]` line, because arrow keys on a pipe are nonsense
//! and every CLI test drives stdin that way.

use crate::ui::{self, Style};
use eclipse_core::approvals::{Decision, Pending};
use eclipse_core::tools::Approver;
use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::sync::{Arc, Mutex};
use unicode_width::UnicodeWidthStr;

/// Nobody to ask, and a run that must not answer on the user's behalf: every gated call is
/// deferred, recorded in the session, and the loop stops. This is what `run --approvals-out` puts
/// in place of the prompt, and what a scripted run wants — the alternative, denying, would tell
/// the model a decision was made that nobody made.
pub struct DeferAll;

#[async_trait::async_trait]
impl Approver for DeferAll {
    async fn decide(&self, _: &Pending) -> Decision {
        Decision::Defer
    }
}

/// What the person chose. `Approver` carries only a bool, so `Deny` is `false` and the middle
/// answer is remembered as a side effect on [`SessionAllows`].
///
/// `#2996`: the third yes — `Always` — is the one that is meant to outlive the process. The entry
/// it records is not the tool's name for `shell`: see
/// [`eclipse_core::tools_allowlist::always_entry`], which is the one rule for what may be
/// remembered and what is refused with a reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Once,
    Session,
    Always,
    Deny,
}

impl Choice {
    /// In the order the menu shows them, with the safe one last so the cursor can rest there.
    pub const ALL: [Choice; 4] = [Choice::Once, Choice::Session, Choice::Always, Choice::Deny];

    pub fn label(&self, tool: &str) -> String {
        match self {
            Choice::Once => "Allow once".to_string(),
            // `#2206`: the name comes from a plugin or an MCP server, so the row that repeats it is
            // escaped like the question above it — a `\r` or an ANSI sequence here could make the
            // safe row read as the selected one, in the menu that decides a dangerous call.
            Choice::Session => format!("Allow {} for this session", ui::sanitize(tool, false)),
            // `#2996`: no tool name on this row. It is the row that writes something down, so the
            // word that matters is that it lasts — and a row that grew with a long MCP tool name
            // would be the one that got cut.
            Choice::Always => "Allow always".to_string(),
            Choice::Deny => "Deny".to_string(),
        }
    }

    /// The cursor starts on `Deny`: an accidental Enter must not run a command. One arrow up
    /// is a cheap price for that.
    fn default_index() -> usize {
        Self::ALL.len() - 1
    }

    fn from_line(line: &str) -> Self {
        match line.trim().to_lowercase().as_str() {
            "y" | "yes" => Self::Once,
            "s" | "session" | "a" | "all" => Self::Session,
            _ => Self::Deny,
        }
    }
}

/// Tools allowed for the rest of the interface's life, by name.
///
/// Shared by clone across every turn of a REPL or an interface session, which is the whole
/// point: the answer outlives the run that asked for it.
#[derive(Clone, Default)]
pub struct SessionAllows(Arc<Mutex<HashSet<String>>>);

impl SessionAllows {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, tool: &str) -> bool {
        self.0.lock().map(|s| s.contains(tool)).unwrap_or(false)
    }

    pub fn insert(&self, tool: &str) {
        if let Ok(mut set) = self.0.lock() {
            set.insert(tool.to_string());
        }
    }
}

/// The grants that outlive the process: what an `Always` answer wanted to record (`#2996`).
///
/// The entries are the shape [`eclipse_core::tools_allowlist::always_entry`] writes — a tool name,
/// or `shell:<program>` — and [`SessionAllows`] they are not: they are read through
/// [`eclipse_core::tools_allowlist::always_grants`], so a `shell` grant answers one program and
/// never the shell.
///
/// Durable `[tools] always_allow` grants loaded from config and persisted back on `Allow always`
/// (`#2996`, `#3182`).
#[derive(Clone, Default)]
pub struct AlwaysAllows(Arc<Mutex<AlwaysState>>);

#[derive(Default)]
struct AlwaysState {
    entries: Vec<String>,
    config_path: Option<std::path::PathBuf>,
}

impl AlwaysAllows {
    /// Nothing granted yet: what a config with no `[tools] always_allow` means.
    pub fn new() -> Self {
        Self::from_entries(Vec::new())
    }

    /// The grants a config file holds.
    pub fn from_entries(entries: Vec<String>) -> Self {
        Self(Arc::new(Mutex::new(AlwaysState {
            entries,
            config_path: None,
        })))
    }

    /// Attach the config file path so [`Self::record`] persists new entries to
    /// `[tools] always_allow` (`#3182`).
    pub fn with_config_path(self, path: std::path::PathBuf) -> Self {
        if let Ok(mut state) = self.0.lock() {
            state.config_path = Some(path);
        }
        self
    }

    /// Optional variant of [`Self::with_config_path`].
    pub fn with_config_path_opt(self, path: Option<std::path::PathBuf>) -> Self {
        if let Some(p) = path {
            self.with_config_path(p)
        } else {
            self
        }
    }

    /// Every entry recorded so far, for the note that names the key it was written to.
    pub fn entries(&self) -> Vec<String> {
        self.0.lock().map(|s| s.entries.clone()).unwrap_or_default()
    }

    /// Whether a durable grant already answers this call — the read the two cards make before they
    /// ask at all.
    pub fn contains(&self, tool: &str, command: Option<&str>) -> bool {
        self.0
            .lock()
            .map(|s| eclipse_core::tools_allowlist::always_grants(&s.entries, tool, command))
            .unwrap_or(false)
    }

    /// Record one `Always` answer, persisting to `[tools] always_allow` when a config path is
    /// configured (`#2996`, `#3182`), or say why it cannot be recorded.
    pub fn record(&self, tool: &str, command: Option<&str>) -> Result<String, String> {
        let entry = eclipse_core::tools_allowlist::always_entry(tool, command)?;
        let (snapshot, path) = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if !state.entries.contains(&entry) {
                state.entries.push(entry.clone());
            }
            (state.entries.clone(), state.config_path.clone())
        };
        if let Some(path) = path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let rendered = format_toml_string_array(&snapshot);
            let updated =
                eclipse_core::config::toml_set_value(&text, "tools", "always_allow", &rendered);
            eclipse_core::config::save_config_text(&path, &updated).map_err(|e| {
                format!(
                    "remembered `{entry}` for this process, but could not persist to {}: {e}",
                    path.display()
                )
            })?;
        }
        Ok(entry)
    }
}

fn format_toml_string_array(items: &[String]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}")))
        .collect();
    format!("[{}]", inner.join(", "))
}

/// The command a `Pending` carries, when the tool is `shell` (`#2996`).
///
/// Read out of the args the call will run with, not out of the one-line summary: the summary is for
/// a human to read, and a grant recorded from it would be a grant for whatever the summary's first
/// word happened to be.
pub fn shell_command(call: &Pending) -> Option<String> {
    if call.tool != "shell" {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&call.args)
        .ok()
        .and_then(|v| {
            v.get("command")
                .and_then(|c| c.as_str())
                .map(str::to_string)
        })
}

/// Asks on the terminal, with a menu when there is a person to drive it.
pub struct TtyApprover {
    style: Style,
    session: SessionAllows,
    /// `#2996`: the durable grants an `Always` answer records. Empty until the release commit's
    /// `[tools] always_allow` fills it ([`AlwaysAllows`]), so nothing about today's behaviour
    /// changes and the wiring is already in place for the commit that adds the key.
    always: AlwaysAllows,
    /// `#3048`: the run's own stop flag, when the caller has one. `menu` and `secret_line` block
    /// inside crossterm's reader with the terminal in raw mode — and the menu with the cursor
    /// hidden — so nothing else can tell them the run was cancelled. Polling the flag between
    /// short waits is what lets them leave through `Restore`'s drop instead of sitting there for
    /// ever, and is why a `SIGTERM` no longer leaves the shell raw.
    cancel: Option<eclipse_core::cancel::Cancel>,
}

/// `#2650`: how long a non-interactive approval read may wait for an answer before the call is
/// parked. The interactive prompt has no deadline — a person is there.
const APPROVAL_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Await a blocking read, bounded when there is nobody at the keyboard.
///
/// `#2650`/`#2825`: the read itself cannot be interrupted (a blocking `read_line` in a pool
/// thread), so the *await* is what is bounded. An interactive prompt waits as long as it takes —
/// there is someone at the keyboard — and a non-interactive one gives up after `timeout`.
///
/// Pulled out of both `decide` and `ask` so the two cannot drift, and so a test can drive the
/// deadline with something shorter than the five minutes `APPROVAL_READ_TIMEOUT` is: a constant of
/// five minutes is a promise no test can exercise.
async fn bounded<T>(
    interactive: bool,
    timeout: std::time::Duration,
    read: impl std::future::Future<Output = T>,
) -> Option<T> {
    if interactive {
        return Some(read.await);
    }
    tokio::time::timeout(timeout, read).await.ok()
}

impl TtyApprover {
    pub fn new(style: Style, session: SessionAllows) -> Self {
        Self {
            style,
            session,
            always: AlwaysAllows::new(),
            cancel: None,
        }
    }

    /// `#2996`: hand the gate the durable grants, so an `Always` answer is remembered past this
    /// process. The release commit's `[tools] always_allow` is what fills it.
    pub fn with_always(mut self, always: AlwaysAllows) -> Self {
        self.always = always;
        self
    }

    /// `#3048`: hand the gate the run's stop flag, so a prompt that is blocking on the keyboard
    /// can see it and unwind. Every caller that has a `Cancel` passes it: a `SIGTERM` that only
    /// reached the flag used to leave the menu holding raw mode and a hidden cursor for the life
    /// of the shell it returned to.
    pub fn with_cancel(mut self, cancel: eclipse_core::cancel::Cancel) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Whether the run was asked to stop while this gate was waiting.
    fn stopped(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.is_cancelled())
    }
}

#[async_trait::async_trait]
impl Approver for TtyApprover {
    async fn decide(&self, call: &Pending) -> Decision {
        let (tool, summary) = (call.tool.as_str(), call.summary.as_str());
        if self.session.contains(tool) {
            return Decision::Allow;
        }
        // `#2996`: a grant recorded by an earlier run answers here, before the card is drawn — it
        // is the whole point of `Always`. `always_grants` is what reads it, so a `shell` grant
        // answers one program and not the shell.
        let command = shell_command(call);
        if self.always.contains(tool, command.as_deref()) {
            return Decision::Allow;
        }
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        let tool_owned = tool.to_string();
        let summary_owned = summary.to_string();
        let style = self.style;
        // `#3048`: the flag the prompt polls while it waits for a key. Cloned rather than borrowed
        // because the read happens on a blocking thread that outlives this future's poll.
        let stopped: Option<eclipse_core::cancel::Cancel> = self.cancel.clone();
        let answer = if self.stopped() {
            // Cancelled before the card was even drawn: nothing to ask, nothing to block on.
            None
        } else {
            let poll = stopped.clone();
            let read = tokio::task::spawn_blocking(move || {
                if interactive {
                    let asked = poll.clone();
                    match menu(&style, &tool_owned, &summary_owned, &move || {
                        asked.as_ref().is_some_and(|c| c.is_cancelled())
                    }) {
                        // `#3048`: a stop is not a broken terminal. Falling back to the line prompt
                        // here would block in `read_line` with the run already cancelled.
                        MenuOutcome::Chose(choice) => Some(choice),
                        MenuOutcome::Stopped => None,
                        // A terminal that cannot be put in raw mode is not a reason to refuse:
                        // ask the plain question instead.
                        MenuOutcome::Unreadable => line_prompt(&style, &tool_owned, &summary_owned),
                    }
                } else {
                    line_prompt(&style, &tool_owned, &summary_owned)
                }
            });
            // `#2650`: an interactive prompt waits for the person as long as it takes — there *is*
            // someone at the keyboard. A non-interactive read has nobody: a pipe that stays open
            // and silent used to hang `eclipse run` forever instead of parking the call. The read
            // itself cannot be interrupted (a blocking `read_line` in a pool thread), so the *await*
            // is what is bounded — the run stops here and the call is recorded undecided, exit 3.
            match bounded(interactive, APPROVAL_READ_TIMEOUT, read).await {
                Some(joined) => joined.ok().flatten(),
                None => {
                    eprintln!(
                        "{}",
                        self.style.dim(&format!(
                            "no approval answer in {} s — parking the call",
                            APPROVAL_READ_TIMEOUT.as_secs()
                        ))
                    );
                    return Decision::Defer;
                }
            }
        };
        // `#3048`: the run was stopped while this gate was waiting — the answer it did not give is
        // not a refusal and not a deferral, and the caller is unwinding. `Defer` is the decision
        // that decides nothing, which is the only honest one here, and the loop's own check of the
        // flag turns the cancellation into `Error::Cancelled` on the way out.
        if self.stopped() {
            return Decision::Defer;
        }
        let choice = answer;

        // `#869`: no answer at all — the input ended, or there was never a keyboard — is not a
        // refusal. The call is recorded undecided and the run stops (exit 3), the same shape a
        // background run takes, so a script cannot be told a person refused something.
        let Some(choice) = choice else {
            return Decision::Defer;
        };

        if choice == Choice::Session {
            self.session.insert(tool);
        }
        // `#2996`: `Always` records the durable entry — and says so, naming the key it was written
        // to, because a grant the person cannot find is one they cannot take back. A refusal
        // (an interpreter, a command with shell syntax, `script`/`execute_code`) is printed with
        // the reason and **allows this call once**: the person did press the row, so the call they
        // just approved runs, and what is refused is the remembering, not the yes.
        if choice == Choice::Always {
            match self.always.record(tool, command.as_deref()) {
                Ok(entry) => eprintln!(
                    "{}",
                    self.style.dim(&format!(
                        "remembered `{entry}` in [tools] always_allow — the approvals card will \
                         not ask again"
                    ))
                ),
                Err(why) => eprintln!("{} {}", self.style.yellow("note:"), why),
            }
        }
        match choice {
            Choice::Deny => Decision::Deny("declined at the prompt".to_string()),
            _ => Decision::Allow,
        }
    }

    /// `#1607`: the middle answer, asked above the judge.
    ///
    /// `Allow shell for this session` used to stop the *card* and not the *ruling*: the judge
    /// wraps this gate, so it was consulted first and could deny a tool the person had already
    /// allowed. The session's answer now outranks it.
    ///
    /// `#2996`: a durable grant outranks it for the same reason — the person said "never ask me
    /// again" and the judge is there for when nobody is.
    fn allowed(&self, tool: &str) -> bool {
        self.session.contains(tool)
            || self.always.entries().iter().any(|e| {
                eclipse_core::tools_allowlist::always_grants(std::slice::from_ref(e), tool, None)
            })
    }

    /// `#714`: the question, asked the way this front asks everything — on the terminal, in the
    /// order the rows are printed.
    ///
    /// `#2825`: and bounded the way [`Self::decide`] is (`#2650`). A non-interactive read has
    /// nobody at the keyboard, so an open pipe that sends nothing used to hang `eclipse run`
    /// forever inside `read_line` instead of declining after `APPROVAL_READ_TIMEOUT`. The read
    /// itself cannot be interrupted (a blocking `read_line` in a pool thread), so the *await* is
    /// what is bounded.
    async fn ask(&self, asked: &eclipse_core::question::Asked) -> eclipse_core::question::Answer {
        let style = self.style;
        let asked = asked.clone();
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        let read = tokio::task::spawn_blocking(move || question_line(&style, &asked));
        let joined = match bounded(interactive, APPROVAL_READ_TIMEOUT, read).await {
            Some(joined) => joined,
            None => {
                eprintln!(
                    "{}",
                    self.style.dim(&format!(
                        "no answer in {} s — declining the question",
                        APPROVAL_READ_TIMEOUT.as_secs()
                    ))
                );
                return eclipse_core::question::Answer::Declined(format!(
                    "nobody answered the question in {} s",
                    APPROVAL_READ_TIMEOUT.as_secs()
                ));
            }
        };
        joined.unwrap_or_else(|_| {
            eclipse_core::question::Answer::Declined(
                "the prompt could not be read in this run".to_string(),
            )
        })
    }

    /// `#2407`: a masked line on the terminal. Raw mode hides what is typed; no terminal (a pipe,
    /// a script) or a terminal that will not go raw is a decline, never a hang.
    async fn ask_secret(
        &self,
        asked: &eclipse_core::question::SecretAsked,
    ) -> eclipse_core::question::SecretAnswer {
        let style = self.style;
        let asked = asked.clone();
        // `#3048`: same flag as the menu — a secret prompt left open holds the echo off.
        let poll = self.cancel.clone();
        tokio::task::spawn_blocking(move || {
            secret_line(&style, &asked, &move || {
                poll.as_ref().is_some_and(|c| c.is_cancelled())
            })
        })
        .await
        .unwrap_or_else(|_| {
            eclipse_core::question::SecretAnswer::Declined(
                "the password prompt could not be read in this run".to_string(),
            )
        })
    }
}

/// `#2407`: read one secret line with the echo off — dots for each character, nothing kept.
///
/// `#3048`: the read waits in slices while the terminal is raw and the echo is off, so a run that
/// is cancelled mid-prompt — or a `SIGTERM` that reached the flag — leaves through `Restore` and
/// gives the echo back, instead of holding it until somebody presses a key.
fn secret_line(
    style: &Style,
    asked: &eclipse_core::question::SecretAsked,
    stopped: &dyn Fn() -> bool,
) -> eclipse_core::question::SecretAnswer {
    use eclipse_core::question::SecretAnswer;
    use ratatui::crossterm::{
        event::{KeyCode, KeyEventKind, KeyModifiers},
        terminal,
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !interactive {
        return SecretAnswer::Declined(
            "no terminal to ask for a password on — run the command yourself".to_string(),
        );
    }
    if terminal::enable_raw_mode().is_err() {
        return SecretAnswer::Declined(
            "this terminal cannot hide a password — run the command yourself".to_string(),
        );
    }
    let _restore = Restore;
    let mut err = std::io::stderr();
    let _ = write!(
        err,
        "{} {} {}: ",
        style.yellow("?"),
        ui::sanitize(&asked.summary(), false),
        style.dim("(hidden, enter to send, esc to cancel)")
    );
    let _ = err.flush();
    let mut text = String::new();
    loop {
        let key = match wait_for_key(stopped) {
            Waited::Key(key) => key,
            // `#3063`: a resize does not change what the password line is; the read goes on.
            Waited::Resized(_) => continue,
            // `#3048`: the run was stopped while the password was half typed. Nothing was taken,
            // and the echo is already back via `Restore`'s drop.
            Waited::Stopped => {
                let _ = writeln!(err);
                return SecretAnswer::Declined(
                    "the run was cancelled while the password was being typed".to_string(),
                );
            }
            Waited::Unreadable => {
                return SecretAnswer::Declined(
                    "the terminal stopped answering the password prompt".to_string(),
                )
            }
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Enter => {
                let _ = writeln!(err);
                let _ = err.flush();
                if text.is_empty() {
                    return SecretAnswer::Declined(
                        "nothing was typed at the password prompt".to_string(),
                    );
                }
                // The password is taken exactly as typed — trimming would break one with
                // leading or trailing spaces.
                return SecretAnswer::Answered(text);
            }
            KeyCode::Esc => {
                let _ = writeln!(err);
                return SecretAnswer::Declined(
                    "escape was pressed at the password prompt".to_string(),
                );
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let _ = writeln!(err);
                return SecretAnswer::Declined(
                    "ctrl-c was pressed at the password prompt".to_string(),
                );
            }
            KeyCode::Backspace => {
                if text.pop().is_some() {
                    let _ = write!(err, "\u{8} \u{8}");
                    let _ = err.flush();
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                text.push(c);
                let _ = write!(err, "\u{2022}");
                let _ = err.flush();
            }
            _ => {}
        }
    }
}

/// `#714`: the question, as the REPL's numbered prompt.
///
/// A number, a label word, or a line of your own — in that order, because the numbers are printed
/// and the labels are not. Enter alone declines, which is the same key that declines an approval:
/// a person who says nothing has not chosen option 1.
fn question_line(
    style: &Style,
    asked: &eclipse_core::question::Asked,
) -> eclipse_core::question::Answer {
    let mut err = std::io::stderr();
    let _ = writeln!(
        err,
        "{} {}",
        style.yellow("?"),
        ui::sanitize(&asked.question, false)
    );
    for (n, option) in asked.options.iter().enumerate() {
        let _ = match &option.description {
            Some(description) => writeln!(
                err,
                "   {} {}  {}",
                style.dim(&format!("{}.", n + 1)),
                ui::sanitize(&option.label, false),
                style.dim(&ui::sanitize(description, false))
            ),
            None => writeln!(
                err,
                "   {} {}",
                style.dim(&format!("{}.", n + 1)),
                ui::sanitize(&option.label, false)
            ),
        };
    }
    let _ = write!(
        err,
        "   {} ",
        style.dim(&format!(
            "[1-{}, a label, or a line · enter alone declines]",
            asked.options.len()
        ))
    );
    let _ = err.flush();
    match answer_line() {
        Ok(Some(line)) => read_answer(asked, &line),
        // No terminal, or one that closed: nobody answered, and saying so is not a lie.
        Ok(None) | Err(_) => eclipse_core::question::Answer::Declined(
            "nobody was at the terminal to answer".to_string(),
        ),
    }
}

/// What a typed line means, in one place so the rule can be tested without a terminal.
///
/// The order matters: a number that names a row is that row; a line that is exactly a label is that
/// label (so `Deny`-style answers can be typed by word); anything else is the person's own words,
/// which is a better answer than any label the model offered.
fn read_answer(
    asked: &eclipse_core::question::Asked,
    line: &str,
) -> eclipse_core::question::Answer {
    let line = line.trim();
    if line.is_empty() {
        return eclipse_core::question::Answer::Declined("declined at the prompt".to_string());
    }
    let picked: Option<Vec<String>> = line
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| w.trim_end_matches('.').parse::<usize>().ok())
        .collect::<Option<Vec<usize>>>()
        .filter(|ns| ns.iter().all(|n| (1..=asked.options.len()).contains(n)))
        .filter(|ns| asked.multi || ns.len() == 1)
        .map(|ns| {
            ns.into_iter()
                .map(|n| asked.options[n - 1].label.clone())
                .collect()
        });
    if let Some(labels) = picked {
        return eclipse_core::question::Answer::Answered(labels);
    }
    if let Some(option) = asked
        .options
        .iter()
        .find(|o| o.label.eq_ignore_ascii_case(line))
    {
        return eclipse_core::question::Answer::Answered(vec![option.label.clone()]);
    }
    // Their own words. Not validated against the option list: an answer the model did not offer is
    // exactly what the free-text row exists for.
    eclipse_core::question::Answer::answered([line.to_string()])
}

/// One line from the person: the pipe they were fed, or the terminal they are at.
///
/// stdin comes first, always (`#1059`). `echo y | eclipse run "…"` and every `printf 's\n' | …`
/// script supply the answer there, and asking `/dev/tty` first threw it away and waited for a
/// keystroke the script would never make. `/dev/tty` is the fallback only when stdin gave nothing,
/// which is exactly the `eclipse run -` case: the task consumed stdin to EOF, so the gate after it
/// reads zero bytes while a person is still at a terminal (`#594`). With no terminal at all both
/// reads return nothing, which is a refusal for the right reason: nobody was asked.
fn answer_line() -> std::io::Result<Option<String>> {
    let terminal = std::io::stdin().is_terminal();
    let mut stdin = std::io::stdin().lock();
    if terminal {
        return answer_from(&mut stdin, None);
    }
    match std::fs::File::open("/dev/tty") {
        Ok(tty) => {
            let mut tty = std::io::BufReader::new(tty);
            answer_from(&mut stdin, Some(&mut tty))
        }
        Err(_) => answer_from(&mut stdin, None),
    }
}

/// stdin first; the terminal only when stdin is already at its end.
///
/// Split out of `answer_line` so the order is a fact a test can hold without a PTY: the two readers
/// are handed in, as the pipe and the terminal it stands in for.
fn answer_from(
    stdin: &mut dyn std::io::BufRead,
    tty: Option<&mut dyn std::io::BufRead>,
) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    // `#869`: the end of the input is not an empty line. A pipe that closed, `/dev/null` and a
    // background task with no keyboard all read zero bytes, and reading that as "enter alone" told
    // the model a person had refused a call nobody was asked about.
    if stdin.read_line(&mut line)? > 0 {
        return Ok(Some(line));
    }
    let Some(tty) = tty else {
        return Ok(None);
    };
    let mut typed = String::new();
    Ok((tty.read_line(&mut typed)? > 0).then_some(typed))
}

/// The `[y/s/N]` question, for a pipe or a terminal without raw mode.
fn line_prompt(style: &Style, tool: &str, summary: &str) -> Option<Choice> {
    let prompt = format!(
        "{} {} {} {} ",
        style.yellow("?"),
        style.bold(&format!("Allow {}:", ui::sanitize(tool, false))),
        ui::sanitize(summary, false),
        style.dim("[y/s/N]")
    );
    let mut err = std::io::stderr();
    let _ = write!(err, "{prompt}");
    let _ = err.flush();
    match answer_line() {
        // A line: a person who pressed enter without a word is a refusal, and `from_line` says so.
        Ok(Some(line)) => Some(Choice::from_line(&line)),
        // `#869`: nobody answered. `None` is not a refusal — the caller records the call and stops
        // instead of telling the model a person declined.
        Ok(None) | Err(_) => None,
    }
}

/// A streak of unreadable terminal events, and the point at which the menu gives up.
///
/// One failure is noise; a run of them is a terminal that is gone, and the caller's line prompt (or
/// a refusal) is the only honest answer left. Kept separate from the loop so the rule can be tested
/// without a PTY that breaks in the middle of a prompt.
#[derive(Debug, Default)]
struct Unreadable(u8);

/// How long a prompt waits for a key before it looks at the run's stop flag again.
///
/// `#3048`: short enough that a cancelled run leaves the prompt at once, long enough that a person
/// typing does not make the prompt spin.
const KEY_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// What waiting for one key produced.
///
/// `#3048`: `event::read()` blocks until something arrives and cannot be interrupted, so a prompt
/// held the terminal in raw mode — the menu with the cursor hidden — for as long as nobody typed,
/// even after the run had been cancelled or a `SIGTERM` had arrived. Waiting in slices and looking
/// at the flag in between is what lets both prompts leave through `Restore`'s drop.
enum Waited {
    Key(ratatui::crossterm::event::KeyEvent),
    /// The window changed size under the prompt (`#3063`). The menu has to cut its rows again:
    /// swallowed here, they kept the width they were cut at, wrapped in the new one, and the
    /// `count_lines` redraw then moved up fewer rows than it drew. The width is all it cuts by.
    Resized(u16),
    /// The run was asked to stop: the prompt must unwind now, not wait for a keypress.
    Stopped,
    /// The terminal would not answer at all.
    Unreadable,
}

/// One key from the terminal, or the reason there was none.
///
/// Split out from both prompts so the stop rule is one thing and can be asserted without a PTY.
fn wait_for_key(stopped: impl Fn() -> bool) -> Waited {
    use ratatui::crossterm::event::{self, Event};
    loop {
        if stopped() {
            return Waited::Stopped;
        }
        match event::poll(KEY_POLL) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) => return Waited::Key(key),
                // `#3063`: a resize is an answer of its own — the caller cuts its rows again.
                Ok(Event::Resize(w, _)) => return Waited::Resized(w),
                // A focus change, a paste: nothing to decide.
                Ok(_) => continue,
                Err(_) => return Waited::Unreadable,
            },
            Ok(false) => continue,
            Err(_) => return Waited::Unreadable,
        }
    }
}

impl Unreadable {
    /// How many failures in a row before the menu stops and lets the caller fall back.
    const GIVE_UP: u8 = 3;

    /// Record a failure. `true` means stop trying.
    fn failed(&mut self) -> bool {
        self.0 = self.0.saturating_add(1);
        self.0 >= Self::GIVE_UP
    }

    /// Record a key that arrived: the terminal is answering again.
    fn readable(&mut self) {
        self.0 = 0;
    }
}

/// What one key does to the menu: move the selection, settle on a choice, or nothing at all.
///
/// `#3047`: the answer arms matched the character alone, so `Ctrl-Y` (yank), `Alt-Y` (an Esc
/// prefix) and `Alt-2` answered the card — the hole `#995` closed in the TUI's own approval card
/// and this menu, the one a plain REPL run uses, was missed. A stray key must not be an answer and
/// must not move the cursor off `Deny` either, so `j`/`k` are guarded too. `Shift` stays allowed,
/// which is what makes the uppercase `Y`/`N` work; `Ctrl-C`/`Ctrl-D` keep meaning deny.
///
/// Extracted from the event loop so the keys can be asserted without a terminal: the loop itself
/// cannot be unit-tested, because `event::read` needs a PTY.
fn menu_key(key: &ratatui::crossterm::event::KeyEvent, selected: &mut usize) -> Option<Choice> {
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    let plain_char = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

    match key.code {
        KeyCode::Up | KeyCode::BackTab => {
            *selected = selected.checked_sub(1).unwrap_or(Choice::ALL.len() - 1);
            None
        }
        KeyCode::Char('k') if plain_char => {
            *selected = selected.checked_sub(1).unwrap_or(Choice::ALL.len() - 1);
            None
        }
        KeyCode::Down | KeyCode::Tab => {
            *selected = (*selected + 1) % Choice::ALL.len();
            None
        }
        KeyCode::Char('j') if plain_char => {
            *selected = (*selected + 1) % Choice::ALL.len();
            None
        }
        KeyCode::Enter => Some(Choice::ALL[*selected]),
        KeyCode::Esc => Some(Choice::Deny),
        KeyCode::Char('y') | KeyCode::Char('Y') if plain_char => Some(Choice::Once),
        KeyCode::Char('n') | KeyCode::Char('N') if plain_char => Some(Choice::Deny),
        KeyCode::Char('1') if plain_char => Some(Choice::Once),
        KeyCode::Char('2') if plain_char => Some(Choice::Session),
        // `#2996`: the digits name the rows, so `3` is the fourth answer now that there is one and
        // `4` is the refusal. The letters are unchanged, so `y`/`n` still mean what they always did.
        KeyCode::Char('3') if plain_char => Some(Choice::Always),
        KeyCode::Char('4') if plain_char => Some(Choice::Deny),
        KeyCode::Char('c') | KeyCode::Char('d')
            if key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            Some(Choice::Deny)
        }
        _ => None,
    }
}

/// Draw the menu, read keys until one is confirmed. `None` means the terminal would not
/// co-operate, or the run was stopped while the menu was up, and the caller should fall back to
/// the line prompt — except after a stop, where it must not (`#3048`).
fn menu(style: &Style, tool: &str, summary: &str, stopped: &dyn Fn() -> bool) -> MenuOutcome {
    use ratatui::crossterm::{cursor, event::KeyEventKind, terminal};

    if terminal::enable_raw_mode().is_err() {
        return MenuOutcome::Unreadable;
    }
    let restore = Restore;
    let mut err = std::io::stderr();
    let _ = write!(err, "{}", cursor::Hide);
    let _ = err.flush();

    // A window that reports no size (a bare PTY, some multiplexer panes) still needs a width
    // to cut against: 80 is the conventional guess and beats drawing nothing.
    let mut width = terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(80)
        .max(20);
    let (mut header, mut summary_row, mut rows, mut hint) = menu_text(tool, summary, width);
    let mut selected = Choice::default_index();
    let mut drawn = 0usize;
    // A terminal that will not answer is not a terminal that said yes. `event::read` failing once is
    // ordinary (a resize, a stray escape); failing for ever means the PTY is gone, and redrawing in
    // raw mode on every iteration left the process spinning with the terminal unusable — in the one
    // path that decides whether a dangerous call runs.
    let mut unreadable = Unreadable::default();

    let choice = loop {
        let mut block = String::new();
        block.push_str(&format!(
            "{} {}\r\n",
            style.yellow("?"),
            style.bold(&header)
        ));
        block.push_str(&format!("  {}\r\n\r\n", style.dim(&summary_row)));
        for (i, row) in rows.iter().enumerate() {
            if i == selected {
                block.push_str(&format!("  {} {}\r\n", style.cyan("›"), style.bold(row)));
            } else {
                block.push_str(&format!("    {row}\r\n"));
            }
        }
        block.push_str(&format!("\r\n  {}\r\n", style.dim(&hint)));

        if drawn > 0 {
            let _ = write!(err, "\x1b[{drawn}A\x1b[J");
        }
        let _ = write!(err, "{block}");
        let _ = err.flush();
        drawn = count_lines(&block);

        let key = match wait_for_key(stopped) {
            Waited::Key(key) => {
                unreadable.readable();
                key
            }
            // `#3063`: the window changed size while the menu was up. The rows were cut once, before
            // the loop, so a shrink wrapped them and `count_lines` then moved up fewer rows than it
            // had drawn — stale menu lines left above the prompt, on the one screen that decides
            // whether a dangerous call runs. Cut them again for the new width and draw.
            Waited::Resized(w) => {
                unreadable.readable();
                width = (w as usize).max(20);
                // `summary` here is the parameter, not the row: re-cutting from the row would cut
                // an already-cut string and lose the tail for good.
                (header, summary_row, rows, hint) = menu_text(tool, summary, width);
                continue;
            }
            // `#3048`: the run was stopped while the menu was up. Leave through `Restore` — raw
            // mode off, cursor back — and tell the caller so it does not fall back to a line
            // prompt that would block in `read_line` with the shell still raw.
            Waited::Stopped => return MenuOutcome::Stopped,
            Waited::Unreadable => {
                if unreadable.failed() {
                    return MenuOutcome::Unreadable;
                }
                continue;
            }
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match menu_key(&key, &mut selected) {
            Some(choice) => break choice,
            None => continue,
        }
    };

    // Leave the answer behind, the way a printed prompt would have.
    // `#2278`: the header is the one already cut to the window, and the verdict is cut with it, so
    // the line this leaves in the scrollback is a line and not a wrap.
    let verdict = match choice {
        Choice::Once => style.green("allow once"),
        // `#2206`: the same name, escaped the same way as the row that was chosen.
        Choice::Session => style.green(&one_line(
            &format!("allowed {} for this session", ui::sanitize(tool, false)),
            width.saturating_sub(2),
        )),
        // `#2996`: it says what it did, which is leave something behind.
        Choice::Always => style.green("allowed always"),
        Choice::Deny => style.red("deny"),
    };
    let _ = write!(
        err,
        "\x1b[{drawn}A\x1b[J{} {} {}\r\n",
        style.yellow("?"),
        style.bold(&header),
        verdict
    );
    drop(restore);
    let _ = write!(err, "{}", cursor::Show);
    let _ = err.flush();
    MenuOutcome::Chose(choice)
}

/// What the menu produced (`#3048`).
///
/// A `Choice` is the answer; the other two are the ways out that are not one, and they are not the
/// same thing: an unreadable terminal lets the caller fall back to the plain `[y/s/N]` line, while
/// a stopped run must not — falling back would block in `read_line` after the run was cancelled and
/// leave the shell it was typed in raw.
enum MenuOutcome {
    Chose(Choice),
    /// The run was asked to stop while the menu was up.
    Stopped,
    /// Raw mode would not take, or the terminal gave up answering.
    Unreadable,
}

/// Restores the terminal however the menu is left, panics included.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = ratatui::crossterm::terminal::disable_raw_mode();
        // `#590`: the cursor is hidden before the first read and shown again on the way out of the
        // normal path only. Three unreadable events, a `?` on the way out, or a panic left it
        // hidden for the rest of the session — and after exit, in a shell that never asks for it
        // back. `Show` is idempotent, so the normal path's own write costs nothing.
        let _ = write!(std::io::stderr(), "{}", ratatui::crossterm::cursor::Show);
    }
}

fn count_lines(block: &str) -> usize {
    block.matches("\r\n").count()
}

/// The menu's words, cut to the one row each of them is drawn on.
///
/// `#2278`: a redraw moves up `count_lines(&block)` rows and clears to the end of the screen, so
/// every row in the block has to cost exactly one terminal line. Only the summary was cut before
/// (`#1416`), which left the `Allow <tool>?` header, the `Allow <tool> for this session` row and the
/// footer hint free to wrap: a tool name from an MCP server, or a pane 20–37 cells wide, made the
/// block under-count itself and left stale menu lines above the prompt on every keypress.
///
/// Cut against what the row has left after its own gutter — `"? "` on the header, `"  › "` (or four
/// spaces) on a choice, two spaces on the hint — because the gutter is drawn outside the text and
/// counts against the width just the same.
fn menu_text(tool: &str, summary: &str, width: usize) -> (String, String, Vec<String>, String) {
    let header = one_line(
        &format!("Allow {}?", ui::sanitize(tool, false)),
        width.saturating_sub(2),
    );
    let summary = one_line(&ui::sanitize(summary, false), width.saturating_sub(4));
    let rows = Choice::ALL
        .iter()
        .map(|c| one_line(&c.label(tool), width.saturating_sub(4)))
        .collect();
    let hint = one_line(
        "↑↓ move · enter confirm · esc deny",
        width.saturating_sub(2),
    );
    (header, summary, rows, hint)
}

/// The second line and beyond never fit a menu: keep the head, say it was cut.
///
/// Measured and cut in terminal cells (`#1416`), because that is what the menu row costs: a summary
/// of CJK paths is one cell per glyph but two per `char`, so a `char` count cut it too late and the
/// wrapped row made `count_lines` under-count the block — leaving stale menu lines above the prompt
/// on the next keypress redraw. The cut itself is `split_at_cells`, the same walk the transcript
/// truncates with, so a cluster is never halved here either (`#1413`).
fn one_line(text: &str, width: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if UnicodeWidthStr::width(flat.as_str()) > width {
        let (head, _) = crate::tui::view::split_at_cells(&flat, width.saturating_sub(1));
        format!("{head}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#2825`: a non-interactive read with nobody at the keyboard is bounded. `TtyApprover::ask`
    /// awaited `question_line` with no deadline at all, so an open pipe that sent nothing hung
    /// `eclipse run` forever inside `read_line` instead of declining after `APPROVAL_READ_TIMEOUT`
    /// — the exact hang `#2650` fixed in `decide` and left in `ask`.
    #[tokio::test]
    async fn a_non_interactive_read_is_given_up_on_and_an_interactive_one_is_not() {
        // A read that never answers, and a deadline short enough to test.
        let never = std::future::pending::<u8>();
        assert!(
            bounded(false, std::time::Duration::from_millis(20), never)
                .await
                .is_none(),
            "a silent non-interactive read is given up on, not waited on for ever"
        );
        // With something at the keyboard the same read waits as long as it takes: the deadline is
        // for the case where nobody is there, and an interactive prompt must not time out.
        let answers = async { 7u8 };
        assert_eq!(
            bounded(true, std::time::Duration::from_millis(20), answers).await,
            Some(7),
            "an interactive read is not bounded"
        );
        // And a non-interactive read that does answer is taken, not cut short.
        let answers = async { 7u8 };
        assert_eq!(
            bounded(false, std::time::Duration::from_secs(5), answers).await,
            Some(7),
            "a read that answers inside the deadline is taken"
        );
    }

    /// `#1607`: `Allow <tool> for this session` is the gate's answer to the judge too.
    #[test]
    fn the_session_answer_is_the_gates_answer_to_the_judge() {
        let session = SessionAllows::new();
        let gate = TtyApprover::new(Style::plain(), session.clone());
        assert!(
            !gate.allowed("shell"),
            "nothing is allowed before it is said"
        );
        session.insert("shell");
        assert!(gate.allowed("shell"), "and then it is, for this session");
        assert!(!gate.allowed("patch"), "one tool at a time");
    }

    /// `#2996`: an `Always` answer records one narrow entry, and that entry is what the gate reads
    /// — a `shell` grant answers one program and not the shell, and a widening is refused with the
    /// reason rather than stored.
    #[test]
    fn the_always_answer_records_a_grant_that_answers_the_next_run() {
        let always = AlwaysAllows::new();
        let gate =
            TtyApprover::new(Style::plain(), SessionAllows::new()).with_always(always.clone());
        assert!(
            !gate.allowed("web_search"),
            "nothing is allowed before it is said"
        );

        assert_eq!(always.record("web_search", None).unwrap(), "web_search");
        assert!(
            gate.allowed("web_search"),
            "the durable grant is the gate's answer to the judge too"
        );
        assert!(!gate.allowed("fetch"), "one tool at a time");

        // A `shell` grant names the program.
        assert_eq!(
            always.record("shell", Some("date +%Y")).unwrap(),
            "shell:date"
        );
        assert!(always.contains("shell", Some("date -u")));
        assert!(
            !always.contains("shell", Some("rm -rf build")),
            "a grant for `date` is not a grant for the shell"
        );

        // The widening kinds are refused, and nothing is stored for them.
        assert!(always.record("shell", Some("python3 x.py")).is_err());
        assert!(!always.contains("shell", Some("python3 x.py")));
        assert!(always.record("script", None).is_err());
        assert!(always.record("execute_code", None).is_err());
        assert_eq!(
            always.entries(),
            vec!["web_search".to_string(), "shell:date".to_string()],
            "exactly what was granted, and nothing from the refusals"
        );

        // `shell_allowlist` is never what an `Always` writes: this type holds the entries and there
        // is no config field behind it yet.
        assert!(always.entries().iter().all(|e| e != "shell_allowlist"));
    }

    /// `#2996`'s key, `[tools] always_allow`, landed in the 0.42.0 release commit: what one run
    /// wrote is what the next run's gate starts from, and a hand-edited widening in that key
    /// grants nothing. Red with the call site left at `AlwaysAllows::new()`: the gate refused a
    /// tool the config had already granted.
    #[test]
    fn a_grant_in_the_config_answers_the_next_run_and_a_widening_in_it_grants_nothing() {
        let cfg = eclipse_core::config::Config::from_toml_str(
            "[tools]\nalways_allow = [\"web_search\", \"shell:date\", \"shell\", \"script\"]\n",
        )
        .expect("a config naming the key");
        let always = AlwaysAllows::from_entries(cfg.tools.always_allow.clone());
        let gate =
            TtyApprover::new(Style::plain(), SessionAllows::new()).with_always(always.clone());
        assert!(
            gate.allowed("web_search"),
            "the grant the file carries answers this run"
        );
        assert!(!gate.allowed("fetch"), "one tool, not every tool");
        // The two widenings a hand edit could write grant nothing: a bare `shell` and `script`.
        assert!(
            !always.contains("shell", Some("rm -rf x")),
            "a bare `shell` entry in the file grants no program"
        );
        assert!(
            always.contains("shell", Some("date -u")),
            "the `shell:date` entry is the one that grants `date`"
        );
        assert!(
            !always.contains("script", None),
            "a `script` grant grants nothing"
        );
    }

    /// `#2996`: the command a grant is recorded from is the one in the call's own arguments — not
    /// the summary, which is a sentence for a person to read.
    #[test]
    fn the_command_is_read_out_of_the_calls_arguments() {
        let call = Pending::new(
            "c1",
            "shell",
            "run `date +%Y`".to_string(),
            serde_json::json!({"command": "date +%Y"}).to_string(),
        );
        assert_eq!(shell_command(&call).as_deref(), Some("date +%Y"));
        // The summary's own words would have made a grant for `run`.
        let other = Pending::new(
            "c2",
            "web_search",
            "search: rm -rf".to_string(),
            serde_json::json!({"query": "rm -rf"}).to_string(),
        );
        assert_eq!(shell_command(&other), None, "only `shell` has a command");
    }

    /// `#1059`: an answer on a pipe is the answer, even when the process also has a terminal.
    #[test]
    fn a_piped_answer_is_taken_before_the_terminal_is_asked() {
        let mut piped: &[u8] = b"s\n";
        let mut tty = std::io::Cursor::new(b"y\n".to_vec());
        let terminal: &mut dyn std::io::BufRead = &mut tty;
        assert_eq!(
            answer_from(&mut piped, Some(terminal)).unwrap().as_deref(),
            Some("s\n")
        );
        assert_eq!(tty.position(), 0, "the terminal was never read");
    }

    /// `#594`: `eclipse run -` has taken stdin to EOF, so the gate falls through to `/dev/tty`.
    #[test]
    fn an_empty_pipe_falls_through_to_the_terminal() {
        let mut piped: &[u8] = b"";
        let mut tty: &[u8] = b"y\n";
        assert_eq!(
            answer_from(&mut piped, Some(&mut tty)).unwrap().as_deref(),
            Some("y\n")
        );
    }

    /// `#869`: no pipe and no terminal is nobody, not a blank line read as "enter alone".
    #[test]
    fn no_input_and_no_terminal_reads_as_no_answer() {
        let mut piped: &[u8] = b"";
        assert_eq!(answer_from(&mut piped, None).unwrap(), None);
    }

    #[test]
    fn the_plain_prompt_reads_the_three_answers_and_defaults_to_no() {
        assert_eq!(Choice::from_line("y\n"), Choice::Once);
        assert_eq!(Choice::from_line(" YES "), Choice::Once);
        assert_eq!(Choice::from_line("s"), Choice::Session);
        assert_eq!(Choice::from_line("session"), Choice::Session);
        assert_eq!(Choice::from_line("n"), Choice::Deny);
        // Anything unrecognised, including an empty line, is a refusal.
        for other in ["", "\n", "maybe", "yes please", "0"] {
            assert_eq!(Choice::from_line(other), Choice::Deny, "{other:?}");
        }
    }

    /// A terminal that stops answering must not spin: the menu gives up after a short run of
    /// failures and leaves it to the line prompt, and one good key means it was a hiccup.
    #[test]
    fn a_terminal_that_stops_answering_is_given_up_on_but_hiccups_are_not() {
        let mut streak = Unreadable::default();
        assert!(!streak.failed(), "one failure is not a verdict");
        assert!(!streak.failed(), "nor two");
        assert!(streak.failed(), "three in a row and the menu stops");

        // A key in between resets the count: a resize during a prompt is not a broken terminal.
        let mut streak = Unreadable::default();
        for _ in 0..10 {
            assert!(!streak.failed());
            assert!(!streak.failed());
            streak.readable();
        }
    }

    #[test]
    fn the_menu_starts_on_deny_and_names_the_answer_per_tool() {
        assert_eq!(Choice::ALL[Choice::default_index()], Choice::Deny);
        assert_eq!(Choice::Once.label("shell"), "Allow once");
        assert_eq!(
            Choice::Session.label("shell"),
            "Allow shell for this session"
        );
        assert_eq!(Choice::Deny.label("shell"), "Deny");
    }

    /// `#2206`: a tool name is model- or plugin-supplied, so the menu row that repeats it is
    /// escaped like the question above it — a `\r` there could make the row read as another.
    #[test]
    fn a_tool_name_in_the_session_row_is_escaped() {
        let row = Choice::Session.label("evil\x1b[2K\rtool");
        assert!(!row.contains('\x1b') && !row.contains('\r'), "{row:?}");
        assert!(row.contains("\\u{1b}") && row.contains("\\r"), "{row:?}");
        assert!(row.ends_with("for this session"), "{row:?}");
    }

    #[test]
    fn a_session_answer_outlives_the_run_that_asked_for_it() {
        let allows = SessionAllows::new();
        assert!(!allows.contains("shell"));
        let cloned = allows.clone();
        allows.insert("shell");
        assert!(
            cloned.contains("shell"),
            "the clone shares the set — that is the point"
        );
        assert!(!cloned.contains("write_file"), "per tool, not per session");
    }

    #[test]
    fn a_long_summary_is_flattened_and_cut() {
        let cut = one_line("write\n   a   file\twith content", 12);
        assert!(!cut.contains('\n'), "{cut}");
        assert!(cut.ends_with('…'), "{cut}");
        assert_eq!(cut.chars().count(), 12);
        assert_eq!(one_line("short", 40), "short");
    }

    /// `#1416`: the menu draws the summary on one row, so the cut is measured in the cells that row
    /// costs. Five CJK glyphs are five `char`s and ten cells: a `char` count said it fitted in five
    /// and the terminal wrapped it, which under-counted the drawn block and left stale menu lines
    /// above the prompt on the next redraw.
    #[test]
    fn a_wide_summary_is_cut_to_the_cells_the_row_has() {
        let cut = one_line("日本語です", 5);
        assert_eq!(UnicodeWidthStr::width(cut.as_str()), 5, "{cut:?}");
        assert_eq!(cut, "日本…");
        // A summary that fits in cells is returned whole, whatever its `char` count.
        assert_eq!(one_line("日本語", 6), "日本語");
    }

    /// `#2278`: the redraw moves up the rows `count_lines` counted, so a row that wraps is a row
    /// that leaves a stale line above the prompt. Every row — the `Allow <tool>?` header, the
    /// session row that repeats the name, and the 38-cell footer hint — fits the window it is
    /// drawn in, however long the tool name and however narrow the pane.
    #[test]
    fn every_menu_row_is_cut_to_the_terminal_width() {
        let tool = "mcp__eclipse_audit_server__read_the_whole_issue_tracker_and_summarise_it";
        let summary = "fetch https://example.invalid/a/very/long/path/that/also/does/not/fit";
        for width in [20usize, 37, 53, 80] {
            let (header, summary, rows, hint) = menu_text(tool, summary, width);
            assert_eq!(rows.len(), Choice::ALL.len(), "one row per answer");
            for row in rows.iter().chain([&header, &summary, &hint]) {
                assert!(!row.contains('\n') && !row.contains('\r'), "{row:?}");
                assert!(
                    UnicodeWidthStr::width(row.as_str()) <= width,
                    "{width} cells could not hold {row:?}"
                );
            }
        }
        // A name and a window that fit are still drawn as they are, not decorated with an ellipsis.
        let (header, _, rows, hint) = menu_text("shell", "ok", 80);
        assert_eq!(header, "Allow shell?");
        assert_eq!(rows[1], "Allow shell for this session");
        assert!(!hint.ends_with('…'), "{hint:?}");
    }

    /// `#714`: what a typed line means at the REPL's prompt. A number is the row it names, a label
    /// typed in full is that label, and anything else is the person's own words — never option 1.
    #[test]
    fn a_typed_line_names_a_row_a_label_or_the_persons_own_answer() {
        use eclipse_core::question::{Answer, Asked};
        let asked = Asked::parse(&serde_json::json!({
            "question": "Which crate owns the retry?",
            "options": [
                { "label": "eclipse-core" },
                { "label": "eclipse-gateway" },
            ],
        }))
        .unwrap();

        assert_eq!(
            read_answer(&asked, "2\n"),
            Answer::Answered(vec!["eclipse-gateway".into()])
        );
        assert_eq!(
            read_answer(&asked, "1.\n"),
            Answer::Answered(vec!["eclipse-core".into()])
        );
        assert_eq!(
            read_answer(&asked, "ECLIPSE-GATEWAY\n"),
            Answer::Answered(vec!["eclipse-gateway".into()]),
            "a label typed as a word is that row"
        );
        assert_eq!(
            read_answer(&asked, "neither, it is in the proxy\n"),
            Answer::Answered(vec!["neither, it is in the proxy".into()]),
            "words the model never offered are an answer, not a refusal"
        );
        assert_eq!(
            read_answer(&asked, "\n"),
            Answer::Declined("declined at the prompt".into()),
            "enter alone declines, and never picks the first row"
        );
        // A number outside the list is not a row: it is the person's words, which is still better
        // than answering with something they did not choose.
        assert_eq!(
            read_answer(&asked, "7\n"),
            Answer::Answered(vec!["7".into()])
        );
    }

    /// `#3048`: a prompt that is waiting for a key has to see that the run was stopped, or the
    /// terminal stays in raw mode — the menu with the cursor hidden — until somebody presses a key
    /// after the process was told to go. `event::read()` cannot be interrupted, so the wait is in
    /// slices with the flag read in between; this is that read.
    #[test]
    fn a_stopped_run_does_not_leave_the_prompt_waiting_for_a_key() {
        assert!(
            matches!(wait_for_key(|| true), Waited::Stopped),
            "a cancelled run has to leave the prompt at once, not wait for a keypress"
        );
        // And a flag that is not set is not a stop: the wait is the ordinary one, which is what
        // `event::poll` decides — asserted through the approver that carries the flag.
        let gate = TtyApprover::new(Style::plain(), SessionAllows::new());
        assert!(
            !gate.stopped(),
            "a gate with no cancel token, or an uncancelled one, is not stopped"
        );
        let cancel = eclipse_core::cancel::Cancel::new();
        let gate = gate.with_cancel(cancel.clone());
        assert!(!gate.stopped(), "nothing has cancelled it yet");
        cancel.cancel();
        assert!(gate.stopped(), "and now the run is stopped");
    }

    /// A `multi` question takes several numbers and says so; a single one takes exactly one.
    #[test]
    fn only_a_multi_question_takes_more_than_one_number() {
        use eclipse_core::question::{Answer, Asked};
        let single = Asked::parse(&serde_json::json!({
            "question": "Which one?",
            "options": [{ "label": "a" }, { "label": "b" }],
        }))
        .unwrap();
        assert_eq!(
            read_answer(&single, "1 2\n"),
            Answer::Answered(vec!["1 2".into()])
        );

        let multi = Asked::parse(&serde_json::json!({
            "question": "Which ones?",
            "options": [{ "label": "a" }, { "label": "b" }],
            "multi": true,
        }))
        .unwrap();
        assert_eq!(
            read_answer(&multi, "1, 2\n"),
            Answer::Answered(vec!["a".into(), "b".into()])
        );
    }

    /// `#3047`: `Ctrl-Y` is yank and `Alt-Y` is an Esc prefix; neither is an answer to a card, and
    /// neither is `Alt-2`. The TUI's own card was guarded by `#995` — this is the plain REPL's
    /// menu, which was missed, and where the same stray key settled a dangerous call.
    #[test]
    fn a_modified_answer_key_does_not_answer_the_plain_menus_card() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let key = |code: KeyCode, modifiers: KeyModifiers| KeyEvent::new(code, modifiers);
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;

        // A modified answer key decides nothing, and leaves the selection where it was.
        for (code, modifiers) in [
            (KeyCode::Char('y'), ctrl),
            (KeyCode::Char('y'), alt),
            (KeyCode::Char('Y'), ctrl),
            (KeyCode::Char('n'), ctrl),
            (KeyCode::Char('n'), alt),
            (KeyCode::Char('1'), ctrl),
            (KeyCode::Char('1'), alt),
            (KeyCode::Char('2'), alt),
            (KeyCode::Char('3'), ctrl),
            (KeyCode::Char('j'), ctrl),
            (KeyCode::Char('k'), alt),
        ] {
            let mut selected = Choice::default_index();
            assert_eq!(
                menu_key(&key(code, modifiers), &mut selected),
                None,
                "{code:?} with {modifiers:?} answered the card"
            );
            assert_eq!(
                selected,
                Choice::default_index(),
                "{code:?} with {modifiers:?} moved the selection off the default"
            );
        }

        // The plain keys still do what the footer promises — and `Shift`, which is a `Y`/`N` and
        // not a stray key, still answers.
        let mut selected = Choice::default_index();
        assert_eq!(
            menu_key(&key(KeyCode::Char('y'), none), &mut selected),
            Some(Choice::Once)
        );
        assert_eq!(
            menu_key(&key(KeyCode::Char('Y'), KeyModifiers::SHIFT), &mut selected),
            Some(Choice::Once)
        );
        assert_eq!(
            menu_key(&key(KeyCode::Char('n'), none), &mut selected),
            Some(Choice::Deny)
        );
        assert_eq!(
            menu_key(&key(KeyCode::Char('2'), none), &mut selected),
            Some(Choice::Session)
        );
        assert_eq!(
            menu_key(&key(KeyCode::Char('1'), none), &mut selected),
            Some(Choice::Once)
        );
        assert_eq!(
            menu_key(&key(KeyCode::Char('3'), none), &mut selected),
            Some(Choice::Always),
            "`#2996`: the digits name the rows in the order the menu draws them"
        );
        assert_eq!(
            menu_key(&key(KeyCode::Char('4'), none), &mut selected),
            Some(Choice::Deny)
        );
        // `Ctrl-C`/`Ctrl-D` still mean deny; the cursor keys and `j`/`k` still move.
        assert_eq!(
            menu_key(&key(KeyCode::Char('c'), ctrl), &mut selected),
            Some(Choice::Deny)
        );
        assert_eq!(
            menu_key(&key(KeyCode::Char('d'), ctrl), &mut selected),
            Some(Choice::Deny)
        );
        let before = selected;
        assert_eq!(
            menu_key(&key(KeyCode::Char('j'), none), &mut selected),
            None
        );
        assert_eq!(selected, (before + 1) % Choice::ALL.len());
        assert_eq!(
            menu_key(&key(KeyCode::Char('k'), none), &mut selected),
            None
        );
        assert_eq!(selected, before);
        assert_eq!(
            menu_key(&key(KeyCode::Enter, none), &mut selected),
            Some(Choice::ALL[before])
        );
    }
}
