//! What the TUI holds: the transcript, the composer, the readout, and the pending approval.
//!
//! No terminal I/O lives here, so all of it is testable without a terminal: keys go in
//! through [`App::on_key`] and events through [`App::on_event`], and the view renders the
//! result. That split is what keeps the drawing code honest.

use crate::approve::Choice;
use crate::status::{self, Status};
use eclipse_core::usage::TurnUsage;
use eclipse_core::AgentEvent;

/// One entry in the scrollback.
#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    /// The pane the interface opens on. Drawn once and then scrolled past like anything else —
    /// it is a `Block`, not a separate layout region, because a header that never scrolls eats
    /// the screen on a short terminal.
    ///
    /// It carries facts, not a pre-rendered picture: the width is not known until drawing, and a
    /// banner that cannot reflow is a banner that wraps into nonsense at 80 columns.
    Welcome(Welcome),
    User(String),
    /// Assistant text. `done` is false while deltas are still arriving, which is what the
    /// spinner and the composer lock key off.
    Reply {
        text: String,
        done: bool,
    },
    Tool {
        name: String,
        args: String,
        state: ToolState,
        output: String,
    },
    Note {
        kind: NoteKind,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Ok,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    Info,
    Warn,
    Error,
}

/// What the agent is doing right now, for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Requesting,
    Streaming,
    Tool(String),
}

/// A tool waiting for a decision. The reply channel is how the approval reaches the
/// runtime: the run is parked inside `Approver::approve` until the key arrives.
pub struct Approval {
    pub tool: String,
    pub summary: String,
    /// Which of the three answers the cursor is on.
    pub choice: Choice,
    pub reply: tokio::sync::oneshot::Sender<Choice>,
}

impl Approval {
    pub fn new(tool: String, summary: String, reply: tokio::sync::oneshot::Sender<Choice>) -> Self {
        Self {
            tool,
            summary,
            // The cursor rests on Deny: an accidental Enter must not run a command.
            choice: Choice::Deny,
            reply,
        }
    }

    /// Move the cursor, wrapping at both ends.
    pub fn move_by(&mut self, step: isize) {
        let n = Choice::ALL.len() as isize;
        let at = Choice::ALL
            .iter()
            .position(|c| *c == self.choice)
            .unwrap_or(Choice::ALL.len() - 1) as isize;
        let next = (at + step).rem_euclid(n) as usize;
        self.choice = Choice::ALL[next];
    }
}

/// What a key press asks the event loop to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// Send this text to the model.
    Submit(String),
    /// Stop the run in flight; the prompt stays in the session.
    CancelRun,
    Quit,
    /// A slash command the loop handles; carries the command word.
    Command(String),
}

#[derive(Debug, Default)]
pub struct History {
    entries: Vec<String>,
    /// Where up/down currently is; `None` means "at the line being written".
    at: Option<usize>,
    draft: String,
}

impl History {
    pub fn push(&mut self, line: &str) {
        if line.trim().is_empty() || self.entries.last().map(String::as_str) == Some(line) {
            return;
        }
        self.entries.push(line.to_string());
    }

    #[cfg(test)]
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    fn previous(&mut self, current: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let next = match self.at {
            None => {
                self.draft = current.to_string();
                self.entries.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.at = Some(next);
        Some(self.entries[next].clone())
    }

    fn next(&mut self) -> Option<String> {
        let at = self.at?;
        if at + 1 >= self.entries.len() {
            self.at = None;
            return Some(std::mem::take(&mut self.draft));
        }
        self.at = Some(at + 1);
        Some(self.entries[at + 1].clone())
    }

    fn reset(&mut self) {
        self.at = None;
        self.draft.clear();
    }
}

pub struct App {
    pub blocks: Vec<Block>,
    pub input: String,
    /// Cursor position in `input`, as a character index.
    pub cursor: usize,
    pub history: History,
    /// Lines scrolled up from the tail; 0 means following the conversation.
    pub scroll: usize,
    pub follow: bool,
    pub status: Status,
    pub activity: Activity,
    pub approval: Option<Approval>,
    pub running: bool,
    pub session: Option<String>,
    pub profile: Option<String>,
    pub model: String,
    /// What the endpoint last said it serves; empty until `/model` asks.
    pub models: Vec<String>,
    pub workspace: String,
    pub quit: bool,
    /// Increments on every event, so the spinner has something to turn with.
    pub ticks: u64,
    /// Set when the last run failed, so the composer keeps the text that failed.
    pub last_error: Option<String>,
}

/// What the opening pane says. Every field is something the agent actually knows — a banner
/// that invents a "skills" section before skills exist is a lie on the first screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub version: String,
    pub model: String,
    pub endpoint: String,
    pub profile: Option<String>,
    pub workspace: String,
    /// Advertised tools, grouped by where they came from: `builtin`, `plugin:<name>`,
    /// `skill:<name>`. The labels come from `ToolSource::label`, so a new source appears here
    /// without this type changing.
    pub groups: Vec<(String, Vec<String>)>,
}

impl Welcome {
    /// The number of tools actually offered to the model, not the number registered.
    pub fn tool_count(&self) -> usize {
        self.groups.iter().map(|(_, names)| names.len()).sum()
    }
}

impl App {
    pub fn new(status: Status, model: &str, workspace: &str, profile: Option<String>) -> Self {
        Self {
            blocks: Vec::new(),
            input: String::new(),
            cursor: 0,
            history: History::default(),
            scroll: 0,
            follow: true,
            session: status.session.clone(),
            status,
            activity: Activity::Idle,
            approval: None,
            running: false,
            profile,
            model: model.to_string(),
            models: Vec::new(),
            workspace: workspace.to_string(),
            quit: false,
            ticks: 0,
            last_error: None,
        }
    }

    /// What the endpoint said it serves, kept so `/model 2` means something.
    pub fn set_models(&mut self, models: Vec<String>) {
        if models.is_empty() {
            self.note(
                NoteKind::Warn,
                "the endpoint named no models; set `[provider] model` by hand",
            );
            self.models.clear();
            return;
        }
        let listing = models
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let here = if *m == self.model { "*" } else { " " };
                format!("{here} {}) {m}", i + 1)
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.note(
            NoteKind::Info,
            format!("{listing}\n\n/model <number or name> to switch (this session)"),
        );
        self.models = models;
    }

    /// A number from the last listing, or an exact name.
    pub fn resolve_model(&self, arg: &str) -> Option<String> {
        if let Ok(n) = arg.parse::<usize>() {
            if let Some(name) = self.models.get(n.saturating_sub(1)) {
                return Some(name.clone());
            }
        }
        self.models.iter().find(|m| *m == arg).cloned()
    }

    /// The name in the header is the model that will answer next; keep it honest.
    pub fn set_model_name(&mut self, name: &str) {
        self.model = name.to_string();
    }

    pub fn note(&mut self, kind: NoteKind, text: impl Into<String>) {
        self.blocks.push(Block::Note {
            kind,
            text: text.into(),
        });
        self.tail();
    }

    /// True while a run is in flight: the composer refuses new prompts then, because the
    /// session is being written to by the run.
    pub fn busy(&self) -> bool {
        self.running
    }

    fn tail(&mut self) {
        if self.follow {
            self.scroll = 0;
        }
    }

    /// Fold a runtime event into state. Every arm must be quiet: a run emits hundreds of
    /// deltas and the terminal is redrawn on the loop's schedule, not per event.
    pub fn on_event(&mut self, event: AgentEvent) {
        self.ticks = self.ticks.wrapping_add(1);
        match event {
            AgentEvent::Delta(text) => {
                self.activity = Activity::Streaming;
                match self.blocks.last_mut() {
                    Some(Block::Reply {
                        text: t,
                        done: false,
                    }) => t.push_str(&text),
                    _ => self.blocks.push(Block::Reply { text, done: false }),
                }
                self.tail();
            }
            AgentEvent::Message(text) => {
                // The complete text supersedes whatever the deltas assembled.
                match self.blocks.last_mut() {
                    Some(Block::Reply { text: t, done }) => {
                        *t = text;
                        *done = true;
                    }
                    _ => self.blocks.push(Block::Reply { text, done: true }),
                }
                self.activity = Activity::Requesting;
                self.tail();
            }
            AgentEvent::ToolCall { name, arguments } => {
                self.activity = Activity::Tool(name.clone());
                self.blocks.push(Block::Tool {
                    name,
                    args: arguments,
                    state: ToolState::Running,
                    output: String::new(),
                });
                self.tail();
            }
            AgentEvent::ToolResult {
                name,
                output,
                is_error,
            } => {
                // Match the newest running call of that name: several may share a name.
                let target = self.blocks.iter().position(|b| {
                    matches!(b, Block::Tool { name: n, state: ToolState::Running, .. } if *n == name)
                });
                if let Some(i) = target {
                    if let Block::Tool {
                        state, output: o, ..
                    } = &mut self.blocks[i]
                    {
                        *state = if is_error {
                            ToolState::Failed
                        } else {
                            ToolState::Ok
                        };
                        *o = output;
                    }
                }
                self.activity = Activity::Requesting;
                self.tail();
            }
            AgentEvent::TurnStats {
                usage,
                context_tokens,
                budget_tokens,
            } => {
                self.status
                    .record_with_context(usage, context_tokens, budget_tokens);
            }
            AgentEvent::ContextTrimmed {
                turns,
                messages,
                summarized,
                summary_error,
                ..
            } => {
                let how = if summarized {
                    "summarised into memory"
                } else {
                    "left out"
                };
                let mut text =
                    format!("context: {turns} older turn(s), {messages} message(s) {how}");
                if let Some(e) = summary_error {
                    text.push_str(&format!(" (summary failed: {e})"));
                }
                self.note(NoteKind::Warn, text);
            }
        }
    }

    /// The run finished (or failed). Unlocks the composer.
    pub fn on_done(&mut self, outcome: Result<String, String>) {
        self.running = false;
        self.activity = Activity::Idle;
        if let Some(Block::Reply { done, .. }) = self
            .blocks
            .iter_mut()
            .rev()
            .find(|b| matches!(b, Block::Reply { .. }))
        {
            *done = true;
        }
        match outcome {
            Ok(id) => {
                self.session = Some(id);
                self.status.session = self.session.clone();
                self.last_error = None;
            }
            Err(e) => {
                self.note(NoteKind::Error, e.clone());
                self.last_error = Some(e);
            }
        }
        self.tail();
    }

    pub fn answer_approval(&mut self, choice: Choice) {
        if let Some(a) = self.approval.take() {
            // A closed receiver means the run was cancelled meanwhile: nothing to tell.
            let _ = a.reply.send(choice);
        }
    }

    /// The answer the cursor is on, without moving it.
    pub fn pending_choice(&self) -> Option<Choice> {
        self.approval.as_ref().map(|a| a.choice)
    }

    // ---- the composer -------------------------------------------------------------

    pub fn insert(&mut self, ch: char) {
        let at = self.byte_at(self.cursor);
        self.input.insert(at, ch);
        self.cursor += 1;
        self.history.reset();
    }

    pub fn insert_str(&mut self, s: &str) {
        let at = self.byte_at(self.cursor);
        self.input.insert_str(at, s);
        self.cursor += s.chars().count();
        self.history.reset();
    }

    fn byte_at(&self, chars: usize) -> usize {
        self.input
            .char_indices()
            .nth(chars)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len())
    }

    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        self.history.reset();
        text
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_at(self.cursor);
        let start = self.byte_at(self.cursor - 1);
        self.input.replace_range(start..end, "");
        self.cursor -= 1;
        self.history.reset();
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.input.chars().count() {
            return;
        }
        let start = self.byte_at(self.cursor);
        let end = self.byte_at(self.cursor + 1);
        self.input.replace_range(start..end, "");
        self.history.reset();
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        if self.cursor < self.input.chars().count() {
            self.cursor += 1;
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.input.chars().count();
    }

    pub fn kill_line(&mut self) {
        self.input.clear();
        self.cursor = 0;
    }

    pub fn earlier(&mut self) {
        if let Some(line) = self.history.previous(&self.input) {
            self.input = line;
            self.end();
        }
    }

    pub fn later(&mut self) {
        if let Some(line) = self.history.next() {
            self.input = line;
            self.end();
        }
    }

    /// Scroll the transcript up by `n` lines and stop following the tail.
    pub fn scroll_up(&mut self, n: usize) {
        self.follow = false;
        self.scroll = self.scroll.saturating_add(n);
    }

    pub fn scroll_down(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_sub(n);
        if self.scroll == 0 {
            self.follow = true;
        }
    }
}

/// Usage totals are rendered by the view; this keeps the arithmetic in one place.
pub fn cache_share(u: &TurnUsage) -> Option<f64> {
    let prompt = u.prompt_tokens?;
    let cached = u.cached_tokens?;
    if prompt == 0 {
        return None;
    }
    Some(cached as f64 / prompt as f64)
}

/// `12.3` for a token/s figure, `--` when the server said nothing we can divide by.
pub fn tokens_per_sec_text(u: &TurnUsage) -> String {
    match u.tokens_per_sec() {
        Some(t) => format!("{t:.0} t/s"),
        None => "--".to_string(),
    }
}

/// `$HOME/x` as `~/x`, cut to `room` characters. The header is one line and the workspace
/// is the least important thing on it.
pub fn short_path(path: &str, room: usize) -> String {
    let shown = match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    };
    if shown.chars().count() <= room {
        return shown;
    }
    // Keep the tail — the last directories identify a workspace better than the root does.
    let tail: String = shown
        .chars()
        .rev()
        .take(room.saturating_sub(2))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// The context line: used/budget, a bar, and the share. Honest about a missing budget.
pub fn context_text(status: &Status, width: usize) -> String {
    match (status.context_used(), status.budget) {
        (Some(used), budget) if budget > 0 => {
            let share = used as f64 / budget as f64;
            format!(
                "{}/{} {} {:.0}%",
                status::short_tokens(used as u64),
                status::short_tokens(budget as u64),
                status::bar(share, width),
                share * 100.0
            )
        }
        (Some(used), _) => format!("{} tokens", status::short_tokens(used as u64)),
        (None, b) if b > 0 => format!(
            "--/{} {}",
            status::short_tokens(b as u64),
            status::bar(0.0, width)
        ),
        (None, _) => "-- · no budget".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::new(Status::new("m", "h:1", 1000, "/w".into()), "m", "/w", None)
    }

    #[test]
    fn deltas_grow_one_reply_and_the_final_message_settles_it() {
        let mut a = app();
        a.on_event(AgentEvent::Delta("Hel".into()));
        a.on_event(AgentEvent::Delta("lo".into()));
        assert_eq!(
            a.blocks,
            [Block::Reply {
                text: "Hello".into(),
                done: false
            }]
        );
        assert_eq!(a.activity, Activity::Streaming);
        a.on_event(AgentEvent::Message("Hello there".into()));
        assert_eq!(
            a.blocks,
            [Block::Reply {
                text: "Hello there".into(),
                done: true
            }],
            "the complete text wins over the deltas, and settles the block"
        );
    }

    #[test]
    fn a_tool_call_opens_a_block_and_its_result_closes_it() {
        let mut a = app();
        a.on_event(AgentEvent::ToolCall {
            name: "read_file".into(),
            arguments: "{\"path\":\"x\"}".into(),
        });
        assert_eq!(a.activity, Activity::Tool("read_file".into()));
        a.on_event(AgentEvent::ToolResult {
            name: "read_file".into(),
            output: "contents".into(),
            is_error: false,
        });
        match &a.blocks[0] {
            Block::Tool {
                state,
                output,
                args,
                ..
            } => {
                assert_eq!(*state, ToolState::Ok);
                assert_eq!(output, "contents");
                assert_eq!(args, "{\"path\":\"x\"}");
            }
            other => panic!("expected a tool block, got {other:?}"),
        }
    }

    #[test]
    fn two_calls_of_the_same_tool_close_in_order() {
        let mut a = app();
        for _ in 0..2 {
            a.on_event(AgentEvent::ToolCall {
                name: "shell".into(),
                arguments: "{}".into(),
            });
        }
        a.on_event(AgentEvent::ToolResult {
            name: "shell".into(),
            output: "first".into(),
            is_error: false,
        });
        a.on_event(AgentEvent::ToolResult {
            name: "shell".into(),
            output: "second".into(),
            is_error: true,
        });
        let states: Vec<_> = a
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Tool { state, output, .. } => Some((*state, output.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            [
                (ToolState::Ok, "first".to_string()),
                (ToolState::Failed, "second".to_string())
            ],
            "the oldest running call is closed first, so a failure stays attached to its call"
        );
    }

    #[test]
    fn a_done_run_records_the_session_and_a_failure_does_not() {
        let mut a = app();
        a.running = true;
        a.on_done(Ok("s1".into()));
        assert_eq!(a.session.as_deref(), Some("s1"));
        assert!(!a.running);
        assert_eq!(a.activity, Activity::Idle);

        a.running = true;
        a.on_done(Err("boom".into()));
        assert_eq!(a.session.as_deref(), Some("s1"), "keeps the old session");
        assert!(a.last_error.is_some());
        assert!(matches!(
            a.blocks.last(),
            Some(Block::Note {
                kind: NoteKind::Error,
                ..
            })
        ));
    }

    #[test]
    fn stats_reach_the_readout() {
        let mut a = app();
        a.on_event(AgentEvent::TurnStats {
            usage: TurnUsage {
                prompt_tokens: Some(500),
                cached_tokens: Some(400),
                completion_tokens: Some(10),
                ..TurnUsage::default()
            },
            context_tokens: 500,
            budget_tokens: 1000,
        });
        assert_eq!(a.status.context_used(), Some(500));
        assert_eq!(a.status.budget, 1000);
        assert_eq!(a.status.totals.prompt_tokens, 500);
    }

    #[test]
    fn the_composer_tracks_a_char_cursor_not_a_byte_offset() {
        let mut a = app();
        a.insert_str("héllo");
        assert_eq!(a.cursor, 5);
        a.home();
        a.move_right();
        a.move_right();
        a.insert('X');
        assert_eq!(
            a.input, "héXllo",
            "inserting after a two-byte char must not split it"
        );
        a.backspace();
        assert_eq!(a.input, "héllo");
        a.delete();
        assert_eq!(a.input, "hélo");
    }

    #[test]
    fn history_walks_back_and_forward_and_restores_the_draft() {
        let mut h = History::default();
        h.push("one");
        h.push("two");
        assert_eq!(h.previous("draft"), Some("two".into()));
        assert_eq!(h.previous("two"), Some("one".into()));
        assert_eq!(h.previous("one"), Some("one".into()), "stops at the oldest");
        assert_eq!(h.next(), Some("two".into()));
        assert_eq!(h.next(), Some("draft".into()), "the draft comes back");
        assert_eq!(h.next(), None);
    }

    #[test]
    fn consecutive_duplicates_and_blanks_stay_out_of_history() {
        let mut h = History::default();
        for line in ["a", "a", "  ", "b"] {
            h.push(line);
        }
        assert_eq!(h.entries(), ["a", "b"]);
    }

    #[test]
    fn context_text_is_honest_about_what_it_does_not_know() {
        let mut s = Status::new("m", "h:1", 0, "/w".into());
        assert_eq!(context_text(&s, 4), "-- · no budget");
        s.budget = 1000;
        assert_eq!(context_text(&s, 4), "--/1.0K ░░░░");
        s.context_tokens = Some(250);
        let text = context_text(&s, 4);
        assert!(text.starts_with("250/1.0K █"), "{text}");
        assert!(text.ends_with("25%"), "{text}");
    }

    #[test]
    fn a_silent_server_reads_as_unknown_not_as_zero() {
        let u = TurnUsage::default();
        assert_eq!(tokens_per_sec_text(&u), "--");
        assert_eq!(cache_share(&u), None);
    }
}
