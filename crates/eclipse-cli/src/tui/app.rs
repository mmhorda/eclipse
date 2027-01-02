//! What the TUI holds: the transcript, the composer, the readout, and the pending approval.
//!
//! No terminal I/O lives here, so all of it is testable without a terminal: keys go in
//! through [`super::act`] and events through [`App::on_event`], and the view renders the
//! result. That split is what keeps the drawing code honest.

use crate::approve::Choice;
use crate::status::Status;
use eclipse_core::commands::{self, Command, Completion, Front};
use eclipse_core::usage::TurnUsage;
use eclipse_core::AgentEvent;
use unicode_segmentation::UnicodeSegmentation;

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
    /// Reasoning/thinking text emitted by a reasoning-capable model. Rendered dim,
    /// distinct from the reply so the answer stays readable next to it.
    Reasoning {
        text: String,
        done: bool,
    },
    Tool {
        /// The model's id for the call (`#366`): what pairs a result with its row. Two calls of one
        /// tool in a turn share a name, and matching by name put the mark on the wrong one.
        call_id: String,
        name: String,
        args: String,
        state: ToolState,
        output: String,
        /// A `patch` result, parsed once in core (`#656`, [`eclipse_core::diff::of_tool`]), or a
        /// `write_file` one built from the call's own arguments and the copy the checkpoint store
        /// kept of the file it replaced (`#1611`, [`eclipse_core::diff::of_write`]). Empty for
        /// every other tool, for a patch that changed nothing, and for a write with no snapshot —
        /// a diff drawn as rows is a claim that something changed.
        diff: Vec<eclipse_core::diff::Row>,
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
    /// `#3087`: a call a person stopped with `Ctrl-X`. Its own state because it is neither a
    /// success nor a break — the glyph is `■` (warn), the one Hermes uses for a cancelled child.
    Cancelled,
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
    /// `#1485`: the run has answered and the bank is taking its copy of the turn. Its own state
    /// because it happens after the last `Message` and can outlast it by seconds.
    Retaining,
}

/// `#1971`: a store read the loop asks a background task for, so the UI thread never waits on the
/// database, and the answer it hands back.
///
/// The loop used to read `flare_runs_for`, `plan` and `children` itself, on the terminal thread,
/// once a second and on every `plan` result or `Delegated` event. A contended SQLite lock or a slow
/// disk then stalled keys and repaints, which is exactly what this file promises never to do.
#[derive(Clone, Debug)]
pub enum StoreRead {
    /// The panel's flare runs. `None` is a read that failed: the rows are left as they are, because
    /// a read-out that cannot answer says nothing rather than saying "none".
    Flares(Option<Vec<eclipse_core::session::FlareRunRow>>),
    Plan(Option<eclipse_core::plans::Plan>),
    Children(Vec<eclipse_core::tools_delegate::ChildRun>),
    /// `#2701` follow-on: how many notices want attention. `None` is a read that failed, and the
    /// count is left alone rather than flattened to zero — a read-out that cannot answer must not
    /// claim there is nothing to tell you.
    Notices(Option<usize>),
    /// `#3061`: the background panel's rows, read on a blocking thread like the flare rows. This is
    /// a directory of files on the one-second clock; on the terminal thread it was a `read_dir`
    /// plus a parse per task standing between a keystroke and its frame.
    Tasks(Vec<eclipse_core::tasks::Row>),
}

/// A tool waiting for a decision. The reply channel is how the approval reaches the
/// runtime: the run is parked inside `Approver::approve` until the key arrives.
pub struct Approval {
    pub tool: String,
    pub summary: String,
    /// Which of the three answers the cursor is on.
    pub choice: Choice,
    /// When the card went up. `#855`: a `y` typed into the composer a moment before the card
    /// appeared was read as an answer to a question the person had not seen yet.
    pub opened: std::time::Instant,
    /// `#2923`: whether one frame has put this card on the screen. See [`Approval::settled`].
    pub painted: bool,
    pub reply: tokio::sync::oneshot::Sender<Choice>,
}

impl Approval {
    pub fn new(tool: String, summary: String, reply: tokio::sync::oneshot::Sender<Choice>) -> Self {
        Self {
            tool,
            summary,
            // The cursor rests on Deny: an accidental Enter must not run a command.
            choice: Choice::Deny,
            opened: std::time::Instant::now(),
            painted: false,
            reply,
        }
    }

    /// Age the card past the grace window, for tests that press a key and mean it.
    #[cfg(test)]
    pub fn backdate(&mut self) {
        self.opened = std::time::Instant::now() - std::time::Duration::from_secs(1);
    }

    /// Whether the card has been on screen long enough for a letter to mean an answer.
    ///
    /// `#855`: keys typed before the card appeared belong to whatever the person was writing, not
    /// to a question they had not seen. Enter (on the Deny row) and Esc are always live.
    ///
    /// `#2923`: the window was wall-clock alone — 300 ms from `Approval::new` — while the card is
    /// *painted* within one frame of arriving (`FRAME`, 33 ms). So for the best part of a quarter
    /// of a second the card was on screen taking none of the keys, and the audit's `2` pressed at
    /// the first frame that showed `Allow shell?` went into the composer and came out in front of
    /// the next prompt (`2SHORT_SHELL secod`). A card that has been drawn is a card the person can
    /// answer, so being drawn settles it; the clock stays as the backstop for a card that has not
    /// reached a frame yet, and as what the tests' `backdate()` moves.
    pub fn settled(&self) -> bool {
        self.painted || self.opened.elapsed() >= std::time::Duration::from_millis(300)
    }

    /// `#2923`: the card is on screen — one `draw` has put it there. The keyboard is its own from
    /// this moment, whatever the clock says.
    pub fn mark_painted(&mut self) {
        self.painted = true;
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

/// `/new` asking first (`#1462`): the conversation is about to be filed and its grants dropped, and
/// neither comes back, so the keystroke is put to the person once.
///
/// It carries no reply channel: nothing is waiting on it the way a tool call waits on an approval.
/// The modal owns a decision the *interface* was about to make on its own, so answering it is a
/// command in the end — the loop's own `/new` arm starts the session, exactly as it did before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewConfirm {
    /// Whether the cursor is on `Start a new session` rather than on `Cancel`.
    pub start: bool,
    /// Set by the key that answers it, so the second `/new` — the one the answer turns into — can
    /// tell `enter` on the first row from a person typing `/new` again. Typing it again asks again.
    pub answered: bool,
}

impl NewConfirm {
    pub fn new() -> Self {
        // On Cancel: the whole point is the slip, so an accidental Enter must not file anything.
        Self {
            start: false,
            answered: false,
        }
    }

    /// The two rows, top to bottom, for drawing and for movement.
    pub const ROWS: [bool; 2] = [true, false];

    pub fn move_by(&mut self, step: isize) {
        let n = Self::ROWS.len() as isize;
        let at = Self::ROWS
            .iter()
            .position(|row| *row == self.start)
            .unwrap_or(1) as isize;
        self.start = Self::ROWS[(at + step).rem_euclid(n) as usize];
    }
}

impl Default for NewConfirm {
    fn default() -> Self {
        Self::new()
    }
}

/// A question from the model, waiting for a person's words (`#714`).
///
/// The approval's shape with the approval's answers, plus the two a question needs: a line to type
/// into, and a reply that is *words*. The cursor rests on the decline row, because an accidental
/// Enter must not answer with option 1 — that is the bug the whole feature is about.
pub struct Asking {
    pub asked: eclipse_core::question::Asked,
    /// Where the cursor is: an option, the `done` row of a multi question, or the decline row.
    pub at: usize,
    /// The labels chosen so far, one flag per option. Only a `multi` question ever sets one.
    pub chosen: Vec<bool>,
    /// The line being typed, when the free-text row is open.
    pub text: Option<String>,
    pub reply: tokio::sync::oneshot::Sender<eclipse_core::question::Answer>,
}

impl Asking {
    pub fn new(
        asked: eclipse_core::question::Asked,
        reply: tokio::sync::oneshot::Sender<eclipse_core::question::Answer>,
    ) -> Self {
        let chosen = vec![false; asked.options.len()];
        let mut asking = Self {
            asked,
            at: 0,
            chosen,
            text: None,
            reply,
        };
        asking.at = asking.decline_row();
        asking
    }

    /// The rows the panel draws: the options, then `done` for a multi question, then `decline`.
    pub fn rows(&self) -> usize {
        self.asked.options.len() + usize::from(self.asked.multi) + 1
    }

    /// The last row: declining.
    pub fn decline_row(&self) -> usize {
        self.rows() - 1
    }

    /// The `done` row of a multi question, if this one has it.
    pub fn done_row(&self) -> Option<usize> {
        self.asked.multi.then(|| self.rows() - 2)
    }

    /// Move the cursor, wrapping at both ends. The typed line keeps the cursor where it is.
    pub fn move_by(&mut self, step: isize) {
        let n = self.rows() as isize;
        self.at = (self.at as isize + step).rem_euclid(n) as usize;
        self.text = None;
    }

    /// Jump to a row by number, counting from 1 as the panel prints them.
    pub fn jump(&mut self, n: usize) -> bool {
        if n >= 1 && n <= self.rows() {
            self.at = n - 1;
            self.text = None;
            true
        } else {
            false
        }
    }

    /// Toggle the option under the cursor. `false` when the cursor is not on an option.
    pub fn toggle(&mut self) -> bool {
        match self.chosen.get_mut(self.at) {
            Some(flag) => {
                *flag = !*flag;
                true
            }
            None => false,
        }
    }

    /// The answer the cursor is on, or `None` while it is on a row that needs a key first (an
    /// option of a multi question, or a typed line that is still empty).
    pub fn answer(&self) -> Option<eclipse_core::question::Answer> {
        // `#856`: `e` starts a typed answer but leaves the cursor on the decline row, so a person's
        // own words were thrown away and the model was told they had declined. Typed text is an
        // answer; the row it is drawn on is where it happens to fit.
        if let Some(text) = &self.text {
            if text.trim().is_empty() {
                return None;
            }
            return Some(eclipse_core::question::Answer::answered([text.clone()]));
        }
        if self.at == self.decline_row() {
            return Some(eclipse_core::question::Answer::Declined(
                "declined in the panel".to_string(),
            ));
        }
        if Some(self.at) == self.done_row() {
            let picked: Vec<String> = self
                .asked
                .options
                .iter()
                .zip(&self.chosen)
                .filter(|(_, on)| **on)
                .map(|(o, _)| o.label.clone())
                .collect();
            return Some(if picked.is_empty() {
                eclipse_core::question::Answer::Declined(
                    "nothing was chosen in the panel".to_string(),
                )
            } else {
                eclipse_core::question::Answer::Answered(picked)
            });
        }
        if self.asked.multi {
            // An option of a multi question is a toggle, not an answer.
            return None;
        }
        Some(eclipse_core::question::Answer::Answered(vec![self
            .asked
            .options[self.at]
            .label
            .clone()]))
    }
}

/// `#2407`: a masked prompt for a secret (`shell` sudo). It owns the keyboard like a question,
/// and the typed line is drawn as dots — never as text, never stored in the transcript.
pub struct SecretPrompt {
    pub asked: eclipse_core::question::SecretAsked,
    pub text: String,
    pub reply: tokio::sync::oneshot::Sender<eclipse_core::question::SecretAnswer>,
}

impl SecretPrompt {
    pub fn new(
        asked: eclipse_core::question::SecretAsked,
        reply: tokio::sync::oneshot::Sender<eclipse_core::question::SecretAnswer>,
    ) -> Self {
        Self {
            asked,
            text: String::new(),
            reply,
        }
    }
}

/// What a key press asks the event loop to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// Open this stored session: the loop loads it, because loading is I/O.
    Resume(String),
    /// Send this text to the model. `bang` says whether a leading `!` is a shell command: it is
    /// not, when the line began with a paste chip (#994).
    Submit {
        text: String,
        bang: bool,
    },
    /// Stop the run in flight; the prompt stays in the session.
    CancelRun,
    /// `#3087`: stop **one** running call and let the turn carry on — `Ctrl-X`. The loop picks
    /// which call (the oldest still-running row) and the note it prints says which, because "the
    /// running call" is ambiguous in a batch.
    CancelCall,
    Quit,
    /// A slash command the loop handles; carries the command word.
    Command(String),
    /// Use this model from the next turn on, for this session only.
    /// `/model`: the chosen model, and the route its list came from (`None` for a lone route).
    PickModel(String, Option<String>),
    /// `/model` step one: ask this route what it serves.
    PickProvider(String),
}

/// Which surface owns the keyboard, most-owning first (`#1008`).
///
/// The routing in `tui::act` is a chain of `if`s, and the order *is* the precedence: a question
/// outranks an approval, which outranks the session list, which outranks the command menu. This
/// makes that order a value — one the routing reads and a test can enumerate, so the two cannot
/// drift apart. The audit found three separate routing bugs (#994, #995, #996) on this chain, each
/// of them a combination nobody had written down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    /// `#2407`: the masked secret prompt, above everything else — the call cannot run without it.
    Secret,
    /// The question panel, with its free-text row and its jump digits.
    Question,
    /// An approval card: answers, movement, and the grace window for keys already being typed.
    Approval,
    /// `/new` asking whether to file the conversation (`#1462`): two answers, and Esc is the second
    /// one.
    NewSession,
    /// The session, model or task list.
    Picker,
    /// `#2925`: the `/help` page — a window over a list longer than the frame, so the top of it is
    /// reachable instead of scrolled off and gone.
    Help,
    /// The `/` command menu.
    Menu,
    /// The composer, with a run in flight: Enter steers and escape cancels.
    Running,
    /// The composer, idle.
    Line,
}

impl Overlay {
    /// Whether this overlay owns the keystroke a paste is, and so takes the pasted text away from
    /// the composer (`#3056`).
    ///
    /// The routing in `tui::mod`'s paste arm used to be a chain of `Option::is_some()` tests that
    /// named five of the six modals and had silently left `Help` out — so a paste landing on the
    /// open `/help` page was inserted into a composer nobody could see, and the refusal note every
    /// other dialog gets never appeared. This is a `match` over every variant, so a seventh modal
    /// has to decide here at compile time instead of being forgotten there.
    ///
    /// The three composer overlays take the paste: `Menu` and `Running` are the line itself with
    /// something drawn beside it — a `/` command menu, a turn in flight — and `Line` is the bare
    /// composer.
    pub fn blocks_paste(self) -> bool {
        match self {
            Overlay::Secret
            | Overlay::Question
            | Overlay::Approval
            | Overlay::NewSession
            | Overlay::Picker
            | Overlay::Help => true,
            Overlay::Menu | Overlay::Running | Overlay::Line => false,
        }
    }
}

impl App {
    pub fn overlay(&self) -> Overlay {
        if self.secret.is_some() {
            Overlay::Secret
        } else if self.asking.is_some() {
            Overlay::Question
        } else if self.approval.is_some() {
            Overlay::Approval
        } else if self.confirm_new.is_some() {
            // `#1462`: below the two the loop can raise under it — a run cannot start while this is
            // up (`/new` is one keystroke, and the composer is waiting on the answer), so the only
            // thing that can arrive over it is one of those two, and they win.
            Overlay::NewSession
        } else if self.picker.is_some() {
            Overlay::Picker
        } else if self.help.is_some() {
            // `#2925`: the help page owns the keyboard the way a list does — it is a window over a
            // text that does not fit, and the keys that move it are the ones a list would take.
            Overlay::Help
        } else if self.menu.is_some() {
            Overlay::Menu
        } else if self.running {
            Overlay::Running
        } else {
            Overlay::Line
        }
    }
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

/// Which family of block a settle applies to: the prose, or the thinking that precedes it.
#[derive(Clone, Copy)]
enum BlockKind {
    Reply,
    Reasoning,
}

pub struct App {
    pub blocks: Vec<Block>,
    /// How many transcript **blocks** have already been printed into the terminal's own
    /// scrollback. The screen shows only what comes after them; everything before is history the
    /// terminal owns, which is why scrolling, selecting and copying are the terminal's business
    /// and not this program's.
    ///
    /// A count of blocks rather than of lines, because a line count is not a place: `^T` and a
    /// resize both change the height of what was already printed, and a number that meant "line
    /// 412" would then point into a transcript rearranged around it. Block boundaries do not move.
    pub printed: usize,
    /// How many **characters** of the reply block at [`App::printed`] have already been handed to
    /// the scrollback (`#837`).
    ///
    /// A character count, not a line count: a streaming answer is printed while it grows, and a
    /// resize re-wraps what has not been printed yet. Characters survive that; a line number would
    /// point into a rendering rearranged around it and print a line twice or skip one. What has
    /// been printed keeps the wrapping it was printed with — the same bargain every program that
    /// writes while it runs makes with a terminal.
    pub tail_chars: usize,
    /// Whether the rule and the name of the block at [`App::printed`] went out with the first chunk
    /// of that hand-over. True means the live region draws only the rest of the text: the head is
    /// already above it.
    pub tail_header: bool,
    /// The fold state each printed block was rendered at — `None` until it is printed. A block in
    /// the scrollback cannot be folded or unfolded (a terminal has no way to rewrite it), so it
    /// keeps rendering as it was printed, and `^T` governs the tail. Without this, unfolding a
    /// block above the watermark inserts lines the printer has already passed, and the next frame
    /// prints them again.
    pub fold: Vec<Option<bool>>,
    /// `/reasoning`: what this screen draws, and the dial it writes to. `display` is the screen's
    /// own — the plain REPL and the dashboard each have theirs — and it is frozen per printed block
    /// in `frozen_display` for the same reason `fold` exists: a terminal only appends, so a block
    /// already in the scrollback cannot change height under the pointer.
    /// The dial and the screen's own mode; `None` in an interface built without a provider.
    pub reasoning: Option<crate::reasoning_cli::Live>,
    /// `#1626`: how much of a tool call the transcript draws — `[cli] tool_display`, read once at
    /// start. `folded` is what this screen has always drawn; `full` puts the arguments under the
    /// row; `hidden` draws no row at all (the calls are still in the session, and `eclipse
    /// sessions show` prints them).
    pub tool_display: eclipse_core::config::ToolDisplay,
    /// What the next request's route offers, as data: `/reasoning` answers for any level from this
    /// without touching the agent.
    pub reasoning_control: Option<eclipse_core::provider::Reasoning>,
    /// The mode each printed block was rendered at, frozen like `fold`.
    pub frozen_display: Vec<crate::reasoning_cli::Mode>,
    /// Set by `^T` when there is nothing left it can open in place: the printed, folded reasoning
    /// block whose text the next paint should append below everything. A terminal only appends, so
    /// this is the one honest way to show reasoning that is already behind the boundary.
    pub echo: Option<usize>,
    pub input: String,
    /// Cursor position in `input`, as a character index.
    pub cursor: usize,
    pub history: History,
    /// Whether reasoning is shown at its full length. Off by default: a reasoning model can
    /// spend a page and a half before it says anything, and the point of the block while it
    /// streams is "still working", not the text. Ctrl+T toggles it for every block at once —
    /// per-block toggles would need a focus the scrollback does not have.
    pub show_thinking: bool,
    pub status: Status,
    pub activity: Activity,
    pub approval: Option<Approval>,
    /// `#1462`: `/new` asks before it files the transcript. `Some` while the modal is up, and it
    /// owns the keyboard the way the approval does — the two can never be up at once, because
    /// `/new` is refused while a run is in flight and a run is what draws an approval.
    pub confirm_new: Option<NewConfirm>,
    /// `#714`: the model's question, while one is up. It owns the keyboard the way the approval
    /// does, and only one of the two can be up at a time — the loop asks nothing else mid-turn.
    pub asking: Option<Asking>,
    /// `#2407`: the masked secret prompt, while one is up.
    pub secret: Option<SecretPrompt>,
    pub running: bool,
    /// `#2995`: the newest turn ended at the iteration cap, so there is work left and a way to
    /// carry on. Set from the run's own `RunEnd` when it settles and cleared when the next run
    /// starts, because it describes *that* turn — a verdict that outlived its turn would offer a
    /// Continue for work that is already done.
    pub budget_ended: bool,
    /// `#3061`: where the transcript's full-output log goes. The interface loop owns the writer and
    /// this is the thin end of it, so `log_tool` can hand an entry over without doing any I/O on the
    /// thread that paints. `None` in a test that has no log to write, and then nothing is recorded —
    /// which is what "best effort" has always meant here.
    pub tool_log: Option<std::sync::mpsc::SyncSender<crate::tui::toollog::ToolLine>>,
    /// `#3194`: emit at most one warning note when the tool-log writer drops or disconnects.
    tool_log_warned: bool,
    /// When the run now in flight started, for the status bar's timer (`#759`). Cleared when the
    /// run ends, so a second run in one session counts from its own start rather than from the
    /// moment the TUI was launched — which is what `Status::started` means.
    pub run_started: Option<std::time::Instant>,
    /// `#646`: messages typed into the composer while this run is working and not yet read by it.
    /// The words themselves, not a count: the panel above the composer lists what is waiting
    /// (`#723`), and a message leaves this list at the moment the run reads it. Painted in the
    /// readout too, so words the model has not seen yet never wait invisibly.
    pub queued: Vec<String>,
    pub session: Option<String>,
    pub profile: Option<String>,
    pub model: String,
    /// The `/resume` list, when it is up.
    pub picker: Option<Picker>,
    /// `#3028`: the provider list `/model` opened from, held while the models are being fetched.
    /// The picker is `None` between the two steps, so the previous one has to wait somewhere —
    /// and it waits whole, so going back returns to the same cursor and filter.
    pub pending_provider_picker: Option<Picker>,
    /// `#2925`: the `/help` page, when it is up. It owns the keyboard the way a list does.
    pub help: Option<Help>,
    /// `#2925`: the width the painter drew the frame at, so `/help` wraps its text to the same
    /// one. Set every frame by `paint`; 0 before the first frame, which `/help` floors.
    pub help_width: usize,
    /// `#2925`: how many rows the help page may show — the frame's height less its chrome, worked
    /// out by the painter and read by the page so `PageDown` moves by exactly a screenful.
    pub help_rows: usize,
    /// The slash-command list, when it is up. It owns a few keys, not the keyboard: anything it
    /// does not use goes to the line as usual.
    pub menu: Option<Menu>,
    /// Esc said no to the menu for the rest of this line. Without it the filter — which now runs on
    /// every keystroke, so a wrong letter can be taken back — would undo the one keystroke that
    /// means "I do not want this" (#253).
    pub menu_dismissed: bool,
    /// What the endpoint last said it serves; empty until `/model` asks.
    pub models: Vec<String>,
    /// True while `/model` is waiting on the endpoint's answer. Visible in the readout and
    /// named if a key is pressed in the meantime: a list that is one second away must not look
    /// like a keystroke that did nothing.
    pub listing_models: bool,
    pub workspace: String,
    pub quit: bool,
    /// Increments on every event, so the spinner has something to turn with.
    pub ticks: u64,
    /// Set when the last run failed, so the composer keeps the text that failed.
    pub last_error: Option<String>,
    /// Which profile, from which file, under which home, writing sessions where. Filled by the
    /// caller that read the config — `/profile` reports it rather than working out a path again.
    pub place: Option<eclipse_core::config::Where>,
    /// `/yolo`: the shared switch the readout reads. The value is the caller's flag, not a copy,
    /// so `/yolo off` takes the amber word off the bar on the next frame.
    pub yolo: crate::yolo::Yolo,
    /// `#2904`: the index of the `! stopping…` note a cancel pushed, while the run it stopped is
    /// still winding down. That line is the one row of the transcript that says *nothing yet has
    /// finished*; left in place once the run ends, it sits above the `✗ cancelled` that settled it
    /// and reads as a turn still stopping for as long as the transcript is on screen.
    pub stopping: Option<usize>,
    /// `#2915` / `#2916`: the index of the in-progress note a request wrote — `· asking the
    /// endpoint which models it serves…`, `· reading recent sessions…`. The same problem the
    /// stopping row has: the line says work is happening, and nothing ever settles it, so it stays
    /// in the transcript beside the answer it was waiting for.
    ///
    /// One slot, because only one of these requests is ever in flight: `/model` and `/resume` both
    /// answer before the next keystroke can ask again, and a second request's line arrives after
    /// the first has been settled.
    pub pending_note: Option<usize>,
    /// The config file this interface was started with. `/settings` lists it, `/set` writes it.
    /// A field rather than an argument because `act` is called from tests all over the tree and
    /// threading a path through every one of them would be churn for one command.
    pub config_path: Option<std::path::PathBuf>,
    /// Pastes that were too big, or too multi-line, to sit in a one-line composer. The line shows
    /// a chip and this keeps the text, which goes back in on submit.
    pub pastes: Vec<Paste>,
    /// Cards that arrived while another dialog was up. A gate that is overwritten is a gate
    /// nobody saw, reported as if the person had refused it (#997).
    pub pending_approvals: std::collections::VecDeque<Approval>,
    /// `#1067`: the same queue for the model's questions. A question that arrived while an
    /// approval was up used to overwrite it, and the approval's reply sender went with it — a call
    /// nobody answered, resolved as though the person had. Held here until the frame is free.
    pub pending_questions: std::collections::VecDeque<Asking>,
    /// The next frame clears the terminal first: `/clear` and `^L` drop what is in the scrollback,
    /// not just the blocks that produced it (`#870`).
    pub wipe: bool,
    /// How many cells the composer has to wrap into, written by each frame (`#1302`). `0` means
    /// no frame has told us yet: the line is one row, which is what it was before the wrap
    /// existed. `act` needs it for `⌃↑`/`⌃↓` and for `Home`/`End`, and it is called from tests
    /// with no terminal at all, so the width is a field the painter writes and nothing else does.
    pub prompt_room: usize,
    /// The number the next paste's chip carries. `#870`: never reused, so two chips in one line
    /// cannot share a label after a paste is removed.
    next_paste: usize,
    /// The update badge, while the installed version is behind the newest answer. This is a
    /// comparison, not a notice: it stays for as long as the install is behind, which is why it
    /// is a field the loop re-reads rather than a line pushed into the transcript.
    pub update: Option<eclipse_core::update::Behind>,
    /// Where the badge is read from. `None` when there is nothing to watch: `[update] check =
    /// "off"`, no install marker, or no state directory.
    pub update_watch: Option<eclipse_core::update::Watch>,
    /// `#657`: the steps of the job in hand, as the store holds them. Kept beside the transcript
    /// rather than in it: the panel above the prompt is drawn from this, and the `plan` call's own
    /// row stays the one line every tool call gets.
    pub plan: Option<eclipse_core::plans::Plan>,
    /// `#713`: the background runs, as the panel above the prompt draws them. Read from the
    /// registry once a second rather than only when `/tasks` is typed — "was it still alive when I
    /// asked" is the question a background run makes people ask, and a read-out that only moves
    /// when you poke it is not an answer.
    pub tasks: Vec<eclipse_core::tasks::Row>,
    /// `#723`: the children the last run delegated, as the panel's fourth section draws them. Read
    /// from the store rather than from a field on the run, so a session reopened tomorrow lists
    /// the children it started yesterday — and so the page's children route answers with the same
    /// rows.
    pub children: Vec<eclipse_core::tools_delegate::ChildRun>,
    /// `#1166`: the flare runs the ledger is holding, as the panel's third section draws them.
    /// Read from the store on the same clock as the background rows rather than from a field on
    /// the run: a flare started by another process — the dashboard, a shell — is the same work, and
    /// the ledger is the only place that knows about all of them.
    pub flares: Vec<eclipse_core::session::FlareRunRow>,
    /// `#2701` follow-on: how many notices want attention, as the read-out above the prompt draws
    /// it. Read off the store on the same clock the background rows are, rather than only when
    /// `/notices` is typed — the point of the count is that the terminal says something went
    /// wrong without being asked. Only the count: the feed itself is printed by `/notices` and
    /// acknowledged with `eclipse notices --ack`, so there is one writer and not two.
    pub notices_unread: usize,
    /// Which sections of the panel above the composer are drawn with their rows, indexed by
    /// `eclipse_core::panel::Kind::index`. The plan opens at rest — it is the section `#657`
    /// built — and the other four cost one line until something opens them, or until they have
    /// news of their own.
    pub panel_open: [bool; 5],
    /// `#1611`: the store a `write_file` snapshot lands in, so a row can draw what the write
    /// replaced. `None` in a pane with no store — the write then draws its preview and no diff.
    pub checkpoints: Option<std::sync::Arc<eclipse_core::checkpoints::Checkpoints>>,
}

/// Which class a character belongs to for a word motion (`#1302`): a run of letters, digits and
/// `_` is a word, a run of whitespace is a space, and everything else is punctuation. A motion
/// crosses one run and lands on the boundary between two.
fn char_class(ch: char) -> u8 {
    if ch.is_alphanumeric() || ch == '_' {
        0
    } else if ch.is_whitespace() {
        1
    } else {
        2
    }
}

/// A paste held aside. `chip` is what the composer shows, and is what the line is searched for
/// when the text is put back — so a chip someone deleted stays deleted instead of coming back.
/// The paste rule is `eclipse_core::paste`'s, re-exported here so the TUI's own code and tests read
/// the names they always did — the dashboard's composer follows the same threshold (#220).
pub use eclipse_core::paste::{Paste, PASTE_INLINE_LIMIT};

/// What the opening pane says. Every field is something the agent actually knows — a banner
/// that lists skills nobody wrote is a lie on the first screen, so an empty `skills` draws
/// nothing at all.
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
    /// Skills that loaded, grouped by where they were found: `shared`, `profile:<p>`,
    /// `workspace`, `plugin:<name>`. The same shape as `groups`, but kept apart because a skill
    /// is not a tool and `tool_count` must not count it.
    pub skills: Vec<(String, Vec<String>)>,
    /// Whether approvals were automatic when the interface opened — `--yes` or
    /// `[cli] approval = "auto"`. The launch panel says it; the readout carries the live value,
    /// because a `/yolo` after this block was drawn would leave the block stale.
    pub approvals: bool,
    /// `#3045`: `[cli] approval = "smart"` when the interface opened — the aux route decides
    /// instead of asking, which is not `ask` and must not read as it on the first screen.
    pub judged: bool,
}

impl Welcome {
    /// How many skills the pane lists.
    pub fn skill_count(&self) -> usize {
        self.skills.iter().map(|(_, names)| names.len()).sum()
    }
}

/// How long ago, in the words a person uses rather than milliseconds.
///
/// Deliberately coarse: "3 days" is what somebody needs to tell two sessions apart, and a
/// timestamp to the second is noise in a list they are scanning.
pub fn ago(updated_ms: u64) -> String {
    if updated_ms == 0 {
        return "never".to_string();
    }
    let now = eclipse_core::session::now_ms();
    let secs = now.saturating_sub(updated_ms) / 1000;
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86_399 => format!("{}h ago", secs / 3600),
        86_400..=2_591_999 => format!("{}d ago", secs / 86_400),
        _ => format!("{}mo ago", secs / 2_592_000),
    }
}

/// How many rows of a `patch` result the live frame draws before the count takes over.
///
/// Eight is a hunk and its header: enough to see what the edit did, small enough that a batch of
/// three edits does not push the answer being waited for off the bottom of the screen.
pub const DIFF_ROWS: usize = 8;

/// Rebuild the visible transcript from a stored session.
///
/// The store keeps *messages*; the screen keeps *blocks*, and they are not the same shape. A
/// tool call and its result are two messages but one block, so the pairing happens here instead
/// of being hoped for at render time.
///
/// Returns the blocks and whether the session ends with a call that was never answered — the
/// signature of a run stopped mid-tool. The caller says so out loud, because the next run will
/// answer that call with a placeholder and the model would otherwise find a stranger's answer
/// in its own history.
pub fn blocks_from(
    records: &[eclipse_core::session::Record],
    store: Option<&eclipse_core::checkpoints::Checkpoints>,
    changes: Option<&std::collections::HashMap<String, String>>,
) -> (Vec<Block>, bool) {
    use eclipse_core::message::Role;

    let mut blocks: Vec<Block> = Vec::new();
    // Call id -> index of the block still waiting for its result.
    let mut waiting: Vec<(String, usize)> = Vec::new();

    for record in records {
        let message = &record.message;
        match message.role {
            Role::System => {} // not part of the conversation the reader sees
            Role::User => {
                if let Some(text) = &message.content {
                    if !text.trim().is_empty() {
                        blocks.push(Block::User(text.clone()));
                    }
                }
            }
            Role::Assistant => {
                // An assistant turn can be prose, calls, or both; an empty content with calls
                // is the normal shape, so only non-blank text becomes a reply.
                if let Some(reasoning) = &message.reasoning {
                    if !reasoning.trim().is_empty() {
                        blocks.push(Block::Reasoning {
                            text: reasoning.clone(),
                            done: true,
                        });
                    }
                }
                if let Some(text) = &message.content {
                    if !text.trim().is_empty() {
                        blocks.push(Block::Reply {
                            text: text.clone(),
                            done: true,
                        });
                    }
                }
                for call in &message.tool_calls {
                    waiting.push((call.id.clone(), blocks.len()));
                    blocks.push(Block::Tool {
                        call_id: call.id.clone(),
                        name: call.function.name.clone(),
                        args: call.function.arguments.clone(),
                        state: ToolState::Running,
                        output: String::new(),
                        diff: Vec::new(),
                    });
                }
            }
            Role::Tool => {
                let id = message.tool_call_id.clone().unwrap_or_default();
                let output = message.content.clone().unwrap_or_default();
                let slot = waiting
                    .iter()
                    .position(|(call_id, _)| *call_id == id)
                    .map(|i| waiting.remove(i).1);
                match slot {
                    Some(index) => {
                        // `#2709`: the rows the call drew when it happened, when the store kept
                        // them; the derivation below is the fallback for a session recorded before
                        // it did — and that fallback is what used to run on every resume.
                        let rows = match changes
                            .and_then(|m| m.get(&id))
                            .and_then(|stored| eclipse_core::changes::Change::decode(stored))
                        {
                            Some(change) => change.rows,
                            // Nothing recorded for this call — a session from before this table
                            // existed, or a row the store could not read. Derive it, as before.
                            None => match &blocks[index] {
                                Block::Tool { name, args, .. } => {
                                    rows_for(name, args, &output, store)
                                }
                                _ => Vec::new(),
                            },
                        };
                        if let Block::Tool {
                            state,
                            output: out,
                            diff,
                            ..
                        } = &mut blocks[index]
                        {
                            *out = output;
                            *state = ToolState::Ok;
                            *diff = rows;
                        }
                    }
                    // A result with no call: the transcript was written by something that
                    // disagreed with itself. Showing it is better than dropping it silently.
                    None => blocks.push(Block::Note {
                        kind: NoteKind::Warn,
                        text: format!("a tool result arrived with no matching call ({id})"),
                    }),
                }
            }
        }
    }

    // Whatever is still waiting was never answered: the run was stopped between the call and
    // its result. Showing it as "running" would spin forever, so it says what happened.
    for (_, index) in waiting.drain(..) {
        if let Block::Tool { state, output, .. } = &mut blocks[index] {
            *state = ToolState::Failed;
            *output = "no result: the run was interrupted before this call returned".to_string();
        }
    }

    let interrupted = blocks.iter().any(|b| {
        matches!(
            b,
            Block::Tool {
                state: ToolState::Failed,
                output,
                ..
            } if output.starts_with("no result:")
        )
    });
    (blocks, interrupted)
}

/// One row of the session picker: what a person needs to recognise the session they mean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    pub id: String,
    pub title: Option<String>,
    /// A short remark shown beside the label when the list has one — `current` for the model in
    /// use, `pinned` for a session no prune can take. Empty when there is nothing to add.
    pub note: String,
    /// When it was last touched, already formatted for display.
    pub ago: String,
    pub messages: usize,
    pub preview: String,
}

impl Picked {
    /// The line the cursor is on.
    pub fn label(&self) -> String {
        match &self.title {
            Some(title) if !title.trim().is_empty() => title.clone(),
            _ => {
                let preview = self.preview.trim();
                if preview.is_empty() {
                    "untitled".to_string()
                } else {
                    preview.to_string()
                }
            }
        }
    }
}

/// What a [`Picker`] is choosing between. The list looks the same; what Enter does does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PickerKind {
    /// `/resume`: a stored session.
    #[default]
    Sessions,
    /// `/model`, first step: which route to ask, when the configuration has more than one.
    Provider,
    /// `/model`, second step: a model the chosen endpoint serves.
    Model,
    /// `/tasks`: a background run. Enter opens its session, which is what a task is.
    Tasks,
    /// `#723`: a child the run delegated. Enter opens its session, which is what a child is too.
    Children,
}

/// The list `/resume` and `/model` put up. Owns the keyboard while it is up, exactly like an
/// approval: a stray key must not switch the session — or the model — out from under a person.
#[derive(Debug, Clone, Default)]
pub struct Picker {
    pub kind: PickerKind,
    /// The words in the title: what is being chosen.
    pub title: &'static str,
    /// The rows the query lets through — what is drawn and what the cursor moves over.
    pub items: Vec<Picked>,
    /// Every row handed over, unfiltered. Kept so a backspace restores rows without asking the
    /// store again, and so the count can say "3 of 12" instead of lying about how many exist.
    pub all: Vec<Picked>,
    /// What has been typed to narrow the list. Empty shows everything.
    pub query: String,
    pub cursor: usize,
    /// `/model`'s first step, carried into the second: which route the list of models came from.
    /// `None` when there was only one route to ask, so the two steps collapse into the old one.
    pub route: Option<String>,
    /// `#3028`: the step this list was opened from, kept whole — rows, cursor, filter — so going
    /// back is a return rather than a re-ask. `None` when there is nowhere to go back to, which
    /// is every list that was not reached from another one.
    pub back: Option<Box<Picker>>,
}

/// Where `needle` appears in `hay` as a subsequence, case-insensitively: the position of the last
/// character it consumed, so a tighter match sorts earlier, or `None` when a character is missing.
///
/// Subsequence rather than substring because that is how people type at a list: `mx` finds
/// "max", `sess` finds "session search". Spaces in the query are separators, not characters —
/// a trailing space from a fat-fingered word must not empty the list.
fn fuzzy_at(needle: &str, hay: &str) -> Option<usize> {
    let hay: Vec<char> = hay.chars().flat_map(char::to_lowercase).collect();
    let mut from = 0;
    let mut last = 0;
    for want in needle.chars().flat_map(char::to_lowercase) {
        if want.is_whitespace() {
            continue;
        }
        let found = hay.get(from..)?.iter().position(|c| *c == want)?;
        last = from + found;
        from = last + 1;
    }
    Some(last)
}

impl Picker {
    /// Build a list with everything visible. The one way a `Picker` is made, so `all` can never
    /// disagree with the rows on screen.
    fn of(
        kind: PickerKind,
        title: &'static str,
        items: Vec<Picked>,
        cursor: usize,
        route: Option<String>,
    ) -> Self {
        Self {
            kind,
            title,
            all: items.clone(),
            items,
            query: String::new(),
            cursor,
            route,
            back: None,
        }
    }

    /// `#3028`: whether esc has a previous step to return to rather than closing the list.
    pub fn has_back(&self) -> bool {
        self.back.is_some()
    }

    pub fn move_by(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let last = self.items.len() - 1;
        let next = self.cursor as isize + delta;
        self.cursor = next.clamp(0, last as isize) as usize;
    }

    pub fn current(&self) -> Option<&Picked> {
        self.items.get(self.cursor)
    }

    /// Narrow the list to what the query still matches. The cursor goes back to the top: it was
    /// pointing at a row of the old list, and that row may no longer be there.
    pub fn type_char(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        self.query.push(c);
        self.refilter();
    }

    /// Remove the last character. False when there was nothing to remove, so the caller can
    /// decide what an empty backspace means (it closes the list).
    pub fn backspace(&mut self) -> bool {
        if self.query.pop().is_none() {
            return false;
        }
        self.refilter();
        true
    }

    /// Drop the query and show everything again. False when there was no query, so `esc` can
    /// mean "clear" once and "close" the second time.
    pub fn clear_query(&mut self) -> bool {
        if self.query.is_empty() {
            return false;
        }
        self.query.clear();
        self.refilter();
        true
    }

    fn refilter(&mut self) {
        self.cursor = 0;
        if self.query.trim().is_empty() {
            self.items = self.all.clone();
            return;
        }
        // Rank by how tight the match is, then by the order the list came in — which for
        // sessions is recency, so two equally good matches still put the newer one first.
        let mut scored: Vec<(usize, usize, Picked)> = self
            .all
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                // `#3057`: the badge is on screen and a reader types at what they can see —
                // `pinned`, `current`, `failed`, `running` matched nothing because the note was
                // not in the haystack.
                let hay = format!("{} {} {} {}", p.label(), p.preview, p.id, p.note);
                fuzzy_at(&self.query, &hay).map(|at| (at, i, p.clone()))
            })
            .collect();
        scored.sort_by_key(|(at, i, _)| (*at, *i));
        self.items = scored.into_iter().map(|(_, _, p)| p).collect();
    }

    /// `12 stored` — or `3 of 12 stored` while a query is narrowing it, so the count never
    /// pretends the list is shorter than it is.
    pub fn count_label(&self) -> String {
        let total = self.all.len();
        // `#3060`: `1 tasks` and `1 children` came from a fixed noun per kind. A count has to be
        // readable, so the two kinds that name a thing that can be one get both spellings; the
        // others (`stored`, `configured`, `served`) are adjectives and read on either number.
        let what = |n: usize| match self.kind {
            PickerKind::Sessions => "stored",
            PickerKind::Provider => "configured",
            PickerKind::Model => "served",
            PickerKind::Tasks => {
                if n == 1 {
                    "task"
                } else {
                    "tasks"
                }
            }
            PickerKind::Children => {
                if n == 1 {
                    "child"
                } else {
                    "children"
                }
            }
        };
        if self.query.trim().is_empty() {
            format!("{total} {}", what(total))
        } else {
            format!("{} of {total} {}", self.items.len(), what(total))
        }
    }

    /// The name under the cursor, for tests that care which row a key landed on.
    #[cfg(test)]
    pub fn cursor_name(&self) -> Option<&str> {
        self.current().map(|p| p.id.as_str())
    }
}

/// `#2925`: the `/help` page. Thirty-three commands and two legends are more rows than the live
/// region has, so printing them inline put the top of the list above the screen with the reader
/// unable to get back to it (`--help` in a pipe is fine — this is the interactive frame). The
/// page is a window over the same text, moved by the keys a reader already expects.
#[derive(Debug, Clone, Default)]
pub struct Help {
    /// The rows, wrapped to the width the page is currently drawn at (`#3035`).
    pub lines: Vec<String>,
    /// The row drawn first. Clamped to the last pageful by `move_by`.
    pub top: usize,
    /// How many rows the frame had, so `End` and the clamp know what a pageful is.
    pub rows: usize,
    /// `#3035`: the page's own text, unwrapped. It used to be thrown away after the first wrap,
    /// so a resize left the lines at the old width and paging a row count that no longer matched.
    raw: String,
    /// The width `lines` was wrapped at, so `rewrap` can tell a real resize from a redraw.
    width: usize,
}

impl Help {
    pub fn new(text: &str, width: usize, rows: usize) -> Self {
        let mut help = Self {
            lines: Vec::new(),
            top: 0,
            rows: rows.max(1),
            raw: text.to_string(),
            width: 0,
        };
        help.rewrap(width.max(1), rows.max(1));
        help
    }

    /// Re-wrap the page for a new frame (`#3035`).
    ///
    /// The painter calls this every frame with the width the page is *drawn* at, so a terminal
    /// that grew or shrank re-wraps rather than keeping the lines of the size it was opened at.
    /// The row count is refreshed either way — `End` and the pageful depend on it.
    pub fn rewrap(&mut self, width: usize, rows: usize) {
        self.rows = rows.max(1);
        let width = width.max(1);
        if self.width == width {
            self.top = self.top.min(self.max_top());
            return;
        }
        self.width = width;
        // The same wrap the transcript uses for a note, so a long command line reads identically
        // on the page and in the scrollback.
        self.lines.clear();
        for line in self.raw.lines() {
            let wrapped = crate::tui::view::wrap(line, width);
            if wrapped.is_empty() {
                self.lines.push(String::new());
            } else {
                self.lines.extend(wrapped);
            }
        }
        self.top = self.top.min(self.max_top());
    }

    /// The last row that may be drawn first: a pageful less than the count, and never negative.
    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(self.rows)
    }

    pub fn move_by(&mut self, delta: isize) {
        let next = self.top as isize + delta;
        self.top = next.clamp(0, self.max_top() as isize) as usize;
    }

    /// Whether the page is showing its last row, for the footer.
    pub fn at_end(&self) -> bool {
        self.top >= self.max_top()
    }
}

/// The slash-command list that opens above the line on `/` or Tab: the commands whose word
/// starts with what has been typed so far.
#[derive(Debug, Clone, Default)]
pub struct Menu {
    pub items: Vec<&'static Command>,
    pub cursor: usize,
}

impl Menu {
    pub fn move_by(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let last = self.items.len() - 1;
        let next = self.cursor as isize + delta;
        self.cursor = next.clamp(0, last as isize) as usize;
    }

    pub fn current(&self) -> Option<&'static Command> {
        self.items.get(self.cursor).copied()
    }
}

impl Welcome {
    /// The number of tools actually offered to the model, not the number registered.
    pub fn tool_count(&self) -> usize {
        self.groups.iter().map(|(_, names)| names.len()).sum()
    }
}

/// The rows a call draws: a patch's from its own result, a write's from its arguments and the copy
/// the checkpoint store kept of the file it replaced (`#1611`).
///
/// The store is what tells "a new file" from "a file that was replaced", and it is the only thing
/// that can: a rewrite drawn as all additions is the lie the issue is about, and a pane that
/// cannot ask (`None`) draws no rows at all rather than guessing.
fn rows_for(
    name: &str,
    args: &str,
    result: &str,
    store: Option<&eclipse_core::checkpoints::Checkpoints>,
) -> Vec<eclipse_core::diff::Row> {
    if name != "write_file" {
        return eclipse_core::diff::of_tool(name, result);
    }
    // A write that failed is not a file: its result is the tool's complaint.
    if !result.starts_with("wrote ") {
        return Vec::new();
    }
    let Some(path) = serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|value| {
            value
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
    else {
        return Vec::new();
    };
    let before = match store {
        Some(store) => store.before_write(std::path::Path::new(&path)),
        None => eclipse_core::checkpoints::Before::Unknown,
    };
    eclipse_core::diff::of_write(args, &before)
}

impl App {
    pub fn new(status: Status, model: &str, workspace: &str, profile: Option<String>) -> Self {
        Self {
            blocks: Vec::new(),
            reasoning: None,
            // `#1626`: `folded` until the caller that read the config says otherwise.
            tool_display: eclipse_core::config::ToolDisplay::default(),
            reasoning_control: None,
            frozen_display: Vec::new(),
            input: String::new(),
            cursor: 0,
            history: History::default(),
            printed: 0,
            tail_chars: 0,
            tail_header: false,
            fold: Vec::new(),
            echo: None,
            show_thinking: false,
            session: status.session.clone(),
            status,
            activity: Activity::Idle,
            approval: None,
            confirm_new: None,
            asking: None,
            secret: None,
            running: false,
            budget_ended: false,
            tool_log: None,
            tool_log_warned: false,
            run_started: None,
            queued: Vec::new(),
            profile,
            model: model.to_string(),
            models: Vec::new(),
            listing_models: false,
            picker: None,
            pending_provider_picker: None,
            help: None,
            help_width: 0,
            help_rows: 0,
            menu: None,
            menu_dismissed: false,
            workspace: workspace.to_string(),
            quit: false,
            ticks: 0,
            last_error: None,
            place: None,
            yolo: crate::yolo::Yolo::new(false),
            stopping: None,
            pending_note: None,
            config_path: None,
            pastes: Vec::new(),
            pending_approvals: std::collections::VecDeque::new(),
            pending_questions: std::collections::VecDeque::new(),
            prompt_room: 0,
            next_paste: 1,
            wipe: false,
            update: None,
            update_watch: None,
            plan: None,
            tasks: Vec::new(),
            children: Vec::new(),
            flares: Vec::new(),
            notices_unread: 0,
            panel_open: [true, false, false, false, false],
            checkpoints: None,
        }
    }

    /// `#1611`: hand the pane the store its calls snapshot into, so a `write_file` row can draw
    /// what the write replaced. Read off the agent's own registry once, at start: the two cannot
    /// be different stores, and a run's snapshots are the ones this pane reads back.
    ///
    /// `None` (a pane built without one, every test) is not a fault — a write then draws its
    /// preview and claims no diff, which is the truth of a pane that cannot ask.
    pub fn set_checkpoints(
        &mut self,
        checkpoints: Option<std::sync::Arc<eclipse_core::checkpoints::Checkpoints>>,
    ) {
        self.checkpoints = checkpoints;
    }

    /// Ask the disk whether the badge has changed, and say so. Called on a tick: the check that
    /// fills the cache runs in the background, so an answer that lands a second into the run has
    /// to reach the screen without the loop waiting for it.
    pub fn reread_update(&mut self) -> bool {
        let Some(watch) = &self.update_watch else {
            return false;
        };
        let now = watch.read();
        if now == self.update {
            return false;
        }
        self.update = now;
        true
    }

    /// Show the session list. Replaces whatever the screen held: this is a switch, not a layer.
    pub fn set_sessions(&mut self, items: Vec<Picked>) {
        if items.is_empty() {
            self.note(
                NoteKind::Info,
                "no sessions yet — this one becomes the first when you send something",
            );
            self.picker = None;
            return;
        }
        self.show_picker(Picker::of(PickerKind::Sessions, "session", items, 0, None));
    }

    /// Re-read the reasoning dial into the read-out (`#264`).
    ///
    /// Called from the painter rather than from `/reasoning`'s arm: the dial is shared with the
    /// agent, `/model` can change what a level *becomes*, and a read-out refreshed at one call site
    /// eventually disagrees with another. The expensive half — resolving the provider profile into
    /// a sentence — only runs when the level, the origin or the override state actually moved, so
    /// an idle screen costs two mutex reads a frame.
    pub fn refresh_effort(&mut self) {
        let Some(report) = self.effort_report() else {
            self.status.effort = None;
            return;
        };
        if self.status.effort.as_ref().is_some_and(|e| {
            e.label == report.label
                && e.session == report.session
                && e.by_default == report.by_default
        }) {
            return;
        }
        self.status.effort = Some(report);
    }

    /// The dial's answer for this screen, with the route's declared default in hand (`#276`).
    ///
    /// The same three answers `Agent::reasoning_report()` gives — session, file, backend default —
    /// built from the dial and the control this interface already holds, so `/reasoning`, the
    /// read-out and `/status` cannot describe the same dial differently.
    pub fn effort_report(&self) -> Option<eclipse_core::reasoning::InForce> {
        let live = self.reasoning.as_ref()?;
        Some(eclipse_core::reasoning::report_for(
            &live.dial,
            self.reasoning_control.as_ref(),
            // `#2103`: the status line's endpoint is this screen's copy of the route's address,
            // and it is what decides whether the off switch is `think` or `reasoning_effort`.
            Some(self.status.endpoint.as_str()),
        ))
    }

    /// `/tasks`: the background runs (#225).
    ///
    /// The rows are `/resume`'s shape, because a task is a session: Enter opens the transcript the
    /// run is writing. What differs is the note — the state and how long ago it was last seen —
    /// and the detail line, which is the session id and the last thing the run did.
    pub fn set_tasks(&mut self, tasks: Vec<eclipse_core::tasks::Task>) {
        if tasks.is_empty() {
            self.note(
                NoteKind::Info,
                "no background tasks — `/bg <prompt>` starts one",
            );
            self.picker = None;
            return;
        }
        let items: Vec<Picked> = tasks
            .into_iter()
            .map(|t| {
                let state = t.state_now();
                Picked {
                    id: t.session.clone(),
                    title: Some(t.prompt.clone()),
                    note: format!("{} · {}", state.word(), ago(t.updated_ms)),
                    ago: ago(t.updated_ms),
                    messages: 0,
                    // The pid while the process is alive (it is how a task is stopped) and
                    // whatever it last did once it is not.
                    preview: if t.settled() {
                        if t.detail.is_empty() {
                            t.last.clone()
                        } else {
                            format!("{} ({})", t.last, t.detail)
                        }
                    } else {
                        format!("pid {} · {}", t.pid, t.last)
                    },
                }
            })
            .collect();
        self.show_picker(Picker::of(PickerKind::Tasks, "task", items, 0, None));
    }

    /// `/model`: put the endpoint's list up as a menu, with the one in use marked and the cursor
    /// on it. A list you have to read and then type from is the thing this replaces — the number
    /// it prints is worth keeping only where there are no arrow keys.
    /// The same list, remembering which route it came from: the model is then set on that route
    /// rather than on whichever one the run would have used.
    pub fn open_models_from(&mut self, route: Option<String>, models: Vec<String>) {
        if models.is_empty() {
            self.note(
                NoteKind::Warn,
                "the endpoint named no models; set `[provider] model` by hand",
            );
            self.picker = None;
            return;
        }
        let current = self.model.clone();
        let items: Vec<Picked> = models
            .into_iter()
            .map(|name| Picked {
                note: if name == current {
                    "current".to_string()
                } else {
                    String::new()
                },
                title: Some(name.clone()),
                id: name,
                ago: String::new(),
                messages: 0,
                preview: String::new(),
            })
            .collect();
        // The cursor starts where the reader is looking: the model already in use.
        let cursor = items.iter().position(|p| p.id == current).unwrap_or(0);
        let mut picker = Picker::of(PickerKind::Model, "model", items, cursor, route);
        // `#3028`: the provider step this list came from travels with it, so esc steps back
        // rather than throwing the reader out of `/model` altogether.
        picker.back = self.pending_provider_picker.take().map(Box::new);
        self.show_picker(picker);
    }

    /// `#3028`: step back to the list this one was opened from, or close it (`#3028`).
    ///
    /// Esc used to close `/model` outright from the models list, so inspecting a second
    /// provider's models meant typing `/model` again.
    pub fn close_or_back_picker(&mut self) {
        self.picker = self.picker.take().and_then(|p| p.back).map(|b| *b);
    }

    /// Whether `/model` opens with the provider step, and opens it when it does.
    ///
    /// `false` means the caller asks the endpoint already in force and the model list is the whole
    /// of `/model` — which is every install with one `base_url`, however many lanes it carries
    /// (`#718`). Returns `true` when a step was shown.
    pub fn open_provider_step(
        &mut self,
        providers: &[eclipse_core::router::ProviderInfo],
        current: Option<&str>,
    ) -> bool {
        if providers.len() < 2 {
            return false;
        }
        self.open_providers(providers, current);
        true
    }

    /// `/model`'s first step: which endpoint to ask. Only shown when there is more than one,
    /// because a menu with a single row is a question with one answer.
    ///
    /// One row per *endpoint* (`#718`): two routes on the same `base_url` are one provider, and a
    /// chain member offered as a provider asks which of two identical answers to use. The detail
    /// line says which lanes share the box when there is more than one, so the row is still the
    /// place the difference shows.
    pub fn open_providers(
        &mut self,
        providers: &[eclipse_core::router::ProviderInfo],
        current: Option<&str>,
    ) {
        let items: Vec<Picked> = providers
            .iter()
            .map(|p| Picked {
                id: p.name.clone(),
                note: if Some(p.name.as_str()) == current {
                    "current".to_string()
                } else {
                    String::new()
                },
                title: Some(p.label.clone()),
                ago: String::new(),
                messages: 0,
                preview: if p.lanes.len() > 1 {
                    p.lanes_line()
                } else {
                    p.endpoint.clone()
                },
            })
            .collect();
        let cursor = current
            .and_then(|c| items.iter().position(|p| p.id == c))
            .unwrap_or(0);
        self.show_picker(Picker::of(
            PickerKind::Provider,
            "provider",
            items,
            cursor,
            None,
        ));
    }

    /// Empty the transcript and forget the watermark.
    ///
    /// The scrollback keeps what it already has; what changes is which lines the painter has yet to
    /// print. The watermark is a count into *this* list, so it cannot survive the list being
    /// replaced — kept, it makes the next transcript start at line N of a list that has fewer.
    pub fn clear_transcript(&mut self) {
        self.blocks.clear();
        self.printed = 0;
        self.fold.clear();
        self.echo = None;
        self.forget_tail();
        // `#870`: dropping the blocks left what they had printed in the scrollback, so the screen a
        // person asked to clear still showed the conversation. The next frame wipes the terminal.
        self.wipe = true;
    }

    /// The block the printer was inside is finished: the hand-over state starts again for the next
    /// one (`#837`). Called wherever the watermark moves, so a stale character count can never be
    /// read as an offset into a different block.
    pub fn forget_tail(&mut self) {
        self.tail_chars = 0;
        self.tail_header = false;
    }

    /// Replace the transcript with a loaded session. The welcome pane goes: it describes a
    /// fresh start, and this is not one.
    pub fn apply_session(&mut self, id: String, blocks: Vec<Block>, interrupted: bool) {
        self.picker = None;
        self.clear_transcript();
        self.blocks = blocks;
        self.session = Some(id.clone());
        self.status.session = Some(id);
        // `#657`: the plan belongs to the session that was opened, not to the one that was on
        // screen. The caller reads it and calls `set_plan`; clearing here is what makes a session
        // with no plan arrive without the previous one's list above the prompt.
        self.plan = None;
        if interrupted {
            self.note(
                NoteKind::Warn,
                "the last turn was interrupted mid-tool-call; continuing answers that call with \
                 a placeholder, which the model will see",
            );
        }
    }

    /// Back to a session that does not exist yet, without restarting.
    ///
    /// It does **not** push a welcome pane (`#1183`). A block that has been printed lives in the
    /// terminal's scrollback for good — `clear_transcript` asks for a wipe, and a wipe empties only
    /// the live window — so re-pushing the pane drew a second copy underneath the first one. The
    /// launch copy stays where it was printed; the note the caller writes (`new session`)
    /// is what says the screen is new.
    pub fn start_new_session(&mut self) {
        self.picker = None;
        self.session = None;
        self.status.session = None;
        self.plan = None;
        // The delegated children belong to the session that just ended (`#777`): `plan` was already
        // cleared, and the panel kept drawing the old delegates over a session that has none.
        self.children.clear();
        // `#1217`: the flare rows and the panel's folds belonged to the session that ended too, and
        // the panel is repainted on the one-second clock — so a fresh session drew the previous
        // one's runs above the prompt until the next tick, and for good if the ledger errored.
        self.flares.clear();
        self.panel_open = [true, false, false, false, false];
        // `#3062`: the paste chips belonged to the line a session was being asked in. The next
        // session is a new conversation and its composer starts empty — chips left over expanded
        // into text no line had asked for.
        self.pastes.clear();
        self.clear_transcript();
    }

    /// `#657`: put the list the store answered with above the prompt. `None` — a session with no
    /// plan, or one whose plan was just cleared — draws no panel at all, which is what "nothing to
    /// show" has to look like on a surface that is reprinted every frame.
    /// `#713`: the rows the panel draws, refreshed from the registry on the clock.
    ///
    /// A separate setter from `set_tasks`, which opens the picker: the panel is a read-out and
    /// updates on its own, while the picker is something a person asked for. Nothing here touches
    /// the note line, so a run that starts while you are typing does not interrupt you.
    pub fn set_task_rows(&mut self, rows: Vec<eclipse_core::tasks::Row>) {
        if rows.is_empty() {
            self.set_section_open(eclipse_core::panel::Kind::Background, false);
        }
        self.tasks = rows;
    }

    /// `#1166`: the flare rows the panel's third section draws, on the same clock as the background
    /// ones.
    ///
    /// A separate setter for the same reason `set_task_rows` is separate from `set_tasks`: this is
    /// the read-out and nothing here touches the note line or opens a picker. A run that ended with
    /// `failed`/`cancelled` opens the section by itself (`Section::has_news`), so nobody has to be
    /// told to go and look.
    pub fn set_flare_rows(&mut self, rows: Vec<eclipse_core::session::FlareRunRow>) {
        if rows.is_empty() {
            self.set_section_open(eclipse_core::panel::Kind::Flare, false);
        }
        self.flares = rows;
    }

    /// Whether a section of the panel is drawn with its rows.
    pub fn section_open(&self, kind: eclipse_core::panel::Kind) -> bool {
        self.panel_open[kind.index()]
    }

    pub fn set_section_open(&mut self, kind: eclipse_core::panel::Kind, open: bool) {
        self.panel_open[kind.index()] = open;
    }

    /// Flip a section between its one-line header and its rows, answering the new state — what
    /// `/activity <section>` does. Never called from a key handler: the region is a read-out and
    /// owns no keys (`#723`).
    pub fn toggle_section(&mut self, kind: eclipse_core::panel::Kind) -> bool {
        let at = kind.index();
        self.panel_open[at] = !self.panel_open[at];
        self.panel_open[at]
    }

    /// `#3057`: a list that opens is the only surface the keyboard should reach, so the slash
    /// menu goes with it. A menu left open behind a picker came back when the picker closed.
    fn show_picker(&mut self, picker: Picker) {
        self.menu = None;
        self.picker = Some(picker);
    }

    /// `#723`: the children, as a list `enter` can open, one row per child.
    ///
    /// The same shape `/tasks` puts up, because a row that opens a session is the same promise
    /// whether the session is a background run or a child: `enter` reads its transcript, and both
    /// are sessions `eclipse sessions` already lists.
    pub fn set_children(&mut self, children: Vec<eclipse_core::tools_delegate::ChildRun>) {
        self.children = children;
        if self.children.is_empty() {
            self.note(
                NoteKind::Info,
                "this run has delegated nothing: the `delegate` tool is what starts a child",
            );
            // `#3057`: a picker left open over an empty answer was a list of the previous
            // child's rows, still selectable, saying nothing about what happened.
            self.picker = None;
            return;
        }
        let items: Vec<Picked> = self
            .children
            .iter()
            .map(|c| Picked {
                id: c.session_id.clone(),
                title: Some(format!("{} · {}", c.route, c.session_id)),
                note: if c.failed {
                    "failed".to_string()
                } else {
                    String::new()
                },
                ago: String::new(),
                messages: c.iterations,
                preview: match (c.prompt_tokens, c.completion_tokens) {
                    (None, None) => "tokens not reported".to_string(),
                    (p, q) => format!(
                        "{} prompt / {} completion tokens",
                        p.unwrap_or(0),
                        q.unwrap_or(0)
                    ),
                },
            })
            .collect();
        // The cursor rests on the child that failed: it is the row someone opened this list for.
        let cursor = items.iter().position(|p| p.note == "failed").unwrap_or(0);
        self.show_picker(Picker::of(
            PickerKind::Children,
            "child",
            items,
            cursor,
            None,
        ));
    }

    /// `#1971`: a store answer that arrived from off the loop thread.
    ///
    /// Applied only when it belongs to the session the pane has open: a read asked for a session
    /// somebody has since left is that session's history, and drawing it would put another
    /// session's plan above this one's prompt. Answers whether anything on the frame changed.
    pub fn apply_store_read(&mut self, session: Option<String>, read: StoreRead) -> bool {
        if session != self.session {
            return false;
        }
        match read {
            StoreRead::Flares(Some(rows)) => {
                if rows == self.flares {
                    return false;
                }
                self.set_flare_rows(rows);
                true
            }
            // A read that failed says nothing: the rows stay as they were.
            StoreRead::Flares(None) => false,
            StoreRead::Plan(plan) => {
                self.set_plan(plan);
                true
            }
            StoreRead::Children(rows) => {
                self.children = rows;
                true
            }
            // A read that failed says nothing, the same rule the flare rows follow.
            StoreRead::Notices(Some(count)) => {
                if count == self.notices_unread {
                    return false;
                }
                self.notices_unread = count;
                true
            }
            StoreRead::Notices(None) => false,
            // `#3061`: the background panel's rows, the same comparison the flare rows make so a
            // read that changed nothing does not force a repaint.
            StoreRead::Tasks(rows) => {
                if rows == self.tasks {
                    return false;
                }
                self.set_task_rows(rows);
                true
            }
        }
    }

    pub fn set_plan(&mut self, plan: Option<eclipse_core::plans::Plan>) {
        self.plan = plan;
    }

    /// What the endpoint said it serves, kept so `/model 2` means something.
    /// The endpoint's answer to `/model`: keep it for `/model <n>` and put it up as a menu.
    ///
    /// The numbers are kept even though the menu is the way in now, because a name is not always
    /// easy to type and `/model 3` is. What is gone is the need to read a list and retype it.
    /// The same, remembering which route answered: `/model <n>` then resolves against that list,
    /// and the model is set on that route.
    pub fn set_models_from(&mut self, route: Option<String>, models: Vec<String>) {
        if models.is_empty() {
            self.note(
                NoteKind::Warn,
                "the endpoint named no models; set `[provider] model` by hand",
            );
            self.models.clear();
            self.picker = None;
            return;
        }
        self.models = models.clone();
        self.open_models_from(route, models);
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

    /// Fold in what a probe found after a model switch: the window the endpoint advertises and
    /// the rail derived from it. A window of `0` means the probe got nothing, and then the
    /// readout keeps what it has rather than inventing a window or a threshold. A rail of `0`
    /// with a window is real — `compact_at = 0` is the threshold switched off.
    pub fn set_context(&mut self, window: usize, budget: usize) {
        if window > 0 {
            self.status.window = window;
            self.status.budget = budget;
        }
    }

    /// The name in the header is the model that will answer next; keep it honest.
    pub fn set_model_name(&mut self, name: &str) {
        self.model = name.to_string();
        // The readout at the bottom carries the same fact; it must not lag the header.
        self.status.model = name.to_string();
    }

    pub fn note(&mut self, kind: NoteKind, text: impl Into<String>) {
        self.blocks.push(Block::Note {
            kind,
            text: text.into(),
        });
    }

    /// Write an in-progress line and remember where it went, so the answer can settle it in place
    /// (`#2915`, `#2916`).
    ///
    /// The armed index is spent either way: a request that answers in a line replaces the `…` with
    /// what it found, and one that answers by *showing a picker* takes the line away — the picker
    /// is the answer, and a `…` row above it says the answer has not arrived yet.
    pub fn note_pending(&mut self, kind: NoteKind, text: impl Into<String>) {
        self.pending_note = Some(self.blocks.len());
        self.note(kind, text);
    }

    /// Settle the in-progress line at `pending_note` in place: the `…` becomes what the request
    /// actually found (`#2915`, `#2916`).
    ///
    /// The row is *replaced*, never removed — an index into `blocks` is armed for the stopping row
    /// as well, and removing a block shifts every one of them.
    pub fn settle_pending(&mut self, kind: NoteKind, text: impl Into<String>) {
        let armed = self
            .pending_note
            .take()
            .filter(|i| matches!(self.blocks.get(*i), Some(Block::Note { .. })));
        match armed {
            Some(at) => {
                self.blocks[at] = Block::Note {
                    kind,
                    text: text.into(),
                };
            }
            None => self.note(kind, text),
        }
    }

    /// True while a run is in flight. `#646`: the composer stays live then — Enter steers the run
    /// instead of starting a second one, so the session is written to by one turn at a time.
    pub fn busy(&self) -> bool {
        self.running
    }

    /// Whether this session has had a turn at all — a question the reader sent, or an answer that
    /// came back. `#2927`: `/compress` on a brand-new screen reported `compacted: …`, and the
    /// transcript it names does not exist yet. The welcome pane is not a turn, and neither is a
    /// note the interface itself wrote, so the blocks are asked what they are rather than counted.
    pub fn has_turns(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b, Block::User(_) | Block::Reply { .. }))
    }

    /// The last thing the model said, for a `--until` check after a loop tick (`#173`). `None`
    /// before the model has said anything, and never the empty placeholder a fold leaves.
    pub fn last_reply(&self) -> Option<String> {
        self.blocks.iter().rev().find_map(|b| match b {
            Block::Reply { text, .. } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
    }

    /// Fold a runtime event into state. Every arm must be quiet: a run emits hundreds of
    /// deltas and the terminal is redrawn on the loop's schedule, not per event.
    /// Where a tool call's full output goes: `<state>/log/<session>.log`, beside the sessions it
    /// belongs to. The transcript prints one line per call and nothing else, so this file is what
    /// answers "what did that command actually print?" after the fact.
    ///
    /// `#3061`: the path is all this side of the split decides. The writing — `create_dir_all`, the
    /// open, the append — happens in the writer the interface owns (`toollog::spawn`), so no system
    /// call stands between a keystroke and the frame that answers it.
    fn tool_log_path(&self) -> Option<std::path::PathBuf> {
        let env = eclipse_core::config::process_env;
        let state = eclipse_core::config::state_dir_for(&env, self.profile.as_deref())?;
        let file = match &self.session {
            Some(id) => format!("{id}.log"),
            None => "unsaved.log".to_string(),
        };
        Some(state.join("log").join(file))
    }

    /// `#3061`: hand the entry to the writer and return at once. `try_send`, never `send` — a full
    /// queue means the disk is behind, and blocking the thread that reads keys to make room would
    /// trade the thing the queue exists to protect for a log line this function was always allowed
    /// to drop.
    ///
    /// `pub(crate)` because the proof of the offload has to call *this* method, not the queue it
    /// feeds: a test that exercised `try_send` would pass against the inline writer too.
    #[cfg(test)]
    pub(crate) fn log_tool(&self, name: &str, args: &str, output: &str, is_error: bool) {
        let _ = self.try_enqueue_tool_log(name, args, output, is_error, false);
    }

    /// `#3192`, `#3194`: cap `args`/`output` to `toollog::MAX_FIELD_BYTES`, carry `cancelled`,
    /// and return `Err(reason)` if the bounded queue is full or disconnected so the caller can
    /// surface a one-time warning note.
    fn try_enqueue_tool_log(
        &self,
        name: &str,
        args: &str,
        output: &str,
        is_error: bool,
        cancelled: bool,
    ) -> Result<(), &'static str> {
        let Some(tx) = &self.tool_log else {
            return Ok(());
        };
        let Some(path) = self.tool_log_path() else {
            return Ok(());
        };
        tx.try_send(crate::tui::toollog::ToolLine {
            path,
            name: name.to_string(),
            args: crate::tui::toollog::cap_field(args),
            output: crate::tui::toollog::cap_field(output),
            is_error,
            cancelled,
        })
        .map_err(|e| match e {
            std::sync::mpsc::TrySendError::Full(_) => {
                "tool log queue is full; some tool outputs were not written to disk"
            }
            std::sync::mpsc::TrySendError::Disconnected(_) => {
                "tool log writer stopped; tool outputs are no longer being written to disk"
            }
        })
    }

    /// The reply that is still being streamed, wherever it sits in the list.
    ///
    /// `#858`: a note, a steer, a slash command's own blocks or a `Tool` can be appended after the
    /// prose began, so `last_mut()` is not the reply. Scanning backwards also keeps a second reply
    /// from being opened beside the first.
    fn open_reply(&mut self) -> Option<&mut String> {
        self.blocks.iter_mut().rev().find_map(|b| match b {
            Block::Reply { text, done: false } => Some(text),
            _ => None,
        })
    }

    /// Close the newest unfinished block of one kind.
    ///
    /// `#859`: a reasoning block left open pins `printed` (`finished_blocks` stops at the first
    /// unfinished block), which disables the streaming hand-over and re-wraps the whole tail on
    /// every token.
    fn settle(&mut self, kind: BlockKind) {
        for b in self.blocks.iter_mut().rev() {
            let done = match (b, kind) {
                (Block::Reply { done, .. }, BlockKind::Reply) => done,
                (Block::Reasoning { done, .. }, BlockKind::Reasoning) => done,
                _ => continue,
            };
            if !*done {
                *done = true;
                return;
            }
        }
    }

    pub fn on_event(&mut self, event: AgentEvent) {
        self.ticks = self.ticks.wrapping_add(1);
        match event {
            AgentEvent::Delta(text) => {
                self.activity = Activity::Streaming;
                // `#859`: thinking is over the moment answer tokens arrive. Leaving the reasoning
                // block open pinned `app.printed` at it (`finished_blocks` stops at the first
                // unfinished block), which turned off `#837`'s hand-over and re-wrapped the whole
                // reasoning tail on every token.
                self.settle(BlockKind::Reasoning);
                // `#858`: not `last_mut()` — a note, a steer or a slash command can sit between the
                // reply's parts, and the reply is still the block being streamed.
                match self.open_reply() {
                    Some(t) => t.push_str(&text),
                    None => self.blocks.push(Block::Reply { text, done: false }),
                }
            }
            AgentEvent::ReasoningDelta(text) => match self.blocks.last_mut() {
                Some(Block::Reasoning {
                    text: t,
                    done: false,
                }) => t.push_str(&text),
                _ => self.blocks.push(Block::Reasoning { text, done: false }),
            },
            AgentEvent::ToolCallDelta { json, .. } => {
                // Partial arguments for the call currently being composed. Attach only to a
                // running Tool block; a fragment with no call waiting for it is noise.
                if let Some(Block::Tool {
                    args,
                    state: ToolState::Running,
                    ..
                }) = self.blocks.last_mut()
                {
                    args.push_str(&json);
                }
            }
            AgentEvent::Message(text) => {
                self.settle(BlockKind::Reasoning);
                // The complete text supersedes whatever the deltas assembled — and it belongs to
                // the reply that was streaming, wherever that block is now (`#858`): with a note
                // in between, this used to push a second `Block::Reply` while the first stayed
                // open, and both were flushed to scrollback.
                match self.open_reply() {
                    Some(t) => *t = text,
                    None => self.blocks.push(Block::Reply { text, done: true }),
                }
                self.settle(BlockKind::Reply);
                self.activity = Activity::Requesting;
            }
            // `#2426` audit: a sentence the run says about itself. A note and not a reply, so the
            // `Message` that follows cannot replace it — the notice that a pinned route is gone
            // used to travel as a `Delta` and was erased by the answer.
            AgentEvent::Notice(text) => {
                self.note(NoteKind::Warn, text);
            }
            AgentEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                self.settle(BlockKind::Reasoning);
                // `#859`: the prose before a tool call is finished prose. Left open, it kept the
                // watermark on a block the tool call had already followed.
                self.settle(BlockKind::Reply);
                self.activity = Activity::Tool(name.clone());
                self.blocks.push(Block::Tool {
                    call_id,
                    name,
                    args: arguments,
                    state: ToolState::Running,
                    output: String::new(),
                    diff: Vec::new(),
                });
            }
            AgentEvent::ToolResult {
                call_id,
                name,
                output,
                is_error,
            } => {
                // The call this result answers, by id (`#366`). A fallback on the name is kept for
                // an event with no id, which nothing in this build sends — but a wrong mark is
                // worse than an unmatched row, so the id is tried first.
                let target = self
                    .blocks
                    .iter()
                    .position(|b| {
                        matches!(b, Block::Tool { call_id: c, state: ToolState::Running, .. } if !call_id.is_empty() && *c == call_id)
                    })
                    .or_else(|| {
                        self.blocks.iter().position(|b| {
                            matches!(b, Block::Tool { name: n, state: ToolState::Running, .. } if *n == name)
                        })
                    });
                let mut logged = None;
                if let Some(i) = target {
                    // `#1611`: a write's rows come from its own arguments, and the result event
                    // does not carry them — the row does.
                    let rows = match &self.blocks[i] {
                        Block::Tool { name, args, .. } => {
                            rows_for(name, args, &output, self.checkpoints.as_deref())
                        }
                        _ => Vec::new(),
                    };
                    if let Block::Tool {
                        state,
                        output: o,
                        args,
                        diff,
                        ..
                    } = &mut self.blocks[i]
                    {
                        // `#3087`: a call a person stopped is its own state — not `Failed`, which
                        // draws a break on the terminal for a call nothing broke — and the sentence
                        // the loop wrote is what says so (`ToolOutcome::cancelled`).
                        let was_cancelled = eclipse_core::cancel::is_cancelled_sentence(&output);
                        *state = if was_cancelled {
                            ToolState::Cancelled
                        } else if is_error {
                            ToolState::Failed
                        } else {
                            ToolState::Ok
                        };
                        logged = Some((args.clone(), was_cancelled));
                        *o = output.clone();
                        *diff = rows;
                    }
                }
                // The transcript prints one line per call, so this file is the only place the
                // output is kept in full (`#3192`, `#3194`).
                if let Some((args, was_cancelled)) = logged {
                    if let Err(reason) =
                        self.try_enqueue_tool_log(&name, &args, &output, is_error, was_cancelled)
                    {
                        if !self.tool_log_warned {
                            self.tool_log_warned = true;
                            self.note(NoteKind::Warn, reason);
                        }
                    }
                }
                self.activity = Activity::Requesting;
            }
            AgentEvent::TurnStats {
                usage,
                context_tokens,
                budget_tokens,
                ..
            } => {
                self.status
                    .record_with_context(usage, context_tokens, budget_tokens);
            }
            // `#646`: the run read the words at its iteration boundary. They are already in the
            // transcript as the `User` block they were echoed as, so nothing is drawn here — only
            // the count of what is still waiting moves.
            AgentEvent::Steered { text, .. } => {
                // `#723`: the message the run just read leaves the panel's list, and it leaves it
                // here as well as in the queue the frame reads — a front that only learns a count
                // cannot say *which* words are still waiting, and that was the whole complaint.
                if let Some(at) = self.queued.iter().position(|q| q == &text) {
                    self.queued.remove(at);
                }
                // The run emits one event per message it read, and `pending` is the queue after the
                // whole drain — so two messages can arrive carrying the same zero. The list is
                // emptied by the words, not by the count, which is why the words are what it keeps.
                self.activity = Activity::Requesting;
            }
            AgentEvent::SchemaRejected { error, retrying } => {
                let what = if retrying {
                    "reply did not match the schema; asking once more with the error"
                } else {
                    "reply still does not match the schema"
                };
                self.note(NoteKind::Warn, format!("{what}: {error}"));
            }
            AgentEvent::ContextTrimmed {
                turns,
                messages,
                judgement,
                ..
            } => {
                let mut text = format!(
                    "context: {turns} older turn(s), {messages} message(s) replaced by the \
                     compiled handoff"
                );
                match judgement {
                    eclipse_core::JudgementStatus::Off => {}
                    eclipse_core::JudgementStatus::Used { bullets } => {
                        text.push_str(&format!("; {bullets} judgement bullet(s) added"))
                    }
                    eclipse_core::JudgementStatus::Rejected(e) => {
                        text.push_str(&format!("; judgement rejected ({e})"))
                    }
                    eclipse_core::JudgementStatus::Failed(e) => {
                        text.push_str(&format!("; judgement failed ({e})"))
                    }
                }
                self.note(NoteKind::Warn, text);
            }
            // `#1485`: the settled memory write. The start is the status line — the answer is
            // already on screen and the run is not over until the bookkeeping is — and the finish
            // is one line saying what the bank kept, because a write that stored nothing and a
            // bank that was down looked identical from here before.
            AgentEvent::Retain { report } => match report {
                None => self.activity = Activity::Retaining,
                Some(report) => {
                    self.activity = Activity::Idle;
                    let words = if !report.ok {
                        "🧠 bank unreachable".to_string()
                    } else if report.items == 1 {
                        "🧠 1 fact".to_string()
                    } else {
                        format!("🧠 {} facts", report.items)
                    };
                    self.note(NoteKind::Info, words);
                }
            },
            // `#1486`: the recall happened before the first request, so it is a line rather than an
            // activity — `Activity` is for what is happening now, and by the time this is read the
            // archive has already answered. It lands above the run's first tool row because the
            // event does.
            AgentEvent::Recalled { facts } => {
                let words = if facts == 1 {
                    "🧠 recalled 1 memory".to_string()
                } else {
                    format!("🧠 recalled {facts} memories")
                };
                self.note(NoteKind::Info, words);
            }
        }
    }

    /// The run finished (or failed). Unlocks the composer.
    /// Say where the answer came from when it did not come from the first route.
    pub fn on_routed(&mut self, hops: Vec<eclipse_core::router::Hop>) {
        if let Some(line) = eclipse_core::router::describe_hops(&hops) {
            self.note(NoteKind::Info, line);
        }
        self.status.record_hops(hops);
    }

    /// A run that delegated says how many children and what they cost, apart from the run's own
    /// usage.
    pub fn on_delegated(&mut self, children: &[eclipse_core::tools_delegate::ChildRun]) {
        if let Some(line) = eclipse_core::tools_delegate::describe_children(children) {
            self.note(NoteKind::Info, line);
        }
        self.children = children.to_vec();
    }

    /// `#870`: a card or a question whose run ended is a card nobody can answer — its oneshot is
    /// gone. Left up, it took every key and said nothing.
    ///
    /// `#1089`: and the same for the cards still waiting their turn. `#870` cleared the two on the
    /// frame; the queues behind them outlived a `/stop` or a failed run, so the next run's first
    /// answered card pulled a dead call's approval up — with a oneshot whose receiver was gone, and
    /// an approval in the transcript that belonged to no run.
    ///
    /// `#3049`: the same list when the *interface* is leaving rather than the run, which is why it
    /// is one method both call. A card missed here is a `oneshot::Sender` outliving the run that is
    /// waiting on it, and that kept the run blocked for the whole three-second exit flush.
    pub fn clear_cards(&mut self) {
        self.approval = None;
        self.asking = None;
        self.secret = None;
        self.pending_approvals.clear();
        self.pending_questions.clear();
    }

    pub fn on_done(&mut self, outcome: Result<(String, eclipse_core::runtime::RunEnd), String>) {
        // `#2995`: a run that spent its budget is the one ending with work left in it, so the
        // verdict line offers `▶ Continue` for exactly this turn and no other. Recorded from the
        // engine's own `RunEnd`, not inferred from the reply — a summary and an answer are both
        // text, and only the ending says which one was read. `#3015`: a turn cut off at its own
        // wall clock leaves work in the same way, so the control is offered for it too.
        self.budget_ended = matches!(
            outcome,
            Ok((_, end)) if end.stopped_short()
        );
        self.running = false;
        self.clear_cards();
        self.run_started = None;
        self.activity = Activity::Idle;
        // Whatever was still queued is no longer this run's: the loop either read it, or hands it
        // to the next turn. Either way the readout stops counting it here.
        self.queued.clear();
        // `#615`: a cancel lands here too, and this used to settle only the last reply. A run
        // stopped mid-thought then committed a `thinking` line that never ended, and one stopped
        // mid-tool a running `⏺` that never resolved — the transcript went on saying that work was
        // happening when nothing was.
        for block in self.blocks.iter_mut() {
            match block {
                Block::Reply { done, .. } | Block::Reasoning { done, .. } => *done = true,
                Block::Tool { state, output, .. } if *state == ToolState::Running => {
                    *state = ToolState::Failed;
                    *output =
                        "no result: the run was interrupted before this call returned".to_string();
                }
                _ => {}
            }
        }
        match outcome {
            Ok((id, _)) => {
                self.session = Some(id);
                self.status.session = self.session.clone();
                self.last_error = None;
            }
            Err(e) => {
                // `#2904`: a cancel pushed `! stopping…` into the transcript when the key was
                // pressed, and the run's end is what settles it. Resolved *in place*, where the
                // person is already looking, rather than stacked under it: one row, and it says
                // what happened instead of what was about to.
                match self
                    .stopping
                    .take()
                    .filter(|i| matches!(self.blocks.get(*i), Some(Block::Note { .. })))
                {
                    Some(at) => {
                        self.blocks[at] = Block::Note {
                            kind: NoteKind::Error,
                            text: e.clone(),
                        };
                    }
                    None => self.note(NoteKind::Error, e.clone()),
                }
                self.last_error = Some(e);
            }
        }
    }

    pub fn answer_approval(&mut self, choice: Choice) {
        if let Some(a) = self.approval.take() {
            // `#1921`: a card whose gate has already gone — a timeout, or a cancel that dropped the
            // receiver — has nobody left to tell. The send used to fail silently here, so a key
            // pressed on a stale card looked like a decision that had been taken, and the frame
            // moved on to the next one.
            if a.reply.is_closed() {
                self.note(
                    NoteKind::Warn,
                    format!(
                        "`{}` is no longer waiting for an answer; that key changed nothing",
                        a.tool
                    ),
                );
            } else {
                let _ = a.reply.send(choice);
            }
        }
        self.show_next_card();
    }

    /// `#1921`: take the card whose gate stopped waiting for it off the frame.
    ///
    /// Only the cards the run gave up on go: a card whose receiver is still open has not timed out
    /// at all, and a card for another tool is another gate's. `#2075`: the timeout names the call,
    /// not the card, so *every* waiting card of that call goes — the one on the frame and any queued
    /// behind it. Answers whether anything moved.
    pub fn expire_approval(&mut self, tool: &str) -> bool {
        // `#2075`: a queued card left behind here would be put up by `show_next_card` with a
        // receiver that is already gone, and every key pressed on it would say it changed nothing.
        let queued = self.pending_approvals.len();
        self.pending_approvals
            .retain(|a| a.tool != tool || !a.reply.is_closed());
        let drained = self.pending_approvals.len() != queued;
        let expired = self
            .approval
            .as_ref()
            .is_some_and(|a| a.tool == tool && a.reply.is_closed());
        if !expired {
            if drained {
                self.show_next_card();
            }
            return drained;
        }
        self.approval = None;
        self.note(
            NoteKind::Warn,
            format!("`{tool}` was not answered within the approval timeout; the run went on"),
        );
        self.show_next_card();
        true
    }

    /// Put a card on the frame, or hold it until the frame is free (`#997`, `#1067`).
    ///
    /// One card at a time — the approval, the question, never both — because each of them owns
    /// the keyboard. A card queued here keeps its reply sender alive, so the gate it belongs to
    /// keeps waiting for a person instead of being resolved by a dropped channel.
    pub fn offer_approval(&mut self, card: Approval) {
        // `#2213`: the card owns the keyboard, so the `/` menu cannot survive it. Left open under
        // the card, it came back the moment the card closed — still listing commands for the word
        // the card arrived over, while type-ahead had already changed the line, and Enter ran the
        // stale command instead of the line that was on screen.
        self.menu = None;
        if self.approval.is_none() && self.asking.is_none() {
            self.approval = Some(card);
        } else {
            self.pending_approvals.push_back(card);
        }
    }

    /// The same for a model's question (`#1067`).
    pub fn offer_question(&mut self, asking: Asking) {
        // `#2213`: a question is a card too, and closes the menu the same way.
        self.menu = None;
        if self.approval.is_none() && self.asking.is_none() {
            self.asking = Some(asking);
        } else {
            self.pending_questions.push_back(asking);
        }
    }

    /// Put the next queued card up, once the frame is free.
    pub fn show_next_card(&mut self) {
        if self.approval.is_some() || self.asking.is_some() {
            return;
        }
        // Approvals go first: a call is waiting on that answer, and a question asked after it
        // cannot make the call happen.
        //
        // `#2075`: a card whose gate gave up while it waited is thrown away rather than put up —
        // its receiver is gone, so the key pressed on it would report that it changed nothing.
        // `#2076`: and a card starts its grace window when it reaches the frame, not when it was
        // queued, or one that waited longer than 300 ms behind another arrived already settled and
        // took the first keystroke of type-ahead the `#855` guard keeps away from an answer.
        while let Some(mut next) = self.pending_approvals.pop_front() {
            if next.reply.is_closed() {
                continue;
            }
            next.opened = std::time::Instant::now();
            self.approval = Some(next);
            return;
        }
        // `#3193`: skip queued questions whose reply channel already closed (matching
        // `pending_approvals`), so stale questions from cancelled runs are never shown.
        while let Some(next) = self.pending_questions.pop_front() {
            if next.reply.is_closed() {
                continue;
            }
            self.asking = Some(next);
            return;
        }
    }

    /// `#714`, `#3193`: answer the model's question and close the panel. Surface a warning note if
    /// the receiver already closed instead of silently discarding the user's answer.
    pub fn answer_asking(&mut self, answer: eclipse_core::question::Answer) {
        if let Some(a) = self.asking.take() {
            if a.reply.is_closed() || a.reply.send(answer).is_err() {
                self.note(
                    NoteKind::Warn,
                    "that question expired before your answer could be delivered",
                );
            }
        }
        self.show_next_card();
    }

    /// `#2407`: put the masked secret prompt on the frame. It is never queued behind a card: the
    /// tool call that raised it is the call the run is stopped on.
    pub fn offer_secret(&mut self, prompt: SecretPrompt) {
        self.menu = None;
        self.secret = Some(prompt);
    }

    /// `#2407`: answer the secret prompt and close it. A closed receiver means the run ended
    /// meanwhile, which is the same as nobody answering it.
    pub fn answer_secret(&mut self, answer: eclipse_core::question::SecretAnswer) {
        if let Some(p) = self.secret.take() {
            let _ = p.reply.send(answer);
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

    /// Take a paste from the terminal.
    ///
    /// Short single-line text goes into the line, because that is what a person pasting a path or
    /// a word means. Anything else becomes a numbered chip and is kept for `expand_pastes`: a
    /// composer is one line, so prose pasted into it would either be unreadable or — before
    /// bracketed paste was enabled — a submission per newline.
    pub fn take_paste(&mut self, text: &str) {
        // Terminals disagree about `\r`; a paste is text, so flatten it here rather than making
        // every reader below think about it.
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let lines = text.lines().count().max(1);
        if lines == 1 && text.chars().count() <= PASTE_INLINE_LIMIT {
            // `#870`: `lines()` counts `"path\n"` as one line, and the newline then went into a
            // composer that has one row — the cursor could not get past it.
            self.insert_str(text.trim_end_matches('\n'));
            return;
        }
        // `#870`: chips were numbered by `pastes.len()`, so deleting one made the next paste reuse
        // its number and two chips in the line could carry the same label. The counter only moves
        // forward.
        let number = self.next_paste;
        self.next_paste += 1;
        let chip = format!(
            "[Pasted #{number}: {lines} line(s), {} chars]",
            text.chars().count()
        );
        self.insert_str(&chip);
        self.pastes.push(Paste { chip, text });
    }

    /// The line with its chips put back. A chip that is no longer in the line (deleted, or
    /// backspaced away as a unit) is not resurrected: the text was dropped with it.
    pub fn expand_pastes(&self, line: &str) -> String {
        let mut out = line.to_string();
        for paste in &self.pastes {
            if out.contains(&paste.chip) {
                out = out.replacen(&paste.chip, &paste.text, 1);
            }
        }
        out
    }

    /// Drop the pastes whose chip is no longer in the line (`#3062`).
    ///
    /// `expand_pastes` already ignores a chip that is gone, so a stale entry was harmless to the
    /// text — but it was not harmless to `next_paste`'s numbering nor to `chip_before_cursor`, which
    /// walked a list of chips that could no longer be typed. `kill_to_end` and the deletion paths
    /// call this so the list is the line's chips and nothing else.
    fn prune_pastes(&mut self) {
        let input = &self.input;
        self.pastes.retain(|p| input.contains(&p.chip));
    }

    /// The chip that ends exactly at the cursor, if any. `backspace` deletes it whole: a chip is
    /// one thing a person put there, and deleting it a character at a time was how you ended up
    /// with `[Pasted #1: 1,9` and a paste you could no longer see.
    fn chip_before_cursor(&self) -> Option<usize> {
        let at = self.byte_at(self.cursor);
        self.pastes
            .iter()
            .position(|p| self.input[..at].ends_with(&p.chip))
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

    fn set_input(&mut self, text: String) {
        self.input = text;
        self.end();
        self.history.reset();
    }

    /// Open the menu for the line as it stands. Not while a picker or an approval is up, and
    /// only for a line that is a command word being typed.
    fn open_menu(&mut self, items: Vec<&'static Command>) {
        if self.picker.is_some() || self.approval.is_some() {
            return;
        }
        // Reaching here is an explicit ask — Tab — and an explicit ask outranks an earlier Esc:
        // Esc said "not the list as I type", not "never complete this line for me".
        self.menu_dismissed = false;
        // An empty list is still a menu: the line is a command word and nothing matches it, and
        // that is worth one row of screen rather than a menu that vanishes (#253).
        self.menu = Some(Menu { items, cursor: 0 });
    }

    /// Re-filter after the line changed. Keeps the highlight on the same command when it is still
    /// listed.
    ///
    /// The menu belongs to the line rather than to the keystroke that opened it: while the line is a
    /// command word the list is on screen, filtered, and when nothing matches it says so. This used
    /// to `take()` the menu and return on `Completion::None`, so the first wrong letter dropped it
    /// for the rest of the line and backspace had nothing left to refilter (#253).
    pub fn refilter_menu(&mut self) {
        if self.menu_dismissed || self.picker.is_some() || self.approval.is_some() {
            return;
        }
        // A space, or the `/` deleted: the line is prose now, and the menu goes for good.
        if !commands::is_command_word(&self.input) {
            self.menu = None;
            return;
        }
        // Where the highlight was, before the list it pointed into is replaced.
        let was = self.menu.take().and_then(|menu| menu.current());
        let items = commands::matching(&self.input, Front::Tui);
        let cursor = was
            .and_then(|c| items.iter().position(|i| *i == c))
            .unwrap_or(0);
        self.menu = Some(Menu { items, cursor });
    }

    /// Tab outside the menu: fill in a unique match, open the menu on several, else nothing.
    /// Only with the cursor at the end of the line, where completing cannot strand text.
    pub fn complete_command(&mut self) {
        if self.cursor != self.input.chars().count() {
            return;
        }
        match commands::complete(&self.input, Front::Tui) {
            Completion::Unique(c) => {
                let filled = c.fill(&self.input);
                self.set_input(filled);
            }
            Completion::Several(found) => self.open_menu(found),
            Completion::None => {}
        }
    }

    /// Put the highlighted command into the line and close the menu, without running it.
    pub fn accept_menu(&mut self) {
        if let Some(menu) = self.menu.take() {
            if let Some(c) = menu.current() {
                let filled = c.fill(&self.input);
                self.set_input(filled);
            }
        }
    }

    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        self.menu_dismissed = false;
        self.history.reset();
        text
    }

    /// Put a line back after a press that could not be taken — a steer the queue refused, a `!`
    /// line that arrived while a run was working. The words were already taken off the line, and
    /// a refusal that also swallowed what was typed is two failures.
    pub fn restore_line(&mut self, text: impl Into<String>) {
        self.input = text.into();
        self.cursor = self.input.chars().count();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some(idx) = self.chip_before_cursor() {
            let chip = self.pastes.remove(idx).chip;
            let at = self.byte_at(self.cursor);
            let start = at - chip.len();
            self.input.replace_range(start..at, "");
            self.cursor -= chip.chars().count();
            self.history.reset();
            return;
        }
        // `#3062`: one grapheme, so Backspace takes a ZWJ cluster whole. The chip arm above already
        // removes a chip by its length; this is the ordinary case.
        let step = self.cluster_before(self.cursor).unwrap_or(1);
        let end = self.byte_at(self.cursor);
        let start = self.byte_at(self.cursor - step);
        self.input.replace_range(start..end, "");
        self.cursor -= step;
        self.history.reset();
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.input.chars().count() {
            return;
        }
        // `#3062`: and `Delete` likewise takes the cluster ahead of the cursor whole.
        let step = self.cluster_at(self.cursor).unwrap_or(1);
        let start = self.byte_at(self.cursor);
        let end = self.byte_at(self.cursor + step);
        self.input.replace_range(start..end, "");
        self.prune_pastes();
        self.history.reset();
    }

    /// `⌃Backspace`: remove to the boundary `⌃←` would land on (`#1302`). A chip immediately
    /// before the cursor goes whole, exactly as `Backspace` removes it.
    pub fn delete_word_left(&mut self) {
        if self.chip_before_cursor().is_some() {
            self.backspace();
            return;
        }
        let start = self.word_left_of(self.cursor);
        if start == self.cursor {
            return;
        }
        let from = self.byte_at(start);
        let to = self.byte_at(self.cursor);
        self.input.replace_range(from..to, "");
        self.cursor = start;
        self.history.reset();
    }

    /// `⌃Delete`: remove to the boundary `⌃→` would land on.
    pub fn delete_word_right(&mut self) {
        let end = self.word_right_of(self.cursor);
        if end == self.cursor {
            return;
        }
        let from = self.byte_at(self.cursor);
        let to = self.byte_at(end);
        self.input.replace_range(from..to, "");
        self.history.reset();
    }

    /// `⌃←`: the start of the previous word (`#1302`).
    pub fn move_word_left(&mut self) {
        self.cursor = self.word_left_of(self.cursor);
    }

    /// `⌃→`: the start of the next word.
    pub fn move_word_right(&mut self) {
        self.cursor = self.word_right_of(self.cursor);
    }

    /// Where a word motion to the left stops: past any spaces, then across a run of one class.
    /// Never inside a paste chip — its label is one thing a person put there.
    fn word_left_of(&self, from: usize) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        let mut at = from.min(chars.len());
        while at > 0 && chars[at - 1].is_whitespace() {
            at -= 1;
        }
        if at > 0 {
            let class = char_class(chars[at - 1]);
            while at > 0 && char_class(chars[at - 1]) == class {
                at -= 1;
            }
        }
        self.out_of_chips(at, true)
    }

    /// Where a word motion to the right stops: the end of a run of one class and the spaces after
    /// it, which is the start of the next word or punctuation run — never a space.
    fn word_right_of(&self, from: usize) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        let len = chars.len();
        let mut at = from.min(len);
        if at < len {
            let class = char_class(chars[at]);
            while at < len && char_class(chars[at]) == class {
                at += 1;
            }
        }
        while at < len && chars[at].is_whitespace() {
            at += 1;
        }
        self.out_of_chips(at, false)
    }

    /// Move `at` out of the inside of a paste chip: to its start when the motion came from the
    /// right, to its end when it came from the left.
    fn out_of_chips(&self, at: usize, to_start: bool) -> usize {
        for (start, end) in self.chip_spans() {
            if start < at && at < end {
                return if to_start { start } else { end };
            }
        }
        at
    }

    /// The character range each paste chip occupies in the line, so a motion can treat a chip as
    /// one unit rather than as its label's characters (`#1302`).
    fn chip_spans(&self) -> Vec<(usize, usize)> {
        let mut spans: Vec<(usize, usize)> = self
            .pastes
            .iter()
            .filter_map(|paste| {
                let at = self.input.find(&paste.chip)?;
                let start = self.input[..at].chars().count();
                Some((start, start + paste.chip.chars().count()))
            })
            .collect();
        spans.sort_unstable();
        spans
    }

    /// Where each drawn row of the composer begins (`#1302`). `prompt_room` is the width the last
    /// frame gave; before any frame has run there is one row, which is what the line was.
    fn row_starts(&self) -> Vec<usize> {
        if self.prompt_room == 0 {
            return vec![0];
        }
        crate::tui::view::prompt_rows(&self.input, self.prompt_room)
    }

    /// The index of the row `cursor` is drawn on; a cursor at a row's end belongs to the next one.
    fn row_of(starts: &[usize], cursor: usize) -> usize {
        starts.partition_point(|&s| s <= cursor).saturating_sub(1)
    }

    /// The cells between a row's start and `at`, the same arithmetic the drawing uses.
    fn cells_from(chars: &[char], starts: &[usize], row: usize, at: usize) -> usize {
        chars[starts[row]..at.min(chars.len())]
            .iter()
            .map(|ch| unicode_width::UnicodeWidthChar::width(*ch).unwrap_or(0))
            .sum()
    }

    /// The character `col` cells into `row`, or the row's end when it is shorter than that.
    fn at_column(chars: &[char], starts: &[usize], row: usize, col: usize) -> usize {
        let end = starts.get(row + 1).copied().unwrap_or(chars.len());
        let mut used = 0usize;
        let mut at = starts[row];
        while at < end {
            let w = unicode_width::UnicodeWidthChar::width(chars[at]).unwrap_or(0);
            if used + w > col {
                break;
            }
            used += w;
            at += 1;
        }
        at
    }

    /// `⌃↑`: the drawn row above, at the same column where that row is long enough (`#1302`).
    pub fn move_row_up(&mut self) {
        let starts = self.row_starts();
        let row = Self::row_of(&starts, self.cursor);
        if row == 0 {
            return;
        }
        let chars: Vec<char> = self.input.chars().collect();
        let col = Self::cells_from(&chars, &starts, row, self.cursor);
        self.cursor = Self::at_column(&chars, &starts, row - 1, col);
    }

    /// `⌃↓`: the drawn row below, at the same column where that row is long enough.
    pub fn move_row_down(&mut self) {
        let starts = self.row_starts();
        let row = Self::row_of(&starts, self.cursor);
        if row + 1 >= starts.len() {
            return;
        }
        let chars: Vec<char> = self.input.chars().collect();
        let col = Self::cells_from(&chars, &starts, row, self.cursor);
        self.cursor = Self::at_column(&chars, &starts, row + 1, col);
    }

    /// `Home`: the start of the drawn row the cursor is on (`#1302`). `⌃A` is still [`App::home`],
    /// the start of the whole message.
    pub fn home_row(&mut self) {
        let starts = self.row_starts();
        self.cursor = starts[Self::row_of(&starts, self.cursor)];
    }

    /// `End`: the end of the drawn row the cursor is on. `⌃E` is still [`App::end`].
    ///
    /// `#3062`: this set the cursor to `starts[row + 1]` — the *first* character of the next row —
    /// so `End` on a soft-wrapped line jumped the cursor onto the following line at column 0 instead
    /// of to the end of the row the reader was on. The row's own end is one char before that start,
    /// or the whole input when this is the last row.
    pub fn end_row(&mut self) {
        let starts = self.row_starts();
        let row = Self::row_of(&starts, self.cursor);
        self.cursor = match starts.get(row + 1) {
            // A wrapped row ends where the next one begins — not at its first character.
            Some(&next) => next.saturating_sub(1),
            None => self.input.chars().count(),
        };
    }

    pub fn move_left(&mut self) {
        // `#3062`: one *grapheme*, not one `char`. `"a👩‍🔬b"` is four chars and three graphemes;
        // stepping by char stopped the cursor inside the ZWJ sequence, where the caret drew over
        // half a glyph and the next Backspace took the woman and left the microscope.
        self.cursor -= self.cluster_before(self.cursor).unwrap_or(0);
    }

    pub fn move_right(&mut self) {
        self.cursor += self.cluster_at(self.cursor).unwrap_or(0);
        if self.cursor > self.input.chars().count() {
            self.cursor = self.input.chars().count();
        }
    }

    /// How many chars the cluster ending at `at` takes, or `None` at the start of the line.
    fn cluster_before(&self, at: usize) -> Option<usize> {
        if at == 0 {
            return None;
        }
        let byte = self.byte_at(at);
        let head = &self.input[..byte];
        head.grapheme_indices(true)
            .next_back()
            .map(|(start, _)| head[start..].chars().count())
    }

    /// How many chars the cluster starting at `at` takes, or `None` at the end of the line.
    fn cluster_at(&self, at: usize) -> Option<usize> {
        if at >= self.input.chars().count() {
            return None;
        }
        let byte = self.byte_at(at);
        self.input[byte..]
            .graphemes(true)
            .next()
            .map(|cluster| cluster.chars().count())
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
        // `#3062`: the chips went with the line. Left behind they outlived the text they stood for,
        // and `chip_before_cursor` walked a list of chips nobody could type any more.
        self.pastes.clear();
        self.history.reset();
        // The line is gone, so the dismissal was about a line that no longer exists.
        self.menu_dismissed = false;
        self.menu = None;
    }

    /// `Ctrl+K`: drop everything from the cursor to the end of the line (`#3062`).
    ///
    /// The inline arm in `act` truncated `app.input` itself, so the kill left the paste list, the
    /// history position and the slash menu all describing a line that no longer existed.
    pub fn kill_to_end(&mut self) {
        let at = self.byte_at(self.cursor);
        if at < self.input.len() {
            self.input.truncate(at);
            self.prune_pastes();
            self.history.reset();
            self.refilter_menu();
        }
    }

    pub fn earlier(&mut self) {
        if let Some(line) = self.history.previous(&self.input) {
            self.input = line;
            // `#3062`: a recalled line has no chips in it, so the pastes they stood for go too.
            self.pastes.clear();
            self.end();
        }
    }

    pub fn later(&mut self) {
        if let Some(line) = self.history.next() {
            self.input = line;
            self.pastes.clear();
            self.end();
        }
    }

    /// Show reasoning in full, or fold it back to its preview. Printed blocks keep the state they
    /// were printed at; this governs the tail and everything printed from now on.
    pub fn toggle_thinking(&mut self) {
        self.show_thinking = !self.show_thinking;
    }

    /// The fold state block `index` renders at: its frozen one once printed, else the live flag.
    pub fn fold_for(&self, index: usize) -> bool {
        self.fold
            .get(index)
            .copied()
            .flatten()
            .unwrap_or(self.show_thinking)
    }

    /// What `/reasoning`'s display flag says for one block: its frozen value once printed, the live
    /// one before that. Same rule as [`App::fold_for`], for the same reason — a printed block cannot
    /// change height in the terminal's scrollback.
    pub fn display_for(&self, index: usize) -> crate::reasoning_cli::Mode {
        if index < self.printed {
            if let Some(frozen) = self.frozen_display.get(index) {
                return *frozen;
            }
        }
        self.reasoning
            .as_ref()
            .map(|live| live.display)
            .unwrap_or(crate::reasoning_cli::Mode::Folded)
    }

    /// Freeze everything before `upto` at the fold state it is about to be printed with.
    pub fn freeze_printed(&mut self, upto: usize) {
        self.freeze_fold(upto);
        // The display mode is frozen with it, and only for the blocks being printed now: `/reasoning
        // hide` after a turn must not retract lines the terminal already holds, and `/reasoning
        // full` must not claim to open them.
        if self.frozen_display.len() < self.blocks.len() {
            self.frozen_display
                .resize(self.blocks.len(), crate::reasoning_cli::Mode::Folded);
        }
        let live = self
            .reasoning
            .as_ref()
            .map(|live| live.display)
            .unwrap_or(crate::reasoning_cli::Mode::Folded);
        for i in self.printed..upto {
            if let Some(slot) = self.frozen_display.get_mut(i) {
                *slot = live;
            }
        }
        self.printed = upto;
        self.forget_tail();
    }

    /// The fold half of [`App::freeze_printed`] and nothing else — every block before `upto` takes
    /// the state it is about to be printed at, and the watermark does not move (`#2910`).
    ///
    /// Split out because the promise a folded summary row prints (`^T shows it all` while the block
    /// is still on screen, `^T prints it below` once it is in the scrollback, which `view` reads as
    /// `fold[i] == Some(false)`) is decided at *layout* time, and the layout happens before the
    /// watermark moves. Freezing only afterwards printed the row promising a toggle the freeze was
    /// about to take away.
    pub fn freeze_fold(&mut self, upto: usize) {
        if self.fold.len() < self.blocks.len() {
            self.fold.resize(self.blocks.len(), None);
        }
        for slot in self.fold.iter_mut().take(upto) {
            if slot.is_none() {
                *slot = Some(self.show_thinking);
            }
        }
    }
}

/// The cache share as the read-out prints it, or `None` when the server said nothing we can
/// divide by. `#2439`: the arithmetic lives in [`eclipse_core::usage::cache_share_text`], so the
/// terminal, the full-screen read-out and the dashboard cannot round it three different ways.
pub fn cache_share_text(u: &TurnUsage) -> Option<String> {
    eclipse_core::usage::cache_share_text(u.cached_tokens?, u.prompt_tokens?)
}

/// Whether `path` sits under `home` as a directory, rather than merely starting with its text.
pub fn abbreviates_to_home(path: &str, home: &str) -> bool {
    if home.is_empty() || !path.starts_with(home) {
        return false;
    }
    match path[home.len()..].chars().next() {
        None => true,
        Some('/') => home != "/",
        Some(_) => false,
    }
}

/// `12.3` for a token/s figure, `--` when the server said nothing we can divide by.
pub fn tokens_per_sec_text(u: &TurnUsage) -> String {
    match u.tokens_per_sec() {
        Some(t) => format!("{t:.0} t/s"),
        None => "--".to_string(),
    }
}

/// `$HOME/x` as `~/x`, cut to `room` cells. The header is one line and the workspace is the least
/// important thing on it.
///
/// Cells, not chars (`#1466`), and the cut keeps whole clusters: a CJK path is two columns per
/// `char`, so a `char` budget cut it late and the header overflowed, while a combining-mark path
/// cut it early and threw away room it had. `room` is what the row has left, so the ellipsis is
/// budgeted inside it rather than added on top.
pub fn short_path(path: &str, room: usize) -> String {
    let shown = match std::env::var("HOME") {
        // A *path* prefix, not a string one (`#777`): `HOME=/home/bob` made `/home/bobby/proj`
        // into `~by/proj`, a path that does not exist. `HOME=/` abbreviates nothing.
        Ok(home) if abbreviates_to_home(path, &home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    };
    if unicode_width::UnicodeWidthStr::width(shown.as_str()) <= room {
        return shown;
    }
    // Keep the tail — the last directories identify a workspace better than the root does. Walk
    // back a cluster at a time, so one cell is held for the ellipsis and a wide cluster that does
    // not fit is dropped whole instead of being drawn as half a glyph.
    let mut left = room.saturating_sub(1);
    let mut at = shown.len();
    for (i, cluster) in shown.grapheme_indices(true).rev() {
        let w = unicode_width::UnicodeWidthStr::width(cluster);
        if w > left {
            break;
        }
        left -= w;
        at = i;
    }
    format!("…{}", &shown[at..])
}

/// The context line: used/window, a bar with the compaction threshold marked, and the share of
/// the window. The wording and the arithmetic are `eclipse_core::contextbar`'s (`#264`) — the
/// dashboard draws this same string — so the denominator is the model's window here too, never the
/// rail, and a window nobody stated is said rather than drawn against.
pub fn context_text(status: &Status, width: usize) -> String {
    status.reading().text(width)
}

/// Whether the prompt has gone past the compaction tripwire — the same reading, so the colour and
/// the shape cannot disagree about where the threshold is.
pub fn context_passed(status: &Status) -> bool {
    status.reading().passed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status;

    /// `#1486`: a recall is a line, not an activity — by the time it is read the archive has already
    /// answered, and the run's own status takes the status row straight back.
    #[test]
    fn a_recall_is_one_line_above_what_the_turn_did() {
        let mut a = app();
        a.on_event(AgentEvent::Recalled { facts: 3 });
        assert!(
            a.blocks
                .iter()
                .any(|b| matches!(b, Block::Note { text, .. } if text == "🧠 recalled 3 memories")),
            "the block does not say it was recalled for: {:?}",
            a.blocks
        );
        assert!(
            matches!(a.activity, Activity::Idle),
            "a finished recall must not leave the status row busy"
        );
        a.on_event(AgentEvent::Recalled { facts: 1 });
        assert!(
            a.blocks
                .iter()
                .any(|b| matches!(b, Block::Note { text, .. } if text == "🧠 recalled 1 memory")),
            "one memory reads as one memory: {:?}",
            a.blocks
        );
    }

    /// `#1485`: the memory write is a status while it runs and one line when it ends — a bank that
    /// stored nothing and a bank that was down must not look the same.
    #[test]
    fn the_memory_write_shows_on_the_status_line_and_then_says_what_the_bank_kept() {
        let mut a = app();
        a.on_event(AgentEvent::Retain { report: None });
        assert!(
            matches!(a.activity, Activity::Retaining),
            "the run has answered and the bank is still working"
        );
        let report = |ok: bool, items: usize| eclipse_core::memory_bank::RetainReport {
            at_ms: 0,
            ok,
            bank: "eclipse".into(),
            url: "http://127.0.0.1:9177".into(),
            items,
            operation: None,
            error: (!ok).then(|| "the bank did not answer".to_string()),
        };
        a.on_event(AgentEvent::Retain {
            report: Some(report(true, 3)),
        });
        assert!(matches!(a.activity, Activity::Idle));
        assert!(
            a.blocks
                .iter()
                .any(|b| matches!(b, Block::Note { text, .. } if text == "🧠 3 facts")),
            "the block ends with what the bank kept: {:?}",
            a.blocks
        );
        a.on_event(AgentEvent::Retain {
            report: Some(report(false, 0)),
        });
        assert!(
            a.blocks
                .iter()
                .any(|b| matches!(b, Block::Note { text, .. } if text == "🧠 bank unreachable")),
            "a write that did not land says so: {:?}",
            a.blocks
        );
    }

    fn app() -> App {
        App::new(Status::new("m", "h:1", 1000, "/w".into()), "m", "/w", None)
    }

    /// A question, as the loop hands one to the panel.
    fn asked() -> eclipse_core::question::Asked {
        eclipse_core::question::Asked {
            question: "Which lane?".into(),
            options: vec![eclipse_core::question::Offered {
                label: "fast".into(),
                description: None,
            }],
            multi: false,
        }
    }

    /// `#1067`: a question that arrives while an approval is on the frame is queued, not pasted
    /// over it — the approval's reply sender survives, so the call it gates is still the person's
    /// to answer.
    #[test]
    fn a_question_waits_its_turn_behind_an_approval() {
        let mut a = app();
        let (approval_tx, mut approval_rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "rm -rf /".into(), approval_tx);
        card.backdate();
        a.offer_approval(card);
        let (question_tx, _question_rx) = tokio::sync::oneshot::channel();
        a.offer_question(Asking::new(asked(), question_tx));

        assert!(
            a.asking.is_none(),
            "the question is queued, not drawn over the approval"
        );
        assert_eq!(a.pending_questions.len(), 1);
        assert!(a.approval.is_some(), "the approval is still the card up");

        a.answer_approval(Choice::Once);
        assert_eq!(
            approval_rx.try_recv().expect("the approval was answered"),
            Choice::Once
        );
        assert!(a.approval.is_none());
        assert!(a.asking.is_some(), "the queued question takes the frame");
        assert!(a.pending_questions.is_empty());
    }

    /// `#2213`: the card owns the keyboard, and a `/` menu left open under it came back the moment
    /// the card closed — still filtered for the word it was opened on while type-ahead had changed
    /// the line, so Enter ran the stale command. Nothing else closed it: `refilter_menu` ignores
    /// the line while a card is up, and the overlay prefers the card only until it is answered.
    #[test]
    fn a_card_arriving_closes_the_command_menu_under_it() {
        let mut a = app();
        a.input = "/he".into();
        a.cursor = 3;
        a.refilter_menu();
        assert!(a.menu.is_some(), "the menu is up on the word");

        let (tx, _held) = tokio::sync::oneshot::channel();
        a.offer_approval(Approval::new("shell".into(), "ls".into(), tx));
        assert_eq!(a.overlay(), Overlay::Approval);
        assert!(a.menu.is_none(), "the card takes the menu with it");

        // Type-ahead on the card is the composer's, and must not put the old list back.
        a.insert(' ');
        assert!(a.menu.is_none(), "a card is not a menu");

        // Answering leaves the line, not a list opened on a word that has since changed.
        a.answer_approval(Choice::Once);
        assert_eq!(a.overlay(), Overlay::Line, "the line, not the old menu");

        // A question is a card too, and closes it the same way.
        a.input = "/he".into();
        a.cursor = 3;
        a.refilter_menu();
        assert!(a.menu.is_some());
        let (tx, _held) = tokio::sync::oneshot::channel();
        a.offer_question(Asking::new(asked(), tx));
        assert_eq!(a.overlay(), Overlay::Question);
        assert!(a.menu.is_none(), "the question closes it as well");
    }

    /// `#1921`: a card whose gate timed out comes off the frame instead of sitting there taking
    /// keys, and a key pressed on a card that has already closed says it changed nothing rather
    /// than looking like a decision the run took.
    #[test]
    fn a_timed_out_card_leaves_the_frame_and_a_late_key_says_it_did_nothing() {
        let mut a = app();
        // The gate gave up waiting: its receiver is dropped and the loop is told which card.
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        a.offer_approval(Approval::new("shell".into(), "rm -rf /".into(), tx));
        assert!(
            a.expire_approval("shell"),
            "the card the gate gave up on is taken away"
        );
        assert!(a.approval.is_none(), "no card is left taking keys");
        assert!(
            a.blocks
                .iter()
                .any(|b| matches!(b, Block::Note { text, .. } if text.contains("the run went on"))),
            "the frame says why the card went: {:?}",
            a.blocks
        );

        // The event has not been read yet, so the card is still up with a closed receiver: a key
        // on it must not look like an answer.
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        a.offer_approval(Approval::new("write_file".into(), "notes.md".into(), tx));
        a.answer_approval(Choice::Once);
        assert!(a.approval.is_none());
        assert!(
            a.blocks
                .iter()
                .any(|b| matches!(b, Block::Note { text, .. } if text.contains("changed nothing"))),
            "a late key says it changed nothing: {:?}",
            a.blocks
        );

        // A card whose gate is still waiting has not timed out: it stays, unanswered.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        a.offer_approval(Approval::new("shell".into(), "ls".into(), tx));
        assert!(!a.expire_approval("shell"), "an open card is not expired");
        assert!(a.approval.is_some(), "and it is still on the frame");
    }

    /// `#2075`: the timeout names the call, not the card, and a call can have two — one on the
    /// frame, one queued behind it. The queued one's gate went with the same timeout, so it has to
    /// go too: left in the queue, the next `show_next_card` put up a card whose receiver was gone,
    /// and the key pressed on it said it changed nothing.
    #[test]
    fn a_timed_out_card_is_taken_out_of_the_queue_as_well() {
        let mut a = app();
        let (first_tx, mut first_rx) = tokio::sync::oneshot::channel();
        let mut first = Approval::new("shell".into(), "rm -rf /".into(), first_tx);
        first.backdate();
        a.offer_approval(first);
        let (second_tx, second_rx) = tokio::sync::oneshot::channel();
        drop(second_rx);
        let mut second = Approval::new("shell".into(), "rm -rf build".into(), second_tx);
        second.backdate();
        a.offer_approval(second);
        assert_eq!(a.pending_approvals.len(), 1, "the second card is queued");

        assert!(a.expire_approval("shell"), "the queued card came off too");
        assert!(
            a.pending_approvals.is_empty(),
            "a dead call's card is not waiting its turn"
        );
        assert!(
            a.approval.is_some(),
            "the live card is still the one on the frame"
        );

        a.answer_approval(Choice::Once);
        assert_eq!(
            first_rx.try_recv().expect("the live card was answered"),
            Choice::Once
        );
        assert!(a.approval.is_none(), "and nothing dead took the frame next");
    }

    /// `#2076`: a card's grace window starts when it reaches the frame. One that waited in the
    /// queue behind another arrived already `settled()`, so it took the first keystroke of
    /// type-ahead instead of letting it reach the sentence being written (`#855`).
    #[test]
    fn a_queued_card_gets_its_grace_window_when_it_is_shown() {
        let mut a = app();
        let (question_tx, _question_rx) = tokio::sync::oneshot::channel();
        a.offer_question(Asking::new(asked(), question_tx));
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "ls".into(), tx);
        // It has been queued longer than the settle window.
        card.backdate();
        a.offer_approval(card);

        a.answer_asking(eclipse_core::question::Answer::Declined("not now".into()));
        let up = a
            .approval
            .as_ref()
            .expect("the queued card takes the frame");
        assert!(
            !up.settled(),
            "the card's first frame is not settled: a letter typed now belongs to the sentence"
        );
    }

    /// `#1971`: the store is read on a blocking thread now, so an answer can land after the pane
    /// has moved to another session. That one is history and is dropped; the pane's own is applied.
    #[test]
    fn a_store_answer_for_another_session_is_dropped() {
        let mut a = app();
        a.session = Some("mine".into());
        let plan = || StoreRead::Plan(Some(eclipse_core::plans::Plan::new(Vec::new())));
        assert!(
            !a.apply_store_read(Some("theirs".into()), plan()),
            "another session's plan is dropped"
        );
        assert!(a.plan.is_none(), "and nothing was drawn from it");
        assert!(
            a.apply_store_read(Some("mine".into()), plan()),
            "the pane's own answer is applied"
        );
        assert!(a.plan.is_some());
        // A read that failed says nothing at all: the rows stay as they were.
        assert!(
            !a.apply_store_read(Some("mine".into()), StoreRead::Flares(None)),
            "a failed flare read changes nothing"
        );
    }

    /// `#1067` the other way round: an approval that arrives while a question is up waits, and is
    /// put up once the question is answered.
    #[test]
    fn an_approval_waits_behind_an_open_question() {
        let mut a = app();
        let (question_tx, _question_rx) = tokio::sync::oneshot::channel();
        a.offer_question(Asking::new(asked(), question_tx));
        let (approval_tx, mut approval_rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "rm -rf /".into(), approval_tx);
        card.backdate();
        a.offer_approval(card);

        assert!(a.approval.is_none(), "the approval is queued");
        assert_eq!(a.pending_approvals.len(), 1);

        a.answer_asking(eclipse_core::question::Answer::Declined("not now".into()));
        assert!(a.asking.is_none());
        assert!(a.approval.is_some(), "the queued approval takes the frame");
        assert!(a.pending_approvals.is_empty());
        assert!(
            approval_rx.try_recv().is_err(),
            "the card it put up has not been answered yet"
        );
    }

    /// `#1089`: a run that ends with cards still queued left them behind, and `show_next_card` pops
    /// whatever is at the front — so the next run's first answered card drew a dead call's approval,
    /// whose reply channel had no receiver.
    #[test]
    fn a_finished_run_drops_the_cards_it_never_showed() {
        let mut a = app();
        let (first_tx, _first_rx) = tokio::sync::oneshot::channel();
        let mut first = Approval::new("shell".into(), "rm -rf /".into(), first_tx);
        first.backdate();
        a.offer_approval(first);
        let (second_tx, _second_rx) = tokio::sync::oneshot::channel();
        let mut second = Approval::new("shell".into(), "rm -rf build".into(), second_tx);
        second.backdate();
        a.offer_approval(second);
        let (question_tx, _question_rx) = tokio::sync::oneshot::channel();
        a.offer_question(Asking::new(asked(), question_tx));
        assert_eq!(a.pending_approvals.len(), 1);
        assert_eq!(a.pending_questions.len(), 1);

        a.on_done(Ok(("session-1".into(), Default::default())));
        assert!(a.approval.is_none());
        assert!(a.asking.is_none());
        assert!(a.pending_approvals.is_empty(), "a dead run's card survived");
        assert!(
            a.pending_questions.is_empty(),
            "a dead run's question survived"
        );

        // The next run starts with a free frame, and nothing from the last one can surface.
        a.show_next_card();
        assert!(a.approval.is_none() && a.asking.is_none());
    }

    /// `#858`: a note that arrives mid-stream sits between the reply's parts. The deltas that
    /// follow belong to the reply that is streaming, and the final `Message` must complete that
    /// block — not push a second one that also flushes to scrollback.
    #[test]
    fn a_note_mid_stream_does_not_open_a_second_reply() {
        let mut a = app();
        a.on_event(AgentEvent::Delta("Half a ".into()));
        a.blocks.push(Block::Note {
            kind: NoteKind::Info,
            text: "context trimmed".into(),
        });
        a.on_event(AgentEvent::Delta("sentence.".into()));
        a.on_event(AgentEvent::Message("Half a sentence.".into()));

        let replies: Vec<&Block> = a
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Reply { .. }))
            .collect();
        assert_eq!(replies.len(), 1, "one reply, not two: {:?}", a.blocks);
        match replies[0] {
            Block::Reply { text, done } => {
                assert_eq!(text, "Half a sentence.");
                assert!(*done, "the completed reply is settled");
            }
            other => panic!("expected a reply: {other:?}"),
        }
    }

    /// `#859`: answer tokens end the thinking. Left open, the reasoning block pins `printed` and
    /// the streaming hand-over never sees the reply.
    #[test]
    fn answer_tokens_settle_the_thinking_above_them() {
        let mut a = app();
        a.on_event(AgentEvent::ReasoningDelta("weighing it".into()));
        a.on_event(AgentEvent::Delta("Here:".into()));

        let reasoning = a
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Reasoning { done, .. } => Some(*done),
                _ => None,
            })
            .expect("a reasoning block");
        assert!(
            reasoning,
            "the thinking is finished once answer tokens arrive"
        );
        let reply_done = a
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Reply { done, .. } => Some(*done),
                _ => None,
            })
            .expect("a reply block");
        assert!(!reply_done, "the reply is still streaming");
    }

    /// `#859`: prose that precedes a tool call is finished prose.
    #[test]
    fn a_tool_call_settles_the_reply_before_it() {
        let mut a = app();
        a.on_event(AgentEvent::Delta("Let me look.".into()));
        a.on_event(AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        });
        let done = a
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Reply { done, .. } => Some(*done),
                _ => None,
            })
            .expect("a reply block");
        assert!(done, "the prose before a tool call is not still streaming");
    }

    /// `#366`: two calls of one tool in a turn are paired by id, not by name. The old match took
    /// the newest running row with that name, so the first call's output landed on the second row
    /// and the ✓/✗ moved with it — and replay, which pairs by id, then drew the transcript
    /// differently from the screen.
    #[test]
    fn two_calls_of_one_tool_pair_by_id_not_by_name() {
        let mut a = app();
        for (id, path) in [("a", "one"), ("b", "two")] {
            a.on_event(AgentEvent::ToolCall {
                call_id: id.into(),
                name: "read_file".into(),
                arguments: format!("{{\"path\":\"{path}\"}}"),
            });
        }
        // Out of order on purpose: the loop emits results in call order today, but keying on the
        // name is only right *because* of that, and a deferred or parallel dispatch would break it
        // silently. The id cannot be wrong about which call it answers.
        a.on_event(AgentEvent::ToolResult {
            call_id: "b".into(),
            name: "read_file".into(),
            output: "TWO".into(),
            is_error: true,
        });
        a.on_event(AgentEvent::ToolResult {
            call_id: "a".into(),
            name: "read_file".into(),
            output: "ONE".into(),
            is_error: false,
        });

        let tools: Vec<(String, String, ToolState)> = a
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Tool {
                    call_id,
                    output,
                    state,
                    ..
                } => Some((call_id.clone(), output.clone(), *state)),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 2);
        assert_eq!(
            tools[0],
            ("a".to_string(), "ONE".to_string(), ToolState::Ok)
        );
        assert_eq!(
            tools[1],
            ("b".to_string(), "TWO".to_string(), ToolState::Failed)
        );
    }

    #[test]
    fn a_probed_window_replaces_the_readout_and_zero_leaves_it_alone() {
        let mut a = app();
        assert_eq!(a.status.budget, 1000);
        a.set_context(0, 0);
        assert_eq!(
            a.status.window, 0,
            "a failed probe does not invent a window"
        );
        assert_eq!(
            a.status.budget, 1000,
            "a missing window is not a budget of zero"
        );
        a.set_context(327_680, 278_528);
        assert_eq!(a.status.window, 327_680, "the model's own window wins");
        assert_eq!(a.status.budget, 278_528, "and its rail follows the window");
    }

    #[test]
    fn a_switched_model_with_the_threshold_off_keeps_its_window_and_drops_the_rail() {
        let mut a = app();
        a.set_context(327_680, 278_528);
        a.set_context(131_072, 0);
        assert_eq!(a.status.window, 131_072);
        assert_eq!(
            a.status.budget, 0,
            "compact_at = 0 is a switch-off, not a stale number from the last model"
        );
    }

    #[test]
    fn set_model_name_updates_the_readout_model_too() {
        let mut a = app();
        a.set_model_name("pc1/qwen-3.8-125b");
        assert_eq!(a.model, "pc1/qwen-3.8-125b");
        assert_eq!(
            a.status.model, "pc1/qwen-3.8-125b",
            "the bottom-left readout must not lag the header"
        );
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
            call_id: "c1".into(),
            name: "read_file".into(),
            arguments: "{\"path\":\"x\"}".into(),
        });
        assert_eq!(a.activity, Activity::Tool("read_file".into()));
        a.on_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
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
                call_id: "c1".into(),
                name: "shell".into(),
                arguments: "{}".into(),
            });
        }
        a.on_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "shell".into(),
            output: "first".into(),
            is_error: false,
        });
        a.on_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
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

    /// `#615`: a cancel arrives as `on_done`, and it settles everything the run left open. It used
    /// to settle only the last reply, so a run stopped mid-thought kept a `thinking` line forever
    /// and one stopped mid-tool kept a running `⏺`.
    #[test]
    fn a_run_stopped_mid_thought_or_mid_tool_leaves_nothing_running() {
        let mut a = app();
        a.on_event(AgentEvent::ReasoningDelta("half a thought".into()));
        a.on_event(AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "shell".into(),
            arguments: "{}".into(),
        });
        assert!(a.blocks.iter().any(|b| matches!(
            b,
            Block::Tool {
                state: ToolState::Running,
                ..
            }
        )));

        a.on_done(Ok(("s1".into(), Default::default())));

        for block in &a.blocks {
            match block {
                Block::Reasoning { done, .. } => assert!(*done, "the thinking line still spins"),
                Block::Reply { done, .. } => assert!(*done),
                Block::Tool { state, output, .. } => {
                    assert_eq!(*state, ToolState::Failed, "a ⏺ that never resolves");
                    assert!(output.starts_with("no result:"), "{output}");
                }
                _ => {}
            }
        }
    }

    #[test]
    fn a_done_run_records_the_session_and_a_failure_does_not() {
        let mut a = app();
        a.running = true;
        a.on_done(Ok(("s1".into(), Default::default())));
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
            reading: eclipse_core::contextbar::Reading::new(Some(500), 0, None),
            report: eclipse_core::reasoning::InForce::default(),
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

    /// `#264`: the read-out follows the dial the agent holds, not a copy of `config.toml`. `/model`
    /// can change what a level *becomes*, so the resolution is re-asked too — but only when the
    /// level or the override state moved, because the tick is eleven frames a second.
    #[test]
    fn refresh_effort_follows_the_dial_rather_than_the_file() {
        let dial = std::sync::Arc::new(eclipse_core::reasoning::Dial::new(Some("low".into())));
        let mut app = app();
        app.reasoning = Some(crate::reasoning_cli::Live::bare(dial.clone()));

        app.refresh_effort();
        let first = app.status.effort.clone().expect("the dial is in force");
        assert_eq!(first.label, "low");
        assert!(!first.session, "the file's level is nobody's override");

        // `/reasoning high` in another surface of the same process: same `Arc`, so the read-out
        // follows without being told.
        dial.set_session(Some("high".into()));
        app.refresh_effort();
        let after = app.status.effort.clone().expect("still in force");
        assert_eq!(after.label, "high");
        assert!(after.session, "and it says the session is why");
        assert!(
            after.in_force.contains("this session"),
            "the long form names the override: {}",
            after.in_force
        );
    }

    #[test]
    fn context_text_is_honest_about_what_it_does_not_know() {
        let mut s = Status::new("m", "h:1", 0, "/w".into());
        assert_eq!(context_text(&s, 4), "ctx -- · no budget");
        s.budget = 1000;
        assert_eq!(
            context_text(&s, 4),
            "ctx --",
            "`#3027`: a configured rail before the first turn is not a gauge — nothing has been \
             measured, so there is no bar to draw against it and no denominator to print"
        );
        s.context_tokens = Some(250);
        let text = context_text(&s, 4);
        assert!(text.starts_with("ctx 250/1.0K █"), "{text}");
        assert!(text.ends_with("25%"), "{text}");
    }

    #[test]
    fn the_bar_denominator_is_the_window_not_the_compaction_threshold() {
        let mut s = Status::new("inkling-2-mini", "127.0.0.1:18045", 278_528, "/w".into());
        s.window = 327_680;
        assert_eq!(
            context_text(&s, 10),
            "ctx --",
            "`#3027`: 328K, not 279K — the denominator is the model's window — but before the \
             first turn there is no gauge to draw against either of them"
        );
        s.context_tokens = Some(12_300);
        let text = context_text(&s, 10);
        assert!(text.starts_with("ctx 12.3K/328K "), "{text}");
        assert!(
            text.contains(status::MARKER),
            "the tripwire is drawn: {text}"
        );
        assert_eq!(
            text,
            format!(
                "ctx 12.3K/328K {} 4%",
                status::bar_marked(12_300.0 / 327_680.0, 0.85, 10)
            ),
            "{text}"
        );
    }

    #[test]
    fn a_run_past_the_threshold_still_measures_against_the_window() {
        let mut s = Status::new("m", "h:1", 278_528, "/w".into());
        s.window = 327_680;
        s.context_tokens = Some(300_000);
        let text = context_text(&s, 10);
        assert!(
            text.contains("/328K "),
            "the window is still the whole bar: {text}"
        );
        assert!(text.ends_with("92%"), "the share is of the window: {text}");
        assert!(context_passed(&s), "past the tripwire: {text}");
        assert!(
            text.contains('▓'),
            "the fill past the marker looks different, not just red: {text}"
        );
    }

    #[test]
    fn the_threshold_switched_off_draws_no_marker() {
        let mut s = Status::new("m", "h:1", 0, "/w".into());
        s.window = 327_680;
        s.context_tokens = Some(100_000);
        let text = context_text(&s, 10);
        assert!(!text.contains(status::MARKER), "compact_at = 0: {text}");
        assert!(!context_passed(&s));
        assert_eq!(
            text,
            format!(
                "ctx 100K/328K {} 31%",
                eclipse_core::contextbar::bar(0.3051, 10)
            )
        );
    }

    #[test]
    fn a_silent_server_reads_as_unknown_not_as_zero() {
        let u = TurnUsage::default();
        assert_eq!(tokens_per_sec_text(&u), "--");
        assert_eq!(cache_share_text(&u), None);
    }

    fn record(ts: u64, message: eclipse_core::message::Message) -> eclipse_core::session::Record {
        eclipse_core::session::Record { ts, message }
    }

    #[test]
    fn a_call_and_its_result_are_one_block_not_two() {
        use eclipse_core::message::{FunctionCall, Message, ToolCall};
        let records = vec![
            record(1, Message::user("go")),
            record(
                2,
                Message::assistant_tool_calls(
                    None,
                    vec![ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "shell".into(),
                            arguments: "{\"command\":\"echo hi\"}".into(),
                        },
                    }],
                ),
            ),
            record(3, Message::tool_result("c1", "hi")),
            record(4, Message::assistant("done")),
        ];
        let (blocks, interrupted) = blocks_from(&records, None, None);
        assert_eq!(blocks.len(), 3, "user, one tool, reply: {blocks:#?}");
        assert!(!interrupted);
        match &blocks[1] {
            Block::Tool {
                name,
                state,
                output,
                ..
            } => {
                assert_eq!(name, "shell");
                assert_eq!(*state, ToolState::Ok);
                assert_eq!(output, "hi");
            }
            other => panic!("expected a tool block, got {other:?}"),
        }
    }

    #[test]
    fn a_session_cut_off_mid_tool_call_says_so_instead_of_spinning() {
        use eclipse_core::message::{FunctionCall, Message, ToolCall};
        let records = vec![
            record(1, Message::user("go")),
            record(
                2,
                Message::assistant_tool_calls(
                    None,
                    vec![ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "shell".into(),
                            arguments: "{}".into(),
                        },
                    }],
                ),
            ),
        ];
        let (blocks, interrupted) = blocks_from(&records, None, None);
        assert!(interrupted, "the caller has to be able to say so");
        match &blocks[1] {
            Block::Tool { state, output, .. } => {
                assert_eq!(*state, ToolState::Failed, "not left running forever");
                assert!(output.starts_with("no result:"), "{output}");
            }
            other => panic!("expected a tool block, got {other:?}"),
        }
    }

    #[test]
    fn a_result_with_no_call_is_reported_rather_than_dropped() {
        use eclipse_core::message::Message;
        let records = vec![record(1, Message::tool_result("ghost", "surprise"))];
        let (blocks, _) = blocks_from(&records, None, None);
        assert!(
            blocks.iter().any(|b| matches!(
                b,
                Block::Note { kind: NoteKind::Warn, text } if text.contains("no matching call")
            )),
            "{blocks:#?}"
        );
    }

    #[test]
    fn the_picker_moves_within_its_list_and_stops_at_the_ends() {
        let mut app = app();
        app.set_sessions(vec![
            Picked {
                note: String::new(),
                id: "a".into(),
                title: None,
                ago: "just now".into(),
                messages: 1,
                preview: "first".into(),
            },
            Picked {
                note: String::new(),
                id: "b".into(),
                title: Some("named".into()),
                ago: "1m ago".into(),
                messages: 2,
                preview: "second".into(),
            },
        ]);
        let picker = app.picker.as_mut().unwrap();
        picker.move_by(-1);
        assert_eq!(picker.cursor, 0, "cannot move above the first");
        picker.move_by(1);
        assert_eq!(picker.current().unwrap().id, "b");
        picker.move_by(1);
        assert_eq!(picker.cursor, 1, "cannot move past the last");
        assert_eq!(
            picker.current().unwrap().label(),
            "named",
            "a title wins over a preview"
        );
    }

    /// A session list with enough rows to filter: two of them mention the same word, one is a
    /// child, and one title is only reachable by a subsequence.
    fn picked(id: &str, title: Option<&str>, preview: &str) -> Picked {
        Picked {
            note: String::new(),
            id: id.into(),
            title: title.map(|t| t.into()),
            ago: "1m ago".into(),
            messages: 3,
            preview: preview.into(),
        }
    }

    #[test]
    fn typing_narrows_the_picker_and_backspace_brings_the_rows_back() {
        let mut app = app();
        app.set_sessions(vec![
            picked("s1", Some("eclipse release"), ""),
            picked("s2", None, "the session search design"),
            picked("s3", Some("max horda"), ""),
        ]);
        let picker = app.picker.as_mut().unwrap();
        assert_eq!(picker.count_label(), "3 stored");

        for c in "sess".chars() {
            picker.type_char(c);
        }
        assert_eq!(
            picker.items.len(),
            2,
            "\"sess\" is a subsequence of both previews, so both survive"
        );
        assert_eq!(
            picker.cursor_name(),
            Some("s2"),
            "the tighter match ranks first: \"session\" is contiguous, \"eclipse release\" is not"
        );
        assert_eq!(picker.count_label(), "2 of 3 stored");

        // A query only one row can satisfy leaves exactly that row.
        picker.clear_query();
        for c in "srch".chars() {
            picker.type_char(c);
        }
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.cursor_name(), Some("s2"));

        // `mx` is a subsequence of "max horda": that is the point of fuzzy rather than substring.
        picker.clear_query();
        picker.type_char('m');
        picker.type_char('x');
        assert_eq!(picker.cursor_name(), Some("s3"));

        // Deleting everything restores the full list, in its original order.
        while picker.backspace() {}
        assert!(!picker.backspace(), "an empty query has nothing to delete");
        assert_eq!(picker.items.len(), 3);
        assert_eq!(
            picker.count_label(),
            "3 stored",
            "the count goes back to the whole list"
        );
    }

    #[test]
    fn a_query_that_matches_nothing_leaves_an_empty_list_rather_than_a_stale_row() {
        let mut app = app();
        app.set_sessions(vec![picked("s1", Some("alpha"), "")]);
        let picker = app.picker.as_mut().unwrap();
        for c in "zzz".chars() {
            picker.type_char(c);
        }
        assert!(picker.items.is_empty());
        assert_eq!(picker.current(), None, "enter on nothing must not resume");
        assert_eq!(picker.count_label(), "0 of 1 stored");
        // A trailing space is a typo, not a character to match.
        picker.clear_query();
        picker.type_char('a');
        picker.type_char('l');
        picker.type_char(' ');
        assert_eq!(picker.items.len(), 1, "trailing space keeps the match");
    }

    /// `#3057`: three state bugs in the lists. A stale slash menu survived a picker opening and
    /// came back when the list closed; an empty child list left the previous picker up; and a
    /// filter never matched the badge printed beside a row.
    #[test]
    fn opening_a_picker_clears_a_stale_menu_and_an_empty_child_list_closes_it() {
        // A menu open while the list arrives: the list takes the keyboard and the menu goes.
        let mut first = app();
        first.input = "/he".into();
        first.cursor = 3;
        first.refilter_menu();
        assert!(first.menu.is_some(), "the fixture needs a menu up");
        first.set_sessions(vec![picked("s1", Some("one"), "")]);
        assert!(
            first.menu.is_none(),
            "a slash menu left open behind the picker came back when it closed"
        );
        assert!(first.picker.is_some());

        // An empty child list: the picker that was up is gone, and the note says why.
        let mut app = app();
        app.set_sessions(vec![picked("s1", Some("one"), "")]);
        assert!(app.picker.is_some());
        app.set_children(Vec::new());
        assert!(
            app.picker.is_none(),
            "an empty child list left the previous picker on screen"
        );
        assert!(
            matches!(app.blocks.last(), Some(Block::Note { .. })),
            "the note says there is nothing to show"
        );
    }

    /// `#3057`: a reader filters at what they can see, and the badge is part of what they see.
    #[test]
    fn a_filter_matches_the_badge_printed_beside_each_row() {
        let mut app = app();
        // Neither title nor preview nor id carries the word `pinned`: the badge is the only
        // place it appears, which is the point.
        let mut pinned = picked("s1", Some("release notes"), "we argued about the version");
        pinned.note = "pinned".to_string();
        let mut plain = picked("s2", Some("the ordinary one"), "");
        plain.note = String::new();
        app.set_sessions(vec![pinned, plain]);
        let picker = app.picker.as_mut().expect("the list");
        for c in "pinned".chars() {
            picker.type_char(c);
        }
        assert_eq!(
            picker.items.len(),
            1,
            "typing the badge printed on the row matched nothing"
        );
        assert_eq!(picker.cursor_name(), Some("s1"));
    }

    /// `#3060`: a one-row Tasks or Children picker said `1 tasks` / `1 children`, because the noun
    /// was fixed per kind. A count with one of a count-noun has to say the singular.
    #[test]
    fn a_one_row_picker_says_one_task_not_one_tasks() {
        let one = |kind: PickerKind, title: &'static str, name: &str| Picker {
            kind,
            title,
            items: Vec::new(),
            all: vec![picked(name, Some(name), "")],
            query: String::new(),
            cursor: 0,
            route: None,
            back: None,
        };
        assert_eq!(one(PickerKind::Tasks, "task", "t").count_label(), "1 task");
        assert_eq!(
            one(PickerKind::Children, "child", "c").count_label(),
            "1 child"
        );
        let mut two = one(PickerKind::Tasks, "task", "t");
        two.all.push(picked("t2", None, ""));
        assert_eq!(two.count_label(), "2 tasks");
        let mut two = one(PickerKind::Children, "child", "c");
        two.all.push(picked("c2", None, ""));
        assert_eq!(two.count_label(), "2 children");
        // The three adjective kinds read on either number and are left alone.
        assert_eq!(
            one(PickerKind::Sessions, "sessions", "s").count_label(),
            "1 stored"
        );
    }

    #[test]
    fn an_empty_session_list_says_so_rather_than_opening_an_empty_modal() {
        let mut app = app();
        app.set_sessions(Vec::new());
        assert!(app.picker.is_none());
        assert!(app
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Note { text, .. } if text.contains("no sessions yet"))));
    }

    /// `#714`: the question's cursor starts on decline, because an accidental enter must not answer
    /// with option 1 — the exact bug the feature exists to remove.
    #[test]
    fn a_question_rests_on_decline_and_answers_in_words() {
        use eclipse_core::question::{Answer, Asked};
        let asked = Asked::parse(&serde_json::json!({
            "question": "Which crate owns the retry?",
            "options": [{ "label": "eclipse-core" }, { "label": "eclipse-gateway" }],
        }))
        .unwrap();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut a = Asking::new(asked, tx);
        assert_eq!(a.at, a.decline_row(), "the cursor rests on decline");
        assert_eq!(
            a.answer(),
            Some(Answer::Declined("declined in the panel".to_string()))
        );

        a.jump(2);
        assert_eq!(
            a.answer(),
            Some(Answer::Answered(vec!["eclipse-gateway".to_string()])),
            "a digit jumps to the row, and the row is the answer"
        );

        // The typed line wins over the row: a person who opened it means to say something.
        a.text = Some("neither — the proxy retries".to_string());
        assert_eq!(
            a.answer(),
            Some(Answer::Answered(vec![
                "neither — the proxy retries".to_string()
            ]))
        );

        // Escape leaves the line, and the row underneath is still what the cursor is on.
        a.text = None;
        assert_eq!(
            a.answer(),
            Some(Answer::Answered(vec!["eclipse-gateway".to_string()]))
        );
    }

    /// A `multi` question toggles its rows and sends on its `done` row; a single one answers the row
    /// under the cursor, because a tick that can only hold one thing is a radio button pretending.
    #[test]
    fn a_multi_question_ticks_its_rows_and_sends_from_done() {
        use eclipse_core::question::{Answer, Asked};
        let asked = Asked::parse(&serde_json::json!({
            "question": "Which crates?",
            "options": [{ "label": "a" }, { "label": "b" }],
            "multi": true,
        }))
        .unwrap();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut a = Asking::new(asked, tx);
        assert_eq!(a.done_row(), Some(2), "the done row sits above decline");
        assert_eq!(a.decline_row(), 3);

        a.jump(1);
        assert!(a.toggle());
        a.jump(2);
        assert!(a.toggle());
        assert_eq!(
            a.answer(),
            None,
            "an option of a multi question is a tick, not an answer"
        );
        a.jump(3);
        assert_eq!(
            a.answer(),
            Some(Answer::Answered(vec!["a".to_string(), "b".to_string()]))
        );
    }

    /// `#1466`: the header hands `short_path` the columns it has left, so the cut is cells and it
    /// lands on a cluster. A CJK path is two columns per `char`: a ten-cell budget came back as
    /// seventeen cells of path, which the header then drew past the pane. The other direction is
    /// the combining mark — two `char`s, one cell — which a `char` count cut early, throwing away
    /// room the row had and putting an ellipsis in a path that fitted.
    #[test]
    fn short_path_cuts_in_cells_and_keeps_whole_clusters() {
        let wide = "/work/项目/深层目录";
        let cut = short_path(wide, 12);
        assert!(
            unicode_width::UnicodeWidthStr::width(cut.as_str()) <= 12,
            "{} cells of path in twelve: {cut:?}",
            unicode_width::UnicodeWidthStr::width(cut.as_str())
        );
        assert!(cut.starts_with('…'), "the tail is what is kept: {cut:?}");
        assert!(
            cut.ends_with("深层目录"),
            "whole glyphs, not half of one: {cut:?}"
        );

        let marked = format!("/w/{}", "e\u{301}".repeat(9));
        assert_eq!(
            short_path(&marked, 14),
            marked,
            "twelve cells fit fourteen, whatever the char count says"
        );
    }
}

/// `#2904`: the transient `! stopping…` line a cancel writes is settled by the run's own end, in
/// place, instead of sitting above the `✗ cancelled` that answered it.
#[cfg(test)]
mod stopping_row_tests {
    use super::*;

    fn app() -> App {
        App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        )
    }

    /// `#2904`: `Ctrl+C` wrote `! stopping…` into the transcript, and the run then ended with
    /// `✗ cancelled` *below* it — so the settled transcript held a permanent in-progress row. The
    /// row is now the run's own end: one line, where the person is already looking.
    #[test]
    fn a_stopping_line_is_settled_in_place_when_the_run_ends() {
        let mut app = app();
        app.blocks.clear();
        app.running = true;
        // The cancel path: arm the index, then write the line, exactly as `mod.rs` does.
        app.stopping = Some(app.blocks.len());
        app.note(NoteKind::Warn, "stopping…");
        assert_eq!(app.blocks.len(), 1, "one row: the in-progress one");

        app.on_done(Err("cancelled".into()));

        let notes: Vec<&str> = app
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Note { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            !notes.iter().any(|t| t.starts_with("stopping")),
            "the in-progress row is still in the settled transcript: {notes:?}"
        );
        assert!(
            notes.contains(&"cancelled"),
            "the outcome is gone from the transcript: {notes:?}"
        );
        assert_eq!(
            app.blocks.len(),
            1,
            "the settled line replaced the in-progress one rather than stacking under it: {:?}",
            app.blocks
        );
        assert_eq!(app.stopping, None, "the armed index is spent");
    }

    /// A run that ends **without** having been stopped still notes its outcome — the armed index
    /// is not a licence to swallow a failure.
    #[test]
    fn a_failed_run_with_no_stopping_line_still_notes_its_error() {
        let mut app = app();
        app.blocks.clear();
        app.running = true;
        app.on_done(Err("boom".into()));
        let notes: Vec<&str> = app
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Note { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(notes.contains(&"boom"), "{notes:?}");
    }

    /// `#2915`: `/model` wrote `· asking the endpoint which models it serves…` and nothing ever
    /// settled it — `/resume`'s `· reading recent sessions…` is the same shape (`#2916`). The
    /// answer replaces the line in place, so a settled transcript has no `…` in it.
    #[test]
    fn an_in_progress_note_is_settled_in_place_by_the_answer() {
        let mut app = app();
        app.blocks.clear();
        // The request arms the row, exactly as `ask_models_from`/`ask_sessions` do.
        app.note_pending(
            NoteKind::Info,
            "asking the endpoint which models it serves…",
        );
        assert_eq!(app.blocks.len(), 1);
        app.settle_pending(NoteKind::Info, "3 models served");
        let notes: Vec<&str> = app
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Note { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notes, vec!["3 models served"], "the … row was left behind");
        assert_eq!(
            app.blocks.len(),
            1,
            "the answer is on the same row, not under it: {:?}",
            app.blocks
        );
        assert_eq!(app.pending_note, None, "the armed index is spent");

        // A failure settles it too — as the failure, not as a second line under the `…`.
        app.note_pending(NoteKind::Info, "reading recent sessions…");
        app.settle_pending(NoteKind::Warn, "could not list sessions: boom");
        let notes: Vec<&str> = app
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Note { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notes.iter().all(|t| !t.ends_with('…')),
            "an in-progress row survived its own answer: {notes:?}"
        );
        assert!(
            notes.iter().any(|t| t.contains("could not list sessions")),
            "{notes:?}"
        );
    }

    /// And a stale index — the block at that row is not a note any more, because something else
    /// replaced it — does not panic and does not overwrite the wrong row.
    #[test]
    fn a_stale_stopping_index_writes_a_new_note_instead_of_overwriting_a_block() {
        let mut app = app();
        app.blocks.clear();
        app.blocks.push(Block::User("a prompt".into()));
        app.running = true;
        app.stopping = Some(0);
        app.on_done(Err("cancelled".into()));
        assert!(
            matches!(app.blocks[0], Block::User(_)),
            "a prompt was overwritten by the outcome: {:?}",
            app.blocks
        );
        assert!(
            app.blocks
                .iter()
                .any(|b| matches!(b, Block::Note { text, .. } if text == "cancelled")),
            "and the outcome went nowhere: {:?}",
            app.blocks
        );
    }

    /// The same guard for the request rows: an armed index pointing at a block that is no longer a
    /// note must not overwrite it — it writes a fresh note instead.
    #[test]
    fn a_stale_pending_index_writes_a_new_note_instead_of_overwriting_a_block() {
        let mut app = app();
        app.blocks.clear();
        app.blocks.push(Block::User("a prompt".into()));
        app.pending_note = Some(0);
        app.settle_pending(NoteKind::Info, "3 models served");
        assert!(
            matches!(app.blocks[0], Block::User(_)),
            "a prompt was overwritten by an answer: {:?}",
            app.blocks
        );
        assert!(
            app.blocks
                .iter()
                .any(|b| matches!(b, Block::Note { text, .. } if text == "3 models served")),
            "the answer went nowhere: {:?}",
            app.blocks
        );
    }
}
