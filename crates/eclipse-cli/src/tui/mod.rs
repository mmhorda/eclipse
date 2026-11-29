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
pub mod clipboard;
pub mod logo;
pub mod view;

use crate::approve::{Choice, SessionAllows};
use app::{Action, Activity, App, Approval, Block, NoteKind};
use eclipse_core::approvals::{Decision, Pending};
use eclipse_core::cancel::Cancel;
use eclipse_core::runtime::{Agent, AgentEvent};
use eclipse_core::tools::{AllowAll, Approver};
use eclipse_core::Error;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent,
};
use ratatui::crossterm::execute;
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

/// Everything the loop can wake up for.
pub enum UiEvent {
    Key(KeyEvent),
    Paste(String),
    /// A wheel notch, a drag, or a click on the right-click menu.
    ///
    /// The capture that buys the wheel also takes the terminal's own selection and its context
    /// menu, so both are this interface's job — the pointer only exists here because the wheel
    /// does.
    Mouse(MouseEvent),
    Agent(AgentEvent),
    /// A run ended: the session id, or a message for the transcript.
    Done(Result<String, String>),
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
    /// What the endpoint behind `route` says it serves, and what went wrong if it said nothing.
    /// The route travels with the answer so the list can be attributed to the place it came from.
    Models(Option<String>, Result<Vec<String>, String>),
    /// The stored sessions, for `/resume`.
    Sessions(Result<Vec<app::Picked>, String>),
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
    /// Nothing happened; exists so the spinner turns and the elapsed time moves.
    Tick,
}

/// Asks the user, from inside a run, and parks until the modal answers.
struct UiApprover {
    tx: Sender<UiEvent>,
    /// Tools already allowed for this session: answered without a modal.
    allows: SessionAllows,
}

#[async_trait::async_trait]
impl Approver for UiApprover {
    async fn decide(&self, call: &Pending) -> Decision {
        let (tool, summary) = (call.tool.as_str(), call.summary.as_str());
        if self.allows.contains(tool) {
            return Decision::Allow;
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
            return Decision::Defer;
        }
        let choice = rx.await.unwrap_or(Choice::Deny);
        if choice == Choice::Session {
            self.allows.insert(tool);
        }
        match choice {
            Choice::Deny => Decision::Deny("declined in the panel".to_string()),
            _ => Decision::Allow,
        }
    }
}

/// Restores the terminal however this function is left, panics included.
struct Terminal;

impl Terminal {
    fn enter() -> Self {
        ratatui::init();
        // Two things raw mode does not give you, and both of them were bugs until they were
        // asked for:
        //
        // * mouse capture, because without it a wheel notch arrives as an arrow key, and an
        //   arrow key is "the previous command" here. The wheel then walked the history instead
        //   of scrolling the transcript. With capture on, the wheel is a `Mouse` event and the
        //   transcript gets it. Capture also takes the terminal's selection and its right-click
        //   menu, so both are this program's: a drag selects, button 2 offers copy and paste, and
        //   ⇧drag still goes to the terminal for anyone who wants the screen as text.
        // * bracketed paste, because without it every newline inside a paste arrives as `Enter`,
        //   and this interface reads `Enter` as "submit". A 2 kB paste became a dozen attempts
        //   to start a run, each one refused with "a run is in flight".
        let mut out = std::io::stdout();
        let _ = execute!(out, EnableMouseCapture, EnableBracketedPaste);
        Self
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        // Before `restore()`: a terminal left in bracketed-paste mode pastes escape sequences
        // into the shell prompt after the interface has exited.
        let _ = execute!(out, DisableBracketedPaste, DisableMouseCapture);
        ratatui::restore();
    }
}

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
    pub yes: bool,
    /// The config file this process read, for `/settings` and `/set`.
    pub config_path: Option<std::path::PathBuf>,
    /// The update notice, if there is one to say: shown once as a note, because a line printed
    /// to the terminal before the screen is taken over would be gone before anyone read it.
    pub notice: Option<String>,
    /// Where `[hooks]` hooks put their one-line reports. The full-screen UI owns the terminal,
    /// so a line on stderr would garble the screen or be lost; these are shown as notes when
    /// the run that produced them is done.
    pub hook_notes: Arc<std::sync::Mutex<Vec<String>>>,
}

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
        yes,
        config_path,
        notice,
        hook_notes,
    } = setup;
    let (tx, rx) = std::sync::mpsc::channel::<UiEvent>();
    spawn_input(tx.clone());

    let mut app = App::new(status, &model, &workspace, profile);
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
        })),
    }
    if let Some(text) = notice {
        app.note(NoteKind::Info, text);
    }
    app.session = session;
    app.status.session = app.session.clone();
    app.config_path = config_path.clone();
    let agent = Arc::new(agent);
    // One set for the whole interface session: "allow shell for this session" has to answer
    // the next `shell` without a modal, including the one in the next turn.
    let l = Loop {
        handle: handle.clone(),
        tx: tx.clone(),
        agent: Arc::clone(&agent),
        allows: SessionAllows::new(),
    };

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
            Ok(UiEvent::Routed(hops)) => {
                app.on_routed(hops);
                redraw = true;
            }
            Ok(UiEvent::Delegated(children)) => {
                app.on_delegated(&children);
                redraw = true;
            }
            Ok(UiEvent::Done(outcome)) => {
                app.on_done(outcome);
                let said: Vec<String> = hook_notes
                    .lock()
                    .map(|mut n| std::mem::take(&mut *n))
                    .unwrap_or_default();
                for line in said {
                    let line = line.strip_prefix("note: ").unwrap_or(&line);
                    app.note(NoteKind::Info, line.to_string());
                }
                running_cancel = None;
                redraw = true;
            }
            Ok(UiEvent::Approval {
                tool,
                summary,
                reply,
            }) => {
                app.approval = Some(Approval::new(tool, summary, reply));
                redraw = true;
            }
            Ok(UiEvent::Models(route, Ok(models))) => {
                app.listing_models = false;
                app.set_models_from(route, models);
                redraw = true;
            }
            Ok(UiEvent::Budget { window, budget }) => {
                app.set_context(window, budget);
                redraw = true;
            }
            Ok(UiEvent::Sessions(Ok(items))) => {
                app.set_sessions(items);
                redraw = true;
            }
            Ok(UiEvent::Sessions(Err(why))) => {
                app.note(NoteKind::Warn, format!("could not list sessions: {why}"));
                redraw = true;
            }
            Ok(UiEvent::Resumed(Ok((id, blocks, interrupted)))) => {
                app.apply_session(id, blocks, interrupted);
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
                app.note(
                    NoteKind::Warn,
                    match &route {
                        Some(name) => format!("could not list models from `{name}`: {why}"),
                        None => format!("could not list models: {why}"),
                    },
                );
                redraw = true;
            }
            Ok(UiEvent::Paste(text)) => {
                app.take_paste(&text);
                redraw = true;
            }
            Ok(UiEvent::Mouse(m)) => {
                if let Some(click) = mouse(&mut app, m) {
                    clicked(&mut app, click);
                }
                redraw = true;
            }
            Ok(UiEvent::Key(key)) => {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                match act(&mut app, key) {
                    Action::None => redraw = true,
                    Action::Submit(text) => {
                        submit(&l, &mut app, &mut running_cancel, text, yes);
                        redraw = true;
                    }
                    Action::CancelRun => {
                        if let Some(c) = &running_cancel {
                            c.cancel();
                            app.note(NoteKind::Warn, "stopping…");
                        }
                        redraw = true;
                    }
                    Action::Resume(id) => {
                        let agent = Arc::clone(&l.agent);
                        let tx = l.tx.clone();
                        l.handle.spawn(async move {
                            let loaded = agent
                                .store()
                                .load_records(&id)
                                .map(|records| {
                                    let (blocks, interrupted) = app::blocks_from(&records);
                                    (id, blocks, interrupted)
                                })
                                .map_err(|e| format!("{e:#}"));
                            let _ = tx.send(UiEvent::Resumed(loaded));
                        });
                    }
                    Action::PickModel(name, route) => {
                        // The old name, so "did it change" is a real question: `apply_model`
                        // updates both copies on success.
                        let before = app.model.clone();
                        apply_model(&l, &mut app, name, route.as_deref(), &mut model);
                        if app.model != before {
                            reprobe_budget(&l);
                        }
                    }
                    Action::PickProvider(route) => {
                        ask_models_from(&l, &mut app, Some(route));
                    }
                    Action::Command(cmd) => {
                        match command(&mut app, &cmd, &mut running_cancel) {
                            Command::Quit => app.quit = true,
                            Command::Keep | Command::Unknown => {}
                            Command::Ask(arg) => {
                                ask_models(&l, &mut app, &arg, &mut model);
                            }
                            Command::Sessions => ask_sessions(&l, &mut app),
                            Command::Compress => {
                                l.agent.compress_now();
                                app.note(
                                    NoteKind::Info,
                                    "compacted: the next request keeps the first turn and the \
                                     newest turns and replaces the middle with the compiled \
                                     handoff; the transcript is unchanged"
                                        .to_string(),
                                );
                            }
                            Command::New => {
                                let welcome = app.blocks.iter().find_map(|b| match b {
                                    Block::Welcome(w) => Some(w.clone()),
                                    _ => None,
                                });
                                match welcome {
                                    // The pane is still the first block in a fresh session, so
                                    // it can be reused rather than rebuilt.
                                    Some(welcome) => app.start_new_session(Some(welcome)),
                                    None => app.start_new_session(None),
                                }
                                model = app.model.clone();
                                app.note(NoteKind::Info, "new session");
                            }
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

/// The handles a turn needs: the runtime, the event channel, the agent and the answers
/// allowed for this session. Bundled because every call site would otherwise repeat them.
#[derive(Clone)]
struct Loop {
    handle: tokio::runtime::Handle,
    tx: Sender<UiEvent>,
    agent: Arc<Agent>,
    allows: SessionAllows,
}

/// `/resume`: ask the store for the recent sessions and hand them to the picker.
fn ask_sessions(l: &Loop, app: &mut App) {
    app.note(NoteKind::Info, "reading recent sessions…");
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    l.handle.spawn(async move {
        let listed = agent
            .store()
            .list()
            .map(|infos| {
                infos
                    .into_iter()
                    .map(|s| {
                        // A child shows what it is; the title still wins when there is one.
                        let preview = if s.subagent().is_some() {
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

/// Use `name` from the next turn on. One implementation for the menu and for typing it, so the
/// two cannot disagree about what a switch does or what it says.
fn apply_model(l: &Loop, app: &mut App, name: String, route: Option<&str>, model: &mut String) {
    // The route first: setting the model before the route would validate the name against the
    // endpoint that is about to be left.
    if let Some(route) = route {
        if let Err(e) = l.agent.set_route(Some(route)) {
            app.note(NoteKind::Warn, format!("{e:#}"));
            return;
        }
    }
    if name == *model {
        // The route may still have changed, which is a real change even when the model name is
        // the same one the old endpoint served.
        app.note(
            NoteKind::Info,
            match route {
                Some(route) => format!("provider: {route}, model: {name} — already in use"),
                None => format!("model: {name} — already in use"),
            },
        );
        return;
    }
    match l.agent.set_model(Some(name.clone())) {
        Ok(()) => {
            *model = name.clone();
            app.set_model_name(&name);
            let where_ = match route {
                Some(route) => format!("provider: {route}, model: {name}"),
                None => format!("model: {name}"),
            };
            app.note(
                NoteKind::Info,
                format!("{where_} — this session only; the configuration file is unchanged"),
            );
        }
        Err(e) => app.note(NoteKind::Warn, format!("{e:#}")),
    }
}

/// `/model` and `/model <n|name>`: ask the endpoint, or switch to what it already told us.
fn ask_models(l: &Loop, app: &mut App, arg: &str, model: &mut String) {
    if arg.is_empty() {
        // Which endpoint to ask is only a question when the configuration has more than one. With
        // one, the old single-step `/model` is the whole answer.
        let routes = l.agent.route_infos();
        if routes.len() > 1 {
            let current = routes
                .iter()
                .find(|r| r.model == *model)
                .map(|r| r.name.clone());
            app.open_providers(&routes, current.as_deref());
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
    app.note(
        NoteKind::Info,
        match &route {
            Some(name) => format!("asking `{name}` which models it serves…"),
            None => "asking the endpoint which models it serves…".to_string(),
        },
    );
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

/// Ask the endpoint what the model now in use can hold. A configured budget wins, so the
/// probe is skipped entirely then — the readout is not allowed to disagree with the config.
/// What the readout shows is the rail the loop will use, which is a share of that window.
fn reprobe_budget(l: &Loop) {
    if l.agent.context_budget_is_configured() {
        return;
    }
    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    l.handle.spawn(async move {
        let window = agent
            .advertised_context_window(std::time::Duration::from_secs(2))
            .await;
        // A failed probe leaves the readout alone rather than inventing a window.
        let seen = window.map(|w| {
            agent.set_advertised_window(w);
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
                Ok(event::Event::Mouse(m)) => {
                    if tx.send(UiEvent::Mouse(m)).is_err() {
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

/// What a wheel notch means here: the transcript, three lines a notch — the same step ⇧↑/⇧↓ take,
/// and it stops following the tail so the next token arriving from the model cannot undo the
/// scroll.
fn wheel(app: &mut App, kind: event::MouseEventKind) {
    match kind {
        event::MouseEventKind::ScrollUp => app.scroll_up(3),
        event::MouseEventKind::ScrollDown => app.scroll_down(3),
        _ => {}
    }
}

/// What a click on the right-click menu asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Click {
    Copy,
    Paste,
    Clear,
}

impl Click {
    /// The item at `index`, when it can act at all. Copy with nothing selected is offered and
    /// does nothing, which is why this returns an `Option` and not a `Click`.
    fn from_item(index: usize, has_selection: bool) -> Option<Self> {
        match index {
            0 if has_selection => Some(Click::Copy),
            1 => Some(Click::Paste),
            2 => Some(Click::Clear),
            _ => None,
        }
    }
}

/// What a click does. One place, because three things ask for it: the mouse, the menu's Enter,
/// and the tests.
pub fn clicked(app: &mut App, click: Click) {
    match click {
        Click::Copy => {
            if let Some(text) = selected(app) {
                copy(app, &text);
            }
        }
        Click::Paste => paste(app),
        Click::Clear => app.selection = None,
    }
}

/// A mouse event, in full: a wheel notch, a drag over the transcript, or a click on the menu.
///
/// Capture is what buys the wheel, and it also takes the terminal's own selection and its
/// right-click menu away — so both have to live here. Selection is over what is *on screen*: the
/// pane records each line it drew and how far down the transcript it was scrolled, and this maps
/// a reported row and column back through that. Dragging past the edge scrolls, because a
/// selection that cannot reach beyond one screen is not a selection.
///
/// A drag does not copy. It selects, and the selection stays lit until something is done with it:
/// a copy that happens on mouse-up is invisible in a terminal that refuses OSC 52, and the text
/// lands wherever the pointer happened to be released.
///
/// Returns what a click on the menu asked for, if one was clicked.
pub fn mouse(app: &mut App, m: event::MouseEvent) -> Option<Click> {
    let (top, left) = app.pane_at.get();
    let lines = app.shown.borrow().len();
    let on_pane = m.row >= top && ((m.row - top) as usize) < lines.max(1);
    let line = app.shown_top.get() + (m.row.saturating_sub(top)) as usize;
    let col = m.column.saturating_sub(left) as usize;
    match m.kind {
        event::MouseEventKind::ScrollUp | event::MouseEventKind::ScrollDown => {
            wheel(app, m.kind);
            None
        }
        // Button 2 is the terminal's menu everywhere else. Here it opens this one.
        event::MouseEventKind::Down(event::MouseButton::Right) => {
            let frame = app.frame.get();
            if frame.0 > 0 && frame.1 > 0 {
                app.context = Some(app::ContextMenu::new(
                    (m.row, m.column),
                    frame,
                    app.selection.is_some(),
                ));
            }
            None
        }
        event::MouseEventKind::Down(event::MouseButton::Left) => {
            if let Some(menu) = app.context.take() {
                // A click anywhere else closes the menu and is not a click on the text: the first
                // click after a menu is spent on dismissing it, the way a menu behaves.
                return menu
                    .item_at(m.row, m.column)
                    .and_then(|index| Click::from_item(index, menu.has_selection));
            }
            if on_pane {
                app.selection = Some(app::Selection::new(line, col));
            }
            None
        }
        event::MouseEventKind::Drag(event::MouseButton::Left) => {
            if let Some(sel) = app.selection.as_mut() {
                sel.drag_to(line, col);
                // Past the edge of the pane the view moves, so a drag can run off the screen.
                if m.row < top {
                    app.scroll_up(1);
                } else if (m.row - top) as usize >= lines {
                    app.scroll_down(1);
                }
            }
            None
        }
        event::MouseEventKind::Up(event::MouseButton::Left) => {
            if let Some(sel) = app.selection.as_mut() {
                sel.drag_to(line, col);
                sel.finished = true;
                // A click, not a drag: nothing was selected, so nothing is left lit.
                if sel.anchor == sel.head {
                    app.selection = None;
                }
            }
            None
        }
        _ => None,
    }
}

/// The selection as text, if there is one.
pub fn selected(app: &App) -> Option<String> {
    let sel = app.selection.as_ref()?;
    let text = sel.text(&app.shown.borrow());
    (!text.is_empty()).then_some(text)
}

/// Copy through a tool if one works, else through the terminal — and say which, because OSC 52
/// can be refused in silence and "copied" would then be a lie.
fn copy(app: &mut App, text: &str) {
    let chars = text.chars().count();
    // The fallback is a write to stdout, which needs a terminal to receive it: a run whose stdout
    // is piped has no clipboard to ask, and then the copy genuinely failed.
    let through_terminal = || {
        use std::io::Write;
        let mut out = std::io::stdout();
        write!(out, "{}", clipboard::osc52(text)).and_then(|()| out.flush())
    };
    let (method, refused) = match clipboard::write(text, &app.clipboard_path) {
        Ok(method) => (method, String::new()),
        Err(why) => match through_terminal() {
            Ok(()) => (clipboard::Method::Osc52, why),
            Err(gone) => {
                app.note(NoteKind::Warn, format!("could not copy: {gone}"));
                return;
            }
        },
    };
    let mut note = format!("copied {chars} character(s) to {}", method.describe());
    if !refused.is_empty() {
        // Naming the tools that were tried is the difference between "it did not work" and a
        // bug report somebody can act on.
        note.push_str(&format!("; no clipboard tool worked ({refused})"));
    }
    app.note(NoteKind::Info, note);
}

/// Paste from the clipboard into the composer. The terminal's own paste arrives as an event with
/// the text already in it; this is the route for the menu and for the key, which do not.
fn paste(app: &mut App) {
    match clipboard::read(&app.clipboard_path) {
        Ok(text) if text.is_empty() => app.note(NoteKind::Warn, "the clipboard is empty"),
        Ok(text) => app.take_paste(&text),
        Err(why) => app.note(
            NoteKind::Warn,
            format!("could not read the clipboard: {why} — the terminal's own paste (⇧insert) still works"),
        ),
    }
}

/// One key, one decision. Anything that needs the loop (sending, cancelling) comes back
/// as an [`Action`] rather than being done here.
pub fn act(app: &mut App, key: KeyEvent) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // An approval owns the keyboard while it is up: a stray key must not answer it. It comes
    // before the session list and the command list, and neither opens over it.
    if app.approval.is_some() {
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
            KeyCode::Char('1') => {
                app.answer_approval(Choice::Once);
                return Action::None;
            }
            KeyCode::Char('2') => {
                app.answer_approval(Choice::Session);
                return Action::None;
            }
            KeyCode::Char('3') => {
                app.answer_approval(Choice::Deny);
                return Action::None;
            }
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                app.answer_approval(Choice::Once);
                return Action::None;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.answer_approval(Choice::Deny);
                return Action::None;
            }
            _ => return Action::None,
        }
    }

    // The session list owns the keyboard while it is up, for the same reason an approval does:
    // a stray key must not switch the session out from under a person.
    //
    // Every printable key narrows the list, so `j` and `k` type rather than move — arrows and Tab
    // are the movement keys here, because a filter you cannot type "json" into is not a filter.
    if app.picker.is_some() {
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
                    app.picker = None;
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
                    Some((app::PickerKind::Sessions, item)) => Action::Resume(item.id),
                    // The list closes here; switching the model is the loop's job, because it
                    // holds the agent.
                    // Step one: the route names the next list, so the menu closes and a request
                    // goes out for what that endpoint serves.
                    Some((app::PickerKind::Provider, item)) => {
                        app.picker = None;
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
                // First press clears the query, second closes: undoing a typo should not throw
                // away the list you were reading.
                let cleared = app
                    .picker
                    .as_mut()
                    .map(|p| p.clear_query())
                    .unwrap_or(false);
                if !cleared {
                    app.picker = None;
                }
                return Action::None;
            }
            _ => return Action::None,
        }
    }

    // The command list takes only the keys that mean something to it. Everything else closes
    // it and goes on to the line, so it can never trap a key the editor would have handled.
    if app.menu.is_some() {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                if let Some(m) = app.menu.as_mut() {
                    m.move_by(-1);
                }
                return Action::None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(m) = app.menu.as_mut() {
                    m.move_by(1);
                }
                return Action::None;
            }
            KeyCode::Tab => {
                app.accept_menu();
                return Action::None;
            }
            // Accept, then fall through to the Enter below: running it is exactly what typing
            // the command and pressing Enter does.
            KeyCode::Enter => app.accept_menu(),
            KeyCode::Esc => {
                app.menu = None;
                return Action::None;
            }
            KeyCode::Char(ch) if !ctrl => {
                app.insert(ch);
                app.refilter_menu();
                return Action::None;
            }
            KeyCode::Backspace => {
                app.backspace();
                app.refilter_menu();
                return Action::None;
            }
            _ => app.menu = None,
        }
    }

    // The right-click menu takes the arrows, Enter and Esc while it is up. Anything else closes
    // it and is handled as usual: a menu that swallows typing is a menu that has taken the line.
    if app.context.is_some() {
        match key.code {
            KeyCode::Up => {
                if let Some(menu) = app.context.as_mut() {
                    menu.move_by(-1);
                }
                return Action::None;
            }
            KeyCode::Down => {
                if let Some(menu) = app.context.as_mut() {
                    menu.move_by(1);
                }
                return Action::None;
            }
            KeyCode::Esc => {
                app.context = None;
                return Action::None;
            }
            KeyCode::Enter => {
                let menu = app.context.take().expect("checked just above");
                if let Some(click) = Click::from_item(menu.pick, menu.has_selection) {
                    clicked(app, click);
                }
                return Action::None;
            }
            _ => app.context = None,
        }
    }

    match key.code {
        // The clipboard keys a terminal would own if it owned the selection. Here they are the
        // application's, so they behave the same everywhere — next to ⇧insert, which the terminal
        // still handles itself and which still works.
        KeyCode::Char('c' | 'C') if ctrl && shift => {
            match selected(app) {
                Some(text) => copy(app, &text),
                None => app.note(
                    NoteKind::Warn,
                    "nothing selected: drag over the text first, then shift+ctrl+c",
                ),
            }
            Action::None
        }
        // Ctrl+V as well as shift+ctrl+v: a terminal with the legacy keyboard protocol sends the
        // same `\x16` for both, and Ctrl+V has no other meaning here, so the pair is free.
        KeyCode::Char('v' | 'V') if ctrl => {
            paste(app);
            Action::None
        }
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
                // A list that is still on its way is not a keystroke that did nothing.
                if app.listing_models {
                    app.note(
                        NoteKind::Info,
                        "still asking the endpoint which models it serves…",
                    );
                }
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
                    // Folding reasoning lives here because this is where the control keys are
                    // dispatched; an arm after this one would never be reached.
                    't' => app.toggle_thinking(),
                    _ => {}
                }
                return Action::None;
            }
            app.insert(ch);
            app.open_menu_for_slash();
            Action::None
        }
        KeyCode::Tab => {
            app.complete_command();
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
            // Home belongs to the line under the cursor; Ctrl+Home is the top of the transcript,
            // the way it is in every editor that has both.
            if ctrl {
                app.scroll_to_top();
            } else {
                app.home();
            }
            Action::None
        }
        KeyCode::End => {
            if ctrl {
                app.scroll_to_bottom();
            } else {
                app.end();
            }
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

fn submit(l: &Loop, app: &mut App, running_cancel: &mut Option<Cancel>, text: String, yes: bool) {
    // The line carried chips where the paste was; the model gets the paste.
    let text = app.expand_pastes(&text);
    app.pastes.clear();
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
        .get_or_insert_with(|| l.agent.store().new_id())
        .clone();
    app.status.session = Some(id.clone());

    let cancel = Cancel::new();
    *running_cancel = Some(cancel.clone());

    let agent = Arc::clone(&l.agent);
    let tx = l.tx.clone();
    let allows = l.allows.clone();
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
        };
        let approver: &dyn Approver = if yes { &allow } else { &ask };
        let result = agent
            .run_cancellable(Some(&id), &text, approver, &sink, &cancel)
            .await;
        let outcome = match result {
            Ok(run) => {
                let _ = tx.send(UiEvent::Routed(run.hops));
                let _ = tx.send(UiEvent::Delegated(run.children));
                Ok(run.session_id)
            }
            Err(Error::Cancelled) => Err("cancelled".to_string()),
            Err(e) => Err(format!("{e:#}")),
        };
        let _ = tx.send(UiEvent::Done(outcome));
    });
}

/// What a slash command asks the loop to do on its behalf. The loop owns the handles; a
/// command handler that reached for them itself would be a second way to reach the agent.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Keep,
    Quit,
    /// `/model` with an optional argument: empty means "ask the endpoint".
    Ask(String),
    /// `/resume`: list the stored sessions.
    Sessions,
    /// `/new`: start a session that does not exist yet.
    New,
    /// `/compress`: compact this session from the next request on.
    Compress,
    /// Nothing ran: no such command here. The note saying so is already in the transcript.
    Unknown,
}

/// Keys the `/help` footer names; the commands above it come from `commands::help`.
const KEY_HINTS: &str =
    "keys: / menu · tab complete · ↑↓ choose · esc stop · wheel or ⇧↑/⇧↓ scroll · \
     drag to select, then ⇧⌃C or right-click to copy · ⇧⌃V paste · ⌃U clear line · ⌃D quit";

/// The list and the write live in `settings_cli` so the REPL answers with the same words.
fn settings_table(app: &App) -> String {
    match &app.config_path {
        Some(path) => crate::settings_cli::table(path, app.profile.as_deref()),
        None => "this interface was started without a config file: nothing to list".to_string(),
    }
}

fn set_one(app: &App, key: &str, value: &str) -> Result<String, String> {
    let path = app
        .config_path
        .clone()
        .ok_or_else(|| "this interface was started without a config file".to_string())?;
    crate::settings_cli::set_one(&path, app.profile.as_deref(), key, value)
}

/// The words come from `commands::COMMANDS`; the `match` stays a `match` because the handlers
/// need the interface's own state, and the drift test below holds it to the table.
fn command(app: &mut App, cmd: &str, running_cancel: &mut Option<Cancel>) -> Command {
    use crate::commands::{self as table, Front, Parsed};
    let _ = running_cancel;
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
        "/help" => app.note(
            NoteKind::Info,
            format!("{}\n{KEY_HINTS}", table::help(Front::Tui)),
        ),
        "/new" => return Command::New,
        "/id" => {
            let id = app.session.clone().unwrap_or_else(|| "(none yet)".into());
            app.note(NoteKind::Info, id);
        }
        "/status" => {
            let detail = app.status.detail(&crate::ui::Style::plain());
            app.note(NoteKind::Info, detail.trim_start().to_string());
        }
        "/settings" => app.note(NoteKind::Info, settings_table(app)),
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
        "/clear" => app.blocks.clear(),
        "/compress" => return Command::Compress,
        "/resume" => return Command::Sessions,
        "/model" => return Command::Ask(arg.to_string()),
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
        a.approval = Some(Approval::new("shell".into(), "rm -rf".into(), tx));
        // A normal character is swallowed, not typed into the composer.
        assert_eq!(act(&mut a, key(KeyCode::Char('x'))), Action::None);
        assert!(a.input.is_empty());
        assert!(a.approval.is_some());
        // `y` answers and clears the modal.
        assert_eq!(act(&mut a, key(KeyCode::Char('y'))), Action::None);
        assert!(a.approval.is_none());
        assert_eq!(rx.try_recv(), Ok(Choice::Once));
    }

    #[test]
    fn the_cursor_rests_on_deny_and_the_arrows_move_it() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval::new("shell".into(), "date".into(), tx));
        assert_eq!(a.pending_choice(), Some(Choice::Deny), "safe by default");

        // One press of enter must not run a command.
        assert_eq!(act(&mut a, key(KeyCode::Enter)), Action::None);
        assert_eq!(rx.try_recv(), Ok(Choice::Deny));

        // ...but one arrow up makes it easy to say yes on purpose.
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval::new("shell".into(), "date".into(), tx));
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

    #[test]
    fn the_second_answer_is_the_one_that_lasts() {
        let mut a = app();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        a.approval = Some(Approval::new("shell".into(), "date".into(), tx));
        // `2` is the session answer, reachable without counting arrows.
        assert_eq!(act(&mut a, key(KeyCode::Char('2'))), Action::None);
        assert_eq!(rx.try_recv(), Ok(Choice::Session));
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
        assert_eq!(command(&mut a, "/status", &mut cancel), Command::Keep);
        let text = match a.blocks.last() {
            Some(Block::Note { text, .. }) => text.clone(),
            other => panic!("expected a note, got {other:?}"),
        };
        assert!(text.contains("1200"), "{text}");
        assert!(text.contains("cache 83%"), "{text}");
    }

    #[test]
    fn new_session_starts_empty_and_forgets_the_id() {
        let mut a = app();
        a.session = Some("s1".into());
        a.blocks.push(Block::User("hi".into()));
        let mut cancel = None;
        // The command only asks; the loop owns the switch, because clearing the screen is a
        // decision the loop makes once rather than something a key handler does behind its back.
        assert_eq!(command(&mut a, "/new", &mut cancel), Command::New);
        a.start_new_session(Some(welcome()));
        assert!(a.session.is_none(), "the id goes");
        assert!(a.status.session.is_none(), "and the readout agrees");
        assert_eq!(
            a.blocks.len(),
            1,
            "the pane, and nothing from the old session"
        );
        assert!(matches!(a.blocks[0], Block::Welcome(_)));
    }

    #[test]
    fn resume_asks_the_loop_for_the_list() {
        let mut a = app();
        let mut cancel = None;
        assert_eq!(command(&mut a, "/resume", &mut cancel), Command::Sessions);
        assert_eq!(command(&mut a, "/sessions", &mut cancel), Command::Sessions);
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
                "/model",
                "/id",
                "/settings",
                "/set",
                "/status",
                "/compress",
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
        assert_eq!(act(&mut a, key(KeyCode::Char('j'))), Action::None);
        assert_eq!(
            a.menu.as_ref().and_then(|m| m.current()).map(|c| c.name),
            Some("/model")
        );
        assert_eq!(act(&mut a, key(KeyCode::Char('k'))), Action::None);
        assert_eq!(act(&mut a, key(KeyCode::BackTab)), Action::None);
        assert_eq!(a.menu.as_ref().map(|m| m.cursor), Some(0));
        for _ in 0..20 {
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
        assert_eq!(a.input, "/resume");
        assert_eq!(a.cursor, 7);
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
        assert_eq!(menu_names(&a), ["/resume", "/settings", "/set", "/status"]);
        typed(&mut a, "t");
        assert_eq!(menu_names(&a), ["/status"], "`/st` matches one command");
        act(&mut a, key(KeyCode::Backspace));
        assert_eq!(menu_names(&a), ["/resume", "/settings", "/set", "/status"]);
        act(&mut a, key(KeyCode::Backspace));
        assert_eq!(menu_names(&a).len(), 11, "back to the bare slash");
        act(&mut a, key(KeyCode::Backspace));
        assert!(a.menu.is_none(), "an empty line has no menu");

        typed(&mut a, "/z");
        assert!(a.menu.is_none(), "nothing matches, so nothing to show");
        assert_eq!(a.input, "/z");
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
        assert_eq!(menu_names(&a), ["/resume", "/settings", "/set", "/status"]);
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
        a.approval = Some(Approval::new("shell".into(), "date".into(), tx));
        typed(&mut a, "/");
        assert!(a.menu.is_none());
        assert!(a.input.is_empty(), "the approval swallowed the key");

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
        let mut cancel = None;
        command(&mut a, "/help", &mut cancel);
        let text = match a.blocks.last() {
            Some(Block::Note { text, .. }) => text.clone(),
            other => panic!("expected a note, got {other:?}"),
        };
        for c in crate::commands::COMMANDS {
            assert!(text.contains(c.name), "{} missing from\n{text}", c.name);
        }
        assert!(text.contains("tab") && text.contains("↑↓"), "{text}");
    }

    #[test]
    fn every_command_the_table_gives_the_interface_is_handled_here() {
        use crate::commands::{Front, COMMANDS};
        let mut cancel = None;
        for c in COMMANDS {
            for word in std::iter::once(c.name).chain(c.aliases.iter().copied()) {
                let mut a = app();
                let got = command(&mut a, word, &mut cancel);
                if c.front.serves(Front::Tui) {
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
        let mut cancel = None;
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
            assert_eq!(
                command(&mut a, word, &mut cancel),
                Command::Unknown,
                "{word:?} ran"
            );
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

    #[test]
    fn the_provider_step_comes_first_and_the_route_travels_with_the_model() {
        let routes = vec![
            eclipse_core::router::RouteInfo {
                name: "local".into(),
                model: "inkling-2-mini".into(),
                endpoint: "127.0.0.1:18045/v1".into(),
            },
            eclipse_core::router::RouteInfo {
                name: "cloud".into(),
                model: "big".into(),
                endpoint: "ollama.example:443/v1".into(),
            },
        ];
        let mut a = app();
        a.open_providers(&routes, Some("local"));
        let picker = a.picker.as_ref().expect("a menu, not a printed list");
        assert_eq!(picker.kind, app::PickerKind::Provider);
        assert_eq!(
            picker.cursor_name(),
            Some("local"),
            "the cursor starts where you are"
        );
        assert_eq!(
            picker.items[1].preview, "ollama.example:443/v1",
            "the endpoint is the detail line: two routes can be the same box"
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
}

#[cfg(test)]
mod wheel_and_paste_tests {
    use super::*;
    use crate::tui::app::{App, PASTE_INLINE_LIMIT};
    use ratatui::crossterm::event::MouseEventKind;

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

    #[test]
    fn the_terminal_is_told_about_the_wheel_and_about_pastes() {
        // The two modes `ratatui::init()` does not set, and whose absence was the bug: without
        // `?1000h` the wheel arrives as an arrow key (which walks the history), and without
        // `?2004h` a pasted newline arrives as `Enter` (which submits).
        use ratatui::crossterm::execute;
        let mut on = Vec::new();
        execute!(on, EnableMouseCapture, EnableBracketedPaste).unwrap();
        let on = String::from_utf8_lossy(&on).to_string();
        assert!(
            on.contains("\x1b[?1000h"),
            "mouse capture is not enabled: {on:?}"
        );
        assert!(
            on.contains("\x1b[?2004h"),
            "bracketed paste is not enabled: {on:?}"
        );

        let mut off = Vec::new();
        execute!(off, DisableBracketedPaste, DisableMouseCapture).unwrap();
        let off = String::from_utf8_lossy(&off).to_string();
        assert!(
            off.contains("\x1b[?2004l"),
            "bracketed paste would outlive the interface: {off:?}"
        );
        assert!(
            off.contains("\x1b[?1000l"),
            "mouse capture would outlive the interface: {off:?}"
        );
    }

    #[test]
    fn the_wheel_scrolls_the_transcript_and_stops_following_the_tail() {
        let mut app = app();
        assert_eq!(app.scroll, 0);
        assert!(app.follow);

        wheel(&mut app, MouseEventKind::ScrollUp);
        assert_eq!(app.scroll, 3, "a notch is three lines");
        assert!(
            !app.follow,
            "scrolling back must stop the tail from following"
        );

        wheel(&mut app, MouseEventKind::ScrollUp);
        assert_eq!(app.scroll, 6);

        wheel(&mut app, MouseEventKind::ScrollDown);
        assert_eq!(app.scroll, 3);

        // Back at the tail, following resumes: the next token should scroll again.
        wheel(&mut app, MouseEventKind::ScrollDown);
        assert_eq!(app.scroll, 0);
        assert!(app.follow);

        // The wheel never touches the prompt history, which is what it used to do.
        wheel(&mut app, MouseEventKind::ScrollUp);
        assert!(app.input.is_empty(), "a wheel notch typed nothing");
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
    fn ctrl_home_is_the_top_of_the_transcript_and_ctrl_end_the_tail() {
        let mut app = app();
        act(
            &mut app,
            KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
        );
        assert!(!app.follow, "the top is not the tail");
        assert!(app.scroll > 10_000, "far enough that the renderer clamps");
        act(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        assert_eq!(app.scroll, 0);
        assert!(app.follow, "the tail follows again");
        // Without ctrl they are still the line editing keys they have always been.
        app.input = "hello".into();
        app.cursor = 0;
        act(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(app.cursor, 5);
        act(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.cursor, 0);
    }

    #[test]
    fn a_folded_reasoning_block_shows_a_preview_and_a_count() {
        let mut app = app();
        app.blocks.clear();
        // Exactly forty lines, no trailing newline: the count under test is 40 - 5.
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
            joined.contains("reasoning line 0"),
            "the first lines are shown"
        );
        assert!(
            !joined.contains("reasoning line 39"),
            "and the rest is folded away"
        );
        assert!(
            joined.contains("+35 line(s)"),
            "the count says how much: {joined}"
        );
        assert!(joined.contains("thinking"), "and that it is still going");
        assert!(joined.contains("^T"), "and says how to see the rest");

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

    /// A drag over the transcript selects what it crossed; a click selects nothing, and nothing
    /// on the clipboard is the right answer for "I meant to click".
    #[test]
    fn a_drag_selects_what_it_crossed_and_a_click_selects_nothing() {
        let mut app = app();
        app.blocks.clear();
        app.blocks.push(Block::Reply {
            text: "first line\nsecond line\nthird line".into(),
            done: true,
        });
        // Pretend the pane drew three lines at the top of the screen.
        *app.shown.borrow_mut() = vec![
            "first line".into(),
            "second line".into(),
            "third line".into(),
        ];
        app.shown_top.set(0);
        app.pane_at.set((0, 0));

        let at = |kind, row: u16, column: u16| event::MouseEvent {
            kind,
            column,
            row,
            modifiers: event::KeyModifiers::NONE,
        };

        // A click: press and release in one place.
        assert_eq!(
            mouse(
                &mut app,
                at(event::MouseEventKind::Down(event::MouseButton::Left), 0, 3)
            ),
            None
        );
        assert_eq!(
            mouse(
                &mut app,
                at(event::MouseEventKind::Up(event::MouseButton::Left), 0, 3)
            ),
            None
        );
        assert!(app.selection.is_none(), "a click is not a selection");

        // A drag from the middle of the first line into the second.
        mouse(
            &mut app,
            at(event::MouseEventKind::Down(event::MouseButton::Left), 0, 6),
        );
        mouse(
            &mut app,
            at(event::MouseEventKind::Drag(event::MouseButton::Left), 1, 4),
        );
        assert_eq!(
            mouse(
                &mut app,
                at(event::MouseEventKind::Up(event::MouseButton::Left), 1, 4)
            ),
            None,
            "letting go of the button copies nothing: the selection is what a copy acts on"
        );
        // The end of a selection is exclusive, the way a cursor is: column 4 means up to "seco".
        assert_eq!(
            selected(&app).as_deref(),
            Some("line\nseco"),
            "first line from column 6, then `seco`"
        );
        assert!(app.selection.as_ref().unwrap().finished);
    }

    /// Dragging upwards selects the same text as dragging downwards over the same span.
    #[test]
    fn a_backwards_drag_selects_the_same_span() {
        let mut app = app();
        *app.shown.borrow_mut() = vec!["alpha".into(), "beta".into()];
        app.shown_top.set(0);
        app.pane_at.set((0, 0));
        let at = |kind, row: u16, column: u16| event::MouseEvent {
            kind,
            column,
            row,
            modifiers: event::KeyModifiers::NONE,
        };
        mouse(
            &mut app,
            at(event::MouseEventKind::Down(event::MouseButton::Left), 1, 2),
        );
        mouse(
            &mut app,
            at(event::MouseEventKind::Drag(event::MouseButton::Left), 0, 1),
        );
        mouse(
            &mut app,
            at(event::MouseEventKind::Up(event::MouseButton::Left), 0, 1),
        );
        assert_eq!(selected(&app).as_deref(), Some("lpha\nbe"));
    }

    /// A directory of stand-in clipboard tools, and an app that looks there and nowhere else.
    ///
    /// Under `target/`, not `/tmp`: these are shell scripts, so they have to be written and
    /// executed, and `clipboard::tests` documents the CI run where `/tmp` refused both.
    fn with_tools(app: &mut App, tools: &[(&str, &str)]) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = crate::tui::clipboard::tests_fixture(&format!("menu-{n}"));
        for (name, body) in tools {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n"))
                .unwrap_or_else(|why| panic!("could not write {}: {why}", path.display()));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .unwrap_or_else(|why| panic!("could not chmod {}: {why}", path.display()));
        }
        app.clipboard_path = std::ffi::OsString::from(dir.clone());
        dir
    }

    /// Do something that touches the clipboard, and give the kernel a moment if it says the
    /// stand-in script is busy: a `fork` in a sibling test thread can hold it open for writing
    /// for a few milliseconds. `clipboard::retrying` has the long version.
    fn until_settled(app: &mut App, mut step: impl FnMut(&mut App)) {
        for _ in 0..100 {
            step(app);
            if !last_note(app).contains("Text file busy") {
                return;
            }
            app.blocks.retain(|b| !matches!(b, Block::Note { .. }));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The last thing the interface said, which is where a copy or a failed paste reports itself.
    fn last_note(app: &App) -> String {
        app.blocks
            .iter()
            .rev()
            .find_map(|b| match b {
                Block::Note { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn selected_app() -> App {
        let app = app();
        *app.shown.borrow_mut() = vec!["alpha".into(), "bravo".into()];
        app.shown_top.set(0);
        app.pane_at.set((0, 0));
        app.frame.set((80, 24));
        app
    }

    /// Button 2 opens a menu where the terminal's own would be, and a click on Copy copies the
    /// selection through the first tool that works.
    #[test]
    fn the_right_button_offers_copy_and_paste() {
        let mut app = selected_app();
        let dir = with_tools(
            &mut app,
            &[
                ("wl-copy", "cat > \"$0.copied\""),
                ("wl-paste", "printf 'pasted text'"),
            ],
        );
        let at = |kind, row: u16, column: u16| event::MouseEvent {
            kind,
            column,
            row,
            modifiers: event::KeyModifiers::NONE,
        };

        // Select `lpha` on the first line.
        mouse(
            &mut app,
            at(event::MouseEventKind::Down(event::MouseButton::Left), 0, 1),
        );
        mouse(
            &mut app,
            at(event::MouseEventKind::Drag(event::MouseButton::Left), 0, 5),
        );
        mouse(
            &mut app,
            at(event::MouseEventKind::Up(event::MouseButton::Left), 0, 5),
        );

        // Right-click: the menu opens, Copy is picked because there is something to copy.
        assert_eq!(
            mouse(
                &mut app,
                at(event::MouseEventKind::Down(event::MouseButton::Right), 0, 6)
            ),
            None
        );
        let menu = app.context.as_ref().expect("button 2 opens the menu");
        assert_eq!(menu.pick, 0);
        let (x, y, ..) = menu.rect();

        // Click the second item: Paste. The menu closes and the clipboard comes in.
        let click = mouse(
            &mut app,
            at(
                event::MouseEventKind::Down(event::MouseButton::Left),
                y + 2,
                x + 2,
            ),
        );
        assert_eq!(click, Some(Click::Paste));
        assert!(app.context.is_none(), "a click on an item closes the menu");
        until_settled(&mut app, |app| clicked(app, click.unwrap()));
        assert_eq!(app.input, "pasted text");
        drop(dir);

        // And Copy, through the tool: what it was given is what was selected.
        let mut app = selected_app();
        let dir = with_tools(&mut app, &[("wl-copy", "cat > \"$0.copied\"")]);
        mouse(
            &mut app,
            at(event::MouseEventKind::Down(event::MouseButton::Left), 0, 1),
        );
        mouse(
            &mut app,
            at(event::MouseEventKind::Drag(event::MouseButton::Left), 0, 5),
        );
        mouse(
            &mut app,
            at(event::MouseEventKind::Up(event::MouseButton::Left), 0, 5),
        );
        mouse(
            &mut app,
            at(event::MouseEventKind::Down(event::MouseButton::Right), 0, 6),
        );
        let (x, y, ..) = app.context.as_ref().unwrap().rect();
        let click = mouse(
            &mut app,
            at(
                event::MouseEventKind::Down(event::MouseButton::Left),
                y + 1,
                x + 2,
            ),
        );
        assert_eq!(click, Some(Click::Copy));
        until_settled(&mut app, |app| clicked(app, click.unwrap()));
        assert_eq!(
            std::fs::read_to_string(dir.join("wl-copy.copied")).unwrap(),
            "lpha",
            "the stand-in tool received the selection"
        );
        assert!(
            last_note(&app).contains("wl-clipboard"),
            "{last_note:?}",
            last_note = last_note(&app)
        );
    }

    /// A click that misses every item closes the menu and is spent on closing it.
    #[test]
    fn a_click_outside_the_menu_closes_it_and_does_nothing_else() {
        let mut app = selected_app();
        let at = |kind, row: u16, column: u16| event::MouseEvent {
            kind,
            column,
            row,
            modifiers: event::KeyModifiers::NONE,
        };
        mouse(
            &mut app,
            at(event::MouseEventKind::Down(event::MouseButton::Right), 0, 6),
        );
        assert!(app.context.is_some());
        let sel_before = selected(&app);
        assert_eq!(
            mouse(
                &mut app,
                at(
                    event::MouseEventKind::Down(event::MouseButton::Left),
                    20,
                    70
                )
            ),
            None
        );
        assert!(app.context.is_none());
        assert_eq!(
            selected(&app),
            sel_before,
            "the selection survives the menu"
        );
        // With nothing selected, Copy is offered greyed out and does nothing.
        app.selection = None;
        mouse(
            &mut app,
            at(event::MouseEventKind::Down(event::MouseButton::Right), 0, 6),
        );
        assert_eq!(
            app.context.as_ref().unwrap().pick,
            1,
            "Paste is picked: Copy has no text"
        );
    }

    /// The keys do what the menu does: shift+ctrl+c copies the selection, shift+ctrl+v pastes.
    #[test]
    fn the_clipboard_keys_copy_and_paste() {
        let mut app = selected_app();
        let dir = with_tools(
            &mut app,
            &[
                ("wl-copy", "cat > \"$0.copied\""),
                ("wl-paste", "printf 'from the clipboard'"),
            ],
        );
        mouse(
            &mut app,
            event::MouseEvent {
                kind: event::MouseEventKind::Down(event::MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: event::KeyModifiers::NONE,
            },
        );
        mouse(
            &mut app,
            event::MouseEvent {
                kind: event::MouseEventKind::Drag(event::MouseButton::Left),
                column: 5,
                row: 1,
                modifiers: event::KeyModifiers::NONE,
            },
        );
        let text = selected(&app).expect("a selection");
        assert_eq!(text, "alpha\nbravo");

        let keys = |code, modifiers| KeyEvent::new(code, modifiers);
        assert_eq!(
            act(
                &mut app,
                keys(
                    KeyCode::Char('C'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                )
            ),
            Action::None
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("wl-copy.copied")).unwrap(),
            "alpha\nbravo"
        );

        app.input.clear();
        assert_eq!(
            act(
                &mut app,
                keys(
                    KeyCode::Char('V'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                )
            ),
            Action::None
        );
        assert_eq!(app.input, "from the clipboard");
        drop(dir);

        // Without a selection the copy key says so instead of copying an empty string.
        let mut app = selected_app();
        let _dir = with_tools(&mut app, &[("wl-copy", "cat > /dev/null")]);
        act(
            &mut app,
            keys(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        );
        assert!(
            last_note(&app).contains("nothing selected"),
            "{last_note:?}",
            last_note = last_note(&app)
        );
        // And plain ctrl+c is still "stop the run", not a copy.
        app.input = "half a line".into();
        assert_eq!(
            act(&mut app, keys(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::None
        );
        assert!(app.input.is_empty(), "ctrl+c still kills the line");
    }

    /// No tool and no terminal support is a note, not a panic: the keyboard paste still works.
    #[test]
    fn a_clipboard_that_cannot_be_reached_says_so() {
        let mut app = selected_app();
        let _dir = with_tools(&mut app, &[]);
        act(
            &mut app,
            KeyEvent::new(
                KeyCode::Char('v'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        );
        let note = last_note(&app);
        assert!(note.contains("could not read the clipboard"), "{note}");
        // The route that still works is named: the terminal's own paste is not this program's.
        assert!(note.contains("insert"), "{note}");
    }

    /// The clipboard sequence is an escape sequence, so the encoder has to be exactly right —
    /// a wrong character puts the wrong text on somebody's clipboard.
    #[test]
    fn base64_matches_the_reference_vectors() {
        use crate::tui::clipboard::base64;
        for (input, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            (
                "copied text\nwith a newline",
                "Y29waWVkIHRleHQKd2l0aCBhIG5ld2xpbmU=",
            ),
        ] {
            assert_eq!(base64(input.as_bytes()), want, "for {input:?}");
        }
    }

    #[test]
    fn a_click_is_not_a_scroll() {
        let mut app = app();
        wheel(
            &mut app,
            MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
        );
        assert_eq!(app.scroll, 0);
        assert!(app.follow);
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
}
