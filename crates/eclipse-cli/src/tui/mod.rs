//! The full-screen interface: a scrolling transcript, a composer, a live readout, and
//! approvals in a modal instead of a y/N prompt on stderr.
//!
//! Shape of it: this thread owns the terminal and blocks on a channel; the input reader
//! is its own thread; every run is a task on the tokio runtime that reports through the
//! same channel. Nothing in here awaits, so a slow model can never stall a keypress —
//! the composer stays responsive while the transcript fills in.
//!
//! The REPL (`repl.rs`) is still what runs when stdout is not a terminal, and `--plain`
//! forces it on one. That keeps piping and scripting exactly as they were.

pub mod app;
/// `#3061`: the transcript's full-output log, written by one task the loop owns instead of on the
/// thread that paints.
pub mod toollog;
pub mod view;

use crate::approve::{AlwaysAllows, Choice, SessionAllows};
use crate::bang;
use crate::farewell;
use crate::loops_cli;
use app::{Action, Activity, App, Approval, Block, NoteKind, Overlay};
use eclipse_core::approvals::{Decision, Pending};
use eclipse_core::cancel::Cancel;
use eclipse_core::loops::{Owner, State as LoopState, Tick as LoopTick};
use eclipse_core::runtime::{Agent, AgentEvent, RunOptions};
use eclipse_core::steer::{Steer, SteerPush};
use eclipse_core::tools::{AllowAll, Approver};
use eclipse_core::Error;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::widgets::Widget as _;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

/// What a cancelled run says in the transcript, and what a loop tick reads back to tell a cancel
/// apart from a real failure.
///
/// `UiEvent::Done` carries text rather than an error type — the transcript prints it as it is —
/// so the one string that needs to mean something is named here, once, for both sides (#865).
const CANCELLED_RUN: &str = "cancelled";

/// How many flare runs the panel's section lists, newest first (`#1166`). The ledger holds every
/// run the install ever started and `/activity` prints the stack it built; the panel is a read-out,
/// so it draws the newest few rather than a history. The same limit is asked of the store both
/// times — the section and the count come from one answer, so they cannot disagree.
const FLARE_ROWS: usize = 10;

/// `#2078`: what the loop record said, asked for on a blocking thread.
///
/// `loops_cli::due` opens the session's loop record, and `loop_tick_begin` queries the store to see
/// whether a run is in flight and then writes the record. All of that ran on the thread that owns
/// the terminal — once a second, while a turn streamed — so a contended store lock or a slow disk
/// held keys and paints behind it. This is the answer that comes back.
pub enum TickDue {
    /// Nothing is due.
    Nothing,
    /// Due, and the record is written: this tick's run is the loop's to start.
    Start(std::path::PathBuf, LoopState),
    /// Due, but the store said a run is already in flight, so the record says the tick was skipped.
    Skipped,
    /// The record could not be read or written.
    Failed(String),
}

/// Everything the loop can wake up for.
pub enum UiEvent {
    Key(KeyEvent),
    Paste(String),
    /// The reader thread is finished: no keystroke is ever going to arrive, so the interface must
    /// not keep drawing a prompt it cannot hear (`#413`).
    Quit,
    /// The terminal changed size: the layout and the live region have to be recomputed now, not at
    /// the next keystroke (`#870`).
    Resized,
    Agent(AgentEvent),
    /// A run ended: the session id, or a message for the transcript.
    ///
    /// `#2995`: it also carries how the run *ended*, because a `budget` ending is the one the
    /// verdict line offers a way forward from and nothing else in this process can tell — the
    /// reply is a summary either way, and the ending is what separates "finished" from "stopped
    /// with work left".
    Done(Result<(String, eclipse_core::runtime::RunEnd), String>),
    /// Where a successful run's answer came from: the hops it took, empty when it did not hop.
    /// Sent just before `Done`.
    Routed(Vec<eclipse_core::router::Hop>),
    /// The subagents a successful run started and what they cost. Sent just before `Done`.
    Delegated(Vec<eclipse_core::tools_delegate::ChildRun>),
    Approval {
        tool: String,
        summary: String,
        reply: tokio::sync::oneshot::Sender<Choice>,
    },
    /// `#1921`: the gate behind the card on the frame stopped waiting (`[approvals] timeout`), so
    /// the card has to come off it. Left up, a key pressed afterwards was sent into a closed
    /// channel and looked like a decision: the run had already gone on without it.
    ApprovalExpired(String),
    /// `#1971`: a store read answered off the loop thread — the session it was asked for, and what
    /// it found. The id travels with it so an answer for a session the pane has left is dropped
    /// rather than drawn.
    Store(Option<String>, app::StoreRead),
    /// What the endpoint behind `route` says it serves, and what went wrong if it said nothing.
    /// The route travels with the answer so the list can be attributed to the place it came from.
    Models(Option<String>, Result<Vec<String>, String>),
    /// A `!command` that has finished: what it printed and how it ended.
    Bang(crate::bang::Ran),
    /// The stored sessions, for `/resume`.
    Sessions(Result<Vec<app::Picked>, String>),
    /// `#761`: the answer to a command that had to leave the loop thread to be produced — the
    /// gateway probe, the cron composer. Shown as a note when it lands.
    Report(Result<String, String>),
    /// A session that has been read back: its id, its transcript, and whether it was cut off
    /// mid-tool-call.
    Resumed(Result<(String, Vec<Block>, bool), String>),
    /// What the endpoint advertises for the model now in use, after a switch, and the rail
    /// derived from it. A window of `0` leaves the readout alone: a missing window is not a
    /// reason to invent one.
    Budget {
        window: usize,
        budget: usize,
    },
    /// A loop tick's own line (`#173`): skipped, ended, or the `--until` check's verdict. Sent
    /// after the record has been written, so what the screen says is what the file says.
    LoopNote(String),
    /// `#714`: the model asked a question. The panel owns the keyboard until it is answered, the
    /// way an approval does — one or the other, never both, because the loop asks nothing else
    /// while a turn is stopped on a gate.
    Question {
        asked: eclipse_core::question::Asked,
        reply: tokio::sync::oneshot::Sender<eclipse_core::question::Answer>,
    },
    /// `#2407`: a masked prompt for a secret a command needs.
    Secret {
        asked: eclipse_core::question::SecretAsked,
        reply: tokio::sync::oneshot::Sender<eclipse_core::question::SecretAnswer>,
    },
    /// `#2078`: the loop record's answer — read, and written when the tick was due, off the loop
    /// thread.
    LoopTick(TickDue),
    /// Nothing happened; exists so the spinner turns and the elapsed time moves.
    Tick,
}

/// A gate whose card was taken away before anyone answered it (`#1067`).
///
/// Not a refusal and not a timeout: the person was never given the card to answer, so the run
/// stops with the call on record rather than reporting a decision nobody made.
fn deferred() -> eclipse_core::approvals::Answered {
    eclipse_core::approvals::Answered {
        decision: Decision::Defer,
        by: eclipse_core::approvals::Decider::User,
    }
}

/// Asks the user, from inside a run, and parks until the modal answers.
struct UiApprover {
    tx: Sender<UiEvent>,
    /// Tools already allowed for this session: answered without a modal.
    allows: SessionAllows,
    /// `#2996`: the grants that outlive the process. The card draws the same four answers the
    /// terminal menu does, so the fourth has to write somewhere or it would be a row that lies.
    always: AlwaysAllows,
    /// `#825`: how long the modal waits for a person, `None` for as long as they take.
    timeout: Option<std::time::Duration>,
    /// `#3049`: the run's own stop flag. A card whose answer can no longer come — the interface is
    /// on its way out, and `app.clear_cards()` has dropped the sender — used to hold the run here
    /// for the whole three-second exit flush, because this awaited the receiver and nothing raced
    /// it. Racing the flag is what lets the run actually stop when it was told to.
    cancel: Option<Cancel>,
}

/// Park on a card's answer until either it arrives or the run is stopped (`#3049`).
///
/// `None` is the stop: the caller answers it the same way as a dropped card, because in both cases
/// nobody decided. Without the race an interface on its way out held the run here — the sender is
/// cleared on the way out, and the await had nothing to wake it but a drop it might never see.
async fn race_cancel<T>(
    cancel: Option<&Cancel>,
    answer: impl std::future::Future<Output = T>,
) -> Option<T> {
    match cancel {
        Some(flag) => {
            tokio::select! {
                biased;
                _ = flag.cancelled() => None,
                answer = answer => Some(answer),
            }
        }
        None => Some(answer.await),
    }
}

#[async_trait::async_trait]
impl Approver for UiApprover {
    async fn decide(&self, call: &Pending) -> Decision {
        self.answer(call).await.decision
    }

    /// The modal's answer, and whose it is (`#825`). A card nobody answers is a rule's refusal,
    /// not the person's: the model repeats this sentence to them, and "you declined" when they
    /// were away is a lie it has already told once.
    async fn answer(&self, call: &Pending) -> eclipse_core::approvals::Answered {
        use eclipse_core::approvals::{Answered, Decider};
        let (tool, summary) = (call.tool.as_str(), call.summary.as_str());
        if self.allows.contains(tool) {
            return Answered {
                decision: Decision::Allow,
                by: Decider::User,
            };
        }
        // `#2996`: what an earlier `Always` answer recorded answers here, before the card is drawn.
        let command = crate::approve::shell_command(call);
        if self.always.contains(tool, command.as_deref()) {
            return Answered {
                decision: Decision::Allow,
                by: Decider::User,
            };
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(UiEvent::Approval {
                tool: tool.to_string(),
                summary: summary.to_string(),
                reply: tx,
            })
            .is_err()
        {
            // The interface is gone and nobody can answer it here: the run stops with the call
            // on record rather than denying something the user never saw.
            return deferred();
        }
        let choice = match self.timeout {
            Some(limit) => match tokio::time::timeout(limit, rx).await {
                Ok(Ok(choice)) => choice,
                // `#1067`: the card was dropped — the interface is gone, or a cancel took it — and
                // nobody answered it. That is not the clock running out, so it is not reported as
                // one: `timed_out()` is the policy's refusal, and it belongs to an expiry only.
                Ok(Err(_)) => return deferred(),
                // `#1921`: the card is still on the frame, and this gate has stopped waiting for
                // it. The loop is told so it can take it away — the receiver is dropped the moment
                // this returns, and the next key on that card would be sent into a closed channel
                // while the person watched it look like an answer.
                Err(_) => {
                    let _ = self.tx.send(UiEvent::ApprovalExpired(tool.to_string()));
                    return Answered::timed_out();
                }
            },
            // `#997`: a card dropped without an answer (a second gate replaced it, or the run was
            // cancelled) is not the person declining it. `Deny(..)` said "declined in the panel"
            // in their name, and a timeout said the clock refused it.
            //
            // `#3049`: and the flag is raced here, because the sender may not be dropped at all —
            // an interface that is on its way out clears the cards, and this used to sit on a
            // receiver nobody could answer for as long as it took the process to exit.
            None => match race_cancel(self.cancel.as_ref(), rx).await {
                Some(Ok(choice)) => choice,
                // The card was dropped, or the run was cancelled under it: the same answer either
                // way — nobody decided, so the run stops with the call on record.
                Some(Err(_)) | None => return deferred(),
            },
        };
        if choice == Choice::Session {
            self.allows.insert(tool);
        }
        // `#2996`: the fourth answer. It records the durable entry and says so in the transcript,
        // naming the key it was written to; a refusal (an interpreter, a command with shell syntax,
        // `script`/`execute_code`) is a warning note and the call still runs once, because the
        // person did press the row and what is refused is the remembering, not the yes.
        if choice == Choice::Always {
            match self.always.record(tool, command.as_deref()) {
                Ok(entry) => {
                    let _ = self.tx.send(UiEvent::Report(Ok(format!(
                        "remembered `{entry}` in [tools] always_allow — this card will not ask again"
                    ))));
                }
                Err(why) => {
                    let _ = self.tx.send(UiEvent::Report(Err(why)));
                }
            }
        }
        match choice {
            Choice::Deny => Answered {
                decision: Decision::Deny("declined in the panel".to_string()),
                by: Decider::User,
            },
            _ => Answered {
                decision: Decision::Allow,
                by: Decider::User,
            },
        }
    }

    /// `#714`: the same panel, with words for an answer. The interface is gone means the same thing
    /// here as there — nobody answered, so the run stops waiting rather than inventing a choice.
    async fn ask(&self, asked: &eclipse_core::question::Asked) -> eclipse_core::question::Answer {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(UiEvent::Question {
                asked: asked.clone(),
                reply: tx,
            })
            .is_err()
        {
            return eclipse_core::question::Answer::Deferred;
        }
        // `#3049`: raced like the approval card, so a question with nobody left to answer it does
        // not hold the run past the exit flush.
        race_cancel(self.cancel.as_ref(), rx)
            .await
            .and_then(|r| r.ok())
            .unwrap_or(eclipse_core::question::Answer::Deferred)
    }

    /// `#2407`: the masked prompt on the same event channel as a question.
    async fn ask_secret(
        &self,
        asked: &eclipse_core::question::SecretAsked,
    ) -> eclipse_core::question::SecretAnswer {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(UiEvent::Secret {
                asked: asked.clone(),
                reply: tx,
            })
            .is_err()
        {
            return eclipse_core::question::SecretAnswer::Deferred;
        }
        // `#3049`: and the same race here.
        race_cancel(self.cancel.as_ref(), rx)
            .await
            .and_then(|r| r.ok())
            .unwrap_or(eclipse_core::question::SecretAnswer::Deferred)
    }
}

/// The pane's first lines, printed *before* the registry is built (`#1251`).
///
/// It costs nothing and needs no terminal mode of its own: it is written while the process is
/// still an ordinary program, which is why the servers behind it can be started afterwards without
/// the frame being held back. Each start then names itself through `Plugins::with_progress`, so the
/// wait reads as work rather than as a hang.
pub fn boot_banner(cfg: &eclipse_core::config::Config, env: eclipse_core::config::EnvFn) {
    use std::io::Write as _;
    let mut out = std::io::stdout();
    boot_screen(&mut out, cfg, env);
    let _ = out.flush();
}

/// The escape an interactive start writes before its banner (`#1488`).
///
/// `#1251` moved the banner ahead of the registry build so the MCP wait is visible, and left the
/// clear behind: it lived in `Terminal::enter`, whose only caller passed `!booted`, and `booted` was
/// `true` at its only construction — so the sequence was never written, and the banner started under
/// whatever the shell had last printed and read as one document with it.
///
/// This is `farewell::prefix(ClearOnExit::Screen)` and nothing more, for the reason that function
/// records: the visible screen is cleared and the cursor homed, and the scrollback is not, because
/// the scrollback is the reader's copy/paste history and this program does not own it. No mode is
/// offered — `[cli] clear_on_exit` describes the other end of the session, and one key for two
/// moments is a reading nobody would guess.
pub fn start_clear() -> &'static str {
    crate::farewell::prefix(eclipse_core::config::ClearOnExit::Screen)
}

/// The clear and then the banner, in that order, into any sink (`#1488`).
///
/// One function rather than two writes at the call site: the screen this clears has to be cleared
/// before the first line is drawn on it, and a later move of the banner above the clear would put
/// the interface back under the shell's output silently. `boot_screen` is what the boot path calls,
/// and the order is what its test asserts.
fn boot_screen(
    out: &mut dyn std::io::Write,
    cfg: &eclipse_core::config::Config,
    env: eclipse_core::config::EnvFn,
) {
    let workspace = cfg.workspace_root(env);
    let _ = write!(out, "{}", start_clear());
    let _ = writeln!(
        out,
        "\n  eclipse {}  {}",
        env!("CARGO_PKG_VERSION"),
        workspace.display()
    );
    if let Some(profile) = &cfg.profile {
        let _ = writeln!(out, "  profile {profile}");
    }
    // `#1322`: `summary` and `off` draw no promise they will not keep — the block that follows is
    // the one they are asking not to read, and `starting mcp servers…` over an empty screen is
    // worse than the noise it replaced.
    if cfg.cli.mcp_startup == eclipse_core::config::McpStartup::Lines {
        let _ = writeln!(out, "  starting mcp servers…");
    }
}

/// Restores the terminal however this function is left, panics included.
struct Terminal;

/// The live region at the bottom of the screen. The transcript is not drawn in it: the transcript
/// is printed above it, into the terminal's own scrollback, the way a command's output is. So this
/// is only as tall as the turn still being written plus the lines that belong to the reader.
///
/// Thirteen, and the arithmetic is the whole reason (`#726`): a list box spends three lines on its
/// borders and its keys line, so a region of `13 - 3` leaves the non-modal menu seven command rows
/// above the rule, the composer and the readout — the floor both lists keep. Ten left it three.
pub const LIVE_HEIGHT: u16 = 13;

impl Terminal {
    /// No clear of its own: the screen was cleared before the banner, in [`boot_screen`] (`#1488`).
    /// Its text is in the scrollback and the pane is drawn under it, which is what `#1251` wanted.
    fn enter() -> anyhow::Result<(Self, ratatui::DefaultTerminal)> {
        // The cursor is at a known row here — `boot_screen` cleared and homed it — which is what the
        // inline viewport wants: nothing has to be guessed from what was already on screen.
        let mut out = std::io::stdout();

        // No alternate screen, and no mouse reporting, which is what makes the wheel, the text
        // selection, the right-click menu and the clipboard the terminal's own — the same bargain
        // Hermes makes, and the one a reader already knows how to use. The transcript lives in the
        // ordinary buffer, so a wheel notch scrolls real history instead of a viewport this program
        // would have to invent.
        //
        // `#2933`: `init_with_options` is `try_init_with_options(..).expect(..)`, so a terminal
        // that never answers the cursor-position query — a bare PTY, a harness, a wedged emulator
        // — took the process out with a raw Rust panic and exit code 101, backtrace hint and all.
        // The fallible call is the same initialisation with the error handed back, so the caller
        // says what went wrong in a sentence and exits 1.
        let terminal = ratatui::try_init_with_options(ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Inline(LIVE_HEIGHT),
        })
        .map_err(|e| TerminalInitError(e.to_string()))?;
        // Bracketed paste, because without it every newline inside a paste arrives as `Enter`,
        // and this interface reads `Enter` as "submit". A 2 kB paste became a dozen attempts to
        // start a run, each one refused with "a run is in flight".
        let _ = execute!(out, EnableBracketedPaste);
        Ok((Self, terminal))
    }
}

/// `#2933`: the terminal could not be initialised — a PTY that never answered the
/// cursor-position query, a `TERM` with no terminfo, a tty that went away. Carried as its own
/// error so `main` can print one actionable sentence and exit 1 rather than letting ratatui's
/// `expect` turn it into a panic with a backtrace hint nobody can use.
#[derive(Debug)]
pub struct TerminalInitError(pub String);

impl std::fmt::Display for TerminalInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "could not start the full-screen interface: {}. \
             This usually means the terminal did not answer the cursor-position query; \
             `eclipse --plain` runs the same session without it",
            self.0
        )
    }
}

impl std::error::Error for TerminalInitError {}

/// How long a burst of resize events has to go quiet before the screen is re-docked, and how long
/// the loop waits before trying again when the attempt could not read the cursor (`#3029`).
///
/// Dragging a terminal edge emits dozens of `SIGWINCH` events a second, and every one of them used
/// to clear the screen and build a fresh inline terminal — each of which asks the terminal where
/// the cursor is (`\x1b[6n`) and waits for the reply. While the window is moving that reply can
/// miss crossterm's read timeout, and the error went straight out of `run()` with a `?`: one drag
/// ended the session with `The cursor position could not be read within a normal duration`.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);
const REDOCK_RETRY: Duration = Duration::from_millis(150);

/// When the next re-dock is due, and why the last one has not happened yet (`#3029`).
///
/// A value rather than three locals in `run()` so the coalescing can be tested: a burst of resize
/// events has to collapse into one due time, an error has to schedule a retry instead of escaping,
/// and neither may spin.
#[derive(Debug, Default)]
struct Redock {
    due: Option<std::time::Instant>,
}

impl Redock {
    /// A resize arrived: put the re-dock off until the burst goes quiet. Called for every event in
    /// the burst, which is what makes them one re-dock instead of forty.
    fn resized(&mut self, now: std::time::Instant) {
        self.due = Some(now + RESIZE_DEBOUNCE);
    }

    /// The attempt failed: try again shortly rather than ending the session (`#3029`).
    fn failed(&mut self, now: std::time::Instant) {
        self.due = Some(now + REDOCK_RETRY);
    }

    /// Whether one is due now, and whether any is outstanding at all.
    fn due(&self, now: std::time::Instant) -> bool {
        self.due.is_some_and(|at| now >= at)
    }

    /// The attempt worked: nothing more to do until the next resize.
    fn done(&mut self) {
        self.due = None;
    }

    /// How long the loop may wait before this has to fire, or `None` when nothing is scheduled.
    ///
    /// The wait is the deadline, not the ordinary tick: a 60 ms debounce behind a 90 ms timeout
    /// would fire a tick late every time.
    fn left(&self, now: std::time::Instant) -> Option<Duration> {
        self.due.map(|at| at.saturating_duration_since(now))
    }
}

/// A fresh inline terminal, anchored where the cursor is (`#2907`, `#2929`).
///
/// The same viewport [`Terminal::enter`] makes, without the raw mode, the panic hook and bracketed
/// paste it also turns on: those are the guard's and stay on across a resize. This exists because
/// the live region's origin is computed once, from the cursor, and a `SIGWINCH` does not re-run
/// that — ratatui's inline resize keeps the cursor at the same *relative* row inside the viewport,
/// so a terminal that reflowed its rows on the way down left the composer and the read-out floating
/// wherever the scroll happened to land, with dead rows underneath.
/// A fresh inline terminal, anchored where the cursor is (`#2907`, `#2929`).
///
/// The same viewport [`Terminal::enter`] makes, without the raw mode, the panic hook and bracketed
/// paste it also turns on: those are the guard's and stay on across a resize. This exists because
/// the live region's origin is computed once, from the cursor, and a `SIGWINCH` does not re-run
/// that — ratatui's inline resize keeps the cursor at the same *relative* row inside the viewport,
/// so a terminal that reflowed its rows on the way down left the composer and the read-out floating
/// wherever the scroll happened to land, with dead rows underneath.
///
/// `#3029`: the cursor query this makes can time out while the window is being dragged, and the
/// error used to end the session. `Redock` is what makes the next attempt a retry.
fn inline_terminal() -> anyhow::Result<ratatui::DefaultTerminal> {
    let backend = ratatui::backend::CrosstermBackend::new(std::io::stdout());
    let terminal = ratatui::Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Inline(LIVE_HEIGHT),
        },
    )?;
    Ok(terminal)
}

/// Re-anchor the live region to the bottom of the terminal and put the visible transcript back
/// (`#2907`, `#2929`).
///
/// The visible screen is the interface's, so it is cleared and redrawn at the new width; the
/// scrollback is the reader's and is not touched (`start_clear` records why). The header and the
/// tail of the finished transcript go back into the rows above the live region, and the live region
/// itself is recreated at the cursor — which, after those rows are inserted, is the bottom row
/// the chrome needs. Both directions are the same repair: a shrink used to wipe the visible
/// transcript and strand the composer mid-screen, and growing back left the old 80-column rules in
/// place above the active one.
/// The rows [`redock`] prints above the live region: the header at the top, the tail of the
/// finished transcript bottom-aligned under it, blank rows filling the gap (`#2907`, `#2924`).
///
/// Exactly `above` lines, always — the caller inserts that many before the viewport, and a count
/// that disagreed would either leave the viewport short of the bottom or push it past it. The tail
/// is one row shorter than the space so the header always has a row of its own; a tail taller than
/// the space keeps its newest end, which is the part the reader was looking at.
fn above_lines(
    app: &App,
    width: usize,
    rows: usize,
    above: usize,
) -> Vec<ratatui::text::Line<'static>> {
    if above == 0 {
        // A terminal no taller than the live region has no rows above it to fill.
        return Vec::new();
    }
    let room = above.saturating_sub(1);
    let tail = view::transcript_tail(app, width, rows, room);
    // A tail longer than the room keeps its last rows: `transcript_tail` is asked for at most
    // `room`, so this is belt-and-braces against a caller that passes something else.
    let skip = tail.len().saturating_sub(room);
    let tail: Vec<_> = tail.into_iter().skip(skip).collect();
    let padding = room - tail.len();
    let mut lines = vec![view::header_line(app, width)];
    lines.extend(std::iter::repeat_n(ratatui::text::Line::from(""), padding));
    lines.extend(tail);
    lines
}

fn redock(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> anyhow::Result<()> {
    use std::io::Write as _;
    let size = terminal.size()?;
    let width = size.width as usize;
    let rows = size.height as usize;
    // The rows above the live region: the whole screen less the live region itself.
    let above = rows.saturating_sub(rows.min(LIVE_HEIGHT as usize));

    // The visible screen goes, and the scrollback stays (`start_clear` records why). Written
    // directly rather than through `terminal.clear()`, which an inline viewport applies from its
    // own origin downwards — above that is the transcript it would leave in place.
    let mut out = std::io::stdout();
    let _ = write!(out, "{}", start_clear());
    let _ = out.flush();

    // A fresh terminal, anchored at the cursor the clear just homed: row 0, so its viewport starts
    // at the top. `insert_before` is then what moves it — the rows it inserts above push the
    // viewport down towards the bottom of the screen, which is where it belongs.
    *terminal = inline_terminal()?;
    if above == 0 {
        return Ok(());
    }

    let lines = above_lines(app, width, rows, above);
    debug_assert_eq!(lines.len(), above, "the rows inserted are the rows above");
    terminal.insert_before(above as u16, move |buf| {
        ratatui::widgets::Paragraph::new(ratatui::text::Text::from(lines)).render(buf.area, buf);
    })?;
    Ok(())
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        // Before `restore()`: a terminal left in bracketed-paste mode pastes escape sequences
        // into the shell prompt after the interface has exited.
        let _ = execute!(out, DisableBracketedPaste);
        ratatui::restore();
    }
}

/// `(dial, what the route offers, the config file, the profile, the file's display default)` — one
/// tuple because the five are always set together by the caller that read the config, and never apart.
pub type ReasoningSetup = (
    eclipse_core::reasoning::Shared,
    Option<eclipse_core::provider::Reasoning>,
    Option<std::path::PathBuf>,
    Option<String>,
    crate::reasoning_cli::Mode,
);

/// What the interface needs to open, gathered by the caller that read the config.
pub struct Setup {
    pub status: crate::status::Status,
    /// Advertised tools grouped by source, for the opening pane. Built where the registry is in
    /// hand rather than reconstructed here, so the pane and `eclipse tools list` cannot disagree.
    pub groups: Vec<(String, Vec<String>)>,
    /// Skills that loaded, grouped by source, from the same discovery the prompt index uses.
    pub skills: Vec<(String, Vec<String>)>,
    pub model: String,
    pub workspace: String,
    pub profile: Option<String>,
    pub session: Option<String>,
    /// The stored transcript of `session`, when one was named. `None` means the interface starts
    /// on the welcome pane; `Some` means it starts where the last conversation stopped, and the
    /// bool says whether that conversation was cut off mid-tool-call.
    pub history: Option<(Vec<Block>, bool)>,
    /// `/yolo`: whether the next turn answers every tool call itself. Shared with the caller (and
    /// with the spawner), read per turn — a mode the session can enter and leave.
    pub yolo: crate::yolo::Yolo,
    /// The config file this process read, for `/settings` and `/set`.
    pub config_path: Option<std::path::PathBuf>,
    /// Which profile, from which file, under which home, writing sessions where — filled once by
    /// the caller that read the config, so `/profile` cannot disagree with `eclipse doctor`.
    pub place: Option<eclipse_core::config::Where>,
    /// Where the update badge is read from, when there is anything to watch. A watch rather than
    /// a string: the badge lasts as long as the install is behind, so the interface asks again
    /// instead of printing a notice that scrolls away.
    pub update: Option<eclipse_core::update::Watch>,
    /// What the exit does to the screen: `[cli] clear_on_exit`.
    pub clear_on_exit: eclipse_core::config::ClearOnExit,
    /// `#1626`: how much of a tool call the transcript draws — `[cli] tool_display`. Read once,
    /// at start: there is no `/tool` dial, because a call row is not something a person asks to
    /// see mid-run, and a row already printed cannot be unprinted.
    pub tool_display: eclipse_core::config::ToolDisplay,
    /// Where `[hooks]` hooks put their one-line reports. The full-screen UI owns the terminal,
    /// so a line on stderr would garble the screen or be lost; these are shown as notes when
    /// the run that produced them is done.
    pub hook_notes: Arc<std::sync::Mutex<Vec<String>>>,
    /// What a `!command` runs under: the same `[tools] shell_isolate` the model's `shell` gets.
    /// Built by the caller, which has the config, so the two cannot disagree about the mode.
    pub sandbox: eclipse_core::sandbox::Sandbox,
    /// `#2996`: the durable grants on disk — `[tools] always_allow` — so an `Always` answer from a
    /// previous run answers this one without a card. Filled by the caller, which has the config.
    pub always_allow: Vec<String>,
    /// `/bg` and `/tasks`: the registry and the flags a background run inherits. `None` when this
    /// session has no state directory, and then both verbs say so instead of guessing.
    pub spawner: Option<crate::bg::Spawner>,
    /// `/reasoning`: the dial, the control the next request's route resolves to (as data, so this
    /// interface never has to borrow the agent it does not own), the config file `--global` writes,
    /// and the profile that file is overlaid on.
    pub reasoning: Option<ReasoningSetup>,
}

/// The signal that asked this process to stop, or `0` for "none yet". An atomic because that is
/// the whole of what a signal handler may touch: no allocation, no lock, no `std::io`.
///
/// `#3063`: this was a `bool`, and the number went with it — so a `SIGTERM` to the interface gave
/// back a clean terminal and then exited **0**, which reads as success to every supervisor that
/// asked it to stop.
#[cfg(unix)]
static TERMINATING: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn note_termination(sig: libc::c_int) {
    // `SeqCst` on both sides: the store is what the loop's load is waiting for, and the cost of one
    // atomic per signal is not a cost.
    TERMINATING.store(sig, Ordering::SeqCst);
}

/// Ask to be told about `SIGTERM`, `SIGHUP` and `SIGINT` instead of dying in the middle of a frame.
///
/// `#410`: `ratatui::init_with_options` puts the terminal in raw mode and turns bracketed paste on,
/// and the only thing that gives it back is `Drop`. A `kill` or a `systemctl stop` terminates the
/// process without running destructors, so the reader is left with echo off and `?2004h` set, in a
/// shell that looks broken until they run `reset`.
///
/// `SIGINT` is here for `kill -INT` and nothing else: the keyboard's Ctrl-C never becomes a signal,
/// because raw mode turns `ISIG` off and crossterm delivers it as a key event. Handling it costs
/// one comparison and closes the hole where a script or a supervisor signals with the wrong number
/// and gets the dirty terminal anyway.
#[cfg(unix)]
fn catch_termination() {
    // SAFETY: the handler only stores to a static atomic, which is async-signal-safe. The previous
    // handler is dropped deliberately: the default for both is "die now", and that is the thing
    // being replaced.
    unsafe {
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            libc::signal(signal, note_termination as *const () as libc::sighandler_t);
        }
    }
}

#[cfg(not(unix))]
fn catch_termination() {}

/// The signal that asked this process to stop, if one did (`#3063`).
fn terminating_signal() -> Option<i32> {
    #[cfg(unix)]
    {
        let sig = TERMINATING.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Whether a terminating signal has been caught since this process started.
fn terminating() -> bool {
    terminating_signal().is_some()
}

/// Leave the way the signal that stopped us would have left (`#3063`).
///
/// By the time this runs the terminal is the reader's again and the farewell line is printed, so
/// there is nothing left to unwind: the disposition goes back to `SIG_DFL` and the signal is raised
/// again. That is the status a shell or a `systemctl stop` reads as "killed by `SIGTERM`"; the `0`
/// this used to exit with said the process had finished its work, which is the one thing a stop is
/// not. The same shape [`crate::term`]'s `restore_then_reraise` uses for a secret prompt.
#[cfg(unix)]
fn die_of_terminating_signal() {
    let Some(sig) = terminating_signal() else {
        return;
    };
    // SAFETY: `SIG_DFL` for the very signal this process was sent, then `raise` of it — both on
    // POSIX's async-signal-safe list. Neither returns: the default action of `SIGTERM`, `SIGHUP`
    // and `SIGINT` is to end the process.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

#[cfg(not(unix))]
fn die_of_terminating_signal() {}

/// Run the interface until the user quits. Blocking: call it from `block_in_place` (or a
/// thread of its own) on a multi-threaded runtime.
pub fn run(handle: tokio::runtime::Handle, agent: Agent, setup: Setup) -> anyhow::Result<()> {
    let Setup {
        status,
        groups,
        skills,
        mut model,
        workspace,
        profile,
        session,
        history,
        yolo,
        config_path,
        place,
        update,
        clear_on_exit,
        hook_notes,
        sandbox,
        spawner,
        reasoning,
        tool_display,
        always_allow,
    } = setup;
    // Before the terminal is touched, so there is no window where raw mode is on and the signal
    // that arrives is still the default one.
    catch_termination();
    // `#2566`: from here to the guard's drop the terminal belongs to the frame. A tracing record
    // written onto it sits in the middle of the drawing until something else repaints those rows,
    // so records go to `<state>/log/tui.log` instead and the screen hears only the frame.
    let _screen = crate::tracelog::own_screen(profile.as_deref());
    let (tx, rx) = std::sync::mpsc::channel::<UiEvent>();
    spawn_input(tx.clone());

    // `#3061`, `#3191`: declare the writer's join guard BEFORE `app` and `tool_log`, so reverse
    // drop order always drops both senders (`app.tool_log` and `tool_log`) and joins the writer
    // thread on every exit path, early `?` errors included.
    struct ToolLogFlush(Option<std::thread::JoinHandle<()>>);
    impl Drop for ToolLogFlush {
        fn drop(&mut self) {
            if let Some(writer) = self.0.take() {
                let _ = writer.join();
            }
        }
    }
    let (tool_log, tool_log_writer) = toollog::spawn();
    let _tool_log_flush = ToolLogFlush(tool_log_writer);

    let mut app = App::new(status, &model, &workspace, profile);
    app.tool_log = Some(tool_log.clone());
    app.tool_display = tool_display;
    if let Some((dial, control, config, at, display)) = &reasoning {
        app.reasoning_control = control.clone();
        app.reasoning = Some(crate::reasoning_cli::Live::new(
            std::sync::Arc::clone(dial),
            config.clone(),
            at.clone(),
            *display,
        ));
    }
    match history {
        // Resuming: the transcript is the session, not an empty screen with an old id in the
        // header — which is what the first version of this did.
        Some((blocks, interrupted)) => {
            app.blocks = blocks;
            if interrupted {
                app.note(
                    NoteKind::Warn,
                    "the last turn was interrupted mid-tool-call; continuing answers that call \
                     with a placeholder, which the model will see",
                );
            }
            if app.blocks.is_empty() {
                app.note(NoteKind::Info, "this session has no messages yet");
            }
        }
        None => app.blocks.push(app::Block::Welcome(app::Welcome {
            version: env!("CARGO_PKG_VERSION").to_string(),
            model: model.clone(),
            endpoint: app.status.endpoint.clone(),
            profile: app.profile.clone(),
            workspace: app.workspace.clone(),
            groups,
            skills,
            approvals: yolo.on(),
            judged: app.status.judged,
        })),
    }
    // The badge comes from the disk, not from a line the caller was told: a run that is behind
    // stays behind, and the check that fills the cache may answer after this first frame.
    app.update_watch = update;
    app.update = app.update_watch.as_ref().and_then(|w| w.read());
    app.session = session;
    app.status.session = app.session.clone();
    // `#657`: a session named on the command line (`-s`, `-c`) arrives with its transcript
    // already loaded, before the loop exists — the `Resumed` event that the `/resume` picker
    // sends is never sent on this path, so the plan panel would be empty for the one way of
    // opening a session that a reload is most likely to use.
    if let Some(id) = app.session.as_deref() {
        app.set_plan(agent.store().plan(id).ok().flatten());
    }
    app.config_path = config_path;
    app.place = place;
    // The readout reads the switch, not a value copied from it: `/yolo` has to be able to change
    // what the bar says while the session is running.
    app.yolo = yolo.clone();
    let agent = Arc::new(agent);
    // `#1611`: the store this session's writes snapshot into, taken from the registry the run
    // dispatches through — so a `write_file` row can draw the file it replaced, and not a guess.
    app.set_checkpoints(agent.tools().checkpoints().cloned());
    // One set for the whole interface session: "allow shell for this session" has to answer
    // the next `shell` without a modal, including the one in the next turn.
    // `#2996`: and one for the durable grants, which answer the next *run* too. `[tools]
    // always_allow` landed in the 0.42.0 release commit, so the set is filled from the file.
    let l = Loop {
        handle: handle.clone(),
        tx: tx.clone(),
        agent: Arc::clone(&agent),
        always: AlwaysAllows::from_entries(always_allow).with_config_path_opt(
            app.place
                .as_ref()
                .and_then(|p| p.write_target(&eclipse_core::config::process_env))
                .or_else(|| app.config_path.clone()),
        ),
        allows: SessionAllows::new(),
        sandbox,
        spawner,
    };

    let (guard, mut terminal) = Terminal::enter()?;

    // What the interface holds about the run in flight: the flag `esc` sets, and the queue Enter
    // fills while the model is working (`#646`). One struct, because a cancel with no queue next
    // to it is how a surface ends up with two ideas of what "the run in flight" is.
    let mut running: Option<Running> = None;
    // `#173`: the tick that is running right now, with the root its record lives under. It is the
    // interface's own copy of "a tick of mine is in flight" — the file answers that question for
    // another process, and this answers it for this one, so the run's end is reported once.
    let mut ticking: Option<(std::path::PathBuf, LoopState)> = None;
    // `#870`: one frame per frame. A streamed reply queues one event per token, and the loop
    // painted after every one of them — a full layout, two size ioctls and a ratatui diff per
    // token — so a fast model made the interface paint-bound and a keystroke waited behind the
    // queue. Deltas now share a frame; anything a person did still paints at once.
    const FRAME: Duration = Duration::from_millis(33);
    let mut dirty = false;
    let mut last_paint = std::time::Instant::now();
    // `#1971`: one flare read in flight at a time. The read is off the loop thread now, so a slow
    // store could otherwise stack a hundred of them behind the clock; the flag clears when the
    // answer arrives, whatever it says.
    let mut flares_inflight = false;
    // `#3061`: the same guard for the notices read, which had none. `spawn_notices` was dispatched
    // on every tick with nothing checking whether the last one had come back, so a slow or
    // contended store stacked a `spawn_blocking` task per second with no ceiling — and each one
    // holds a store lock the frame is waiting behind.
    let mut notices_inflight = false;
    // `#3061`: and the background panel's rows, which were read on the terminal thread.
    let mut tasks_inflight = false;
    // `#2078`: one loop-record read in flight at a time, for the same reason. The tick's record is
    // read and written on a blocking thread now, so the next tick has to wait for the answer.
    let mut tick_inflight = false;

    // The header is printed once, above the live region, and then scrolls away like any other
    // line: a fact about the session does not need repainting, and the readout still names the
    // model on every frame.
    let width = terminal.size()?.width as usize;
    let head = view::header_line(&app, width);
    terminal.insert_before(1, |buf| {
        ratatui::widgets::Paragraph::new(head).render(buf.area, buf);
    })?;

    // First paint before the first keystroke: an empty terminal is not an interface.
    paint(&mut terminal, &mut app)?;

    // `#3029`: a resize is coalesced and a failed re-dock is retried, not fatal.
    let mut dock = Redock::default();

    while !app.quit {
        // `#410`: a `kill` or a `systemctl stop` does not run `Drop`, so the terminal would keep
        // raw mode and bracketed paste — echo off and `?2004h` still set — until the reader typed
        // `reset`. The handler only records that the signal happened; leaving here is the same path
        // `q` takes: the guard restores the terminal and one line says what happened.
        if terminating() {
            break;
        }
        // `#3029`: a pending re-dock is a deadline, so the wait is the time left to it rather
        // than the ordinary tick — a debounce that waited 90 ms to fire would be a 90 ms stutter.
        let wait = dock
            .left(std::time::Instant::now())
            .unwrap_or(Duration::from_millis(90))
            .min(Duration::from_millis(90));
        let event = rx.recv_timeout(wait);
        if terminating() {
            break;
        }
        let mut redraw = false;
        // A token is not a keystroke: only a burst of model deltas may wait for the frame.
        let urgent = !matches!(&event, Ok(UiEvent::Agent(_)));
        match event {
            // The reader thread died (`#413`). The sender clone this function holds keeps the
            // channel connected forever, so `Disconnected` never arrives and the old loop spun at
            // 90 ms a tick with no input and no way out; the thread says so instead.
            Ok(UiEvent::Quit) => break,
            // `#870`: a resize is a repaint, not a keystroke.
            //
            // `#2907`, `#2929`: a repaint is not enough. The inline live region's origin is computed
            // once, from the cursor, and `autoresize` keeps the cursor at the same *relative* row
            // inside it — so a shrink left the composer and the read-out floating with dead rows
            // under them, and the visible transcript was gone with the rows the terminal reflowed.
            // `redock` clears the visible screen, prints the tail of the finished transcript back
            // at the new width and re-anchors the live region at the bottom.
            Ok(UiEvent::Resized) => {
                // `#3029`: a drag emits dozens of these, and each one used to clear the screen and
                // build a fresh inline terminal — a cursor query the terminal can fail to answer
                // while it is busy reflowing, and the `?` then ended the session. The burst is
                // coalesced into one re-dock once it goes quiet.
                dock.resized(std::time::Instant::now());
                redraw = true;
            }
            Ok(UiEvent::LoopNote(said)) => {
                let kind = if said.starts_with("loop ended") || said.contains("skipped") {
                    NoteKind::Warn
                } else {
                    NoteKind::Info
                };
                app.note(kind, said);
                redraw = true;
            }
            Ok(UiEvent::Tick) => {
                app.ticks = app.ticks.wrapping_add(1);
                // The badge is read once a second rather than every tick: it changes about as
                // often as a release is cut, and an idle screen should stay idle. Reading it is
                // how an answer that lands mid-run reaches the row without anything waiting.
                if app.ticks.is_multiple_of(10) && app.reread_update() {
                    redraw = true;
                }
                // `#713`: the background panel is read once a second from the registry, on the same
                // clock as the badge. A run started in another terminal, or one that just died,
                // has to reach the row without anything being typed — the panel exists to answer
                // "is it still alive", and a read-out that only moves when poked does not.
                if app.ticks.is_multiple_of(10) {
                    // `#3061`: read off the loop thread, like the flare and notice clocks — a
                    // `read_dir` plus a parse per task must not stand between a keystroke and its
                    // frame. One read at a time, and the guard clears on the answer.
                    if let Some(spawner) = &l.spawner {
                        if may_dispatch(&mut tasks_inflight) {
                            spawn_tasks(&l, spawner.registry.clone(), app.session.clone());
                        }
                    }
                    // `#1166`: the flare runs on the same clock, from the ledger rather than from
                    // the run's own state — a flare started in another process (the dashboard, a
                    // shell) belongs in the same section, and a row that says `cancelled` says it
                    // because the run wrote that down, not because somebody pressed something.
                    // `#1183`: but only this session's finished runs. The ledger is box-wide, so a
                    // new screen used to inherit every run the box had ever done, newest first, and
                    // three old failures popped the section open. A run still going is still news,
                    // wherever it was started; a run that finished is somebody else's history.
                    // `#1971`: the query runs on a blocking thread, not here — a store lock held by
                    // a background task must not stop the frame.
                    if may_dispatch(&mut flares_inflight) {
                        spawn_flares(&l, app.session.clone());
                    }
                    // `#2701` follow-on: the notices count on the same clock. The terminal cannot
                    // be told by a sidebar dot, so the read-out carries it — and a notice raised
                    // by a cron tick while the pane sat idle has to reach the bar the moment it
                    // happened, not when somebody types.
                    //
                    // `#3061`: one read at a time, the guard `flares_inflight` above is. Nothing
                    // checked whether the last one had answered, so a contended store stacked one
                    // blocking task per tick and each of them held a lock the frame waited on.
                    if may_dispatch(&mut notices_inflight) {
                        spawn_notices(&l, app.session.clone());
                    }
                }
                // `#173`: a loop tick. Once a second rather than every 90 ms — the record is a
                // file, and a file read four times a second to answer "is it due" is a poll no
                // loop needs. The run is submitted exactly as typed input is, so the transcript,
                // the spinner and the approval modal take the same path they always take.
                //
                // `#2078`: the record is read — and, when a tick is due, written — on a blocking
                // thread. It is a file read plus a store query every second, and on the terminal
                // thread a contended store lock stopped keys and paints while a turn streamed.
                // `tick_inflight` is the one-at-a-time guard `flares_inflight` is, because the
                // answer now arrives a tick later than the question.
                if app.ticks.is_multiple_of(10) && !app.running && ticking.is_none() {
                    if let (Some(id), Some(root)) = (
                        app.session.clone(),
                        app.place.as_ref().and_then(|p| p.home.clone()),
                    ) {
                        if !may_dispatch(&mut tick_inflight) {
                            continue;
                        }
                        let now = eclipse_core::session::now_ms() as i64;
                        let agent = Arc::clone(&l.agent);
                        let tx = l.tx.clone();
                        l.handle.spawn_blocking(move || {
                            let answer = match loops_cli::due(&root, &id, now) {
                                None => TickDue::Nothing,
                                Some(mut state) => {
                                    match agent.loop_tick_begin(&root, &mut state, now) {
                                        Ok(true) => TickDue::Start(root, state),
                                        Ok(false) => TickDue::Skipped,
                                        Err(why) => TickDue::Failed(format!("{why:#}")),
                                    }
                                }
                            };
                            let _ = tx.send(UiEvent::LoopTick(answer));
                        });
                    }
                }
                // Only worth a repaint when something is actually moving.
                redraw = redraw
                    || app.busy()
                    || app.approval.is_some()
                    || app.asking.is_some()
                    || app.secret.is_some();
            }
            Ok(UiEvent::LoopTick(answer)) => {
                // `#2078`: a tick the record was asked about off the loop thread. A run that started
                // while that read was in flight takes this one's place, which is the same answer the
                // record gives when the store is already busy.
                tick_inflight = false;
                match answer {
                    TickDue::Nothing => {}
                    TickDue::Start(root, state) => {
                        if app.running || ticking.is_some() {
                            app.note(NoteKind::Warn, "loop tick skipped: a run is in flight");
                        } else {
                            let prompt = state.prompt.clone();
                            let n = state.fired + 1;
                            app.note(
                                NoteKind::Info,
                                format!("loop tick {n} · {}", state.interval),
                            );
                            ticking = Some((root, state));
                            submit(&l, &mut app, &mut running, prompt, &yolo);
                        }
                        redraw = true;
                    }
                    TickDue::Skipped => {
                        app.note(NoteKind::Warn, "loop tick skipped: a run is in flight");
                        redraw = true;
                    }
                    TickDue::Failed(why) => {
                        app.note(NoteKind::Warn, why);
                        redraw = true;
                    }
                }
            }
            Ok(UiEvent::Agent(e)) => {
                // `#657`: a `plan` result is the list changing, so the panel above the prompt is
                // refilled from the store the moment it lands. The call's own row is drawn like
                // every other tool's — one line, its output only in the log — because the list is
                // the panel's job, not a paragraph in the conversation.
                let wrote_plan =
                    matches!(&e, AgentEvent::ToolResult { name, .. } if name == "plan");
                app.on_event(e);
                if wrote_plan {
                    // `#1971`: read off the loop thread, like the flare clock — a `plan` result
                    // arrives while the turn is still streaming.
                    spawn_plan(&l, app.session.clone());
                }
                redraw = true;
            }
            Ok(UiEvent::Routed(hops)) => {
                app.on_routed(hops);
                redraw = true;
            }
            Ok(UiEvent::Delegated(children)) => {
                app.on_delegated(&children);
                // The same rows the panel draws and the page's children route answers with: the
                // store's record of how each child ended, written by the `delegate` call.
                spawn_children(&l, app.session.clone());
                redraw = true;
            }
            Ok(UiEvent::Done(outcome)) => {
                // The tick's record is written off the UI thread: the `--until` question is a
                // provider call, and a modal that cannot repaint while it waits is worse than a
                // note that arrives a moment later.
                if let Some((root, mut state)) = ticking.take() {
                    let agent = Arc::clone(&l.agent);
                    let tx = l.tx.clone();
                    let reply = app.last_reply();
                    // `#865`: `Done` carries text, so a cancelled run has to be told apart from a
                    // real error here — the string it is told apart by is the one this file writes
                    // two hundred lines down, named once so the two cannot drift.
                    let tick = match &outcome {
                        Ok(_) => LoopTick::Ran(reply),
                        Err(why) if why.as_str() == CANCELLED_RUN => {
                            LoopTick::Stopped("the tick was cancelled".to_string())
                        }
                        Err(why) => LoopTick::Failed(why.clone()),
                    };
                    let now = eclipse_core::session::now_ms() as i64;
                    l.handle.spawn(async move {
                        if let Err(why) = agent.loop_tick_end(&root, &mut state, now, tick).await {
                            let _ = tx.send(UiEvent::LoopNote(format!(
                                "could not record the loop tick: {why:#}"
                            )));
                            return;
                        }
                        if let Some(said) = state.tick_note() {
                            let _ = tx.send(UiEvent::LoopNote(said));
                        }
                    });
                }
                // `#646`: words typed while the run worked that no boundary ever read. They were
                // echoed into the transcript when they were typed, so they are not lost — they
                // become the next turn, and the transcript says which of the two happened. A
                // goal's continuation waits behind them: the person's words outrank the plan.
                let leftover = running
                    .as_ref()
                    .map(|flight| flight.steer.drain().join("\n\n"))
                    .unwrap_or_default();
                app.on_done(outcome);
                // `#3007`: what the run's housekeeping spent — a judgement pass, a session title,
                // a smart approval — read from the agent, which is where the aux calls folded it.
                app.status.adopt_aux(l.agent.aux_totals());
                // `#172`: a turn that just finished may owe the goal another one. The judge has
                // already run inside the runtime, so this only reads the row.
                //
                // The finished run's handle goes first, then the continuation may arm one
                // (#607). Clearing it afterwards wiped the handle `continue_goal` had just
                // stored, so Esc did nothing for any continuation turn of a goal.
                end_run(&mut running, |slot| {
                    if !leftover.is_empty() {
                        app.note(
                            NoteKind::Info,
                            "the run had finished — that message starts the next turn",
                        );
                        submit_as(&l, &mut app, slot, leftover, &yolo, Sent::Echoed);
                    } else if !app.running {
                        continue_goal(&l, &mut app, slot, &yolo);
                    }
                });
                let said: Vec<String> = hook_notes
                    .lock()
                    .map(|mut n| std::mem::take(&mut *n))
                    .unwrap_or_default();
                for line in said {
                    let line = line.strip_prefix("note: ").unwrap_or(&line);
                    app.note(NoteKind::Info, line.to_string());
                }
                redraw = true;
            }
            Ok(UiEvent::Approval {
                tool,
                summary,
                reply,
            }) => {
                // `#857`: a card that receives `y`/`s`/`N` must be the only thing on the frame. A
                // picker left open over it hid the call while the keystroke granted it.
                app.picker = None;
                // `#997`: a second gate used to overwrite the first card, and the dropped card was
                // answered for the person: `Deny("declined in the panel")`, by `User`. Queue it,
                // and a question waiting behind it goes in the same place (`#1067`).
                app.offer_approval(Approval::new(tool, summary, reply));
                redraw = true;
            }
            Ok(UiEvent::ApprovalExpired(tool)) => {
                // `#1921`: the gate went on without an answer, so the card comes off the frame
                // rather than sitting there taking keys that can no longer mean anything.
                if app.expire_approval(&tool) {
                    redraw = true;
                }
            }
            Ok(UiEvent::Store(session, read)) => {
                // `#1971`: a store answer, read on a blocking thread. The flare clock may ask for
                // the next one now; an answer for a session the pane has left is dropped inside.
                // `#3061`: and the notices clock likewise — the guard has to clear on the answer
                // whatever it says, a failed read included, or the read-out stops asking for good.
                match &read {
                    app::StoreRead::Flares(_) => flares_inflight = false,
                    app::StoreRead::Notices(_) => notices_inflight = false,
                    app::StoreRead::Tasks(_) => tasks_inflight = false,
                    _ => {}
                }
                if app.apply_store_read(session, read) {
                    redraw = true;
                }
            }
            Ok(UiEvent::Question { asked, reply }) => {
                app.picker = None;
                // `#1067`: an approval on the frame is the card the keyboard belongs to. The
                // question waits its turn instead of replacing it and dropping its reply sender.
                app.offer_question(app::Asking::new(asked, reply));
                redraw = true;
            }
            Ok(UiEvent::Secret { asked, reply }) => {
                app.picker = None;
                app.offer_secret(app::SecretPrompt::new(asked, reply));
                redraw = true;
            }
            Ok(UiEvent::Models(route, Ok(models))) => {
                app.listing_models = false;
                let count = models.len();
                app.set_models_from(route, models);
                // `#2915`: the `…` becomes what the endpoint answered. Left as it was, the line said
                // the interface was still asking after the list was already on screen.
                settle_models_note(&mut app, count);
                redraw = true;
            }
            Ok(UiEvent::Budget { window, budget }) => {
                app.set_context(window, budget);
                redraw = true;
            }
            Ok(UiEvent::Sessions(Ok(items))) => {
                let count = items.len();
                app.set_sessions(items);
                // `#2916`: same — the line settles to what the store answered.
                settle_sessions_note(&mut app, count);
                redraw = true;
            }
            Ok(UiEvent::Sessions(Err(why))) => {
                app.settle_pending(NoteKind::Warn, format!("could not list sessions: {why}"));
                redraw = true;
            }
            // `#761`: an answer that took a blocking call to produce. It arrives on the loop
            // thread like everything else, so the pane never stopped drawing for it.
            Ok(UiEvent::Report(Ok(said))) => {
                app.note(NoteKind::Info, said);
                redraw = true;
            }
            Ok(UiEvent::Report(Err(why))) => {
                app.note(NoteKind::Warn, why);
                redraw = true;
            }
            Ok(UiEvent::Resumed(Ok((id, blocks, interrupted)))) => {
                // `#760`: a resume that arrives while a run is in flight would hand the swap to a
                // pane still receiving the old session's deltas. Refused here rather than only at
                // the request, because the picker can be opened before the run starts.
                if app.busy() {
                    app.note(
                        NoteKind::Warn,
                        "a run is in flight — /stop it (or esc) before opening another session",
                    );
                } else {
                    app.apply_session(id, blocks, interrupted);
                    // `#657`: the plan belongs to the session that was opened. Read here rather than
                    // in `apply_session`, which has no store — and cleared inside it, so a session
                    // that has none cannot inherit the last one's list. `#1971`: both reads are off
                    // the loop thread and tagged with the session they were asked for.
                    spawn_plan(&l, app.session.clone());
                    spawn_children(&l, app.session.clone());
                }
                redraw = true;
            }
            Ok(UiEvent::Resumed(Err(why))) => {
                app.note(
                    NoteKind::Warn,
                    format!("could not open that session: {why}"),
                );
                redraw = true;
            }
            Ok(UiEvent::Models(route, Err(why))) => {
                app.listing_models = false;
                app.settle_pending(
                    NoteKind::Warn,
                    match &route {
                        Some(name) => format!("could not list models from `{name}`: {why}"),
                        None => format!("could not list models: {why}"),
                    },
                );
                redraw = true;
            }
            Ok(UiEvent::Bang(ran)) => {
                // The output and the exit line, and nothing in the session: the store is what
                // separates a bang command from a turn.
                let mut said = ran.output.clone();
                if !said.is_empty() {
                    said.push('\n');
                }
                said.push_str(&ran.summary());
                let kind = if ran.refused.is_some() {
                    NoteKind::Warn
                } else {
                    NoteKind::Info
                };
                app.note(kind, said);
                redraw = true;
            }
            Ok(UiEvent::Paste(text)) => {
                // `#870`: the composer is not on screen while a card, a question or a picker is up,
                // so a paste landed in a line nobody could see. It is refused with a note instead.
                //
                // `#2079`: and the note needs a frame. This arm used to `continue` past the
                // `redraw` every other arm sets, and `Tick` does not paint when nothing is busy, so
                // the sentence explaining the refusal stayed invisible until an unrelated keystroke.
                //
                // `#3056`: and the decision is `take_paste_into` — `Overlay::blocks_paste`, not a
                // chain of `is_some()` tests written out here. The chain had named five of the six
                // modals and left `Help` off it, so a paste on the open `/help` page went into the
                // composer behind it; a `match` over the enum cannot be left short next time.
                take_paste_into(&mut app, &text);
                redraw = true;
            }
            Ok(UiEvent::Key(key)) => {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                match act(&mut app, key) {
                    Action::None => redraw = true,
                    Action::Submit {
                        text,
                        bang: allow_bang,
                    } => {
                        // A leading bang is a command for the shell, not a turn for the model:
                        // nothing about it reaches the store, so it costs no tokens and cannot
                        // disturb the conversation. `fix the bug!` is still a prompt.
                        let command = if allow_bang {
                            bang::parse(&text)
                        } else {
                            bang::Line::Prompt("")
                        };
                        if let bang::Line::Bang(b) = command {
                            if let Some(why) = bang::refusal(bang::Surface::Tui) {
                                app.note(NoteKind::Warn, why);
                            } else if app.busy() {
                                // A shell command is not a message, so there is no boundary to
                                // hand it to: it waits, and the line goes back into the composer.
                                app.restore_line(text);
                                app.note(
                                    NoteKind::Warn,
                                    "a run is in flight — a `!` command waits for it (esc to \
                                     stop the run)",
                                );
                            } else {
                                app.note(NoteKind::Info, format!("! {}", b.script));
                                let tx = l.tx.clone();
                                let workspace = std::path::PathBuf::from(app.workspace.clone());
                                let sandbox = l.sandbox.clone();
                                l.handle.spawn(async move {
                                    let ran = bang::run(&b.script, &workspace, &sandbox).await;
                                    let _ = tx.send(UiEvent::Bang(ran));
                                });
                            }
                        } else if let Some(flight) = &running {
                            // `#646`: Enter while busy steers the turn in flight instead of
                            // queueing a second run behind it. The words join the conversation at
                            // the run's next boundary, so the request it is already making is not
                            // rewritten and the model's next one carries them.
                            steer(&mut app, flight, text);
                        } else {
                            submit(&l, &mut app, &mut running, text, &yolo);
                        }
                        redraw = true;
                    }
                    Action::CancelRun => {
                        if let Some(flight) = &running {
                            flight.cancel.cancel();
                            // A stopped run has no next boundary, so a queue left behind would
                            // never be read. `#645`'s sentence already says the turn ends where
                            // it is; the drop is named when there was something to drop.
                            let dropped = flight.steer.clear();
                            app.queued.clear();
                            // `#2904`: the index is remembered so the run's own end can settle
                            // this row in place instead of leaving it above `✗ cancelled`.
                            app.stopping = Some(app.blocks.len());
                            app.note(NoteKind::Warn, stop_line(dropped));
                        }
                        redraw = true;
                    }
                    // `#3087`: stop one running call and let the turn carry on. The oldest
                    // still-running row is the one a person is looking at — the block order is
                    // emission order — and pressing again cancels the next one. The note names the
                    // call, because "the running call" is ambiguous with a batch in flight.
                    Action::CancelCall => {
                        if let Some(flight) = &running {
                            let target = app.blocks.iter().find_map(|b| match b {
                                Block::Tool {
                                    call_id,
                                    name,
                                    state: app::ToolState::Running,
                                    ..
                                } if !call_id.is_empty() => Some((call_id.clone(), name.clone())),
                                _ => None,
                            });
                            match target {
                                Some((call_id, name)) if flight.calls.cancel(&call_id) => {
                                    app.note(
                                        NoteKind::Warn,
                                        format!(
                                            "cancelling `{name}` — the rest of the turn carries on"
                                        ),
                                    );
                                }
                                Some((_, name)) => app.note(
                                    NoteKind::Info,
                                    format!(
                                        "`{name}` has already settled, so there was nothing to stop"
                                    ),
                                ),
                                None => {
                                    app.note(NoteKind::Info, "no tool call is running to cancel")
                                }
                            }
                        }
                        redraw = true;
                    }
                    Action::Resume(id) => {
                        let agent = Arc::clone(&l.agent);
                        // `#1611`: the store is what lets a resumed transcript draw a write's
                        // diff, exactly as the live run did — a reload is not a second product.
                        let checkpoints = agent.tools().checkpoints().cloned();
                        let tx = l.tx.clone();
                        l.handle.spawn(async move {
                            // `#2709`: what each call changed, as it was recorded when the call
                            // happened — a resume no longer re-derives it from the checkpoint store.
                            let changes = agent.store().tool_changes(&id).unwrap_or_default();
                            let loaded = agent
                                .store()
                                .load_records(&id)
                                .map(|records| {
                                    let (blocks, interrupted) = app::blocks_from(
                                        &records,
                                        checkpoints.as_deref(),
                                        Some(&changes),
                                    );
                                    (id, blocks, interrupted)
                                })
                                .map_err(|e| format!("{e:#}"));
                            let _ = tx.send(UiEvent::Resumed(loaded));
                        });
                    }
                    Action::PickModel(name, route) => {
                        let route = route_to_pin(&l.agent.route_infos_all(), route);
                        // The old name, so "did it change" is a real question: `apply_model`
                        // updates both copies on success.
                        let before = app.model.clone();
                        apply_model(&l, &mut app, name, route.as_deref(), &mut model);
                        if app.model != before {
                            reprobe_budget(&l, app.session.as_deref());
                        }
                        // `#2568`: the pick closes the picker, moves the read-out and appends the
                        // note; with no probe to answer (a stated window returns before spawning
                        // one) nothing else would mark the screen dirty, so the stale frame stayed
                        // until the next keystroke.
                        redraw = true;
                    }
                    Action::PickProvider(route) => {
                        ask_models_from(&l, &mut app, Some(route));
                        redraw = true;
                    }
                    Action::Command(cmd) => {
                        match command(&mut app, &cmd) {
                            Command::Quit => app.quit = true,
                            Command::Keep | Command::Unknown => {}
                            // `#645`: the same cancel `esc` reaches. A run that has already
                            // settled is not a silent no-op — the word has to answer, or nobody
                            // trusts it. The turn's own end is what reports how it went.
                            Command::Stop => match &running {
                                Some(flight) => {
                                    flight.cancel.cancel();
                                    // `#646`: `/stop` drops the queue too — a stopped run has no
                                    // next boundary to read it at.
                                    let dropped = flight.steer.clear();
                                    app.queued.clear();
                                    // `#2904`: the index is remembered so the run's own end can settle
                            // this row in place instead of leaving it above `✗ cancelled`.
                            app.stopping = Some(app.blocks.len());
                            app.note(NoteKind::Warn, stop_line(dropped));
                                }
                                None => app.note(NoteKind::Info, "nothing is running"),
                            },
                            Command::Ask(arg) => {
                                ask_models(&l, &mut app, &arg, &mut model);
                            }
                            Command::Route(arg) => pin_route(&l, &mut app, &arg, &mut model),
                            Command::Sessions => ask_sessions(&l, &mut app),
                            Command::Retry => {
                                match crate::retry::target(l.agent.store(), app.session.as_deref())
                                {
                                    crate::retry::Retry::Refused(why) => {
                                        app.note(NoteKind::Warn, why);
                                    }
                                    crate::retry::Retry::Ask(text) => {
                                        // Not a question the transcript shows twice: the one on screen
                                        // is the one being answered again, and the note says so.
                                        app.note(NoteKind::Info, "retrying the last question");
                                        submit_as(
                                            &l,
                                            &mut app,
                                            &mut running,
                                            text,
                                            &yolo,
                                            Sent::Again,
                                        );
                                    }
                                }
                            }
                            Command::Bg(text) => match &l.spawner {
                                None => app.note(
                                    NoteKind::Warn,
                                    "this session has no state directory, so `/bg` has nowhere to \
                                     record a task",
                                ),
                                Some(spawner) => match spawner.spawn(&text, Some(app.model.as_str()))
                                {
                                    Ok(id) => app.note(
                                        NoteKind::Info,
                                        format!(
                                            "background {id} — `/tasks` lists it; it keeps running \
                                             whatever this prompt does"
                                        ),
                                    ),
                                    Err(why) => app.note(NoteKind::Warn, format!("{why:#}")),
                                },
                            },
                            Command::Goal(arg) => {
                                let id = app
                                    .session
                                    .clone()
                                    .unwrap_or_else(|| l.agent.store().new_id());
                                let now = eclipse_core::session::now_ms() as i64;
                                match eclipse_core::goals::manage(
                                    l.agent.store(),
                                    &id,
                                    &arg,
                                    now,
                                ) {
                                    Ok(said) => {
                                        app.session = Some(id);
                                        app.status.session = app.session.clone();
                                        app.note(NoteKind::Info, said);
                                    }
                                    Err(why) => app.note(NoteKind::Warn, format!("{why:#}")),
                                }
                                // Starting or resuming a goal owes a turn straight away; a
                                // `status` or `pause` owes none, and `goal_continuation` is the
                                // one place that decides.
                                if !app.running {
                                    continue_goal(&l, &mut app, &mut running, &yolo);
                                }
                            }
                            Command::Loop(arg) => {
                                match app.place.as_ref().and_then(|p| p.home.clone()) {
                                    None => app.note(
                                        NoteKind::Warn,
                                        "this interface was started without a state directory, \
                                         so a loop has nowhere to record itself",
                                    ),
                                    Some(root) => match app.session.clone() {
                                        Some(id) => {
                                            let now = eclipse_core::session::now_ms() as i64;
                                            match loops_cli::manage(
                                                &root,
                                                &id,
                                                &arg,
                                                Owner::Cli,
                                                now,
                                            ) {
                                                Ok(said) => app.note(NoteKind::Info, said),
                                                Err(why) => {
                                                    app.note(NoteKind::Warn, format!("{why:#}"))
                                                }
                                            }
                                        }
                                        // A loop needs a session to send its prompt back into, and
                                        // `/loop` is the one command that may make one: asking for
                                        // the status of nothing is the only verb that must not.
                                        None if loops_cli::starts(&arg) => {
                                            let id = l.agent.store().new_id();
                                            let now = eclipse_core::session::now_ms() as i64;
                                            match loops_cli::manage(
                                                &root,
                                                &id,
                                                &arg,
                                                Owner::Cli,
                                                now,
                                            ) {
                                                Ok(said) => {
                                                    app.session = Some(id.clone());
                                                    app.status.session = Some(id);
                                                    app.note(NoteKind::Info, said);
                                                }
                                                Err(why) => {
                                                    app.note(NoteKind::Warn, format!("{why:#}"))
                                                }
                                            }
                                        }
                                        None => app.note(
                                            NoteKind::Info,
                                            "no loop in this session — start one with \
                                             `/loop 2m <prompt>`",
                                        ),
                                    },
                                }
                            }
                            Command::Tasks => match &l.spawner {
                                None => app.note(
                                    NoteKind::Warn,
                                    "this session has no state directory, so there are no tasks to \
                                     list",
                                ),
                                Some(spawner) => {
                                    // `#713`: the panel above the prompt opens on the same word,
                                    // and the picker still opens below it — the panel is the
                                    // read-out, the picker is where `enter` opens a transcript.
                                    app.set_section_open(
                                        eclipse_core::panel::Kind::Background,
                                        true,
                                    );
                                    app.set_task_rows(spawner.registry.rows());
                                    app.set_tasks(spawner.registry.list());
                                }
                            },
                            // `#2701` follow-on: print the feed. Read-only on purpose — the
                            // acknowledge is `eclipse notices --ack`, so the terminal cannot
                            // silently clear a notice another surface is still showing.
                            Command::Notices => {
                                // `#3061`: the feed is a store query, and this ran it on the
                                // terminal thread — a contended lock stopped keys and paints while
                                // a turn streamed. Read on the blocking pool, printed as a note
                                // when it lands, the shape `/tasks` and `spawn_plan` already use.
                                let agent = Arc::clone(&l.agent);
                                let tx = l.tx.clone();
                                l.handle.spawn_blocking(move || {
                                    let said = match agent.store().notices() {
                                        Err(e) => Err(format!("the notices could not be read: {e}")),
                                        Ok(feed) if feed.is_empty() => Ok("no notices".to_string()),
                                        Ok(feed) => {
                                            let lines: Vec<String> = feed
                                                .iter()
                                                .map(|n| {
                                                    let place = n
                                                        .link
                                                        .as_ref()
                                                        .map(|l| {
                                                            format!(" — {} {}", l.kind_str(), l.target())
                                                        })
                                                        .unwrap_or_default();
                                                    format!("{}{place}", n.headline())
                                                })
                                                .collect();
                                            let unread = eclipse_core::notice::unread(&feed);
                                            Ok(format!(
                                                "{}\n· {unread} unread — `eclipse notices --ack all` \
                                                 clears them",
                                                lines.join("\n· ")
                                            ))
                                        }
                                    };
                                    let _ = tx.send(UiEvent::Report(said));
                                });
                            }
                            // `#1166`: stop the row a person named. The flare ledger first —
                            // `cancel_flare_run` writes the flag a running run polls, which is
                            // exactly what `eclipse flares cancel` and the page's route write —
                            // then the task registry, whose `stop` is the call the page's row
                            // makes. Both answer with the ledger's/registry's own words rather
                            // than with "cancelled", because a flag is a request.
                            Command::Cancel(id) => {
                                let asked = l.agent.store().cancel_flare_run(&id);
                                match asked {
                                    Ok(eclipse_core::session::CancelRun::Requested) => {
                                        app.set_section_open(
                                            eclipse_core::panel::Kind::Flare,
                                            true,
                                        );
                                        app.note(
                                            NoteKind::Info,
                                            format!(
                                                "flare run {id}: cancel requested — queued \
                                                 flares are dropped and a running one stops at \
                                                 its next boundary; the row reads the ledger"
                                            ),
                                        );
                                    }
                                    // `#1216`: the row is the ledger's, and it has already
                                    // ended — "cancel requested" over it was a lie.
                                    Ok(eclipse_core::session::CancelRun::Settled) => {
                                        app.set_section_open(
                                            eclipse_core::panel::Kind::Flare,
                                            true,
                                        );
                                        app.note(
                                            NoteKind::Info,
                                            format!(
                                                "flare run {id}: already finished — the row \
                                                 says how it ended"
                                            ),
                                        );
                                    }
                                    Ok(eclipse_core::session::CancelRun::Unknown) => match &l.spawner {
                                        Some(spawner) => {
                                            match spawner.registry.stop(&id) {
                                                eclipse_core::tasks::Stopped::Signalled {
                                                    pid,
                                                } => {
                                                    app.note(
                                                        NoteKind::Info,
                                                        // `#3059`: "the page's stop on the
                                                        // row" named a dashboard control to
                                                        // someone looking at a terminal.
                                                        format!(
                                                            "background task {id}: sent stop signal to pid {pid}"
                                                        ),
                                                    );
                                                }
                                                eclipse_core::tasks::Stopped::AlreadySettled => {
                                                    app.note(
                                                        NoteKind::Info,
                                                        format!(
                                                            "background task {id}: already \
                                                             finished — the row says how it \
                                                             ended"
                                                        ),
                                                    );
                                                }
                                                eclipse_core::tasks::Stopped::Refused(why) => {
                                                    app.note(NoteKind::Warn, why);
                                                }
                                                eclipse_core::tasks::Stopped::Unknown => {
                                                    app.note(
                                                        NoteKind::Warn,
                                                        format!(
                                                            "no flare run or background task \
                                                             `{id}` — /activity prints every row"
                                                        ),
                                                    );
                                                }
                                            }
                                            app.set_task_rows(spawner.registry.rows());
                                        }
                                        None => app.note(
                                            NoteKind::Warn,
                                            format!(
                                                "no flare run `{id}`, and this session has no \
                                                 state directory to hold background tasks"
                                            ),
                                        ),
                                    },
                                    Err(why) => app.note(
                                        NoteKind::Warn,
                                        format!("could not reach the flare ledger: {why:#}"),
                                    ),
                                }
                            }
                            Command::Compress => {
                                // `#3067`: the current session's own arm, so `/new` and `/resume`
                                // start disarmed. The guard above proved there is a turn in this
                                // screen, so a run below has named a session — and a screen that
                                // somehow has no id gets the refusal, not a success line.
                                match app.session.clone() {
                                    Some(id) => {
                                        l.agent.compress_now(&id);
                                        app.note(
                                            NoteKind::Info,
                                            format!(
                                                "compacted: the next request keeps the first turn \
                                                 and the newest turn(s) ({}), and replaces the \
                                                 middle with the compiled handoff; the transcript \
                                                 is unchanged",
                                                match l.agent.tail_budget() {
                                                    0 => "no token budget".to_string(),
                                                    n => format!("at most {n} estimated tokens"),
                                                }
                                            ),
                                        );
                                    }
                                    None => app.note(
                                        NoteKind::Warn,
                                        "nothing to compact yet: no session is open",
                                    ),
                                }
                            }
                            Command::New => {
                                // `#1183`: no welcome pane. It is a block, and a block that has
                                // been printed is in the scrollback for good — `terminal.clear()`
                                // only reaches the live window — so handing the old one back drew
                                // a second copy under the first, and a third on the next `/new`.
                                // The note below is what a new screen needs to say; the launch
                                // pane stays above it, where it was printed.
                                app.start_new_session();
                                model = app.model.clone();
                                app.note(NoteKind::Info, "new session");
                            }
                            // `#761`: both of these can block for a long time — `systemctl` and
                            // DNS for one, a whole agent run for the other — so they leave the
                            // loop thread and come back as a note. Nothing is disabled meanwhile:
                            // the pane keeps drawing and esc still works.
                            Command::Gateway(word) => {
                                spawn_report(&l, app.place.clone(), move |place| {
                                    let snapshot = crate::gateway_view::probe(
                                        &crate::gateway_view::System,
                                        &eclipse_core::config::process_env,
                                        place.as_ref(),
                                    );
                                    let report = if word == "/platforms" {
                                        crate::gateway_view::platforms(&snapshot, place.as_ref())
                                    } else {
                                        crate::gateway_view::text(&snapshot, place.as_ref())
                                    };
                                    Ok(report.trim_end().to_string())
                                });
                            }
                            Command::Maintenance(word) => {
                                spawn_report(&l, app.place.clone(), move |place| {
                                    use eclipse_core::maintenance::Verb;
                                    let arg = word
                                        .strip_prefix("/upgrade")
                                        .map(str::trim)
                                        .unwrap_or_default()
                                        .to_string();
                                    if word.starts_with("/restart") {
                                        return queued_or_refused(crate::maintenance_answer(
                                            place.as_ref(),
                                            eclipse_core::commands::Front::Tui,
                                            Verb::Restart,
                                        ));
                                    }
                                    match arg.as_str() {
                                        "check" => crate::maintenance_check()
                                            .map_err(|why| format!("{why:#}")),
                                        "" => queued_or_refused(crate::maintenance_answer(
                                            place.as_ref(),
                                            eclipse_core::commands::Front::Tui,
                                            Verb::Upgrade,
                                        )),
                                        _ => Err("/upgrade takes `check`, or nothing".to_string()),
                                    }
                                });
                            }
                            Command::Cron(arg) => {
                                spawn_report(&l, app.place.clone(), move |place| {
                                    let root = place
                                        .as_ref()
                                        .and_then(|p| p.home.clone())
                                        .ok_or_else(|| {
                                            "this session has no state directory, so there are \
                                             no jobs to show"
                                                .to_string()
                                        })?;
                                    crate::cron_cli::composer(
                                        place.as_ref(),
                                        &root,
                                        &arg,
                                        &crate::ui::Style::plain(),
                                    )
                                    .map_err(|e| e.to_string())
                                });
                            }
                        }
                        redraw = true;
                    }
                    Action::Quit => app.quit = true,
                }
            }
            // Not `continue`: a frame deferred by the cap below is drawn on this pass, and the
            // timeout is the clock that guarantees it comes.
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // `#3029`: the re-dock a resize asked for, once the burst has gone quiet. A failure here
        // is a terminal that could not be asked where its cursor is while it was busy reflowing —
        // transient, and no reason to end the session: the retry is scheduled and the loop keeps
        // taking input, so the next attempt lands on a terminal that can answer.
        if dock.due(std::time::Instant::now()) {
            match redock(&mut terminal, &mut app) {
                Ok(()) => dock.done(),
                Err(why) => {
                    dock.failed(std::time::Instant::now());
                    app.note(
                        NoteKind::Warn,
                        format!("could not redraw at the new size yet: {why:#}"),
                    );
                }
            }
            redraw = true;
        }
        if redraw {
            // `#723`: the queued section reads the run's own queue, so a message leaves the list at
            // the moment the run drains it. There is no second copy of the words to go stale, and
            // no count that can disagree with the rows.
            app.queued = running
                .as_ref()
                .map(|flight| flight.steer.waiting())
                .unwrap_or_default();
            dirty = true;
        }
        if dirty && (urgent || last_paint.elapsed() >= FRAME) {
            paint(&mut terminal, &mut app)?;
            dirty = false;
            last_paint = std::time::Instant::now();
        }
    }
    // `#2931`: leaving with a run in flight used to drop the answer it was streaming. Ctrl+D on an
    // empty line quits at once, and the spawned run was killed with the process — the store never
    // heard of the prose the person had already read. The same flush Ctrl+C gets comes from
    // cancelling the run and waiting for its `Done`: the runtime stores the partial reply on a
    // cancel (see the `streamed_text` flush in `runtime.rs`), and this wait is what gives it the
    // turn. Bounded, because a tool that ignores a cancel must not hold the exit; whatever it
    // managed to store by then is what the session keeps.
    if let Some(flight) = &running {
        flight.cancel.cancel();
        // `#3049`: and the cards go with the cancel. A card left up or queued is a
        // `oneshot::Sender` still alive in this process, and `UiApprover::answer` awaits its
        // receiver with nothing racing it — so the run stayed blocked on a card nobody could press
        // for the whole three-second wait below, and the flush had nothing to wait for.
        app.clear_cards();
    }
    // `#2932`: the turn that was in flight when the reader quit is counted as *interrupted* —
    // a cancelled run never reaches `TurnStats`, so `totals.turns` stayed 0 and this line said
    // `no turns` about a session a question had been asked in and streamed into. Unless the flush
    // wait below sees the run finish on its own, the turn is one that did not complete.
    let finished_during_flush = running.is_some() && wait_for_flush(&rx, Duration::from_secs(3));
    note_interrupted_turn(&mut app.status, running.is_some(), finished_during_flush);
    // The terminal is the reader's again — but its last frame is not, and a shell prompt under a
    // half-drawn screen reads exactly like a crash. So: give the terminal back (the guard's Drop
    // restores the cursor and paste mode), clear what this program drew — the scrollback stays
    // unless asked — and say one line about what happened.
    let farewell = farewell::line(&app.status);
    drop(terminal);
    drop(guard);
    farewell::print(clear_on_exit, &farewell);
    // `#3061`, `#3191`: drop both senders and join the writer before re-raising any terminating
    // signal (the RAII guard `_tool_log_flush` also joins on any early `?` error path).
    drop(tool_log);
    app.tool_log = None;
    drop(_tool_log_flush);
    // `#3063`: last, once the terminal is the reader's again and the farewell is printed. A stop
    // that arrived while the interface was up leaves as that signal did, with its status, instead
    // of returning `Ok(())` and exiting 0.
    die_of_terminating_signal();
    Ok(())
}

/// The exit flush: wait for the cancelled run's `Done`, up to `limit`.
///
/// `#2931` is the wait and `#3049` is what it must stop doing. Two things were swallowed by the
/// `_ => {}` arm: a `^C`, a `^D` or a `UiEvent::Quit` that arrives *during* the wait — a person
/// pressing again because the first press appeared to do nothing — and the cards, whose senders
/// are dropped by the caller before this is reached so the run can actually finish.
///
/// `true` means the run landed its own `TurnStats` during the wait. A stop key returns `false`: the
/// turn did not complete, and saying it did would print a tally for a run that was cut.
fn wait_for_flush(rx: &std::sync::mpsc::Receiver<UiEvent>, limit: Duration) -> bool {
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    let wait_until = std::time::Instant::now() + limit;
    while std::time::Instant::now() < wait_until {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(UiEvent::Done(Ok(_))) => return true,
            Ok(UiEvent::Done(Err(_))) | Err(RecvTimeoutError::Disconnected) => return false,
            // `#3049`: a second stop leaves at once. The first one already cancelled the run; this
            // is a person saying they do not want to wait for the flush either.
            Ok(UiEvent::Quit) => return false,
            Ok(UiEvent::Key(key))
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')) =>
            {
                return false
            }
            _ => {}
        }
    }
    false
}

/// Whether a store read may be dispatched now, arming the guard if so (`#1971`, `#3061`).
///
/// The rule every off-thread store read follows: one in flight at a time, cleared when its answer
/// arrives. Written once so a read added later cannot be the one that forgets it — `spawn_notices`
/// was, and a contended store then stacked a blocking task per tick, each holding the lock the
/// frame was waiting on.
fn may_dispatch(inflight: &mut bool) -> bool {
    if *inflight {
        return false;
    }
    *inflight = true;
    true
}

/// The rows a paint owes the scrollback, and the state they are printed in (`#758`, `#2910`).
///
/// Three steps that have to happen in this order, extracted so a test drives the same sequence the
/// paint does rather than a copy of it:
///
/// 1. **Freeze the fold** of every block being printed. The fold decides both the height a block is
///    printed at and the promise its summary row carries — `view` reads `fold[i] == Some(false)`
///    for `^T prints it below`, else `^T shows it all`. Frozen *after* the layout (which is where
///    this used to sit), the row went into the scrollback promising an in-place toggle for a block
///    the freeze was about to make un-openable: the second `^T` did nothing while the label said it
///    would open it (`#2910`).
/// 2. **Lay the rows out** — at the watermark the *last* frame printed, not the new one.
///    `repeated_calls` reads `app.printed` during the layout and has to see the same value it saw
///    on the previous frame, which is why the freeze here is [`App::freeze_fold`] and not
///    [`App::freeze_printed`]: the latter moves the watermark as its last act.
/// 3. **Move the watermark**, which is `freeze_printed` and its frozen display mode.
fn print_chunk(
    app: &mut App,
    finished: usize,
    width: usize,
    room: usize,
) -> Vec<ratatui::text::Line<'static>> {
    app.freeze_fold(finished);
    let rows = view::transcript_lines_between(app, app.printed, finished, width, room);
    app.freeze_printed(finished);
    rows
}

/// `#2932`: count the turn that was in flight when the interface quit, so the goodbye line says
/// what happened rather than `no turns`.
///
/// A cancelled run never reaches `TurnStats` — `UsageTotals::add` skips an empty usage by design
/// (`#2792`) — so `totals.turns` stays 0 for a session a question was asked in and streamed into.
/// `in_flight` is the reader quitting mid-turn; `finished` is the flush wait having seen that run
/// land its own `TurnStats`, in which case the tally is already right and nothing is added here.
/// A free function over `&mut Status` so the rule is testable without a terminal.
fn note_interrupted_turn(status: &mut crate::status::Status, in_flight: bool, finished: bool) {
    if in_flight && !finished {
        status.interrupted = status.interrupted.saturating_add(1);
    }
}

/// The handles a turn needs: the runtime, the event channel, the agent and the answers
/// allowed for this session. Bundled because every call site would otherwise repeat them.
#[derive(Clone)]
struct Loop {
    handle: tokio::runtime::Handle,
    tx: Sender<UiEvent>,
    agent: Arc<Agent>,
    allows: SessionAllows,
    /// `#2996`: the grants that outlive the process, one set for the interface session's life like
    /// `allows` above. Empty until the release commit's `[tools] always_allow` fills it.
    always: AlwaysAllows,
    /// For `!command`: the human types it, so the allowlist does not apply, but the sandbox does.
    sandbox: eclipse_core::sandbox::Sandbox,
    /// `/bg` starts a process; `/tasks` reads what those processes wrote. One struct holds both,
    /// because the registry and the spawner must be the same directory.
    spawner: Option<crate::bg::Spawner>,
}

/// `#657`: read the session's plan into the panel — off the loop thread (`#1971`), because a
/// `plan` result arrives while the turn is still streaming and a store lock must not stop a frame.
/// A session with no plan — or a plan just cleared — draws nothing above the prompt, so `None` is
/// the honest answer here too. A failed read is not worth a line: the panel is a read-out, and a
/// missing read-out says nothing.
fn spawn_plan(l: &Loop, session: Option<String>) {
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    l.handle.spawn_blocking(move || {
        let plan = session
            .as_deref()
            .and_then(|id| agent.store().plan(id).ok().flatten());
        let _ = tx.send(UiEvent::Store(session, app::StoreRead::Plan(plan)));
    });
}

/// `#723`: the children a session delegated, read from the store — the rows the panel's delegate
/// section draws and the page's children route answers with. A session that delegated nothing
/// clears the list rather than inheriting the last session's. Off the loop thread (`#1971`).
fn spawn_children(l: &Loop, session: Option<String>) {
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    l.handle.spawn_blocking(move || {
        let rows = session
            .as_deref()
            .and_then(|id| agent.store().children(id).ok())
            .unwrap_or_default();
        let _ = tx.send(UiEvent::Store(session, app::StoreRead::Children(rows)));
    });
}

/// `#1166`: the flare rows on the panel's clock, off the loop thread (`#1971`). A failed read sends
/// `None` rather than nothing: the rows are left as they were, and the clock may ask again.
fn spawn_flares(l: &Loop, session: Option<String>) {
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    l.handle.spawn_blocking(move || {
        let rows = agent
            .store()
            .flare_runs_for(session.as_deref(), FLARE_ROWS)
            .ok();
        let _ = tx.send(UiEvent::Store(session, app::StoreRead::Flares(rows)));
    });
}

/// `#2701` follow-on: how many notices want attention, read on the loop's one-second clock.
///
/// The same rule the flare rows follow — off the loop thread (`#1971`), because a contended store
/// lock must not stop a frame. A store that will not answer sends `None`, which leaves the count
/// where it was rather than claiming there is nothing to tell you.
fn spawn_notices(l: &Loop, session: Option<String>) {
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    l.handle.spawn_blocking(move || {
        let count = agent
            .store()
            .notices()
            .ok()
            .map(|feed| eclipse_core::notice::unread(&feed));
        let _ = tx.send(UiEvent::Store(session, app::StoreRead::Notices(count)));
    });
}

/// `#3061`: the background panel's rows, off the loop thread.
///
/// `registry.rows()` is a `read_dir` of the task directory plus a parse per file, called on the
/// one-second clock. On the terminal thread that sat between a keystroke and its frame; here it
/// takes the same blocking pool the flare and notice reads do, and the guard is the caller's
/// (`may_dispatch`), the same one they use.
fn spawn_tasks(l: &Loop, registry: eclipse_core::tasks::Registry, session: Option<String>) {
    let tx = l.tx.clone();
    l.handle.spawn_blocking(move || {
        let rows = registry.rows();
        let _ = tx.send(UiEvent::Store(session, app::StoreRead::Tasks(rows)));
    });
}

/// Run a blocking answer off the loop thread (`#761`) and send it back as a note.
///
/// `systemctl --user`, a DNS lookup and a whole `cron run` all happen here rather than inside the
/// event loop, where they froze the pane and swallowed esc for as long as they took.
fn spawn_report<F>(l: &Loop, place: Option<eclipse_core::config::Where>, work: F)
where
    F: FnOnce(Option<eclipse_core::config::Where>) -> Result<String, String> + Send + 'static,
{
    let tx = l.tx.clone();
    l.handle.spawn_blocking(move || {
        let _ = tx.send(UiEvent::Report(work(place)));
    });
}

/// The pair `maintenance_answer` returns, in the shape the report channel speaks: a unit that was
/// not queued is a refusal, and the reason is in the same text as the cost line.
fn queued_or_refused((said, queued): (String, bool)) -> Result<String, String> {
    if queued {
        Ok(said)
    } else {
        Err(said)
    }
}

/// `/resume`: ask the store for the recent sessions and hand them to the picker.
fn ask_sessions(l: &Loop, app: &mut App) {
    begin_sessions_note(app);
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    l.handle.spawn(async move {
        let listed = agent
            .store()
            // `#1494`: a lane's conversation is in the list a person picks from, badged — the
            // picker is how you reach one from the terminal.
            .list_all()
            .map(|infos| {
                infos
                    .into_iter()
                    .map(|s| {
                        // A child shows what it is, and so does a lane's conversation (`#1494`):
                        // `[bot · nox]` is the badge that says whose row it is, drawn from the same
                        // `tagged_label` the other two fronts read. The title still wins when there
                        // is one.
                        let preview = if s.subagent().is_some() || s.is_bot() {
                            s.tagged_label()
                        } else {
                            s.preview
                        };
                        app::Picked {
                            note: if s.pinned {
                                "pinned".to_string()
                            } else {
                                String::new()
                            },
                            id: s.id,
                            title: s.title,
                            ago: app::ago(s.updated_ms),
                            messages: s.messages,
                            preview,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(UiEvent::Sessions(listed));
    });
}

/// `#2354`: point the read-out at the route now in force.
///
/// `/reasoning` and the effort line both build their sentences from these two facts — the address
/// decides which off switch a level becomes (`#2103`), and the control decides what the level
/// resolves to — so a `/route` or a `/model` that moves the session to another endpoint has to move
/// them too. Both were written once at startup and never again, so the screen kept describing the
/// lane the interface had opened on.
fn adopt_route(
    app: &mut App,
    routes: &[eclipse_core::router::RouteInfo],
    control: Option<eclipse_core::provider::Reasoning>,
) {
    if let Some(first) = routes.first() {
        app.status.endpoint = crate::endpoint_short(&first.endpoint);
    }
    app.reasoning_control = control;
}

/// The `RouteInfo` of one named route, from every route this agent knows (`#2655`).
///
/// `adopt_route` takes a slice and reads `.first()`, so the TUI used to hand it `route_infos()` —
/// the lane's pick, not the pin just written to `sessions.db` (a pin is in force inside a run and
/// nowhere else). This is the lookup: the named route, or nothing when the name is empty (a model
/// pick with no route keeps whatever the lane has).
fn pinned_route_infos(
    agent: &eclipse_core::runtime::Agent,
    name: &str,
) -> Vec<eclipse_core::router::RouteInfo> {
    if name.is_empty() {
        return agent.route_infos();
    }
    match agent.route_infos_all().into_iter().find(|r| r.name == name) {
        Some(route) => vec![route],
        None => Vec::new(),
    }
}

/// Use `name` from the next turn on. One implementation for the menu and for typing it, so the
/// two cannot disagree about what a switch does or what it says.
///
/// `#2426`: the pick belongs to the conversation the interface is on, so it is written as that
/// session's pin — a row in `sessions.db` that survives a restart and that a `/new` conversation
/// does not inherit. A pick before the first turn allocates the session id the run will use, so a
/// pick in the welcome pane is that conversation's too rather than the lane default — which every
/// conversation shared and a restart dropped (audit of `#2426`).
fn apply_model(l: &Loop, app: &mut App, name: String, route: Option<&str>, model: &mut String) {
    // `#2426` audit: the route is pinned with the model, in the one `pin_session` call below. It
    // used to be set on the *lane* first — so a TUI pick with a route moved the lane route and
    // cleared the lane model, which the next `/new` inherited. `pin_session` proves the route and
    // the model together, and the route is what the model is validated against.
    if let Some(route) = route {
        if !l.agent.route_infos_all().iter().any(|r| r.name == route) {
            app.note(
                NoteKind::Warn,
                // `#3059`: "lane" is this codebase's word, not one a person reads.
                format!("unknown route `{route}`"),
            );
            return;
        }
        // `#2655`: the adopt goes in the `Ok(_)` arm below, after the pin landed. Calling it here
        // wrote the lane's endpoint and control into the status before the pin was even attempted,
        // so a refused pin still moved the readout — and an accepted one left it on the old lane.
    }
    if name == *model && route.is_none() {
        app.note(NoteKind::Info, format!("model: {name} — already in use"));
        return;
    }
    // `#2426`: with a session in hand the pick is that session's pin; `pin_session` proves the
    // route and the model exactly as `set_model` does, so a name the endpoint refuses fails here.
    //
    // A pick before the first turn is still a pick for *this conversation*: the run allocates the
    // session id at submit time, so one that is allocated here is the same row the run will use
    // (`#2426` audit). Without it the pick went to the lane default — lane-wide, in-memory, and
    // inherited by the next `/new`, which is the bug this issue is.
    if app.session.is_none() {
        let id = l.agent.store().new_id();
        // `#2567`: the row the pin is written on has to exist. A pick before the first turn used to
        // mint an id and then fail in `save_session_pin` with "no such session", losing the pick
        // while the composer kept the id — creating the row is what a first message does, so the
        // session the run will use is the one the pin belongs to.
        if let Err(e) = l.agent.store().ensure_row(&id) {
            app.note(NoteKind::Warn, format!("{e:#}"));
            return;
        }
        app.session = Some(id.clone());
        app.status.session = Some(id);
    }
    let pinned = match app.session.as_deref() {
        Some(id) => l.agent.pin_session_from("tui", id, route, Some(&name)),
        None => unreachable!("the block above just made sure there is a session"),
    };
    match pinned {
        Ok(_) => {
            *model = name.clone();
            app.set_model_name(&name);
            // `#2655`: the pin landed, so the endpoint and the effort readout follow *it* — not
            // `route_infos()`, which answers for the lane's pick the pin just replaced.
            adopt_route(
                app,
                &pinned_route_infos(&l.agent, route.unwrap_or_default()),
                l.agent.reasoning_control_for_target(route, Some(&name)),
            );
            let where_ = match route {
                Some(route) => format!("provider: {route}, model: {name}"),
                None => format!("model: {name}"),
            };
            let scope = match app.session.as_deref() {
                Some(_) => {
                    "this session only — it survives a restart, and a new session starts on \
                            the configured default; the configuration file is unchanged"
                }
                None => "this session only; the configuration file is unchanged",
            };
            app.note(NoteKind::Info, format!("{where_} — {scope}"));
        }
        Err(e) => app.note(NoteKind::Warn, format!("{e:#}")),
    }
}

/// The route that has to travel with a model picked from the list of `route`, or `None` when the
/// address already in force serves it (`#718`).
///
/// A row in the provider step names an *endpoint*; the model list behind it is that endpoint's. If
/// that address is the one the next turn already goes to, the model moves and the route does not —
/// `/model` must not pin a lane as a side effect of choosing a name. A different address is a real
/// move, and the model can only be served there, so the route comes with it.
fn route_to_pin(
    infos: &[eclipse_core::router::RouteInfo],
    route: Option<String>,
) -> Option<String> {
    let route = route?;
    let endpoint = |name: &str| {
        infos
            .iter()
            .find(|i| i.name == name)
            .map(|i| i.endpoint.trim_end_matches('/').to_string())
    };
    let first = infos.first()?;
    match endpoint(&route) {
        Some(want) if want != first.endpoint.trim_end_matches('/') => Some(route),
        _ => None,
    }
}

/// `/route [name]` (`#718`): pin this session to a lane, or say which lane it is on.
///
/// The verb that owns the decision `/model` used to make by accident. With no argument it answers
/// with the lane in force and what depends on it; with one it moves there, drops the model
/// override that belonged to the old endpoint, and says the same thing about the new one.
///
/// `#2426`: the move is this conversation's pin, the same row `/model` writes — a lane-wide slot
/// would be inherited by whatever session the interface opened next and lost at the next restart.
fn pin_route(l: &Loop, app: &mut App, arg: &str, model: &mut String) {
    let arg = arg.trim();
    if !arg.is_empty() {
        // `pin_session` proves the route and clears the model that belonged to the old endpoint,
        // exactly as `set_route` does. `#2426` audit: a `/route` before the first turn is this
        // conversation's pin too, so the session row is minted here rather than falling back to
        // the lane slot — which every conversation shared and a restart dropped.
        if app.session.is_none() {
            let id = l.agent.store().new_id();
            // `#2567`: the row has to exist before the pin is written — `/route` before the first
            // turn failed the same way `/model` did.
            if let Err(e) = l.agent.store().ensure_row(&id) {
                app.note(NoteKind::Warn, format!("{e:#}"));
                return;
            }
            app.session = Some(id.clone());
            app.status.session = Some(id);
        }
        let moved = match app.session.as_deref() {
            Some(id) => l
                .agent
                .pin_session_from("tui", id, Some(arg), None)
                .map(|_| ()),
            None => unreachable!("the block above just made sure there is a session"),
        };
        if let Err(e) = moved {
            app.note(NoteKind::Warn, format!("{e:#}"));
            return;
        }
        // `#2354`: `/reasoning` answers with the off switch and the default of the lane in force,
        // and this is the second way of moving lanes.
        //
        // `#2655`: `route_infos()` and `reasoning_control()` both resolve the *lane's* pick — the
        // pin just written to `sessions.db` is not in force outside a run, so the endpoint and the
        // effort readout described the route the person had just moved off. Ask for the pinned
        // route's own `RouteInfo` and its control instead.
        adopt_route(
            app,
            &pinned_route_infos(&l.agent, arg),
            l.agent.reasoning_control_for_target(Some(arg), None),
        );
        // The model chosen for the old endpoint went with the route: say which one answers now.
        // `#2426`: read it off the route that was pinned, not `model()` — a pin lives in the store
        // and is not in force outside a run, so `model()` here would name the lane default the
        // pin just replaced.
        let now = l
            .agent
            .route_infos_all()
            .into_iter()
            .find(|r| r.name == arg)
            .map(|r| r.model)
            .or_else(|| l.agent.model());
        if let Some(now) = now {
            *model = now.clone();
            app.set_model_name(&now);
        }
    }
    let Some(line) = route_line(&l.agent, app.session.as_deref()) else {
        app.note(
            NoteKind::Warn,
            "this agent has no route chain: there is no lane to pin".to_string(),
        );
        return;
    };
    app.note(
        NoteKind::Info,
        if arg.is_empty() {
            line
        } else {
            format!("{line} — this session only; the configuration file is unchanged")
        },
    );
}

/// One readout for `/route`, built from the same role table `/status` and `config show` print, so
/// the three cannot disagree about which lane a job goes to.
fn route_line(agent: &eclipse_core::runtime::Agent, session: Option<&str>) -> Option<String> {
    let infos = agent.route_infos_all();
    // `#2426`: a session's route pin is a row in the store, not the agent's slot — reading the slot
    // here reported "the first hop of the chain" for a session that pinned a lane.
    let pin = session
        .filter(|s| !s.trim().is_empty())
        .and_then(|id| agent.session_pin(id))
        .and_then(|p| p.route);
    let pinned = pin.or_else(|| agent.pinned_route());
    let first = match pinned
        .as_deref()
        .and_then(|name| infos.iter().find(|i| i.name == name))
    {
        Some(named) => named,
        None => infos.first()?,
    };
    let mut line = format!(
        "route: {} — {} · model {}",
        first.label_line(),
        first.endpoint,
        first.model
    );
    let roles = agent.roles();
    let users: Vec<&str> = roles
        .iter()
        .filter(|r| r.route == first.name)
        .map(|r| r.role)
        .collect();
    match (pinned.is_some(), users.is_empty()) {
        (true, _) => line.push_str(" · pinned: every role and the next turn go through it"),
        (false, false) => line.push_str(&format!(" · used by: {}", users.join(", "))),
        (false, true) => line.push_str(" · the first hop of the chain; no role of its own"),
    }
    Some(line)
}

/// `/model` and `/model <n|name>`: ask the endpoint, or switch to what it already told us.
///
/// The first step counts *endpoints*, not chain members (`#718`). A `fallback` hop and a
/// `delegate` lane are routes on a box a person already named; offering each of them as a
/// provider is a question with one answer, and choosing one of them silently pinned the session
/// to that lane. One endpoint, or one endpoint with two lanes on it, goes straight to the list.
fn ask_models(l: &Loop, app: &mut App, arg: &str, model: &mut String) {
    if arg.is_empty() {
        let infos = l.agent.route_infos_all();
        let providers = eclipse_core::router::providers(&infos);
        // `current` follows the pin, not a model name: with two lanes on one endpoint and the same
        // model on both, whichever row came first would wear the word.
        //
        // `#2656`: and the pin is the session's row in `sessions.db`, which is what `route_line`
        // reads — `pinned_route()` is the in-memory lane slot, so after `/route <name>` the picker
        // marked the *lane's* provider as current. The lane slot is the fallback when there is no
        // session in hand.
        let current = app
            .session
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .and_then(|id| l.agent.session_pin(id))
            .and_then(|p| p.route)
            .or_else(|| l.agent.pinned_route())
            .or_else(|| infos.first().map(|r| r.name.clone()));
        if app.open_provider_step(&providers, current.as_deref()) {
            return;
        }
        ask_models_from(l, app, None);
        return;
    }
    let Some(name) = app.resolve_model(arg) else {
        app.note(
            NoteKind::Warn,
            format!(
                "`{arg}` is not in the list; /model with no argument opens it, and \
                 /model <number or name> picks from it"
            ),
        );
        return;
    };
    apply_model(l, app, name, None, model);
}

/// Ask one route what it serves, or the selected one when `route` is `None`.
fn ask_models_from(l: &Loop, app: &mut App, route: Option<String>) {
    begin_models_note(app, &route);
    app.listing_models = true;
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    l.handle.spawn(async move {
        let listed = agent
            .list_models_for(route.as_deref())
            .await
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(UiEvent::Models(route, listed));
    });
}

/// Ask the endpoint what the model now in use can hold, after `/model` moved to a different one.
///
/// A stated `[context] window_tokens` is the one thing a probe cannot improve on, so that is what
/// skips it. A *pinned rail* does not skip it (`#1304`): the rail decides when compaction runs, and
/// the window decides what the bar is a share of, so a rail at the window still needs the window
/// to say `100% of it` rather than guessing.
fn reprobe_budget(l: &Loop, session: Option<&str>) {
    if l.agent.context_window_is_stated() {
        return;
    }
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    let pinned = session.map(str::to_string);
    l.handle.spawn(async move {
        // `#2425` audit: the pin is a store row outside a run, so the probe has to name the pinned
        // route and model, and record the answer under that model rather than the lane's.
        let window = match pinned.as_deref() {
            Some(id) => {
                agent
                    .advertised_context_window_for(id, std::time::Duration::from_secs(2))
                    .await
            }
            None => {
                agent
                    .advertised_context_window(std::time::Duration::from_secs(2))
                    .await
            }
        };
        // A failed probe leaves the readout alone rather than inventing a window.
        let seen = window.map(|w| {
            match pinned.as_deref() {
                Some(id) => agent.set_advertised_window_for(id, w),
                None => agent.set_advertised_window(w),
            }
            // `[context] window_tokens`, when it is set, is what this process will actually
            // use, so that is what the readout must show even when the endpoint said something
            // else.
            agent.context_window()
        });
        let _ = tx.send(UiEvent::Budget {
            window: seen.unwrap_or(0),
            budget: agent.context_budget(),
        });
    });
}

/// The reader thread: terminal events in, [`UiEvent`] out. Ends when the loop is gone.
fn spawn_input(tx: Sender<UiEvent>) {
    std::thread::spawn(move || loop {
        match event::poll(Duration::from_millis(90)) {
            Ok(true) => match event::read() {
                Ok(event::Event::Key(k)) => {
                    if tx.send(UiEvent::Key(k)).is_err() {
                        break;
                    }
                }
                Ok(event::Event::Paste(s)) => {
                    if tx.send(UiEvent::Paste(s)).is_err() {
                        break;
                    }
                }
                // `#870`: a resize cannot wait for the next key. Nothing here redraws on its own
                // while the prompt is idle, so the reflowed live region stayed garbled until a key
                // arrived. The loop repaints on this event.
                Ok(event::Event::Resize(_, _)) => {
                    if tx.send(UiEvent::Resized).is_err() {
                        break;
                    }
                }
                // A mouse report can still arrive — a terminal that re-enabled reporting itself,
                // say — and there is nothing for it to mean here: the pointer is the terminal's.
                Ok(_) => {}
                // `#413`: crossterm failed, so this thread is done and no key will ever arrive
                // again. Tell the loop rather than leaving it to spin: it holds a sender of its
                // own, so it will never see `Disconnected`.
                Err(_) => {
                    let _ = tx.send(UiEvent::Quit);
                    break;
                }
            },
            Ok(false) => {
                if tx.send(UiEvent::Tick).is_err() {
                    break;
                }
            }
            Err(_) => {
                let _ = tx.send(UiEvent::Quit);
                break;
            }
        }
    });
}

/// One key, one decision. Anything that needs the loop (sending, cancelling) comes back
/// as an [`Action`] rather than being done here.
pub fn act(app: &mut App, key: KeyEvent) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // `#714`: a question owns the keyboard the way an approval does, and comes first because only
    // one of them can be up. The typed line takes every printable key — a label that begins with
    // `e` must be typeable — and escape leaves the line rather than the question.
    // `#2407`: the masked secret prompt owns the keyboard first — the call is stopped on it, and
    // the typed line is never echoed.
    if app.overlay() == Overlay::Secret {
        match key.code {
            KeyCode::Char('c') if ctrl => {
                app.answer_secret(eclipse_core::question::SecretAnswer::Declined(
                    "ctrl-c was pressed in the password prompt".to_string(),
                ));
                return Action::CancelRun;
            }
            KeyCode::Char('d') if ctrl => {
                app.answer_secret(eclipse_core::question::SecretAnswer::Declined(
                    "ctrl-d was pressed in the password prompt".to_string(),
                ));
                return Action::Quit;
            }
            KeyCode::Esc => {
                app.answer_secret(eclipse_core::question::SecretAnswer::Declined(
                    "escape was pressed in the password prompt".to_string(),
                ));
            }
            KeyCode::Enter => {
                // The password is taken exactly as typed — trimming it would break a password
                // that starts or ends with a space.
                let text = app
                    .secret
                    .as_ref()
                    .map(|s| s.text.clone())
                    .unwrap_or_default();
                if text.is_empty() {
                    app.answer_secret(eclipse_core::question::SecretAnswer::Declined(
                        "nothing was typed in the password prompt".to_string(),
                    ));
                } else {
                    app.answer_secret(eclipse_core::question::SecretAnswer::Answered(text));
                }
            }
            KeyCode::Backspace => {
                if let Some(s) = app.secret.as_mut() {
                    s.text.pop();
                }
            }
            KeyCode::Char(c)
                if !ctrl
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                if let Some(s) = app.secret.as_mut() {
                    s.text.push(c);
                }
            }
            _ => {}
        }
        return Action::None;
    }

    if app.overlay() == Overlay::Question {
        // `#1414`: the two control keys mean here what they mean everywhere else — refuse this and
        // stop the run, or leave. A question used to swallow both, so a person at a modal had to
        // find Escape before anything could be cancelled; that is the hole `#870` closed at an
        // approval card, one overlay over. The question is declined on the way out (the card is a
        // request nobody answered), which is what Escape does.
        match key.code {
            KeyCode::Char('c') if ctrl => {
                app.answer_asking(eclipse_core::question::Answer::Declined(
                    "ctrl-c was pressed in the panel".to_string(),
                ));
                return Action::CancelRun;
            }
            KeyCode::Char('d') if ctrl => {
                app.answer_asking(eclipse_core::question::Answer::Declined(
                    "ctrl-d was pressed in the panel".to_string(),
                ));
                return Action::Quit;
            }
            _ => {}
        }
        let typing = app.asking.as_ref().is_some_and(|a| a.text.is_some());
        if typing {
            match key.code {
                KeyCode::Esc => {
                    if let Some(a) = app.asking.as_mut() {
                        a.text = None;
                    }
                }
                KeyCode::Enter => {
                    if let Some(answer) = app.asking.as_ref().and_then(|a| a.answer()) {
                        app.answer_asking(answer);
                    }
                }
                KeyCode::Backspace => {
                    if let Some(text) = app.asking.as_mut().and_then(|a| a.text.as_mut()) {
                        text.pop();
                    }
                }
                // `#870`: `ESC <char>` and Alt+<char> arrive as `KeyModifiers::ALT`. Typing them
                // into the box put the escape sequence's letter in a person's answer.
                KeyCode::Char(c)
                    if !ctrl
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control() =>
                {
                    if let Some(text) = app.asking.as_mut().and_then(|a| a.text.as_mut()) {
                        text.push(c);
                    }
                }
                _ => {}
            }
            return Action::None;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                if let Some(a) = app.asking.as_mut() {
                    a.move_by(-1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                if let Some(a) = app.asking.as_mut() {
                    a.move_by(1);
                }
            }
            // `e` is the free-text row, and it is offered before the cursor is used: the model's
            // options are a suggestion, and the person's words are the answer.
            KeyCode::Char('e') | KeyCode::Char('E') => {
                if let Some(a) = app.asking.as_mut() {
                    a.text = Some(String::new());
                    // `#3034`: the printable-character arm below already moves the cursor onto the
                    // row being typed into, so `e` moved it too — otherwise the typed answer was
                    // drawn on a row of its own and the box overflowed by that line.
                    a.at = a.decline_row();
                }
            }
            KeyCode::Enter => {
                let toggled = app
                    .asking
                    .as_ref()
                    .is_some_and(|a| a.asked.multi && a.at < a.asked.options.len());
                if toggled {
                    if let Some(a) = app.asking.as_mut() {
                        a.toggle();
                    }
                } else if let Some(answer) = app.asking.as_ref().and_then(|a| a.answer()) {
                    app.answer_asking(answer);
                }
            }
            KeyCode::Esc => {
                app.answer_asking(eclipse_core::question::Answer::Declined(
                    "escape was pressed in the panel".to_string(),
                ));
            }
            KeyCode::Char(c @ '1'..='9') => {
                if let Some(a) = app.asking.as_mut() {
                    // Jumping to a row is a jump, not an answer: the digits are printed on the
                    // rows so a person can reach one without counting arrows.
                    a.jump(c.to_digit(10).unwrap_or(1) as usize);
                }
            }
            // `#2920`: any other printable key opens the free-text row and *keeps the character*.
            // It used to fall into `_ => {}` — silently dropped until the letter `e` happened to
            // turn up in the sentence, at which point the box opened with everything before it
            // already gone: typing `custom_region_eu` submitted `gion_eu`. A question is a request
            // for an answer, so a person who starts typing is answering; the key that starts it is
            // the first character of that answer, not a keystroke lost on the floor. `e` above
            // stays a pure opener, because it is the one the keys line promises and it has to be
            // reachable for an answer that begins with `e` (`e` then `east`).
            KeyCode::Char(c)
                if !ctrl
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                if let Some(a) = app.asking.as_mut() {
                    a.text = Some(c.to_string());
                    // The typed line is the decline row (`view`), so the cursor has to be on it or
                    // the first character would be typed into a row nobody is looking at.
                    a.at = a.decline_row();
                }
            }
            _ => {}
        }
        return Action::None;
    }

    // `#1462`: `/new` asked, and the answer to it owns the keyboard until it has one. Esc is
    // Cancel — a modal you cannot leave with Esc is a trap — and so is Enter on the second row.
    if app.overlay() == Overlay::NewSession {
        match key.code {
            KeyCode::Esc => app.confirm_new = None,
            // `#1008`: a control key is a refusal, not a letter. The modal goes, and the key keeps
            // the meaning it has everywhere else — the rule the approval card already follows.
            KeyCode::Char('c') if ctrl => {
                app.confirm_new = None;
                return Action::CancelRun;
            }
            KeyCode::Char('d') if ctrl => {
                app.confirm_new = None;
                return Action::Quit;
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                if let Some(card) = app.confirm_new.as_mut() {
                    card.move_by(-1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                if let Some(card) = app.confirm_new.as_mut() {
                    card.move_by(1);
                }
            }
            KeyCode::Enter => {
                let start = app.confirm_new.as_ref().map(|c| c.start).unwrap_or(false);
                if start {
                    // Marked, not cleared: `command` takes it, and the mark is what tells the
                    // answer apart from a second `/new` typed while the modal was up.
                    if let Some(card) = app.confirm_new.as_mut() {
                        card.answered = true;
                    }
                    return Action::Command("/new".into());
                }
                // Enter on Cancel: the session, its transcript and its flare rows are untouched,
                // and the modal is the only thing that goes.
                app.confirm_new = None;
            }
            // Everything else is a key that would have been typed into the composer behind the
            // modal, which is not on screen — swallowed rather than inserted.
            _ => {}
        }
        return Action::None;
    }

    // An approval owns the keyboard while it is up: a stray key must not answer it. It comes
    // before the session list and the command list, and neither opens over it.
    if app.overlay() == Overlay::Approval {
        // `#855`/`#996`: a key typed in the first moments of a card's life belongs to the sentence
        // the person was writing. The window gated the letters and digits but not the cursor keys,
        // so a `k` in a steer moved the choice off Deny and the Enter that sent the steer confirmed
        // it. Movement waits for the card to settle too.
        if !app.approval.as_ref().is_some_and(|a| a.settled()) {
            // Esc and Enter still mean "no" and the cursor has not moved, so they stay live —
            // and so do Ctrl-C and Ctrl-D, which are a refusal and a quit everywhere else in the
            // interface (`#1008`: the window swallowed both, so a person pressing Ctrl-C at a card
            // that had just appeared cancelled nothing).
            let live = matches!(key.code, KeyCode::Esc | KeyCode::Enter)
                || (ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')));
            if !live {
                // Everything else belongs to the sentence being written. Movement is swallowed
                // rather than typed into it (`#996`), and an Alt sequence is not a letter (`#870`).
                // `#2077`: it goes in at the cursor, the way typing does — pushed onto `input`, a
                // letter landed at the end of a line whose cursor was in the middle of it.
                if let KeyCode::Char(c) = key.code {
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                    {
                        app.insert(c);
                    }
                }
                return Action::None;
            }
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                if let Some(a) = app.approval.as_mut() {
                    a.move_by(-1);
                }
                return Action::None;
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                if let Some(a) = app.approval.as_mut() {
                    a.move_by(1);
                }
                return Action::None;
            }
            KeyCode::Enter => {
                if let Some(choice) = app.pending_choice() {
                    app.answer_approval(choice);
                }
                return Action::None;
            }
            // `#855`: a letter or digit typed in the first moments of a card's life belongs to the
            // sentence the person was writing, not to a card they have not seen yet. It goes into
            // the composer, where the steer it was meant to be is still there once the card is
            // answered. Esc and Enter stay live: both mean "no" by default.
            KeyCode::Char(c @ ('1' | '2' | '3' | '4' | 'y' | 'Y' | 'n' | 'N'))
                if !app.approval.as_ref().is_some_and(|a| a.settled()) =>
            {
                app.input.push(c);
                return Action::None;
            }
            // `#995`: the answer arms matched the character alone, so Ctrl-Y (yank), Alt-Y (an Esc
            // prefix) and Alt-2 answered the card. A stray key must not be an answer.
            KeyCode::Char('1')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.answer_approval(Choice::Once);
                return Action::None;
            }
            KeyCode::Char('2')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.answer_approval(Choice::Session);
                return Action::None;
            }
            KeyCode::Char('3')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                // `#2996`: the rows are numbered in the order the card draws them, so `3` is the
                // fourth answer now that there is one, and the refusal is `4`.
                app.answer_approval(Choice::Always);
                return Action::None;
            }
            KeyCode::Char('4')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.answer_approval(Choice::Deny);
                return Action::None;
            }
            KeyCode::Char('y') | KeyCode::Char('Y')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.answer_approval(Choice::Once);
                return Action::None;
            }
            KeyCode::Char('n') | KeyCode::Char('N')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.answer_approval(Choice::Deny);
                return Action::None;
            }
            KeyCode::Esc => {
                app.answer_approval(Choice::Deny);
                return Action::None;
            }
            // `#870`: the modal used to swallow these. Ctrl+C means the same thing here as
            // everywhere else in the interface: refuse the call and stop the run.
            KeyCode::Char('c') if ctrl => {
                app.answer_approval(Choice::Deny);
                return Action::CancelRun;
            }
            KeyCode::Char('d') if ctrl => {
                app.answer_approval(Choice::Deny);
                return Action::Quit;
            }
            // Type-ahead is not dropped: every other printable key lands in the composer, so the
            // words typed at a card are still there to send once it is answered — at the cursor,
            // like every other keystroke (`#2077`).
            KeyCode::Char(c)
                if !c.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.insert(c);
                return Action::None;
            }
            _ => return Action::None,
        }
    }

    // `#2925`: the help page owns the keyboard while it is up — it is a window over a text that
    // does not fit the frame, and every key that moves it would otherwise land in the composer
    // behind it. Esc closes, and the quit keys quit, as they do on any list.
    if app.overlay() == Overlay::Help {
        match key.code {
            KeyCode::Char('c') if ctrl => {
                app.help = None;
                return Action::CancelRun;
            }
            KeyCode::Char('d') if ctrl => {
                app.help = None;
                return Action::Quit;
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                app.help = None;
                return Action::None;
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                if let Some(h) = app.help.as_mut() {
                    h.move_by(-1);
                }
                return Action::None;
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                if let Some(h) = app.help.as_mut() {
                    h.move_by(1);
                }
                return Action::None;
            }
            // A pageful is the window the page is drawn in, so `PageUp`/`PageDown` move by exactly
            // what the reader can see. `Home`/`End` go to the ends, which is what the audit tried
            // and found dead.
            KeyCode::PageUp => {
                if let Some(h) = app.help.as_mut() {
                    let page = h.rows as isize;
                    h.move_by(-page);
                }
                return Action::None;
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if let Some(h) = app.help.as_mut() {
                    let page = h.rows as isize;
                    h.move_by(page);
                }
                return Action::None;
            }
            KeyCode::Home | KeyCode::Char('g') => {
                if let Some(h) = app.help.as_mut() {
                    h.top = 0;
                }
                return Action::None;
            }
            KeyCode::End | KeyCode::Char('G') => {
                if let Some(h) = app.help.as_mut() {
                    let end = h.lines.len().saturating_sub(h.rows);
                    h.top = end;
                }
                return Action::None;
            }
            _ => {}
        }
        return Action::None;
    }

    // The session list owns the keyboard while it is up, for the same reason an approval does:
    // a stray key must not switch the session out from under a person.
    //
    // Every printable key narrows the list, so `j` and `k` type rather than move — arrows and Tab
    // are the movement keys here, because a filter you cannot type "json" into is not a filter.
    if app.overlay() == Overlay::Picker {
        // `#1414`: a list does not keep the quit keys either. Escape closes it, so these close it
        // too — and then mean what they mean everywhere else rather than nothing at all.
        match key.code {
            KeyCode::Char('c') if ctrl => {
                app.picker = None;
                return Action::CancelRun;
            }
            KeyCode::Char('d') if ctrl => {
                app.picker = None;
                return Action::Quit;
            }
            _ => {}
        }
        match key.code {
            KeyCode::Up | KeyCode::BackTab => {
                if let Some(p) = app.picker.as_mut() {
                    p.move_by(-1);
                }
                return Action::None;
            }
            KeyCode::Down | KeyCode::Tab => {
                if let Some(p) = app.picker.as_mut() {
                    p.move_by(1);
                }
                return Action::None;
            }
            // Shift is not a reason to refuse a character: it is how an uppercase letter arrives,
            // and some terminals report it on plain ones too. Control and Alt still belong to the
            // interface, so they fall through to the keys below.
            KeyCode::Char(c)
                if !c.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(p) = app.picker.as_mut() {
                    p.type_char(c);
                }
                return Action::None;
            }
            KeyCode::Backspace => {
                // Nothing left to delete closes the list, which is where a reader's finger takes
                // them after emptying a search box.
                let still_open = match app.picker.as_mut() {
                    Some(p) => p.backspace(),
                    None => false,
                };
                if !still_open {
                    // `#3028`: an emptied filter on the second `/model` step steps back to the
                    // provider list rather than closing the whole picker.
                    app.close_or_back_picker();
                }
                return Action::None;
            }
            KeyCode::Enter => {
                let chosen = app
                    .picker
                    .as_ref()
                    .map(|p| (p.kind, p.current().cloned()))
                    .and_then(|(kind, item)| item.map(|i| (kind, i)));
                return match chosen {
                    // A task is a session: opening it reads that transcript, whether the run
                    // behind it is still writing or long finished.
                    Some((
                        app::PickerKind::Sessions
                        | app::PickerKind::Tasks
                        | app::PickerKind::Children,
                        item,
                    )) => {
                        // `#3036`: the list holds the keyboard and draws over the transcript, so
                        // leaving it open over the refusal (a run in flight) or the load error
                        // hid the very note that said what went wrong — enter looked ignored.
                        // Every other kind closes here; this one does too, and the note lands
                        // where it can be read.
                        app.picker = None;
                        Action::Resume(item.id)
                    }
                    // The list closes here; switching the model is the loop's job, because it
                    // holds the agent.
                    // Step one: the route names the next list, so the menu closes and a request
                    // goes out for what that endpoint serves.
                    Some((app::PickerKind::Provider, item)) => {
                        // `#3028`: the provider list is kept whole while the models are fetched,
                        // so esc from the model list returns to it — same rows, same cursor,
                        // same filter — instead of closing `/model` and making the reader
                        // type it again.
                        app.pending_provider_picker = app.picker.take();
                        Action::PickProvider(item.id)
                    }
                    Some((app::PickerKind::Model, item)) => {
                        // The route the list came from travels with the choice: `None` when there
                        // was only one to ask.
                        let route = app.picker.as_ref().and_then(|p| p.route.clone());
                        app.picker = None;
                        Action::PickModel(item.id, route)
                    }
                    None => Action::None,
                };
            }
            KeyCode::Esc => {
                // First press clears the query, second steps back or closes: undoing a typo
                // should not throw away the list you were reading (`#3028`: and on the model
                // list it steps back to the providers instead of closing `/model`).
                let cleared = app
                    .picker
                    .as_mut()
                    .map(|p| p.clear_query())
                    .unwrap_or(false);
                if !cleared {
                    app.close_or_back_picker();
                }
                return Action::None;
            }
            _ => return Action::None,
        }
    }

    // The command list takes only the keys that mean something to it. Everything else closes
    // it and goes on to the line, so it can never trap a key the editor would have handled.
    //
    // Not `j`/`k` (#610): they are letters before they are motions, and a menu open on `/tas`
    // ate the `k` and became `/tass`. The arrows and `Tab`/`Shift-Tab` are the motions here; the
    // picker gives up its letters for the same reason.
    if app.overlay() == Overlay::Menu {
        match key.code {
            KeyCode::Up | KeyCode::BackTab => {
                if let Some(m) = app.menu.as_mut() {
                    m.move_by(-1);
                }
                return Action::None;
            }
            KeyCode::Down => {
                if let Some(m) = app.menu.as_mut() {
                    m.move_by(1);
                }
                return Action::None;
            }
            KeyCode::Tab => {
                // `#3055`: with no match there is nothing to accept, and accepting anyway left
                // the invalid word to be submitted — the footer offers only `esc close`.
                if app.menu.as_ref().is_some_and(|m| !m.items.is_empty()) {
                    app.accept_menu();
                }
                return Action::None;
            }
            // Accept, then fall through to the Enter below: running it is exactly what typing
            // the command and pressing Enter does — but only when there is a match to accept.
            // `#3055`: `enter` on a menu that matched nothing submitted the typo instead.
            KeyCode::Enter => {
                if app.menu.as_ref().is_some_and(|m| !m.items.is_empty()) {
                    app.accept_menu()
                } else {
                    return Action::None;
                }
            }
            KeyCode::Esc => {
                // The one keystroke that means "I do not want this", and the only thing that
                // outlasts it is the line being committed or killed (#253).
                app.menu = None;
                app.menu_dismissed = true;
                return Action::None;
            }
            // `#3062`: a control character is not text. `Ctrl+Q` (or any byte with no modifier flag a
            // terminal failed to set) reached `app.insert` and put a `\x07` in the middle of the
            // line, where it drew as nothing and was sent to the model as part of the prompt.
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.insert(ch);
                app.refilter_menu();
                return Action::None;
            }
            // `#1008`: an Alt sequence reached the line from here, so `Esc <letter>` typed a letter
            // into a command word — the one path into the composer that a modifier could reach
            // (#870 closed the others). It is an escape prefix, not a decision: the menu stays.
            KeyCode::Char(_) if key.modifiers.contains(KeyModifiers::ALT) => return Action::None,
            KeyCode::Backspace => {
                app.backspace();
                app.refilter_menu();
                return Action::None;
            }
            // `#3055`: these three delete a character like Backspace does, and they closed the
            // menu instead of refiltering it — so editing a command word inside the list threw
            // the list away.
            KeyCode::Delete => {
                app.delete();
                app.refilter_menu();
                return Action::None;
            }
            KeyCode::Char('h') if ctrl => {
                app.backspace();
                app.refilter_menu();
                return Action::None;
            }
            _ => app.menu = None,
        }
    }

    match key.code {
        KeyCode::Char('c') if ctrl => {
            if app.busy() {
                Action::CancelRun
            } else {
                app.kill_line();
                Action::None
            }
        }
        // `#3087`: one running call, not the turn. `Ctrl-X` rather than a plain `x`: while the
        // composer is the live overlay a bare `x` is a character the person is typing, and it is
        // asserted to be `Action::None` there. With nothing running it does nothing at all — the
        // key is not a second kill-the-line.
        KeyCode::Char('x') if ctrl => {
            if app.busy() {
                Action::CancelCall
            } else {
                Action::None
            }
        }
        KeyCode::Char('d') if ctrl => {
            if app.input.is_empty() {
                Action::Quit
            } else {
                app.delete();
                Action::None
            }
        }
        KeyCode::Esc => {
            if app.busy() {
                Action::CancelRun
            } else {
                app.kill_line();
                Action::None
            }
        }
        KeyCode::Enter => {
            // `#646`: Enter while a run is working is no longer swallowed — nor queued behind it
            // as a second run. The loop decides: a run in flight takes the words as a steer, and
            // with nothing running this is the ordinary submit it always was.
            let text = app.take();
            // `#860`: a chip is what the composer draws; the paste behind it is what the line
            // means. Expanding here covers every way a line is consumed — a turn, a steer, a slash
            // command's argument, a `!` line the shell would otherwise be handed `[Pasted #1: …]`.
            let typed = text.trim().to_string();
            let trimmed = app.expand_pastes(&typed);
            if trimmed.is_empty() {
                // A list that is still on its way is not a keystroke that did nothing.
                if app.listing_models {
                    app.note(
                        NoteKind::Info,
                        "still asking the endpoint which models it serves…",
                    );
                }
                return Action::None;
            }
            // `#994`: what the line *is* is decided on what the person typed. A line that begins
            // with a paste chip is a prompt whatever the pasted text starts with — expanding first
            // let a pasted `!cmd` reach the shell, and a pasted `/yolo on` rewrite the config, from
            // a line that was only ever shown to them as `[Pasted #1: 2 line(s)]`.
            let chip_first = app
                .pastes
                .iter()
                .any(|paste| typed.starts_with(&paste.chip));
            if !chip_first {
                if let Some(rest) = typed.strip_prefix('/') {
                    let cmd = format!("/{}", app.expand_pastes(rest));
                    // The paste has been put back into the command, so nothing is left to restore.
                    app.pastes.clear();
                    // Echo the command, the way a shell shows what it ran.
                    app.blocks.push(Block::User(trimmed));
                    return Action::Command(cmd);
                }
            }
            Action::Submit {
                text: trimmed,
                bang: !chip_first,
            }
        }
        // `#2995`: the press the verdict line offers. `c` is the key the dashboard draws on its
        // own Continue control, and it is free here exactly when the offer is up: the newest turn
        // ended at its cap and nothing is running. It sends the constant Telegram's button sends,
        // into this session, as a fresh turn — not a `/retry`, which asks the same question again
        // without saying why.
        KeyCode::Char('c') if !ctrl && app.budget_ended && !app.busy() && app.input.is_empty() => {
            Action::Submit {
                text: eclipse_core::BUDGET_CONTINUE_PROMPT.to_string(),
                bang: false,
            }
        }
        // `#870`: an Alt sequence is not typing. `Esc` followed quickly by a letter is how a
        // terminal sends Alt+<letter>, and it used to insert the letter.
        KeyCode::Char(_) if key.modifiers.contains(KeyModifiers::ALT) => Action::None,
        KeyCode::Char(ch) => {
            if ctrl {
                match ch {
                    'a' => app.home(),
                    'e' => app.end(),
                    // `#1302`: the byte some terminals send for `⌃Backspace` is `^H`, and it used to
                    // fall through to `_ => {}` — the key deleted nothing at all. `#3055`: like
                    // every other edit, it refilters the menu (see the call below the match).
                    'h' => {
                        app.delete_word_left();
                        // `#3055`: this is the `⌃Backspace` byte, so it is an edit like Backspace
                        // and refilters the menu the way the line's other edits do.
                        app.refilter_menu();
                    }
                    'u' => app.kill_line(),
                    // `#3062`: this truncated `app.input` itself, so the paste list, the history
                    // position and the slash menu all went on describing a line that no longer
                    // existed. `kill_to_end` is the same edit with the books kept.
                    'k' => app.kill_to_end(),
                    // `^L` clears an idle screen — the watermark reprint exists for that. Mid-run it
                    // dropped live tool blocks, whose later results then found no block to land in,
                    // so it takes the same guard `/clear` does (`#777`).
                    'l' => {
                        if app.busy() {
                            app.note(
                                NoteKind::Warn,
                                "a run is in flight — /stop it (or esc) before clearing",
                            );
                        } else {
                            app.clear_transcript();
                        }
                    }
                    // Folding reasoning lives here because this is where the control keys are
                    // dispatched; an arm after this one would never be reached. When everything
                    // is already printed there is nothing to open in place, so the next paint
                    // prints the last folded block's reasoning again, below it (#217).
                    't' => {
                        let opening = !app.show_thinking;
                        app.toggle_thinking();
                        // Only on the way open, and only when nothing is left on screen to open:
                        // with a run in flight the block above is still being drawn, and `^T`
                        // can reach it.
                        app.echo = if opening && view::finished_blocks(app) == app.blocks.len() {
                            view::last_folded_printed_reasoning(app)
                        } else {
                            None
                        };
                    }
                    _ => {}
                }
                return Action::None;
            }
            // `#3062`: a control character is not text. A byte the terminal sent with no modifier
            // flag on it — `\x07` for a bell, a `Ctrl`-chord the front did not mark — reached
            // `app.insert` here and put an invisible byte in the middle of the line, which was
            // then sent to the model as part of the prompt. `act`'s other char arms guard this the
            // same way; this was the one a plain keystroke takes.
            if ch.is_control() {
                return Action::None;
            }
            app.insert(ch);
            // The menu is a function of the line: a `/` at the start opens it, every further
            // character filters it, and a line that stops being a command word closes it. That is
            // how a wrong letter stops being fatal (#253).
            app.refilter_menu();
            Action::None
        }
        KeyCode::Tab => {
            app.complete_command();
            Action::None
        }
        KeyCode::Backspace => {
            if ctrl {
                app.delete_word_left();
            } else {
                app.backspace();
            }
            // `#3055`: only a typed character refiltered the menu, so editing the line back into
            // a command word (`/he lp`, delete the space) never reopened it.
            app.refilter_menu();
            Action::None
        }
        KeyCode::Delete => {
            if ctrl {
                app.delete_word_right();
            } else {
                app.delete();
            }
            app.refilter_menu();
            Action::None
        }
        // `#1302`: `⌃←`/`⌃→` are word motions, not the ends of the message. They cross one run of
        // one class and land on the boundary; a paste chip is one unit.
        KeyCode::Left => {
            if ctrl {
                app.move_word_left()
            } else {
                app.move_left()
            }
            Action::None
        }
        KeyCode::Right => {
            if ctrl {
                app.move_word_right()
            } else {
                app.move_right()
            }
            Action::None
        }
        // Home and End belong to the drawn row under the cursor — the composer wraps now, so the
        // row is not the whole message; `⌃A`/`⌃E` are. The transcript above has no viewport to jump
        // around in any more: it is the terminal's scrollback, and the terminal's own keys move
        // through it.
        KeyCode::Home => {
            app.home_row();
            Action::None
        }
        KeyCode::End => {
            app.end_row();
            Action::None
        }
        // `#1302`: `⌃↑`/`⌃↓` walk the rows the prompt wraps onto; plain `↑`/`↓` stay history.
        KeyCode::Up => {
            if ctrl {
                app.move_row_up();
            } else {
                app.earlier();
            }
            Action::None
        }
        KeyCode::Down => {
            if ctrl {
                app.move_row_down();
            } else {
                app.later();
            }
            Action::None
        }
        _ => Action::None,
    }
}

/// Give an open help page the width it is actually drawn at (`#3035`).
///
/// The page used to wrap to the whole frame and be drawn in a box 70% of it wide, so every line
/// lost a third to the `…` cut; and a resize never re-wrapped it, so the lines and the pageful
/// stayed at the size the page was opened at. Both happen here, on every frame.
fn sync_help_width(app: &mut App, frame_width: usize, rows: usize) {
    app.help_width = view::help_inner_width(frame_width);
    app.help_rows = rows;
    if let Some(help) = app.help.as_mut() {
        help.rewrap(app.help_width, app.help_rows);
    }
}

/// Print what has finished, then draw the live region.
///
/// A terminal's scrollback is append-only, so nothing here may be printed twice and nothing may be
/// printed while it is still changing. `stable_line_count` says where the finished lines end, and
/// the watermark in `App` says where printing left off.
fn paint(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> anyhow::Result<()> {
    // `#870`: `/clear` and `^L` ask for the screen to go, not just for the blocks behind it. The
    // wipe happens here, once, because this is the only place that owns the terminal.
    //
    // `#2924`: `terminal.clear()` on an inline viewport clears from the *viewport origin* down —
    // which is the live region and everything under it, i.e. nothing the reader had been reading.
    // The transcript is printed above the viewport, into the ordinary screen, so `/clear` left
    // every line of it in place and looked like a command that did nothing at all. The clear this
    // needs is the one the boot path uses: the visible screen and then home, scrollback untouched.
    if app.wipe {
        app.wipe = false;
        redock(terminal, app)?;
    }
    // Every repaint re-reads the dial (`#264`): `/reasoning high` has to reach the read-out on the
    // same frame it reaches the dial, and there is no other place every path goes through.
    app.refresh_effort();
    let width = terminal.size()?.width as usize;
    // `#1302`: the composer wraps to the pane, and `⌃↑`/`⌃↓`/`Home`/`End` need the same width the
    // painter uses. The painter is the only thing that knows it.
    app.prompt_room = width.saturating_sub(view::PROMPT_GUTTER as usize);
    // `#2925`: the help page wraps to the frame it is drawn in and pages by the rows it can show.
    // The painter is the only thing that knows either, and the page is opened from `act()`.
    // The rows are the **live region's**, not the terminal's: `view::draw` renders the inline
    // viewport, so the page is drawn inside `LIVE_HEIGHT` rows however tall the terminal is — a
    // page that sized itself from the terminal paged by 37 rows in a 13-row frame and never moved.
    // `#3035`: the *inner* width of the box the page is drawn in, not the frame's — the page
    // used to wrap to the whole pane and lose a third of every line to the `…` cut. And the page
    // is re-wrapped here, every frame, so a resize re-flows it instead of keeping the lines of
    // the size it was opened at.
    sync_help_width(
        app,
        width,
        (terminal.size()?.height as usize)
            .min(LIVE_HEIGHT as usize)
            .saturating_sub(3)
            .max(1),
    );
    // What the pane may occupy above the window, with one row for the header printed under it. A
    // pane that asked for more would still be printed, and its top would scroll off the screen.
    // `#870`: a terminal shorter than the live window clips it, so the rows that are really there
    // are what the layout may use.
    let rows = terminal.size()?.height as usize;
    let live_rows = rows.min(LIVE_HEIGHT as usize);
    let room = rows.saturating_sub(live_rows).saturating_sub(1);
    // The watermark is a block count: `^T` and a resize both change how tall the printed part is,
    // and a line count would then point into a transcript rearranged around it — printing again
    // what is already in the scrollback, and later skipping lines nobody saw.
    let finished = view::finished_blocks(app);
    // `#837`: the next slice of a still-growing answer for the scrollback, taken before anything is
    // written so that the borrow of `app.blocks` ends at this binding.
    let hand_over = match view::tail_reply(app) {
        Some((text, false)) => view::tail_chunk(
            app,
            text,
            app.tail_chars,
            width,
            view::live_keep(app, width, live_rows),
        ),
        _ => None,
    };
    if finished > app.printed {
        // `#837`: an answer whose head was handed to the scrollback while it streamed owes only its
        // remainder here. Printed first, and the block then counts as finished, so the range below
        // starts after it instead of printing the whole block a second time.
        let (handed, mut chunk) = {
            match view::tail_reply(app) {
                Some((text, true)) if app.tail_header => {
                    // The remainder, then the rule and the blank line the block renderer would have
                    // drawn after it — the head that carried the name is already in the scrollback.
                    // `#2353`: parsed from the top of the reply, not from the slice, so a cut inside
                    // a fence still draws code.
                    let mut lines = view::reply_fragment(text, app.tail_chars, width);
                    lines.extend(view::reply_close(width));
                    (true, lines)
                }
                _ => (false, Vec::new()),
            }
        };
        // The watermark moves even when nothing is left: the whole answer was handed over, and
        // leaving the block here would print it a second time, whole.
        if handed {
            app.printed += 1;
            app.forget_tail();
        }
        // `#758`: only the blocks being printed are laid out. The prefix is in the scrollback and
        // its height is never needed — `app.printed` and `finished` are block counts, which is why
        // they survive a `^T` or a resize without being recomputed into lines.
        chunk.extend(print_chunk(app, finished, width, room));
        if !chunk.is_empty() {
            let height = chunk.len() as u16;
            terminal.insert_before(height, move |buf| {
                ratatui::widgets::Paragraph::new(ratatui::text::Text::from(chunk))
                    .render(buf.area, buf);
            })?;
        }
    } else if let Some(chunk) = hand_over {
        // `#837`: a turn that streams taller than the window used to be cropped to its last lines
        // for the whole run — nothing scrolled, the head of the answer was unreachable, and then
        // the finished block arrived in one jump. Now the front of the answer leaves the window as
        // it grows, the way a shell's output moves, and the frame the turn ends on is the frame it
        // was already on.
        app.tail_chars = chunk.0;
        app.tail_header = true;
        let height = chunk.1.len() as u16;
        terminal.insert_before(height, move |buf| {
            ratatui::widgets::Paragraph::new(ratatui::text::Text::from(chunk.1))
                .render(buf.area, buf);
        })?;
    }
    // `^T` for history: a block that is already in the scrollback cannot be opened in place, so
    // it is printed again below — a copy under a rule, appended, never an edit of what is above.
    if let Some(index) = app.echo.take() {
        let lines = view::reasoning_echo(app, index, width);
        if !lines.is_empty() {
            let height = lines.len() as u16;
            terminal.insert_before(height, move |buf| {
                ratatui::widgets::Paragraph::new(ratatui::text::Text::from(lines))
                    .render(buf.area, buf);
            })?;
        }
    }
    terminal.draw(|f| view::draw(f, app, app.printed, room))?;
    // `#2923`: this frame put the approval card on the screen, so the keyboard is its own from
    // here — the person can see what they are answering. Without this the card sat on screen
    // for the rest of its 300 ms grace window taking none of the keys, and a `2` typed at the
    // first frame that showed `Allow shell?` went into the composer instead.
    if let Some(card) = app.approval.as_mut() {
        card.mark_painted();
    }
    Ok(())
}

/// How this turn relates to the session: a question, or the last one sent again (#224).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// Becomes a user row in the store and a question in the transcript.
    New,
    /// It is already both. The attempt adds only what it produces — which is what keeps the store
    /// holding one copy of the question however many times the answer was tried.
    Again,
    /// `#646`: it was drawn when it was typed as a steer, and the run reached its end before
    /// reading it. The row is still owed to the store, so the turn is a normal one — only the
    /// transcript block is not drawn twice.
    Echoed,
}

/// The run in flight: the flag `esc` sets and the queue Enter fills (`#646`).
///
/// One struct rather than two locals, because every path that cancels has to drop the queue and
/// every path that starts a run has to arm both. Two variables side by side is two places to
/// forget one of them.
struct Running {
    cancel: Cancel,
    steer: Steer,
    /// `#3087`: the per-call cancel registry this run's calls are registered in — the same one the
    /// run was handed (`RunOptions::calls`). `Ctrl-X` cancels one running row through it.
    calls: eclipse_core::cancel::CallCancels,
}

/// `/model`'s in-progress line (`#2915`), armed so the answer can settle it in place rather than
/// stacking under a row that still says the interface is asking.
fn begin_models_note(app: &mut App, route: &Option<String>) {
    app.note_pending(
        NoteKind::Info,
        match route {
            Some(name) => format!("asking `{name}` which models it serves…"),
            None => "asking the endpoint which models it serves…".to_string(),
        },
    );
}

/// What `/model`'s in-progress line settles to, once the endpoint has answered (`#2915`).
fn settle_models_note(app: &mut App, count: usize) {
    app.settle_pending(
        NoteKind::Info,
        match count {
            0 => "the endpoint named no models".to_string(),
            1 => "1 model served".to_string(),
            n => format!("{n} models served"),
        },
    );
}

/// Take a paste from the terminal, or say why not (`#870`, `#3056`).
///
/// One function so the decision is a value a test can read rather than a chain of `is_some()` tests
/// buried in the event loop: the chain named five of the six modals and had left `Help` out, so a
/// paste landing on the open `/help` page went into the composer behind it. The chain now lives in
/// `Overlay::blocks_paste`, where the `match` makes a new modal a compile error until it decides.
fn take_paste_into(app: &mut App, text: &str) {
    if app.overlay().blocks_paste() {
        app.note(
            NoteKind::Info,
            "a paste arrived while a dialog was open — nothing was inserted",
        );
    } else {
        app.take_paste(text);
    }
}

/// `/resume`'s in-progress line (`#2916`), armed the same way.
fn begin_sessions_note(app: &mut App) {
    app.note_pending(NoteKind::Info, "reading recent sessions…");
}

/// What `/resume`'s in-progress line settles to, once the store has answered (`#2916`).
fn settle_sessions_note(app: &mut App, count: usize) {
    app.settle_pending(
        NoteKind::Info,
        match count {
            0 => "no sessions stored yet".to_string(),
            1 => "1 session stored".to_string(),
            n => format!("{n} sessions stored"),
        },
    );
}

/// What the interface says when a run is stopped, naming any words that went with it.
fn stop_line(dropped: usize) -> String {
    match dropped {
        0 => "stopping…".to_string(),
        1 => "stopping… the 1 message queued for it was dropped".to_string(),
        n => format!("stopping… the {n} messages queued for it were dropped"),
    }
}

/// `#646`: hold words for the run in flight instead of starting a second one behind it.
///
/// The bubble is drawn immediately — the person said it, and the transcript is where they look
/// for confirmation — and the words join the conversation at the run's next iteration boundary,
/// where the model's next request carries them. A refusal (the queue is full, the words are too
/// long) is not drawn at all: the sentence explains, and a bubble that was never read would be a
/// transcript claiming the model was told.
fn steer(app: &mut App, flight: &Running, text: String) {
    // `#3062`: `act` already put the chips back — expanding here a second time searched text that
    // no longer had a chip in it, and a paste whose content happened to contain a chip's wording
    // was replaced again, so the model read something the person never pasted.
    match flight.steer.push(text.clone()) {
        SteerPush::Queued { .. } => {
            // Only now do the chips go: a refusal has to leave the line exactly as it was.
            app.pastes.clear();
            app.history.push(&text);
            app.blocks.push(Block::User(text.clone()));
            app.queued.push(text);
            app.activity = Activity::Requesting;
        }
        SteerPush::Refused(sentence) => {
            app.restore_line(text);
            app.note(NoteKind::Warn, sentence);
        }
    }
}

fn submit(
    l: &Loop,
    app: &mut App,
    running: &mut Option<Running>,
    text: String,
    yolo: &crate::yolo::Yolo,
) {
    submit_as(l, app, running, text, yolo, Sent::New);
}

fn submit_as(
    l: &Loop,
    app: &mut App,
    running: &mut Option<Running>,
    text: String,
    yolo: &crate::yolo::Yolo,
    how: Sent,
) {
    // `#854`: one run per session. Overwriting `running` here lost the live run's cancel and steer
    // and left two loops appending to one history; the commands that get here refuse while busy, so
    // this is the backstop, not the user-facing guard.
    debug_assert!(
        running.is_none(),
        "a run was started while another was in flight"
    );
    if running.is_some() {
        app.note(
            NoteKind::Warn,
            "a run is in flight — /stop it (or esc) before sending again",
        );
        return;
    }
    // `#3062`: the chips are already back — `act` expands the line once, before it decides what
    // the line is. A retry's text comes back from the store already expanded, and the chips it
    // belonged to are long gone; expanding again here was the second pass over text with no chip
    // in it.
    if how == Sent::New {
        app.pastes.clear();
        app.history.push(&text);
        app.blocks.push(Block::User(text.clone()));
    }
    app.running = true;
    // `#2995`: the offer belongs to the turn that made it, so starting any run takes it away —
    // the verdict line must never say "there is more to do" about a turn that is running now.
    app.budget_ended = false;
    app.run_started = Some(std::time::Instant::now());
    app.queued.clear();
    app.activity = Activity::Requesting;
    app.ticks = 0;

    // Fix the id before the run so a failed first turn can be retried in the same session.
    let id = app
        .session
        .get_or_insert_with(|| l.agent.store().new_id())
        .clone();
    app.status.session = Some(id.clone());

    let cancel = Cancel::new();
    // `#646`: the queue this run reads at its boundaries. Kept beside the cancel so Enter can
    // reach it while the run is working, and so `/stop` can drop it.
    let steer = Steer::new();
    // `#3087`: made here, handed to both the run and the `Running` row, so `Ctrl-X` reaches the
    // flag the dispatch is racing.
    let calls = eclipse_core::cancel::CallCancels::new();
    *running = Some(Running {
        cancel: cancel.clone(),
        steer: steer.clone(),
        calls: calls.clone(),
    });

    let agent = Arc::clone(&l.agent);
    // `#825`: the ceiling on a card, read from the same agent every other surface reads it from,
    // so the modal and the browser cannot disagree about how long a person has.
    let approval_timeout = agent.approval_timeout();
    let tx = l.tx.clone();
    let allows = l.allows.clone();
    // `#2996`: the durable grants travel with the session's own — a card answered `Always` has to
    // answer the next call in this same interface, not only the next run.
    let always = l.always.clone();
    // The spawned task owns the switch: it is an `Arc` inside, so this is the same flag the
    // composer flips, not a copy of the value at submit time.
    let yolo = yolo.clone();
    let handle = l.handle.clone();
    handle.spawn(async move {
        let sink = {
            let tx = tx.clone();
            move |e: AgentEvent| {
                let _ = tx.send(UiEvent::Agent(e));
            }
        };
        // Two approvers, one call site: the runtime takes a trait object either way.
        let allow = AllowAll;
        let ask = UiApprover {
            tx: tx.clone(),
            allows,
            always,
            timeout: approval_timeout,
            cancel: Some(cancel.clone()),
        };
        // Read once, at the moment the turn starts: a `/yolo` typed while this turn is running
        // applies to the next one, which is exactly what "the next turn" means.
        let approver: &dyn Approver = if yolo.on() { &allow } else { &ask };
        // `resume` is the whole of the store's half: with it, no user row is appended and no
        // `run_start` hook fires, so the request is built from the history that already holds the
        // question. The attempt's own rows join that same question.
        let opts = RunOptions {
            resume: how == Sent::Again,
            // `#646`: Enter while this turn is working fills this, and the loop reads it at its
            // next boundary — the same one the hooks fire on.
            steer,
            // `#3087`: and the registry `Ctrl-X` reaches for one call.
            calls,
            ..RunOptions::default()
        };
        let result = agent
            .run_cancellable_with(Some(&id), &text, approver, &sink, &cancel, &opts)
            .await;
        let outcome = match result {
            Ok(run) => {
                let _ = tx.send(UiEvent::Routed(run.hops));
                let _ = tx.send(UiEvent::Delegated(run.children));
                Ok((run.session_id, run.ended))
            }
            Err(Error::Cancelled) => Err(CANCELLED_RUN.to_string()),
            Err(e) => Err(format!("{e:#}")),
        };
        let _ = tx.send(UiEvent::Done(outcome));
    });
}

/// Hands a finished run's cancel handle over to whatever starts the next one.
///
/// `#607`: the clear used to sit *after* the goal continuation at the call site, so it
/// discarded the handle `continue_goal` had just stored and Esc could not stop a continuation
/// turn at all. Keeping the two steps in one function is what makes the order a fact instead
/// of a convention two lines apart.
fn end_run(running: &mut Option<Running>, start_next: impl FnOnce(&mut Option<Running>)) {
    *running = None;
    start_next(running);
}

/// `#172`: give the session's goal its next turn, when it owes one.
///
/// Through the same `submit` a typed prompt takes, so the transcript, the spinner and the approval
/// modal are unchanged — a goal turn is a turn, not a second kind of run. The budget and the state
/// are on the row, so a paused, finished or blocked goal stops this immediately.
fn continue_goal(l: &Loop, app: &mut App, running: &mut Option<Running>, yolo: &crate::yolo::Yolo) {
    let Some(id) = app.session.clone() else {
        return;
    };
    match l.agent.goal_continuation(&id) {
        Ok(Some(prompt)) => {
            let readout = l
                .agent
                .store()
                .goal(&id)
                .ok()
                .flatten()
                .map(|g| g.readout())
                .unwrap_or_default();
            app.note(NoteKind::Info, format!("goal: {readout}"));
            submit(l, app, running, prompt, yolo);
        }
        Ok(None) => {}
        Err(why) => app.note(NoteKind::Warn, format!("could not read the goal: {why:#}")),
    }
}

/// What a slash command asks the loop to do on its behalf. The loop owns the handles; a
/// command handler that reached for them itself would be a second way to reach the agent.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Keep,
    Quit,
    /// `/model` with an optional argument: empty means "ask the endpoint".
    Ask(String),
    /// `/route [name]` (`#718`): pin this session to a lane, or say which lane it is on. `/model`
    /// never pins one as a side effect — choosing a model and choosing where the next turn goes
    /// are two decisions.
    Route(String),
    /// `/resume`: list the stored sessions.
    Sessions,
    /// `/gateway` or `/platforms` (`#761`): the probe shells out and resolves addresses, so the
    /// loop spawns it blocking-side and paints the answer when it lands.
    Gateway(String),
    /// `/restart` and `/upgrade` (`#1612`, `#1613`): both fork — `systemd-run` to queue the unit, or
    /// `upgrade --check` over the network — so they answer the same way, off the loop thread.
    Maintenance(String),
    /// `/cron …` (`#761`): the composer can spend minutes inside `cron run`, which is a whole agent
    /// run, so it goes off the loop thread too.
    Cron(String),
    /// `/new`: start a session that does not exist yet.
    New,
    /// `/compress`: compact this session from the next request on.
    Compress,
    /// `/retry`: the last question, again, against the same stored row (#224). The text is read in
    /// the loop, because the store is the loop's to reach for.
    Retry,
    /// `/stop` (`#645`): cancel the run in flight. The handle is the loop's, so the word is parsed
    /// here and the cancelling happens where `esc` and the Stop button already do it.
    Stop,
    /// `/bg <prompt>`: start it as a task the composer returns from at once (#225). The spawn is
    /// the loop's, because it holds the handles a child inherits.
    Bg(String),
    /// `/tasks`: list the background runs. Also the loop's: it reads the registry.
    Tasks,
    /// `/notices` (`#2701` follow-on): print what this install has to tell you, read-only.
    Notices,
    /// `/cancel <run|session>` (`#1166`): stop one row of the panel. Both kinds of fired work live
    /// behind the loop's handles — the store for a flare run's cancel flag, the task registry for a
    /// background session — so the word is parsed here and spent there.
    Cancel(String),
    /// `/loop …` (`#173`): the words are answered by `loops_cli`, but the session id, the install
    /// root and the timer all belong to the loop.
    Loop(String),
    /// `/goal …` (`#172`): a row in the session store, plus the first turn it owes.
    Goal(String),
    /// Nothing ran: no such command here. The note saying so is already in the transcript.
    Unknown,
}

/// Keys the `/help` footer names; the commands above it come from `commands::help`.
const KEY_HINTS: &str =
    "keys: / menu · tab complete · ↑↓ choose · esc stop · the wheel scrolls your terminal · \
     ⌃U clear line · ⌃D quit";

/// What the fields of the read-out below the prompt are (`#2439`).
///
/// `↑95 t/s` names itself with a suffix; `↺128K (100%)` sat right beside it in the same styling
/// with nothing saying what the glyph meant, and a reader took it for a second speed. The
/// dashboard names each field in its own tooltip; this is the same sentence, where the terminal
/// has a `/help` to read.
///
/// `#3042`: the sentence named three fields this row does not draw — `first/wall` (the plain
/// `Status::line` shows them, the TUI bar shows a run clock), an `↑` before the speed, and the
/// token count beside the cache share. A legend that describes another surface is worse than
/// none: it teaches the reader to look for a field that is not there.
const FIELD_HINTS: &str = "the row below the prompt: ctx = prompt tokens of the model's window \
     (│ is where compaction begins) · {n}s = how long this run has taken · t/s = decode speed of \
     the last request · ↺ = share of the prompt served from the server's KV/prefix cache (100% \
     only when nothing was prefilled) · Σ = session totals, prompt/completion";

/// The list and the write live in `settings_cli` so the REPL answers with the same words.
fn settings_table(app: &App) -> String {
    match &app.config_path {
        Some(path) => crate::settings_cli::table(path, app.profile.as_deref()),
        None => "this interface was started without a config file: nothing to list".to_string(),
    }
}

fn set_one(app: &App, key: &str, value: &str) -> Result<String, String> {
    // The same write `config set` makes, and the same one the plain REPL makes (`#1063`): under a
    // profile that is the overlay, which is derived here rather than assumed to sit beside the
    // base file.
    let place = app
        .place
        .as_ref()
        .filter(|p| p.config.is_some())
        .ok_or_else(|| "this interface was started without a config file".to_string())?;
    crate::settings_cli::set_one_in(place, key, value, &eclipse_core::config::process_env)
}

/// The words come from `commands::COMMANDS`; the `match` stays a `match` because the handlers
/// need the interface's own state, and the drift test below holds it to the table.
fn command(app: &mut App, cmd: &str) -> Command {
    use eclipse_core::commands::{self as table, Front, Parsed};
    let (command, arg) = match table::parse(cmd, Front::Tui) {
        Parsed::Run(command, arg) => (command, arg),
        Parsed::Elsewhere(command) => {
            app.note(NoteKind::Warn, command.unavailable_in(Front::Tui));
            return Command::Unknown;
        }
        Parsed::Unknown(line) => {
            app.note(NoteKind::Warn, format!("unknown command {line}; try /help"));
            return Command::Unknown;
        }
    };
    match command.name {
        "/exit" => return Command::Quit,
        // `#2925`: the commands do not fit the live region — thirty-three of them plus two legend
        // sentences is about as many rows as a 40-row terminal has in total — so printing them
        // inline put `/new` through `/gateway` above the screen with no way back. The page is a
        // window over the same text, opened here and moved by `act()`.
        "/help" => {
            let text = format!("{}\n{KEY_HINTS}\n{FIELD_HINTS}", table::help(Front::Tui));
            let width = app.help_width.max(20);
            let rows = app.help_rows.max(4);
            app.help = Some(app::Help::new(&text, width, rows));
        }
        "/new" => {
            // `#760`: switching session under a run in flight sent the old run's deltas into the
            // new transcript, and `on_done` then put the old session back. `!` already waits for
            // the run; a session switch has to do the same.
            if app.busy() {
                app.note(
                    NoteKind::Warn,
                    "a run is in flight — /stop it (or esc) before starting a new session",
                );
                return Command::Keep;
            }
            // `#1462`: the switch files the transcript under you and there is nothing to undo it
            // with, so it asks first — the one keystroke that costs a second and saves a session.
            // The answer comes back through this same arm: `act` marks the modal answered and
            // re-enters the word, because the loop owns the switch (clearing the screen is its
            // decision, not a key handler's).
            if let Some(card) = app.confirm_new.take() {
                if card.answered && card.start {
                    return Command::New;
                }
                // Typed again while it was up: redraw the one modal instead of stacking a second
                // question on the first, the rule `/model` follows (`#1127`).
                app.confirm_new = Some(crate::tui::app::NewConfirm::new());
                return Command::Keep;
            }
            // Nothing to lose: no id, no transcript, no grants — the promise is the whole answer.
            if app.session.as_deref().unwrap_or_default().is_empty() {
                return Command::New;
            }
            app.confirm_new = Some(crate::tui::app::NewConfirm::new());
            return Command::Keep;
        }
        "/id" => {
            let id = app.session.clone().unwrap_or_else(|| "(none yet)".into());
            app.note(NoteKind::Info, id);
        }
        "/status" => {
            // `#3043`: `Status::detail` renders a `reasoning` row from `status.effort`, which
            // `paint()` refreshes each frame — so `/status` refreshes it here too, and the answer
            // is right even when nothing has been drawn between the dial turning and the ask.
            app.refresh_effort();
            let mut detail = app.status.detail(&crate::ui::Style::plain());
            // `#2439`: the row above the prompt prints `↺128K (100%)` with nothing on screen
            // saying what the glyph is, and `↑95 t/s` right beside it in the same styling makes
            // the share read as another speed. The full sentence is here, where `/status` answers.
            detail.push_str(&format!("\n  {:<13} {FIELD_HINTS}", "legend"));
            // `#3043`: this used to append a second, unindented `effort: …` row after the legend,
            // repeating what the `reasoning` row above already says in the report's own wording.
            // One dial, one row — and the note keeps the leading indent, so every row lines up.
            app.note(NoteKind::Info, detail);
        }
        "/settings" => app.note(NoteKind::Info, settings_table(app)),
        // `#228`: which profile, from which file, under which home. `list` is the same renderer
        // `eclipse profiles list` prints, and a name is refused because a profile is a config
        // file, a home and a store — none of which this transcript can change underneath itself.
        "/profile" => match (&app.place, arg.trim()) {
            (None, _) => app.note(
                NoteKind::Info,
                "this interface was started without a config file: nothing to report",
            ),
            (Some(place), "") => app.note(NoteKind::Info, crate::profiles_cli::one(place)),
            (Some(place), "list") => app.note(
                NoteKind::Info,
                crate::profiles_cli::list(place, &eclipse_core::config::process_env),
            ),
            (Some(_), name) => app.note(NoteKind::Warn, crate::profiles_cli::refusal(name)),
        },
        // `#229`: what the long-lived process is doing — read-only, and the same report the plain
        // REPL prints, from the same probe. `/platforms` adds the platform table, which has no
        // rows yet; the alias is told apart by the word that was typed, not by `command.name`.
        //
        // `#761`: the probe shells out to `systemctl --user` and resolves the socket addresses
        // behind it, so it runs off the loop thread and answers as a note; on this thread it froze
        // the pane for as long as that took, with no timeout. The same for `/cron run`, which
        // waits for a whole agent run.
        "/gateway" | "/platforms" => {
            return Command::Gateway(
                cmd.split_whitespace()
                    .next()
                    .unwrap_or("/gateway")
                    .to_string(),
            )
        }
        // `#1613`/`#1612`: both maintenance verbs fork, so they are the loop's to run — see
        // `Command::Maintenance`. The word is kept whole because `/upgrade check` is a different
        // question from `/upgrade`, and it is the read half that never needs a card.
        "/restart" => return Command::Maintenance("/restart".to_string()),
        "/upgrade" => {
            return Command::Maintenance(format!("/upgrade {}", arg.trim()).trim_end().to_string())
        }
        // `#230`: the same table, the same two read verbs. `app.place.home` is the cron root — the
        // one directory both surfaces read.
        "/cron" => return Command::Cron(arg.trim().to_string()),
        // `#227`: effort for this session, and how much of it is drawn here. The display flags are
        // this screen's own — the plain REPL has no block to fold, and the dashboard keeps its
        // default because it is read on a different screen.
        "/reasoning" => {
            let control = app.reasoning_control.clone();
            // `#2103`: the address decides which off switch the dial sends, so the sentences this
            // arm prints are built with it.
            let endpoint = app.status.endpoint.clone();
            let dial = app.reasoning.as_ref().map(|live| live.dial.clone());
            let said = match (&dial, app.reasoning.as_mut()) {
                (Some(dial), Some(live)) => {
                    // The report this call is about to change, read from the same dial the arm
                    // moves (`#276`): the route's declared default included, so `/reasoning` on a
                    // fresh install answers `medium` and not `not sent`.
                    let report = |dial: &std::sync::Arc<eclipse_core::reasoning::Dial>| {
                        eclipse_core::reasoning::report_for(
                            dial,
                            control.as_ref(),
                            Some(endpoint.as_str()),
                        )
                    };
                    live.apply(
                        arg,
                        &|level| {
                            eclipse_core::reasoning::sentence(
                                control.as_ref(),
                                level,
                                Some(endpoint.as_str()),
                            )
                        },
                        &|| report(dial),
                    )
                }
                _ => Err(
                    "this interface was started without a config file: there is no dial to turn"
                        .to_string(),
                ),
            };
            match said {
                Ok(said) => app.note(NoteKind::Info, said),
                Err(why) => app.note(NoteKind::Warn, why),
            }
        }
        // `#226`: the same switch the plain REPL flips, on the same flag — the readout is where
        // this front says it is on, and it repaints on the next frame.
        "/yolo" => match app.yolo.apply(arg) {
            Ok(said) => app.note(NoteKind::Info, said),
            Err(why) => app.note(NoteKind::Warn, why),
        },
        "/set" => {
            let words: Vec<&str> = arg.split_whitespace().collect();
            match words.split_first() {
                Some((key, rest)) if !rest.is_empty() => match set_one(app, key, &rest.join(" ")) {
                    Ok(said) => app.note(NoteKind::Info, said),
                    Err(why) => app.note(NoteKind::Warn, why),
                },
                _ => app.note(
                    NoteKind::Warn,
                    "usage: /set <key> <value> — the keys are in /settings",
                ),
            }
        }
        // `#173`: the same parser, the same record and the same sentence as the plain REPL; what
        // this front adds is a timer that keeps ticking while nobody is typing.
        "/loop" => return Command::Loop(arg.to_string()),
        "/goal" => return Command::Goal(arg.to_string()),
        // `#657`: the list the panel draws three lines of, in full. Read from the store rather
        // than from `app.plan`, so `/plan` is the whole list even on the frame before a panel is
        // painted, and `--all` is the one thing the panel never shows.
        "/plan" => {
            let all = match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
                [] => false,
                ["--all"] => true,
                other => {
                    app.note(
                        NoteKind::Warn,
                        format!("/plan takes `--all` or nothing, not {}", other.join(" ")),
                    );
                    return Command::Keep;
                }
            };
            match (
                app.place.as_ref().and_then(|p| p.sessions.clone()),
                app.session.clone(),
            ) {
                (None, _) => app.note(
                    NoteKind::Warn,
                    "this session has no state directory, so there is no plan to read",
                ),
                (_, None) => app.note(
                    NoteKind::Warn,
                    "no session is open yet: the next message opens one, and the model writes the \
                     plan",
                ),
                (Some(dir), Some(id)) => match eclipse_core::session::SessionStore::new(dir)
                    .plan(&id)
                {
                    Ok(Some(plan)) => {
                        app.note(NoteKind::Info, plan.render_text(all));
                        app.set_plan(Some(plan));
                    }
                    Ok(None) => app.note(
                        NoteKind::Info,
                        "no plan in this session yet — the model writes one with the `plan` tool",
                    ),
                    Err(why) => app.note(NoteKind::Warn, why.to_string()),
                },
            }
            return Command::Keep;
        }
        "/clear" => {
            // `#760`: clearing the screen under a run leaves the run writing into a transcript
            // the user believes is empty. Same guard as `/new`.
            if app.busy() {
                app.note(
                    NoteKind::Warn,
                    "a run is in flight — /stop it (or esc) before clearing",
                );
                return Command::Keep;
            }
            app.clear_transcript();
        }
        // `#854`: a retry starts a run. With one in flight it overwrote the live `Running`, so the
        // first run's cancel and steer were lost (esc and `/stop` could no longer reach it) and two
        // loops wrote one history.
        "/retry" => {
            if app.busy() {
                app.note(
                    NoteKind::Warn,
                    "a run is in flight — /stop it (or esc) before retrying",
                );
                return Command::Keep;
            }
            return Command::Retry;
        }
        "/stop" => return Command::Stop,
        // The spawn and the registry read are the loop's: it owns the handles a child inherits,
        // and the same one `/tasks` reads back. A missing argument is said here, where the
        // composer can still be corrected.
        "/bg" => {
            if arg.trim().is_empty() {
                app.note(
                    NoteKind::Warn,
                    "usage: /bg <prompt> — the run continues after this prompt returns",
                );
                return Command::Keep;
            }
            return Command::Bg(arg.to_string());
        }
        "/tasks" => return Command::Tasks,
        // `#2701` follow-on: what this install has to tell you. A read-only print of the feed —
        // the acknowledge is `eclipse notices --ack`, so one command owns the write and the
        // terminal cannot silently clear what another surface is showing.
        "/notices" => return Command::Notices,
        // `#1166`: the terminal's stop control for a panel row. The id is the one the row prints —
        // a flare run's, or a background session's — and it is checked in the loop, where the
        // store and the task registry already are.
        "/cancel" => {
            let id = arg.trim();
            if id.is_empty() {
                app.note(
                    NoteKind::Warn,
                    "usage: /cancel <run|session> — the id of the row in the panel above the prompt \
                     (`/activity` prints every row)",
                );
                return Command::Keep;
            }
            return Command::Cancel(id.to_string());
        }
        // `#723`: the panel above the composer is a read-out and owns no keys, so this is how a
        // section is opened or closed. Bare, it prints every section and every row — which is what
        // the panel's `+N more in /activity` names.
        "/activity" => {
            let word = arg.trim();
            if word.is_empty() {
                let sections = eclipse_core::panel::sections_whole(
                    app.plan.as_ref(),
                    &app.tasks,
                    &app.queued,
                    &app.children,
                    &app.flares,
                    eclipse_core::panel::Scope::Session(app.session.as_deref()),
                );
                app.note(NoteKind::Info, eclipse_core::panel::render_text(&sections));
                return Command::Keep;
            }
            let Some(kind) = eclipse_core::panel::Kind::parse(word) else {
                let names: Vec<&str> = eclipse_core::panel::ORDER
                    .iter()
                    .map(|k| k.word())
                    .collect();
                app.note(
                    NoteKind::Warn,
                    format!(
                        "/activity takes one of {}, or nothing for the whole stack — not `{word}`",
                        names.join(", ")
                    ),
                );
                return Command::Keep;
            };
            let open = app.toggle_section(kind);
            if kind == eclipse_core::panel::Kind::Delegates && open {
                // The delegates rows are sessions, and the region owns no keys: opening the
                // section opens the list `enter` acts in.
                let children = match (
                    app.place.as_ref().and_then(|p| p.sessions.clone()),
                    app.session.clone(),
                ) {
                    (Some(dir), Some(id)) => eclipse_core::session::SessionStore::new(dir)
                        .children(&id)
                        .unwrap_or_default(),
                    _ => app.children.clone(),
                };
                app.set_children(children);
            }
            app.note(
                NoteKind::Info,
                if open {
                    format!(
                        "{} open · /activity {} collapses it",
                        kind.word(),
                        kind.word()
                    )
                } else {
                    format!("{} collapsed to one line · /activity lists it", kind.word())
                },
            );
            return Command::Keep;
        }
        // `#854`: compaction rewrites the session a run is writing to.
        // `#2927`: and a session with nothing in it has nothing to compact — it reported
        // `compacted: …` on a brand-new screen, beside `/archive` saying `no session is open yet`.
        "/compress" => {
            if app.busy() {
                app.note(
                    NoteKind::Warn,
                    "a run is in flight — /stop it (or esc) before compacting",
                );
                return Command::Keep;
            }
            if !app.has_turns() {
                app.note(
                    NoteKind::Warn,
                    "nothing to compact yet: no turn has been sent in this session",
                );
                return Command::Keep;
            }
            return Command::Compress;
        }
        // `#240`: the same three words the REPL answers, from the same renderer for `list`. The
        // store is opened for the one `UPDATE`; the interface holds no handle to it.
        "/archive" => match app.place.as_ref().and_then(|p| p.sessions.clone()) {
            None => app.note(
                NoteKind::Warn,
                "this session has no state directory, so there is nothing to file".to_string(),
            ),
            Some(dir) => match arg.trim() {
                "list" => match crate::archived_list(&dir, &crate::ui::Style::plain()) {
                    Ok(said) => app.note(NoteKind::Info, said),
                    Err(why) => app.note(NoteKind::Warn, why.to_string()),
                },
                "off" => match app.session.clone() {
                    None => app.note(
                        NoteKind::Warn,
                        "no session is open yet: there is nothing to put back".to_string(),
                    ),
                    Some(id) => {
                        match eclipse_core::session::SessionStore::new(dir).set_archived(&id, false) {
                            Ok(()) => app.note(
                                NoteKind::Info,
                                format!("unarchived {id} — back in the list, and a prune may take it again"),
                            ),
                            Err(why) => app.note(NoteKind::Warn, why.to_string()),
                        }
                    }
                },
                "" => match app.session.clone() {
                    None => app.note(
                        NoteKind::Warn,
                        "no session is open yet: the next message opens one".to_string(),
                    ),
                    Some(id) => {
                        match eclipse_core::session::SessionStore::new(dir).set_archived(&id, true)
                        {
                            Ok(()) => app.note(
                                NoteKind::Info,
                                format!(
                                    "archived {id} — out of `sessions list`, still in `sessions \
                                     search`; `/archive off` puts it back"
                                ),
                            ),
                            Err(why) => app.note(NoteKind::Warn, why.to_string()),
                        }
                    }
                },
                other => app.note(
                    NoteKind::Warn,
                    format!("/archive takes `list` or `off`, not `{other}`"),
                ),
            },
        },
        "/resume" => return Command::Sessions,
        "/model" => return Command::Ask(arg.to_string()),
        "/route" => return Command::Route(arg.to_string()),
        other => {
            app.note(
                NoteKind::Warn,
                format!("unknown command {other}; try /help"),
            );
            return Command::Unknown;
        }
    }
    Command::Keep
}

#[cfg(test)]
mod tests {
    /// `#413`'s premise, which is why the fix is a message and not a disconnect: `run` holds a
    /// sender of its own for the whole loop, so `Disconnected` never arrives. An input thread that
    /// died silently used to leave the interface spinning at 90 ms a tick, drawing a prompt that
    /// could not hear anything and offering no way out.
    #[test]
    fn a_sender_the_loop_still_holds_keeps_the_channel_connected() {
        use std::time::Duration as D;
        let (tx, rx) = std::sync::mpsc::channel::<UiEvent>();
        let held_by_the_loop = tx.clone();
        // The reader thread's own sender goes away, exactly as it does when that thread ends.
        drop(tx);
        assert!(
            matches!(
                rx.recv_timeout(D::from_millis(1)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "with the loop's sender alive there is no Disconnected to break on"
        );
        drop(held_by_the_loop);
        assert!(matches!(
            rx.recv_timeout(D::from_millis(1)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    use super::*;
    use crate::status::Status;
    use eclipse_core::usage::TurnUsage;
    use ratatui::crossterm::event::KeyCode;

    /// `#1488`: the start clears the visible screen and keeps the scrollback, which is the same
    /// bargain `farewell::prefix` records at the other end of the session — the scrollback is the
    /// reader's copy/paste history and this program does not own it.
    #[test]
    fn the_start_clear_clears_the_screen_and_keeps_the_scrollback() {
        assert_eq!(start_clear(), "\x1b[2J\x1b[H");
        assert!(
            !start_clear().contains("\x1b[3J"),
            "the scrollback is the reader's, not ours"
        );
        assert_eq!(
            start_clear(),
            crate::farewell::prefix(eclipse_core::config::ClearOnExit::Screen),
            "one mapping for both ends of a session"
        );
    }

    /// `#1488`: order, not output — the clear is written before the banner, so moving the banner
    /// above it again fails here instead of putting the interface back under the shell's output.
    #[test]
    fn the_clear_is_written_before_the_banner() {
        let cfg = eclipse_core::config::Config::default();
        let no_env = |_: &str| -> Option<String> { None };
        let mut sink: Vec<u8> = Vec::new();
        boot_screen(&mut sink, &cfg, &no_env);
        let written = String::from_utf8(sink).expect("the start writes text");
        let clear_at = written
            .find(start_clear())
            .expect("the start writes no clear at all");
        let banner_at = written.find("  eclipse ").expect("no banner was written");
        assert_eq!(clear_at, 0, "the clear is the first thing on the screen");
        assert!(
            clear_at < banner_at,
            "the banner was drawn before the clear: {written:?}"
        );
    }

    fn app() -> App {
        App::new(Status::new("m", "h:1", 1000, "/w".into()), "m", "/w", None)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn picked(id: &str, title: &str, preview: &str) -> app::Picked {
        app::Picked {
            id: id.into(),
            title: Some(title.into()),
            note: String::new(),
            ago: "1m".into(),
            messages: 2,
            preview: preview.into(),
        }
    }

    /// `#2655`, `#2656`: the TUI's route readout and its provider picker follow the **session's
    /// pin**, not the lane.
    ///
    /// `route_infos()` and `pinned_route()` answer for the in-memory lane slot; a pin is a row in
    /// `sessions.db` and is only in force inside a run. So `/route second` left the status line
    /// and the effort readout describing the route the person had just moved off, `/model`'s
    /// picker marked the lane's provider as current, and `apply_model` adopted the lane's endpoint
    /// *before* the pin was attempted — a refused pin still moved the readout.
    #[test]
    fn the_route_readout_follows_the_sessions_pin_not_the_lane_slot() {
        let full = include_str!("mod.rs");
        // Only the code above the test module: this assertion's own text lives in the file it scans.
        let src = &full[..full.find("mod tests {").expect("the test module")];
        // `#2655`: both adopt sites ask for the pinned route's own info.
        assert!(
            src.contains("&pinned_route_infos(&l.agent, arg)"),
            "the /route path adopts the pinned route's own endpoint"
        );
        assert!(
            src.contains("&pinned_route_infos(&l.agent, route.unwrap_or_default())"),
            "and so does the /model path, in the arm that only runs once the pin landed"
        );
        assert!(
            !src.contains("adopt_route(app, &l.agent.route_infos(), l.agent.reasoning_control());"),
            "the lane's own `route_infos()` is never what the readout is moved to"
        );
        // `#2656`: the picker reads the session's pin first.
        assert!(
            src.contains(".and_then(|id| l.agent.session_pin(id))"),
            "the provider picker asks the store for the session's pin"
        );
        assert!(
            src.contains(".and_then(|p| p.route)")
                && src.contains(".or_else(|| l.agent.pinned_route())"),
            "and keeps the lane slot as the fallback when there is no session in hand"
        );
    }

    /// `#2354`: `/route` and `/model` move the session to another endpoint, and the read-out has to
    /// move with them — `/reasoning` and the effort line build their sentences from
    /// `status.endpoint` and `reasoning_control`, which used to be written once at startup, so the
    /// screen kept describing the lane the interface had opened on.
    #[test]
    fn switching_route_points_the_readout_at_the_new_endpoint() {
        use eclipse_core::provider::Reasoning;
        use eclipse_core::router::RouteInfo;
        let mut a = app();
        // What startup left: the first route's address, and no declared control.
        a.status.endpoint = "first.lan:8080".into();
        a.reasoning_control = None;

        let moved = vec![RouteInfo {
            name: "second".into(),
            label: "second".into(),
            model: "m2".into(),
            endpoint: "https://second.lan:9090/v1".into(),
        }];
        adopt_route(&mut a, &moved, Some(Reasoning::Off));

        assert_eq!(
            a.status.endpoint, "second.lan:9090",
            "the read-out names the endpoint the next turn goes to"
        );
        assert_eq!(
            a.reasoning_control,
            Some(Reasoning::Off),
            "and that route's off switch, not the one the interface opened on"
        );
    }

    /// The path a terminal actually takes: a key event, through `act`, to the rows on screen.
    ///
    /// The picker's own tests call `type_char` directly, which is why a bug in the routing —
    /// a key that never reaches the filter — could survive them. This one types at the list the
    /// way a person does.
    #[test]
    fn typing_at_the_session_list_narrows_it() {
        let mut a = app();
        a.set_sessions(vec![
            picked("s1", "max horda", "we fixed the search"),
            picked("s2", "kitchen reno", "nothing about that word"),
            picked("s3", "eclipse release", "session search shipped"),
        ]);

        // One letter, through the key handler.
        assert_eq!(act(&mut a, key(KeyCode::Char('m'))), Action::None);
        let p = a.picker.as_ref().expect("the list stays up while typing");
        assert_eq!(p.query, "m", "a printable key is the filter's");
        assert_eq!(
            p.items.len(),
            1,
            "only \"max horda\" holds an m: {:?}",
            p.items
        );
        assert_eq!(p.all.len(), 3, "the whole list is kept for the count");

        // A second letter narrows further, and a letter no row has empties the list rather than
        // the list closing: "nothing matches" is an answer, not an exit.
        assert_eq!(act(&mut a, key(KeyCode::Char('x'))), Action::None);
        assert_eq!(a.picker.as_ref().unwrap().items.len(), 1);
        assert_eq!(act(&mut a, key(KeyCode::Char('z'))), Action::None);
        assert_eq!(a.picker.as_ref().unwrap().items.len(), 0);
        assert_eq!(a.picker.as_ref().unwrap().query, "mxz");

        // Backspace undoes it, and the cursor comes back to the top.
        for _ in 0..3 {
            assert_eq!(act(&mut a, key(KeyCode::Backspace)), Action::None);
        }
        let p = a.picker.as_ref().unwrap();
        assert_eq!(p.query, "");
        assert_eq!(p.items.len(), 3);

        // `j` types now: it is a letter in a filter, not a movement key.
        assert_eq!(act(&mut a, key(KeyCode::Char('j'))), Action::None);
        assert_eq!(a.picker.as_ref().unwrap().query, "j");
        // Arrows are the movement keys, and they leave the query alone.
        let before = a.picker.as_ref().unwrap().query.clone();
        assert_eq!(act(&mut a, key(KeyCode::Down)), Action::None);
        assert_eq!(a.picker.as_ref().unwrap().query, before);
        assert_eq!(act(&mut a, key(KeyCode::Up)), Action::None);

        // Esc clears the query first, and closes the list only on the second press.
        assert_eq!(act(&mut a, key(KeyCode::Esc)), Action::None);
        let p = a
            .picker
            .as_ref()
            .expect("a query is cleared before the list closes");
        assert_eq!(p.query, "");
        assert_eq!(p.items.len(), 3);
        assert_eq!(act(&mut a, key(KeyCode::Esc)), Action::None);
        assert!(a.picker.is_none(), "the second Esc closes the list");
    }

    /// Some terminals report Shift on a plain letter. That must not make the filter deaf, which
    /// is why the guard refuses only Control and Alt.
    #[test]
    fn a_shifted_letter_still_reaches_the_filter() {
        let mut a = app();
        a.set_sessions(vec![
            picked("s1", "max horda", "x"),
            picked("s2", "kitchen", "y"),
        ]);
        let shifted = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::SHIFT);
        assert_eq!(act(&mut a, shifted), Action::None);
        assert_eq!(a.picker.as_ref().unwrap().query, "m");
        assert_eq!(a.picker.as_ref().unwrap().items.len(), 1);

        // Control still belongs to the interface: Ctrl-K must not type a `k`.
        let ctrl = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
        act(&mut a, ctrl);
        assert_eq!(
            a.picker.as_ref().unwrap().query,
            "m",
            "Ctrl-K is not a letter"
        );
    }

    #[test]
    fn enter_submits_and_a_slash_runs_a_command() {
        let mut a = app();
        for ch in "hello".chars() {
            act(&mut a, key(KeyCode::Char(ch)));
        }
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Submit {
                text: "hello".into(),
                bang: true,
            }
        );
        assert!(a.input.is_empty(), "the composer is emptied by submitting");

        for ch in "/status".chars() {
            act(&mut a, key(KeyCode::Char(ch)));
        }
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Command("/status".into())
        );
    }

    /// `#646`: a `/` line typed while a run is working is still a command. Steering is for words
    /// the model reads; `/stop` in particular has to reach the loop while the run it stops is in
    /// flight, or the surface would be offering a verb with no moment to use it.
    #[test]
    fn a_command_typed_while_running_is_still_a_command() {
        let mut a = app();
        a.running = true;
        for ch in "/stop".chars() {
            act(&mut a, key(KeyCode::Char(ch)));
        }
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Command("/stop".into())
        );
    }

    #[test]
    fn escape_stops_a_run_but_only_clears_the_line_when_idle() {
        let mut a = app();
        a.insert_str("draft");
        assert_eq!(act(&mut a, key(KeyCode::Esc)), Action::None);
        assert!(a.input.is_empty());

        a.running = true;
        assert_eq!(act(&mut a, key(KeyCode::Esc)), Action::CancelRun);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(act(&mut a, ctrl_c), Action::CancelRun);
    }

    #[test]
    fn ctrl_d_quits_only_on_an_empty_line() {
        let mut a = app();
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        a.insert_str("x");
        a.end();
        assert_eq!(act(&mut a, ctrl_d), Action::None);
        assert_eq!(
            a.input, "x",
            "at the end of the line there is nothing to delete"
        );
        a.home();
        assert_eq!(act(&mut a, ctrl_d), Action::None);
        assert!(a.input.is_empty(), "it deletes forward");
        assert_eq!(act(&mut a, ctrl_d), Action::Quit);
    }

    /// `#3087`: `Ctrl-X` stops one running call and is **not** the run's cancel; a plain `x` is
    /// still a character the person is typing, which is why the per-call key took the modifier.
    #[test]
    fn ctrl_x_cancels_one_call_and_a_plain_x_still_types() {
        let mut a = app();
        // A run in flight, with one call row still running.
        a.running = true;
        a.blocks.push(Block::Tool {
            call_id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"sleep 30"}"#.into(),
            state: app::ToolState::Running,
            output: String::new(),
            diff: Vec::new(),
        });
        assert_eq!(
            act(&mut a, ctrl('x')),
            Action::CancelCall,
            "the per-call key is its own action"
        );
        assert_ne!(
            act(&mut a, ctrl('x')),
            Action::CancelRun,
            "and it is not the whole turn's stop"
        );

        // A plain `x` is a letter, not a control.
        let mut b = app();
        b.running = true;
        assert_eq!(
            act(&mut b, key(KeyCode::Char('x'))),
            Action::None,
            "a bare x is type-ahead in the live composer"
        );
        assert_eq!(b.input, "x", "and it lands in the line");
        assert_eq!(
            act(&mut b, ctrl('c')),
            Action::CancelRun,
            "esc and ctrl-c still stop the run"
        );

        // With nothing running the key is inert: not a second kill-the-line.
        let mut c = app();
        assert_eq!(act(&mut c, ctrl('x')), Action::None);
        assert!(c.input.is_empty(), "it does not touch the line");
    }

    #[test]
    fn an_approval_owns_the_keyboard() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "rm -rf".into(), tx);
        card.backdate();
        a.approval = Some(card);
        // `#855`: a character that is not an answer goes into the composer — the steer the person
        // was writing is kept, not dropped on the floor as it used to be.
        assert_eq!(act(&mut a, key(KeyCode::Char('x'))), Action::None);
        assert_eq!(a.input, "x", "type-ahead lands in the composer");
        assert!(a.approval.is_some());
        // `y` answers and clears the modal.
        assert_eq!(act(&mut a, key(KeyCode::Char('y'))), Action::None);
        assert!(a.approval.is_none());
        assert_eq!(rx.try_recv(), Ok(Choice::Once));
    }

    // ---- the key-routing matrix (`#1008`) ------------------------------------------------

    /// The action's name, exhaustively: a new `Action` variant is a compile error here, so this
    /// table cannot quietly stop being a table of everything the routing can do.
    fn action_name(action: &Action) -> &'static str {
        match action {
            Action::None => "none",
            Action::Resume(_) => "resume",
            Action::Submit { .. } => "submit",
            Action::CancelRun => "cancel-run",
            Action::CancelCall => "cancel-call",
            Action::Quit => "quit",
            Action::Command(_) => "command",
            Action::PickModel(..) => "pick-model",
            Action::PickProvider(_) => "pick-provider",
        }
    }

    /// The overlay's name, exhaustively, for the same reason.
    fn overlay_name(overlay: Overlay) -> &'static str {
        match overlay {
            Overlay::Secret => "secret",
            Overlay::Question => "question",
            Overlay::Approval => "approval",
            Overlay::NewSession => "new session",
            Overlay::Picker => "picker",
            Overlay::Help => "help",
            Overlay::Menu => "menu",
            Overlay::Running => "running",
            Overlay::Line => "line",
        }
    }

    fn plain(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn alt(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    /// `#1067`: a card that was dropped before anyone answered it is a deferred call, not the
    /// policy's timeout refusal — the clock never ran out.
    #[tokio::test]
    async fn a_dropped_card_is_deferred_rather_than_reported_as_a_timeout() {
        let (tx, rx) = std::sync::mpsc::channel();
        let approver = UiApprover {
            tx,
            allows: crate::approve::SessionAllows::new(),
            always: AlwaysAllows::new(),
            timeout: Some(std::time::Duration::from_secs(60)),
            cancel: None,
        };
        let call = Pending::new("c1", "shell", "rm -rf /tmp/x".to_string(), "{}".to_string());
        let answering = approver.decide(&call);
        // The loop's side, on a thread of its own: `UiEvent` travels on a std channel because the
        // loop drains it without an executor.
        let dropping = async move {
            let card = tokio::task::spawn_blocking(move || rx.recv())
                .await
                .expect("the card reader");
            let Ok(UiEvent::Approval { reply, .. }) = card else {
                panic!("expected an approval card on the channel");
            };
            drop(reply);
        };
        let (decision, ()) = tokio::join!(answering, dropping);
        assert_eq!(decision, Decision::Defer);
    }

    /// ... and an expiry is still a timeout: the card stayed up and nobody typed.
    #[tokio::test]
    async fn an_expired_card_is_still_the_timeout_refusal() {
        let (tx, rx) = std::sync::mpsc::channel();
        let approver = UiApprover {
            tx,
            allows: crate::approve::SessionAllows::new(),
            always: AlwaysAllows::new(),
            timeout: Some(std::time::Duration::from_millis(20)),
            cancel: None,
        };
        let call = Pending::new("c1", "shell", "rm -rf /tmp/x".to_string(), "{}".to_string());
        let answering = approver.decide(&call);
        let holding = async move {
            let card = tokio::task::spawn_blocking(move || rx.recv())
                .await
                .expect("the card reader");
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            drop(card);
        };
        let (decision, ()) = tokio::join!(answering, holding);
        assert_eq!(
            decision,
            eclipse_core::approvals::Answered::timed_out().decision
        );
    }

    /// A question, as the panel is handed one.
    fn question() -> eclipse_core::question::Asked {
        eclipse_core::question::Asked {
            question: "Which lane?".into(),
            options: vec![
                eclipse_core::question::Offered {
                    label: "fast".into(),
                    description: None,
                },
                eclipse_core::question::Offered {
                    label: "careful".into(),
                    description: None,
                },
            ],
            multi: false,
        }
    }

    /// `#2923`: a card that has been drawn takes the answer key at once. The grace window was
    /// wall-clock alone (300 ms from `Approval::new`) while the card is on screen within one
    /// frame, so for a quarter of a second the person answered a card they could see and the key
    /// went into the composer — the audit's `2` came out as `2SHORT_SHELL secod`. Drawing the
    /// card settles it; a card that has *not* been drawn keeps the `#855` window, so a key typed
    /// into the composer a moment before the card appeared is still the composer's.
    #[test]
    fn a_painted_approval_card_takes_the_answer_key_at_once() {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "rm -rf".into(), tx);
        assert!(
            !card.settled(),
            "a card nobody has drawn is not settled yet"
        );
        assert!(
            !card.settled(),
            "and the clock alone has not moved it: {:?} ms since it went up",
            card.opened.elapsed().as_millis()
        );

        // An unpainted card: the answer digit is type-ahead, the `#855` window.
        let mut a = app();
        let (tx2, _rx2) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval::new("shell".into(), "rm -rf".into(), tx2));
        act(&mut a, plain(KeyCode::Char('2')));
        assert_eq!(
            a.input, "2",
            "an undrawn card leaks the digit into the composer (#855)"
        );
        assert!(a.approval.is_some(), "and the card is still up");

        // Painted — one frame put it on the screen — the same digit answers it.
        card.mark_painted();
        assert!(card.settled(), "a drawn card is settled");
        let mut a = app();
        a.approval = Some(card);
        act(&mut a, plain(KeyCode::Char('2')));
        assert!(
            a.input.is_empty(),
            "the digit answered the card and never reached the line: {:?}",
            a.input
        );
        assert!(
            a.approval.is_none(),
            "and the card is answered, not left waiting"
        );
    }

    /// An app with `overlay` in front of the composer, built the way the loop builds it.
    fn over(overlay: Overlay) -> App {
        let mut a = app();
        match overlay {
            Overlay::Secret => {
                let (tx, _rx) = tokio::sync::oneshot::channel();
                a.secret = Some(app::SecretPrompt::new(
                    eclipse_core::question::SecretAsked::new("sudo needs a password", "shell"),
                    tx,
                ));
            }
            Overlay::Question => {
                let (tx, _rx) = tokio::sync::oneshot::channel();
                a.asking = Some(app::Asking::new(question(), tx));
            }
            Overlay::Approval => {
                let (tx, _rx) = tokio::sync::oneshot::channel();
                let mut card = Approval::new("shell".into(), "rm -rf".into(), tx);
                // Past the grace window: this row is about what a settled card does with a key.
                card.backdate();
                a.approval = Some(card);
            }
            Overlay::Picker => {
                a.set_sessions(vec![picked("s1", "max horda", "we fixed the search")])
            }
            // `#2925`: a help page over text longer than any frame, so `PageDown` has somewhere to
            // go — the same shape `command("/help")` builds.
            Overlay::Help => {
                let text: String = (1..=40)
                    .map(|i| format!("line {i}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                a.help = Some(app::Help::new(&text, 60, 10));
            }
            // `#1462`: what `/new` puts up when there is a conversation to file.
            Overlay::NewSession => {
                a.session = Some("s1".into());
                a.confirm_new = Some(app::NewConfirm::new());
            }
            Overlay::Menu => {
                a.input = "/".into();
                a.cursor = 1;
                a.refilter_menu();
            }
            Overlay::Running => a.running = true,
            Overlay::Line => {}
        }
        assert_eq!(
            a.overlay(),
            overlay,
            "the fixture did not build the {} overlay",
            overlay_name(overlay)
        );
        a
    }

    /// One key, one overlay, and what has to happen.
    struct Row {
        overlay: Overlay,
        /// What the composer holds when the key arrives.
        typed: &'static str,
        key: KeyEvent,
        /// The action's name, from `action_name`.
        action: &'static str,
        /// The composer afterwards; `None` means it was not touched.
        input: Option<&'static str>,
        /// Which surface owns the keyboard afterwards.
        after: Overlay,
    }

    fn row(overlay: Overlay, key: KeyEvent, action: &'static str) -> Row {
        Row {
            overlay,
            typed: "",
            key,
            action,
            input: None,
            after: overlay,
        }
    }

    /// `#1008`: every key class, in every overlay, and what each one does.
    ///
    /// The audit found four TUI majors that were all routing (#994, #995, #996, and the overwritten
    /// card) and each one was a single combination nobody had written down: a pasted `!` arriving as
    /// a shell command, a modifier answering a card, a cursor key moving the card mid-sentence. This
    /// is the writing-down. Two holes turned up while it was being filled: a Ctrl-C at a card still
    /// inside its grace window cancelled nothing and typed a control character into the composer,
    /// and an Alt sequence typed a letter into a command word from the menu.
    #[test]
    fn every_overlay_routes_every_class_of_key() {
        let rows = vec![
            // A question owns the keyboard. Only the free-text row takes letters, the digits jump,
            // and escape declines.
            row(Overlay::Question, plain(KeyCode::Char('x')), "none"),
            row(Overlay::Question, plain(KeyCode::Char('2')), "none"),
            row(Overlay::Question, plain(KeyCode::Char('!')), "none"),
            row(Overlay::Question, plain(KeyCode::Char('/')), "none"),
            Row {
                after: Overlay::Line,
                ..row(Overlay::Question, plain(KeyCode::Enter), "none")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Question, plain(KeyCode::Esc), "none")
            },
            row(Overlay::Question, plain(KeyCode::Up), "none"),
            Row {
                after: Overlay::Line,
                ..row(Overlay::Question, ctrl('c'), "cancel-run")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Question, ctrl('d'), "quit")
            },
            Row {
                input: Some(""),
                ..row(Overlay::Question, alt('x'), "none")
            },
            // An approval card: a plain key is type-ahead for the sentence being written, an
            // answer closes it, and the two control keys mean what they mean everywhere else.
            Row {
                input: Some("x"),
                ..row(Overlay::Approval, plain(KeyCode::Char('x')), "none")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Approval, plain(KeyCode::Char('2')), "none")
            },
            Row {
                input: Some("!"),
                ..row(Overlay::Approval, plain(KeyCode::Char('!')), "none")
            },
            Row {
                input: Some("/"),
                ..row(Overlay::Approval, plain(KeyCode::Char('/')), "none")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Approval, plain(KeyCode::Enter), "none")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Approval, plain(KeyCode::Esc), "none")
            },
            row(Overlay::Approval, plain(KeyCode::Up), "none"),
            Row {
                after: Overlay::Line,
                ..row(Overlay::Approval, ctrl('c'), "cancel-run")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Approval, ctrl('d'), "quit")
            },
            Row {
                input: Some(""),
                ..row(Overlay::Approval, alt('x'), "none")
            },
            // `/new` asking first (`#1462`): the modal owns every key, and the two that mean
            // something everywhere else still do — Esc and Enter on `cancel` are the same answer,
            // a movement key moves the cursor, and a control key is a refusal.
            Row {
                input: Some(""),
                ..row(Overlay::NewSession, plain(KeyCode::Char('x')), "none")
            },
            Row {
                input: Some(""),
                ..row(Overlay::NewSession, plain(KeyCode::Char('2')), "none")
            },
            Row {
                input: Some(""),
                ..row(Overlay::NewSession, plain(KeyCode::Char('!')), "none")
            },
            Row {
                input: Some(""),
                ..row(Overlay::NewSession, plain(KeyCode::Char('/')), "none")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::NewSession, plain(KeyCode::Enter), "none")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::NewSession, plain(KeyCode::Esc), "none")
            },
            row(Overlay::NewSession, plain(KeyCode::Up), "none"),
            Row {
                after: Overlay::Line,
                ..row(Overlay::NewSession, ctrl('c'), "cancel-run")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::NewSession, ctrl('d'), "quit")
            },
            Row {
                input: Some(""),
                ..row(Overlay::NewSession, alt('x'), "none")
            },
            // The session list: every printable key narrows it rather than reaching the composer,
            // and Enter picks the row under the cursor.
            row(Overlay::Picker, plain(KeyCode::Char('x')), "none"),
            row(Overlay::Picker, plain(KeyCode::Char('2')), "none"),
            row(Overlay::Picker, plain(KeyCode::Char('!')), "none"),
            row(Overlay::Picker, plain(KeyCode::Char('/')), "none"),
            // `#3036`: enter closes the list, like every other kind — a refusal (a run in
            // flight) or a load error is a note in the transcript, and the list was drawn over it.
            Row {
                after: Overlay::Line,
                ..row(Overlay::Picker, plain(KeyCode::Enter), "resume")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Picker, plain(KeyCode::Esc), "none")
            },
            row(Overlay::Picker, plain(KeyCode::Up), "none"),
            Row {
                after: Overlay::Line,
                ..row(Overlay::Picker, ctrl('c'), "cancel-run")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Picker, ctrl('d'), "quit")
            },
            Row {
                input: Some(""),
                ..row(Overlay::Picker, alt('x'), "none")
            },
            // The command menu: a letter filters, Enter accepts and runs what it accepted, escape
            // drops it, and an Alt sequence is neither typing nor a reason to close it.
            Row {
                input: Some("/x"),
                ..row(Overlay::Menu, plain(KeyCode::Char('x')), "none")
            },
            Row {
                input: Some("/2"),
                ..row(Overlay::Menu, plain(KeyCode::Char('2')), "none")
            },
            Row {
                input: Some("/!"),
                ..row(Overlay::Menu, plain(KeyCode::Char('!')), "none")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Menu, plain(KeyCode::Enter), "command")
            },
            Row {
                after: Overlay::Line,
                ..row(Overlay::Menu, plain(KeyCode::Esc), "none")
            },
            row(Overlay::Menu, plain(KeyCode::Up), "none"),
            Row {
                after: Overlay::Line,
                ..row(Overlay::Menu, ctrl('c'), "none")
            },
            // The line is unchanged: an Alt sequence is not a letter, and `Esc <x>` used to type
            // one into a command word.
            Row {
                input: Some("/"),
                ..row(Overlay::Menu, alt('x'), "none")
            },
            // A run in flight: Enter steers instead of starting a second turn, escape cancels.
            Row {
                input: Some("x"),
                ..row(Overlay::Running, plain(KeyCode::Char('x')), "none")
            },
            Row {
                input: Some("2"),
                ..row(Overlay::Running, plain(KeyCode::Char('2')), "none")
            },
            Row {
                input: Some("!"),
                ..row(Overlay::Running, plain(KeyCode::Char('!')), "none")
            },
            Row {
                input: Some("/"),
                after: Overlay::Menu,
                ..row(Overlay::Running, plain(KeyCode::Char('/')), "none")
            },
            Row {
                typed: "steer",
                input: Some(""),
                ..row(Overlay::Running, plain(KeyCode::Enter), "submit")
            },
            row(Overlay::Running, plain(KeyCode::Enter), "none"),
            row(Overlay::Running, plain(KeyCode::Esc), "cancel-run"),
            row(Overlay::Running, ctrl('c'), "cancel-run"),
            row(Overlay::Running, ctrl('d'), "quit"),
            row(Overlay::Running, plain(KeyCode::Up), "none"),
            Row {
                input: Some(""),
                ..row(Overlay::Running, alt('x'), "none")
            },
            // The composer: `!` and `/` are text on the way in, Enter submits or runs the command,
            // and the control keys are the editor's.
            Row {
                input: Some("x"),
                ..row(Overlay::Line, plain(KeyCode::Char('x')), "none")
            },
            Row {
                input: Some("2"),
                ..row(Overlay::Line, plain(KeyCode::Char('2')), "none")
            },
            Row {
                input: Some("!"),
                ..row(Overlay::Line, plain(KeyCode::Char('!')), "none")
            },
            Row {
                input: Some("/"),
                after: Overlay::Menu,
                ..row(Overlay::Line, plain(KeyCode::Char('/')), "none")
            },
            Row {
                typed: "hi",
                input: Some(""),
                ..row(Overlay::Line, plain(KeyCode::Enter), "submit")
            },
            Row {
                input: Some(""),
                ..row(Overlay::Line, plain(KeyCode::Enter), "none")
            },
            Row {
                typed: "/model",
                ..row(Overlay::Line, plain(KeyCode::Enter), "command")
            },
            Row {
                typed: "hi",
                input: Some(""),
                ..row(Overlay::Line, plain(KeyCode::Esc), "none")
            },
            Row {
                typed: "hi",
                input: Some(""),
                ..row(Overlay::Line, ctrl('c'), "none")
            },
            row(Overlay::Line, ctrl('d'), "quit"),
            Row {
                input: Some(""),
                ..row(Overlay::Line, alt('x'), "none")
            },
            row(Overlay::Line, plain(KeyCode::Up), "none"),
        ];

        // Every overlay has to appear: a surface that owns the keyboard with no row here is the
        // hole the last three bugs lived in.
        let mut covered = std::collections::BTreeSet::new();
        for r in &rows {
            covered.insert(overlay_name(r.overlay));
        }
        for overlay in [
            Overlay::Question,
            Overlay::Approval,
            Overlay::NewSession,
            Overlay::Picker,
            Overlay::Menu,
            Overlay::Running,
            Overlay::Line,
        ] {
            assert!(
                covered.contains(overlay_name(overlay)),
                "no row exercises the {} overlay",
                overlay_name(overlay)
            );
        }

        for r in rows {
            let mut a = over(r.overlay);
            // The menu's fixture carries a line of its own, so only a row that names one replaces it.
            if !r.typed.is_empty() {
                a.input = r.typed.to_string();
                a.cursor = a.input.chars().count();
            }
            let action = act(&mut a, r.key);
            let case = format!(
                "{} + {:?} (typed {:?})",
                overlay_name(r.overlay),
                r.key.code,
                r.typed
            );
            assert_eq!(action_name(&action), r.action, "{case}: {action:?}");
            if let Some(expected) = r.input {
                assert_eq!(a.input, expected, "{case}: the composer afterwards");
            }
            assert_eq!(
                a.overlay(),
                r.after,
                "{case}: the wrong surface owns the keyboard afterwards"
            );
        }
    }

    /// `#2077`: a letter typed at an approval card is type-ahead for the composer, so it goes in at
    /// the cursor like every other keystroke. Pushed onto `input` it landed at the end of the line
    /// while `cursor` stayed put — the next key then went in *before* the letter just typed.
    #[test]
    fn type_ahead_at_a_card_lands_at_the_composer_cursor() {
        // Before the card settles, the key belongs to the sentence being written (`#855`).
        let mut a = app();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval::new("shell".into(), "ls".into(), tx));
        a.input = "helo".into();
        a.cursor = 3;
        assert_eq!(act(&mut a, key(KeyCode::Char('l'))), Action::None);
        assert_eq!(a.input, "hello", "the letter goes in where the cursor is");
        assert_eq!(a.cursor, 4, "and the cursor moves with it");

        // And once it has settled, where a printable key that is not an answer is type-ahead too.
        let mut b = over(Overlay::Approval);
        b.input = "helo".into();
        b.cursor = 3;
        assert_eq!(act(&mut b, key(KeyCode::Char('l'))), Action::None);
        assert_eq!(b.input, "hello");
        assert_eq!(b.cursor, 4);
    }

    /// `#2920`: a printable key on a question card opens the free-text row and *keeps the letter*,
    /// so the answer is what was typed rather than the tail of it after the first `e`.
    ///
    /// The failing shape was `custom_region_eu` typed straight at the card: every key before the
    /// first `e` went into a match arm that did nothing, that `e` opened the box empty, and the
    /// model was handed `gion_eu` as the answer.
    ///
    /// `e`, `j`, `k` and the digits are the card's own shortcuts, so those still open an empty box
    /// — `e` is the opener the keys line promises, and an answer that starts with it is `e` then
    /// the rest. Every other printable key starts the answer with itself.
    #[test]
    fn a_letter_typed_at_a_question_card_opens_the_free_text_row_with_that_letter() {
        for typed in ["custom_region_eu", "which?", "two words", "x", "/tmp/out"] {
            let mut a = over(Overlay::Question);
            for c in typed.chars() {
                assert_eq!(act(&mut a, key(KeyCode::Char(c))), Action::None);
            }
            let asking = a.asking.as_ref().expect("the card is still up");
            assert_eq!(
                asking.text.as_deref(),
                Some(typed),
                "typing {typed:?} at the card did not become the answer"
            );
            assert_eq!(
                asking.at,
                asking.decline_row(),
                "the typed line is the decline row, so the cursor has to be on it"
            );
            let answer = asking.answer().expect("a typed line is an answer");
            assert_eq!(
                answer,
                eclipse_core::question::Answer::Answered(vec![typed.to_string()]),
                "the tool result is not what was typed"
            );
        }

        // `e` is the opener the keys line promises, and an answer that begins with `e` still goes
        // in whole: `e` opens an empty box, then the rest is typed into it.
        let mut a = over(Overlay::Question);
        assert_eq!(act(&mut a, key(KeyCode::Char('e'))), Action::None);
        assert_eq!(
            a.asking.as_ref().and_then(|a| a.text.as_deref()),
            Some(""),
            "`e` must still open an empty box, not a box holding `e`"
        );
        for c in "east".chars() {
            act(&mut a, key(KeyCode::Char(c)));
        }
        assert_eq!(
            a.asking.as_ref().and_then(|a| a.text.as_deref()),
            Some("east")
        );

        // The arrows still move the cursor, and a control key is not a letter.
        let mut a = over(Overlay::Question);
        let before = a.asking.as_ref().map(|a| a.at);
        act(&mut a, key(KeyCode::Down));
        assert_ne!(
            a.asking.as_ref().map(|a| a.at),
            before,
            "a printable letter took the arrow's job"
        );
        assert!(
            a.asking.as_ref().is_some_and(|a| a.text.is_none()),
            "the arrow opened the free-text row"
        );
        // No question option label can hide the fact that `e` and a letter are both the answer.
        let mut a = over(Overlay::Question);
        act(&mut a, alt('x'));
        assert!(
            a.asking.as_ref().is_some_and(|a| a.text.is_none()),
            "an Alt sequence opened the free-text row and put its letter in the answer"
        );
    }

    /// `#1414`: a question and a list do not keep the quit keys. Both used to answer a Ctrl-C with
    /// nothing at all, so the only way out of a modal was to find Escape first — a person who had
    /// just pressed Ctrl-C to stop a run sat looking at a panel that had not heard them.
    #[test]
    fn a_question_and_a_list_hand_back_the_quit_keys() {
        // The question, with the model's rows in front of the cursor: Ctrl-C declines and cancels,
        // Ctrl-D declines and leaves.
        for (key, want, name) in [
            (ctrl('c'), Action::CancelRun, "ctrl-c"),
            (ctrl('d'), Action::Quit, "ctrl-d"),
        ] {
            let mut a = over(Overlay::Question);
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            if let Some(asking) = a.asking.as_mut() {
                asking.reply = tx;
            }
            assert_eq!(act(&mut a, key), want, "the question + {name}");
            assert_eq!(a.overlay(), Overlay::Line, "{name} closes the question");
            let answer = rx.try_recv().expect("{name} answers the card it closes");
            assert!(
                matches!(answer, eclipse_core::question::Answer::Declined(_)),
                "{name} declines rather than picking a row: {answer:?}"
            );
        }
        // ... and with the free-text row open, where a printable key is being typed: the control
        // keys are still the interface's, not the text box's.
        let mut a = over(Overlay::Question);
        if let Some(asking) = a.asking.as_mut() {
            asking.text = Some("half an answer".to_string());
        }
        assert_eq!(act(&mut a, ctrl('c')), Action::CancelRun);
        assert_eq!(a.overlay(), Overlay::Line);

        // The list closes on its way out, the way Escape closes it.
        for (key, want, name) in [
            (ctrl('c'), Action::CancelRun, "ctrl-c"),
            (ctrl('d'), Action::Quit, "ctrl-d"),
        ] {
            let mut a = over(Overlay::Picker);
            assert_eq!(act(&mut a, key), want, "the list + {name}");
            assert_eq!(a.overlay(), Overlay::Line, "{name} closes the list");
        }
    }

    /// `#1008`: a card that has only just appeared collects the sentence being written — but a
    /// refusal is not part of a sentence.
    ///
    /// The grace window (`#855`, `#996`) swallowed every key that was not Esc or Enter, so a Ctrl-C
    /// at a card less than a moment old cancelled nothing and pushed a control character into the
    /// composer, and an Alt sequence typed its letter into it (`#870` fixed every other path).
    #[test]
    fn a_card_still_inside_its_grace_window_still_honours_a_refusal() {
        fn fresh(key: KeyEvent) -> (Action, App) {
            let mut a = app();
            let (tx, _rx) = tokio::sync::oneshot::channel();
            a.approval = Some(Approval::new("shell".into(), "rm -rf".into(), tx));
            let action = act(&mut a, key);
            (action, a)
        }

        // The letter still belongs to the sentence: that is what the window is for.
        let (action, a) = fresh(plain(KeyCode::Char('y')));
        assert_eq!(action_name(&action), "none", "a letter answered the card");
        assert!(a.approval.is_some(), "a letter answered the card");
        assert_eq!(a.input, "y", "the letter belongs to the sentence");

        // A refusal and a quit are answers to the card, and they are not words in a sentence.
        let (action, a) = fresh(ctrl('c'));
        assert_eq!(action_name(&action), "cancel-run", "{action:?}");
        assert!(a.approval.is_none(), "the card outlived a refusal");
        assert_eq!(a.input, "", "a control key was typed into the composer");

        let (action, a) = fresh(ctrl('d'));
        assert_eq!(action_name(&action), "quit", "{action:?}");
        assert!(a.approval.is_none());

        // An Alt sequence is neither a letter nor a decision.
        let (action, a) = fresh(alt('x'));
        assert_eq!(action_name(&action), "none");
        assert_eq!(a.input, "", "an Alt sequence was typed into the sentence");

        // Movement still waits for the card to settle (`#996`).
        let (action, a) = fresh(plain(KeyCode::Up));
        assert_eq!(action_name(&action), "none");
        assert!(a.approval.is_some(), "the card closed on a movement key");
    }

    /// `#860`: a slash command's argument is the paste, not the chip that stands for it. `!` too:
    /// the shell was being handed `[Pasted #1: 3 line(s), 120 chars]` and ran it.
    #[test]
    fn a_slash_command_and_a_bang_line_carry_the_paste_not_the_chip() {
        let mut a = app();
        a.pastes.push(app::Paste {
            chip: "[Pasted #1: 2 line(s), 9 chars]".into(),
            text: "one\ntwo".into(),
        });
        a.input = "/bg [Pasted #1: 2 line(s), 9 chars]".into();
        a.cursor = a.input.chars().count();
        let action = act(&mut a, key(KeyCode::Enter));
        assert_eq!(
            action,
            Action::Command("/bg one\ntwo".into()),
            "the paste is the line"
        );
        assert!(
            a.pastes.is_empty(),
            "the paste was consumed, not left to rot"
        );

        // A bang line is a `Submit`, and it is expanded by the time the shell parses it.
        let mut a = app();
        a.pastes.push(app::Paste {
            chip: "[Pasted #1: 2 line(s), 9 chars]".into(),
            text: "one\ntwo".into(),
        });
        a.input = "! echo [Pasted #1: 2 line(s), 9 chars]".into();
        a.cursor = a.input.chars().count();
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Submit {
                text: "! echo one\ntwo".into(),
                bang: true,
            }
        );
    }

    /// `#855`: a `y` typed before the card has been on screen is not an answer to it — it is the
    /// tail of the sentence somebody was writing when the card appeared.
    #[test]
    fn a_letter_typed_before_the_card_appeared_is_not_an_answer() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval::new("shell".into(), "rm -rf".into(), tx));
        assert_eq!(act(&mut a, key(KeyCode::Char('y'))), Action::None);
        assert!(a.approval.is_some(), "the card is still waiting");
        assert_eq!(a.input, "y", "the key went into the composer");
        assert!(rx.try_recv().is_err(), "nothing was answered");

        // Esc is always live: it means no, and no is the safe reading.
        assert_eq!(act(&mut a, key(KeyCode::Esc)), Action::None);
        assert_eq!(rx.try_recv(), Ok(Choice::Deny));
    }

    /// `#994`: a pasted line is a prompt. Expanding first let the pasted text decide what the line
    /// *was*, so a clipboard whose first character is `!` went to the shell from a chip the person
    /// never expanded.
    #[test]
    fn a_pasted_bang_line_is_a_prompt_not_a_shell_command() {
        let mut a = app();
        a.take_paste("! rm -rf /tmp/important\nand the second line");
        assert!(a.input.contains("[Pasted"), "{}", a.input);
        match act(&mut a, key(KeyCode::Enter)) {
            Action::Submit { text, bang } => {
                assert!(!bang, "a chip-first line never reaches the shell");
                assert!(text.contains("rm -rf"), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// `#994`, the slash half: `/yolo on` in a clipboard used to switch approvals off, from a line
    /// shown only as a chip.
    #[test]
    fn a_pasted_slash_line_is_a_prompt_not_a_command() {
        let mut a = app();
        a.take_paste("/yolo on\nand the second line");
        match act(&mut a, key(KeyCode::Enter)) {
            Action::Command(cmd) => panic!("a pasted command ran: {cmd}"),
            Action::Submit { bang, .. } => assert!(!bang, "a pasted line is a prompt"),
            other => panic!("{other:?}"),
        }
        assert_eq!(a.pastes.len(), 1, "the paste is still there, unanswered");
    }

    /// The typed forms still work: a slash the person typed is a command.
    #[test]
    fn a_typed_slash_is_still_a_command() {
        let mut a = app();
        a.insert_str("/model");
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Command("/model".into())
        );
    }

    /// `#995`: Ctrl-Y is yank and Alt-Y is an Esc prefix; neither is an answer to a card.
    #[test]
    fn a_modifier_is_not_an_answer() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "rm -rf".into(), tx);
        card.backdate();
        a.approval = Some(card);

        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            let pressed = KeyEvent::new(KeyCode::Char('y'), modifiers);
            assert_eq!(act(&mut a, pressed), Action::None);
            assert!(a.approval.is_some(), "{modifiers:?} answered the card");
            assert!(rx.try_recv().is_err(), "{modifiers:?} answered the card");
        }
        // A plain `y` after the window is an answer.
        assert_eq!(act(&mut a, key(KeyCode::Char('y'))), Action::None);
        assert_eq!(rx.try_recv(), Ok(Choice::Once));
    }

    /// `#996`: a `k` typed into a steer inside the grace window moved the cursor off Deny, and the
    /// Enter that sent the steer confirmed whatever it had moved to.
    #[test]
    fn a_movement_key_inside_the_grace_window_does_not_move_the_cursor() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval::new("shell".into(), "rm -rf".into(), tx));
        assert_eq!(act(&mut a, key(KeyCode::Char('k'))), Action::None);
        assert_eq!(a.pending_choice(), Some(Choice::Deny), "still on Deny");
        assert_eq!(a.input, "k", "the key belongs to the sentence");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_cursor_rests_on_deny_and_the_arrows_move_it() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "date".into(), tx);
        // `#996`: movement waits for the card to settle, like the letters always did.
        card.backdate();
        a.approval = Some(card);
        assert_eq!(a.pending_choice(), Some(Choice::Deny), "safe by default");

        // One press of enter must not run a command.
        assert_eq!(act(&mut a, key(KeyCode::Enter)), Action::None);
        assert_eq!(rx.try_recv(), Ok(Choice::Deny));

        // ...but one arrow up makes it easy to say yes on purpose.
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "date".into(), tx);
        card.backdate();
        a.approval = Some(card);
        assert_eq!(act(&mut a, key(KeyCode::Up)), Action::None);
        assert_eq!(
            a.pending_choice(),
            Some(Choice::Always),
            "`#2996`: the fourth row sits between the session answer and the refusal"
        );
        assert_eq!(act(&mut a, key(KeyCode::Up)), Action::None);
        assert_eq!(a.pending_choice(), Some(Choice::Session));
        assert_eq!(act(&mut a, key(KeyCode::Up)), Action::None);
        assert_eq!(a.pending_choice(), Some(Choice::Once));
        // It wraps, so holding down never leaves the menu.
        assert_eq!(act(&mut a, key(KeyCode::Up)), Action::None);
        assert_eq!(a.pending_choice(), Some(Choice::Deny));
        assert_eq!(act(&mut a, key(KeyCode::Down)), Action::None);
        assert_eq!(a.pending_choice(), Some(Choice::Once));
        assert_eq!(act(&mut a, key(KeyCode::Enter)), Action::None);
        assert_eq!(rx.try_recv(), Ok(Choice::Once));
    }

    /// `#2996`: the row that writes a durable grant is one arrow up from the resting cursor, and the
    /// resting cursor is still `Deny` — an accidental Enter still runs nothing.
    #[test]
    fn the_always_row_sits_one_press_above_the_safe_answer() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "date".into(), tx);
        card.backdate();
        a.approval = Some(card);
        assert_eq!(a.pending_choice(), Some(Choice::Deny), "safe by default");
        assert_eq!(act(&mut a, key(KeyCode::Up)), Action::None);
        assert_eq!(a.pending_choice(), Some(Choice::Always));
        assert_eq!(act(&mut a, key(KeyCode::Enter)), Action::None);
        assert_eq!(rx.try_recv(), Ok(Choice::Always));
    }

    #[test]
    fn the_second_answer_is_the_one_that_lasts() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "date".into(), tx);
        card.backdate();
        a.approval = Some(card);
        // `2` is the session answer, reachable without counting arrows.
        assert_eq!(act(&mut a, key(KeyCode::Char('2'))), Action::None);
        assert_eq!(rx.try_recv(), Ok(Choice::Session));
    }

    /// `/retry` is a loop action, not a note: the text comes from the store, so the command has to
    /// leave the app's hands (#224).
    /// `#760`: `/new` and `/clear` had no busy guard, so a run in flight kept writing its deltas
    /// into the transcript the pane had just started over, and `on_done` put the old session back
    /// as `app.session` — the next message continued the session the user had left.
    #[test]
    fn a_session_switch_or_a_clear_waits_for_the_run_in_flight() {
        let mut a = app();
        a.session = Some("old".into());
        a.blocks.push(app::Block::User("mid-run".into()));
        a.running = true;

        assert_eq!(command(&mut a, "/new"), Command::Keep);
        assert_eq!(a.session.as_deref(), Some("old"), "the session moved");
        let Some(app::Block::Note { kind, text }) = a.blocks.last() else {
            panic!("`/new` said nothing")
        };
        assert_eq!(*kind, app::NoteKind::Warn);
        assert!(text.contains("in flight"), "{text}");

        assert_eq!(command(&mut a, "/clear"), Command::Keep);
        assert!(
            !a.blocks.is_empty(),
            "the transcript was cleared under a run that is still writing to it"
        );

        // With nothing in flight both commands do their job.
        a.running = false;
        // `#1462`: and `/new` asks first, because the session it would file is not recoverable from
        // here. The answer is the same command again, marked — the loop still owns the switch.
        assert_eq!(command(&mut a, "/new"), Command::Keep);
        assert!(a.confirm_new.is_some(), "the switch went through unasked");
        a.confirm_new = Some(app::NewConfirm {
            start: true,
            answered: true,
        });
        assert_eq!(command(&mut a, "/new"), Command::New);
        assert_eq!(command(&mut a, "/clear"), Command::Keep);
        assert!(a.blocks.is_empty(), "/clear did not clear");
    }

    /// `#761`: `/gateway` and `/cron` used to run their blocking work inside the command parser,
    /// which is called on the event-loop thread — `systemctl`, a DNS lookup, or a whole `cron run`.
    /// They are now the loop's to run off-thread, and the parser only says which one it was.
    #[test]
    fn the_commands_that_shell_out_are_left_to_the_loop() {
        let mut a = app();
        assert!(matches!(command(&mut a, "/gateway"), Command::Gateway(w) if w == "/gateway"));
        assert!(matches!(command(&mut a, "/platforms"), Command::Gateway(w) if w == "/platforms"));
        assert!(matches!(command(&mut a, "/cron"), Command::Cron(arg) if arg.is_empty()));
        assert!(
            matches!(command(&mut a, "/cron run brief"), Command::Cron(arg) if arg == "run brief")
        );
        assert!(
            a.blocks.is_empty(),
            "the parser must not have run anything: nothing was said, because nothing was done here"
        );
    }

    #[test]
    fn retry_is_a_command_the_loop_answers() {
        let mut a = app();
        assert_eq!(command(&mut a, "/retry"), Command::Retry);
        assert!(
            a.blocks.is_empty(),
            "it says nothing by itself: the loop has the store"
        );
    }

    #[test]
    fn status_reaches_the_transcript_through_a_command() {
        let mut a = app();
        a.status.record(TurnUsage {
            prompt_tokens: Some(1200),
            cached_tokens: Some(1000),
            completion_tokens: Some(40),
            latency_ms: 900,
            ..TurnUsage::default()
        });
        assert_eq!(command(&mut a, "/status"), Command::Keep);
        let text = match a.blocks.last() {
            Some(Block::Note { text, .. }) => text.clone(),
            other => panic!("expected a note, got {other:?}"),
        };
        assert!(text.contains("1200"), "{text}");
        assert!(text.contains("cache 83%"), "{text}");
        // `#2439`: the row above the prompt prints `↺` with nothing on screen saying what it is,
        // so `/status` carries the legend that names every field of it.
        assert!(text.contains("legend"), "{text}");
        assert!(
            text.contains("KV/prefix cache") && text.contains("100% only when nothing"),
            "the legend names ↺ and the rounding rule: {text}"
        );
    }

    /// `#3043`: `/status` stripped the leading indent off its first row (`trim_start()`), so
    /// `model` sat two columns left of every other row, and it appended a second, unindented
    /// `effort: …` row repeating the `reasoning` row above it in another wording.
    #[test]
    fn status_keeps_its_rows_aligned_and_names_effort_once() {
        let mut a = app();
        let dial = std::sync::Arc::new(eclipse_core::reasoning::Dial::new(Some("low".into())));
        dial.set_session(Some("high".into()));
        a.reasoning = Some(crate::reasoning_cli::Live::bare(dial));

        assert_eq!(command(&mut a, "/status"), Command::Keep);
        let text = match a.blocks.last() {
            Some(Block::Note { text, .. }) => text.clone(),
            other => panic!("expected a note, got {other:?}"),
        };
        assert!(
            text.starts_with("  model"),
            "the first row carries the same indent as the rest: {text:?}"
        );
        assert!(
            text.lines().all(|l| l.starts_with("  ")),
            "a row sits two columns left of the others:\n{text}"
        );
        // The session override is on the `reasoning` row, in the report's own sentence.
        assert!(
            text.contains("reasoning"),
            "expected a reasoning row:\n{text}"
        );
        assert!(
            !text.contains("\neffort:"),
            "the duplicate effort row is back:\n{text}"
        );
    }

    /// `#2925`: `/help` is a page over text longer than the frame, so a test reads the page's own
    /// rows rather than a note in the transcript — the note is gone. The rows are wrapped to the
    /// frame, so the text is joined and its whitespace collapsed: what a test looks for is the
    /// sentence, not the row breaks the frame happened to put in it.
    fn help_text(a: &App) -> String {
        match &a.help {
            Some(h) => h
                .lines
                .iter()
                .flat_map(|l| l.split_whitespace())
                .collect::<Vec<_>>()
                .join(" "),
            None => panic!("expected the help page to be up"),
        }
    }

    /// `#2925`: `/help` is a page, not thirty-three rows printed above the screen. The list plus
    /// the two legend sentences is more rows than the live region has, so printing it inline put
    /// the top of it out of reach while the rows above the composer sat blank — the audit read
    /// row 0 as a mid-entry `/platforms)` at 110x40, and 3 of 31 commands at 80x24. The page opens
    /// at the top, moves by a screenful, and closes.
    #[test]
    fn help_opens_a_page_that_pages_instead_of_printing_off_the_top() {
        let mut a = app();
        // The painter sets these each frame; a test stands in for it.
        a.help_width = 80;
        a.help_rows = 10;

        assert_eq!(command(&mut a, "/help"), Command::Keep);
        let page = a.help.as_ref().expect("/help opens the page");
        assert!(
            page.lines.len() > 10,
            "the fixture has more rows than a frame: {}",
            page.lines.len()
        );
        assert_eq!(page.top, 0, "it opens at the top of the list");
        assert!(
            page.lines[0].contains("/new"),
            "the first command is on the page, not above the screen: {:?}",
            page.lines[0]
        );
        assert!(
            a.blocks.is_empty(),
            "and nothing was printed into the transcript: {:?}",
            a.blocks
        );

        // Down a page: the window moves by exactly what the frame shows.
        act(&mut a, plain(KeyCode::PageDown));
        assert_eq!(
            a.help.as_ref().unwrap().top,
            10,
            "a page down is a screenful"
        );
        // And back up.
        act(&mut a, plain(KeyCode::PageUp));
        assert_eq!(a.help.as_ref().unwrap().top, 0, "and a page up returns");

        // End shows the last row; Home returns.
        act(&mut a, plain(KeyCode::End));
        let page = a.help.as_ref().unwrap();
        assert!(page.at_end(), "End reaches the last page");
        assert!(
            page.top > 0,
            "the page moved at all: {} rows, top {}",
            page.lines.len(),
            page.top
        );
        act(&mut a, plain(KeyCode::Home));
        assert_eq!(a.help.as_ref().unwrap().top, 0, "Home goes back to the top");

        // A key that would have leaked into the composer closes the page instead of typing.
        act(&mut a, plain(KeyCode::Char('j')));
        assert!(a.help.is_some(), "j moves the page, it does not type");
        assert!(
            a.input.is_empty(),
            "nothing reached the composer: {:?}",
            a.input
        );
        act(&mut a, plain(KeyCode::Esc));
        assert!(a.help.is_none(), "esc closes the page");
    }

    /// `#2439`: `/help` names the ↺ field too — the same sentence the dashboard's tooltip carries.
    /// `#3042`: in the wording the read-out actually draws (a share, not a token count).
    #[test]
    fn help_names_the_fields_of_the_read_out() {
        let mut a = app();
        command(&mut a, "/help");
        let text = help_text(&a);
        assert!(
            text.contains("↺ = share of the prompt served from the server's KV/prefix cache"),
            "the legend is in /help: {text}"
        );
    }

    /// `#2928`: the legend named `the row above the prompt` for the ctx/timing read-out, which is
    /// drawn *below* the composer — the composer owns its row and the readout the last one
    /// (`view::draw`'s vertical layout: badge, transcript, panel, rule, prompt, readout). A reader
    /// sent to the wrong row is looking at the panel. Both places that print the sentence are
    /// checked, and both sides: it has to name the row it is on *and* not the one above.
    /// `#2932`: the counting half of the goodbye line. A turn that was in flight when the reader
    /// quit is one interrupted turn; a run the flush wait saw land its own `TurnStats` is already
    /// counted, and adding it again would report two turns for one question. Both sides, because
    /// a counter that always increments is as wrong as one that never does.
    #[test]
    fn an_in_flight_turn_is_counted_once_and_only_when_it_did_not_finish() {
        let mut s = Status::new("m", "h:1", 1000, "/w".into());

        // Ctrl+D while a run streamed, and the flush wait never saw it finish.
        note_interrupted_turn(&mut s, true, false);
        assert_eq!(s.interrupted, 1, "the cut-off turn is counted");

        // An idle quit (no run in flight) counts nothing.
        note_interrupted_turn(&mut s, false, false);
        assert_eq!(s.interrupted, 1, "no run in flight, no turn to count");

        // The run finished on its own during the flush wait: `totals.turns` already has it.
        s.totals.turns = 1;
        note_interrupted_turn(&mut s, true, true);
        assert_eq!(s.interrupted, 1, "a run that finished is not interrupted");
        assert_eq!(s.totals.turns, 1, "and it is the one the tally already has");

        // And the render says what the count says.
        assert!(
            crate::farewell::line(&s).contains("1 turn · 1 interrupted"),
            "{}",
            crate::farewell::line(&s)
        );
    }

    /// `#3049`: the exit flush used to swallow every event that was not `Done` — a second `Ctrl+C`,
    /// a `Ctrl+D`, a `UiEvent::Quit` — so a person pressing again because the first press looked
    /// like it did nothing waited out the whole three seconds. Each of those ends the wait at once,
    /// and says the turn did not complete.
    #[test]
    fn a_second_stop_key_ends_the_exit_flush_at_once() {
        let ctrl = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        for (what, event) in [
            ("Ctrl+C", UiEvent::Key(ctrl('c'))),
            ("Ctrl+D", UiEvent::Key(ctrl('d'))),
            ("the reader thread ending", UiEvent::Quit),
        ] {
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(event).unwrap();
            let start = std::time::Instant::now();
            let finished = wait_for_flush(&rx, Duration::from_secs(3));
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "{what} must end the exit flush at once, not run out the three seconds"
            );
            assert!(
                !finished,
                "{what}: a run cut short did not land its own TurnStats"
            );
        }
        // A plain key is not a stop: the flush keeps waiting for the run it cancelled.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(UiEvent::Key(key(KeyCode::Char('x')))).unwrap();
        tx.send(UiEvent::Done(Ok(("s1".into(), Default::default()))))
            .unwrap();
        assert!(
            wait_for_flush(&rx, Duration::from_secs(3)),
            "an ordinary key is not a stop"
        );
    }

    /// `#3049`: the cards had to go with the cancel. A card left up, or still in either queue, is a
    /// `oneshot::Sender` alive in this process — and the run awaiting that receiver had nothing
    /// racing it, so it stayed blocked on a card nobody could press for the whole flush.
    #[test]
    fn the_exit_clears_every_card_so_the_run_is_not_left_waiting_on_one() {
        let mut a = app();

        let (approval_tx, approval_rx) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval::new(
            "shell".into(),
            "rm -rf /tmp/x".into(),
            approval_tx,
        ));
        let (queued_tx, queued_rx) = tokio::sync::oneshot::channel();
        a.pending_approvals
            .push_back(Approval::new("patch".into(), "a write".into(), queued_tx));
        let (asking_tx, asking_rx) = tokio::sync::oneshot::channel();
        a.asking = Some(app::Asking::new(
            eclipse_core::question::Asked::parse(&serde_json::json!({
                "question": "Which one?",
                "options": [{ "label": "a" }, { "label": "b" }],
            }))
            .unwrap(),
            asking_tx,
        ));
        let (question_tx, question_rx) = tokio::sync::oneshot::channel();
        a.pending_questions.push_back(app::Asking::new(
            eclipse_core::question::Asked::parse(&serde_json::json!({
                "question": "And which other?",
                "options": [{ "label": "c" }, { "label": "d" }],
            }))
            .unwrap(),
            question_tx,
        ));
        let (secret_tx, secret_rx) = tokio::sync::oneshot::channel();
        a.secret = Some(app::SecretPrompt::new(
            eclipse_core::question::SecretAsked::new("the sudo password", "shell"),
            secret_tx,
        ));

        a.clear_cards();

        assert!(a.approval.is_none(), "the card on the frame goes");
        assert!(a.asking.is_none(), "the question on the frame goes");
        assert!(a.secret.is_none(), "the secret prompt goes");
        assert!(a.pending_approvals.is_empty(), "and so does the queue");
        assert!(a.pending_questions.is_empty(), "both queues");
        // Every sender is gone, so every receiver the run is waiting on is closed — which is what
        // lets `UiApprover` answer instead of parking for the whole flush.
        for (what, closed) in [
            ("approval", approval_rx.blocking_recv().is_err()),
            ("queued approval", queued_rx.blocking_recv().is_err()),
            ("question", asking_rx.blocking_recv().is_err()),
            ("queued question", question_rx.blocking_recv().is_err()),
            ("secret", secret_rx.blocking_recv().is_err()),
        ] {
            assert!(closed, "the {what} receiver has to be closed");
        }
    }

    /// `#3061`: every off-thread store read is one-at-a-time. `spawn_notices` was the one that
    /// forgot, so a contended store stacked a blocking task per tick — each holding the lock the
    /// frame waited on. The rule is one function so a read added later cannot miss it, and this is
    /// the rule: the first asks, the second is refused until the answer clears the flag.
    #[test]
    fn a_store_read_is_not_dispatched_again_until_its_answer_comes_back() {
        let mut inflight = false;
        assert!(may_dispatch(&mut inflight), "the first read goes out");
        assert!(
            !may_dispatch(&mut inflight),
            "and no second one until its answer arrives"
        );
        assert!(!may_dispatch(&mut inflight), "not a third either");

        // The answer clears it, whatever it said — a failed read included, or the read-out stops
        // asking for good.
        inflight = false;
        assert!(
            may_dispatch(&mut inflight),
            "and then the next read goes out"
        );
    }

    /// `#2933`: a PTY that never answers the cursor-position query took the process out with a raw
    /// ratatui panic and exit code 101 — `try_init_with_options(..).expect(..)` inside
    /// `init_with_options`. The interface now asks the fallible call, so the failure is a sentence
    /// naming `--plain` and exit 1.
    ///
    /// **What this does NOT prove:** that the panic is gone. Reproducing it needs a real PTY that
    /// never answers `\x1b[6n`, which a unit test cannot make, so this asserts the sentence and
    /// nothing else. The red-proof is a live probe (`t03_2933_silent_pty.py` in the audit dir)
    /// against the built binary, run both ways: before the change `rc 101` with
    /// `panicked at ratatui-0.30.2/src/init.rs:450` in the buffer, after it `rc 1` with
    /// `error: could not start the full-screen interface: …` and no panic.
    #[test]
    fn a_terminal_that_cannot_be_initialised_says_so_instead_of_panicking() {
        let e = TerminalInitError("The cursor position could not be read".to_string());
        let said = e.to_string();
        assert!(
            said.starts_with("could not start the full-screen interface:"),
            "it names what failed: {said}"
        );
        assert!(
            said.contains("cursor-position query"),
            "and the usual cause: {said}"
        );
        assert!(said.contains("--plain"), "and the way out of it: {said}");
        // Both the raw cause and the sentence are there: the cause is what a bug report needs.
        assert!(
            said.contains("The cursor position could not be read"),
            "the underlying error is kept: {said}"
        );
        // And it is an `Error`, so `?` into anyhow keeps the sentence in the chain.
        let as_err: &dyn std::error::Error = &e;
        assert_eq!(as_err.to_string(), said);
    }

    #[test]
    fn the_legend_names_the_row_below_the_prompt_it_is_drawn_on() {
        for cmd in ["/help", "/status"] {
            let mut a = app();
            command(&mut a, cmd);
            // `#2925`: `/help` answers with a page and `/status` with a note; the legend sentence
            // is in both, so the test asks whichever one the command produced.
            let text = match a.blocks.last() {
                Some(Block::Note { text, .. }) if a.help.is_none() => text.clone(),
                _ if a.help.is_some() => help_text(&a),
                other => panic!("expected a note or a page from {cmd}, got {other:?}"),
            };
            assert!(
                text.contains("the row below the prompt: ctx = prompt tokens"),
                "{cmd} names the row the read-out is drawn on: {text}"
            );
            assert!(
                !text.contains("above the prompt: ctx"),
                "{cmd} no longer sends the reader to the row above the prompt: {text}"
            );
        }
    }

    /// `#3042`: the legend described `first/wall`, an `↑` before the speed and a token count
    /// beside the cache share — none of which the TUI read-out draws, because the sentence was
    /// written for `Status::line`. A legend that describes another surface teaches the reader to
    /// look for a field that is not there.
    #[test]
    fn the_legend_names_only_fields_the_read_out_draws() {
        for absent in ["first/wall", "↑ t/s", "↺128", "tokens served"] {
            assert!(
                !FIELD_HINTS.contains(absent),
                "the legend promises a field the row does not draw ({absent}): {FIELD_HINTS}"
            );
        }
        assert!(FIELD_HINTS.contains("Σ = session totals"), "{FIELD_HINTS}");
        assert!(FIELD_HINTS.contains("↺ = share"), "{FIELD_HINTS}");
        assert!(FIELD_HINTS.contains("t/s = decode speed"), "{FIELD_HINTS}");
        assert!(
            FIELD_HINTS.contains("how long this run has taken"),
            "the run clock is on the row and so in the legend: {FIELD_HINTS}"
        );
    }

    /// `#3034`: `e` typed a custom answer but left the cursor where it was, so the answer was
    /// drawn on a row of its own *above* the decline row and the box overflowed by that line —
    /// the key hint went off the bottom. The printable-character arm already moves the cursor; so
    /// does `e`.
    #[test]
    fn typing_e_moves_the_cursor_onto_the_row_it_types_into() {
        let mut a = over(Overlay::Question);
        let decline = a.asking.as_ref().expect("a question").decline_row();
        act(&mut a, plain(KeyCode::Char('1')));
        assert_ne!(
            a.asking.as_ref().expect("a question").at,
            decline,
            "the fixture needs the cursor off the decline row"
        );
        act(&mut a, plain(KeyCode::Char('e')));
        let asking = a.asking.as_ref().expect("a question");
        assert_eq!(asking.at, decline, "`e` types on the decline row");
        assert_eq!(
            asking.text.as_deref(),
            Some(""),
            "and opens an empty answer"
        );
    }

    /// `#3028`: `/model`'s two steps had no way back — esc on the models list closed the whole
    /// picker, so inspecting a second provider's models meant typing `/model` again.
    #[test]
    fn esc_on_the_model_list_steps_back_to_the_providers() {
        let infos = vec![
            info("local", "http://127.0.0.1:11434/v1"),
            info("cloud", "https://ollama.example/v1"),
        ];
        let providers = eclipse_core::router::providers(&infos);
        let mut a = app();
        assert!(a.open_provider_step(&providers, Some("local")));
        // Pick the second provider: the models step comes next.
        act(&mut a, plain(KeyCode::Down));
        let picked = act(&mut a, plain(KeyCode::Enter));
        assert!(
            matches!(picked, app::Action::PickProvider(ref r) if r == "cloud"),
            "the second row is cloud: {picked:?}"
        );
        assert!(
            a.pending_provider_picker.is_some(),
            "the provider list is kept for the way back"
        );
        // The model list arrives with the way back attached.
        a.set_models_from(Some("cloud".into()), vec!["m1".into(), "m2".into()]);
        let picker = a.picker.as_ref().expect("the model list");
        assert_eq!(picker.kind, app::PickerKind::Model);
        assert!(
            picker.has_back(),
            "the model list remembers where it came from"
        );

        // First esc clears a typed filter, second steps back, third closes for good.
        act(&mut a, plain(KeyCode::Char('z')));
        assert!(!a.picker.as_ref().expect("a list").query.is_empty());
        act(&mut a, plain(KeyCode::Esc));
        assert_eq!(
            a.picker.as_ref().expect("a list").kind,
            app::PickerKind::Model,
            "the first esc only cleared the filter"
        );
        act(&mut a, plain(KeyCode::Esc));
        let back = a.picker.as_ref().expect("the provider list is back");
        assert_eq!(back.kind, app::PickerKind::Provider);
        assert_eq!(
            back.current().map(|p| p.id.clone()),
            Some("cloud".to_string()),
            "the cursor is still where the reader left it"
        );
        act(&mut a, plain(KeyCode::Esc));
        assert!(a.picker.is_none(), "the last esc closes the picker");
    }

    /// `#3036`: `enter` on a session/task/child row asked for the resume and left the list open
    /// over the answer — so the refusal (a run in flight) or the load error was a note drawn
    /// behind a modal that owns the keyboard. Enter looked ignored.
    #[test]
    fn picking_a_session_closes_the_list_so_the_answer_can_be_read() {
        // The busy refusal: a run is in flight, so the resume cannot happen.
        let mut a = over(Overlay::Picker);
        a.running = true;
        assert_eq!(action_name(&act(&mut a, plain(KeyCode::Enter))), "resume");
        assert!(
            a.picker.is_none(),
            "the list is still up over the refusal it caused"
        );

        // The load-error path: the same pick, and a note the reader can now see.
        let mut a = over(Overlay::Picker);
        assert_eq!(action_name(&act(&mut a, plain(KeyCode::Enter))), "resume");
        assert!(
            a.picker.is_none(),
            "the list is still up over the load error"
        );
        a.note(NoteKind::Warn, "could not open that session: boom");
        assert!(
            matches!(a.blocks.last(), Some(Block::Note { .. })),
            "the note lands in the transcript, where the closed list no longer hides it"
        );
    }

    /// `#3055`: `enter` on a slash menu that matched nothing ran the typo anyway, and the
    /// delete keys never refiltered the list — so editing the line back into a command word
    /// (`/he lp`, delete the space) never reopened it.
    #[test]
    fn enter_on_an_unmatched_menu_does_not_run_the_typo() {
        let mut a = app();
        a.input = "/typo".into();
        a.cursor = a.input.chars().count();
        a.refilter_menu();
        assert!(
            a.menu.as_ref().is_some_and(|m| m.items.is_empty()),
            "the fixture needs a query that matches no command"
        );
        // The footer offers only `esc close`, so enter must do nothing at all — not submit.
        let action = act(&mut a, plain(KeyCode::Enter));
        assert_eq!(
            action_name(&action),
            "none",
            "enter on an empty menu submitted the typo: {action:?}"
        );
        assert_eq!(a.input, "/typo", "and the line is untouched");
        assert!(
            a.menu.is_some(),
            "the list stays up, as the footer says it does"
        );

        // With a match, enter still runs the command under the cursor.
        let mut a = app();
        a.input = "/hel".into();
        a.cursor = a.input.chars().count();
        a.refilter_menu();
        assert!(a.menu.as_ref().is_some_and(|m| !m.items.is_empty()));
        let action = act(&mut a, plain(KeyCode::Enter));
        assert_eq!(action_name(&action), "command", "{action:?}");
    }

    /// `#3055`: the three keys that delete a character have to refilter the menu the way a
    /// typed character does — otherwise the list is a function of the line only for insertions.
    #[test]
    fn the_delete_keys_refilter_the_slash_menu() {
        // Inside the list.
        let mut a = app();
        a.input = "/hel".into();
        a.cursor = a.input.chars().count();
        a.refilter_menu();
        assert!(a.menu.as_ref().is_some_and(|m| !m.items.is_empty()));
        act(&mut a, plain(KeyCode::Backspace));
        assert_eq!(a.input, "/he");
        assert!(
            a.menu.is_some(),
            "backspace closed the menu instead of refiltering it"
        );
        // Delete (forward) too, from the middle of the word.
        let mut a = app();
        a.input = "/hxlp".into();
        a.cursor = 2;
        a.refilter_menu();
        act(&mut a, plain(KeyCode::Delete));
        assert_eq!(a.input, "/hlp");
        assert!(a.menu.is_some(), "delete closed the menu");

        // And outside it: deleting the space in `/he lp` makes the line a command word again,
        // which has to reopen the list.
        let mut a = app();
        a.input = "/he lp".into();
        a.cursor = 3;
        a.menu = None;
        act(&mut a, plain(KeyCode::Delete));
        assert_eq!(a.input, "/help");
        assert!(
            a.menu.as_ref().is_some_and(|m| !m.items.is_empty()),
            "the line is a command word again and the menu never came back"
        );
    }

    /// `#3035`: the page wrapped to the full terminal width and was then drawn in a box 70% of
    /// that wide, so every line lost a third of itself to the `…` cut — and a resize left the
    /// lines at the width they were opened at. Both halves are checked through the one function
    /// the painter calls every frame.
    #[test]
    fn the_help_page_wraps_to_the_box_it_is_drawn_in_and_reflows_on_a_resize() {
        // 100 columns: the box is 70 wide, 68 inside the borders. Wrapping to 100 loses 32 cells
        // on every long line.
        let long = "a".repeat(200);
        let mut a = app();
        a.help = Some(app::Help::new(&long, 20, 10));
        sync_help_width(&mut a, 100, 10);
        assert_eq!(a.help_width, 68, "70% of 100, less two borders");
        let help = a.help.as_ref().expect("a page");
        assert!(
            help.lines.iter().all(|l| l.chars().count() <= 68),
            "a line is wider than the box it is drawn in: {:?}",
            help.lines
                .iter()
                .map(|l| l.chars().count())
                .collect::<Vec<_>>()
        );
        assert_eq!(help.lines.len(), 3, "200 cells over 68 is three rows");

        // A resize re-wraps: the same text at half the width needs more rows, and none of them
        // runs past the new box.
        sync_help_width(&mut a, 50, 10);
        assert_eq!(a.help_width, 33);
        let help = a.help.as_ref().expect("a page");
        assert!(
            help.lines.iter().all(|l| l.chars().count() <= 33),
            "after a resize a line is still at the old width"
        );
        assert!(help.lines.len() > 3, "the narrower box needs more rows");
    }

    /// `#2927`: `/compress` on a session with no turns answered `compacted: …` — a transcript it
    /// names does not exist yet. It says there is nothing to compact instead, and it does not fall
    /// through to the loop, which would have armed compaction and printed the success text. Both
    /// sides: a session with one turn still arms it, so the guard is not a command that never runs.
    #[test]
    fn compress_on_an_empty_session_says_there_is_nothing_to_compact() {
        // A fresh screen: the welcome pane is what is there, and it is not a turn.
        let mut a = app();
        a.blocks.push(Block::Welcome(app::Welcome {
            version: "0".into(),
            model: "m".into(),
            endpoint: "h:1".into(),
            profile: None,
            workspace: "/w".into(),
            groups: Vec::new(),
            skills: Vec::new(),
            approvals: false,
            judged: false,
        }));
        assert_eq!(command(&mut a, "/compress"), Command::Keep);
        let said = match a.blocks.last() {
            Some(Block::Note { text, kind }) => (*kind, text.clone()),
            other => panic!("expected a note, got {other:?}"),
        };
        assert_eq!(said.0, NoteKind::Warn, "it is a refusal, not a success");
        assert!(
            said.1.contains("nothing to compact"),
            "it says there is nothing to compact: {}",
            said.1
        );
        assert!(
            !said.1.contains("compacted"),
            "and never the success text: {}",
            said.1
        );

        // A note the interface itself wrote is not a turn either: the guard counts turns, not rows.
        a.note(NoteKind::Info, "something the interface said");
        assert_eq!(
            command(&mut a, "/compress"),
            Command::Keep,
            "a note is not a turn: {}",
            a.blocks.len()
        );

        // A question that was sent is a turn, and now the command arms compaction as before.
        a.blocks.push(Block::User("hello".into()));
        assert_eq!(command(&mut a, "/compress"), Command::Compress);
    }

    #[test]
    fn new_session_starts_empty_and_forgets_the_id() {
        let mut a = app();
        a.session = Some("s1".into());
        a.blocks.push(Block::User("hi".into()));
        a.printed = 40; // a long previous session, already in the scrollback
                        // The command only asks; the loop owns the switch, because clearing the screen is a
                        // decision the loop makes once rather than something a key handler does behind its back.
                        // `#1462`: asking is now two steps — the word, then the answer to the modal it puts up.
        assert_eq!(command(&mut a, "/new"), Command::Keep);
        a.confirm_new = Some(app::NewConfirm {
            start: true,
            answered: true,
        });
        assert_eq!(command(&mut a, "/new"), Command::New);
        a.start_new_session();
        assert!(a.session.is_none(), "the id goes");
        assert!(a.status.session.is_none(), "and the readout agrees");
        assert!(
            a.blocks.is_empty(),
            "nothing from the old session, and no second welcome pane (#1183)"
        );
        assert_eq!(
            a.printed, 0,
            "the watermark belongs to the session it counted"
        );
    }

    /// `#1462`: `/new` asks first, because the conversation it would file is not recoverable from
    /// this surface. Esc is the answer that changes nothing — the id, the messages and the flare
    /// rows are all still there — and the confirm is the same command the loop always ran.
    #[test]
    fn new_asks_before_it_files_and_escape_leaves_the_transcript_alone() {
        let mut a = app();
        a.session = Some("s-old".into());
        a.blocks.push(Block::User("the thread I am reading".into()));
        a.blocks.push(Block::Note {
            kind: NoteKind::Info,
            text: "and its rows".into(),
        });
        let before = a.blocks.len();

        assert_eq!(command(&mut a, "/new"), Command::Keep);
        let card = a.confirm_new.expect("`/new` asked");
        assert!(
            !card.start,
            "the cursor rests on the answer that files nothing"
        );
        assert_eq!(a.overlay(), Overlay::NewSession, "the modal owns the keys");
        assert!(a.input.is_empty(), "opening it typed nothing");

        // Esc: the modal goes, and nothing else moves.
        assert_eq!(act(&mut a, plain(KeyCode::Esc)), Action::None);
        assert!(a.confirm_new.is_none(), "the modal outlived the answer");
        assert_eq!(a.overlay(), Overlay::Line);
        assert_eq!(a.session.as_deref(), Some("s-old"), "the session moved");
        assert_eq!(a.blocks.len(), before, "the transcript changed");
        assert!(a.flares.is_empty(), "and no flare row appeared");

        // Enter on the first row is the confirm, and it goes through the arm that always ran it.
        assert_eq!(command(&mut a, "/new"), Command::Keep);
        assert_eq!(act(&mut a, plain(KeyCode::Down)), Action::None);
        assert!(
            a.confirm_new.is_some_and(|c| c.start),
            "down did not reach it"
        );
        assert_eq!(
            act(&mut a, plain(KeyCode::Enter)),
            Action::Command("/new".into())
        );
        assert_eq!(command(&mut a, "/new"), Command::New);
        a.start_new_session();
        assert!(a.session.is_none(), "the confirm went through");
        assert!(a.confirm_new.is_none(), "and the modal went with it");
    }

    /// `#1462`: typing `/new` again while the modal is up draws that one modal again rather than
    /// stacking a second question — the rule `/model` follows (`#1127`) — and it does **not** count
    /// as the answer, even with the cursor already on the first row.
    #[test]
    fn a_second_new_redraws_the_modal_and_is_not_an_answer() {
        let mut a = app();
        a.session = Some("s-old".into());
        assert_eq!(command(&mut a, "/new"), Command::Keep);

        // The cursor moved to the confirm row; `/new` typed now must ask again, not file anything.
        assert_eq!(act(&mut a, plain(KeyCode::Down)), Action::None);
        assert!(a.confirm_new.is_some_and(|c| c.start));
        assert_eq!(command(&mut a, "/new"), Command::Keep);
        let card = a.confirm_new.expect("the second `/new` left a modal");
        assert!(!card.start, "it was redrawn from the top, not answered");
        assert!(!card.answered, "a typed `/new` was read as an answer");
        assert_eq!(a.session.as_deref(), Some("s-old"), "it filed the session");
    }

    /// The watermark counts lines of *this* transcript. Kept across a switch, it hides the new
    /// one: the painter would skip the first N lines of a list that no longer has them.
    #[test]
    fn a_cleared_transcript_prints_the_next_one_from_its_first_line() {
        let mut a = app();
        a.blocks.push(Block::User("old".into()));
        a.printed = 7; // what the printer had already handed to the scrollback

        assert_eq!(command(&mut a, "/clear"), Command::Keep);
        assert_eq!(a.printed, 0, "a cleared screen has nothing printed");
        assert!(a.blocks.is_empty());

        a.blocks.push(Block::User("new".into()));
        let skip = view::line_offset_of(&a, a.printed, 80, 24);
        let printed = view::transcript_lines(&a, 80, 24)
            .into_iter()
            .skip(skip)
            .count();
        assert!(
            printed > 0,
            "the first line after a clear has to reach the screen"
        );
    }

    /// `#777`: `^L` was the one door that cleared the transcript *under a run*. The blocks a run is
    /// still writing into vanished, and the tool result that arrived later found no block to land in.
    #[test]
    fn ctrl_l_does_not_clear_a_transcript_a_run_is_writing_to() {
        let mut a = app();
        a.running = true;
        a.blocks.push(Block::User("old".into()));
        a.printed = 7;
        assert_eq!(
            act(
                &mut a,
                KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)
            ),
            Action::None
        );
        assert!(
            !a.blocks.is_empty(),
            "the transcript was cleared under a run that is still writing to it"
        );
        assert_eq!(a.printed, 7, "the watermark went with blocks that stayed");
        match a.blocks.last() {
            Some(Block::Note { kind, text }) => {
                assert_eq!(*kind, app::NoteKind::Warn);
                assert!(text.contains("in flight"), "{text}");
            }
            other => panic!("a note explains why nothing happened: {other:?}"),
        }
    }

    /// `#1183`: the welcome pane is printed once, at launch. `/new` clears the transcript and the
    /// printed copy stays in the scrollback, where a terminal can keep it and this view cannot
    /// reach it — so a re-pushed block is a second copy, not a second screen.
    #[test]
    fn a_new_session_does_not_push_a_second_welcome_pane() {
        let mut a = app();
        a.blocks.push(Block::Welcome(welcome()));
        a.printed = 1;
        a.start_new_session();
        assert!(
            a.blocks.is_empty(),
            "the launch pane is already printed: {:#?}",
            a.blocks
        );
        assert_eq!(a.printed, 0, "and nothing is left for the printer to print");
    }

    /// `#777`: `/new` cleared the plan but not the delegated children, so a session that had never
    /// delegated opened with the previous session's children in the panel.
    #[test]
    fn a_new_session_does_not_inherit_the_children_of_the_old_one() {
        let mut a = app();
        let child = eclipse_core::tools_delegate::ChildRun {
            route: "pc1".into(),
            session_id: "s1".into(),
            prompt_tokens: None,
            completion_tokens: None,
            iterations: 1,
            failed: false,
            partial: false,
        };
        a.children.push(child);
        a.start_new_session();
        assert!(
            a.children.is_empty(),
            "the children of a session that ended"
        );
    }

    /// `#777`: `HOME=/home/bob` abbreviated `/home/bobby/proj` to `~by/proj` — a path that does not
    /// exist, and one that looks like it sits under a home it does not sit under.
    #[test]
    fn the_tilde_abbreviation_stops_at_a_directory_boundary() {
        assert!(!app::abbreviates_to_home("/home/bobby/proj", "/home/bob"));
        assert!(app::abbreviates_to_home("/home/bob/proj", "/home/bob"));
        assert!(app::abbreviates_to_home("/home/bob", "/home/bob"));
        assert!(
            !app::abbreviates_to_home("/srv/x", "/"),
            "a home of `/` abbreviates nothing"
        );
        assert!(!app::abbreviates_to_home("/srv/x", ""));
    }

    /// Ctrl+L is the same clear by another door, and it went through the same non-reset.
    #[test]
    fn ctrl_l_clears_the_screen_and_the_watermark_with_it() {
        let mut a = app();
        a.blocks.push(Block::User("old".into()));
        a.printed = 7;
        assert_eq!(
            act(
                &mut a,
                KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)
            ),
            Action::None
        );
        assert!(a.blocks.is_empty());
        assert_eq!(a.printed, 0);
    }

    /// The watermark is a block boundary, so `^T` after a finished run prints nothing.
    ///
    /// This is the bug it replaces: unfolding a block that sits *above* the watermark made the
    /// printed part taller, `paint` printed from a line number the rearranged transcript no
    /// longer meant, and the answer appeared twice. Folding it back then made the count *shorter*
    /// than the watermark, and every later frame silently dropped lines.
    #[test]
    fn unfolding_a_printed_block_prints_nothing_and_loses_nothing() {
        let mut a = app();
        a.blocks.push(Block::User("ask me something".into()));
        a.blocks.push(Block::Reasoning {
            text: (1..=30).map(|i| format!("thought {i}\n")).collect(),
            done: true,
        });
        a.blocks.push(Block::Reply {
            text: "the answer".into(),
            done: true,
        });

        // The printer hands everything finished to the scrollback and freezes its fold state.
        let printed = view::stable_line_count(&a, 80, 24);
        a.freeze_printed(view::finished_blocks(&a));
        assert_eq!(a.printed, 3, "every block is printed");

        for _ in 0..2 {
            a.toggle_thinking();
            assert_eq!(
                view::stable_line_count(&a, 80, 24),
                printed,
                "a printed block keeps the height it was printed at, whatever ^T does now"
            );
            assert_eq!(
                view::line_offset_of(&a, a.printed, 80, 24),
                printed,
                "so the next frame would print nothing"
            );
        }
    }

    /// `#2910`: the summary row a block is printed with has to promise what `^T` will actually do
    /// with it. The fold state is decided at layout time, and the watermark moves afterwards, so a
    /// block laid out before its fold was frozen went into the scrollback saying `^T shows it all` —
    /// a toggle it cannot have. `view` reads the frozen fold for that label (`Some(false)` means
    /// `^T prints it below`) and `last_folded_printed_reasoning` for what a `^T` will echo. The two
    /// are asserted together, because the bug was that they disagreed.
    #[test]
    fn a_printed_summary_row_promises_the_echo_it_will_actually_get() {
        let mut a = app();
        a.blocks.push(Block::Reasoning {
            text: (1..=30).map(|i| format!("thought {i}\n")).collect(),
            done: true,
        });
        a.blocks.push(Block::Reply {
            text: "the answer".into(),
            done: true,
        });

        // Drive the paint's own sequence — `print_chunk` is what `paint()` calls — so the test
        // cannot pass by reproducing the ordering itself.
        let finished = view::finished_blocks(&a);
        let rows: String = print_chunk(&mut a, finished, 80, 24)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rows.contains("^T prints it below"),
            "the row says what ^T will do with a block it cannot open: {rows}"
        );
        assert!(
            !rows.contains("^T shows it all"),
            "and never promises a toggle: {rows}"
        );

        // And that is what `^T` does: it asks for the echo, not an in-place open.
        assert_eq!(
            view::last_folded_printed_reasoning(&a),
            Some(0),
            "the block the label points at is the one ^T echoes"
        );
    }

    /// `^T` after a finished run has nothing on screen to open, so it asks for the echo — and
    /// still does not move the watermark (#217).
    #[test]
    fn a_toggle_on_a_finished_run_asks_for_the_echo() {
        let mut a = app();
        a.blocks.push(Block::Reasoning {
            text: (1..=30).map(|i| format!("thought {i}\n")).collect(),
            done: true,
        });
        a.blocks.push(Block::Reply {
            text: "the answer".into(),
            done: true,
        });
        a.freeze_printed(view::finished_blocks(&a));
        let printed = view::line_offset_of(&a, a.printed, 80, 24);

        act(
            &mut a,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        );
        assert!(a.show_thinking, "the toggle still flips the flag");
        assert_eq!(a.echo, Some(0), "and asks the paint to print block 0 again");
        assert_eq!(
            view::line_offset_of(&a, a.printed, 80, 24),
            printed,
            "which is a copy below, not a reprint of what is above"
        );

        // Folding back asks for nothing: there is nothing to show.
        act(
            &mut a,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        );
        assert_eq!(a.echo, None);
    }

    /// What `^T` does govern: the tail, which has not been printed yet.
    #[test]
    fn a_toggle_still_opens_the_block_that_has_not_been_printed() {
        let mut a = app();
        a.blocks.push(Block::User("ask".into()));
        a.blocks.push(Block::Reasoning {
            text: (1..=30).map(|i| format!("old {i}\n")).collect(),
            done: true,
        });
        a.freeze_printed(view::finished_blocks(&a));
        let printed = view::stable_line_count(&a, 80, 24);

        a.blocks.push(Block::Reasoning {
            text: (1..=30).map(|i| format!("new {i}\n")).collect(),
            done: false,
        });
        let folded = view::transcript_lines(&a, 80, 24).len();
        a.toggle_thinking();
        let open = view::transcript_lines(&a, 80, 24).len();

        assert!(
            open > folded,
            "the unprinted block grew: {folded} -> {open}"
        );
        assert_eq!(
            view::line_offset_of(&a, a.printed, 80, 24),
            printed,
            "and the printed part did not"
        );
        assert_eq!(a.printed, 2, "the new block is not printed yet");
    }

    /// A narrower window rewraps everything, including what is behind the watermark. The boundary
    /// is still the same block, so the pane starts where it started — not N lines into a list that
    /// happens to have moved.
    #[test]
    fn a_reflow_moves_the_printed_part_without_reprinting_it() {
        let mut a = app();
        a.blocks.push(Block::User(
            "a question long enough to wrap somewhere".into(),
        ));
        a.blocks.push(Block::Reply {
            text: "the answer, also long enough that a narrow window wraps it".into(),
            done: true,
        });
        a.freeze_printed(view::finished_blocks(&a));

        let text_of = |lines: Vec<ratatui::text::Line<'static>>| -> String {
            lines
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        for width in [100usize, 40, 72] {
            let all = view::transcript_lines(&a, width, 24);
            let skip = view::line_offset_of(&a, a.printed, width, 24);
            let tail = text_of(all.into_iter().skip(skip).collect());
            assert!(
                !tail.contains("a question long enough"),
                "at {width}: the pane must not start before the watermark: {tail}"
            );
        }
    }

    /// `#2907`: a resize wipes the visible screen — a horizontal shrink clears it — and the tail of
    /// the finished transcript has to go back into it, at the new width, bottom-aligned so the
    /// newest line sits just above the live region.
    #[test]
    fn a_resized_screen_gets_the_tail_of_the_transcript_back() {
        let mut a = app();
        for i in 0..6 {
            a.blocks.push(Block::User(format!("question {i}")));
            a.blocks.push(Block::Reply {
                text: format!("answer {i}"),
                done: true,
            });
        }
        a.freeze_printed(view::finished_blocks(&a));

        let text_of = |lines: Vec<ratatui::text::Line<'static>>| -> String {
            lines
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        // At 80x24 the live region takes 13 rows, so 10 rows sit above it.
        let tail = view::transcript_tail(&a, 80, 24, 9);
        assert!(
            tail.len() <= 9,
            "the tail may not outgrow the rows above: {}",
            tail.len()
        );
        let shown = text_of(tail);
        assert!(
            shown.contains("answer 5"),
            "the newest line has to be at the bottom of what comes back: {shown}"
        );
        assert!(
            !shown.contains("question 0"),
            "the tail is the tail, not the whole conversation: {shown}"
        );

        // A reply still streaming is the live window's, and must not be printed here as well: the
        // reader would see it twice.
        a.blocks.push(Block::Reply {
            text: "half an answer".into(),
            done: false,
        });
        let shown = text_of(view::transcript_tail(&a, 80, 24, 9));
        assert!(
            !shown.contains("half an answer"),
            "an unfinished reply was printed into the scrollback: {shown}"
        );
    }

    /// `#3030`: a resize while a long answer is streaming wipes the visible screen. The rows the
    /// reader had held that answer's speaker head and the part of it already handed to the
    /// scrollback — the live region starts drawing *after* those, so a redock that put back only
    /// the finished blocks left the answer beginning mid-word under no name at all.
    #[test]
    fn a_resize_puts_back_the_handed_over_head_of_a_streaming_answer() {
        let mut a = app();
        a.blocks.push(Block::User("how does it work".into()));
        a.blocks.push(Block::Reply {
            text: (1..=20)
                .map(|i| format!("LINE{i:02}"))
                .collect::<Vec<_>>()
                .join("\n"),
            done: false,
        });
        a.freeze_printed(view::finished_blocks(&a));
        // What `paint`'s hand-over does with the head and the first twelve lines.
        let text = match view::tail_reply(&a) {
            Some((text, false)) => text.to_owned(),
            other => panic!("the streaming reply is the printer's block: {other:?}"),
        };
        a.tail_chars = text
            .find("LINE12")
            .expect("the twelfth line is in the answer");
        a.tail_header = true;

        let text_of = |lines: Vec<ratatui::text::Line<'static>>| -> String {
            lines
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        // The head of the answer is what the reader sees above the live region, and its first
        // line is the first line of the answer — not the tail of the finished transcript alone.
        let shown = text_of(view::transcript_tail(&a, 80, 24, 40));
        assert!(
            shown.contains("◐ eclipse"),
            "the speaker header the resize wiped has to come back: {shown}"
        );
        assert!(
            shown.contains("LINE01"),
            "and the start of the answer under it, not the middle of it: {shown}"
        );
        assert!(
            shown.contains("LINE11"),
            "the handed-over prefix runs to the cut, not past the head: {shown}"
        );
        assert!(
            !shown.contains("LINE12") && !shown.contains("LINE20"),
            "the live region still owns the rest of the answer: {shown}"
        );

        // And the seam is closed: the rows above the live region end where the live region
        // begins, so every line of the answer is drawn exactly once and the name comes once.
        let live = view::transcript_lines_between(&a, a.printed, a.blocks.len(), 80, 24);
        let both = format!(
            "{}\n{}",
            text_of(view::transcript_tail(&a, 80, 24, 40)),
            text_of(live)
        );
        assert_eq!(
            both.matches("◐ eclipse").count(),
            1,
            "one speaker head, not two: {both}"
        );
        for i in 1..=20 {
            let line = format!("LINE{i:02}");
            assert_eq!(
                both.matches(&line).count(),
                1,
                "{line} was drawn twice or not at all: {both}"
            );
        }
    }

    /// `#2924`: `/clear` has to empty the screen the reader was reading. The blocks go with it, so
    /// what comes back is the header and nothing else — not the tail of the conversation that was
    /// just cleared.
    #[test]
    fn a_cleared_screen_gets_the_header_back_and_nothing_else() {
        let mut a = app();
        for i in 0..4 {
            a.blocks.push(Block::User(format!("question {i}")));
            a.blocks.push(Block::Reply {
                text: format!("answer {i}"),
                done: true,
            });
        }
        a.freeze_printed(view::finished_blocks(&a));
        assert_eq!(command(&mut a, "/clear"), Command::Keep);
        assert!(a.wipe, "the next frame wipes the terminal");

        // 80x24: the live region is 13 rows, so 10 rows sit above it.
        let lines = above_lines(&a, 80, 24, 10);
        assert_eq!(lines.len(), 10, "exactly the rows above the live region");
        let text: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("eclipse"),
            "the header is what a cleared screen keeps: {text:?}"
        );
        assert!(
            !text.contains("answer 3"),
            "/clear left the conversation on the screen: {text:?}"
        );
    }

    /// `#2907`: the rows a resize puts back are the header and the tail, bottom-aligned, and there
    /// are always exactly as many as the rows above the live region — a count that disagreed would
    /// leave the live region short of the bottom, which is the bug this exists to close.
    #[test]
    fn a_resize_puts_back_exactly_the_rows_above_the_live_region() {
        let mut a = app();
        a.blocks.push(Block::User("the question".into()));
        a.blocks.push(Block::Reply {
            text: "the answer".into(),
            done: true,
        });
        a.freeze_printed(view::finished_blocks(&a));

        // Every terminal size the layout is specified at, and a couple it is not.
        for (cols, rows) in [(80usize, 24usize), (110, 40), (200, 50), (40, 13), (80, 12)] {
            let above = rows.saturating_sub(rows.min(LIVE_HEIGHT as usize));
            let lines = above_lines(&a, cols, rows, above);
            assert_eq!(
                lines.len(),
                above,
                "at {cols}x{rows}: the rows above have to be the rows inserted"
            );
        }
        // And the answer is under the header, not above it: the tail is bottom-aligned, so the
        // newest line sits just above the live region, where the reader was looking.
        let lines = above_lines(&a, 80, 24, 10);
        let at = |needle: &str| -> Option<usize> {
            lines.iter().position(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .contains(needle)
            })
        };
        let header = at("eclipse").expect("the header is in the rows above");
        let answer = at("the answer").expect("the tail of the conversation came back");
        assert!(
            answer > header,
            "the tail belongs under the header, not above it (header {header}, answer {answer})"
        );
        // Bottom-aligned: the answer is in the lowest rows the tail is allowed to take, so a
        // terminal with spare room puts the blank rows *between* the header and the tail.
        assert!(
            answer >= lines.len() - 3,
            "the tail sits at the bottom of the rows above: {answer} of {}",
            lines.len()
        );
    }

    /// `#2908`: a re-docked screen draws its rules at the width it is being drawn at, never at the
    /// width they were first printed at. A rule is `"─".repeat(width)` baked into a `Line`
    /// (`view::rule_line`), so a rule built for the old pane and re-shown under a resize comes back
    /// short in a wider one and, printed wider than the pane, wraps into an `80 + 30` pair. The
    /// rows above the live region are rebuilt by `above_lines` at the size the terminal reports
    /// *now* (`#2907`/`#2929`), which is what makes the rule follow the pane in both directions.
    ///
    /// **What this does not show:** the fix is `redock` and it shipped in 0.41.19 (`189e523d`),
    /// before this lane opened — so there is no edit of mine to revert as a red-proof. It is
    /// red-proofed instead by asking for the rows at one width while drawing them at another,
    /// which is exactly the old baked-width behaviour.
    #[test]
    fn a_re_docked_screen_draws_its_rules_at_the_width_it_is_drawn_at() {
        let mut a = app();
        a.blocks.push(Block::User("the question".into()));
        a.blocks.push(Block::Reply {
            text: "the answer".into(),
            done: true,
        });
        a.freeze_printed(view::finished_blocks(&a));

        let rule_widths = |lines: &[ratatui::text::Line<'static>]| -> Vec<usize> {
            lines
                .iter()
                .filter_map(|l| {
                    let s: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
                    let t = s.trim_end();
                    let n = t.chars().count();
                    (n > 1 && t.chars().all(|c| c == '─')).then_some(n)
                })
                .collect()
        };

        // Every terminal size the layout is specified at: the same blocks, drawn at three widths,
        // each rule as wide as the pane it lands in and never as wide as the one before it.
        for (cols, rows) in [(110usize, 40usize), (80, 24), (70, 20)] {
            let above = rows.saturating_sub(rows.min(LIVE_HEIGHT as usize));
            let lines = above_lines(&a, cols, rows, above);
            let rules = rule_widths(&lines);
            assert!(
                !rules.is_empty(),
                "at {cols}x{rows}: the rows above carry a rule to measure: {lines:?}"
            );
            for w in &rules {
                assert_eq!(
                    *w, cols,
                    "at {cols}x{rows}: a rule is as wide as the pane it is drawn in: {rules:?}"
                );
            }
        }

        // And the width really is the argument, not a constant that happens to match: the same
        // blocks at 110 and at 70 give rules of exactly those two widths, neither bleeding into
        // the other.
        let at_110 = rule_widths(&above_lines(&a, 110, 40, 27));
        let at_70 = rule_widths(&above_lines(&a, 70, 20, 7));
        assert!(
            at_110.iter().all(|w| *w == 110) && at_70.iter().all(|w| *w == 70),
            "the rules follow the width they are asked for: 110 -> {at_110:?}, 70 -> {at_70:?}"
        );
    }

    /// `/resume` replaces the transcript too: the loaded conversation has to start on screen, not
    /// after however many lines the previous one happened to print.
    #[test]
    fn a_resumed_session_is_shown_from_its_first_line() {
        let mut a = app();
        a.printed = 120;
        a.apply_session(
            "s1".into(),
            vec![Block::User("one".into()), Block::User("two".into())],
            false,
        );
        assert_eq!(a.printed, 0);
        assert_eq!(a.blocks.len(), 2);
    }

    /// `#645`: `/stop` is a word, not an unknown line and not a prompt. The cancelling itself is
    /// the loop's handle, so this only proves the parser hands it on.
    #[test]
    fn stop_is_a_command_and_not_a_prompt() {
        let mut a = app();
        assert_eq!(command(&mut a, "/stop"), Command::Stop);
    }

    /// `#1166`: `/cancel` takes the id a panel row prints and hands it to the loop, where the
    /// ledger and the task registry are. Bare, it says what it takes rather than guessing a row.
    #[test]
    fn cancel_takes_the_row_it_stops_and_says_what_it_needs_when_bare() {
        let mut a = app();
        assert_eq!(
            command(&mut a, "/cancel run-7"),
            Command::Cancel("run-7".to_string())
        );
        assert_eq!(
            command(&mut a, "/cancel 555-1-0"),
            Command::Cancel("555-1-0".to_string()),
            "a background session is the same word"
        );
        assert_eq!(command(&mut a, "/cancel   "), Command::Keep);
        let Some(Block::Note { kind, text }) = a.blocks.last() else {
            panic!("`/cancel` with no id said nothing");
        };
        assert_eq!(*kind, NoteKind::Warn);
        assert!(text.contains("/cancel <run|session>"), "{text}");
    }

    #[test]
    fn resume_asks_the_loop_for_the_list() {
        let mut a = app();
        assert_eq!(command(&mut a, "/resume"), Command::Sessions);
        assert_eq!(command(&mut a, "/sessions"), Command::Sessions);
    }

    /// `#723`: `/activity` prints every section and every row — the destination `+N more in
    /// /activity` names — and `/activity <section>` folds that section to its header and back.
    /// The region itself owns no keys, so this is the only way it moves.
    #[test]
    fn activity_prints_the_whole_stack_and_a_section_word_folds_it() {
        use eclipse_core::plans::Status as EclipseStep;
        let mut a = app();
        a.set_plan(Some(eclipse_core::plans::Plan {
            revision: 1,
            items: vec![
                eclipse_core::plans::Item::new("550", "#550 the header", EclipseStep::Done),
                eclipse_core::plans::Item::new("551", "#551 the writer", EclipseStep::Pending),
            ],
        }));
        a.set_task_rows(vec![eclipse_core::tasks::Row {
            session: "111-1-0".into(),
            state: "running",
            alive: true,
            pid: 42,
            age: "2m".into(),
            last: "tool shell".into(),
            prompt: "watch the build".into(),
            detail: String::new(),
        }]);
        a.queued = vec!["check the tests first".into()];
        a.children = vec![eclipse_core::tools_delegate::ChildRun {
            route: "fast".into(),
            session_id: "333-3-0".into(),
            prompt_tokens: Some(100),
            completion_tokens: Some(10),
            iterations: 2,
            failed: true,
            partial: false,
        }];

        assert_eq!(command(&mut a, "/activity"), Command::Keep);
        let Some(app::Block::Note { kind, text }) = a.blocks.last() else {
            panic!("`/activity` said nothing");
        };
        assert_eq!(*kind, app::NoteKind::Info);
        for want in [
            "plan 1/2 · next #551",
            "background · 1 · 1 running",
            "queued · 1",
            "delegates · 1 · 1 failed",
            "#551 the writer",
            "check the tests first",
            "333-3-0",
        ] {
            assert!(
                text.contains(want),
                "{want:?} is not in the printed stack: {text}"
            );
        }

        // Folding and unfolding is the section's state, and it says which way it went.
        assert!(a.section_open(eclipse_core::panel::Kind::Plan));
        assert_eq!(command(&mut a, "/activity plan"), Command::Keep);
        assert!(!a.section_open(eclipse_core::panel::Kind::Plan));
        let Some(app::Block::Note { text, .. }) = a.blocks.last() else {
            panic!("the fold said nothing");
        };
        assert!(text.contains("collapsed to one line"), "{text}");
        assert_eq!(command(&mut a, "/activity plan"), Command::Keep);
        assert!(a.section_open(eclipse_core::panel::Kind::Plan));

        // A word that names no section is refused by name, not ignored.
        assert_eq!(command(&mut a, "/activity everything"), Command::Keep);
        let Some(app::Block::Note { kind, text }) = a.blocks.last() else {
            panic!("the refusal said nothing");
        };
        assert_eq!(*kind, app::NoteKind::Warn);
        for want in ["plan", "background", "queued", "delegates"] {
            assert!(text.contains(want), "{want:?} is not named: {text}");
        }
    }

    /// `#723`: a child's row opens its session through the list `/activity delegates` puts up —
    /// `enter` sends the same `Resume` a task row does, and the child is a session the store
    /// already lists.
    #[test]
    fn enter_on_a_child_opens_the_childs_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let parent = store.new_id();
        store
            .append(
                &parent,
                &eclipse_core::message::Message::user("delegate it"),
            )
            .unwrap();
        let child = store.new_id();
        store.begin_subagent(&child, &parent, "fast").unwrap();
        store
            .record_child(
                &parent,
                &eclipse_core::tools_delegate::ChildRun {
                    route: "fast".into(),
                    session_id: child.clone(),
                    prompt_tokens: Some(100),
                    completion_tokens: Some(10),
                    iterations: 2,
                    failed: true,
                    partial: false,
                },
            )
            .unwrap();

        let mut a = app();
        a.session = Some(parent.clone());
        a.place = Some(eclipse_core::config::Where {
            profile: None,
            config: None,
            overlay: None,
            home: None,
            sessions: Some(dir.path().join("sessions")),
        });
        assert_eq!(command(&mut a, "/activity delegates"), Command::Keep);
        let picker = a.picker.as_ref().expect("the children list is up");
        assert_eq!(picker.kind, app::PickerKind::Children);
        assert_eq!(
            picker.cursor_name(),
            Some(child.as_str()),
            "the cursor rests on the child that failed"
        );
        let action = act(
            &mut a,
            ratatui::crossterm::event::KeyEvent::from(ratatui::crossterm::event::KeyCode::Enter),
        );
        assert!(
            matches!(&action, Action::Resume(id) if id == &child),
            "enter opens the child's session: {action:?}"
        );
        // And the session is one `sessions list` already shows.
        let listed = store.list().unwrap();
        assert!(
            listed.iter().any(|s| s.id == child),
            "the child is not in the listing"
        );
    }

    /// `#657`: `/plan` prints the list the panel summarises, from the store rather than from a copy
    /// of the last frame — and `--all` is the one argument it takes, because everything else about a
    /// plan is the model's to write.
    #[test]
    fn plan_prints_the_list_and_only_takes_all() {
        use eclipse_core::plans::{Item, Status as Step};

        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let id = store.new_id();
        store
            .set_plan(
                &id,
                &[
                    Item::new("550", "#550 the header", Step::Done),
                    Item::new("551", "#551 the writer", Step::InProgress),
                ],
            )
            .unwrap();

        let mut a = app();
        a.session = Some(id.clone());
        a.place = Some(eclipse_core::config::Where {
            profile: None,
            config: None,
            overlay: None,
            home: None,
            sessions: Some(dir.path().join("sessions")),
        });

        assert_eq!(command(&mut a, "/plan"), Command::Keep);
        let Some(app::Block::Note { kind, text }) = a.blocks.last() else {
            panic!("`/plan` did not say anything");
        };
        assert_eq!(*kind, app::NoteKind::Info);
        assert!(text.contains("plan 1/2 \u{00b7} next #551"), "{text}");
        assert!(text.contains("#551 the writer"), "{text}");
        assert!(
            !text.contains("#550 the header"),
            "the finished step is left out until asked for: {text}"
        );
        assert_eq!(
            a.plan.as_ref().map(|p| p.revision),
            Some(1),
            "the panel is filled"
        );

        assert_eq!(command(&mut a, "/plan --all"), Command::Keep);
        let Some(app::Block::Note { text, .. }) = a.blocks.last() else {
            panic!("`/plan --all` did not say anything");
        };
        assert!(text.contains("#550 the header"), "{text}");

        // Anything else is refused by name rather than quietly ignored.
        assert_eq!(command(&mut a, "/plan everything"), Command::Keep);
        let Some(app::Block::Note { kind, text }) = a.blocks.last() else {
            panic!("the refusal said nothing");
        };
        assert_eq!(*kind, app::NoteKind::Warn);
        assert!(text.contains("`--all` or nothing"), "{text}");
    }

    fn typed(a: &mut App, text: &str) {
        for ch in text.chars() {
            assert_eq!(act(a, key(KeyCode::Char(ch))), Action::None);
        }
    }

    fn menu_names(a: &App) -> Vec<&'static str> {
        a.menu
            .as_ref()
            .map(|m| m.items.iter().map(|c| c.name).collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_slash_opens_the_menu_with_every_command_the_interface_has() {
        let mut a = app();
        typed(&mut a, "/");
        assert_eq!(
            menu_names(&a),
            [
                "/new",
                "/resume",
                "/retry",
                "/stop",
                "/bg",
                "/tasks",
                "/notices",
                "/activity",
                "/cancel",
                "/model",
                "/route",
                "/id",
                "/profile",
                "/gateway",
                "/restart",
                "/upgrade",
                "/goal",
                "/plan",
                "/loop",
                "/cron",
                "/reasoning",
                "/settings",
                "/set",
                "/yolo",
                "/status",
                "/compress",
                "/archive",
                "/clear",
                "/help",
                "/exit"
            ]
        );
        assert_eq!(a.menu.as_ref().map(|m| m.cursor), Some(0));
        assert_eq!(a.input, "/");
    }

    #[test]
    fn the_arrows_move_the_highlight_and_stop_at_the_ends() {
        let mut a = app();
        typed(&mut a, "/");
        assert_eq!(act(&mut a, key(KeyCode::Up)), Action::None);
        assert_eq!(a.menu.as_ref().map(|m| m.cursor), Some(0));
        assert_eq!(act(&mut a, key(KeyCode::Down)), Action::None);
        assert_eq!(
            a.menu.as_ref().and_then(|m| m.current()).map(|c| c.name),
            Some("/resume"),
            "one down: /new, /resume"
        );
        // `j`/`k` are letters, not motions (#610): the menu puts them on the line, and only the
        // arrows and `Tab` move the highlight. `/tasks` could not be typed otherwise.
        assert_eq!(act(&mut a, key(KeyCode::Char('j'))), Action::None);
        assert_eq!(a.input, "/j", "the letter went to the line");
        assert_eq!(
            a.menu.as_ref().and_then(|m| m.current()).map(|c| c.name),
            None,
            "and the list narrowed to nothing: there is no command starting /j"
        );
        act(&mut a, key(KeyCode::Backspace));
        assert_eq!(act(&mut a, key(KeyCode::BackTab)), Action::None);
        assert_eq!(a.menu.as_ref().map(|m| m.cursor), Some(0));
        // One more press than there are commands: the cursor stops at the last one rather than
        // wrapping, so the count only has to be at least the length of the list.
        for _ in 0..30 {
            act(&mut a, key(KeyCode::Down));
        }
        assert_eq!(
            a.menu.as_ref().and_then(|m| m.current()).map(|c| c.name),
            Some("/exit")
        );
        assert_eq!(a.input, "/", "moving never touches the line");
    }

    #[test]
    fn tab_in_the_menu_fills_the_highlighted_command_without_running_it() {
        let mut a = app();
        typed(&mut a, "/");
        act(&mut a, key(KeyCode::Down));
        assert_eq!(act(&mut a, key(KeyCode::Tab)), Action::None);
        // `/resume` takes an argument on the lane (`#1494`: `<n|id>`), and the table is one table
        // for every front, so completion leaves the space that argument would go in. The picker
        // still opens on Enter either way; an empty argument is not an argument.
        assert_eq!(a.input, "/resume ");
        assert_eq!(a.cursor, 8);
        assert!(a.menu.is_none(), "accepting closes it");
        assert!(a.blocks.is_empty(), "and nothing ran");
    }

    #[test]
    fn enter_in_the_menu_runs_the_highlighted_command_like_typing_it() {
        let mut a = app();
        typed(&mut a, "/");
        act(&mut a, key(KeyCode::Down));
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Command("/resume".into())
        );
        assert!(a.menu.is_none() && a.input.is_empty());
        assert!(matches!(a.blocks.last(), Some(Block::User(t)) if t == "/resume"));

        // A command with an argument runs bare, as `/model` typed by hand does.
        typed(&mut a, "/mo");
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Command("/model".into())
        );
    }

    #[test]
    fn escape_closes_the_menu_and_leaves_the_text_alone() {
        let mut a = app();
        typed(&mut a, "/s");
        assert!(a.menu.is_some());
        assert_eq!(act(&mut a, key(KeyCode::Esc)), Action::None);
        assert!(a.menu.is_none());
        assert_eq!(a.input, "/s");
    }

    #[test]
    fn a_typed_letter_refilters_and_no_match_closes_the_menu() {
        let mut a = app();
        typed(&mut a, "/s");
        assert_eq!(
            menu_names(&a),
            ["/resume", "/stop", "/settings", "/set", "/status"]
        );
        typed(&mut a, "t");
        // `#645`: `/st` stopped being one command when `/stop` joined the table. Two run words
        // now, and one more letter is what tells them apart — the filter still narrows.
        assert_eq!(
            menu_names(&a),
            ["/stop", "/status"],
            "`/st` matches the two run words"
        );
        typed(&mut a, "a");
        assert_eq!(menu_names(&a), ["/status"], "`/sta` is one command");
        act(&mut a, key(KeyCode::Backspace));
        assert_eq!(menu_names(&a), ["/stop", "/status"]);
        act(&mut a, key(KeyCode::Backspace));
        assert_eq!(
            menu_names(&a),
            ["/resume", "/stop", "/settings", "/set", "/status"]
        );
        act(&mut a, key(KeyCode::Backspace));
        // 30 now: `/stop` joined the table (`#645`), `/plan` after it (`#657`), `/route` beside
        // `/model` (`#718`), `/cancel` after `/activity` (`#1166`), `/restart` and `/upgrade`
        // beside `/gateway` (`#1612`, `#1613`), and `/notices` after `/tasks` (`#2701`), and this
        // asserts the menu shows every command the interface has rather than a number that
        // happens to be right.
        assert_eq!(menu_names(&a).len(), 30, "back to the bare slash");
        act(&mut a, key(KeyCode::Backspace));
        assert!(a.menu.is_none(), "an empty line has no menu");
    }

    /// `#253`: the menu belongs to the line, not to the keystroke that opened it. A wrong letter
    /// used to consume it — `refilter_menu` took the menu and returned — so nothing brought it back
    /// but clearing the line.
    #[test]
    fn a_wrong_letter_says_so_and_backspace_brings_the_list_back() {
        let mut a = app();
        typed(&mut a, "/s");
        typed(&mut a, "z");
        assert_eq!(a.input, "/sz");
        assert!(a.menu.is_some(), "the menu stays up to say it has nothing");
        assert!(menu_names(&a).is_empty(), "and offers nothing");

        // The same keystroke that dropped it for good now puts the list back.
        act(&mut a, key(KeyCode::Backspace));
        assert_eq!(
            menu_names(&a),
            ["/resume", "/stop", "/settings", "/set", "/status"]
        );
        act(&mut a, key(KeyCode::Backspace));
        assert_eq!(a.input, "/");
        assert_eq!(
            menu_names(&a).len(),
            30,
            "and all the way back to everything"
        );

        // Backspacing through a real command filters out the way typing it filtered in.
        let mut a = app();
        typed(&mut a, "/cron");
        assert_eq!(menu_names(&a), ["/cron"]);
        act(&mut a, key(KeyCode::Backspace));
        assert_eq!(menu_names(&a), ["/cron"]);
        act(&mut a, key(KeyCode::Backspace));
        assert!(menu_names(&a).contains(&"/cron"));
        for _ in 0..2 {
            act(&mut a, key(KeyCode::Backspace));
        }
        assert_eq!(a.input, "/");
        // 30: `/stop` is in the table now (`#645`), `/plan` with it (`#657`), `/route` beside
        // `/model` (`#718`), `/cancel` after `/activity` (`#1166`), `/restart`/`/upgrade`
        // beside `/gateway` (`#1612`, `#1613`), and `/notices` after `/tasks` (`#2701`).
        assert_eq!(menu_names(&a).len(), 30);
        act(&mut a, key(KeyCode::Backspace));
        assert!(a.menu.is_none(), "deleting the `/` closes it");
    }

    /// Esc still wins for the rest of the line, and Tab is the one thing that outranks it.
    #[test]
    fn esc_keeps_the_menu_shut_until_a_line_is_finished_or_tab_asks() {
        let mut a = app();
        typed(&mut a, "/s");
        act(&mut a, key(KeyCode::Esc));
        assert!(a.menu.is_none());
        // Neither more typing nor a backspace brings it back.
        typed(&mut a, "e");
        assert!(a.menu.is_none(), "the next keystroke must not undo esc");
        assert_eq!(a.input, "/se");
        act(&mut a, key(KeyCode::Backspace));
        assert!(a.menu.is_none());
        // Tab is an explicit ask, and it opens it again.
        act(&mut a, key(KeyCode::Tab));
        assert!(a.menu.is_some(), "tab outranks the earlier esc");
        // And once the line is committed, the next one starts clean.
        act(&mut a, key(KeyCode::Enter));
        typed(&mut a, "/");
        assert!(a.menu.is_some(), "a new line is not the dismissed one");
    }

    #[test]
    fn a_space_ends_the_command_word_and_closes_the_menu() {
        let mut a = app();
        typed(&mut a, "/model");
        assert!(a.menu.is_some());
        typed(&mut a, " ");
        assert!(a.menu.is_none());
        typed(&mut a, "gem");
        assert_eq!(a.input, "/model gem");
        assert!(a.menu.is_none(), "arguments are not completed");
    }

    #[test]
    fn a_key_the_menu_does_not_use_closes_it_and_does_its_usual_job() {
        let mut a = app();
        typed(&mut a, "/s");
        assert_eq!(act(&mut a, key(KeyCode::Left)), Action::None);
        assert!(a.menu.is_none());
        assert_eq!(a.cursor, 1, "the arrow moved the cursor as it always does");
        // Ctrl-U clears the line: the menu does not keep it.
        typed(&mut a, "/");
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        act(&mut a, ctrl_u);
        assert!(a.menu.is_none() && a.input.is_empty());
    }

    #[test]
    fn tab_fills_a_unique_prefix_and_opens_the_menu_for_several() {
        let mut a = app();
        typed(&mut a, "/ne");
        assert_eq!(act(&mut a, key(KeyCode::Tab)), Action::None);
        assert_eq!(a.input, "/new");
        assert!(a.menu.is_none());

        let mut a = app();
        typed(&mut a, "/mo");
        act(&mut a, key(KeyCode::Tab));
        assert_eq!(
            a.input, "/model ",
            "a command with an argument gets a space"
        );

        let mut a = app();
        typed(&mut a, "/s");
        act(&mut a, key(KeyCode::Esc));
        assert!(a.menu.is_none());
        act(&mut a, key(KeyCode::Tab));
        assert_eq!(
            menu_names(&a),
            ["/resume", "/stop", "/settings", "/set", "/status"]
        );
        assert_eq!(a.input, "/s", "opening it does not touch the line");
    }

    #[test]
    fn tab_does_nothing_where_there_is_no_command_to_complete() {
        for line in ["hello", "/zzz", "/new now", "x /ne"] {
            let mut a = app();
            a.insert_str(line);
            assert_eq!(act(&mut a, key(KeyCode::Tab)), Action::None);
            assert_eq!(a.input, line);
            assert!(a.menu.is_none(), "{line:?}");
        }
        // Not at the end of the line either: completing there would strand the tail.
        let mut a = app();
        a.insert_str("/ne");
        a.move_left();
        act(&mut a, key(KeyCode::Tab));
        assert_eq!(a.input, "/ne");
    }

    #[test]
    fn prose_never_opens_the_menu_and_a_paste_does_not_either() {
        let mut a = app();
        typed(&mut a, "hello /");
        assert!(a.menu.is_none(), "a slash inside prose is just a slash");
        let mut a = app();
        a.insert_str("/");
        assert!(
            a.menu.is_none(),
            "a paste goes to the line and nothing else"
        );
        assert_eq!(a.input, "/");
    }

    #[test]
    fn the_menu_stays_shut_while_an_approval_or_a_picker_is_up() {
        let mut a = app();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut card = Approval::new("shell".into(), "date".into(), tx);
        card.backdate();
        a.approval = Some(card);
        typed(&mut a, "/");
        assert!(a.menu.is_none(), "no menu over an approval");
        assert_eq!(a.input, "/", "the key is kept, not swallowed (`#855`)");

        let mut a = app();
        a.set_sessions(vec![app::Picked {
            note: String::new(),
            id: "a".into(),
            title: None,
            ago: "now".into(),
            messages: 1,
            preview: "hi".into(),
        }]);
        typed(&mut a, "/");
        assert!(a.menu.is_none() && a.input.is_empty());
        // Tab with a typed prefix cannot open it behind the picker either.
        a.input = "/s".into();
        a.cursor = 2;
        act(&mut a, key(KeyCode::Tab));
        assert!(a.menu.is_none());
    }

    #[test]
    fn help_lists_every_command_the_interface_has_and_the_new_keys() {
        let mut a = app();
        command(&mut a, "/help");
        let text = help_text(&a);
        for c in eclipse_core::commands::COMMANDS {
            assert!(text.contains(c.name), "{} missing from\n{text}", c.name);
        }
        assert!(text.contains("tab") && text.contains("↑↓"), "{text}");
    }

    /// #225: `/tasks` is a list of sessions, so `enter` does what `enter` does on any list — and a
    /// `/bg` with no question is said here, where the composer can still be corrected.
    #[test]
    fn tasks_opens_a_list_whose_enter_resumes_the_session_and_bg_needs_a_prompt() {
        let mut a = app();
        let mut live =
            eclipse_core::tasks::Task::begun("1700000000000-1-0", "summarise the issues");
        live.pid = std::process::id();
        live.last = "tool read_file".into();
        a.set_tasks(vec![live]);

        let picker = a.picker.as_ref().expect("the list is up");
        assert_eq!(picker.kind, app::PickerKind::Tasks);
        assert_eq!(picker.title, "task");
        assert_eq!(picker.count_label(), "1 task");
        assert_eq!(picker.items[0].id, "1700000000000-1-0");
        assert!(
            picker.items[0].note.contains("running"),
            "the state is beside the row: {:?}",
            picker.items[0].note
        );
        assert!(
            picker.items[0]
                .preview
                .contains(&format!("pid {}", std::process::id())),
            "a live task prints the pid that stops it: {:?}",
            picker.items[0].preview
        );
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Resume("1700000000000-1-0".into())
        );

        // Nothing registered: a note, and no list.
        let mut empty = app();
        empty.set_tasks(Vec::new());
        assert!(empty.picker.is_none());
        assert!(matches!(
            empty.blocks.last(),
            Some(Block::Note {
                kind: NoteKind::Info,
                ..
            })
        ));

        // `/bg` with nothing after it, and with a question.
        let mut a = app();
        assert_eq!(command(&mut a, "/bg"), Command::Keep);
        assert!(matches!(
            a.blocks.last(),
            Some(Block::Note {
                kind: NoteKind::Warn,
                ..
            })
        ));
        assert_eq!(
            command(&mut a, "/bg summarise the issues"),
            Command::Bg("summarise the issues".into())
        );
        assert_eq!(command(&mut a, "/tasks"), Command::Tasks);
    }

    #[test]
    fn every_command_the_table_gives_the_interface_is_handled_here() {
        use eclipse_core::commands::{Front, COMMANDS};
        for c in COMMANDS {
            for word in std::iter::once(c.name).chain(c.aliases.iter().copied()) {
                let mut a = app();
                let got = command(&mut a, word);
                if c.serves(Front::Tui) {
                    assert_ne!(
                        got,
                        Command::Unknown,
                        "{word} is in the table but not handled"
                    );
                } else {
                    assert_eq!(got, Command::Unknown, "{word} is not for this interface");
                }
            }
        }
    }

    #[test]
    fn the_interface_handles_nothing_the_table_does_not_list() {
        // Near-misses of real commands, and words only a hand-written `match` would know.
        for word in [
            "/",
            "/ne",
            "/news",
            "/NEW",
            "/stat",
            "/statuses",
            "/clea",
            "/exi",
            "/h",
            "/models",
            "/session",
            "/q",
            "/mod",
            "new",
            "//new",
            "/new now",
            "/id 1",
            "/exit now",
        ] {
            let mut a = app();
            assert_eq!(command(&mut a, word), Command::Unknown, "{word:?} ran");
            assert!(
                matches!(
                    a.blocks.last(),
                    Some(Block::Note {
                        kind: NoteKind::Warn,
                        ..
                    })
                ),
                "{word:?} gave no warning"
            );
        }
    }

    fn welcome() -> app::Welcome {
        app::Welcome {
            approvals: false,
            judged: false,
            version: "0.1.0".into(),
            model: "m".into(),
            endpoint: "127.0.0.1:1".into(),
            profile: None,
            workspace: "/w".into(),
            groups: Vec::new(),
            skills: Vec::new(),
        }
    }

    #[test]
    fn the_model_menu_switches_with_the_arrow_keys_and_closes_on_escape() {
        let mut a = app();
        a.set_models_from(None, vec!["alpha".into(), "beta".into(), "gamma".into()]);
        assert!(
            a.picker.is_some(),
            "an arrowless listing would be the old behaviour"
        );
        // `act` is the key path the terminal actually takes, not a helper that mimics it.
        act(&mut a, key(KeyCode::Down));
        match act(&mut a, key(KeyCode::Enter)) {
            Action::PickModel(name, route) => {
                assert_eq!(name, "beta");
                assert_eq!(
                    route, None,
                    "one route: the model step is the whole of /model"
                );
            }
            other => panic!("enter on a model must pick it, got {other:?}"),
        }
        assert!(a.picker.is_none(), "the list closes on a choice");

        let mut a = app();
        a.set_models_from(None, vec!["alpha".into(), "beta".into()]);
        act(&mut a, key(KeyCode::Down));
        act(&mut a, key(KeyCode::Esc));
        assert!(a.picker.is_none(), "escape closes without choosing");
        assert_eq!(a.model, "m", "and changes nothing");

        // An empty answer is not an empty menu: it says so and shows no list.
        let mut a = app();
        a.set_models_from(None, vec![]);
        assert!(a.picker.is_none());
    }

    #[test]
    fn enter_while_the_model_list_is_on_its_way_says_so() {
        let mut a = app();
        a.listing_models = true;
        // Enter with nothing typed: the old behaviour was silence, which reads as a lost key.
        assert!(matches!(act(&mut a, key(KeyCode::Enter)), Action::None));
        assert!(
            matches!(a.blocks.last(), Some(Block::Note { text, .. }) if text.contains("still asking")),
            "the wait is named: {:?}",
            a.blocks.last()
        );
        // Once the answer is in, silence is back to meaning "nothing to send".
        a.listing_models = false;
        let before = a.blocks.len();
        act(&mut a, key(KeyCode::Enter));
        assert_eq!(a.blocks.len(), before);
    }

    fn info(name: &str, endpoint: &str) -> eclipse_core::router::RouteInfo {
        eclipse_core::router::RouteInfo {
            name: name.into(),
            label: name.into(),
            model: format!("{name}-model"),
            endpoint: endpoint.into(),
        }
    }

    /// `#718`: `/route` is the verb that owns the choice `/model` used to make by accident.
    #[test]
    fn the_route_verb_parses_with_and_without_a_name() {
        let mut a = app();
        assert_eq!(command(&mut a, "/route"), Command::Route(String::new()));
        assert_eq!(command(&mut a, "/route pc1"), Command::Route("pc1".into()));
    }

    /// `#718`: one endpoint with a `fallback` lane on it is one provider, so `/model` opens on the
    /// model list and the step is never drawn.
    #[test]
    fn a_lane_on_the_endpoint_in_force_is_not_a_second_provider() {
        let infos = vec![
            info("default", "https://llama.mhnets.com/v1"),
            info("pc1", "https://llama.mhnets.com/v1"),
        ];
        let providers = eclipse_core::router::providers(&infos);
        let mut a = app();
        assert!(
            !a.open_provider_step(&providers, Some("default")),
            "two lanes on one box must not be a question"
        );
        assert!(a.picker.is_none(), "nothing was drawn: {:?}", a.picker);

        // Two addresses are two rows, and a third lane on the first adds neither a row nor a count.
        let infos = vec![
            info("default", "https://llama.mhnets.com/v1"),
            info("aux", "https://llama.mhnets.com/v1"),
            info("cloud", "https://ollama.example/v1"),
        ];
        let mut a = app();
        assert!(a.open_provider_step(&eclipse_core::router::providers(&infos), Some("default")));
        let picker = a.picker.as_ref().expect("a menu");
        assert_eq!(picker.kind, app::PickerKind::Provider);
        assert_eq!(picker.all.len(), 2, "one row per address");
        assert_eq!(
            picker.count_label(),
            "2 configured",
            "the count is endpoints, and the file declares two"
        );
        assert_eq!(
            picker.items[0].preview, "default · aux",
            "the lanes of the box are the detail line, not a second row"
        );
    }

    /// `#735`: a named `[provider]` is the word on the row, while the row's id is still
    /// `default` — so the cursor, the `current` mark and the request all keep working.
    #[test]
    fn a_named_provider_shows_its_label_and_carries_its_id() {
        let infos = vec![
            eclipse_core::router::RouteInfo {
                name: "default".into(),
                label: "mmnuc".into(),
                model: "inkling-2-mini".into(),
                endpoint: "https://llama.mhnets.com/v1".into(),
            },
            info("cloud", "https://ollama.example/v1"),
        ];
        let providers = eclipse_core::router::providers(&infos);
        let mut a = app();
        assert!(a.open_provider_step(&providers, Some("default")));
        let picker = a.picker.as_ref().expect("a menu");
        assert_eq!(
            picker.items[0].title.as_deref(),
            Some("mmnuc"),
            "what it says"
        );
        assert_eq!(picker.items[0].id, "default", "what it sends");
        assert_eq!(picker.items[0].note, "current", "the pin is an id");
    }

    /// `#718`: choosing a model from the list of the endpoint already in force moves the model and
    /// leaves the route alone; a model that lives on another address takes that address with it.
    #[test]
    fn a_model_does_not_pin_a_lane_unless_it_has_to() {
        let infos = vec![
            info("default", "https://llama.mhnets.com/v1"),
            info("pc1", "https://llama.mhnets.com/v1"),
            info("cloud", "https://ollama.example/v1"),
        ];
        assert_eq!(route_to_pin(&infos, Some("pc1".into())), None, "same box");
        assert_eq!(
            route_to_pin(&infos, Some("cloud".into())),
            Some("cloud".to_string()),
            "another box is a real move"
        );
        assert_eq!(route_to_pin(&infos, None), None, "the single-step list");
        // A trailing slash is the same address: the config is not a spelling test.
        let infos = vec![
            info("default", "https://x/v1"),
            info("pc1", "https://x/v1/"),
        ];
        assert_eq!(route_to_pin(&infos, Some("pc1".into())), None);
    }

    #[test]
    fn the_provider_step_comes_first_and_the_route_travels_with_the_model() {
        let routes = vec![
            eclipse_core::router::RouteInfo {
                name: "local".into(),
                label: "local".into(),
                model: "inkling-2-mini".into(),
                endpoint: "127.0.0.1:18045/v1".into(),
            },
            eclipse_core::router::RouteInfo {
                name: "cloud".into(),
                label: "cloud".into(),
                model: "big".into(),
                endpoint: "ollama.example:443/v1".into(),
            },
        ];
        let mut a = app();
        a.open_providers(&eclipse_core::router::providers(&routes), Some("local"));
        let picker = a.picker.as_ref().expect("a menu, not a printed list");
        assert_eq!(picker.kind, app::PickerKind::Provider);
        assert_eq!(
            picker.cursor_name(),
            Some("local"),
            "the cursor starts where you are"
        );
        assert_eq!(
            picker.items[1].preview, "ollama.example:443/v1",
            "the endpoint is the detail line: it is what differs between two providers"
        );

        // Down, Enter: that is a request for the second endpoint's models, not a choice yet.
        act(&mut a, key(KeyCode::Down));
        match act(&mut a, key(KeyCode::Enter)) {
            Action::PickProvider(name) => assert_eq!(name, "cloud"),
            other => panic!("enter on a provider must ask it, got {other:?}"),
        }
        assert!(
            a.picker.is_none(),
            "asking is not choosing: the menu closes"
        );

        // The answer opens the model list, remembering whose answer it was.
        a.set_models_from(Some("cloud".into()), vec!["big".into(), "small".into()]);
        let picker = a.picker.as_ref().expect("the model list");
        assert_eq!(picker.kind, app::PickerKind::Model);
        assert_eq!(picker.route.as_deref(), Some("cloud"));
        match act(&mut a, key(KeyCode::Enter)) {
            Action::PickModel(name, route) => {
                assert_eq!(name, "big");
                assert_eq!(
                    route.as_deref(),
                    Some("cloud"),
                    "the model is set on that route"
                );
            }
            other => panic!("enter on a model must pick it, got {other:?}"),
        }
        // `/model 2` still resolves against the list that was just shown.
        let mut b = app();
        b.set_models_from(Some("cloud".into()), vec!["big".into(), "small".into()]);
        assert_eq!(b.resolve_model("2").as_deref(), Some("small"));
    }

    #[test]
    fn typing_a_number_still_picks_from_the_last_list() {
        // `/model 2` is kept for a name that is hard to type; the menu did not remove it.
        let mut a = app();
        a.set_models_from(None, vec!["alpha".into(), "beta".into()]);
        assert_eq!(a.resolve_model("2").as_deref(), Some("beta"));
        assert_eq!(a.resolve_model("beta").as_deref(), Some("beta"));
        assert_eq!(a.resolve_model("9"), None);
    }

    /// `#3062`: a control character is not text. A byte a terminal sent with no modifier flag on it
    /// — `\x07`, or a `Ctrl`-chord the front did not mark — reached `app.insert` and put an
    /// invisible byte in the middle of the line, which was then sent to the model as part of the
    /// prompt.
    #[test]
    fn a_control_character_never_reaches_the_composer() {
        let mut a = app();
        a.input = "hello world".into();
        a.cursor = 5;
        act(&mut a, key(KeyCode::Char('\x07')));
        assert_eq!(
            a.input, "hello world",
            "a bell is not a character to type: {:?}",
            a.input
        );
        assert_eq!(a.cursor, 5, "and the caret did not move");
        // The same for a plain `\x1b`, a NUL and a DEL: none of them is text.
        for control in ['\x1b', '\0', '\x7f'] {
            act(&mut a, key(KeyCode::Char(control)));
            assert_eq!(a.input, "hello world", "{control:?} reached the line");
        }
        // And an ordinary character still types, so the guard did not close the door.
        act(&mut a, key(KeyCode::Char('X')));
        assert_eq!(
            a.input, "helloX world",
            "at the cursor it landed on, not appended"
        );
    }

    /// `#3062`: the composer steps by grapheme cluster, not by `char`. `"a👩‍🔬b"` is five chars and
    /// three graphemes — stepping by char stopped the caret inside the ZWJ sequence and Backspace
    /// took the woman, leaving the microscope on its own.
    #[test]
    fn the_cursor_steps_over_a_zwj_cluster_as_one_thing() {
        let mut a = app();
        a.input = "a👩‍🔬b".into();
        assert_eq!(a.input.chars().count(), 5, "the fixture is a ZWJ sequence");
        a.cursor = 0;

        a.move_right();
        assert_eq!(a.cursor, 1, "past the `a`");
        a.move_right();
        assert_eq!(a.cursor, 4, "over the whole cluster, not into it");
        a.move_right();
        assert_eq!(a.cursor, 5, "past the `b`");
        a.move_right();
        assert_eq!(a.cursor, 5, "and no further");

        a.move_left();
        assert_eq!(a.cursor, 4, "back over the `b`");
        a.move_left();
        assert_eq!(a.cursor, 1, "and the cluster whole");
        a.move_left();
        assert_eq!(a.cursor, 0, "then the `a`");

        // Backspace and Delete take the cluster whole, from either side.
        a.cursor = 4;
        a.backspace();
        assert_eq!(a.input, "ab", "the cluster went, the `b` stayed");
        a.cursor = 1;
        a.delete();
        assert_eq!(a.input, "a", "and Delete from before it takes it whole too");
    }

    /// `#3062`: the paste list is the line's chips and nothing else. `kill_line` left it behind,
    /// `Ctrl+K` truncated the line without touching it, and `earlier`/`later` recalled a line with
    /// no chips in it while the old ones stayed live.
    #[test]
    fn the_paste_list_and_history_follow_the_line_they_belong_to() {
        let mut a = app();
        a.prompt_room = 10;
        a.take_paste("first paste line\nsecond paste line");
        assert_eq!(a.pastes.len(), 1, "a chip is on the line");
        let chip = a.pastes[0].chip.clone();

        // `Ctrl+K` from in front of the chip cuts it off and prunes it.
        a.cursor = 0;
        a.kill_to_end();
        assert_eq!(a.input, "", "everything from the cursor went");
        assert!(
            a.pastes.is_empty(),
            "and the chip went with it: {:?}",
            a.pastes
        );

        // `kill_line` clears both the line and the paste list.
        a.take_paste("third line\nfourth line");
        assert_eq!(a.pastes.len(), 1);
        a.kill_line();
        assert_eq!(a.input, "");
        assert!(a.pastes.is_empty(), "kill_line took the chips too");

        // A recalled history line has no chips, so the pastes go with it.
        a.take_paste("fifth line\nsixth line");
        a.history.push("an older line");
        a.earlier();
        assert_eq!(a.input, "an older line");
        assert!(
            a.pastes.is_empty(),
            "a recalled line carries no chip: {:?}",
            a.pastes
        );
        assert!(
            !a.expand_pastes(&a.input).contains(&chip),
            "and nothing expands into the old paste"
        );

        // A new session starts empty.
        a.take_paste("seventh line\neighth line");
        assert_eq!(a.pastes.len(), 1);
        a.start_new_session();
        assert!(a.pastes.is_empty(), "a new session starts with no chips");
    }

    /// `#3062`: the line is expanded once. `act` puts the chips back before deciding what the line
    /// is, and `submit_as` expanded again — a second pass over text that no longer had a chip in
    /// it, which would replace a paste whose *content* happened to spell a chip.
    #[test]
    fn a_paste_is_expanded_once_and_not_again_on_the_way_out() {
        let mut a = app();
        a.take_paste("first line\nsecond line");
        let chip = a.pastes[0].chip.clone();
        // A paste whose own text contains the chip's wording: one expansion is the truth, two
        // would replace the inner chip too.
        a.pastes[0].text = format!("inner {chip} text");
        let once = a.expand_pastes(&a.input);
        assert_eq!(once, format!("inner {chip} text"));
        // Expanding the already-expanded text again is what the double pass did.
        let twice = a.expand_pastes(&once);
        assert_ne!(
            once, twice,
            "the second pass changes the text — which is why there must not be one"
        );
    }
}

#[cfg(test)]
mod wheel_and_paste_tests {
    use super::*;
    use crate::tui::app::{App, PASTE_INLINE_LIMIT};

    fn app() -> App {
        let mut app = App::new(
            crate::status::Status::new("a-model", "http://localhost:1", 1000, "/tmp/ws".into()),
            "a-model",
            "/tmp/ws",
            None,
        );
        // Enough transcript that scrolling means something.
        for i in 0..100 {
            app.blocks.push(app::Block::Note {
                kind: app::NoteKind::Info,
                text: format!("line {i}"),
            });
        }
        app
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// The one mode `ratatui::init()` does not set, and the modes that must never be set.
    ///
    /// Without `?2004h` a pasted newline arrives as `Enter`, and `Enter` submits. The mouse modes
    /// are the absence being pinned here: any one of them takes the terminal's own selection, its
    /// own menu and its own copy and hands them to this program, which is precisely the trade that
    /// ended in "copied via osc 52" on a machine with no clipboard tool to fall back on.
    #[test]
    fn the_terminal_is_told_about_pastes_and_about_nothing_else() {
        use ratatui::crossterm::execute;
        let mut on = Vec::new();
        execute!(on, EnableBracketedPaste).unwrap();
        let on = String::from_utf8(on).unwrap();
        assert!(
            on.contains("\x1b[?2004h"),
            "bracketed paste is not enabled: {on:?}"
        );

        let mut off = Vec::new();
        execute!(off, DisableBracketedPaste).unwrap();
        let off = String::from_utf8(off).unwrap();
        assert!(
            off.contains("\x1b[?2004l"),
            "bracketed paste would outlive the interface: {off:?}"
        );

        // The five mouse modes crossterm knows: clicks, drags, motion, and the two encodings.
        for mouse in ["1000", "1002", "1003", "1006", "1015"] {
            let mode = format!("?{mouse}");
            assert!(
                !on.contains(&mode) && !off.contains(&mode),
                "the pointer was taken back from the terminal: {on:?} / {off:?}"
            );
        }
    }

    /// `↑`/`↓` walk the prompt history. There is no view for them to move: the transcript is the
    /// terminal's scrollback, so a key in this program cannot scroll it.
    #[test]
    fn the_arrows_walk_the_prompt_history() {
        let mut app = app();
        app.history.push("first");
        app.history.push("second");

        act(&mut app, key(KeyCode::Up));
        assert_eq!(app.input, "second", "older");
        act(&mut app, key(KeyCode::Up));
        assert_eq!(app.input, "first");
        act(&mut app, key(KeyCode::Down));
        assert_eq!(app.input, "second", "newer");

        // A shifted arrow is the arrow: there is no viewport for the modifier to reach for.
        act(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
        assert_eq!(
            app.input, "first",
            "shift does not change what an arrow means"
        );
        // And a key that used to page a viewport now does nothing at all.
        act(&mut app, key(KeyCode::PageUp));
        assert_eq!(app.input, "first");
    }

    /// The keys that used to reach a clipboard tool or write OSC 52 are only keys now. There is no
    /// menu of this program's to open either — `App` has no field to hold one — so what is left to
    /// assert is that these keys stay quiet: no note about a clipboard, and nothing that could be
    /// mistaken for a menu.
    #[test]
    fn no_key_reaches_for_a_menu_or_a_clipboard() {
        let shift_ctrl = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        for (code, modifiers) in [
            (KeyCode::Char('c'), shift_ctrl),
            (KeyCode::Char('C'), shift_ctrl),
            (KeyCode::Char('v'), shift_ctrl),
            (KeyCode::Char('v'), KeyModifiers::CONTROL),
            (KeyCode::Char('V'), KeyModifiers::CONTROL),
            (KeyCode::Insert, KeyModifiers::NONE),
            (KeyCode::Insert, KeyModifiers::SHIFT),
        ] {
            let mut app = app();
            let blocks = app.blocks.len();
            assert_eq!(
                act(&mut app, KeyEvent::new(code, modifiers)),
                Action::None,
                "{code:?}"
            );
            assert_eq!(app.blocks.len(), blocks, "{code:?} said something");
            assert!(
                app.menu.is_none() && app.picker.is_none(),
                "{code:?} opened a list"
            );
        }
    }

    #[test]
    fn ctrl_t_folds_reasoning_and_unfolds_it_again() {
        let mut app = app();
        assert!(
            !app.show_thinking,
            "folded is the default: a page of dim text is not the answer"
        );
        let k = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);
        assert_eq!(act(&mut app, k), Action::None);
        assert!(app.show_thinking);
        act(&mut app, k);
        assert!(!app.show_thinking);
        // A bare `t` is still a letter: the fold key must not eat the composer.
        act(
            &mut app,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE),
        );
        assert_eq!(app.input, "t");
        assert!(!app.show_thinking);
    }

    #[test]
    fn home_and_end_are_the_line_and_ctrl_does_not_reach_for_a_view() {
        let mut app = app();
        app.input = "hello".into();
        app.cursor = 0;
        act(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(app.cursor, 5);
        act(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.cursor, 0);

        // With ctrl they are the same keys: the transcript above has no viewport to jump to.
        act(
            &mut app,
            KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
        );
        assert_eq!(app.cursor, 0);
        act(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(app.cursor, 5);
    }

    /// `#1302`: `⌃←` and `⌃→` are word motions, not the ends of the message. From the end of
    /// `one two three` left lands on the start of `three` and then of `two`; from the very start
    /// right crosses `one` and the space after it and stops at the start of `two`. A run of
    /// punctuation is its own class, so a bracket is a boundary too.
    #[test]
    fn ctrl_left_and_ctrl_right_move_by_word_and_land_on_the_boundary() {
        let mut a = app();
        a.input = "one two three".into();
        a.cursor = 13;
        act(&mut a, KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(
            a.cursor, 8,
            "the start of `three`, not the start of the message"
        );
        act(&mut a, KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 4, "then the start of `two`");

        a.cursor = 0;
        act(&mut a, KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(
            a.cursor, 4,
            "from the start, right stops at the start of `two`"
        );
        act(&mut a, KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 8, "then at the start of `three`");

        a.input = "one(two".into();
        a.cursor = 0;
        act(&mut a, KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 3, "the bracket is a boundary of its own");
        act(&mut a, KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 4, "and so is the word after it");
    }

    /// `#1302`: `⌃Backspace` deletes to the boundary — exactly `three` from the end of the line —
    /// and `⌃Delete` does the same forward. `^H` is the byte some terminals send for
    /// `⌃Backspace`, and it used to type nothing at all.
    #[test]
    fn ctrl_backspace_and_ctrl_delete_remove_to_the_word_boundary() {
        let mut a = app();
        a.input = "one two three".into();
        a.cursor = 13;
        act(
            &mut a,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        assert_eq!(a.input, "one two ", "exactly `three` went, and only it");
        assert_eq!(a.cursor, 8);
        act(
            &mut a,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        assert_eq!(a.input, "one ", "then `two` with the space it sat after");
        assert_eq!(a.cursor, 4);

        // Forward, to the boundary a `⌃→` would land on.
        a.input = "one two".into();
        a.cursor = 0;
        act(
            &mut a,
            KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
        );
        assert_eq!(a.input, "two");
        assert_eq!(a.cursor, 0);
        // `^H`: a terminal's own spelling of `⌃Backspace`.
        a.input = "one two".into();
        a.cursor = 7;
        act(
            &mut a,
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
        );
        assert_eq!(a.input, "one ");
    }

    /// `#1302`: a paste chip is one unit. No word motion lands inside its label, and
    /// `⌃Backspace` beside one removes it whole, exactly as `Backspace` does — the paste behind
    /// it goes with it, and `Enter` still sends the text rather than the label.
    #[test]
    fn a_paste_chip_is_one_unit_for_ctrl_backspace_and_word_motion() {
        let mut a = app();
        a.insert_str("fix ");
        a.take_paste("one\ntwo\nthree\nfour");
        let chip = a.input.chars().count();
        assert_eq!(chip, 4 + a.pastes[0].chip.chars().count());
        a.insert_str(" please");
        act(&mut a, KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, chip + 1, "the start of `please`");
        act(&mut a, KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 4, "the start of the chip, never inside its label");
        act(&mut a, KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(
            a.cursor, chip,
            "and right crosses the whole label in one step, not into it"
        );

        act(
            &mut a,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        assert_eq!(
            a.input, "fix  please",
            "the chip and its text are one thing"
        );
        assert!(a.pastes.is_empty(), "and the paste is gone with it");
        assert_eq!(a.cursor, 4);

        // `Enter` on a chip still submits the text behind it, wrapped rows or not.
        a.take_paste("one\ntwo\nthree\nfour");
        match act(&mut a, key(KeyCode::Enter)) {
            Action::Submit { text, .. } => {
                assert!(text.contains("one\ntwo\nthree\nfour"), "{text:?}");
                assert!(
                    !text.contains("[Pasted"),
                    "the label never reaches the model: {text:?}"
                );
            }
            other => panic!("enter must submit, got {other:?}"),
        }
    }

    /// `#1302`: `⌃↑`/`⌃↓` walk the drawn rows and keep the column where the row is long enough;
    /// plain `↑`/`↓` are still the prompt history. The width is the one the last frame gave.
    #[test]
    fn ctrl_up_and_down_move_between_drawn_rows_while_plain_arrows_keep_history() {
        let mut a = app();
        a.prompt_room = 10;
        a.input = "abcdefghijklmnopqrstuvwxyz".into();
        a.end();
        act(&mut a, KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 16, "one row up, six cells into it");
        act(&mut a, KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 6);
        act(&mut a, KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 6, "the first row has nothing above it");
        act(&mut a, KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
        assert_eq!(a.cursor, 16);
        act(&mut a, KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
        assert_eq!(
            a.cursor, 26,
            "the last row is six cells long, so the column goes as far as it can"
        );

        // Plain `↑` is the history, even though the line is three rows tall.
        a.history.push("an older line");
        act(&mut a, key(KeyCode::Up));
        assert_eq!(a.input, "an older line");
        act(&mut a, key(KeyCode::Down));
        assert_eq!(a.input, "abcdefghijklmnopqrstuvwxyz");
    }

    /// `#1302`: `Home`/`End` act on the drawn row the cursor is on; `⌃A`/`⌃E` keep meaning the
    /// whole message, which is what the key table has always said.
    ///
    /// `#3062`: and `End` lands on the row's last character. Rows are `[0, 10, 20]` here, and the
    /// painter reads a cursor exactly at 20 as the *next* row's column 0 — so `End` on row 1 put the
    /// caret at the start of row 2, the row below the one the reader was on.
    #[test]
    fn home_and_end_act_on_the_drawn_row_and_ctrl_a_and_e_on_the_whole_message() {
        let mut a = app();
        a.prompt_room = 10;
        a.input = "abcdefghijklmnopqrstuvwxyz".into();
        a.cursor = 16;
        act(&mut a, key(KeyCode::Home));
        assert_eq!(a.cursor, 10, "the start of the row under the cursor");
        act(&mut a, key(KeyCode::End));
        assert_eq!(a.cursor, 19, "and its end — not column 0 of the row below");
        // The caret is on the row it started on, which is the whole point.
        let starts = view::prompt_rows(&a.input, a.prompt_room);
        assert_eq!(
            starts.partition_point(|&s| s <= a.cursor).saturating_sub(1),
            1,
            "still the second row: {starts:?} with the cursor at {}",
            a.cursor
        );
        // On the last row there is nothing below to jump to, so `End` is the end of the input.
        a.cursor = 22;
        act(&mut a, key(KeyCode::End));
        assert_eq!(a.cursor, 26, "the last row ends at the end of the message");
        a.cursor = 16;
        act(&mut a, key(KeyCode::End));
        act(
            &mut a,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        );
        assert_eq!(a.cursor, 0, "⌃A is still the whole message");
        act(
            &mut a,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
        );
        assert_eq!(a.cursor, 26);
    }

    #[test]
    fn a_folded_reasoning_block_is_one_summary_row_with_a_count() {
        let mut app = app();
        app.blocks.clear();
        // Exactly forty lines, no trailing newline: the count under test is 40.
        let long: String = (0..40)
            .map(|i| format!("reasoning line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.blocks.push(Block::Reasoning {
            text: long.clone(),
            done: false,
        });
        let lines = view::lines_for_test(&app, 80, 24);
        let text: Vec<String> = lines.iter().map(|l| format!("{l:?}")).collect();
        let joined = text.join("\n");
        assert!(
            !joined.contains("reasoning line 0"),
            "folded is a summary row, not a preview: {joined}"
        );
        assert!(
            !joined.contains("reasoning line 39"),
            "and the body is folded away: {joined}"
        );
        // `#3101`: the count is in characters, and says `thinking` for a block still growing —
        // the same sentence the page and the phone draw. `40 line(s)` was the terminal's own unit:
        // the number moved with the window width and could never match another surface.
        assert!(
            joined.contains("thinking · ") && joined.contains(" chars"),
            "the count says how much, in chars: {joined}"
        );
        assert!(
            !joined.contains("line(s)"),
            "and no surface counts a thought in lines any more: {joined}"
        );
        assert!(
            joined.contains("^T shows it all"),
            "and says how to see the rest: {joined}"
        );

        // Unfolded, everything is there and the count is gone.
        app.toggle_thinking();
        let all = view::lines_for_test(&app, 80, 24)
            .iter()
            .map(|l| format!("{l:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("reasoning line 39"));
        assert!(
            !all.contains("+35 line(s)"),
            "nothing is hidden, so nothing is counted"
        );
        assert!(!all.contains("^T"), "and there is nothing left to open");
    }

    /// `#870`: a one-line paste that ends in a newline must not put the newline into a one-row
    /// composer, and two chips must never share a number after one is deleted.
    #[test]
    fn a_one_line_paste_drops_its_trailing_newline_and_chips_never_reuse_a_number() {
        let mut first_app = app();
        first_app.take_paste("path/to/thing\n");
        assert_eq!(first_app.input, "path/to/thing", "no newline in the line");

        // A chip, removed, then another paste: the second chip is #2, not #1 again.
        let mut b = app();
        b.take_paste("line one\nline two\nline three");
        let first = b.input.clone();
        assert!(first.contains("[Pasted #1:"), "{first}");
        b.pastes.clear();
        b.input.clear();
        b.take_paste("other one\nother two\nother three");
        assert!(
            b.input.contains("[Pasted #2:"),
            "the number only moves forward: {}",
            b.input
        );
    }

    /// `#870`: `/clear` and `^L` drop what is on the screen, not only the blocks behind it.
    #[test]
    fn clearing_the_transcript_asks_for_the_screen_to_go() {
        let mut a = app();
        a.blocks.push(app::Block::User("old".into()));
        a.wipe = false;
        a.clear_transcript();
        assert!(a.wipe, "the next frame wipes the terminal");
        assert!(a.blocks.is_empty());
        assert_eq!(a.printed, 0);
    }

    #[test]
    fn a_short_paste_goes_straight_into_the_line() {
        let mut app = app();
        app.take_paste("crates/eclipse-cli/src/tui/mod.rs");
        assert_eq!(app.input, "crates/eclipse-cli/src/tui/mod.rs");
        assert!(app.pastes.is_empty());
        assert_eq!(app.expand_pastes(&app.input), app.input);
    }

    #[test]
    fn a_paste_with_a_newline_is_a_chip_even_when_it_is_short() {
        // This is the one that broke: two short lines arrived as two `Enter`s and each one tried
        // to start a run, so the screen filled with "a run is in flight".
        let mut app = app();
        app.take_paste("first line\nsecond line");
        assert!(app.input.starts_with("[Pasted #1:"), "{}", app.input);
        assert!(
            !app.input.contains('\n'),
            "a newline must never reach the line"
        );
        assert_eq!(app.pastes.len(), 1);
        assert_eq!(
            app.expand_pastes(&app.input),
            "first line\nsecond line",
            "the model gets the paste, not the chip"
        );
    }

    #[test]
    fn a_long_single_line_paste_is_a_chip_and_keeps_every_character() {
        let mut app = app();
        let long = "x".repeat(PASTE_INLINE_LIMIT + 1);
        app.take_paste(&long);
        assert!(app.input.starts_with("[Pasted #1:"), "{}", app.input);
        assert_eq!(app.expand_pastes(&app.input), long);
    }

    #[test]
    fn two_pastes_are_two_chips_and_both_come_back_where_they_were() {
        let mut app = app();
        app.take_paste("a\nb");
        app.insert_str(" and ");
        app.take_paste("c\nd");
        let expanded = app.expand_pastes(&app.input);
        assert_eq!(expanded, "a\nb and c\nd", "{}", app.input);
    }

    #[test]
    fn backspace_removes_a_chip_whole_and_takes_its_text_with_it() {
        let mut app = app();
        app.take_paste("a\nb");
        let chip = app.input.clone();
        app.backspace();
        assert!(app.input.is_empty(), "{}", app.input);
        assert!(app.pastes.is_empty(), "the text went with the chip");
        assert_eq!(
            app.expand_pastes(&chip),
            chip,
            "with nothing behind it a chip expands to itself, not to a paste nobody asked for"
        );

        // A chip deleted as a unit cannot come back through a later expansion.
        app.insert_str("x");
        assert_eq!(app.expand_pastes(&app.input), "x");
    }

    #[test]
    fn a_typed_character_is_still_one_character() {
        let mut app = app();
        app.insert_str("abc");
        app.backspace();
        assert_eq!(app.input, "ab");
        assert!(app.pastes.is_empty());
    }

    /// `#610`: the menu is a list, not a mode with motions. `j`/`k` are letters first, and eating
    /// them turned `/tasks` into `/tass` — a command that does not exist, typed letter by letter.
    #[test]
    fn letters_reach_the_line_while_the_command_menu_is_open() {
        fn type_into(a: &mut App, text: &str) {
            for ch in text.chars() {
                assert_eq!(act(a, key(KeyCode::Char(ch))), Action::None);
            }
        }
        let mut a = app();
        type_into(&mut a, "/tasks");
        assert_eq!(a.input, "/tasks", "every letter landed on the line");
        assert!(a.menu.is_some(), "and the menu is still narrowing: /tasks");
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Command("/tasks".into())
        );

        // The arrows still move the highlight, so the menu kept a way to be driven.
        let mut a = app();
        type_into(&mut a, "/");
        act(&mut a, key(KeyCode::Down));
        assert_eq!(
            a.menu.as_ref().and_then(|m| m.current()).map(|c| c.name),
            Some("/resume")
        );
    }

    /// `#646`: Enter while a run is working hands the words to that run. It used to be swallowed
    /// with a note, which is a keystroke that did nothing for the one person who thought of
    /// something mid-answer.
    #[test]
    fn enter_while_a_run_is_working_is_a_steer_not_a_note() {
        let mut a = app();
        a.running = true;
        a.activity = Activity::Tool("read_file".into());
        for ch in "use the other file".chars() {
            assert_eq!(act(&mut a, key(KeyCode::Char(ch))), Action::None);
        }
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Submit {
                text: "use the other file".into(),
                bang: true,
            },
            "the same action an idle Enter produces — the loop routes it, not the keyboard"
        );
        assert_eq!(a.input, "", "and the line is spent");
        assert!(a.running, "the run it steered is still running");
    }

    /// `#646`: a steer is drawn where it was typed and held for the run, and the readout says so.
    /// The bubble is not the transcript's guess: the message is stored by the run at the boundary
    /// it is read at, so what is on screen is what will be in the session.
    #[test]
    fn a_steer_draws_its_bubble_and_waits_for_the_run_to_read_it() {
        let mut a = app();
        a.running = true;
        let flight = Running {
            cancel: Cancel::new(),
            steer: Steer::new(),
            calls: eclipse_core::cancel::CallCancels::new(),
        };
        steer(&mut a, &flight, "check the tests first".into());
        assert_eq!(
            a.blocks.last(),
            Some(&Block::User("check the tests first".into())),
            "the bubble appears at once, where it was typed"
        );
        assert_eq!(
            flight.steer.pending(),
            1,
            "and the run has something to read"
        );
        assert_eq!(
            a.queued,
            vec!["check the tests first".to_string()],
            "the readout lists it"
        );

        // The run reads it: the words are in the queue exactly once, and the bar stops counting.
        assert_eq!(
            flight.steer.drain(),
            vec!["check the tests first".to_string()]
        );
        a.on_event(AgentEvent::Steered {
            text: "check the tests first".into(),
            pending: 0,
        });
        assert!(a.queued.is_empty());
    }

    /// `#646`: a queue that is full says so and does not draw a bubble. A refusal that looked like
    /// a message would be a transcript claiming the model was told something it never read.
    #[test]
    fn a_refused_steer_draws_no_bubble_and_names_the_cap() {
        let mut a = app();
        a.running = true;
        let flight = Running {
            cancel: Cancel::new(),
            steer: Steer::new(),
            calls: eclipse_core::cancel::CallCancels::new(),
        };
        for i in 0..eclipse_core::steer::STEER_CAP {
            assert!(matches!(
                flight.steer.push(format!("queued {i}")),
                SteerPush::Queued { .. }
            ));
        }
        steer(&mut a, &flight, "one too many".into());
        match a.blocks.last() {
            Some(Block::Note { text, .. }) => assert!(
                text.contains(&eclipse_core::steer::STEER_CAP.to_string()),
                "the sentence names the cap: {text}"
            ),
            other => panic!("expected the refusal as a note, got {other:?}"),
        }
        assert!(
            !a.blocks
                .iter()
                .any(|b| matches!(b, Block::User(t) if t == "one too many")),
            "no bubble for a message nobody held"
        );
        assert_eq!(
            a.input, "one too many",
            "and the words go back into the line: a refusal is not a second way to lose them"
        );
    }

    /// `#607`: a goal continuation starts a turn of its own and arms a cancel handle for it.
    /// Clearing the finished turn's handle after that wiped the new one, so Esc did nothing for
    /// every continuation turn — the goal ran on to its budget whatever the reader pressed.
    #[test]
    fn a_goal_continuation_keeps_the_cancel_its_own_turn_armed() {
        let mut handle: Option<Running> = Some(Running {
            cancel: Cancel::new(),
            steer: Steer::new(),
            calls: eclipse_core::cancel::CallCancels::new(),
        });
        let next = Cancel::new();
        let keep = next.clone();
        end_run(&mut handle, move |slot| {
            *slot = Some(Running {
                cancel: next,
                steer: Steer::new(),
                calls: eclipse_core::cancel::CallCancels::new(),
            })
        });
        let armed = handle.expect("the continuation's handle survives the turn that ended");
        assert!(
            !armed.cancel.is_cancelled(),
            "and it is the new turn's handle, still live"
        );
        // Esc presses this one: proving the handle is the continuation's, not a stale copy.
        keep.cancel();
        assert!(armed.cancel.is_cancelled());
    }
}

/// `#2915`, `#2916`: the two request lines — `/model`'s `· asking the endpoint which models it
/// serves…` and `/resume`'s `· reading recent sessions…`. Both were written and never settled, so
/// a transcript that had finished the work still said the interface was doing it.
#[cfg(test)]
mod request_note_tests {
    use super::*;

    fn app() -> App {
        App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        )
    }

    fn notes(app: &App) -> Vec<String> {
        app.blocks
            .iter()
            .filter_map(|b| match b {
                Block::Note { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// `#2915`: the `…` row the request armed is the row the answer settles — one row, and it says
    /// what the endpoint actually served.
    #[test]
    fn the_models_request_line_settles_to_what_the_endpoint_served() {
        let mut app = app();
        app.blocks.clear();
        begin_models_note(&mut app, &None);
        assert_eq!(
            notes(&app),
            vec!["asking the endpoint which models it serves…"]
        );
        assert_eq!(app.blocks.len(), 1);

        settle_models_note(&mut app, 3);
        assert_eq!(
            notes(&app),
            vec!["3 models served"],
            "the in-progress row survived its own answer"
        );
        assert_eq!(
            app.blocks.len(),
            1,
            "the answer stacked under the `…`: {:?}",
            app.blocks
        );

        // A named route's line names the route on the way in and is settled the same way.
        app.blocks.clear();
        begin_models_note(&mut app, &Some("pc1".into()));
        settle_models_note(&mut app, 1);
        assert_eq!(notes(&app), vec!["1 model served"], "{:?}", app.blocks);
    }

    /// `#2916`: the same for `/resume` — and a `/resume` run twice in a row leaves no `…` at all.
    #[test]
    fn the_sessions_request_line_settles_to_what_the_store_answered() {
        let mut app = app();
        app.blocks.clear();
        begin_sessions_note(&mut app);
        settle_sessions_note(&mut app, 4);
        // A second `/resume`, as the audit did: two `…` lines used to stay on screen.
        begin_sessions_note(&mut app);
        settle_sessions_note(&mut app, 4);
        assert_eq!(notes(&app), vec!["4 sessions stored", "4 sessions stored"]);
        assert!(
            notes(&app).iter().all(|t| !t.ends_with('…')),
            "an in-progress row survived: {:?}",
            notes(&app)
        );
    }

    /// `#3056`: a paste landing on the open `/help` page was inserted into the composer behind it,
    /// with no note — every other modal refused it and said so. The guard was a chain of
    /// `Option::is_some()` tests that named five modals and had left `Help` out; it is now
    /// `Overlay::blocks_paste`, an exhaustive `match`.
    #[test]
    fn a_paste_on_the_help_page_is_refused_with_a_note_and_never_reaches_the_composer() {
        let mut app = app();
        app.help = Some(app::Help::new("a long page of keys", 60, 10));
        assert_eq!(
            app.overlay(),
            Overlay::Help,
            "the help page owns the keyboard, so it owns the paste"
        );
        app.blocks.clear();

        take_paste_into(&mut app, "/model some/path");

        assert!(
            app.input.is_empty(),
            "the paste went into the composer behind the help page: {:?}",
            app.input
        );
        assert_eq!(
            notes(&app),
            vec!["a paste arrived while a dialog was open — nothing was inserted"],
            "the refusal is what every other modal says: {:?}",
            app.blocks
        );

        // The guard has to be exhaustive, not just widened to include Help: a paste on the bare
        // composer, the `/` menu and a run in flight is still text for the line.
        for (name, open) in [
            ("the bare line", Overlay::Line),
            ("the command menu", Overlay::Menu),
            ("a run in flight", Overlay::Running),
        ] {
            assert!(
                !open.blocks_paste(),
                "{name} is the composer itself, and a paste is text for it"
            );
        }
        // And with the page closed the same paste is text for the line again.
        app.help = None;
        app.blocks.clear();
        take_paste_into(&mut app, "/model some/path");
        assert_eq!(app.input, "/model some/path", "{:?}", app.input);
        assert!(notes(&app).is_empty(), "{:?}", app.blocks);
    }

    /// `#3029`: dragging a terminal edge emits dozens of resize events a second, and every one of
    /// them used to clear the screen and build a fresh inline terminal — a cursor query the
    /// terminal can fail to answer while it is busy reflowing. The error went straight out of
    /// `run()` with a `?`, so one drag ended the session with `The cursor position could not be
    /// read within a normal duration`.
    ///
    /// Two things are pinned here: a burst collapses into ONE due time, and a failed attempt
    /// schedules a retry rather than escaping.
    #[test]
    fn a_burst_of_resize_events_becomes_one_redock_and_a_failure_is_retried() {
        use std::time::{Duration, Instant};

        let mut dock = Redock::default();
        let start = Instant::now();
        assert!(
            !dock.due(start),
            "nothing is scheduled before a resize arrives"
        );
        assert!(
            dock.left(start).is_none(),
            "and there is no deadline to wait for"
        );

        // Forty events over a drag, one every 4 ms: each pushes the due time out, so no re-dock
        // happens while the window is still moving.
        for i in 0..40u64 {
            let at = start + Duration::from_millis(i * 4);
            dock.resized(at);
            assert!(
                !dock.due(at),
                "re-docked mid-drag, at event {i} — the screen would be cleared forty times"
            );
        }
        // When the burst goes quiet, the one re-dock it earned comes due — not before.
        let quiet_from = start + Duration::from_millis(39 * 4);
        assert!(
            !dock.due(quiet_from + Duration::from_millis(RESIZE_DEBOUNCE.as_millis() as u64 - 1)),
            "the burst re-docked before the quiet period was up"
        );
        assert!(
            dock.due(quiet_from + RESIZE_DEBOUNCE),
            "the re-dock never came due: the resize would leave the pane where it was"
        );

        // A failed attempt is retryable: `run()` no longer `?`-exits on it.
        dock.failed(quiet_from + RESIZE_DEBOUNCE);
        let after = quiet_from + RESIZE_DEBOUNCE;
        assert!(
            !dock.due(after),
            "the retry fired immediately — it would spin on a terminal that cannot answer"
        );
        assert!(
            dock.due(after + REDOCK_RETRY),
            "the retry was never scheduled: one dropped cursor query would strand the screen"
        );
        // And a success ends it: nothing is outstanding until the next resize.
        dock.done();
        assert!(!dock.due(after + REDOCK_RETRY + REDOCK_RETRY));
        assert!(dock.left(after).is_none());

        // The loop waits for the deadline, not the ordinary 90 ms tick, so a debounce does not
        // cost a stutter.
        dock.resized(after);
        let left = dock
            .left(after)
            .expect("a scheduled re-dock has a deadline to wait for");
        assert_eq!(
            left, RESIZE_DEBOUNCE,
            "the wait is not the time left to the deadline"
        );
        assert!(
            left < Duration::from_millis(90),
            "the debounce is longer than the tick it is meant to beat"
        );
    }
}
