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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Once,
    Session,
    Deny,
}

impl Choice {
    /// In the order the menu shows them, with the safe one last so the cursor can rest there.
    pub const ALL: [Choice; 3] = [Choice::Once, Choice::Session, Choice::Deny];

    pub fn label(&self, tool: &str) -> String {
        match self {
            Choice::Once => "Allow once".to_string(),
            // `#2206`: the name comes from a plugin or an MCP server, so the row that repeats it is
            // escaped like the question above it — a `\r` or an ANSI sequence here could make the
            // safe row read as the selected one, in the menu that decides a dangerous call.
            Choice::Session => format!("Allow {} for this session", ui::sanitize(tool, false)),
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

/// Asks on the terminal, with a menu when there is a person to drive it.
pub struct TtyApprover {
    style: Style,
    session: SessionAllows,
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
        Self { style, session }
    }
}

#[async_trait::async_trait]
impl Approver for TtyApprover {
    async fn decide(&self, call: &Pending) -> Decision {
        let (tool, summary) = (call.tool.as_str(), call.summary.as_str());
        if self.session.contains(tool) {
            return Decision::Allow;
        }
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        let tool_owned = tool.to_string();
        let summary_owned = summary.to_string();
        let style = self.style;
        let read = tokio::task::spawn_blocking(move || {
            if interactive {
                menu(&style, &tool_owned, &summary_owned)
                    // A terminal that cannot be put in raw mode is not a reason to refuse:
                    // ask the plain question instead.
                    .or_else(|| line_prompt(&style, &tool_owned, &summary_owned))
            } else {
                line_prompt(&style, &tool_owned, &summary_owned)
            }
        });
        // `#2650`: an interactive prompt waits for the person as long as it takes — there *is*
        // someone at the keyboard. A non-interactive read has nobody: a pipe that stays open and
        // silent used to hang `eclipse run` forever instead of parking the call. The read itself
        // cannot be interrupted (a blocking `read_line` in a pool thread), so the *await* is what
        // is bounded — the run stops here and the call is recorded undecided, exit 3.
        let choice = match bounded(interactive, APPROVAL_READ_TIMEOUT, read).await {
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
        };

        // `#869`: no answer at all — the input ended, or there was never a keyboard — is not a
        // refusal. The call is recorded undecided and the run stops (exit 3), the same shape a
        // background run takes, so a script cannot be told a person refused something.
        let Some(choice) = choice else {
            return Decision::Defer;
        };

        if choice == Choice::Session {
            self.session.insert(tool);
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
    fn allowed(&self, tool: &str) -> bool {
        self.session.contains(tool)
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
        tokio::task::spawn_blocking(move || secret_line(&style, &asked))
            .await
            .unwrap_or_else(|_| {
                eclipse_core::question::SecretAnswer::Declined(
                    "the password prompt could not be read in this run".to_string(),
                )
            })
    }
}

/// `#2407`: read one secret line with the echo off — dots for each character, nothing kept.
fn secret_line(
    style: &Style,
    asked: &eclipse_core::question::SecretAsked,
) -> eclipse_core::question::SecretAnswer {
    use eclipse_core::question::SecretAnswer;
    use ratatui::crossterm::{
        event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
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
        match event::read() {
            Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => match key.code {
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
            },
            Ok(_) => {}
            Err(_) => {
                return SecretAnswer::Declined(
                    "the terminal stopped answering the password prompt".to_string(),
                )
            }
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
        KeyCode::Char('3') if plain_char => Some(Choice::Deny),
        KeyCode::Char('c') | KeyCode::Char('d')
            if key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            Some(Choice::Deny)
        }
        _ => None,
    }
}

/// Draw the menu, read keys until one is confirmed. `None` means the terminal would not
/// co-operate and the caller should fall back to the line prompt.
fn menu(style: &Style, tool: &str, summary: &str) -> Option<Choice> {
    use ratatui::crossterm::{
        cursor,
        event::{self, Event, KeyEventKind},
        terminal,
    };

    terminal::enable_raw_mode().ok()?;
    let restore = Restore;
    let mut err = std::io::stderr();
    let _ = write!(err, "{}", cursor::Hide);
    let _ = err.flush();

    // A window that reports no size (a bare PTY, some multiplexer panes) still needs a width
    // to cut against: 80 is the conventional guess and beats drawing nothing.
    let width = terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(80)
        .max(20);
    let (header, summary, rows, hint) = menu_text(tool, summary, width);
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
        block.push_str(&format!("  {}\r\n\r\n", style.dim(&summary)));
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

        let key = match event::read() {
            Ok(Event::Key(key)) => {
                unreadable.readable();
                key
            }
            // Not a key event (a resize, focus, paste): nothing to decide, ask again.
            Ok(_) => continue,
            Err(_) => {
                if unreadable.failed() {
                    return None;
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
    Some(choice)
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
