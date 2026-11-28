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
pub mod view;

use app::{Action, Activity, App, Approval, Block, NoteKind};
use eclipse_core::cancel::Cancel;
use eclipse_core::runtime::{Agent, AgentEvent};
use eclipse_core::tools::{AllowAll, Approver};
use eclipse_core::Error;
use ratatui::crossterm::event::{self, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

/// Everything the loop can wake up for.
pub enum UiEvent {
    Key(KeyEvent),
    Paste(String),
    Agent(AgentEvent),
    /// A run ended: the session id, or a message for the transcript.
    Done(Result<String, String>),
    Approval {
        tool: String,
        summary: String,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    /// Nothing happened; exists so the spinner turns and the elapsed time moves.
    Tick,
}

/// Asks the user, from inside a run, and parks until the modal answers.
struct UiApprover {
    tx: Sender<UiEvent>,
}

#[async_trait::async_trait]
impl Approver for UiApprover {
    async fn approve(&self, tool: &str, summary: &str) -> bool {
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
            // The interface is gone; refusing is the safe answer.
            return false;
        }
        rx.await.unwrap_or(false)
    }
}

/// Restores the terminal however this function is left, panics included.
struct Terminal;

impl Terminal {
    fn enter() -> Self {
        ratatui::init();
        Self
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

/// What the interface needs to open, gathered by the caller that read the config.
pub struct Setup {
    pub status: crate::status::Status,
    pub model: String,
    pub workspace: String,
    pub profile: Option<String>,
    pub session: Option<String>,
    pub yes: bool,
}

/// Run the interface until the user quits. Blocking: call it from `block_in_place` (or a
/// thread of its own) on a multi-threaded runtime.
pub fn run(handle: tokio::runtime::Handle, agent: Agent, setup: Setup) -> anyhow::Result<()> {
    let Setup {
        status,
        model,
        workspace,
        profile,
        session,
        yes,
    } = setup;
    let (tx, rx) = std::sync::mpsc::channel::<UiEvent>();
    spawn_input(tx.clone());

    let mut app = App::new(status, &model, &workspace, profile);
    app.session = session;
    app.status.session = app.session.clone();
    let agent = Arc::new(agent);

    let _terminal = Terminal::enter();
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout()))?;

    let mut running_cancel: Option<Cancel> = None;

    // First paint before the first keystroke: an empty terminal is not an interface.
    terminal.draw(|f| view::draw(f, &app))?;

    while !app.quit {
        let event = rx.recv_timeout(Duration::from_millis(90));
        let mut redraw = false;
        match event {
            Ok(UiEvent::Tick) => {
                app.ticks = app.ticks.wrapping_add(1);
                // Only worth a repaint when something is actually moving.
                redraw = app.busy() || app.approval.is_some();
            }
            Ok(UiEvent::Agent(e)) => {
                app.on_event(e);
                redraw = true;
            }
            Ok(UiEvent::Done(outcome)) => {
                app.on_done(outcome);
                running_cancel = None;
                redraw = true;
            }
            Ok(UiEvent::Approval {
                tool,
                summary,
                reply,
            }) => {
                app.approval = Some(Approval {
                    tool,
                    summary,
                    reply,
                });
                redraw = true;
            }
            Ok(UiEvent::Paste(text)) => {
                app.insert_str(&text);
                redraw = true;
            }
            Ok(UiEvent::Key(key)) => {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                match act(&mut app, key) {
                    Action::None => redraw = true,
                    Action::Submit(text) => {
                        submit(
                            &handle,
                            &tx,
                            &agent,
                            &mut app,
                            &mut running_cancel,
                            text,
                            yes,
                        );
                        redraw = true;
                    }
                    Action::CancelRun => {
                        if let Some(c) = &running_cancel {
                            c.cancel();
                            app.note(NoteKind::Warn, "stopping…");
                        }
                        redraw = true;
                    }
                    Action::Command(cmd) => {
                        if command(&mut app, &cmd, &mut running_cancel) {
                            app.quit = true;
                        }
                        redraw = true;
                    }
                    Action::Quit => app.quit = true,
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if redraw {
            terminal.draw(|f| view::draw(f, &app))?;
        }
    }
    Ok(())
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
                // Resize is handled by the next draw: the layout is recomputed anyway.
                Ok(_) => {}
                Err(_) => break,
            },
            Ok(false) => {
                if tx.send(UiEvent::Tick).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    });
}

/// One key, one decision. Anything that needs the loop (sending, cancelling) comes back
/// as an [`Action`] rather than being done here.
pub fn act(app: &mut App, key: KeyEvent) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // An approval owns the keyboard while it is up: a stray key must not answer it.
    if app.approval.is_some() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                app.answer_approval(true);
                return Action::None;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.answer_approval(false);
                return Action::None;
            }
            _ => return Action::None,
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
            if app.busy() {
                app.note(NoteKind::Warn, "a run is in flight (esc to stop it)");
                return Action::None;
            }
            let text = app.take();
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                return Action::None;
            }
            if let Some(cmd) = trimmed.strip_prefix('/') {
                let cmd = format!("/{cmd}");
                // Echo the command, the way a shell shows what it ran.
                app.blocks.push(Block::User(trimmed));
                return Action::Command(cmd);
            }
            Action::Submit(trimmed)
        }
        KeyCode::Char(ch) => {
            if ctrl {
                match ch {
                    'a' => app.home(),
                    'e' => app.end(),
                    'u' => app.kill_line(),
                    'k' => {
                        let keep: String = app.input.chars().take(app.cursor).collect();
                        app.input = keep;
                    }
                    'l' => app.blocks.clear(),
                    _ => {}
                }
                return Action::None;
            }
            app.insert(ch);
            Action::None
        }
        KeyCode::Backspace => {
            app.backspace();
            Action::None
        }
        KeyCode::Delete => {
            app.delete();
            Action::None
        }
        KeyCode::Left => {
            if ctrl {
                app.home()
            } else {
                app.move_left()
            }
            Action::None
        }
        KeyCode::Right => {
            if ctrl {
                app.end()
            } else {
                app.move_right()
            }
            Action::None
        }
        KeyCode::Home => {
            app.home();
            Action::None
        }
        KeyCode::End => {
            app.end();
            Action::None
        }
        KeyCode::Up if shift => {
            app.scroll_up(3);
            Action::None
        }
        KeyCode::Down if shift => {
            app.scroll_down(3);
            Action::None
        }
        KeyCode::Up => {
            app.earlier();
            Action::None
        }
        KeyCode::Down => {
            app.later();
            Action::None
        }
        KeyCode::PageUp => {
            app.scroll_up(15);
            Action::None
        }
        KeyCode::PageDown => {
            app.scroll_down(15);
            Action::None
        }
        _ => Action::None,
    }
}

fn submit(
    handle: &tokio::runtime::Handle,
    tx: &Sender<UiEvent>,
    agent: &Arc<Agent>,
    app: &mut App,
    running_cancel: &mut Option<Cancel>,
    text: String,
    yes: bool,
) {
    app.history.push(&text);
    app.blocks.push(Block::User(text.clone()));
    app.follow = true;
    app.scroll = 0;
    app.running = true;
    app.activity = Activity::Requesting;
    app.ticks = 0;

    // Fix the id before the run so a failed first turn can be retried in the same session.
    let id = app
        .session
        .get_or_insert_with(|| agent.store().new_id())
        .clone();
    app.status.session = Some(id.clone());

    let cancel = Cancel::new();
    *running_cancel = Some(cancel.clone());

    let agent = Arc::clone(agent);
    let tx = tx.clone();
    handle.spawn(async move {
        let sink = {
            let tx = tx.clone();
            move |e: AgentEvent| {
                let _ = tx.send(UiEvent::Agent(e));
            }
        };
        // Two approvers, one call site: the runtime takes a trait object either way.
        let allow = AllowAll;
        let ask = UiApprover { tx: tx.clone() };
        let approver: &dyn Approver = if yes { &allow } else { &ask };
        let result = agent
            .run_cancellable(Some(&id), &text, approver, &sink, &cancel)
            .await;
        let outcome = match result {
            Ok(run) => Ok(run.session_id),
            Err(Error::Cancelled) => Err("cancelled".to_string()),
            Err(e) => Err(format!("{e:#}")),
        };
        let _ = tx.send(UiEvent::Done(outcome));
    });
}

/// Slash commands. Returns whether the interface should close.
fn command(app: &mut App, cmd: &str, running_cancel: &mut Option<Cancel>) -> bool {
    match cmd {
        "/exit" | "/quit" => return true,
        "/help" => app.note(
            NoteKind::Info,
            "/new     start a new session\n\
             /id      show the current session id\n\
             /status  tokens, cache, timings, budget\n\
             /clear   clear the transcript\n\
             /exit    quit\n\
             keys: esc stop · ⇧↑/⇧↓ scroll · ⌃U clear line · ⌃D quit",
        ),
        "/new" => {
            app.session = None;
            app.status.session = None;
            app.note(NoteKind::Info, "new session");
        }
        "/id" => {
            let id = app.session.clone().unwrap_or_else(|| "(none yet)".into());
            app.note(NoteKind::Info, id);
        }
        "/status" => {
            let detail = app.status.detail(&crate::ui::Style::plain());
            app.note(NoteKind::Info, detail.trim_start().to_string());
        }
        "/clear" => app.blocks.clear(),
        other => {
            let _ = running_cancel;
            app.note(
                NoteKind::Warn,
                format!("unknown command {other}; try /help"),
            );
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::Status;
    use eclipse_core::usage::TurnUsage;
    use ratatui::crossterm::event::KeyCode;

    fn app() -> App {
        App::new(Status::new("m", "h:1", 1000, "/w".into()), "m", "/w", None)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn enter_submits_and_a_slash_runs_a_command() {
        let mut a = app();
        for ch in "hello".chars() {
            act(&mut a, key(KeyCode::Char(ch)));
        }
        assert_eq!(
            act(&mut a, key(KeyCode::Enter)),
            Action::Submit("hello".into())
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

    #[test]
    fn a_second_enter_while_running_is_refused_rather_than_queued() {
        let mut a = app();
        a.running = true;
        for ch in "more".chars() {
            act(&mut a, key(KeyCode::Char(ch)));
        }
        assert_eq!(act(&mut a, key(KeyCode::Enter)), Action::None);
        assert_eq!(a.input, "more", "the text is kept for after the run");
        assert!(matches!(
            a.blocks.last(),
            Some(Block::Note {
                kind: NoteKind::Warn,
                ..
            })
        ));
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

    #[test]
    fn an_approval_owns_the_keyboard() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval {
            tool: "shell".into(),
            summary: "rm -rf".into(),
            reply: tx,
        });
        // A normal character is swallowed, not typed into the composer.
        assert_eq!(act(&mut a, key(KeyCode::Char('x'))), Action::None);
        assert!(a.input.is_empty());
        assert!(a.approval.is_some());
        // `y` answers and clears the modal.
        assert_eq!(act(&mut a, key(KeyCode::Char('y'))), Action::None);
        assert!(a.approval.is_none());
        assert_eq!(rx.try_recv(), Ok(true));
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
        let mut cancel = None;
        assert!(!command(&mut a, "/status", &mut cancel));
        let text = match a.blocks.last() {
            Some(Block::Note { text, .. }) => text.clone(),
            other => panic!("expected a note, got {other:?}"),
        };
        assert!(text.contains("1200"), "{text}");
        assert!(text.contains("cache 83%"), "{text}");
    }

    #[test]
    fn new_session_clears_the_id_without_losing_the_transcript() {
        let mut a = app();
        a.session = Some("s1".into());
        a.blocks.push(Block::User("hi".into()));
        let mut cancel = None;
        command(&mut a, "/new", &mut cancel);
        assert!(a.session.is_none());
        assert_eq!(a.blocks.len(), 2, "history stays, plus the note");
        assert!(command(&mut a, "/exit", &mut cancel), "/exit asks to close");
    }
}
