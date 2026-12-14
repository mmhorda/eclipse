//! HTTP routes for the local dashboard.

use crate::calls;
use crate::runhub::{Frame, Hub};
use crate::verb::{self, Answer};
use async_trait::async_trait;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Form, Json, Router};
use eclipse_core::cancel::Cancel;
use eclipse_core::commands::{Front, Parsed};
use eclipse_core::contextbar::Reading;
use eclipse_core::md;
use eclipse_core::runtime::{Agent, AgentEvent, RunOptions};
use eclipse_core::session::{CancelRun, FlareJobRow, FlareRunRow};
use eclipse_core::tools::Approver;
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Semaphore};

const INDEX_HTML: &str = include_str!("index.html");

/// `#509`: the Bots pane, written into the page only when `[bots]` declared something.
///
/// A config with no bots renders the sidebar and the main column it rendered before there were
/// bots — the placeholder is replaced with an empty string — so the promise "the Sessions tab is
/// byte-identical for someone with no bots" is kept by the server, not by a CSS rule that would
/// have to be remembered.
const BOTS_PANE: &str = r#"  <section id="botspane" hidden aria-label="bots">
    <header>
      <h2>bots</h2>
      <small id="botsfile"></small>
      <span class="grow"></span>
      <button id="botsrefresh" type="button">refresh</button>
    </header>
    <div id="botsmsg"></div>
    <table id="botstable">
      <thead><tr><th>bot</th><th>lane</th><th>last</th><th>said</th><th></th></tr></thead>
      <tbody id="botsrows"></tbody>
    </table>
    <div id="botsprompt" hidden></div>
  </section>
"#;

/// `#171`: the Flares pane, spliced into the page only when the run ledger holds a run.
///
/// The same promise as [`BOTS_PANE`], and for a sharper reason: a flare run belongs to a session,
/// so a person who has never fanned one out must get the dashboard they had before the feature
/// existed. The placeholder becomes an empty string and the pane, its styles and its sidebar
/// button are simply not in the document.
const FLARES_PANE: &str = r#"  <section id="flarespane" hidden aria-label="flare runs">
    <header>
      <h2>flare runs</h2>
      <small id="flaresfile"></small>
      <span class="grow"></span>
      <button id="flaresrefresh" type="button">refresh</button>
    </header>
    <div id="flaresmsg"></div>
    <table id="flaretable">
      <thead><tr><th>run</th><th>state</th><th>age</th><th>routes</th><th>jobs</th><th>cost</th><th></th></tr></thead>
      <tbody id="flarerows"></tbody>
    </table>
  </section>
"#;

/// `#713`: the background runs, as a pane. Always in the document — unlike the bots and flares
/// panes, the set of tasks changes while the page is open, so the element cannot be written only
/// when the set is non-empty. It is served hidden, and the rows are drawn client-side from
/// `GET /api/tasks` on the event stream's clock.
const TASKS_PANE: &str = r#"  <section id="taskspane" hidden aria-label="background runs">
    <header>
      <h2>background runs</h2>
      <small id="tasksfile"></small>
      <span class="grow"></span>
      <button id="tasksrefresh" type="button">refresh</button>
    </header>
    <div id="tasksmsg"></div>
    <table id="taskstable">
      <thead><tr><th>id</th><th>state</th><th>age</th><th>prompt</th><th>last</th><th></th></tr></thead>
      <tbody id="taskrows"></tbody>
    </table>
  </section>
"#;

/// The `file` kind's cap, decoded (`#1349`): one attachment, and the whole turn's worth.
///
/// A PDF or a deck is small; a short clip is not. Base64 inflates by 4/3, so the body allowance
/// below adds room for these bytes rather than assuming the pictures' share covers them.
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
/// All the `file` attachments in one turn, decoded. Two 8 MiB PDFs, or one 16 MiB clip.
pub const MAX_TURN_FILE_BYTES: usize = 16 * 1024 * 1024;

/// The most one chat message may weigh. A paste over this is refused by name rather than by
/// axum's own 413, which says nothing a person can act on.
///
/// Derived from the attachment rules, because the two used to disagree: the cap was 4 MiB while
/// `MAX_ATTACHMENTS × MAX_PICTURE_BYTES` promised 8 × 2 MiB, and base64 inflates a picture by 4/3.
/// **Two** 2 MiB pictures are 5.6 MB of data URL, so they were refused with the advice "write it
/// to a file and send the path" — advice no one can follow with a picture. The text allowance is
/// `MAX_ATTACHED_CHARS` on top of the pictures' own room, and the `file` allowance on top of both.
pub const CHAT_BODY_LIMIT: usize = MAX_ATTACHMENTS
    * (eclipse_core::message::MAX_PICTURE_BYTES / 3 * 4 + 1024)
    + MAX_TURN_FILE_BYTES / 3 * 4
    + MAX_ATTACHED_CHARS;

/// The logo's geometry, as committed. Its colours are *not* the ones served: `mark_svg` replaces
/// them with the palette, so the brand is written down in one place (`eclipse_core::palette`) and
/// the file keeps the radii, the filters and the layering that make it an eclipse.
///
/// Both assets are reached through `static/`, which holds symlinks to the single copies at the
/// repository root. `cargo package` only ships files *inside* the crate directory, so the old
/// `../../../assets/...` paths compiled in the workspace and then failed the publish of `eclipse-web`
/// itself: the tarball carried no assets, and verification died on `couldn't read` before upload
/// ('#'241). Symlinks are dereferenced into the tarball, so the packed copies stay byte-identical to
/// the root ones — the same rule `LICENSE` follows.
const MARK_SVG: &str = include_str!("../static/eclipse-mark.svg");

/// The multi-size icon, byte for byte — the geometry of the same mark, already rasterised.
const FAVICON_ICO: &[u8] = include_bytes!("../static/eclipse.ico");

/// `#813`: the terminal pane's renderer, vendored under `static/terminal/` and compiled in like
/// every other asset — `VENDORED.md` beside them records the versions and the three hashes, and
/// they are upstream releases rather than this project's code. Served without a login for the
/// same reason the mark is: the page asks for them with `defer`, so the request can arrive
/// before a cookie exists, and a 401 there is a blank pane with no clue in it.
const XTERM_JS: &str = include_str!("../static/terminal/xterm.js");
const XTERM_CSS: &str = include_str!("../static/terminal/xterm.css");
const ADDON_FIT_JS: &str = include_str!("../static/terminal/addon-fit.js");

/// The paths those three are served under. One list, because two rules read it: they are public
/// (see [`public_path`]) and they are the only responses in this process allowed to be cached
/// (see [`guard_local_origin`]).
const TERMINAL_ASSETS: [&str; 3] = [
    "/static/terminal/xterm.js",
    "/static/terminal/xterm.css",
    "/static/terminal/addon-fit.js",
];

/// `GET /logo.svg`: the mark in this build's colours.
///
/// The source SVG names its own four colours (`#FF8A2B` halo, `#FFB45E` bloom, `#FFF7E8` ring,
/// `#05060D` disc). Serving it verbatim would make the dashboard a second definition of the brand —
/// the terminal draws the same mark from `palette::ACCENT`, and the two would drift the first time
/// either moved. So the geometry is the file's and the colours are the table's: each literal is
/// substituted below, and a test asserts the served bytes carry the palette's numbers.
fn mark_svg() -> String {
    use eclipse_core::palette as p;
    let hex = |c: (u8, u8, u8)| format!("#{:02X}{:02X}{:02X}", c.0, c.1, c.2);
    MARK_SVG
        // The halo and the bloom are the accent, at two opacities.
        .replace("#FF8A2B", &hex(p::ACCENT))
        .replace("#FFB45E", &hex(p::ACCENT))
        // The ring is the wordmark's hot end; the disc is the page's own background.
        .replace("#FFF7E8", &hex(p::WORDMARK_TOP))
        .replace("#05060D", &hex(p::BG))
}
const LOGIN_HTML: &str = include_str!("login.html");

const SESSION_COOKIE: &str = "eclipse_session";

/// How many logins are remembered at once; the oldest is dropped to make room. The default
/// login lifetime lives in `eclipse_core::config` so the server and the docs cannot drift.
const MAX_LOGINS: usize = 32;

/// Agent runs allowed in flight at once; further chat requests get HTTP 429. One semaphore for
/// every route that can start a run: the dashboard and the gateway must not each believe they
/// are the only caller.
pub const MAX_CONCURRENT_CHATS: usize = 4;

/// `#825`: wait up to the configured ceiling, or as long as it takes when there is none.
///
/// The dashboard's card and its question card both select on this, so "no ceiling" is one spelling
/// rather than a large number pretending to be forever.
async fn bounded(limit: Option<Duration>) {
    match limit {
        Some(limit) => tokio::time::sleep(limit).await,
        None => std::future::pending().await,
    }
}

/// What the person clicked (`#1607`). The middle answer is the one that makes a run usable:
/// twelve edits to one file are one decision, not twelve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Approval {
    Once,
    /// `Allow <tool> for this run`: this call, and every later call of that tool in this run.
    ForRun,
    Deny,
}

struct Pending {
    run: u64,
    decide: oneshot::Sender<Approval>,
}

/// Approval requests waiting for a click. Each belongs to one agent run and is removed
/// when it is answered, times out, or its run ends, so nothing outlives the run.
///
/// `allowed` is the standing yes from a `ForRun` answer, keyed by run (`#1607`): it is the run's
/// memory and dies with it, and it is never written anywhere a later run could read.
#[derive(Default)]
struct Approvals {
    pending: Mutex<HashMap<String, Pending>>,
    allowed: Mutex<HashMap<u64, HashSet<String>>>,
    next_run: AtomicU64,
}

impl Approvals {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Deliver a decision. `false` if the id is unknown, already answered or expired.
    fn resolve(&self, id: &str, answer: Approval) -> bool {
        match self.lock().remove(id) {
            Some(p) => {
                let _ = p.decide.send(answer);
                true
            }
            None => false,
        }
    }

    /// Record `tool` as allowed for the rest of `run`.
    fn allow(&self, run: u64, tool: &str) {
        self.allowed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(run)
            .or_default()
            .insert(tool.to_string());
    }

    fn allows(&self, run: u64, tool: &str) -> bool {
        self.allowed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&run)
            .is_some_and(|set| set.contains(tool))
    }

    /// The run is over: what it was allowed to run unasked goes with it.
    fn forget_run(&self, run: u64) {
        self.allowed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&run);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

/// `#714`: a question waiting for words, and the run it belongs to.
struct WaitingQuestion {
    run: u64,
    reply: oneshot::Sender<eclipse_core::question::Answer>,
}

/// `#1612`, `#1613`: mint and spend the token behind a maintenance confirm card.
///
/// A token is minted when the verb is typed and spent by the press, never by the typed line — which
/// is what makes "answer first, act second" a structural fact on this front rather than a habit:
/// `verb::serve` has no way to queue anything, and the only caller that can is the route below.
impl AppState {
    /// Mint a card's token, or `None` when the source of randomness fails — in which case no card is
    /// drawn at all, because a button nobody can authorise is worse than a refusal.
    pub(crate) fn ask_maintenance(&self, verb: &str) -> Option<String> {
        let token = eclipse_core::token::random_hex(16).ok()?;
        self.maintenance
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token.clone(), verb.to_string());
        Some(token)
    }

    /// Spend it. `None` for a token that was never minted, already spent, or minted by a process
    /// that has since restarted — the page says the card is no longer live, and nothing is done.
    pub(crate) fn take_maintenance(&self, token: &str) -> Option<String> {
        self.maintenance
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token)
    }
}

/// Questions waiting for an answer (`#714`).
///
/// The same bookkeeping as [`Approvals`], and for the same reason: one entry per open card, removed
/// when it is answered, when it lapses or when its run ends. It is a second map rather than a
/// variant in the first because the answer is not a bool — collapsing them would put a `true` where
/// a label belongs.
#[derive(Default)]
struct Questions {
    pending: Mutex<HashMap<String, WaitingQuestion>>,
}

impl Questions {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, WaitingQuestion>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Deliver an answer. `false` if the id is unknown, already answered or expired.
    fn resolve(&self, id: &str, answer: eclipse_core::question::Answer) -> bool {
        match self.lock().remove(id) {
            Some(p) => {
                let _ = p.reply.send(answer);
                true
            }
            None => false,
        }
    }
}

/// Drops every approval still pending for a run, and the run's cancel handle, when the
/// run's task ends.
struct RunScope {
    state: Shared,
    run: u64,
    token: String,
}

/// One live dashboard run: the session it belongs to, the flag that ends it, and the queue a
/// message typed into the composer joins while it works (`#646`).
struct LiveRun {
    session: String,
    cancel: Cancel,
    steer: eclipse_core::steer::Steer,
}

/// `#775`: a `/loop` or `/goal` tick runs a real turn with no browser attached, so nothing
/// registered its `Cancel` — `/stop` answered "nothing is running" while a model turn was running
/// on that session, and a tick could only be interrupted by exiting the process.
///
/// The row is the same `LiveRun` a chat inserts, under a token the page never sees, and it is
/// removed when the tick ends exactly as `RunScope` removes a chat run's.
pub(crate) struct TickedRun {
    state: Shared,
    token: String,
}

impl TickedRun {
    /// Register the tick's cancel and steer queue for `session`, for as long as the guard lives.
    pub(crate) fn register(state: &Shared, session: &str) -> (Self, Cancel) {
        let cancel = Cancel::new();
        let steer = eclipse_core::steer::Steer::new();
        // One id per tick, from the same counter the chat routes take theirs from: two ticks of
        // one session overlap only when they are on different sessions, but the row is keyed by id
        // and a repeated key would replace a live handle.
        let serial = state.approvals.next_run.fetch_add(1, Ordering::Relaxed);
        let token = format!("tick-{serial}");
        state
            .cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                token.clone(),
                LiveRun {
                    session: session.to_string(),
                    cancel: cancel.clone(),
                    steer,
                },
            );
        (
            Self {
                state: state.clone(),
                token,
            },
            cancel,
        )
    }
}

impl Drop for TickedRun {
    fn drop(&mut self) {
        self.state
            .cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.token);
    }
}

/// `#868`: a run started outside this crate — a Telegram turn — registered under the same
/// `LiveRun` row a chat and a tick use, so `/stop` and `POST /api/runs/:id/cancel` can reach it
/// instead of answering "nothing is running" while it spends tokens.
///
/// Held for the run's lifetime; dropping it removes the row, exactly as `TickedRun` does.
pub struct ForeignRun(TickedRun);

impl ForeignRun {
    /// Register `session`'s run and hand back its `Cancel`.
    pub fn register(state: &Shared, session: &str) -> (Self, Cancel) {
        let (inner, cancel) = TickedRun::register(state, session);
        (Self(inner), cancel)
    }
}

impl Drop for ForeignRun {
    fn drop(&mut self) {
        // The row leaves the map when the inner `TickedRun` drops; naming it here is what makes
        // this type a guard rather than a wrapper the compiler calls dead.
        std::hint::black_box(&self.0);
    }
}

impl Drop for RunScope {
    fn drop(&mut self) {
        self.state.approvals.lock().retain(|_, p| p.run != self.run);
        // `#1607`: what this run was allowed to do unasked is the run's, and the run is over.
        self.state.approvals.forget_run(self.run);
        // A question whose run has ended is not answerable: its card goes, and nobody is told
        // anything — the run is over, which the page has already drawn.
        self.state.questions.lock().retain(|_, q| q.run != self.run);
        self.state
            .cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.token);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Approved,
    /// `#1607`: allowed for this run, so the rest of the run does not ask about this tool again.
    ApprovedForRun,
    Denied,
    TimedOut,
    Cancelled,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Approved => "approved",
            Verdict::ApprovedForRun => "allow_run",
            Verdict::Denied => "denied",
            Verdict::TimedOut => "timeout",
            Verdict::Cancelled => "cancelled",
        }
    }
}

/// Asks the browser: emits an `approval_request` SSE event and waits for the decision
/// POSTed to `/api/approvals/:id`. Anything but an explicit approval declines the tool.
struct WebApprover {
    state: Shared,
    run: u64,
    events: mpsc::UnboundedSender<Out>,
}

#[async_trait]
impl Approver for WebApprover {
    async fn decide(
        &self,
        call: &eclipse_core::approvals::Pending,
    ) -> eclipse_core::approvals::Decision {
        self.answer(call).await.decision
    }

    /// The card's answer, and whose it is (`#825`): a lapse is the timer's, not the person's.
    async fn answer(
        &self,
        call: &eclipse_core::approvals::Pending,
    ) -> eclipse_core::approvals::Answered {
        use eclipse_core::approvals::{Answered, Decider, Decision};
        let (tool, summary) = (call.tool.as_str(), call.summary.as_str());
        let Ok(id) = eclipse_core::token::random_hex(16) else {
            return Answered {
                decision: Decision::Defer,
                by: Decider::User,
            };
        };
        // `#285`: `/yolo` is on, so this call runs and nobody is asked. Counted, because "approvals
        // are off" is a claim about a run that has already done things — the page shows the number.
        if self.state.yolo.on() {
            self.state
                .unasked
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Answered {
                decision: Decision::Allow,
                by: Decider::Policy,
            };
        }
        // `#1607`: the person answered "allow this tool for the run" earlier in this same run.
        // They are not asked again, and nothing is counted as unasked: this is a person's yes.
        if self.state.approvals.allows(self.run, tool) {
            return Answered {
                decision: Decision::Allow,
                by: Decider::User,
            };
        }
        let (decide, answer) = oneshot::channel();
        // Registered before the event goes out so the answer can never beat it.
        self.state.approvals.lock().insert(
            id.clone(),
            Pending {
                run: self.run,
                decide,
            },
        );
        let request = Out::ApprovalRequest {
            id: id.clone(),
            tool: tool.to_string(),
            summary: summary.to_string(),
            timeout_secs: self
                .state
                .approval_timeout()
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        let verdict = if self.events.send(request).is_err() {
            Verdict::Cancelled
        } else {
            tokio::select! {
                r = answer => match r {
                    Ok(Approval::Once) => Verdict::Approved,
                    Ok(Approval::ForRun) => Verdict::ApprovedForRun,
                    Ok(Approval::Deny) => Verdict::Denied,
                    Err(_) => Verdict::Cancelled,
                },
                _ = bounded(self.state.approval_timeout()) => Verdict::TimedOut,
                // The browser went away; nobody is left to answer.
                _ = self.events.closed() => Verdict::Cancelled,
            }
        };
        self.state.approvals.lock().remove(&id);
        let _ = self.events.send(Out::ApprovalResolved { id, verdict });
        match verdict {
            Verdict::Approved => Answered {
                decision: Decision::Allow,
                by: Decider::User,
            },
            // `#1607`: the standing yes is recorded before the answer goes back, so the very next
            // call of this tool already finds it.
            Verdict::ApprovedForRun => {
                self.state.approvals.allow(self.run, tool);
                Answered {
                    decision: Decision::Allow,
                    by: Decider::User,
                }
            }
            // A prompt somebody had in front of them and let lapse is a "no" — fail-closed, and
            // the model reads it as one. The browser going away is different: nobody saw the
            // question, so the call stays on record and the panel shows it waiting when someone
            // returns. `#825`: the lapse is the timer's refusal, and the sentence says so rather
            // than telling the model the person declined.
            Verdict::TimedOut => Answered::timed_out(),
            Verdict::Cancelled => Answered {
                decision: Decision::Defer,
                by: Decider::User,
            },
            Verdict::Denied => Answered {
                decision: Decision::Deny("declined in the panel".to_string()),
                by: Decider::User,
            },
        }
    }

    /// `#1607`: the standing yes from `Allow <tool> for this run`, asked above the judge so a
    /// person's answer is not overruled by a ruling on the next call.
    fn allowed(&self, tool: &str) -> bool {
        self.state.approvals.allows(self.run, tool)
    }

    /// `#714`: the question, as a card above the composer.
    ///
    /// The answer is words, so the card carries a button per option, a line to type into and a
    /// decline — and the POST carries the label, never a boolean.
    ///
    /// `#1223`: a card that lapses is a **decline**, the same as an approval that lapses. It used
    /// to be [`Answer::Deferred`], on the argument that a question nobody answered has no answer —
    /// true, but a deferral parks the run in `AwaitingApproval`, and the page has no route to a run
    /// that has already paused, so the person was left with a CLI command they may not be able to
    /// run. The decline sentence already tells the model to proceed on a stated assumption and name
    /// it, which is the honest end to a question nobody answered. A deferral stays for the case it
    /// was written for: the browser went away, so nobody saw the card at all.
    async fn ask(&self, asked: &eclipse_core::question::Asked) -> eclipse_core::question::Answer {
        use eclipse_core::question::Answer;
        let Ok(id) = eclipse_core::token::random_hex(16) else {
            return Answer::Deferred;
        };
        let (reply, answer) = oneshot::channel();
        self.state.questions.lock().insert(
            id.clone(),
            WaitingQuestion {
                run: self.run,
                reply,
            },
        );
        let request = Out::QuestionRequest {
            id: id.clone(),
            question: asked.question.clone(),
            options: asked.options.clone(),
            multi: asked.multi,
            timeout_secs: self
                .state
                .approval_timeout()
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        let timeout = self.state.approval_timeout();
        let outcome = if self.events.send(request).is_err() {
            Some(Answer::Deferred)
        } else {
            tokio::select! {
                r = answer => Some(r.unwrap_or(Answer::Deferred)),
                // `#1223`: a question nobody answered before the fuse is a refusal, not a
                // deferral — the arm used to be `None`, which fell through to `Deferred` and left
                // the run paused with no route that could answer it.
                _ = bounded(timeout) => Some(Answer::Declined(match timeout {
                    Some(limit) if limit.as_secs() > 0 => {
                        format!("no answer within {}s", limit.as_secs())
                    }
                    _ => "no answer before the deadline".to_string(),
                })),
                // The browser went away; nobody is left to answer, and the run stops waiting.
                _ = self.events.closed() => Some(Answer::Deferred),
            }
        };
        self.state.questions.lock().remove(&id);
        let _ = self.events.send(Out::QuestionResolved { id });
        outcome.unwrap_or(Answer::Deferred)
    }
}

/// One logged-in browser. The cookie carries a random id minted at login, never the
/// token itself; ids live in memory only, so a restart logs everyone out.
struct Session {
    expires: Instant,
    /// Minted with the session id, written into the page as a meta tag, and echoed in
    /// `X-Eclipse-CSRF` on every request that changes something. It is the second lock: a browser
    /// that reports an opaque origin — `Origin: null`, which an embedded pane, a sandboxed frame,
    /// a `file://` page or a header-rewriting extension all produce — still has to prove it read
    /// this page, and a page on another site cannot read it. Without this, the origin check was
    /// the only thing standing between a session cookie and a cross-site post.
    csrf: String,
}

struct Logins {
    sessions: Mutex<HashMap<String, Session>>,
    /// How long a login lasts. Carried here rather than read from the constant at each use,
    /// so `[web] session_ttl_hours` is one decision made once.
    ttl: Duration,
}

impl Logins {
    fn new(ttl: Duration) -> Self {
        Self {
            sessions: Mutex::default(),
            ttl,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts a session, returning `(id, csrf)`: the id goes in the cookie, the csrf into the page.
    fn create(&self) -> Option<(String, String)> {
        let id = eclipse_core::token::random_hex(32).ok()?;
        let csrf = eclipse_core::token::random_hex(32).ok()?;
        let now = Instant::now();
        let mut map = self.lock();
        map.retain(|_, s| s.expires > now);
        while map.len() >= MAX_LOGINS {
            let oldest = map
                .iter()
                .min_by_key(|(_, s)| s.expires)
                .map(|(k, _)| k.clone())?;
            map.remove(&oldest);
        }
        map.insert(
            id.clone(),
            Session {
                expires: now + self.ttl,
                csrf: csrf.clone(),
            },
        );
        Some((id, csrf))
    }

    fn is_valid(&self, id: &str) -> bool {
        let mut map = self.lock();
        match map.get(id) {
            Some(s) if s.expires > Instant::now() => true,
            Some(_) => {
                map.remove(id);
                false
            }
            None => false,
        }
    }

    /// The session's CSRF token, if the session is still alive.
    fn csrf_for(&self, id: &str) -> Option<String> {
        let now = Instant::now();
        self.lock()
            .get(id)
            .filter(|s| s.expires > now)
            .map(|s| s.csrf.clone())
    }

    /// Whether `presented` is this session's token. Compared in constant time: a token that
    /// arrives by guess should not be narrowed by how long the comparison took.
    fn csrf_ok(&self, id: &str, presented: &str) -> bool {
        self.csrf_for(id)
            .is_some_and(|want| eclipse_core::token::constant_time_eq(presented, &want))
    }

    fn remove(&self, id: &str) {
        self.lock().remove(id);
    }
}

/// `#813`: the one terminal this process serves.
///
/// One process, one shell. A second tab is refused rather than typing into the first tab's shell,
/// which is corruption nobody can see: two prompts interleaved in one pty look exactly like one
/// shell that has gone mad. The slot is the lock that makes "one" true, and it sits beside the
/// config that turned the pane on so the two cannot disagree.
pub struct TerminalSlot {
    /// `[web] terminal`. False means no toggle in the header and `4404` on the socket.
    pub enabled: bool,
    /// The workspace root: the shell's `cwd`, the same directory the agent writes into. Empty on a
    /// slot built without a config, which is every unit test of this module.
    pub workspace: std::path::PathBuf,
    /// The shell that is running, if one is. A `u32` because a pid outliving the socket is what the
    /// close path has to kill. `Some(0)` is a claim whose pty has not been spawned yet, so a second
    /// connection cannot slip through the gate while the first is still being made.
    held: Mutex<Option<u32>>,
}

impl TerminalSlot {
    /// A terminal that is off and owns nothing: every `AppState` built without a config, and a
    /// process whose file says `terminal = false`.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            workspace: std::path::PathBuf::new(),
            held: Mutex::new(None),
        }
    }

    /// The slot a config asks for: `[web] terminal`, and the workspace the shell starts in.
    pub fn new(enabled: bool, workspace: std::path::PathBuf) -> Self {
        Self {
            enabled,
            workspace,
            held: Mutex::new(None),
        }
    }

    /// Take the terminal. `false` when a connection already holds it — the gate that makes "one
    /// shell" a fact rather than a hope.
    pub fn claim(&self) -> bool {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_some() {
            return false;
        }
        *held = Some(0);
        true
    }

    /// Record the pid the claim became. Only while the claim is live, so a release followed by a
    /// late spawn cannot take the slot back.
    pub fn set_pid(&self, pid: u32) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_some() {
            *held = Some(pid);
        }
    }

    /// The running shell's pid, or `None` when nothing is running or the spawn has not landed yet.
    pub fn pid(&self) -> Option<u32> {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|pid| *pid != 0)
    }

    /// Whether a connection holds the terminal, spawn or no spawn.
    pub fn claimed(&self) -> bool {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Give it back. Idempotent, because the close path and the refusal path can both reach it.
    pub fn release(&self) {
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The directory the shell starts in. A slot built without a config has no workspace, and a
    /// shell with an empty `cwd` cannot start, so that case falls back to this process's own
    /// directory rather than failing in a way nobody could read.
    pub fn cwd(&self) -> std::path::PathBuf {
        if self.workspace.as_os_str().is_empty() {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        } else {
            self.workspace.clone()
        }
    }
}

/// The live runtime served by this dashboard, held behind one [`RwLock`] so a config write
/// (`POST /api/settings` for a `NextRun` key, or any `/api/routes*` write) can rebuild the agent,
/// the bots, the displayed model name and the config error atomically.
///
/// A write to a `NextRun` key rebuilds this runtime, so the words "the next run uses it" mean the
/// next message, not the next process. Accessors clone the `Arc` (or `String`) out and drop the
/// read guard immediately — never across an `.await` — so an in-flight turn keeps the
/// `Arc<Agent>` it started on while the next message picks up the rebuilt one.
pub struct Runtime {
    pub agent: Option<Arc<Agent>>,
    pub bots: Arc<crate::bots::Bots>,
    pub model: String,
    pub error: Option<String>,
    /// `#825`: how long an approval or question card waits for a person, from the live agent.
    approval_timeout: Option<Duration>,
}

pub struct AppState {
    /// Live runtime swapped atomically on a `NextRun` settings write or `/api/routes*` write.
    /// Every dashboard handler reads through [`Self::agent`], [`Self::bots`], [`Self::model`] and
    /// [`Self::config_error`] rather than the startup-snapshot fields below.
    runtime: RwLock<Runtime>,
    pub store: eclipse_core::session::SessionStore,
    chat_slots: Arc<Semaphore>,
    approvals: Approvals,
    /// `#714`: the questions a run is stopped on.
    questions: Questions,
    /// `#1612`, `#1613`: the confirm cards `/restart` and `/upgrade` draw, by token. Same
    /// bookkeeping as [`Questions`] — one entry per card, spent by the press and by nothing else —
    /// and a map of its own because the value is a verb, not a bool or a label.
    maintenance: Mutex<HashMap<String, String>>,
    /// Running chats by run id, so `POST /api/runs/:id/cancel` (or a closed browser
    /// connection) can stop one. Removed when the run ends. Each entry carries the session it is
    /// running for, because `/stop` is typed into a transcript and names no run id (`#645`).
    cancels: Mutex<HashMap<String, LiveRun>>,
    /// `#1601`: each run's frames, by run id, for a page that reloaded and came back for the rest.
    ///
    /// Not the same map as `cancels`, because the two end at different moments: a run stops being
    /// stoppable when its task ends, but the last frames — a `done`, the memory write that reports
    /// after it (`#1344`, `#1485`) — are still arriving through a sender the run handed on. This
    /// row lives exactly as long as the frames can, and the writer removes it when its channel
    /// closes.
    hubs: Mutex<HashMap<String, Arc<Hub>>>,
    /// `#285`: `/yolo` for this dashboard process. One server, many tabs — so the switch is the
    /// server's, read per run when the approver decides, and every tab sees the same state after a
    /// reload. That is the opposite of the terminal's rule, and the reason is in the sentence the
    /// module already wrote down: a mode nobody can see must not be reachable. Here the page *can*
    /// show it (the stats row), so it can survive a reload — a mode that vanished on F5 would be
    /// exactly the invisible one.
    pub yolo: eclipse_core::yolo::Yolo,
    /// Tool calls this dashboard has run without a card, since the process started. The honest
    /// minimum the issue asked for: an approval-off state has to say how much has already gone by.
    pub unasked: std::sync::atomic::AtomicUsize,
    auth_token: String,
    /// What a *human* sign-in is checked against: a username and a password hash from `.env`, or
    /// — on an install that predates the password form — the shared token. The token above stays
    /// whatever this says: `/v1`'s `Authorization: Bearer` is a machine credential and the
    /// dashboard's human door does not replace it.
    auth: eclipse_core::auth::Credentials,
    /// How long a login lasts. The cookie's max-age and the server-side expiry must agree,
    /// or the browser holds a cookie the server has already forgotten.
    login_ttl: Duration,
    logins: Logins,
    /// Wrong tokens get slower. See [`LoginThrottle`].
    throttle: LoginThrottle,
    /// The config file this process was started with, and the profile overlay in force. The
    /// settings endpoints read and write that file rather than a copy in memory: what the next
    /// run loads is the file, so what a page shows has to be the file too.
    pub config_path: Option<std::path::PathBuf>,
    pub profile: Option<String>,
    /// Whether `config_path` came from `--config` rather than from `$ECLIPSE_CONFIG`. It decides
    /// one thing: an explicit file is the file a write lands in, exactly as `config set` treats it
    /// (`config::write_target`). A path the process merely defaulted to is not explicit, so a
    /// served profile's overlay is where its writes go (`#571`).
    pub config_explicit: bool,
    /// Where `profiles/` lives — `[`eclipse_core::config::home_root`], the directory the config
    /// layout hangs off. The served profile's overlay is under it, and so is the file a dashboard
    /// write lands in (`#571`). `None` when this process has no home, and then there is nowhere to
    /// write but the file it was started with.
    pub profiles_root: Option<std::path::PathBuf>,
    /// The install root whose cron state is probed by /healthz. `None` in unit tests.
    pub cron_root: Option<std::path::PathBuf>,
    /// `#713`: the state directory the background registry reads (`~/.eclipse/state`). `None` on a
    /// dashboard built without one, where `/api/tasks` answers an empty list rather than an error:
    /// "this process cannot see the registry" is not a fact a page needs to draw.
    pub task_root: Option<std::path::PathBuf>,
    /// One writer at a time to `config_path` (`#399`). A setting is a read-edit-write over the
    /// whole file, so two overlapping writes both read the old text and the later one silently
    /// drops the earlier one — the value the user saw confirmed is simply gone. Held inside the
    /// blocking closure, never across an await.
    pub config_writes: Arc<std::sync::Mutex<()>>,
    /// One cron-file writer at a time, on the same principle as `config_writes` (`#852`).
    pub cron_writes: Arc<std::sync::Mutex<()>>,
    /// Last model-reachability probe, cached so /healthz is not a slow request every hit.
    /// `(when, reachable)`; `None` when no probe has run yet.
    pub model_probe: Arc<std::sync::Mutex<Option<(std::time::Instant, bool)>>>,
    /// Sessions with a `/loop` tick in flight in this process (`#173`). The file says a loop is
    /// due; this says one of this gateway's own ticks has already picked it up, so a second sweep
    /// does not start the same turn twice.
    ticking: Mutex<std::collections::HashSet<String>>,
    /// Where the update badge is read from, when this process has an install to report on.
    /// `None` in unit tests and in a checkout with no marker: the page then shows nothing rather
    /// than inventing a version. A read, never a check — the gateway's schedule owns the network.
    pub update: Option<eclipse_core::update::Watch>,
    /// `#813`: the terminal the header's `>_` button opens, and the lock that says only one tab
    /// may hold it.
    pub terminal: TerminalSlot,
    /// `#1324`: what this process is — pid, start, uptime, what systemd said about restarts — and
    /// the address it bound. Filled by `startup::prepare`; a test builds the default and never
    /// reads it, which is a gateway that says nothing rather than a gateway that lies.
    pub life: crate::status::Shared,
    /// `#1324`: the lanes this process started, each recording its own health where it runs. Empty
    /// on a dashboard with no adapter, which the page draws as "no lanes" rather than as silence.
    pub lanes: Arc<crate::status::Lanes>,
    /// `#1611`: the checkpoint store the run's own snapshots land in, so a `write_file` row can be
    /// drawn as the diff it really was. `None` when the config has the net off, in which case a
    /// write draws its preview and claims no diff — the store is the only thing that can say
    /// whether a file existed before the call.
    pub checkpoints: Option<Arc<eclipse_core::checkpoints::Checkpoints>>,
}

impl AppState {
    pub fn new(
        agent: Option<Arc<Agent>>,
        store: eclipse_core::session::SessionStore,
        model: String,
        config_error: Option<String>,
        auth_token: String,
        login_ttl: Duration,
    ) -> Self {
        // `#825`: read before the agent moves into the struct, so the card's ceiling is the one the
        // process runs on rather than a constant the dashboard keeps for itself.
        let approval_timeout = agent.as_ref().and_then(|a| a.approval_timeout());
        // `#1611`: the same store the run's own snapshots are written into. Read off the agent's
        // registry so the two cannot be different stores, and `None` when the net is off.
        let checkpoints = agent
            .as_ref()
            .and_then(|agent| agent.tools().checkpoints().cloned());
        let runtime = RwLock::new(Runtime {
            agent: agent.clone(),
            bots: Arc::new(crate::bots::Bots::empty()),
            model: model.clone(),
            error: config_error.clone(),
            approval_timeout,
        });
        Self {
            runtime,
            store,
            chat_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CHATS)),
            approvals: Approvals::default(),
            questions: Questions::default(),
            maintenance: Mutex::default(),
            cancels: Mutex::default(),
            hubs: Mutex::default(),
            // The dashboard decides its policy per call through `WebApprover`, so it starts at
            // "ask": nothing in the config can have turned approvals off behind this switch.
            yolo: eclipse_core::yolo::Yolo::new(false),
            unasked: std::sync::atomic::AtomicUsize::new(0),
            auth_token,
            // Token mode unless the caller says otherwise, so an install with no password set
            // behaves exactly as it did before there was a form with two fields.
            auth: eclipse_core::auth::Credentials::Token,
            login_ttl,
            logins: Logins::new(login_ttl),
            throttle: LoginThrottle::default(),
            config_path: None,
            profile: None,
            config_explicit: false,
            profiles_root: None,
            cron_root: None,
            task_root: None,
            config_writes: Arc::new(std::sync::Mutex::new(())),
            cron_writes: Arc::new(std::sync::Mutex::new(())),
            model_probe: Arc::new(std::sync::Mutex::default()),
            ticking: Mutex::default(),
            update: None,
            terminal: TerminalSlot::disabled(),
            // `#1324`: `new()` is the process's own birth certificate; `prepare` fills the address
            // and the restart count once it has them, and a unit test's default is a dashboard that
            // reports uptime and nothing else — which is true of a test.
            life: Arc::new(crate::status::Life::now()),
            lanes: Arc::new(crate::status::Lanes::default()),
            checkpoints,
        }
    }

    /// `#1324`: what this process is, for `/api/status`.
    pub fn life(&self) -> crate::status::Shared {
        Arc::clone(&self.life)
    }

    /// `#1324`: the lanes this process started. The gateway registers each one as it spawns it,
    /// and the page reads the same map — no probe, no second copy of the truth.
    pub fn lanes(&self) -> Arc<crate::status::Lanes> {
        Arc::clone(&self.lanes)
    }

    /// `#509`: the bots the config declared, with one agent each built from their declaration.
    ///
    /// A bot whose agent could not be built keeps the reason rather than failing startup: a broken
    /// bot must not be able to lock the person out of their own dashboard.
    pub fn with_bots(
        self,
        cfg: &eclipse_core::config::Config,
        env: eclipse_core::config::EnvFn,
    ) -> Self {
        // `#1325`: one registry for the process. Every bot agent is handed the registry the human's
        // agent built, so it reaches those `[[mcp]]` servers instead of starting a second fleet of
        // them — which is what a gateway with one declared bot used to run, twice.
        let bots = match self.agent() {
            Some(agent) => crate::bots::Bots::build(cfg, env, Some(agent.plugins())),
            None => crate::bots::Bots::build(cfg, env, None),
        };
        self.set_bots(bots);
        self
    }

    /// Replace the bots the dashboard runs on — the second half of [`Self::with_bots`], and what a
    /// live reload calls once the config has been rebuilt.
    pub fn set_bots(&self, bots: crate::bots::Bots) {
        let mut rt = self.runtime.write().unwrap_or_else(|e| e.into_inner());
        rt.bots = Arc::new(bots);
    }

    /// Register one bot the config does not declare.
    ///
    /// A test that wants a bot on a hand-built state has no config text to load, so it needs a door
    /// that reaches the live registry: a field it could write itself would be a second copy that
    /// the send path never reads.
    pub fn register_bot(
        &self,
        name: impl Into<String>,
        config: eclipse_core::config::BotConfig,
        agent: crate::bots::BotAgent,
    ) {
        let mut bots = (*self.bots()).clone();
        bots.insert(name, config, agent);
        self.set_bots(bots);
    }

    /// The live agent behind the runtime lock. Clones the `Arc` out and drops the read guard
    /// immediately so no lock is ever held across an `.await`.
    pub fn agent(&self) -> Option<Arc<Agent>> {
        self.runtime
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .agent
            .clone()
    }

    /// The live bots behind the runtime lock. Clones the `Arc` out and drops the read guard
    /// immediately so no lock is ever held across an `.await`.
    pub fn bots(&self) -> Arc<crate::bots::Bots> {
        self.runtime
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .bots
            .clone()
    }

    /// The configured model name behind the runtime lock.
    pub fn model(&self) -> String {
        self.runtime
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .model
            .clone()
    }

    /// The live config error behind the runtime lock, if any.
    pub fn config_error(&self) -> Option<String> {
        self.runtime
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .error
            .clone()
    }

    fn approval_timeout(&self) -> Option<Duration> {
        self.runtime
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .approval_timeout
    }

    /// `#813`: the terminal this process would serve, from `[web] terminal` and the workspace
    /// root the agent already writes into.
    ///
    /// Read once, at startup, like every other `[web]` key: the setting says a mode is on, so the
    /// process that was started with it is the one that serves it. Flipping it is a restart, which
    /// is what the settings page tells the reader.
    pub fn with_terminal(
        mut self,
        cfg: &eclipse_core::config::Config,
        env: eclipse_core::config::EnvFn,
    ) -> Self {
        self.terminal = TerminalSlot::new(cfg.web.terminal, cfg.workspace_root(env));
        self
    }

    /// Claim a session's loop tick for this process. `false` when another sweep already has it.
    pub fn claim_tick(&self, session: &str) -> bool {
        self.ticking
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.to_string())
    }

    /// Release the claim. Called from the tick's own task, however it ended.
    pub fn release_tick(&self, session: &str) {
        self.ticking
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session);
    }

    /// Take one of the [`MAX_CONCURRENT_CHATS`] slots, or `None` when the cap is reached. The
    /// permit is held for the length of the run, so a caller takes it before starting the agent
    /// and drops it when the response is done. Every route that can start a run goes through
    /// here — the dashboard's own handler included — so the cap is one number and not one per
    /// surface.
    pub fn try_chat_slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.chat_slots.clone().try_acquire_owned().ok()
    }

    /// The shared credential the API checks as `Authorization: Bearer`. A getter rather than a
    /// public field: the token is a credential, and the only readers should be auth checks.
    pub fn token(&self) -> &str {
        &self.auth_token
    }

    /// What a person signs in with. Set at startup from `.env`; `Token` until then.
    pub fn with_credentials(mut self, auth: eclipse_core::auth::Credentials) -> Self {
        self.auth = auth;
        self
    }

    /// How the sign-in page should describe itself: `password` or `token`.
    pub fn auth_mode(&self) -> &'static str {
        self.auth.mode()
    }

    /// Where cron state lives, for the health check.
    pub fn with_cron_root(mut self, root: std::path::PathBuf) -> Self {
        self.cron_root = Some(root);
        self
    }

    /// Where `/api/tasks` reads the background registry from (`#713`).
    pub fn with_task_root(mut self, root: std::path::PathBuf) -> Self {
        self.task_root = Some(root);
        self
    }

    /// Where this process reads its config from, for the settings page.
    pub fn with_config_path(
        mut self,
        path: Option<std::path::PathBuf>,
        profile: Option<String>,
    ) -> Self {
        self.config_path = path;
        self.profile = profile;
        self
    }

    /// Whether that path was given with `--config`, and where `profiles/` lives. See
    /// [`AppState::config_explicit`] and [`AppState::profiles_root`].
    pub fn with_config_targets(
        mut self,
        explicit: bool,
        profiles_root: Option<std::path::PathBuf>,
    ) -> Self {
        self.config_explicit = explicit;
        self.profiles_root = profiles_root;
        self
    }

    /// The file a write lands in: the served profile's own overlay, or the base file when there is
    /// no profile — the same rule `config set` follows, from the same function (`#571`).
    ///
    /// It used to be `config_path` in both cases, so under `--profile` (or `[web] default_profile`)
    /// every settings and MCP write edited the file every other profile reads, and a key the
    /// overlay already pinned made the reload answer with the unchanged value.
    pub(crate) fn write_path(&self) -> Option<std::path::PathBuf> {
        let explicit = if self.config_explicit {
            self.config_path.as_deref()
        } else {
            None
        };
        eclipse_core::config::write_target(
            self.profiles_root.as_deref(),
            explicit,
            self.config_path.as_deref(),
            self.profile.as_deref(),
        )
        .or_else(|| self.config_path.clone())
    }

    /// The config as the file says *now*.
    pub(crate) fn reload_config(&self) -> Result<eclipse_core::config::Config, String> {
        let path = self
            .config_path
            .as_ref()
            .ok_or_else(|| "this dashboard was started without a config file".to_string())?;
        eclipse_core::config::Config::load_with_profile(
            Some(path),
            self.profile.as_deref(),
            &eclipse_core::config::process_env,
        )
        .map_err(|e| e.to_string())
    }

    /// What the next turn will be asked for. A model chosen in the picker wins over the one the
    /// file names, so the header cannot keep claiming the old one after a switch.
    ///
    /// Public because the gateway's `/v1` door asks the same question — a reply that names a
    /// different model than the one that answered is the one thing a client cannot check.
    pub fn current_model(&self) -> Option<String> {
        let rt = self.runtime.read().unwrap_or_else(|e| e.into_inner());
        rt.agent
            .as_ref()
            .and_then(|a| a.model())
            .or_else(|| (!rt.model.is_empty()).then(|| rt.model.clone()))
    }

    /// The model the configuration names — the latest loaded value, untouched by a runtime choice.
    /// The page offers it as the way back only when it differs from the current one.
    pub(crate) fn configured_model(&self) -> Option<String> {
        let rt = self.runtime.read().unwrap_or_else(|e| e.into_inner());
        (!rt.model.is_empty()).then(|| rt.model.clone())
    }

    /// Pre-authenticated browser session for tests.
    #[cfg(test)]
    fn with_login(self, id: &str) -> Self {
        self.logins.lock().insert(
            id.to_string(),
            Session {
                expires: Instant::now() + self.login_ttl,
                csrf: TEST_CSRF.to_string(),
            },
        );
        self
    }

    #[cfg(test)]
    fn with_approval_timeout(self, timeout: Duration) -> Self {
        let mut rt = self.runtime.write().unwrap_or_else(|e| e.into_inner());
        rt.approval_timeout = Some(timeout);
        drop(rt);
        self
    }
}

pub type Shared = Arc<AppState>;

/// The dashboard's routes, without the state applied: the gateway merges its own routes on
/// before calling `.with_state`, so the origin guard is the only layer either side adds.
pub fn routes(state: Shared) -> Router<Shared> {
    Router::new()
        .route("/", get(index))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/healthz", get(health))
        // `#1324`: what this gateway is and which lanes are attached — behind the same cookie as
        // the rest of the page, because a lane's name and last error describe what this machine is
        // doing (`#425`'s rule). Anonymous callers keep `/healthz`'s one word.
        .route("/api/status", get(gateway_status))
        // `#1595`: which sessions a live process holds, read from the kernel. The sidebar and the
        // `#open` bar ask it every tick; nothing else on the page can answer "is this running".
        .route("/api/live", get(live_sessions))
        .route("/api/update", get(update_state))
        .route("/api/sessions", get(list_sessions))
        // `#643`: what the dashboard opens on boot — a URL id, the newest row, or a blank one.
        // Asked once at the start of the page, before the list is read, and the order is the
        // store's own: `store.list()` is the one ordering rule the sidebar draws.
        .route("/api/boot", get(boot_page))
        // `#509`: the Bots tab. Reading lists the declarations; the three writes act on a bot's
        // live conversation, never on its identity — that is `[bots]` and belongs to the file.
        .route("/api/bots", get(list_bots))
        .route("/api/bots/:name/open", post(open_bot))
        .route("/api/bots/:name/rename", post(rename_bot))
        .route("/api/bots/:name/clear", post(clear_bot))
        .route("/api/bots/:name/prompt", get(bot_prompt))
        // `#171`: the Flares tab. Two reads over the run ledger (`flares list` and `flares show`
        // answer from the same two store calls) and one write — "stop asking", the same flag
        // `eclipse flares cancel` sets. Nothing here starts a run: a fan-out is the model calling
        // the tool, and a page that could launch one would be a second scheduler.
        .route("/api/tasks", get(list_tasks))
        .route("/api/tasks/:session/kill", post(stop_task))
        .route("/api/flares", get(list_flares))
        .route("/api/flares/:run", get(read_flare))
        .route("/api/flares/:run/cancel", post(cancel_flare))
        .route("/api/sessions/:id", get(get_session))
        .route("/api/sessions/:id/rename", post(rename_session))
        .route("/api/sessions/:id/pin", post(pin_session))
        .route("/api/sessions/:id/archive", post(archive_session))
        .route("/api/sessions/:id/delete", post(delete_session))
        // `#657`: the plan above the composer, for a session opened from the sidebar or reloaded
        // in a tab. The live run is handed the same object by the `tool_result` event.
        .route("/api/sessions/:id/plan", get(get_plan))
        // `#723`: the panel above the composer, in one answer — the plan, the background runs, the
        // words waiting for the live run, and the children the session delegated. The four counts
        // are `eclipse_core::panel`'s, the same function the terminal's region draws from.
        .route("/api/sessions/:id/activity", get(get_activity))
        // `#723`: the children one chat run delegated, as the panel's fourth section draws them —
        // route, session, tokens and whether it failed, read from the store the `delegate` call
        // wrote, so a reopened session lists them too.
        .route("/api/sessions/:id/children", get(get_children))
        // `#810`: the workspace the agent writes into, read-only. Writes are not here: a page that
        // writes is a different promise than a page that reads.
        .route("/api/fs/list", get(crate::fs::list))
        .route("/api/fs/read-text", get(crate::fs::read_text))
        .route("/api/fs/download", get(crate::fs::download))
        .route("/api/fs/stream", get(crate::fs::stream))
        // `#1350`: the pane's two write verbs, behind `[web] files_write` and the CSRF guard every
        // POST route already passes.
        .route("/api/fs/put", post(crate::fs::put))
        .route("/api/fs/remove", post(crate::fs::remove))
        .route("/api/search", get(search_sessions))
        .route("/api/settings", get(list_settings).post(write_setting))
        // The three context files, resolved by the loader (`context_files::editable`) and written
        // through the same lock and rename the `memory` tool uses. The request names one of three
        // ids, never a path (#268).
        .route("/api/context", get(list_context).post(write_context))
        .route("/api/models", get(list_models))
        .route("/api/providers", get(list_providers))
        .route("/api/commands", get(list_commands))
        .route("/api/model", post(choose_model))
        .route("/api/reasoning", get(read_reasoning).post(choose_reasoning))
        .route("/api/chat", post(chat))
        .route("/api/approvals/:id", post(decide_approval))
        // `#1612`, `#1613`: the press under a `/restart` or `/upgrade` card. The token is the
        // consent — the line that was typed minted it and could not spend it.
        .route("/api/maintenance/:token", post(decide_maintenance))
        .route("/api/questions/:id", post(answer_question))
        .route("/api/runs/:id/cancel", post(cancel_run))
        .route("/api/runs/:id/steer", post(steer_run))
        // `#1633`: take one queued message back. A separate route rather than a word on the one
        // above, because the two requests mean different things — one adds words the run will read,
        // the other drops one it will not — and a page that got them confused would be a page that
        // swallowed a message.
        .route("/api/runs/:id/steer/remove", post(steer_remove))
        // `#1601`: the run's frames, for a page that reloaded (or a second tab). A reload is not a
        // cancellation any more, so it needs a way back in — this is it, and it is the same body
        // `POST /api/chat` answers with, read from a seq instead of from the start.
        .route("/api/runs/:id/stream", get(stream_run))
        // `#1601`: and the question a page that reloaded can actually ask — "is anything running in
        // this session, and from which row?" — because a session is what the URL has, not a run id.
        .route("/api/sessions/:id/run", get(live_run))
        // `#813`: the terminal. The tree's only socket — `terminal.rs` argues why this surface
        // is not SSE like every other live one, and lists the four gates it opens behind.
        .route(crate::terminal::PATH, get(crate::terminal::upgrade))
        // The mark and the tab's icon. No login: a favicon request carries no cookie the browser
        // will use, and a sign-in page with a blank icon is exactly what #247 set out to fix.
        .route("/logo.svg", get(logo))
        .route("/favicon.ico", get(favicon))
        // `#813`: the terminal pane's vendored renderer, in the same unauthenticated group and
        // for the same reason — inert upstream files, asked for before the cookie is read.
        .route("/static/terminal/xterm.js", get(xterm_js))
        .route("/static/terminal/xterm.css", get(xterm_css))
        .route("/static/terminal/addon-fit.js", get(addon_fit_js))
        // Cron: the same jobs `eclipse cron` reads and the timer runs. Every write goes through
        // the store functions the CLI calls, and the layer's CSRF/origin guard covers these
        // routes with no per-handler ceremony.
        .route("/api/cron", get(list_cron).post(create_cron))
        .route("/api/cron/:name", put(update_cron).delete(delete_cron))
        .route("/api/cron/:name/enabled", post(set_cron_enabled))
        .route("/api/cron/:name/run", post(run_cron_now))
        .route("/api/cron/:name/logs", get(cron_logs))
        // MCP: the same `[[mcp]]` entries `eclipse mcp list` prints, seen and edited from the
        // page (#352). Every write goes through the `config::mcp_*` writers the CLI calls, under
        // the same config write lock (`#399`), so the two surfaces cannot drift.
        // `#505`: what the loaders complained about. Read-only and re-read on every call, so a
        // fixed skill disappears without a restart — the same `Report` the CLI prints, one shape.
        .route("/api/problems", get(list_problems))
        .route("/api/mcp", get(list_mcp).post(add_mcp))
        // `put` beside the `delete` (`#517`): the path is the one the pane already knows, and an
        // edit is not a remove followed by an add — the writer keeps the entry's own lines.
        .route("/api/mcp/:name", put(update_mcp).delete(remove_mcp))
        .route("/api/mcp/:name/enabled", post(set_mcp_enabled))
        .route("/api/mcp/:name/test", post(test_mcp))
        // Routes: `[provider]`, `[[provider.route]]` and the role keys that name them. Every write
        // goes through the pure text editors under `config_writes`, proves the edited text before
        // saving with mode 0600, and rebuilds the live runtime.
        .route("/api/routes", get(list_routes).post(add_route))
        .route("/api/routes/roles", put(update_route_roles))
        .route("/api/routes/test", post(test_route))
        .route("/api/routes/:name", put(update_route).delete(remove_route))
        // A message body is text a person pasted, not a file: the cap is generous enough for a long
        // error log and small enough that one request cannot be a memory event. `refuse_oversized`
        // runs first and answers over the declared length, so the refusal is a sentence rather than
        // axum's bare 413; `DefaultBodyLimit` is the backstop for a body with no length declared.
        .layer(middleware::from_fn(refuse_oversized))
        .layer(DefaultBodyLimit::max(CHAT_BODY_LIMIT))
        .layer(middleware::from_fn_with_state(state.clone(), require_login))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard_local_origin,
        ))
}

/// A turn over [`CHAT_BODY_LIMIT`] is refused by name, before its body is read (#220).
///
/// axum's own limit fires inside the extractor and answers with a bare `413 Payload Too Large`
/// and no body at all — nothing a person can act on. This runs earlier, on the length the request
/// *declares*, so the ordinary case (a browser sending `Content-Length`) gets a sentence and a
/// number. A chunked body with no declared length still meets axum's limit, which is the backstop;
/// either way the body is never buffered past the cap.
async fn refuse_oversized(req: Request, next: Next) -> Response {
    if req.method() == Method::POST && req.uri().path() == "/api/chat" {
        let declared = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok());
        if let Some(len) = declared {
            if len > CHAT_BODY_LIMIT {
                let mb = |n: usize| format!("{:.1} MB", n as f64 / (1024.0 * 1024.0));
                let sentence = format!(
                    "that message is {} ({} over the {} limit for one turn) — attach fewer or \
                     smaller pictures, or write the text to a file and send its path",
                    mb(len),
                    mb(len - CHAT_BODY_LIMIT),
                    mb(CHAT_BODY_LIMIT),
                );
                return error(StatusCode::PAYLOAD_TOO_LARGE, &sentence).into_response();
            }
        }
    }
    next.run(req).await
}

/// The dashboard on its own: every route above with its state.
pub fn router(state: Shared) -> Router {
    routes(state.clone()).with_state(state)
}

/// The one parser for a `Cookie:` header, over every `Cookie:` header the request sent.
///
/// There used to be a second, string-shaped copy that the origin guard used on the *first* header
/// only. A request carrying two `Cookie:` headers was therefore logged in according to one parser
/// and anonymous according to the other: fail-closed, so never a hole, but two readers of the same
/// thing drift, and the next change to one does not reach the other.
fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            (k == name).then_some(v)
        })
}

pub(crate) fn is_logged_in(st: &AppState, headers: &HeaderMap) -> bool {
    cookie_value(headers, SESSION_COOKIE).is_some_and(|id| st.logins.is_valid(id))
}

fn session_cookie(value: &str, max_age_secs: u64) -> HeaderValue {
    // Loopback is plain HTTP, so no `Secure`; HttpOnly keeps it from scripts and
    // SameSite=Strict keeps it off cross-site requests.
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={value}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_secs}"
    ))
    .expect("cookie is ascii")
}

/// The sign-in page. `hint` is empty unless the request itself says something worth knowing —
/// that it arrived inside a frame, or without an origin — because those are the two situations
/// where a correct token still leaves the person at this form.
///
/// The page is handed the same `palette_css()` the dashboard gets (#265). It used to carry a
/// hand-typed `:root` with `--accent:#5aa2ff` — the blue the dashboard's own scan test bans, one
/// character from the `#5aa9ff` it was meant to have replaced — so the first screen anyone saw was a
/// different brand from the one behind it.
fn login_html(mode: &str, error: &str, hint: &str) -> Html<String> {
    // The page is one document in two shapes (`#266`): `password` asks for a user and a password,
    // `token` asks for the one secret an install that predates them still has. Which shape it is
    // comes from the server, not from the page — a page that guessed would be guessing about a
    // credential.
    let intro = match mode {
        "password" => {
            "Sign in with the user from <code>ECLIPSE_WEB_USER</code> in <code>.env</code>, and \
             the password <code>eclipse web passwd</code> set for it."
        }
        _ => "Enter the dashboard token from <code>auth_token</code> in your config file.",
    };
    Html(
        LOGIN_HTML
            .replace("{{PALETTE}}", &palette_css())
            .replace("{{VERSION}}", env!("CARGO_PKG_VERSION"))
            .replace("{{AUTH_MODE}}", mode)
            .replace("{{AUTH_INTRO}}", intro)
            .replace("{{ERROR}}", &escape_html(error))
            .replace("{{HINT}}", &escape_html(hint)),
    )
}

/// The paths that answer without a cookie.
///
/// A browser asks for the icons *before* anyone signs in — a sign-in page with a blank tab icon is
/// the thing #247 set out to fix — and it asks for the terminal's libraries with `defer`, which can
/// beat the cookie too (`#813`). None of them is a secret: a mark, an icon, and two MIT-licensed
/// upstream releases, served with no state and no config in the response.
fn public_path(path: &str) -> bool {
    matches!(
        path,
        "/healthz" | "/api/status" | "/login" | "/logout" | "/logo.svg" | "/favicon.ico"
    ) || TERMINAL_ASSETS.contains(&path)
        // The terminal socket reads the cookie itself, in its first gate, and refuses with a
        // close code and a sentence the pane can draw (`4401`). A 401 during the handshake
        // would leave the pane blank instead, which is the one thing it must never be.
        || path == crate::terminal::PATH
}

/// Everything except [`public_path`] needs a valid login cookie.
/// Without one, `/` answers 401 with the login form and everything else 401 with JSON.
async fn require_login(State(st): State<Shared>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if public_path(path) || is_logged_in(&st, req.headers()) {
        return next.run(req).await;
    }
    if path == "/" {
        return (StatusCode::UNAUTHORIZED, login_html(st.auth_mode(), "", "")).into_response();
    }
    error(StatusCode::UNAUTHORIZED, "login required").into_response()
}

async fn login_page(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if is_logged_in(&st, &headers) {
        return redirect_home(None);
    }
    login_html(st.auth_mode(), "", frame_hint(&headers)).into_response()
}

/// Said on the sign-in page when the request arrives from inside a frame. A frame that cannot
/// name its origin (the `Origin: null` a sandboxed iframe sends) also cannot keep a cookie, so a
/// correct token would come back to this form — which is worth saying before it happens, not after.
fn frame_hint(headers: &HeaderMap) -> &'static str {
    let dest = headers
        .get("sec-fetch-dest")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if dest == "iframe" || dest == "frame" || dest == "embed" || dest == "object" {
        "This page is inside a frame. A frame that cannot name its origin cannot keep the session \
         cookie either, so signing in will return you here — open the dashboard in its own browser \
         tab instead."
    } else {
        ""
    }
}

/// How long a wrong token buys the next attempt. Nothing on this path had a delay, a counter or a
/// 429: guessing was free, and `MIN_TOKEN_LEN` allows a 32-character token, which is not a number an
/// attacker cannot reach given unlimited attempts.
///
/// One bucket, not one per peer. The dashboard listens on loopback only, so the user's browser, a
/// hostile local process and an SSRF pivot are all `127.0.0.1` — a peer key would put them in the
/// same bucket anyway. In memory and per process: a restart forgets, and what this buys is that
/// guessing costs time, not that it is impossible.
pub struct LoginThrottle {
    inner: Mutex<Attempts>,
    /// Attempts before the first delay, and the delay that doubles from there.
    free: u32,
    base: Duration,
    cap: Duration,
}

#[derive(Default)]
struct Attempts {
    wrong: u32,
    /// `None` until the first attempt has to wait.
    until: Option<Instant>,
    /// Comparisons that have been let through and have not answered yet. A burst is bounded by
    /// this, so N guesses arriving together cannot all be "free" (`#876`).
    in_flight: u32,
}

impl Default for LoginThrottle {
    fn default() -> Self {
        Self::new(2, Duration::from_secs(1), Duration::from_secs(60))
    }
}

/// A claimed sign-in slot: dropped without an answer, it hands the slot back (`#1000`).
struct AttemptSlot<'a> {
    throttle: &'a LoginThrottle,
    held: bool,
}

impl AttemptSlot<'_> {
    /// The answer is in `failed()`/`reset()`, which account for the slot themselves.
    fn defuse(mut self) {
        self.held = false;
    }
}

impl Drop for AttemptSlot<'_> {
    fn drop(&mut self) {
        if self.held {
            self.throttle.abandon();
        }
    }
}

impl LoginThrottle {
    fn new(free: u32, base: Duration, cap: Duration) -> Self {
        Self {
            inner: Mutex::new(Attempts::default()),
            free,
            base,
            cap,
        }
    }

    /// Claim this attempt: `Ok(())` when it may be made, `Err(secs)` when the caller has to wait.
    ///
    /// `#876`: a burst of guesses all passed the "may I try" question before any of them recorded
    /// a failure, so the free tries and the doubling delay did not apply to the shape a guesser
    /// actually uses. Unanswered comparisons are counted here, and no more than the free allowance
    /// plus one may be in flight — so the 101st simultaneous guess is refused rather than queued
    /// behind 100 free comparisons.
    ///
    /// The *deadline* is set by [`Self::failed`], after the comparison: anchoring it here made the
    /// wait start before a debug-build PBKDF2 that can take longer than the wait itself, and the
    /// attempt it was meant to stop went through.
    /// The slot `attempt` claimed, given back on drop unless the call proved itself.
    ///
    /// `#1000`: a client that disconnects while the comparison runs drops this future, so neither
    /// `failed()` nor `reset()` runs and the slot leaks. Three of those made `in_flight > free`
    /// true for good: every sign-in, right token included, refused until the process restarted.
    fn slot(&self) -> AttemptSlot<'_> {
        AttemptSlot {
            throttle: self,
            held: true,
        }
    }

    fn abandon(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.in_flight = g.in_flight.saturating_sub(1);
    }

    fn attempt(&self) -> std::result::Result<(), u64> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(until) = g.until {
            let now = Instant::now();
            if now < until {
                return Err((until - now).as_secs().max(1));
            }
        }
        if g.in_flight > self.free {
            return Err(1);
        }
        g.in_flight = g.in_flight.saturating_add(1);
        Ok(())
    }

    /// A wrong token: count it, and once the free ones are gone make the next attempt wait —
    /// doubling up to the cap, so a run of guesses slows to one a minute.
    fn failed(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.in_flight = g.in_flight.saturating_sub(1);
        g.wrong = g.wrong.saturating_add(1);
        if g.wrong <= self.free {
            return;
        }
        let step = g.wrong - self.free - 1;
        let delay = self
            .base
            .saturating_mul(1u32.checked_shl(step.min(16)).unwrap_or(u32::MAX))
            .min(self.cap);
        g.until = Some(Instant::now() + delay);
    }

    /// A right token: whatever was counted is no longer this caller's problem.
    fn reset(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *g = Attempts::default();
    }
}

fn redirect_home(cookie: Option<HeaderValue>) -> Response {
    let mut resp = (StatusCode::SEE_OTHER, [(header::LOCATION, "/")]).into_response();
    if let Some(c) = cookie {
        resp.headers_mut().insert(header::SET_COOKIE, c);
    }
    resp
}

/// `POST /login`'s body, in either shape. The password form posts `username` + `password`; the
/// token form (and anything scripted against the old route) posts `token`. All three are optional
/// so a browser that submits an empty username field does not 400 into an empty page: the check is
/// what refuses a bad sign-in, and it says so in words.
#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    token: String,
}

/// The find box's query string. Both fields are optional so `/api/search` alone answers an empty
/// list rather than a 400 — the page calls it on the first keystroke and on clearing the box.
#[derive(Deserialize)]
struct Find {
    q: Option<String>,
    limit: Option<usize>,
}

/// `POST /login` (form field `token`): on success sets the session cookie and redirects
/// to `/`; otherwise 401 with the form again.
async fn login(
    State(st): State<Shared>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    // Claimed before the comparison, so a locked-out guess costs a comparison nothing — and claimed
    // rather than merely asked, so a burst of guesses cannot all get a free try (`#876`).
    if let Err(secs) = st.throttle.attempt() {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            login_html(
                st.auth_mode(),
                &format!("Too many wrong sign-ins. Try again in {secs} s."),
                "Each wrong sign-in makes the next attempt wait longer. Nothing is locked for good: \
                 wait it out, or restart the dashboard to clear the counter.",
            ),
        )
            .into_response();
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&secs.to_string()).unwrap_or(HeaderValue::from_static("1")),
        );
        return resp;
    }
    let slot = st.throttle.slot();
    // `#266`: both halves, in `eclipse_core::auth`. `secret` is the password in password mode and
    // the token in token mode, so one code path covers the migration case. The throttle above is
    // paid before this comparison either way, and `Credentials::check` computes the username and
    // the PBKDF2 derivation before looking at either — a stopwatch cannot tell an unknown user
    // from a wrong password.
    let secret = if form.password.is_empty() {
        form.token.as_str()
    } else {
        form.password.as_str()
    };
    // `#425`: the PBKDF2 derivation is the expensive part of signing in and it used to run on an
    // async worker. One attempt costs milliseconds of CPU; a burst of them occupies every worker
    // the server has, and the throttle that is meant to slow an attacker down is then waiting on a
    // thread that the attacker's own previous attempts are holding. Off the runtime, so a wrong
    // password is slow to answer and cheap to survive.
    let auth = st.auth.clone();
    let (user, token, secret) = (
        form.username.clone(),
        st.auth_token.clone(),
        secret.to_string(),
    );
    let passed = blocking(move || auth.check(&user, &secret, &token))
        .await
        .unwrap_or(false);
    if !passed {
        slot.defuse();
        st.throttle.failed();

        // An opaque origin on the way in is the same story as an origin-less frame: the token may
        // well be right, and the cookie is what will not survive.
        let hint = match frame_hint(&headers) {
            // `#580`: the *value*, not merely the presence of the header. Every browser sends an
            // Origin on a form post, so testing for the key alone told a mistyped password in an
            // ordinary tab that it had sent `Origin: null` — a red herring for the one failure
            // this sentence describes.
            "" if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) == Some("null") => {
                "Your browser sent Origin: null, so it will not say which page submitted this \
                 form (a sandboxed frame, an embedded pane, a file:// page, or an extension that \
                 rewrites headers). If the credential is right and you land back here, open the \
                 dashboard in its own tab."
            }
            other => other,
        };
        let wrong = match st.auth_mode() {
            // One answer for a wrong user and a wrong password: telling them apart would turn the
            // form into a way to enumerate usernames.
            "password" => "Wrong user or password.",
            _ => "Wrong token.",
        };
        return (
            StatusCode::UNAUTHORIZED,
            login_html(st.auth_mode(), wrong, hint),
        )
            .into_response();
    }
    slot.defuse();
    st.throttle.reset();
    match st.logins.create() {
        Some((id, _csrf)) => redirect_home(Some(session_cookie(&id, st.login_ttl.as_secs()))),
        None => error(StatusCode::INTERNAL_SERVER_ERROR, "cannot create a session").into_response(),
    }
}

async fn logout(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(id) = cookie_value(&headers, SESSION_COOKIE) {
        st.logins.remove(id);
    }
    let mut resp = (StatusCode::SEE_OTHER, [(header::LOCATION, "/")]).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, session_cookie("", 0));
    resp
}

pub(crate) fn is_loopback_host(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    // `localhost.` is `localhost`: the trailing dot is the root label, not a different name, and a
    // browser that is handed one will send it back verbatim.
    let host = host.trim_end_matches('.');
    host == "127.0.0.1" || host == "::1" || host.eq_ignore_ascii_case("localhost")
}

/// The header the page sends with every request that changes something.
const CSRF_HEADER: &str = "x-eclipse-csrf";

/// The token `with_login` attaches to the session a test starts pre-authenticated.
#[cfg(test)]
const TEST_CSRF: &str = "test-csrf-token";

/// A header value as text, copied out so nothing borrows the request across an await.
fn header_text(req: &Request, name: &str) -> Option<String> {
    req.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// The authority of an `Origin` value: `http://127.0.0.1:8787` → `127.0.0.1:8787`. `null` — the
/// opaque origin a browser reports for a sandboxed frame, an embedded pane or a `file://` page —
/// comes back as `null`, which never matches a host.
pub(crate) fn authority_of(origin: &str) -> &str {
    origin.split_once("://").map_or(origin, |(_, rest)| rest)
}

/// Why this request is not from the dashboard, in the words the page will show. `None` means it
/// is allowed.
///
/// Three things can make a request legitimate, and being explicit about which one applied is what
/// keeps the guard honest:
///
/// 1. it changes nothing (a GET), or it came from this origin, which is the ordinary path;
/// 2. it is the login attempt, where the token in the body *is* the credential — a page on another
///    site gains nothing by submitting it that guessing the token would not give it;
/// 3. it carries this session's CSRF token, which only a page served from here could have read.
///
/// Rule 3 exists because rule 1 alone was too brittle: a browser that reports `Origin: null` is
/// not necessarily hostile, it may be telling the truth about an embedded pane or an extension
/// that rewrote the header, and refusing it with a sentence that accuses it of being cross-site
/// leaves the person with a dashboard that will not let them in and no idea why.
fn arrival_refusal(
    logins: &Logins,
    method: &Method,
    path: &str,
    host: Option<&str>,
    origin: Option<&str>,
    csrf: Option<&str>,
    session: Option<&str>,
) -> Option<String> {
    let Some(host) = host else {
        return Some("the request carried no Host header".to_string());
    };
    if !is_loopback_host(host) {
        return Some(format!(
            "Host {host:?} is not 127.0.0.1, ::1 or localhost. Open the dashboard on this \
             machine's own address, http://127.0.0.1:<port>; from another machine use an SSH \
             tunnel, which keeps the header local. A reverse proxy or a LAN name in front of the \
             dashboard is refused by design, because the token is the only thing guarding it"
        ));
    }

    // Nothing that reads is what CSRF is about, and the session cookie is `SameSite=Strict`, so a
    // cross-site navigation does not even arrive holding one.
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }

    let stated = origin.map(authority_of);
    let same_or_silent = match stated {
        None => true,
        Some(authority) => authority.eq_ignore_ascii_case(host),
    };

    // Signing in is the one mutation with no session behind it: the credential is in the body, so
    // there is no session token to ask for. It is still refused when the origin names another
    // site, and when it will not name itself at all: a sandboxed frame can post here without a
    // cookie, and unauthenticated the only thing it could do is spend the login throttle.
    if session.is_none() && path == "/login" {
        return match stated {
            None => None,
            Some(authority) if authority.eq_ignore_ascii_case(host) => None,
            Some(_) => Some(
                "this is a sign-in post from a page that is not this dashboard or will not say \
                 which one it is (Origin \"null\" is a sandboxed frame). The credential is in the \
                 body, so a foreign page gains nothing by sending it — but every attempt spends \
                 this dashboard's single login throttle, so it is refused before it is counted"
                    .to_string(),
            ),
        };
    }

    // Everything else that changes something needs this session's token. An origin that matches
    // proves the browser was on this page, not that the person meant to send this: a pane, an
    // extension, or markup the model wrote can all post from here, and a form post carrying no
    // Origin at all is exactly what a forged cross-site submission looks like.
    // A cookie that names a session this process does not know is not a session: the route
    // answers 401 for it, which is the honest refusal, and a made-up cookie must not turn an
    // anonymous request into a "missing token" one.
    let session = session.filter(|id| logins.csrf_for(id).is_some());
    if session.is_some() {
        // A named foreign origin is refused even when the token is right: the token cannot have
        // come from a page on another site, so the pair means something else went wrong, and the
        // two checks together cost nothing. `null` is left to the token, because a pane or an
        // extension that cannot name itself is the one case the token exists for.
        if let Some(authority) = stated {
            if authority != "null" && !authority.eq_ignore_ascii_case(host) {
                return Some(refusal_in_words(host, stated));
            }
        }
        if let (Some(id), Some(presented)) = (session, csrf) {
            if logins.csrf_ok(id, presented) {
                return None;
            }
        }
        return Some(refusal_in_words(host, stated));
    }

    // No session and not a sign-in: nothing here can change anything (the route answers 401
    // itself), but a foreign origin is still refused with the sentence that says what arrived.
    if same_or_silent {
        return None;
    }
    Some(refusal_in_words(host, stated))
}

/// The sentence a refused write gets, naming whichever check it failed before it failed the token.
fn refusal_in_words(host: &str, stated: Option<&str>) -> String {
    let what = match stated {
        Some("null") => {
            "Origin \"null\" means the browser would not name the page that sent this request: a \
             sandboxed frame, an embedded preview pane, a file:// page, or an extension that \
             rewrites headers all look like this"
                .to_string()
        }
        Some(authority) => format!(
            "Origin {authority:?} is not this dashboard ({host:?}); that mismatch is what a \
             cross-site request looks like, or a proxy that rewrote the Host header"
        ),
        None => "the request says nothing about where it came from".to_string(),
    };
    format!(
        "{what}. This request also carried no valid {CSRF_HEADER} token for its session, and a page \
         served from here always does. Open the dashboard in a normal browser tab at \
         http://127.0.0.1:<port>: a frame that cannot name its origin cannot keep the session \
         cookie either, so signing in from one would bounce straight back to the form"
    )
}

/// Defends the local dashboard against DNS-rebinding and cross-site requests: the `Host` header
/// must name a loopback host, and a request that changes something must either come from this
/// origin or carry the session's CSRF token (`arrival_refusal` explains the three ways through).
/// All responses also get headers that stop framing, sniffing and external loads.
pub async fn guard_local_origin(State(st): State<Shared>, req: Request, next: Next) -> Response {
    // Copied out before the request is handed on: the decision is made from these values and
    // nothing borrows `req` across the await.
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let host = header_text(&req, "host");
    let origin = header_text(&req, "origin");
    let csrf = header_text(&req, CSRF_HEADER);
    let session = cookie_value(req.headers(), SESSION_COOKIE).map(str::to_string);
    let refusal = arrival_refusal(
        &st.logins,
        &method,
        &path,
        host.as_deref(),
        origin.as_deref(),
        csrf.as_deref(),
        session.as_deref(),
    );
    let mut resp = match refusal {
        None => next.run(req).await,
        Some(why) => (StatusCode::FORBIDDEN, format!("forbidden: {why}")).into_response(),
    };
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            // `img-src 'self' data:` is the header's mark, the tab's icon, and the pictures a
            // message carries — those are `data:` URLs, because the page is the only thing that
            // read the bytes (`#365`: without `data:` here the browser refused every one of them
            // and a reopened session showed a broken-image box where its screenshot was). A `data:`
            // image cannot execute script, and `script-src` is untouched: still no remote host, so
            // a transcript that renders a URL cannot phone home.
            //
            // `media-src 'self'` is what makes a player possible at all: `default-src 'none'` is a
            // blank refusal, so an `<audio>`/`<video>` source was blocked before it was fetched —
            // the element sat at 0:00 with no error a page could see, and Chrome reported only a
            // CSP violation. `'self'` is the streaming route of this same origin: still no remote
            // host, and no `blob:` either, because the bytes are served, not assembled in the page.
            //
            // `'self'` in `script-src` and `style-src` is `#813`: the terminal's renderer and its
            // stylesheet are files of this origin (`/static/terminal/xterm.js` and friends), not
            // inline code, and `'unsafe-inline'` alone blocked them. `'self'` is this page's own
            // address and nothing else — no remote host was added, which is the point these
            // directives still make.
            "default-src 'none'; script-src 'self' 'unsafe-inline'; \
             style-src 'self' 'unsafe-inline'; \
             img-src 'self' data:; media-src 'self'; connect-src 'self'; base-uri 'none'; \
             form-action 'self'; frame-ancestors 'none'",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // Every response in this process is uncacheable but the terminal's vendored libraries, which
    // are inert, 486 KB, and asked for again on every page load: their handler sets a one-year
    // `immutable` lifetime and this layer would otherwise overwrite it with `no-store` (`#813`).
    if !TERMINAL_ASSETS.contains(&path.as_str()) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// Run a blocking call somewhere that is not a tokio worker.
///
/// The session store is rusqlite behind a mutex, `/healthz` parses a JSON file, and the settings
/// write reads, rewrites and re-parses the config — all synchronous, all waiting on a disk. On a
/// worker they head-of-line-block every other request, including the unauthenticated `/healthz` a
/// supervisor polls, so they go to the blocking pool instead. A panicking closure comes back as
/// `None`: the answer to "the work did not finish" is a 500, not a dropped connection.
async fn blocking<T, F>(work: F) -> Option<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work).await.ok()
}

/// The config, re-read on the blocking pool (`#775`).
///
/// `reload_config` re-parses the TOML, the profile overlay and `.env` on every call — that is
/// deliberate, so a fix is visible without a restart — but the settings, problems, context, MCP and
/// attachment handlers each did that parse on an async worker the whole server shares. One request
/// slot held across a disk read and a TOML parse is the same stall the store calls were moved off.
async fn config_now(st: &Shared) -> Result<eclipse_core::config::Config, String> {
    let st = st.clone();
    match blocking(move || st.reload_config()).await {
        Some(result) => result,
        None => Err("the config could not be read: the blocking pool is gone".to_string()),
    }
}

/// Rebuild the live agent, bots, displayed model name, approval timeout and config error from
/// `cfg`, swapping them into `st.runtime` atomically.
///
/// Called on the blocking pool after `apply_setting` succeeds for a `NextRun` key and after every
/// successful `/api/routes*` write — so a write to a `NextRun` key rebuilds the runtime and the
/// words "the next run uses it" mean the next message, not the next process. Does not probe the
/// advertised model window (that stays a startup cost).
///
/// If rebuilding the agent fails, the previous runtime stays in place untouched so a bad or
/// half-configured file never takes the live dashboard down; the error string is returned so the
/// write response can report it.
async fn reload_runtime(st: &AppState, cfg: eclipse_core::config::Config) -> Result<(), String> {
    let built = blocking(move || -> Result<Runtime, String> {
        let env: eclipse_core::config::EnvFn = &eclipse_core::config::process_env;
        let agent = Agent::from_config_reporting(
            &cfg,
            env,
            eclipse_core::hooks::Reporting::stderr_once_per_process(),
        )
        .map_err(|e| e.to_string())?;
        for problem in &agent.plugins().problems {
            eprintln!("plugin: {problem}");
        }
        let mut model = cfg.provider.model.clone();
        if let Some(first) = agent.route_infos().into_iter().next() {
            model = first.model;
        }
        let approval_timeout = agent.approval_timeout();
        // `#1325`: the rebuild hands the bots the registry it just built, so a settings write
        // restarts one fleet rather than one per declared bot.
        let bots = Arc::new(crate::bots::Bots::build(&cfg, env, Some(agent.plugins())));
        Ok(Runtime {
            agent: Some(Arc::new(agent)),
            bots,
            model,
            error: None,
            approval_timeout,
        })
    })
    .await;
    match built {
        Some(Ok(next)) => {
            *st.runtime.write().unwrap_or_else(|e| e.into_inner()) = next;
            Ok(())
        }
        Some(Err(why)) => Err(why),
        None => Err("the runtime reload did not finish".to_string()),
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The page's palette, as custom properties, built from the one table in `eclipse_core::palette` —
/// the same triples the full-screen interface converts into terminal colours. A hex literal in the
/// page would be a second definition of the brand, and a second definition is how the terminal and
/// the dashboard ended up in two different colours.
fn palette_css() -> String {
    use eclipse_core::palette as p;
    let rgb = |c: (u8, u8, u8)| format!("rgb({}, {}, {})", c.0, c.1, c.2);
    format!(
        ":root {{ color-scheme: dark; \
         --bg:{}; --panel:{}; --line:{}; --hover:{}; \
         --fg:{}; --dim:{}; --faint:{}; --rule:{}; \
         --accent:{}; --user:{}; --ok:{}; --warn:{}; --bad:{}; --ink:{}; \
         --k-keyword:{}; --k-string:{}; --k-comment:{}; --k-number:{}; --k-func:{}; \
         --k-type:{}; \
         --kind-dir:{}; --kind-image:{}; --kind-audio:{}; --kind-video:{}; --kind-code:{}; }}",
        rgb(p::BG),
        rgb(p::PANEL),
        rgb(p::LINE),
        rgb(p::HOVER),
        rgb(p::FG),
        rgb(p::MUTED),
        // `--faint` had been asked for four times by `index.html` and emitted never (#269). The
        // declaration it appeared in was invalid at computed-value time, so the property inherited
        // and every element meant to be recessive rendered at full strength.
        rgb(p::FAINT),
        rgb(p::RULE),
        rgb(p::ACCENT),
        rgb(p::USER),
        rgb(p::OK),
        rgb(p::WARN),
        rgb(p::BAD),
        rgb(p::INK),
        rgb(p::CODE_KEYWORD),
        rgb(p::CODE_STRING),
        rgb(p::CODE_COMMENT),
        rgb(p::CODE_NUMBER),
        rgb(p::CODE_FUNC),
        rgb(p::CODE_TYPE),
        rgb(p::KIND_DIR),
        rgb(p::KIND_IMAGE),
        rgb(p::KIND_AUDIO),
        rgb(p::KIND_VIDEO),
        rgb(p::KIND_CODE),
    )
}

async fn index(
    State(st): State<Shared>,
    headers: HeaderMap,
    Query(boot): Query<BootQuery>,
) -> Html<String> {
    // The page echoes this in `X-Eclipse-CSRF` on anything that changes something, so a request
    // that a browser will not attribute to this origin can still prove which page made it.
    let csrf = cookie_value(&headers, SESSION_COOKIE)
        .and_then(|id| st.logins.csrf_for(id))
        .unwrap_or_default();
    let store = st.store.clone();
    // `list()` on purpose: the page opens with the list a person reads, and the `show archived`
    // filter asks the server for the rest (`#240`).
    // A store that cannot be read is that sentence on the page (`#775`): `unwrap_or_default()`
    // turned a locked or corrupt store into "no sessions", which reads as "everything is gone".
    let (listed, store_error) = match blocking(move || store.list_all()).await {
        Some(Ok(list)) => (list, None),
        Some(Err(e)) => (
            Vec::new(),
            Some(format!("the session store could not be read: {e}")),
        ),
        None => (
            Vec::new(),
            Some("the session store could not be read: the blocking pool is gone".to_string()),
        ),
    };
    let sessions = listed
        .into_iter()
        .map(|s| {
            // `data-updated` is what the page groups by: Today, Yesterday, and so on are the
            // reader's own midnight, so the bucket is decided there and the server only says when.
            //
            // `data-cost` is the last turn's numbers, escaped for an attribute: the first click
            // after a reload must paint the row before the list has been re-fetched (#344).
            let cost = s
                .cost
                .as_ref()
                .and_then(|c| serde_json::to_string(c).ok())
                .map(|json| escape_html(&json))
                .unwrap_or_default();
            format!(
                "<li class=\"session\" data-id=\"{}\" data-updated=\"{}\" data-pinned=\"{}\" data-archived=\"{}\" data-cost=\"{}\"><div class=\"name\" title=\"{}{}\">{}{}</div></li>",
                escape_html(&s.id),
                s.updated_ms,
                if s.pinned { "1" } else { "0" },
                if s.archived { "1" } else { "0" },
                cost,
                // `#1323`: the row is one line and its tail is cut, so the attribute carries the
                // whole title — the same string the row draws, escaped once for the attribute.
                if s.pinned { "\u{2605} " } else { "" },
                escape_html(&s.tagged_label()),
                if s.pinned { "\u{2605} " } else { "" },
                escape_html(&s.tagged_label())
            )
        })
        .collect::<String>();
    let config_error = st.config_error();
    let status = store_error
        .as_deref()
        .or(config_error.as_deref())
        .unwrap_or("");
    let agent = st.agent();
    let bots = st.bots();
    // `#340`: read per page, not cached at startup — the word on the row must be the mode in
    // force now, and a config edit is exactly the kind of thing a reload is for.
    // `#868`: the badge describes the agent that is answering. Reading it from a config reload was
    // file I/O on a runtime worker for every page load, and a config that stopped parsing read as
    // "smart approval is off" while the running agent was still judging.
    let judged = agent.as_ref().is_some_and(|a| a.approval_judge());
    let model = st.current_model();
    let model = model.as_deref().unwrap_or("(not configured)");
    // The effort in force is a fact about the process rather than about a turn, so it is rendered
    // into the page and survives a reload (`#264`).
    //
    // The context row is the other way round (`#344`): a window is a fact about *a model*, and the
    // model at serve time need not be the one that ran or the one about to. It used to be baked in
    // here as `ctx --/328K ░░░░░░░░│░`, which is how the same session could show 262K while it ran
    // and 328K the moment you navigated. The row now arrives from the store (a session's recorded
    // turn) or from a live `stats` event, and shows `ctx --` when neither exists — because nothing
    // has been measured yet.
    let (effort, effort_detail, effort_session) = match agent.as_deref() {
        Some(agent) => {
            let report = agent.reasoning_report();
            let sentence = report.sentence();
            (report.label, sentence, report.session)
        }
        None => (
            eclipse_core::reasoning::NOT_SENT.to_string(),
            "no provider is configured: there is no effort to be in force".to_string(),
            false,
        ),
    };
    // `#171`: the Flares tab, kept out of the page the same way the Bots tab is — by the server,
    // not by a CSS rule someone has to remember. One row and `LIMIT 1`, because the page never
    // needs the count (the pane's own listing says it) and a dashboard with no flares must cost a
    // person nothing for the feature.
    // `#713`: how many background runs the registry holds right now, so the sidebar line carries the
    // count at the moment the page was served. The client keeps it current; this is what a page
    // opened on an empty registry shows, which is a button that is not there.
    let task_count = match st.task_root.clone() {
        Some(root) => blocking(move || eclipse_core::tasks::Registry::new(root).rows().len())
            .await
            .unwrap_or(0),
        None => 0,
    };
    let probe = st.store.clone();
    let has_flares = matches!(
        blocking(move || probe.flare_runs(1)).await,
        Some(Ok(runs)) if !runs.is_empty()
    );
    // `#579`: one pass, values never read back as template. Sequential `str::replace` calls ran
    // every later placeholder over text that had already been inserted, so a session title holding
    // `{{BOTS_PANE}}` spliced a real `<section id="botspane">` into its own `<li>`: duplicate ids,
    // and the page's `getElementById` bound to the broken copy. `escape_html` cannot help — braces
    // are not markup.
    //
    // `#344`: there is no `{{CTX}}` any more. The row is painted from a session's recorded turn or
    // from a live one, never from a window frozen into the HTML when the page was served — that
    // string was a fact about the model at serve time, printed as though it were the one about to
    // run.
    // `#723`: the four sections for the session the URL names, built by the same function the
    // terminal draws from. No session, or one the store has never seen, is an empty panel — the
    // page then paints whatever the client opens.
    let panel = match boot
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) if eclipse_core::session::validate_id(id).is_ok() => {
            let id = id.to_string();
            let queued = waiting_for(&st, &id);
            let tasks = match st.task_root.clone() {
                Some(root) => blocking(move || eclipse_core::tasks::Registry::new(root).rows())
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let store = st.store.clone();
            let plan_id = id.clone();
            let plan = blocking(move || store.plan(&plan_id))
                .await
                .and_then(std::result::Result::ok)
                .flatten();
            let store = st.store.clone();
            let child_id = id.clone();
            let children = blocking(move || store.children(&child_id))
                .await
                .and_then(std::result::Result::ok)
                .unwrap_or_default();
            // `#1166`: the flare ledger, on the page's first paint as well as in
            // `/api/sessions/:id/activity` — a reload must not be the thing that loses the run
            // somebody fired.
            let store = st.store.clone();
            let flare_id = id.clone();
            let flares = blocking(move || store.flare_runs_for(Some(&flare_id), PANEL_FLARES))
                .await
                .and_then(std::result::Result::ok)
                .unwrap_or_default();
            // `#1191`: this session's runs, plus anything still going. The ledger is box-wide and
            // this region is one session's screen, so an unscoped read put every run the machine
            // had ever done under a conversation that had fired none — and three old failures
            // opened the section by themselves.
            panel_html(
                plan.as_ref(),
                &tasks,
                &queued,
                &children,
                &flares,
                eclipse_core::panel::Scope::Session(Some(&id)),
            )
        }
        _ => "<div id=\"panel\" hidden></div>".to_string(),
    };
    let page = fill(
        INDEX_HTML,
        &[
            ("PALETTE", palette_css()),
            ("CSRF", escape_html(&csrf)),
            ("MODEL", escape_html(model)),
            ("EFFORT", escape_html(&effort)),
            ("EFFORT_DETAIL", escape_html(&effort_detail)),
            (
                "EFFORT_CLASS",
                if effort_session { "session" } else { "" }.to_string(),
            ),
            // `#285`: the switch is the server's, so a reload shows the truth rather than
            // forgetting a mode that is still in force. `hidden` is the off state.
            (
                "YOLO_ATTR",
                if st.yolo.on() { "" } else { "hidden" }.to_string(),
            ),
            (
                "YOLO_DETAIL",
                escape_html(&eclipse_core::yolo::announce(st.yolo.on())),
            ),
            // `#340`: `[cli] approval = "smart"` — a mode in which the aux route settles some
            // calls without a card. Same rule as `/yolo` (#285): a mode that decides without
            // asking is on the row, in the alert colour, before the first call it decides.
            ("JUDGE_ATTR", if judged { "" } else { "hidden" }.to_string()),
            ("VERSION", env!("CARGO_PKG_VERSION").to_string()),
            // The composer's "is this paste big" threshold is `eclipse_core::paste`'s, not a
            // number typed into the page: the terminal and the dashboard follow one rule (#220).
            (
                "PASTE_LIMIT",
                eclipse_core::paste::PASTE_INLINE_LIMIT.to_string(),
            ),
            ("STATUS", escape_html(status)),
            ("SESSIONS", sessions),
            // `#509`: empty for a config with no bots, which is the whole of "the Sessions tab is
            // unchanged for someone who has none". The count is the declaration's, not the store's:
            // a bot that has never spoken is still a bot the sidebar should offer.
            (
                "BOTS_BUTTON",
                if bots.is_empty() {
                    String::new()
                } else {
                    format!(
                        "  <button id=\"bots\" type=\"button\" aria-expanded=\"false\" \
title=\"the bots this config declared — open one and talk to it in its own conversation\">bots ({})</button>",
                        bots.declared().count()
                    )
                },
            ),
            (
                "BOTS_PANE",
                if bots.is_empty() { "" } else { BOTS_PANE }.to_string(),
            ),
            // `#171`: the same rule, from the store rather than from the config — a run exists or
            // it does not, and a person who has never fanned one out gets no button and no pane.
            (
                "FLARES_BUTTON",
                if has_flares {
                    "  <button id=\"flares\" type=\"button\" aria-expanded=\"false\" \
title=\"the flare runs this install has started — one task split across N read-only agents\">flares</button>"
                        .to_string()
                } else {
                    String::new()
                },
            ),
            (
                "FLARES_PANE",
                if has_flares { FLARES_PANE } else { "" }.to_string(),
            ),
            // `#713`: the button is in the document either way and says `hidden` while the registry
            // is empty — a run can start while the page is open, so a button that had to be written
            // into existence would leave the first run invisible until a reload. The count is the
            // server's, at the moment of the request; the client refreshes it.
            (
                "TASKS_BUTTON",
                if task_count == 0 {
                    "  <button id=\"tasks\" type=\"button\" aria-expanded=\"false\" hidden \
title=\"background runs: start one with /bg in a terminal, watch it and stop it here\">background</button>"
                        .to_string()
                } else {
                    format!(
                        "  <button id=\"tasks\" type=\"button\" aria-expanded=\"false\" \
title=\"background runs: start one with /bg in a terminal, watch it and stop it here\">background ({task_count})</button>"
                    )
                },
            ),
            ("TASKS_PANE", TASKS_PANE.to_string()),
            // `#723`: the panel above the composer, for the session the URL names. The client
            // repaints it from `/api/sessions/:id/activity`; this is what a reload shows before a
            // line of script has run, and what a reader with no session gets: nothing.
            ("PANEL", panel),
        ],
    );
    Html(page)
}

/// One substitution pass over the page template (#579).
///
/// Only the template is scanned: when a `{{NAME}}` is met the matching value is copied out and the
/// scan resumes after it, so text that a value contains can never be read as a placeholder. A name
/// with no value is left in place — a page with a visible `{{…}}` is a bug someone can see, and a
/// blank is a bug nobody finds.
fn fill(template: &str, values: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let Some(close) = after.find("}}") else {
            out.push_str(&rest[open..]);
            return out;
        };
        let name = &after[..close];
        match values.iter().find(|(key, _)| *key == name) {
            Some((_, value)) => out.push_str(value),
            None => out.push_str(&rest[open..open + 2 + close + 2]),
        }
        rest = &after[close + 2..];
    }
    out.push_str(rest);
    out
}

/// `GET /logo.svg` — the mark, in the palette's colours.
async fn logo() -> impl IntoResponse {
    (
        [
            ("content-type", "image/svg+xml; charset=utf-8"),
            ("cache-control", "public, max-age=3600"),
        ],
        mark_svg(),
    )
}

/// `GET /favicon.ico` — the committed multi-size icon.
async fn favicon() -> impl IntoResponse {
    (
        [
            ("content-type", "image/x-icon"),
            ("cache-control", "public, max-age=3600"),
        ],
        FAVICON_ICO,
    )
}

/// A vendored terminal asset: the bytes, their type, and a one-year `immutable` cache.
///
/// The path carries no version — `VENDORED.md` beside the files does — so replacing one means
/// replacing the file and the recorded hash in the same commit, and a browser that had already
/// loaded it keeps the old bytes until its cache is cleared. That is the trade the plan asked
/// for in exchange for not re-sending 477 KB per page view; do not hand-edit a file under
/// `static/terminal/` and expect the change to arrive.
fn asset(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    (
        [
            ("content-type", content_type),
            ("cache-control", "public, max-age=31536000, immutable"),
        ],
        body,
    )
}

/// `GET /static/terminal/xterm.js` — the renderer, `@xterm/xterm` 6.0.0.
async fn xterm_js() -> impl IntoResponse {
    asset("text/javascript; charset=utf-8", XTERM_JS)
}

/// `GET /static/terminal/xterm.css` — the renderer's stylesheet.
async fn xterm_css() -> impl IntoResponse {
    asset("text/css; charset=utf-8", XTERM_CSS)
}

/// `GET /static/terminal/addon-fit.js` — `@xterm/addon-fit` 0.11.0, which sizes the grid to the
/// pane. Without it the terminal is 80x24 whatever shape the drawer is.
async fn addon_fit_js() -> impl IntoResponse {
    asset("text/javascript; charset=utf-8", ADDON_FIT_JS)
}

/// `GET /api/status` — what this gateway is, and what is attached to it (`#1324`).
///
/// Signed-in only, for the reason `#425` gave `/healthz`: the lane names and the sentences they
/// carry describe what this machine is doing. An anonymous caller gets the one word a probe needs,
/// which is what `/healthz` already answers.
///
/// Every number here is something the process already knows. Uptime is its own clock; `restarts`
/// is what systemd said at startup (`status::restarts_from_systemd`), `null` when there was no unit
/// to ask; a lane is its thread's own last word. Nothing is probed per request.
async fn gateway_status(
    State(st): State<Shared>,
    headers: axum::http::HeaderMap,
) -> Json<serde_json::Value> {
    if !is_logged_in(&st, &headers) {
        return Json(json!({"status": "ok"}));
    }
    let life = st.life();
    let url = life.url();
    let endpoints = if url.is_empty() {
        Vec::new()
    } else {
        vec![
            json!({"kind": "dashboard", "url": url, "live": true}),
            json!({"kind": "api", "url": format!("{}v1/chat/completions", url), "live": true}),
        ]
    };
    let lanes: Vec<serde_json::Value> = st
        .lanes()
        .get()
        .into_iter()
        .map(|lane| {
            json!({
                "lane": lane.lane,
                "bots": lane.bots,
                "state": lane.state,
                "last_poll_ms": lane.last_poll_ms,
                "error": lane.error,
            })
        })
        .collect();
    Json(json!({
        "pid": life.pid,
        "version": env!("CARGO_PKG_VERSION"),
        "started_at_ms": life.started_ms(),
        "uptime_secs": life.uptime_secs(),
        // `null` and `0` are different answers: nobody could tell me, versus nothing restarted.
        "restarts": {"count": life.restarts(), "from": if life.restarts().is_some() { "systemd" } else { "unknown" }},
        "endpoints": endpoints,
        "lanes": lanes,
    }))
}

/// `GET /healthz` — up, or a full report to the person who is signed in.
///
/// The route is unauthenticated because a health probe has no cookie and a dead dashboard still has
/// to say it is dead. It used to answer the whole report to anyone: the version, whether a provider
/// is configured, when the model was last reachable, and the *names of failing cron jobs* — which
/// are a description of what the machine is doing and, for a job named after the thing it backs up,
/// of what it holds (`#425`). Now the public answer is the one word a probe needs, and the detail
/// is behind the cookie the dashboard already has.
async fn health(
    State(st): State<Shared>,
    headers: axum::http::HeaderMap,
) -> Json<serde_json::Value> {
    if !is_logged_in(&st, &headers) {
        return Json(json!({"status": "ok"}));
    }
    let model_probe = (*st.model_probe.lock().unwrap_or_else(|e| e.into_inner()))
        .map(|(when, ok)| json!({"reachable": ok, "at_secs_ago": when.elapsed().as_secs()}));
    let cron_root = st.cron_root.clone();
    let cron = match blocking(move || {
        cron_root.and_then(|root| eclipse_core::cron::load_state(&root).ok())
    })
    .await
    .flatten()
    {
        Some(state) => {
            let failed: Vec<&str> = state
                .jobs
                .iter()
                .filter(|(_, j)| j.last_outcome.as_deref() == Some("failed"))
                .map(|(name, _)| name.as_str())
                .collect();
            let last_tick = state.jobs.values().filter_map(|j| j.last_started_ms).max();
            Some(json!({
                "failed_jobs": failed,
                "last_tick_ms": last_tick,
            }))
        }
        None => None,
    };
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "configured": st.agent().is_some(),
        "model_reachable": model_probe,
        "cron": cron,
    }))
}

/// `GET /api/update` — what the install has and what the newest answer is, compared on the same
/// rule the CLI uses. Read-only by design: a badge is not an upgrade button, and the network
/// check belongs to the gateway's schedule rather than to a page load (three open tabs would
/// otherwise ask GitHub three times).
async fn update_state(State(st): State<Shared>) -> Json<eclipse_core::update::Snapshot> {
    let Some(watch) = st.update.clone() else {
        return Json(eclipse_core::update::Snapshot::default());
    };
    let now = eclipse_core::session::now_ms() / 1000;
    match blocking(move || watch.snapshot(now)).await {
        Some(snapshot) => Json(snapshot),
        None => Json(eclipse_core::update::Snapshot::default()),
    }
}

/// `GET /api/sessions` — the sidebar's list, and the same one `sessions list` prints.
///
/// `?archived=1` adds the filed-away rows, marked, which is the `--archived` flag on the command
/// line: one store call either way, so the page cannot order the rows differently (`#240`).
async fn list_sessions(State(st): State<Shared>, Query(list): Query<ListQuery>) -> Response {
    let store = st.store.clone();
    let all = list.archived.unwrap_or(0) != 0;
    let Some(listed) = blocking(move || {
        if all {
            store.list_all_with_archived()
        } else {
            store.list_all()
        }
    })
    .await
    else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response();
    };
    match listed {
        Ok(list) => Json(
            list.into_iter()
                .map(|s| {
                    json!({
                        "id": s.id, "messages": s.messages, "updated_ms": s.updated_ms,
                        "preview": s.preview, "title": s.title, "pinned": s.pinned,
                        "archived": s.archived,
                        // `#344`: what the last turn cost, so the row the reader clicks already
                        // knows it. Null for a session that has never finished a turn, which the
                        // page draws as `--` rather than as a zero.
                        "cost": s.cost,
                        // `#1494`: where the row came from, so the sidebar can badge a lane's
                        // conversation instead of filtering it out. `native` needs no badge.
                        "origin": s.origin,
                        "subagent": s.subagent().map(|o| json!({"parent": o.parent, "route": o.route})),
                    })
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The sidebar's own query string: `archived=1` is the filter, absent is the list.
#[derive(Deserialize)]
struct ListQuery {
    archived: Option<u8>,
}

/// `GET /api/boot?session=<id>` — what the dashboard opens on a fresh boot (`#643`).
///
/// The order is the same one the sidebar draws, because a page that opened the newest session
/// and then painted a different first row would contradict the order it claims to follow. That is
/// `list_all` (`#1524`): the sidebar draws the lanes' conversations too (`#1494`), so a boot that
/// read the human-only `list` opened an older transcript — or a blank pane — while the row
/// highlighted at the top was the bot's.
///
/// 1. A URL naming a session opens it. An archived one is still replayed — the URL is a
///    bookmark to that session, not a filter on the list.
/// 2. A URL naming a session that is gone (deleted, pruned, never existed) is answered with
///    the newest row and `stale: true`, so the page can say so once instead of showing a blank.
/// 3. No `session` at all is a fresh visit: the newest row, or a blank one when the store has
///    none. The blank one is what `+ New session` leaves behind, so a reload after starting a
///    new session lands on the same blank pane instead of jumping to a session the reader
///    just left.
async fn boot_page(State(st): State<Shared>, Query(q): Query<BootQuery>) -> Response {
    let store = st.store.clone();
    let asked = q.session.as_deref().map(str::trim).map(str::to_string);
    let Some(decided) = blocking(
        move || -> Result<(Option<String>, bool), eclipse_core::Error> {
            let decided = match asked {
                Some(id) if !id.is_empty() => {
                    if store.exists(&id) {
                        (Some(id), false)
                    } else {
                        (store.list_all()?.first().map(|s| s.id.clone()), true)
                    }
                }
                // An empty value is the blank one `+ New session` leaves behind — not a stale one.
                Some(_) => (None, false),
                None => (store.list_all()?.first().map(|s| s.id.clone()), false),
            };
            Ok(decided)
        },
    )
    .await
    else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response();
    };
    match decided {
        Ok((session_id, stale)) => Json(json!({
            "session_id": session_id,
            "stale": stale,
        }))
        .into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The boot query string: `session` absent is a fresh visit, `session=` empty is the blank one,
/// anything else names a session.
#[derive(Deserialize)]
struct BootQuery {
    session: Option<String>,
}

/// `GET /api/bots` — the Bots tab (`#509`).
///
/// One row per declared identity: where it lives (its lane), when it last spoke, how much it says
/// it has said. The conversation data comes from the same listing the sidebar reads — `list_bots`
/// is a grouping over it, not a second query — so the two cannot disagree about which session is
/// the bot's newest or when it changed.
async fn list_bots(State(st): State<Shared>) -> Response {
    let store = st.store.clone();
    let conversations = match blocking(move || store.list_bots()).await {
        Some(Ok(list)) => list,
        Some(Err(e)) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
        None => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the store did not answer",
            )
            .into_response()
        }
    };
    let bots = st.bots();
    let rows: Vec<serde_json::Value> = bots
        .declared()
        .map(|(name, bot)| {
            let live = conversations.iter().find(|c| c.name == name);
            // A declared bot whose agent did not build is still a row: the declaration is real,
            // and the reason it cannot answer is the one thing the tab has to say. Silence here
            // would read as a bot that works and never speaks.
            let problem = match bots.agent(name) {
                Some(Err(why)) => serde_json::Value::String(why.clone()),
                _ => serde_json::Value::Null,
            };
            json!({
                "name": name,
                "lane": bot.adapter.clone().unwrap_or_else(|| "web".to_string()),
                "sessions": live.map(|c| c.sessions).unwrap_or(0),
                "messages": live.map(|c| c.messages).unwrap_or(0),
                "last_session": live.map(|c| c.last_session.clone()),
                "last_activity_ms": live.map(|c| c.last_activity_ms).unwrap_or(0),
                "archived": live.map(|c| c.archived).unwrap_or(false),
                "problem": problem,
            })
        })
        .collect();
    Json(rows).into_response()
}

/// `POST /api/bots/<name>/open` — **the conversation this bot already has, never a new one**
/// (`#1494`).
///
/// Before the front decided who answers, this minted the bot's conversation and the page sent into
/// it, so the turn was the bot's. The dashboard answers what it opens now: a conversation minted
/// here would be an empty row nobody ever talks in — and the tab had been leaving one behind on
/// every click. So this reads, answers `null` when the bot has no conversation yet, and the page
/// says where one comes from.
async fn open_bot(State(st): State<Shared>, Path(name): Path<String>) -> Response {
    let bots = st.bots();
    if !bots.declares(&name) {
        return error(
            StatusCode::NOT_FOUND,
            format!("no bot `{name}` is declared"),
        )
        .into_response();
    }
    if let Some(Err(why)) = bots.agent(&name) {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("bot `{name}` cannot run: {why}"),
        )
        .into_response();
    }
    drop(bots);
    let store = st.store.clone();
    let wanted = name.clone();
    let found = blocking(move || store.bot_conversation(&wanted)).await;
    match found {
        Some(Ok(Some(session_id))) => {
            Json(json!({ "name": name, "session_id": session_id })).into_response()
        }
        Some(Ok(None)) => Json(json!({
            "name": name,
            "session_id": null,
            "why": format!(
                "`{name}` has no conversation yet — it starts one on its first message in the lane"
            ),
        }))
        .into_response(),
        Some(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response(),
    }
}

/// `POST /api/bots/<name>/rename` — name the bot's live conversation.
///
/// It is the session's own `rename`, with a `TitleSource::User` that no later naming call may take
/// back. The bot's *identity* is its key in `[bots]` and is not renamed from a page: a name the
/// config did not choose is a bot nothing addresses.
async fn rename_bot(
    State(st): State<Shared>,
    Path(name): Path<String>,
    Json(body): Json<RenameBody>,
) -> Response {
    if !st.bots().declares(&name) {
        return error(
            StatusCode::NOT_FOUND,
            format!("no bot `{name}` is declared"),
        )
        .into_response();
    }
    let title = body.title.trim().to_string();
    if title.is_empty() {
        return error(StatusCode::BAD_REQUEST, "title is empty").into_response();
    }
    let store = st.store.clone();
    let wanted = name.clone();
    let named = title.clone();
    let renamed = blocking(move || {
        // `#1494`: no conversation, no title. Minting one here would be an empty row nobody talks
        // in — the same lie the open button told.
        let Some(id) = store.bot_conversation(&wanted)? else {
            return Ok(None);
        };
        store.set_title(&id, &named, eclipse_core::session::TitleSource::User)?;
        Ok::<_, eclipse_core::Error>(Some(id))
    })
    .await;
    match renamed {
        Some(Ok(Some(_))) => Json(json!({ "name": name, "title": title })).into_response(),
        Some(Ok(None)) => error(
            StatusCode::CONFLICT,
            format!("`{name}` has no conversation to name yet"),
        )
        .into_response(),
        Some(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response(),
    }
}

/// `POST /api/bots/<name>/clear` — file the bot's conversation away and leave the lane to start the
/// next one.
///
/// Archived rather than deleted, the same rule a session's own archive follows (`#240`): the
/// transcript stays in the archive and in a search that asks for bots, and the tab's count still
/// says how many conversations there have been. The bot keeps its identity — only the words go.
///
/// `#1494`: it no longer opens the fresh conversation itself. A row with no messages is not a
/// conversation, it is an empty line in the tab, and the bot would have started one at its next
/// message anyway.
async fn clear_bot(State(st): State<Shared>, Path(name): Path<String>) -> Response {
    if !st.bots().declares(&name) {
        return error(
            StatusCode::NOT_FOUND,
            format!("no bot `{name}` is declared"),
        )
        .into_response();
    }
    let store = st.store.clone();
    let wanted = name.clone();
    let cleared = blocking(move || {
        let mut filed = 0usize;
        for id in store.bot_sessions(&wanted)? {
            store.set_archived(&id, true)?;
            filed += 1;
        }
        Ok::<_, eclipse_core::Error>(filed)
    })
    .await;
    match cleared {
        Some(Ok(filed)) => Json(json!({ "name": name, "archived": filed })).into_response(),
        Some(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response(),
    }
}

/// `GET /api/bots/<name>/prompt` — what makes this bot itself, as the file says it now (`#509`).
///
/// The instructions are re-read from disk rather than remembered from startup: a page that shows
/// the prompt the process was built with would be showing history the moment someone edits the
/// file, and this pane exists to answer "who is this bot" as it is.
async fn bot_prompt(State(st): State<Shared>, Path(name): Path<String>) -> Response {
    let bots = st.bots();
    let Some((bot, ..)) = bots
        .declared()
        .find(|(declared, _)| *declared == name)
        .map(|(n, b)| (b.clone(), n))
    else {
        return error(
            StatusCode::NOT_FOUND,
            format!("no bot `{name}` is declared"),
        )
        .into_response();
    };
    let env: eclipse_core::config::EnvFn = &eclipse_core::config::process_env;
    let read = bot
        .instructions
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(|declared| {
            let Some(path) = st
                .reload_config()
                .ok()
                .and_then(|cfg| cfg.bot_file(env, declared))
            else {
                return (
                    None,
                    format!("cannot resolve `instructions = {declared:?}`"),
                );
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => (Some((path, text)), String::new()),
                Err(e) => (None, format!("cannot read {}: {e}", path.display())),
            }
        });
    let (instructions, why) = match read {
        Some((Some((path, text)), _)) => (
            json!({ "path": path.display().to_string(), "body": text }),
            String::new(),
        ),
        Some((None, why)) => (serde_json::Value::Null, why),
        None => (serde_json::Value::Null, String::new()),
    };
    let memory = st
        .reload_config()
        .ok()
        .and_then(|cfg| cfg.bot_memory(env, &name, &bot))
        .map(|p| p.display().to_string());
    Json(json!({
        "name": name,
        "instructions": instructions,
        "skills": bot.skills,
        "memory": memory,
        "adapter": bot.adapter,
        "problem": match bots.agent(&name) { Some(Err(why)) => json!(why), _ => serde_json::Value::Null },
        "why": why,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------------------------
// Flares: the run ledger, read by the tab (`#171`)
// ---------------------------------------------------------------------------------------------

/// One run, as `GET /api/flares` and `GET /api/flares/<run>` hand it over.
///
/// The keys carry the store's own names. Two are decided here and only here: `running` spells out
/// `!finished()`, so the page never has to derive a state word from a timestamp, and a token count
/// the run never reported stays `null` rather than becoming `0` — the page prints `?` for it, the
/// same thing `count_tokens` prints on the command line. A zero here would read as "it was free".
fn flare_json(run: &FlareRunRow) -> serde_json::Value {
    json!({
        "id": run.id,
        "task": run.task,
        "state": run.state,
        "routes": run.routes,
        "jobs": run.jobs,
        "parent": run.parent,
        "started_ms": run.started_ms,
        "finished_ms": run.finished_ms,
        "prompt_tokens": run.prompt_tokens,
        "completion_tokens": run.completion_tokens,
        "iterations": run.iterations,
        "running": !run.finished(),
    })
}

/// One child of a run, as the pane's expansion draws it.
///
/// `session_id` is `null` for a **dropped** child: it never started, so it has no transcript to
/// open and no cost to show, and `why` is the line it ended with. The page prints that reason in
/// the row rather than leaving it blank — "never ran" and "ran for nothing" are different facts
/// and a blank says neither.
fn flare_job_json(job: &FlareJobRow) -> serde_json::Value {
    json!({
        "n": job.n,
        "route": job.route,
        "session_id": job.session_id,
        "state": job.state,
        "prompt_tokens": job.prompt_tokens,
        "completion_tokens": job.completion_tokens,
        "iterations": job.iterations,
        "why": job.why,
    })
}

/// The list's own query string: how many runs back to go. The store clamps it to 1..=200, so a
/// wild number is a shorter list rather than an error.
#[derive(Deserialize)]
struct FlaresQuery {
    limit: Option<usize>,
}

/// `GET /api/live` — which sessions a live process holds right now (`#1595`).
///
/// The answer is the kernel's, not a timestamp's. Every run takes an exclusive `flock` on
/// `<state>/sessions/<id>.lock` for the whole turn and writes `pid N` into it, so a run started in a
/// terminal, by `/bg`, by a cron tick, by a bot lane or in another tab is visible the moment its
/// process exists — and gone the moment it does not, `SIGKILL` included, because the lock goes with
/// the descriptor. `session::held_locks` is that read, through the kernel; this route only puts it
/// on the wire. Nothing is written, nothing is added to the hot path, and no schema changes: a lock
/// the store already takes is the whole feature.
///
/// Read on the blocking pool: one `readdir` and one non-blocking `flock` per file, on a directory
/// that may be a network filesystem — the same reason `list_tasks` is blocking.
async fn live_sessions(State(st): State<Shared>) -> Response {
    let dir = st.store.dir().to_path_buf();
    match blocking(move || eclipse_core::session::held_locks(&dir)).await {
        Some(held) => Json(json!(held
            .into_iter()
            .map(|h| json!({ "id": h.id, "holder": h.holder }))
            .collect::<Vec<_>>()))
        .into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the session locks did not answer",
        )
        .into_response(),
    }
}

/// `GET /api/tasks` — the background runs, as every surface draws them (`#713`).
///
/// The rows come from `Registry::rows`, the same call the interface's panel and the REPL's table
/// make, so the page cannot name a different state for the same entry. The registry is read on the
/// blocking pool: it is a directory of small files on a network filesystem, and a resolve must not
/// stall the runtime that serves every other request.
async fn list_tasks(State(st): State<Shared>) -> Response {
    let Some(root) = st.task_root.clone() else {
        return Json(json!([])).into_response();
    };
    match blocking(move || eclipse_core::tasks::Registry::new(root).rows()).await {
        Some(rows) => Json(json!(rows)).into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the registry did not answer",
        )
        .into_response(),
    }
}

/// `POST /api/tasks/<session>/kill` — the stop control on a row (`#713`).
///
/// The path says `kill` and not `stop` because `stop` is a command (`/stop` cancels the turn the
/// page is running), and the page must not spell a command name: #282's rule, and the reason the
/// two verbs are different things. It sends `SIGTERM`, the same signal `kill <pid>` sends.
///
/// It sends `SIGTERM` and answers with the row as it now stands. The row still reads what the child
/// last wrote: it says `stopped` when the child writes that, not when the button was clicked, which
/// is why the answer is the registry's own state and not an optimistic `stopped`. A signal the
/// kernel refused is a **409** carrying the reason, because that is a fact the person needs.
async fn stop_task(State(st): State<Shared>, Path(session): Path<String>) -> Response {
    let Some(root) = st.task_root.clone() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "no task registry here").into_response();
    };
    let wanted = session.clone();
    let outcome = blocking(move || {
        let registry = eclipse_core::tasks::Registry::new(root);
        let stopped = registry.stop(&wanted);
        (stopped, registry.rows())
    })
    .await;
    let Some((stopped, rows)) = outcome else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the registry did not answer",
        )
        .into_response();
    };
    let row = rows.into_iter().find(|r| r.session == session);
    match stopped {
        eclipse_core::tasks::Stopped::Unknown => {
            error(StatusCode::NOT_FOUND, format!("no task `{session}`")).into_response()
        }
        eclipse_core::tasks::Stopped::Refused(why) => {
            error(StatusCode::CONFLICT, why).into_response()
        }
        eclipse_core::tasks::Stopped::Signalled { pid } => {
            Json(json!({ "signalled": pid, "task": row })).into_response()
        }
        // Already finished: nothing to signal, and the row says what really happened.
        eclipse_core::tasks::Stopped::AlreadySettled => {
            Json(json!({ "signalled": null, "task": row })).into_response()
        }
    }
}

/// `GET /api/flares` — the Flares tab's listing (`#171`).
///
/// Newest first, from `flare_runs` — the same call `eclipse flares list` makes, so the pane and the
/// terminal cannot disagree about the order or about what a row says. A dashboard session that
/// started a run and a run started from a shell appear in the same list, because the ledger is the
/// store's and not the process's.
async fn list_flares(State(st): State<Shared>, Query(q): Query<FlaresQuery>) -> Response {
    let limit = q.limit.unwrap_or(50);
    let store = st.store.clone();
    match blocking(move || store.flare_runs(limit)).await {
        Some(Ok(runs)) => Json(
            runs.iter()
                .map(flare_json)
                .collect::<Vec<serde_json::Value>>(),
        )
        .into_response(),
        Some(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response(),
    }
}

/// `GET /api/flares/<run>` — one run and its children, in the order the lead asked for them.
///
/// The children come from `flare_run`, which reads `flare_jobs`: that is the ledger's own record of
/// how each child ended, so a run that was cancelled part-way lists fewer children than it planned
/// and says so with the ones it has. `flares_of` is deliberately not used here — it answers with
/// sessions, and a dropped child has none, which is exactly the row this pane must not lose.
async fn read_flare(State(st): State<Shared>, Path(run): Path<String>) -> Response {
    let store = st.store.clone();
    let wanted = run.clone();
    match blocking(move || store.flare_run(&wanted)).await {
        Some(Ok(Some((row, jobs)))) => {
            let jobs: Vec<serde_json::Value> = jobs.iter().map(flare_job_json).collect();
            Json(json!({ "run": flare_json(&row), "jobs": jobs })).into_response()
        }
        Some(Ok(None)) => {
            error(StatusCode::NOT_FOUND, format!("no flare run `{run}`")).into_response()
        }
        Some(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response(),
    }
}

/// `POST /api/flares/<run>/cancel` — the flag `eclipse flares cancel` sets (`#171`).
///
/// It asks rather than stops: the run checks between children, so a queued flare is dropped before
/// it starts and a running one ends at its next boundary. Saying that in the answer is the point —
/// a page that reported "cancelled" over a child that is still reading files would be lying about
/// what the flag does.
async fn cancel_flare(State(st): State<Shared>, Path(run): Path<String>) -> Response {
    let store = st.store.clone();
    let wanted = run.clone();
    match blocking(move || store.cancel_flare_run(&wanted)).await {
        Some(Ok(CancelRun::Requested)) => Json(json!({
            "run": run,
            "cancel_requested": true,
            "note": "cancel requested: queued flares are dropped, running ones stop at their next boundary",
        }))
        .into_response(),
        // `#1216`: a run that has ended is not a run that is missing.
        Some(Ok(CancelRun::Settled)) => error(
            StatusCode::CONFLICT,
            format!("flare run `{run}` has already finished"),
        )
        .into_response(),
        Some(Ok(CancelRun::Unknown)) => {
            error(StatusCode::NOT_FOUND, format!("no flare run `{run}`")).into_response()
        }
        Some(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response(),
    }
}

/// `GET /api/search?q=term&limit=N` — the sidebar's find box.
///
/// [`eclipse_core::session::SessionStore::search`] answers per *message*, because that is what the
/// index holds; the sidebar wants the session's name next to each snippet, so the titles come from
/// one `list()` call and are joined here rather than by a query per hit. An empty query returns
/// nothing at all: a find box that answers "everything" on every keystroke is unusable.
async fn search_sessions(State(st): State<Shared>, Query(find): Query<Find>) -> Response {
    let term = find.q.unwrap_or_default();
    let term = term.trim();
    if term.is_empty() {
        return Json(Vec::<serde_json::Value>::new()).into_response();
    }
    let limit = find.limit.unwrap_or(20).clamp(1, 100);
    let store = st.store.clone();
    let term = term.to_string();
    let Some(found) = blocking(move || {
        let hits = store.search(&term, limit);
        // The titles come from one listing rather than a query per hit; inside the same closure,
        // so the two cannot straddle a write and disagree about which sessions exist.
        let named: HashMap<String, (Option<String>, u64)> = store
            // `#581`: `search` includes archived rows and `list` does not, so every archived hit
            // was looked up in a listing that had already dropped it and rendered as a raw id.
            .list_with_archived()
            .map(|list| {
                list.into_iter()
                    .map(|s| (s.id, (s.title, s.updated_ms)))
                    .collect()
            })
            .unwrap_or_default();
        (hits, named)
    })
    .await
    else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response();
    };
    let (hits, named) = found;
    let hits = match hits {
        Ok(hits) => hits,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    Json(
        hits.into_iter()
            .map(|h| {
                let (title, updated_ms) = named.get(&h.session_id).cloned().unwrap_or((None, 0));
                json!({
                    "session_id": h.session_id,
                    "seq": h.seq,
                    "at_ms": h.at_ms,
                    "role": h.role,
                    "snippet": h.snippet,
                    "title": title,
                    "updated_ms": updated_ms,
                })
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// `GET /api/providers` — the provider step of the dashboard's model menu (`#641`, `#718`).
///
/// One row per *endpoint*: [`eclipse_core::router::providers`] groups the list by `base_url`, and
/// that list is `providers_all` — the chain first, then every route declared beside it — which is
/// the same call the interface's own provider step makes, so the two surfaces cannot disagree
/// about names, count or order. Before `#959` this read `providers()`, which is the chain alone,
/// and a declared off-chain route was missing here while `/model` listed it. A `fallback` hop on an endpoint that is already listed adds a lane, not
/// a row — two rows for one box is a step that asks which of two identical answers to use.
/// `reachable` is a TCP connect with a short bound: the question is whether anything answers on
/// that address, not whether the key is right, and a dead endpoint is a fact the picker should
/// show before a turn finds it.
/// One row of `GET /api/providers`. The address goes through `redact_url_userinfo` like every
/// other `base_url` the page is handed (`#1039`): `ProviderInfo::endpoint` is "the address itself, as
/// the configuration spells it", and the same value was masked by `/api/routes` and the route test's
/// errors while this endpoint copied it whole — one handler careful, one not, is how a credential in
/// a response body becomes a credential on screen with the next commit.
fn provider_row(p: &eclipse_core::router::ProviderInfo, reachable: bool) -> serde_json::Value {
    json!({
        // `name` is what a click sends; `label` is what the row says (`#735`). They are the same
        // word until `[provider] name` gives the first route another one.
        "name": p.name,
        "label": p.label,
        "base_url": redact_url_userinfo(&p.endpoint),
        "lanes": p.lanes,
        "reachable": reachable,
    })
}

async fn list_providers(State(st): State<Shared>) -> Response {
    let Some(agent) = st.agent() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, unconfigured(&st)).into_response();
    };
    let listed = agent.providers_all();
    // One 400 ms probe per dead endpoint, one after another, is what the menu waited for (`#775`).
    // They do not depend on each other, so they are asked together and zipped back in order.
    let reached: Vec<bool> =
        futures_util::future::join_all(listed.iter().map(|p| reachable(&p.endpoint))).await;
    let mut rows = Vec::with_capacity(listed.len());
    for (p, up) in listed.iter().zip(reached) {
        rows.push(provider_row(p, up));
    }
    Json(json!({
        // The lane the next turn starts on — the pin, or the first route while nothing is pinned.
        // Never a model name: two lanes on one endpoint can serve the same model, and the row that
        // happens to come first must not wear the word (`#718`).
        "current": agent
            .pinned_route()
            .or_else(|| agent.route_infos_all().first().map(|r| r.name.clone())),
        "providers": rows,
    }))
    .into_response()
}

#[derive(Debug, Default, serde::Deserialize)]
struct ModelsQuery {
    route: Option<String>,
}

/// Whether anything answers on the host and port `endpoint` names. The connect runs on the
/// blocking pool: a `base_url` may be a name that needs DNS, and a resolver must not stall the
/// runtime that serves every other request.
async fn reachable(endpoint: &str) -> bool {
    let Some(addr) = endpoint_addr(endpoint) else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        use std::net::{TcpStream, ToSocketAddrs};
        let Ok(addrs) = addr.to_socket_addrs() else {
            return false;
        };
        addrs
            .into_iter()
            .any(|a| TcpStream::connect_timeout(&a, std::time::Duration::from_millis(400)).is_ok())
    })
    .await
    .unwrap_or(false)
}

/// `http://127.0.0.1:8080/v1` → `127.0.0.1:8080`. The port defaults by scheme, because a
/// `base_url` written as `https://ollama.com/v1` is the common case and means 443.
fn endpoint_addr(endpoint: &str) -> Option<String> {
    let (rest, default_port) = if let Some(rest) = endpoint.strip_prefix("http://") {
        (rest, 80)
    } else if let Some(rest) = endpoint.strip_prefix("https://") {
        (rest, 443)
    } else {
        (endpoint, 80)
    };
    let authority = rest.split('/').next().unwrap_or("").trim();
    if authority.is_empty() {
        return None;
    }
    Some(if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:{default_port}")
    })
}

/// `GET /api/commands` — the composer's `/` menu, as a render of the table (`#282`).
///
/// The page owns no names: this route and the server's parse read the same `COMMANDS`, so a row the
/// menu offers is a row `chat()` will run, and a verb this surface does not have cannot appear in
/// it. `label` is what the row shows (`/set <key> <value>` — the table's own spelling), `name` is
/// what completing it puts in the line.
async fn list_commands() -> Json<serde_json::Value> {
    use eclipse_core::commands::{Args, Command, Front, COMMANDS};
    let row = |c: &Command| {
        json!({
            "name": c.name,
            "aliases": c.aliases,
            "label": c.label(),
            "args": match c.args {
                Args::Shown(args) => json!(args),
                Args::None | Args::Unshown => serde_json::Value::Null,
            },
            "takes_arg": c.args.takes(),
            "help": c.help,
        })
    };
    Json(json!({
        "commands": COMMANDS
            .iter()
            .filter(|c| c.serves(Front::Web))
            .map(row)
            .collect::<Vec<_>>(),
    }))
}

/// `GET /api/models` — what the endpoint says it serves, for the header's picker.
///
/// The list comes from the provider (`GET <base_url>/models`), not from a config file, because a
/// name the endpoint does not serve cannot be asked for. `model` is what the next turn would use
/// (a runtime choice included) and `configured` what the file names, so the page can offer "back
/// to the configured one" only when the two differ.
///
/// An endpoint that answers with nothing usable gives an empty list; one that cannot be reached
/// gives 502 with the reason, because "no models" and "wrong address" are different problems and
/// the picker has to say which happened.
async fn list_models(State(st): State<Shared>, Query(q): Query<ModelsQuery>) -> Response {
    let Some(agent) = st.agent() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, unconfigured(&st)).into_response();
    };
    let route = q.route.filter(|r| !r.trim().is_empty());
    match agent.list_models_for(route.as_deref()).await {
        Ok(models) => Json(json!({
            "model": st.current_model(),
            "configured": st.configured_model(),
            "models": models,
        }))
        .into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct ModelChoice {
    /// The model the next turn should use. `null` goes back to the configured one; leaving the
    /// field out at all is a 400, so a malformed body cannot silently reset a choice.
    ///
    /// A plain `Option<String>` cannot tell those two apart — serde reads a null as "absent" —
    /// so the field is a double option and `some_option` keeps the null that arrived.
    #[serde(default, deserialize_with = "some_option")]
    model: Option<Option<String>>,
    /// The route to use for that model (#641). `None` keeps the route in force; a route is chosen
    /// before the model, because a model name is validated against the endpoint that will serve it.
    #[serde(default)]
    route: Option<String>,
}

/// `Option<String>` in, `Some(Option<String>)` out: a null that is present becomes `Some(None)`,
/// and the `default` above supplies the bare `None` for a field that never arrived.
fn some_option<'de, D>(d: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(d).map(Some)
}

/// Section order matching `eclipse-core`'s `SECTION_ORDER` (what `starter_config()` writes: the
/// sections a new install edits first, first). Any section present in `Config::settings()` not
/// listed here is appended in catalogue order so a future section is never dropped.
const SETTINGS_SECTION_ORDER: &[&str] = &[
    "provider",
    "agent",
    "tools",
    "checkpoints",
    "search",
    "flares",
    "sessions",
    "attachments",
    "context",
    "plugins",
    "cli",
    "web",
    "gateway",
    "update",
    "hooks",
    "user",
    "memory",
    "skills",
    "vision",
    "audio",
    "generation",
    "generation.image",
    "generation.video",
    "generation.music",
    "generation.gpu",
];

/// Non-numeric words a numeric setting accepts (`settings.rs`'s `word_default`/`UNLIMITED`).
/// Kept beside [`setting_json`] because `UNLIMITED` is private in `eclipse-core`.
fn setting_words(s: &eclipse_core::config::Setting) -> &'static [&'static str] {
    if s.section == "agent" && s.key == "max_iterations" {
        &[
            "unlimited",
            "none",
            "null",
            "inf",
            "infinite",
            "infinity",
            "∞",
        ]
    } else {
        &[]
    }
}

/// `GET /api/settings` — every key this build reads, its value, and whether it is the default.
///
/// Read from the file on each request, not from a copy taken at startup: the point of the page is
/// to change the file, and a page that shows yesterday's answer to that is worse than none.
async fn list_settings(State(st): State<Shared>) -> Response {
    match config_now(&st).await {
        Ok(cfg) => {
            let home = cfg.home(&eclipse_core::config::process_env);
            let path = st.write_path().map(|p| short_path(&p, home.as_deref()));
            let settings = cfg.settings();
            let mut section_order: Vec<String> = SETTINGS_SECTION_ORDER
                .iter()
                .filter(|sec| settings.iter().any(|s| s.section == **sec))
                .map(|s| (*s).to_string())
                .collect();
            for s in &settings {
                if !section_order.iter().any(|sec| sec == &s.section) {
                    section_order.push(s.section.clone());
                }
            }
            Json(json!({
                "profile": cfg.profile_name(),
                "path": path,
                "configured": st.agent().is_some(),
                "section_order": section_order,
                "settings": settings.iter().map(setting_json).collect::<Vec<_>>(),
            }))
            .into_response()
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// One row of the settings window (`#267`): what the key is, what it holds, what it would fall back
/// to, and enough of its type for the page to draw the right control — from the catalogue, never
/// from a list written in the page.
///
/// `value` is `null` both for secrets and when the file leaves an optional key unset (never the
/// literal string `"(not set)"`, which a form input would otherwise save back into the file).
fn setting_json(s: &eclipse_core::config::Setting) -> serde_json::Value {
    let optional = s.default.is_none() || (s.section == "provider" && s.key == "reasoning_effort");
    json!({
        "key": s.path(),
        "section": s.section,
        "value": if s.secret || s.value.is_none() {
            serde_json::Value::Null
        } else {
            json!(s.rendered())
        },
        "default": s.rendered_default(),
        "is_default": s.is_default(),
        "optional": optional,
        "secret": s.secret,
        "set": s.value.is_some(),
        "applies": s.applies.as_str(),
        // The type, so a `Bool` is a toggle and an `Integer` is a number field rather than both
        // being a text box that happens to be right.
        "kind": s.kind.as_str(),
        // What it does, from `eclipse_core::config::about`.
        "about": s.about,
        // One sentence describing the section this key belongs to, from `section_about`.
        "about_group": eclipse_core::config::section_about(&s.section),
        // The values a closed set accepts; empty when the key takes what it takes.
        "choices": s.choices,
        // Non-numeric spellings a numeric key accepts (e.g. `unlimited` for `max_iterations`).
        "words": setting_words(s),
    })
}

#[derive(Deserialize)]
struct SettingWrite {
    key: String,
    /// What the person typed, or `null` for "remove the key and let the default apply".
    ///
    /// A double option, for the reason `ModelChoice` is one: serde reads a null as "absent", so a
    /// plain `Option<String>` would quietly treat "reset this key" as "you forgot the value".
    /// Leaving the field out at all is a 400 — the same rule as `/api/model`.
    #[serde(default, deserialize_with = "some_option")]
    value: Option<Option<String>>,
}

/// `POST /api/settings` `{"key": "provider.model", "value": "qwen"}` — one key, proved before it
/// is written, then read back from disk to answer with what the file now says.
async fn write_setting(State(st): State<Shared>, Json(body): Json<SettingWrite>) -> Response {
    let Some(value) = body.value else {
        return error(
            StatusCode::BAD_REQUEST,
            "name a value: {\"value\": \"text\"} to set it, or {\"value\": null} to go back to the \
             default",
        )
        .into_response();
    };
    match apply_setting(&st, &body.key, value.as_deref()).await {
        Ok(setting) => Json(setting).into_response(),
        Err((code, why)) => error(code, why).into_response(),
    }
}

/// Write one key — the body of `POST /api/settings`, and what `/set <key> <value>` in the composer
/// runs (`#254`). Reads, rewrites and re-parses the file, so the answer is what the file now says
/// rather than what was asked for.
///
/// A write to a `NextRun` key rebuilds the live runtime ([`reload_runtime`]), so the words "the
/// next run uses it" mean the next message, not the next process; `web.*` and `gateway.*` keys
/// (`RestartProcess`) leave the running process alone and report that in `applies`.
///
/// All disk I/O runs on the blocking pool, or every other request waits behind this one.
pub(crate) async fn apply_setting(
    st: &AppState,
    key: &str,
    value: Option<&str>,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let Some(path) = st.write_path() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "this dashboard was started without a config file".to_string(),
        ));
    };
    // The base file, for the read-back: the loader reads base + overlay, so handing it the overlay
    // would overlay the same file twice and answer with something no run would load.
    let base = st.config_path.clone();
    let (key, value) = (key.to_string(), value.map(str::to_string));
    let edited_key = key.clone();
    // A free function rather than a clone of the state: the closure only needs the two fields
    // `reload_config` reads, and `AppState` is not `Clone` (it holds locks and a semaphore).
    let profile = st.profile.clone();
    // `#399`: one writer at a time. The whole read-edit-write is a single transaction over the file
    // — two of them overlapping means the second rewrites text it read before the first landed, and
    // one of the two settings is gone with no error anywhere.
    let writes = st.config_writes.clone();
    // Read, rewrite, re-parse: four trips to the same file, and the last one builds a whole config.
    // All of it on the blocking pool, or every other request waits behind this one.
    let written = blocking(
        move || -> Result<eclipse_core::config::Config, (StatusCode, String)> {
            let _one_writer = writes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // An overlay is written into existence by the first write that uses it, so a file that
            // is not there yet is empty text rather than an error (`config set` reads it the same
            // way).
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => {
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("{}: {e}", path.display()),
                    ))
                }
            };
            // `None` is `{"value": null}`: comment the line out, so the file reads what a default
            // file reads. `Some` is a value, read as TOML when it parses and as a string when it
            // does not — the rule `config set` follows, so the two cannot disagree.
            let typed = value
                .as_ref()
                .map(|raw| eclipse_core::config::parse_value(raw));
            // `#1008`: prove, then save. The page used to save first and put the old file back when
            // the load failed (`#998`), which is a window where every reload in this process fails
            // on a file nobody meant to write.
            //
            // An overlay is not a configuration on its own — the loader merges it over the base —
            // so an edit to one is proved by handing both texts to the loader, and an edit to the
            // base takes the profile's overlay from disk.
            let overlay = match &base {
                Some(base_path) if *base_path != path => Some(base_path.clone()),
                _ => None,
            };
            let base_text = overlay
                .as_ref()
                .map(|p| std::fs::read_to_string(p).unwrap_or_default());
            let (edited, cfg) =
                eclipse_core::config::set_and_prove(&text, &edited_key, typed.as_ref(), |edited| {
                    match &overlay {
                        None => eclipse_core::config::Config::load_with_text(
                            base.as_deref(),
                            profile.as_deref(),
                            edited,
                            None,
                            &eclipse_core::config::process_env,
                        ),
                        Some(_) => eclipse_core::config::Config::load_with_text(
                            base.as_deref(),
                            profile.as_deref(),
                            base_text.as_deref().unwrap_or_default(),
                            Some(edited),
                            &eclipse_core::config::process_env,
                        ),
                    }
                })
                .map_err(|why| (StatusCode::BAD_REQUEST, why))?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("{}: {e}", dir.display()),
                    )
                })?;
            }
            eclipse_core::config::save_config_text(&path, &edited)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok(cfg)
        },
    )
    .await;
    let Some(written) = written else {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "the write did not finish".to_string(),
        ));
    };
    match written {
        Ok(cfg) => match cfg.setting(&key) {
            Some(setting) => {
                let mut row = setting_json(&setting);
                if setting.applies == eclipse_core::config::Applies::NextRun {
                    if let Err(err) = reload_runtime(st, cfg).await {
                        if let Some(obj) = row.as_object_mut() {
                            obj.insert("reload_error".to_string(), json!(err));
                        }
                    }
                }
                Ok(row)
            }
            None => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("`{key}` is not in the file it was just written to"),
            )),
        },
        Err((code, why)) => Err((code, why)),
    }
}

/// One context file as the editor needs it (#268): where it is, what is in it, and what the prompt
/// will do with it.
fn context_json(
    e: &eclipse_core::context_files::Editable,
    home: Option<&std::path::Path>,
) -> serde_json::Value {
    json!({
        "name": e.which.id(),
        "file": e.file,
        "path": short_path(&e.path, home),
        "exists": e.exists,
        "error": e.error,
        "chars": e.chars,
        "kept": e.kept,
        "truncated": e.truncated(),
        "max_chars": e.max_chars,
        "own_budget": e.own_budget,
        "total": e.total,
        "total_budget": e.total_budget,
        "position": e.position,
        "others": e.others,
        "kind": match e.which {
            eclipse_core::context_files::Which::Memory => "memory",
            _ => "prose",
        },
        "text": e.text,
    })
}

/// `~`-shortened, the way `Status::workspace_short` spells the workspace, so the path a person reads
/// on the page is the path they would type in a terminal.
fn short_path(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    let shown = path.to_string_lossy().into_owned();
    match home {
        Some(home) => {
            let home = home.to_string_lossy();
            match shown.strip_prefix(home.as_ref()) {
                Some(rest) => format!("~{rest}"),
                None => shown,
            }
        }
        None => shown,
    }
}

/// `GET /api/context` — the three files, with their paths, their sizes and their budgets.
async fn list_context(State(st): State<Shared>) -> Response {
    let cfg = match config_now(&st).await {
        Ok(cfg) => cfg,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let home = cfg.home(&eclipse_core::config::process_env);
    let files = blocking(move || {
        eclipse_core::context_files::editable(&cfg, &eclipse_core::config::process_env)
    })
    .await;
    match files {
        Some(files) => Json(json!({
            "profile": st.profile.clone(),
            "files": files.iter().map(|e| context_json(e, home.as_deref())).collect::<Vec<_>>(),
        }))
        .into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the context files took too long to read",
        )
        .into_response(),
    }
}

#[derive(Deserialize)]
struct ContextWrite {
    /// One of `agent`, `user`, `memory` — an id from a closed set, never a path.
    name: String,
    text: String,
}

/// `POST /api/context` `{"name": "user", "text": "…"}` — write one file and answer with the row the
/// file now stands as.
///
/// The name is looked up in the loader's own list, so an unknown name, a path, or a traversing
/// string is a 400 before anything touches the disk. `MEMORY.md` goes through `Memory`, which takes
/// its lock and refuses a body past its budget rather than clipping it silently; the two prose files
/// are written temp-then-rename. Nothing here can name a file the prompt would not read.
async fn write_context(State(st): State<Shared>, Json(body): Json<ContextWrite>) -> Response {
    let Some(which) = eclipse_core::context_files::Which::from_id(&body.name) else {
        return error(
            StatusCode::BAD_REQUEST,
            format!(
                "name one of the three context files: \"agent\", \"user\" or \"memory\" — not {:?}",
                body.name
            ),
        )
        .into_response();
    };
    let cfg = match config_now(&st).await {
        Ok(cfg) => cfg,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let home = cfg.home(&eclipse_core::config::process_env);
    let text = body.text;
    let written = blocking(move || {
        eclipse_core::context_files::write_file(
            &cfg,
            &eclipse_core::config::process_env,
            which,
            &text,
        )
    })
    .await;
    match written {
        Some(Ok(row)) => Json(json!({
            "file": context_json(&row, home.as_deref()),
            // Said once, in the wording the settings window uses: a turn in flight keeps the prompt
            // it was built with.
            "applies": "the next run uses it",
        }))
        .into_response(),
        Some(Err(e)) => error(StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        // A panic in the writer must not be reported as a success.
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the write did not finish",
        )
        .into_response(),
    }
}

/// `POST /api/model` `{"model": "name"}` picks the model for the next turn, `{"model": null}`
/// goes back to the configured one. Nothing is written to the config file, and a run already in
/// flight keeps the provider it started with — the same rule `/model` follows in the terminal.
async fn choose_model(State(st): State<Shared>, Json(choice): Json<ModelChoice>) -> Response {
    let ModelChoice { model, route } = choice;
    let Some(choice) = model else {
        return error(
            StatusCode::BAD_REQUEST,
            "name a model: {\"model\": \"name\"}, or {\"model\": null} to go back to the configured one",
        )
        .into_response();
    };
    match apply_model(&st, choice, route).await {
        Ok(answer) => Json(answer).into_response(),
        Err((code, why)) => error(code, why).into_response(),
    }
}

/// Pick the model for the next turn — the body of `POST /api/model`, and what `/model <name>` in
/// the composer runs (`#254`). One function so a click and a line cannot disagree.
///
/// `None` goes back to the configured model. The window is re-probed in the background because it
/// belongs to the model rather than to the process; a slow endpoint costs the pick nothing.
pub(crate) async fn apply_model(
    st: &AppState,
    picked: Option<String>,
    route: Option<String>,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let Some(agent) = st.agent() else {
        return Err((StatusCode::SERVICE_UNAVAILABLE, unconfigured(st)));
    };
    let picked = match picked {
        Some(name) => {
            let name = name.trim().to_string();
            if name.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "model is empty".to_string()));
            }
            Some(name)
        }
        None => None,
    };
    // The route first: a model name is validated against the endpoint that will serve it, and
    // setting it the other way round would check the name against the route being left (#641).
    if let Some(name) = route.as_deref().filter(|n| !n.trim().is_empty()) {
        if let Err(e) = agent.set_route(Some(name)) {
            return Err((StatusCode::BAD_REQUEST, e.to_string()));
        }
    }
    match agent.set_model(picked) {
        Ok(()) => {
            // The window belongs to the model, not to the process: ask the endpoint again, in the
            // background and bounded, so the read-out's `ctx …/…` and the compaction rail follow
            // the pick — the re-probe `/model` does in the interface. A slow or dead endpoint
            // costs this click nothing, and a window nobody states stays unknown.
            let probe = agent.clone();
            tokio::spawn(async move {
                if let Some(window) = probe
                    .advertised_context_window(Duration::from_secs(2))
                    .await
                {
                    probe.set_advertised_window(window);
                }
            });
            Ok(json!({
                "model": st.current_model(),
                "configured": st.configured_model(),
                // The route the next turn will use, so the readout can say which provider answered
                // rather than only which model was typed (#641).
                // `#999`: the same rule `list_providers` follows — the pin first, then the chain.
                // Reporting the chain's first route named a provider the next turn would not use.
                "route": agent
                    .pinned_route()
                    .or_else(|| agent.route_infos_all().first().map(|r| r.name.clone())),
            }))
        }
        Err(e) => Err((StatusCode::BAD_REQUEST, e.to_string())),
    }
}

/// Why there is no agent, in the words the last startup or reload error used.
pub(crate) fn unconfigured(st: &AppState) -> String {
    st.config_error()
        .unwrap_or_else(|| "agent is not configured".into())
}

/// The reasoning dial as data, for the submenu and the strip (`#275`).
///
/// One shape for `GET` and for the answer to `POST`, so the page renders from the reply to the
/// click rather than from a guess about what the click did. Every field the page needs is here:
/// the level in force, where it came from, the words this route actually takes, and the policy's
/// own sentence for each of them — a row that says `xhigh → sends high` is quoting the backend,
/// not repeating the request.
fn reasoning_json(agent: &Agent) -> serde_json::Value {
    use eclipse_core::provider::Reasoning;
    let report = agent.reasoning_report();
    let control = agent.reasoning_control();
    let (levels, described, note): (Vec<String>, serde_json::Value, String) = match &control {
        Some(Reasoning::Policy(policy)) => {
            let levels = policy.vocabulary();
            let said: serde_json::Map<String, serde_json::Value> = levels
                .iter()
                .map(|level| (level.clone(), json!(policy.describe(Some(level)))))
                .collect();
            (levels, serde_json::Value::Object(said), String::new())
        }
        // The three ways a route has nothing to pick. Said in words, so the menu shows the
        // sentence instead of a list of levels the backend would refuse.
        Some(Reasoning::Off) => (
            Vec::new(),
            json!({}),
            "no reasoning control on this model".to_string(),
        ),
        Some(Reasoning::Undeclared) => (
            Vec::new(),
            json!({}),
            "this backend declares no reasoning control, so a level goes out verbatim and only \
             `/reasoning` in the terminal can set one"
                .to_string(),
        ),
        None => (
            Vec::new(),
            json!({}),
            "this dashboard has no provider configuration to describe".to_string(),
        ),
    };
    // The off switch, as a switch needs it (`#293`): the word that asks for thinking to stop, or
    // `null` and the reason this route has none. The word is `none` whatever shape the switch takes
    // — a level, a bool, a body fragment — because that is what the dial's `asks_off` recognises;
    // what actually goes on the wire is the policy's business, and this endpoint never spells it.
    let (off_word, off_why) = match &control {
        Some(Reasoning::Policy(policy)) if policy.has_off() => (json!("none"), String::new()),
        Some(Reasoning::Policy(policy)) => (
            json!(null),
            format!(
                "this route has no off switch: nothing at {} turns thinking off on it",
                policy.field
            ),
        ),
        Some(Reasoning::Off) => (
            json!(null),
            "this model has no reasoning field, so there is nothing to switch off".to_string(),
        ),
        Some(Reasoning::Undeclared) => (
            json!(null),
            "this backend declares no reasoning control, so a level goes out verbatim: \
             `/reasoning none` in the terminal is the only off"
                .to_string(),
        ),
        None => (
            json!(null),
            "this dashboard has no provider configuration, so there is nothing to switch"
                .to_string(),
        ),
    };
    json!({
        "off_word": off_word,
        "off_why": off_why,
        "effort": report.label,
        "effort_detail": report.sentence(),
        "effort_session": report.session,
        "effort_default": report.by_default,
        "in_force": report.in_force,
        "resolved": report.resolved,
        // What the file names, so the submenu can offer "back to the file" with the level it
        // would go back to. `null` when the file sets nothing.
        "configured": agent.reasoning().configured(),
        "levels": levels,
        "described": described,
        "note": note,
    })
}

/// `GET /api/reasoning` — the dial and this route's vocabulary, without changing anything.
async fn read_reasoning(State(st): State<Shared>) -> Response {
    let Some(agent) = st.agent() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, unconfigured(&st)).into_response();
    };
    Json(reasoning_json(&agent)).into_response()
}

#[derive(Deserialize)]
struct ReasoningChoice {
    /// The level the next turn should ask for. `null` goes back to the file; leaving the field out
    /// at all is a 400, so a malformed body cannot silently reset the dial — the same shape
    /// [`ModelChoice`] uses, for the same reason.
    #[serde(default, deserialize_with = "some_option")]
    level: Option<Option<String>>,
}

/// `POST /api/reasoning` `{"level": "high"}` sets the level for this dashboard run,
/// `{"level": null}` puts the file back in charge.
///
/// `agent.reasoning().set_session` is the same dial `/reasoning high` moves in the terminal, and
/// `choose_model` is the precedent: a live switch on the agent, nothing written to `config.toml`.
/// What makes this a fact about *this dashboard* rather than about one conversation is that the
/// dashboard owns one agent for the whole process (`AppState::agent`) — the reply says so in
/// words, and the durable write stays `/api/settings`.
async fn choose_reasoning(
    State(st): State<Shared>,
    Json(choice): Json<ReasoningChoice>,
) -> Response {
    let Some(level) = choice.level else {
        return error(
            StatusCode::BAD_REQUEST,
            "name a level: {\"level\": \"high\"}, or {\"level\": null} to go back to the file",
        )
        .into_response();
    };
    match apply_reasoning(&st, level).await {
        Ok(answer) => Json(answer).into_response(),
        Err((code, why)) => error(code, why).into_response(),
    }
}

/// Turn the dial — the body of `POST /api/reasoning`, and what `/reasoning <level>` in the composer
/// runs (`#254`, `#275`). `None` is `clear_session`: "back to the file".
///
/// This front's agent; the lane resolves its own and calls [`apply_reasoning_on`] (`#1525`).
pub(crate) async fn apply_reasoning(
    st: &AppState,
    level: Option<String>,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let Some(agent) = st.agent() else {
        return Err((StatusCode::SERVICE_UNAVAILABLE, unconfigured(st)));
    };
    apply_reasoning_on(&agent, level)
}

/// Turn `agent`'s dial, whichever front handed it over (`#1525`).
///
/// Refuses a level this route cannot take with the policy's own sentence, because a clamp reported
/// as a success is the failure mode the menu exists to prevent.
pub(crate) fn apply_reasoning_on(
    agent: &Agent,
    level: Option<String>,
) -> Result<serde_json::Value, (StatusCode, String)> {
    use eclipse_core::provider::Reasoning;
    use eclipse_core::reasoning::Wire;
    match level {
        Some(level) => {
            let level = level.trim().to_lowercase();
            if level.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "level is empty".to_string()));
            }
            // Refused where the route cannot take it, with the policy's own sentence (`#275`): a
            // click that is clamped or dropped in silence is the thing the menu exists to stop.
            // `omit` is exempt: it is not a level the wire is asked to take, it is the absence of
            // the field, so every route can be told it and nothing can refuse it (`#278`).
            let omit = eclipse_core::reasoning::is_omit(&level);
            match agent.reasoning_control() {
                Some(Reasoning::Policy(policy)) => {
                    if !omit && matches!(policy.resolve(Some(&level)), Wire::Omit(_)) {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!(
                                "{} — this route takes: {}",
                                policy.describe(Some(&level)),
                                policy.vocabulary().join(" · ")
                            ),
                        ));
                    }
                }
                Some(Reasoning::Off) => {
                    if !omit {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "no reasoning control on this model: it has no field to carry a level"
                                .to_string(),
                        ));
                    }
                }
                // An undeclared backend is sent a level verbatim, so the only thing to check is
                // that the word is one of ours — the ladder `/reasoning` accepts in the terminal.
                Some(Reasoning::Undeclared) => {
                    if !omit && !eclipse_core::reasoning::is_level(&level) {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!(
                                "{level:?} is not a level; the ladder is {}",
                                eclipse_core::reasoning::LADDER.join(" · ")
                            ),
                        ));
                    }
                }
                None => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "this dashboard has no provider configuration, so there is no dial to turn"
                            .to_string(),
                    ));
                }
            }
            agent.reasoning().set_session(Some(level));
        }
        None => agent.reasoning().clear_session(),
    }
    Ok(reasoning_json(agent))
}

/// What `GET /api/sessions/:id` may be asked for beyond the whole transcript: the rows from one a
/// reader already has on, by the store's own row number (`#1595`). Absent means the transcript,
/// exactly as it was before this existed.
#[derive(Deserialize)]
struct TailQuery {
    since: Option<u64>,
}

async fn get_session(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(tail): Query<TailQuery>,
) -> Response {
    if eclipse_core::session::validate_id(&id).is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    let store = st.store.clone();
    let since = tail.since;
    let Some(loaded) = blocking(move || {
        if !store.exists(&id) {
            return Err(None::<eclipse_core::Error>);
        }
        // `#1595`: `?since=N` is the tail — the rows from one the reader already has on, read by
        // the store's own row number rather than by loading the transcript and slicing it. A pane
        // redrawing a session a terminal is running asks this every few seconds, and it asks from
        // the first row it has not drawn (a bounded window of two or three rows, never the
        // transcript).
        let msgs = match since {
            Some(after) => store
                .load_records_since(&id, after)
                .map_err(Some)?
                .into_iter()
                .map(|r| r.message)
                .collect(),
            None => store.load(&id).map_err(Some)?,
        };
        // `#447`: how each call ended, recorded beside the message when the result was appended.
        // A session written before that table existed answers with an empty map, which reads as
        // "no verdict on record" and falls back to the text.
        let marks = store.tool_outcomes(&id).map_err(Some)?;
        Ok((msgs, marks))
    })
    .await
    else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response();
    };
    match loaded {
        Ok((msgs, marks)) => {
            // The stored messages exactly as the provider would see them, plus `calls`: for each
            // tool call, by index, the one-line statement for its row and how the call ended.
            // Nothing is added inside the message itself — that shape belongs to the model, not to
            // the dashboard — and nothing here can reach a request.
            //
            // A stored result is a `tool` message of its own, carrying only its text and the id of
            // the call it answers; the verdict is read off that text (`calls::outcome`) because the
            // message has no `is_error` field and must not grow one. A call with no result yet is
            // still running, which is also what a session that died mid-call should say.
            let mut results: std::collections::HashMap<&str, (&str, Option<bool>)> =
                std::collections::HashMap::new();
            for m in &msgs {
                if let (Some(id), Some(text)) = (m.tool_call_id.as_deref(), m.content.as_deref()) {
                    // The recorded verdict when there is one; `None` on a session recorded before
                    // it was kept, which is what makes the text inference the fallback rather
                    // than the rule.
                    let mark = marks.get(id).copied();
                    results.entry(id).or_insert((text, mark));
                }
            }
            let shown: Vec<serde_json::Value> = msgs
                .iter()
                .filter_map(|m| {
                    let mut v = serde_json::to_value(m).ok()?;
                    // `#1595`: the store's row number, beside the message and not inside it —
                    // `Message::seq` is `serde(skip)`, because a row's address on disk is not
                    // something a provider is ever sent. The page needs it for one thing: after
                    // drawing row N it asks for `seq > N` and appends what a run appended meanwhile.
                    if let Some(seq) = m.seq {
                        v["seq"] = serde_json::json!(seq);
                    }
                    // `#901`: the reply's parse travels with the stored message, so a reloaded
                    // transcript is drawn by the same rule as the live one — a fence in a stored
                    // answer is a fence, not a row of backticks.
                    if m.role == eclipse_core::message::Role::Assistant {
                        if let Some(text) = m.content.as_deref() {
                            // `#1033`: a reload draws the same cards a live run drew, from the
                            // same parse — the files travel with the message they were handed
                            // over in, and the marker line is not painted as prose either time.
                            let shown = eclipse_core::deliver::strip(text);
                            v["md"] = serde_json::to_value(md::parse(&shown))
                                .unwrap_or(serde_json::Value::Null);
                            v["files"] = serde_json::to_value(eclipse_core::deliver::files(text))
                                .unwrap_or(serde_json::Value::Null);
                        }
                    }
                    let calls: Vec<serde_json::Value> = m
                        .tool_calls
                        .iter()
                        .map(|c| {
                            let state = results
                                .get(c.id.as_str())
                                .map(|(text, mark)| calls::outcome(text, *mark))
                                .unwrap_or(calls::Outcome::Running);
                            // `#1179`: the words are `present`'s — the same ones the chat lane
                            // and the terminal put on this call.
                            let phrase = calls::phrase(&c.function.name, &c.function.arguments);
                            let mut row = serde_json::json!({
                                "phrase": phrase.words,
                                // The one argument worth its own block (a command), whole.
                                "block": phrase.block,
                                // `#1611`: the file a write is writing, or the code a program is
                                // running, clipped — a screen draws it, a text lane does not.
                                "preview": phrase.preview,
                                "state": state.as_str(),
                                // `#1155`: the placeholder is drawn on no surface — the page reads
                                // `""` as "no face", which is the terminal's choice too.
                                "icon": phrase.icon,
                            });
                            // `#656`: the parsed rows travel beside the stored output, so a
                            // reloaded edit draws the same rows as the live run and neither
                            // surface re-reads the text.
                            if let Some((text, _)) = results.get(c.id.as_str()) {
                                // `#1179`: the count the lane prints under the call
                                // (`exit 0 · 14 lines`), so a reloaded card and a live one agree
                                // about what the tool did and not only about how it ended.
                                row["verdict"] =
                                    serde_json::Value::String(eclipse_core::present::verdict(
                                        &c.function.name,
                                        text,
                                        matches!(
                                            state,
                                            calls::Outcome::Failed | calls::Outcome::Refused
                                        ),
                                    ));
                                if let Some(change) = calls::change(
                                    &c.function.name,
                                    &c.function.arguments,
                                    text,
                                    st.checkpoints.as_deref(),
                                ) {
                                    row["change"] = serde_json::to_value(change)
                                        .unwrap_or(serde_json::Value::Null);
                                }
                                // `#812`: the same rule the live result applies — the file a call
                                // produced, only when the call worked, so a reloaded row offers
                                // exactly what the run did.
                                if state == calls::Outcome::Ok {
                                    if let Some(file) =
                                        calls::deliverable(&c.function.name, &c.function.arguments)
                                    {
                                        row["file"] = serde_json::Value::String(file);
                                    }
                                }
                            }
                            row
                        })
                        .collect();
                    if !calls.is_empty() {
                        v["calls"] = serde_json::Value::Array(calls);
                    }
                    Some(v)
                })
                .collect();
            Json(shown).into_response()
        }
        Err(None) => error(StatusCode::NOT_FOUND, "no such session").into_response(),
        Err(Some(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

type ApiError = (StatusCode, Json<serde_json::Value>);

fn plan_json(plan: Option<&eclipse_core::plans::Plan>) -> serde_json::Value {
    let Some(plan) = plan else {
        return serde_json::Value::Null;
    };
    let counts = plan.counts();
    let (finished, total) = plan.progress();
    json!({
        "revision": plan.revision,
        // `Plan::summary` is the one line the terminal's status line and the full-screen panel
        // print, so the three surfaces cannot name a different step as the one in progress.
        "summary": plan.summary(),
        "done": finished,
        "total": total,
        "counts": {
            "pending": counts.pending,
            "in_progress": counts.in_progress,
            "done": counts.done,
            "cancelled": counts.cancelled,
        },
        "items": plan.items.iter().map(|item| json!({
            "id": item.id,
            "label": item.label(),
            "content": item.content,
            "status": item.status.as_str(),
            "parent": item.parent,
            // Which one is being done: the list is the whole read-out, and a page that knew it
            // only by position would be a page that breaks when the model reorders its work.
            "current": plan.current().map(|c| c.id == item.id).unwrap_or(false),
        })).collect::<Vec<_>>(),
    })
}

/// `GET /api/sessions/:id/plan` — the panel above the composer, for a session opened from the
/// sidebar or reloaded in a tab. `null` when the session has no plan, which the page draws as no
/// panel at all rather than as an empty list.
async fn get_plan(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    if eclipse_core::session::validate_id(&id).is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    let store = st.store.clone();
    let Some(found) = blocking(move || store.plan(&id)).await else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response();
    };
    match found {
        Ok(plan) => Json(plan_json(plan.as_ref())).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The words waiting for a session's live run, read from that run's own queue (`#723`).
///
/// One queue per run, keyed by the run id the browser holds; the panel asks by session, because a
/// session is what the page is showing and a run id is not something a person remembers.
fn waiting_for(st: &Shared, session: &str) -> Vec<String> {
    st.cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .find(|run| run.session == session)
        .map(|run| run.steer.waiting())
        .unwrap_or_default()
}

/// How many flare runs the page's panel draws (`#1166`). The ledger holds every run; the region
/// above the composer is a read-out, so it draws the newest few. The same limit the terminal asks
/// for (`FLARE_ROWS`), so the two fronts list the same runs.
const PANEL_FLARES: usize = 10;

/// `#723`: the panel as JSON — five counts and the sections with content, in the fixed order.
///
/// Everything is built by [`eclipse_core::panel`], which is also what the terminal's region draws
/// from: the page does not count anything itself, so the two fronts cannot disagree.
///
/// `#1166`: each row carries `stop` — the id a front posts to cancel the work it names, or `null`
/// for a row that cannot be stopped. `eclipse_core::panel::Section::stop_of` decides it, so the
/// page does not guess from a cell's text which column is a run id.
fn panel_json(
    plan: Option<&eclipse_core::plans::Plan>,
    tasks: &[eclipse_core::tasks::Row],
    queued: &[String],
    children: &[eclipse_core::tools_delegate::ChildRun],
    flares: &[FlareRunRow],
    scope: eclipse_core::panel::Scope<'_>,
) -> serde_json::Value {
    let counts = eclipse_core::panel::counts(plan, tasks, queued, children, flares, scope);
    // `#1183`/`#1191`: whose rows this is. The page draws one session's panel, so the scope is
    // that session — not `All`, which drew the box's ledger and made another session's old
    // failure open the section.
    let sections =
        eclipse_core::panel::sections_whole(plan, tasks, queued, children, flares, scope);
    json!({
        "counts": {
            "plan": counts.plan.0,
            "plan_total": counts.plan.1,
            "background": counts.background,
            "queued": counts.queued,
            "delegates": counts.delegates,
            "flares": counts.flares,
        },
        "sections": sections.iter().map(|s| json!({
            "kind": s.kind.word(),
            "header": s.header,
            "news": s.has_news(),
            "rows": s.rows.iter().map(|r| json!({
                "cells": r.cells,
                "text": r.line(),
                "session": r.session,
                "run": r.run,
                "stop": s.stop_of(r),
                "bad": r.bad,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// The panel as the page is served it (`#723`): the same sections, drawn into the document so a
/// reload paints the region before a byte of script runs. An empty panel is a `hidden` div, the
/// rule an empty plan already followed.
///
/// `#1166`: a row of fired work carries its stop control in the markup as well as in the script's
/// repaint, so the served page already says which rows can be stopped and by which id — that is
/// what a test can read without a browser.
fn panel_html(
    plan: Option<&eclipse_core::plans::Plan>,
    tasks: &[eclipse_core::tasks::Row],
    queued: &[String],
    children: &[eclipse_core::tools_delegate::ChildRun],
    flares: &[FlareRunRow],
    scope: eclipse_core::panel::Scope<'_>,
) -> String {
    // `#1183`/`#1191`: the scope is the session the page was served for.
    let sections =
        eclipse_core::panel::sections_whole(plan, tasks, queued, children, flares, scope);
    if sections.is_empty() {
        return "<div id=\"panel\" hidden></div>".to_string();
    }
    let mut out = String::from("<div id=\"panel\">");
    for section in &sections {
        // The plan is open at rest, as it was under `#657`; the rest cost a line until something
        // opens them — a click, or news of their own.
        let open = section.kind == eclipse_core::panel::Kind::Plan || section.has_news();
        out.push_str(&format!(
            "<section class=\"psec\" data-section=\"{}\"><button class=\"phead\" type=\"button\" \
             aria-expanded=\"{}\"><span class=\"mark\">{}</span>{}</button>",
            section.kind.word(),
            open,
            if open { "▾" } else { "▸" },
            escape_html(&section.header),
        ));
        out.push_str("<ul class=\"prows\"");
        if !open {
            out.push_str(" hidden");
        }
        out.push('>');
        for row in &section.rows {
            out.push_str(&format!(
                "<li{}>{}",
                if row.bad { " class=\"bad\"" } else { "" },
                escape_html(&row.line())
            ));
            if let Some(id) = section.stop_of(row) {
                out.push_str(&format!(
                    "<button class=\"pstop\" type=\"button\" data-kind=\"{}\" data-id=\"{}\" \
                     title=\"stop this\">✖</button>",
                    section.kind.word(),
                    escape_html(id)
                ));
            }
            out.push_str("</li>");
        }
        out.push_str("</ul></section>");
    }
    out.push_str("</div>");
    out
}

/// `GET /api/sessions/:id/activity` — the panel above the composer, for a session opened from the
/// sidebar, reloaded in a tab, or painted again after a run read a queued message (`#723`).
async fn get_activity(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    if eclipse_core::session::validate_id(&id).is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    let queued = waiting_for(&st, &id);
    let tasks = match st.task_root.clone() {
        Some(root) => blocking(move || eclipse_core::tasks::Registry::new(root).rows())
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let store = st.store.clone();
    let plan_id = id.clone();
    let plan = blocking(move || store.plan(&plan_id))
        .await
        .and_then(std::result::Result::ok)
        .flatten();
    let store = st.store.clone();
    let child_id = id.clone();
    let children = blocking(move || store.children(&child_id))
        .await
        .and_then(std::result::Result::ok)
        .unwrap_or_default();
    // `#1166`: the flare ledger, so a run started in a shell or from this page's own Flares tab
    // shows up above the composer without anyone opening that tab. `#1191`: scoped to this
    // session plus whatever is still running, so the repaint cannot disagree with the served page.
    let store = st.store.clone();
    let flare_id = id.clone();
    let flares = blocking(move || store.flare_runs_for(Some(&flare_id), PANEL_FLARES))
        .await
        .and_then(std::result::Result::ok)
        .unwrap_or_default();
    Json(panel_json(
        plan.as_ref(),
        &tasks,
        &queued,
        &children,
        &flares,
        eclipse_core::panel::Scope::Session(Some(&id)),
    ))
    .into_response()
}

/// `GET /api/sessions/:id/children` — the children one chat run delegated (`#723`).
async fn get_children(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    if eclipse_core::session::validate_id(&id).is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    let store = st.store.clone();
    let Some(found) = blocking(move || store.children(&id)).await else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the store did not answer",
        )
        .into_response();
    };
    match found {
        Ok(rows) => Json(json!({
            "children": rows.iter().map(|c| json!({
                "route": c.route,
                "session_id": c.session_id,
                "prompt_tokens": c.prompt_tokens,
                "completion_tokens": c.completion_tokens,
                "iterations": c.iterations,
                "failed": c.failed,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The four writes the dashboard makes on a session, all through the store method the CLI
/// calls: a rename here is the rename `eclipse sessions rename` performs, and there is no
/// second code path that could drift from it. A pinned one sorts first in every listing and no
/// prune deletes it; an archived one is out of the listing and still in the search (`#240`).
/// Nothing here touches the transcript except `delete`, which is the whole session —
/// transcript, title and memory — because a soft delete is a query that every later reader has
/// to remember to exclude.
fn session_id_ok(id: &str, st: &AppState) -> Option<ApiError> {
    if eclipse_core::session::validate_id(id).is_err() {
        return Some(error(StatusCode::BAD_REQUEST, "invalid session id"));
    }
    if !st.store.exists(id) {
        return Some(error(StatusCode::NOT_FOUND, "no such session"));
    }
    None
}

#[derive(Deserialize)]
struct RenameBody {
    title: String,
}

async fn rename_session(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Response {
    if let Some(refusal) = session_id_ok(&id, &st) {
        return refusal.into_response();
    }
    // `#775`: the store is rusqlite behind a mutex, and a rename is a transaction on it. On a
    // worker that head-of-line-blocks every other request in the process, so it runs on the
    // blocking pool like every other store call in this file.
    let store = st.store.clone();
    let target = id.clone();
    let title = body.title.clone();
    let Some(written) = blocking(move || store.rename(&target, &title)).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the store did not take the write; try again",
        )
        .into_response();
    };
    match written {
        Ok(()) => Json(json!({ "id": id, "title": body.title.trim() })).into_response(),
        // An empty title, one that is too long or one with control characters is the store's
        // rule, so it is reported in the store's words rather than restated here.
        Err(e) => error(StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct PinBody {
    pinned: bool,
}

async fn pin_session(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<PinBody>,
) -> Response {
    if let Some(refusal) = session_id_ok(&id, &st) {
        return refusal.into_response();
    }
    // A store write, so it goes to the blocking pool (`#775`) for the reason `rename_session` says.
    let store = st.store.clone();
    let pinned = body.pinned;
    let target = id.clone();
    let Some(written) = blocking(move || store.set_pinned(&target, pinned)).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the store did not take the write; try again",
        )
        .into_response();
    };
    match written {
        Ok(()) => Json(json!({ "id": id, "pinned": pinned })).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct ArchiveBody {
    archived: bool,
}

async fn archive_session(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<ArchiveBody>,
) -> Response {
    if let Some(refusal) = session_id_ok(&id, &st) {
        return refusal.into_response();
    }
    // A store write: the blocking pool (`#775`), as `rename_session` says.
    let store = st.store.clone();
    let archived = body.archived;
    let target = id.clone();
    let Some(written) = blocking(move || store.set_archived(&target, archived)).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the store did not take the write; try again",
        )
        .into_response();
    };
    match written {
        Ok(()) => Json(json!({ "id": id, "archived": archived })).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn delete_session(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    if let Some(refusal) = session_id_ok(&id, &st) {
        return refusal.into_response();
    }
    // A session with a live run is not deletable (#751). `store.delete` refuses too, by holding the
    // lock, but that only covers a run in another process: a dashboard run is in this one and
    // unlinks nothing, so the run's next `append_seq` re-created the row as a headless `native`
    // session holding the rest of the turn, and the sidebar showed a session the user had deleted.
    let live = st
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .any(|run| run.session == id);
    if live || st.store.is_busy(&id) {
        return error(
            StatusCode::CONFLICT,
            format!("{id} has a run in progress; stop it before deleting the session"),
        )
        .into_response();
    }
    // `#775`: `delete` is a transaction plus the FTS deletes, behind the store mutex. It goes to
    // the blocking pool; `is_busy` above is a single indexed read and stays where it is.
    let store = st.store.clone();
    let target = id.clone();
    let Some(deleted) = blocking(move || store.delete(&target)).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the store did not take the delete; try again",
        )
        .into_response();
    };
    match deleted {
        Ok(()) => {
            // `#1349`: the store's default home is now `<workspace>/attachments`, so the sibling
            // guess in `forget_beside` finds nothing. The config knows where the store is; a
            // session's files go with it, and a failure here is a warning, not a dead delete.
            if let Ok(cfg) = st.reload_config() {
                if let Some(dir) = cfg.attachments_dir(&eclipse_core::config::process_env) {
                    let store =
                        eclipse_core::attachments::Store::new(dir, cfg.attachments.max_total_bytes);
                    if let Err(e) = store.forget(&id) {
                        eprintln!(
                            "warning: session {id} was deleted but its attachments were not: {e}"
                        );
                    }
                }
            }
            Json(json!({ "id": id, "deleted": true })).into_response()
        }
        // Lost the race between the check above and the delete: another process took the lock.
        Err(e) if e.to_string().contains("is in use") => {
            error(StatusCode::CONFLICT, e.to_string()).into_response()
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The largest per-run iteration bound the dashboard route takes (`#425`). A conversation is
/// bounded by the agent's own budget (`[agent] max_iterations`, a dozen or so); this is the ceiling
/// for a client that wants more headroom, not a budget anyone should reach in a turn.
const MAX_ITERATIONS_BOUND: usize = 200;

fn error(status: StatusCode, msg: impl Into<String>) -> ApiError {
    (status, Json(json!({"error": msg.into()})))
}

// ---------------------------------------------------------------------------------------------
// Cron: the same jobs the timer runs, seen and edited from the dashboard
// ---------------------------------------------------------------------------------------------

/// The install root the cron files live under, or the refusal that says this process has none.
///
/// Every handler below goes through here, so there is one answer to "which jobs does this page
/// mean" and it is the root `cron::load` is called with by the CLI. The error is the pair, not the
/// built response: a `Response` is a large value to carry in a `Result` (clippy's
/// `result_large_err`), and the handler turns it into one at the point it returns.
type Refusal = (StatusCode, String);

fn cron_root(st: &AppState) -> Result<std::path::PathBuf, Refusal> {
    st.cron_root.clone().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "this dashboard was started without an install root, so it has no cron files to show"
            .to_string(),
    ))
}

/// One cron write at a time: the read, the edit and the rewrite happen inside one blocking call
/// with the lock held. Two of them overlapping read the same snapshot, and the later rename drops
/// the earlier edit while both requests answer `200` (`#852`).
async fn cron_write<T, F>(st: &AppState, work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let writes = Arc::clone(&st.cron_writes);
    blocking(move || {
        let _one_writer = writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        work()
    })
    .await
}

/// The job called `name`, or a 404 naming it.
fn cron_job(root: &std::path::Path, name: &str) -> Result<eclipse_core::cron::Job, Refusal> {
    let jobs = eclipse_core::cron::load(root)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    jobs.into_iter().find(|j| j.name == name).ok_or((
        StatusCode::NOT_FOUND,
        format!("no job named `{name}`; the list shows the names"),
    ))
}

/// `GET /api/cron` — every job with its next fire and what last ran, plus `now_ms` so the page can
/// say "in 8h 12m" without trusting the browser's clock.
async fn list_cron(State(st): State<Shared>) -> Response {
    let root = match cron_root(&st) {
        Ok(root) => root,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let now = eclipse_core::session::now_ms() as i64;
    // `#425`: `views` reads the jobs file and every run log behind it — synchronous disk work that
    // used to happen on an async worker, so a slow disk held a request slot the whole server shares.
    let reader = {
        let root = root.clone();
        move || eclipse_core::cron::views(&root, now)
    };
    let Some(listing) = blocking(reader).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the blocking pool did not take the read; try again",
        )
        .into_response();
    };
    match listing {
        Ok(jobs) => Json(json!({
            "now_ms": now,
            "jobs_file": eclipse_core::cron::jobs_path(&root).display().to_string(),
            "runs_dir": eclipse_core::cron::runs_root(&root).display().to_string(),
            "jobs": jobs,
        }))
        .into_response(),
        // The file is the store's, and a file it cannot parse is the answer — not an empty list,
        // which would read as "nothing is scheduled" and invite a job that already exists.
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// `POST /api/cron` — one new job, through the same `Draft` the CLI fills in.
async fn create_cron(
    State(st): State<Shared>,
    Json(draft): Json<eclipse_core::cron::Draft>,
) -> Response {
    let root = match cron_root(&st) {
        Ok(root) => root,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let job = match draft.to_job() {
        Ok(job) => job,
        // The parser's own sentence, so the page and `cron add` refuse in the same words.
        Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    // `#775`: the jobs file and the run logs behind it are disk reads. `list_cron` already moved
    // `views` off the worker (#425); the writes here are the same work and go the same way.
    // `#852`: the read, the duplicate check and the append are one critical section, or two
    // creates racing each other each read a file the other has not written yet.
    let writer = root.clone();
    let written = job.clone();
    let Some(outcome) = cron_write(&st, move || -> Result<(), (StatusCode, String)> {
        let existing = eclipse_core::cron::load(&writer)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if existing.iter().any(|j| j.name == written.name) {
            return Err((
                StatusCode::CONFLICT,
                format!("a job named `{}` already exists", written.name),
            ));
        }
        eclipse_core::cron::append_job(&writer, &written)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .await
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the jobs file could not be written: the blocking pool is gone",
        )
        .into_response();
    };
    if let Err((status, why)) = outcome {
        return error(status, why).into_response();
    }
    // Loading it back is the check that what was written is what this build reads.
    let now = eclipse_core::session::now_ms() as i64;
    let reader = root.clone();
    let wanted = job.name.clone();
    let Some(read_back) = blocking(move || {
        eclipse_core::cron::views(&reader, now)
            .map(|all| all.into_iter().find(|v| v.name == wanted))
    })
    .await
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the jobs file could not be read back: the blocking pool is gone",
        )
        .into_response();
    };
    match read_back {
        Ok(Some(view)) => (StatusCode::CREATED, Json(view)).into_response(),
        Ok(None) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the job was written but does not read back",
        )
        .into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// `PUT /api/cron/:name` — replace the editable fields of one job.
///
/// A name is the job's identity in the file the timer reads, so a rename here would be a delete and
/// an add wearing one request; the page keeps the field fixed while editing and this refuses a body
/// that disagrees rather than doing half of that.
async fn update_cron(
    State(st): State<Shared>,
    Path(name): Path<String>,
    Json(draft): Json<eclipse_core::cron::Draft>,
) -> Response {
    let root = match cron_root(&st) {
        Ok(root) => root,
        Err((status, why)) => return error(status, why).into_response(),
    };
    if draft.name != name {
        return error(
            StatusCode::BAD_REQUEST,
            "a job's name is its identity: remove this one and add the new name",
        )
        .into_response();
    }
    let job = match draft.to_job() {
        Ok(job) => job,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    // Every one of these is a disk read or write (`#775`), and `#852` makes the check and the
    // replace one critical section: an edit racing a delete would otherwise rewrite a job that is
    // no longer there, or drop an edit made between the check and the write.
    let writer = root.clone();
    let written = job.clone();
    let Some(outcome) = cron_write(&st, move || -> Result<(), (StatusCode, String)> {
        if let Err((status, why)) = cron_job(&writer, &written.name) {
            return Err((status, why));
        }
        eclipse_core::cron::replace_job(&writer, &written)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .await
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the jobs file could not be written: the blocking pool is gone",
        )
        .into_response();
    };
    if let Err((status, why)) = outcome {
        return error(status, why).into_response();
    }
    let now = eclipse_core::session::now_ms() as i64;
    let reader = root.clone();
    let wanted = name.clone();
    let Some(read_back) = blocking(move || {
        eclipse_core::cron::views(&reader, now)
            .map(|all| all.into_iter().find(|v| v.name == wanted))
    })
    .await
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the jobs file could not be read back: the blocking pool is gone",
        )
        .into_response();
    };
    match read_back {
        Ok(Some(view)) => Json(view).into_response(),
        Ok(None) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the job was written but does not read back",
        )
        .into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct EnabledBody {
    enabled: bool,
}

/// `POST /api/cron/:name/enabled` — the row's switch, through `cron::set_enabled`.
///
/// Its own route rather than a field of `PUT`: a toggle is one bit, and sending the whole form back
/// to flip it would overwrite whatever was typed in another tab since.
async fn set_cron_enabled(
    State(st): State<Shared>,
    Path(name): Path<String>,
    Json(body): Json<EnabledBody>,
) -> Response {
    let root = match cron_root(&st) {
        Ok(root) => root,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let writer = root.clone();
    let wanted = name.clone();
    let enabled = body.enabled;
    let Some(toggled) = cron_write(&st, move || {
        eclipse_core::cron::set_enabled(&writer, &wanted, enabled)
    })
    .await
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the jobs file could not be written: the blocking pool is gone",
        )
        .into_response();
    };
    let job = match toggled {
        Ok(Some(job)) => job,
        Ok(None) => {
            return error(StatusCode::NOT_FOUND, format!("no job named `{name}`")).into_response()
        }
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let now = eclipse_core::session::now_ms() as i64;
    let state = eclipse_core::cron::load_state(&root).unwrap_or_default();
    Json(eclipse_core::cron::view(&job, &state, now)).into_response()
}

/// `DELETE /api/cron/:name` — forget a job; its run logs stay on disk.
async fn delete_cron(State(st): State<Shared>, Path(name): Path<String>) -> Response {
    let root = match cron_root(&st) {
        Ok(root) => root,
        Err((status, why)) => return error(status, why).into_response(),
    };
    // A read-modify-write of the jobs file (`#775`): off the worker, like the rest of cron.
    let writer = root.clone();
    let wanted = name.clone();
    let Some(removed) = cron_write(&st, move || {
        eclipse_core::cron::remove_job(&writer, &wanted)
    })
    .await
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the jobs file could not be written: the blocking pool is gone",
        )
        .into_response();
    };
    match removed {
        Ok(true) => Json(json!({ "name": name, "removed": true })).into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, format!("no job named `{name}`")).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Where the `eclipse` binary is, for the one thing this process cannot do in-process.
///
/// The tick lives in the CLI (`cron_cli::run` drives an agent, which is the CLI's job), and this
/// crate is the dashboard. `ECLIPSE_BIN` first so a test can point at a stand-in; then the sibling
/// of this executable, which is how `install.sh` lays the three binaries out; then `PATH`.
fn eclipse_bin() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("ECLIPSE_BIN") {
        return std::path::PathBuf::from(path);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("eclipse");
            if beside.is_file() {
                return beside;
            }
        }
    }
    std::path::PathBuf::from("eclipse")
}

/// `POST /api/cron/:name/run` — start that job now and answer at once.
///
/// Not in the request thread: a job is a model turn, and the #112 defect is exactly a handler that
/// waits for one. The tick takes the cron lock itself, so a second click while it runs is a
/// sentence in the run log rather than a second run.
async fn run_cron_now(State(st): State<Shared>, Path(name): Path<String>) -> Response {
    let root = match cron_root(&st) {
        Ok(root) => root,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let job = match cron_job(&root, &name) {
        Ok(job) => job,
        Err((status, why)) => return error(status, why).into_response(),
    };
    // `#398`: the child resolves its own cron root from `--profile`/`--config`, and a dashboard
    // started with either as a *flag* has it nowhere in the environment it hands down. Without
    // them the tick looks in the default profile for a job this handler just found in another
    // one — 202, a pid, and a run the page polls for that never comes. Both are global args on
    // `eclipse`, so they go before the subcommand.
    let mut command = std::process::Command::new(eclipse_bin());
    if let Some(profile) = st.profile.as_deref() {
        command.arg("--profile").arg(profile);
    }
    if let Some(config) = st.config_path.as_deref() {
        command.arg("--config").arg(config);
    }
    let spawned = command
        .arg("cron")
        .arg("run")
        .arg(&name)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        // 202: the work exists, its result does not. The page polls the job until
        // `last_started_ms` moves — the tick writes it before the model is asked anything.
        Ok(mut child) => {
            let pid = child.id();
            // `#397`: a `Child` is not reaped when it is dropped, so every click left a defunct
            // process in the dashboard's table for as long as the gateway ran — one per press.
            // Nothing here wants the outcome (the run file is the record), so the wait happens on
            // the blocking pool and its result is discarded.
            tokio::task::spawn_blocking(move || {
                let _ = child.wait();
            });
            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "name": name,
                    "started": true,
                    "pid": pid,
                    "enabled": job.enabled,
                })),
            )
                .into_response()
        }
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "could not start `{} cron run {name}`: {e}",
                eclipse_bin().display()
            ),
        )
        .into_response(),
    }
}

/// `GET /api/cron/:name/logs?limit=3` — what the last runs answered.
async fn cron_logs(
    State(st): State<Shared>,
    Path(name): Path<String>,
    Query(q): Query<LogsQuery>,
) -> Response {
    let root = match cron_root(&st) {
        Ok(root) => root,
        Err((status, why)) => return error(status, why).into_response(),
    };
    if let Err((status, why)) = cron_job(&root, &name) {
        return error(status, why).into_response();
    }
    // Bounded: a page that asks for a thousand runs gets six, and the CLI can still ask for more.
    let limit = q.limit.unwrap_or(3).clamp(1, 20);
    Json(json!({
        "job": name,
        "runs_dir": eclipse_core::cron::runs_dir(&root, &name).display().to_string(),
        "runs": eclipse_core::cron::runs(&root, &name, limit),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct LogsQuery {
    limit: Option<usize>,
}

// ---------------------------------------------------------------------------------------------
// MCP: the servers config.toml and the plugins declare, seen and edited from the dashboard
// ---------------------------------------------------------------------------------------------

/// Which `config.toml` the `[[mcp]]` entries live in, or the refusal that says this process has
/// none. The same shape as `cron_root`: one answer to "which file does this page mean".
fn mcp_config_path(st: &AppState) -> Result<std::path::PathBuf, Refusal> {
    // The file a write lands in — the served profile's overlay, or the base (`#571`). The listing
    // reports this one too, so `mcp add` in the page and `eclipse mcp add -p <profile>` put the
    // entry in the same place.
    st.write_path().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "this dashboard was started without a config file, so it has no `[[mcp]]` entries to \
         show or edit"
            .to_string(),
    ))
}

/// One server as the page and `eclipse mcp list --json` print it. The fields are deliberately
/// the CLI's: one row read side by side on two surfaces must not be two shapes, and two shapes
/// is how drift starts (`#352`).
fn mcp_row(s: &eclipse_core::plugins::McpServerState) -> serde_json::Value {
    json!({
        "name": s.name,
        "source": s.source.label(),
        "owner": s.owner,
        "command": s.command,
        "policy": format!("{:?}", s.policy).to_lowercase(),
        "prefix": s.prefix,
        "timeout_secs": s.timeout_secs,
        "disabled": s.disabled,
        // `#517`: the entry as the file declares it, so the form can open with what is there,
        // and the word for whether its token resolves — never the value.
        "transport": s.transport.as_str(),
        "program": s.program,
        "args": s.args,
        "url": s.url,
        "token_env": s.token_env,
        "token": s.token.as_str(),
        "tools": s.tools,
        // A disabled entry is never started (`mcp_report` does not spawn it), so "no error" is
        // not the same thing as "it ran": the pane would show a green row for something it chose
        // not to try.
        "started": s.error.is_none() && !s.disabled,
        "error": s.error,
        "protocol": s.protocol,
        "server_name": s.server_name,
        "server_version": s.server_version,
    })
}

/// The whole report, on the blocking pool: `mcp_report` starts every server that is not
/// disabled, which is process-spawning and pipe-writing work and must not sit on an async
/// worker — the same reasoning that put `cron::views` there.
fn mcp_listing(cfg: &eclipse_core::config::Config) -> (Vec<serde_json::Value>, Vec<String>) {
    let loaded = eclipse_core::plugins::load(
        &cfg.plugins_dirs(&eclipse_core::config::process_env),
        &cfg.plugins.enabled,
    )
    .with_mcp(eclipse_core::plugins::McpSettings::from_config(cfg))
    .with_config_mcp(cfg);
    let workspace = cfg.workspace_root(&eclipse_core::config::process_env);
    let (servers, problems) = loaded.mcp_report(&workspace);
    (servers.iter().map(mcp_row).collect(), problems)
}

/// The status a `[[mcp]]` writer's sentence deserves, without re-saying it. The writers name
/// their own failures in fixed phrases (`config.rs` tests pin them): a missing entry always
/// opens with "no `[[mcp]]` entry", a duplicate always says where the earlier one is, and an
/// unusable entry always says it was not usable — so the pane can answer 404/409/400 with the
/// writer's own words rather than paraphrase it into something that drifts from `eclipse mcp`.
fn mcp_writer_error(why: String) -> (StatusCode, String) {
    let status = if why.starts_with("no `[[mcp]]` entry") {
        StatusCode::NOT_FOUND
    } else if why.contains("is already declared at line") {
        StatusCode::CONFLICT
    } else if why.starts_with("that entry is not usable") {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, why)
}

/// Read `config.toml`, hand its text to one `config::mcp_*` writer, save, load back — all of it
/// inside the `#399` write lock and on the blocking pool, exactly as `apply_setting` does. The
/// re-read answers with what the file now says, not with what was asked for.
async fn mcp_edit(
    st: &AppState,
    edit: impl FnOnce(&str) -> Result<String, (StatusCode, String)> + Send + 'static,
) -> Result<eclipse_core::config::Config, (StatusCode, String)> {
    let path = mcp_config_path(st)?;
    let base = st.config_path.clone();
    let profile = st.profile.clone();
    let writes = st.config_writes.clone();
    let written = blocking(move || -> Result<_, (StatusCode, String)> {
        let _one_writer = writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A profile's overlay is written into existence by the first write, so it reads as empty
        // text until then.
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("{}: {e}", path.display()),
                ))
            }
        };
        let edited = edit(&text)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("{}: {e}", dir.display()),
                )
            })?;
        }
        eclipse_core::config::save_config_text(&path, &edited)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        // Read back through the loader, from the base file plus the served profile: handing it the
        // overlay would apply the same file twice.
        eclipse_core::config::Config::load_with_profile(
            base.as_deref(),
            profile.as_deref(),
            &eclipse_core::config::process_env,
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .await;
    let Some(written) = written else {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "the write did not finish".to_string(),
        ));
    };
    written
}

/// The listing after a write: the row called `name`, or the sentence that the file did not read
/// back — the same check `create_cron` makes on the jobs file.
async fn mcp_row_after(
    cfg: eclipse_core::config::Config,
    name: &str,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let Some(rows) = blocking(move || mcp_listing(&cfg)).await else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "the blocking pool did not take the read; try again".to_string(),
        ));
    };
    rows.0
        .into_iter()
        .find(|r| r["name"] == name)
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("the entry was written but `{name}` does not read back"),
            )
        })
}

/// `GET /api/problems` — every manifest, skill and context warning the loaders produced.
///
/// The dashboard had no surface for these at all, so they existed only on the terminal of whoever
/// started the process (`#505`). This is the same `problems::collect` that a run's loaders perform,
/// re-read per call: nothing is cached, which is what makes a fix visible without a reload.
async fn list_problems(State(st): State<Shared>) -> Response {
    // A config this process cannot load is answered rather than refused, and it is the first thing
    // the answer says: the loaders below it did not really run, and a 500 with a bare sentence would
    // hide the one fact worth showing. The pane puts that line above the table for the same reason.
    let cfg = match config_now(&st).await {
        Ok(cfg) => cfg,
        Err(e) => {
            return Json(json!({
                "summary": format!("the config could not be loaded: {e}"),
                "config_error": st.config_error().unwrap_or_else(|| e.clone()),
                "problems": [],
                "checked": [],
            }))
            .into_response()
        }
    };
    let report =
        blocking(move || eclipse_core::problems::collect(&cfg, &eclipse_core::config::process_env))
            .await;
    let Some(report) = report else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the blocking pool did not take the read; try again",
        )
        .into_response();
    };
    let problems: Vec<serde_json::Value> = report
        .problems
        .iter()
        .map(|p| {
            json!({
                "kind": p.kind.as_str(),
                "text": p.text,
                "path": p.path.as_ref().map(|p| p.display().to_string()),
            })
        })
        .collect();
    Json(json!({
        "summary": report.summary(),
        // A config this process could not load at all is the loudest problem there is, and it is
        // not the loaders': it stopped them from running. Reported first, in its own field, so the
        // pane can put it at the top rather than in a list of lesser complaints.
        "config_error": st.config_error(),
        "problems": problems,
        "checked": report.checked,
    }))
    .into_response()
}

/// `GET /api/mcp` — every server the load would start, with where it is declared, what it
/// answered, and the problems (a shadowed manifest entry) that are not one server's row.
async fn list_mcp(State(st): State<Shared>) -> Response {
    let path = match mcp_config_path(&st) {
        Ok(path) => path,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let cfg = match config_now(&st).await {
        Ok(cfg) => cfg,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let Some(listing) = blocking(move || mcp_listing(&cfg)).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the blocking pool did not take the read; try again",
        )
        .into_response();
    };
    Json(json!({
        "config_path": path.display().to_string(),
        "servers": listing.0,
        "problems": listing.1,
    }))
    .into_response()
}

/// The shape of `token_env`, under a name: the field carries a variable *name* (the rule
/// `Spec::token_env` states in core), and the alias keeps that visible where it is written.
type TokenEnv = Option<String>;

/// What `POST /api/mcp` and `PUT /api/mcp/:name` accept: the two transports' fields as one shape,
/// because the entry decides which belong to it (`Spec::validate` is the judge, and its sentence is
/// the refusal). `name` is optional because a `PUT` takes it from the path (`#517`) and refuses a
/// body that disagrees, rather than silently renaming.
#[derive(Deserialize)]
struct McpEntry {
    #[serde(default)]
    name: Option<String>,
    /// `stdio` or `http`. Left out, the entry says which it is: a `url` and no `command` is an
    /// HTTP server — the same inference `eclipse mcp add` makes.
    #[serde(default)]
    transport: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    policy: Option<String>,
    #[serde(default)]
    token_env: TokenEnv,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

fn filled(v: Option<&String>) -> bool {
    v.is_some_and(|s| !s.trim().is_empty())
}

/// `POST /api/mcp` — one new `[[mcp]]` entry, through `config::mcp_add`. A duplicate name or a
/// nonsense entry comes back as the writer's own sentence, naming the line or the field, because
/// that is the sentence that says what to fix.
async fn add_mcp(State(st): State<Shared>, Json(body): Json<McpEntry>) -> Response {
    let name = body.name.clone().unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "a server needs a name — it is what `eclipse mcp test` and the tool names use",
        )
        .into_response();
    }
    let transport = match mcp_transport(&body) {
        Ok(transport) => transport,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let policy = match mcp_policy(&body) {
        Ok(policy) => policy,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let spec = eclipse_core::mcp::Spec {
        name: name.clone(),
        transport,
        command: body.command.unwrap_or_default(),
        args: body.args.unwrap_or_default(),
        env: Vec::new(),
        cwd: Default::default(),
        url: body.url.filter(|u| !u.trim().is_empty()),
        token_env: body.token_env.filter(|t| !t.trim().is_empty()),
        // `#803`: the web form adds a static entry; the OAuth flow is a terminal verb
        // (`eclipse mcp auth`) and never a form field.
        auth: eclipse_core::mcp::AuthMode::Static,
        timeout_secs: body.timeout_secs,
        policy,
        policies: Default::default(),
        prefix: body.prefix.unwrap_or_default(),
        override_builtin: false,
        disabled: false,
    };
    let wrote = mcp_edit(&st, move |text| {
        eclipse_core::config::mcp_add(text, &spec).map_err(mcp_writer_error)
    })
    .await;
    let cfg = match wrote {
        Ok(cfg) => cfg,
        Err((status, why)) => return error(status, why).into_response(),
    };
    match mcp_row_after(cfg, &name).await {
        Ok(row) => (StatusCode::CREATED, Json(row)).into_response(),
        Err((status, why)) => error(status, why).into_response(),
    }
}

/// The transport a body asks for. Left out, the entry says which it is: a `url` and no `command`
/// is an HTTP server — the same inference `eclipse mcp add` makes. One parser, because `POST` and
/// `PUT` must not disagree about what `transport = ""` means.
fn mcp_transport(body: &McpEntry) -> Result<eclipse_core::mcp::Transport, (StatusCode, String)> {
    match body.transport.as_deref() {
        None | Some("") => {
            if filled(body.url.as_ref()) && !filled(body.command.as_ref()) {
                Ok(eclipse_core::mcp::Transport::Http)
            } else {
                Ok(eclipse_core::mcp::Transport::Stdio)
            }
        }
        Some("stdio") => Ok(eclipse_core::mcp::Transport::Stdio),
        Some("http") => Ok(eclipse_core::mcp::Transport::Http),
        Some(other) => Err((
            StatusCode::BAD_REQUEST,
            format!("`{other}` is not a transport: this build speaks `stdio` and `http`"),
        )),
    }
}

/// The policy a body asks for, parsed by serde so the words are the config's own (`ask`, `allow`,
/// `deny`) rather than a second list that can drift from the parser.
fn mcp_policy(body: &McpEntry) -> Result<eclipse_core::config::Policy, (StatusCode, String)> {
    match body.policy.as_deref() {
        None | Some("") => Ok(eclipse_core::config::Policy::Ask),
        Some(raw) => {
            serde_json::from_value::<eclipse_core::config::Policy>(json!(raw)).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("`{raw}` is not a policy: `ask`, `allow` or `deny`"),
                )
            })
        }
    }
}

/// What a `PUT` writes: the fields the form shows, and nothing else. A key the form has no input
/// for is not a key the person cleared — `disabled`, `env`, `policies`, `override` and `cwd` stay
/// exactly as the file had them, because `mcp_update` starts from the entry the file declares.
struct McpFields {
    transport: eclipse_core::mcp::Transport,
    command: String,
    args: Vec<String>,
    url: Option<String>,
    prefix: String,
    policy: eclipse_core::config::Policy,
    token_env: Option<String>,
    /// `None` means "not sent", which means "leave it": the form has no field for it.
    timeout_secs: Option<u64>,
}

/// `PUT /api/mcp/:name` — change one entry, through `config::mcp_update` (`#517`).
///
/// The path is the one the pane already knows, beside the `delete`. An unknown name is the
/// writer's own 404 sentence; a body that would produce an unusable entry is its 400, with the
/// field named; a malformed body never reaches the writer at all, so the file is untouched.
async fn update_mcp(
    State(st): State<Shared>,
    Path(name): Path<String>,
    Json(body): Json<McpEntry>,
) -> Response {
    if let Some(named) = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        if named != name {
            return error(
                StatusCode::BAD_REQUEST,
                format!(
                    "this is the entry for `{name}`, and an edit does not rename it — \
                     remove it and add `{named}` instead"
                ),
            )
            .into_response();
        }
    }
    let transport = match mcp_transport(&body) {
        Ok(transport) => transport,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let policy = match mcp_policy(&body) {
        Ok(policy) => policy,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let edit = McpFields {
        transport,
        command: body.command.unwrap_or_default(),
        args: body.args.unwrap_or_default(),
        url: body.url.filter(|u| !u.trim().is_empty()),
        prefix: body.prefix.unwrap_or_default(),
        policy,
        token_env: body.token_env.filter(|t| !t.trim().is_empty()),
        timeout_secs: body.timeout_secs,
    };
    let for_writer = name.clone();
    let wrote = mcp_edit(&st, move |text| {
        eclipse_core::config::mcp_update(text, &for_writer, move |spec| {
            spec.transport = edit.transport;
            spec.command = edit.command;
            spec.args = edit.args;
            spec.url = edit.url;
            spec.prefix = edit.prefix;
            spec.policy = edit.policy;
            spec.token_env = edit.token_env;
            if edit.timeout_secs.is_some() {
                spec.timeout_secs = edit.timeout_secs;
            }
        })
        .map_err(mcp_writer_error)
    })
    .await;
    let cfg = match wrote {
        Ok(cfg) => cfg,
        Err((status, why)) => return error(status, why).into_response(),
    };
    match mcp_row_after(cfg, &name).await {
        Ok(row) => Json(row).into_response(),
        Err((status, why)) => error(status, why).into_response(),
    }
}

/// `POST /api/mcp/:name/enabled` — the row's switch: `disabled = true` written into that entry,
/// the way `eclipse mcp disable` writes it. Its own route for the same reason cron's is: a
/// toggle is one bit, and resending a whole form would overwrite another tab's newer edit.
async fn set_mcp_enabled(
    State(st): State<Shared>,
    Path(name): Path<String>,
    Json(body): Json<EnabledBody>,
) -> Response {
    let for_writer = name.clone();
    let wrote = mcp_edit(&st, move |text| {
        eclipse_core::config::mcp_set_disabled(text, &for_writer, !body.enabled)
            .map_err(mcp_writer_error)
    })
    .await;
    let cfg = match wrote {
        Ok(cfg) => cfg,
        Err((status, why)) => return error(status, why).into_response(),
    };
    match mcp_row_after(cfg, &name).await {
        Ok(row) => Json(row).into_response(),
        Err((status, why)) => error(status, why).into_response(),
    }
}

/// `POST /api/mcp/:name/test` — the same start-and-report the listing runs, for the one server,
/// answering with what it reported: the protocol it speaks, its own name and version, the tools
/// it listed, or the reason it did not. `mcp_report` is per-load and this builds a fresh one, so
/// the button re-runs the handshake rather than replaying a cache — which is the point of a
/// button whose whole job is turning "configured" into "works".
async fn test_mcp(State(st): State<Shared>, Path(name): Path<String>) -> Response {
    if let Err((status, why)) = mcp_config_path(&st) {
        return error(status, why).into_response();
    }
    let cfg = match config_now(&st).await {
        Ok(cfg) => cfg,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let wanted = name.clone();
    let Some(rows) = blocking(move || mcp_listing(&cfg)).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the blocking pool did not take the run; try again",
        )
        .into_response();
    };
    match rows.0.into_iter().find(|r| r["name"] == wanted) {
        Some(row) => Json(row).into_response(),
        None => error(
            StatusCode::NOT_FOUND,
            format!("no MCP server is called `{name}` — the list shows the names this build sees"),
        )
        .into_response(),
    }
}

/// `DELETE /api/mcp/:name` — the entry goes; a server a plugin declared is not this file's to
/// delete, and the writer's sentence says which entries the file does have.
async fn remove_mcp(State(st): State<Shared>, Path(name): Path<String>) -> Response {
    let for_writer = name.clone();
    let wrote = mcp_edit(&st, move |text| {
        eclipse_core::config::mcp_remove(text, &for_writer).map_err(mcp_writer_error)
    })
    .await;
    match wrote {
        Ok(_) => Json(json!({ "name": name, "removed": true })).into_response(),
        Err((status, why)) => error(status, why).into_response(),
    }
}

// ---------------------------------------------------------------------------------------------
// Routes: `[provider]`, `[[provider.route]]` and role keys, seen and edited from the dashboard
// ---------------------------------------------------------------------------------------------

/// Double-option deserializer for patchable optional fields: omitted → `None` (leave untouched),
/// `null` → `Some(None)` (clear), value → `Some(Some(v))` (set).
fn some_option_of<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// Which `config.toml` the route entries live in, or the refusal that says this process has none.
fn route_config_path(st: &AppState) -> Result<std::path::PathBuf, Refusal> {
    st.write_path().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "this dashboard was started without a config file, so it has no routes to show or edit"
            .to_string(),
    ))
}

/// Quote a string as a TOML basic string literal without depending on the `toml` crate.
fn toml_quote_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Render a list of strings as a TOML array literal (`["a", "b"]`).
fn toml_string_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|s| toml_quote_str(s)).collect();
    format!("[{}]", quoted.join(", "))
}

/// Format a finite float as a TOML float literal (`0.7`, `1.0`).
fn toml_float(v: f64) -> Result<String, Refusal> {
    if !v.is_finite() {
        return Err((
            StatusCode::BAD_REQUEST,
            "`temperature` must be a finite number".to_string(),
        ));
    }
    let s = v.to_string();
    Ok(if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{s}.0")
    })
}

/// Whether a URL query parameter name looks like a credential.
fn is_secret_query_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || matches!(lower.as_str(), "key" | "auth" | "pwd" | "sig" | "signature")
}

/// Redact userinfo (`https://user:pass@host/v1` → `https://<redacted>@host/v1`) and secret-looking
/// query parameters before returning a `base_url` to the page.
fn redact_url_userinfo(text: &str) -> String {
    let (body, fragment) = match text.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (text, None),
    };
    let (before_query, query) = match body.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (body, None),
    };
    let mut changed = false;
    let head = match before_query.find("://") {
        Some(scheme_end) => {
            let start = scheme_end + 3;
            let rest = &before_query[start..];
            let authority_end = rest.find('/').unwrap_or(rest.len());
            match rest[..authority_end].rfind('@') {
                Some(at) => {
                    changed = true;
                    format!("{}<redacted>{}", &before_query[..start], &rest[at..])
                }
                None => before_query.to_string(),
            }
        }
        None => before_query.to_string(),
    };
    let query = query.map(|q| {
        let pairs: Vec<String> = q
            .split('&')
            .map(|pair| {
                let name = pair.split_once('=').map(|(n, _)| n).unwrap_or(pair);
                if !name.is_empty() && is_secret_query_param(name) {
                    changed = true;
                    format!("{name}=<redacted>")
                } else {
                    pair.to_string()
                }
            })
            .collect();
        pairs.join("&")
    });
    if !changed {
        return text.to_string();
    }
    let mut out = head;
    if let Some(q) = query {
        out.push('?');
        out.push_str(&q);
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Mirrors `ProviderConfig::declares_connection` (private in `eclipse-core`).
fn provider_declares_connection(p: &eclipse_core::config::ProviderConfig) -> bool {
    !p.base_url.trim().is_empty()
        || !p.model.trim().is_empty()
        || p.api_key.is_some()
        || p.api_key_env.is_some()
}

/// Facts extracted from one raw config file (before env-var resolution or `${VAR}` expansion) so
/// the listing knows which layer declared each route and whether a literal `api_key` sits on disk.
#[derive(Default)]
struct RawRouteFacts {
    has_default: bool,
    default_literal_key: bool,
    routes: HashMap<String, bool>,
}

fn raw_route_facts(text: &str) -> RawRouteFacts {
    let Ok(cfg) = eclipse_core::config::Config::from_toml_str(text) else {
        return RawRouteFacts::default();
    };
    let is_literal = |k: Option<&str>| k.is_some_and(|v| !v.is_empty() && !v.contains("${"));
    let mut routes = HashMap::new();
    for r in &cfg.provider.route {
        routes.insert(r.name.clone(), is_literal(r.config.api_key.as_deref()));
    }
    RawRouteFacts {
        has_default: provider_declares_connection(&cfg.provider),
        default_literal_key: is_literal(cfg.provider.api_key.as_deref()),
        routes,
    }
}

fn read_route_layers(st: &AppState) -> (RawRouteFacts, Option<RawRouteFacts>) {
    let write_path = st.write_path();
    let base_path = st.config_path.as_ref();
    let is_overlay = match (base_path, write_path.as_ref()) {
        (Some(base), Some(target)) => base != target,
        _ => false,
    };
    let read_facts = |path: Option<&std::path::Path>| -> RawRouteFacts {
        path.and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| raw_route_facts(&t))
            .unwrap_or_default()
    };
    if is_overlay {
        (
            read_facts(base_path.map(std::path::PathBuf::as_path)),
            Some(read_facts(write_path.as_deref())),
        )
    } else {
        (
            read_facts(
                write_path
                    .as_deref()
                    .or_else(|| base_path.map(std::path::PathBuf::as_path)),
            ),
            None,
        )
    }
}

fn route_defined_in(
    name: &str,
    base: &RawRouteFacts,
    overlay: Option<&RawRouteFacts>,
) -> &'static str {
    let in_layer = |facts: &RawRouteFacts| -> bool {
        if name == eclipse_core::config::DEFAULT_ROUTE {
            facts.has_default
        } else {
            facts.routes.contains_key(name)
        }
    };
    match (in_layer(base), overlay.is_some_and(in_layer)) {
        (true, true) => "both",
        (false, true) => "overlay",
        (true, false) | (false, false) => "base",
    }
}

fn route_has_literal_key(
    cfg: &eclipse_core::config::Config,
    name: &str,
    base: &RawRouteFacts,
    overlay: Option<&RawRouteFacts>,
) -> bool {
    if name == eclipse_core::config::DEFAULT_ROUTE {
        if overlay.is_some_and(|o| o.default_literal_key) {
            true
        } else {
            base.default_literal_key && cfg.provider.api_key.is_some()
        }
    } else if let Some(lit) = overlay.and_then(|o| o.routes.get(name).copied()) {
        lit
    } else {
        base.routes.get(name).copied().unwrap_or(false)
    }
}

/// Same privacy model as MCP's `token` column: report where the key resolves from (`env`, `.env`,
/// `literal` or `unset`), never the key itself.
fn route_key_status(
    is_default: bool,
    api_key_env: Option<&str>,
    api_key_literal: bool,
    cfg: &eclipse_core::config::Config,
) -> &'static str {
    let lookup_source = |var: &str| -> Option<&'static str> {
        if eclipse_core::config::process_env(var).is_some_and(|v| !v.is_empty()) {
            Some("env")
        } else if cfg.dotenv.values.get(var).is_some_and(|v| !v.is_empty()) {
            Some(".env")
        } else {
            None
        }
    };
    if is_default {
        if let Some(src) = lookup_source("ECLIPSE_API_KEY") {
            return src;
        }
    }
    if let Some(var) = api_key_env.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(src) = lookup_source(var) {
            return src;
        }
    }
    if api_key_literal {
        "literal"
    } else {
        "unset"
    }
}

fn route_matches_slot(slot: &str, route: &eclipse_core::config::NamedRoute) -> bool {
    let s = slot.trim();
    !s.is_empty()
        && (s == route.name
            || (route.name == eclipse_core::config::DEFAULT_ROUTE && s == route.label))
}

fn route_roles_for(
    cfg: &eclipse_core::config::Config,
    route: &eclipse_core::config::NamedRoute,
) -> Vec<String> {
    let mut roles = Vec::new();
    if let Some(list) = cfg.provider.fallback.as_deref() {
        for (i, hop) in list.iter().enumerate() {
            if route_matches_slot(hop, route) {
                roles.push(format!("fallback#{}", i + 1));
            }
        }
    }
    for (role_name, slot) in [
        ("aux", cfg.provider.aux.as_deref()),
        ("approver", cfg.provider.approver.as_deref()),
        ("title", cfg.provider.title.as_deref()),
        ("judge", cfg.provider.judge.as_deref()),
        ("delegate", cfg.provider.delegate.as_deref()),
    ] {
        if slot.is_some_and(|s| route_matches_slot(s, route)) {
            roles.push(role_name.to_string());
        }
    }
    if route_matches_slot(&cfg.vision.route, route) {
        roles.push("vision.route".to_string());
    }
    if route_matches_slot(&cfg.audio.transcribe, route) {
        roles.push("audio.transcribe".to_string());
    }
    if route_matches_slot(&cfg.audio.speak, route) {
        roles.push("audio.speak".to_string());
    }
    if cfg
        .flares
        .routes
        .as_deref()
        .is_some_and(|list| list.iter().any(|s| route_matches_slot(s, route)))
    {
        roles.push("flares.routes".to_string());
    }
    roles
}

fn route_chain_position(
    cfg: &eclipse_core::config::Config,
    route: &eclipse_core::config::NamedRoute,
) -> Option<usize> {
    if let Some(list) = cfg.provider.fallback.as_deref().filter(|l| !l.is_empty()) {
        list.iter()
            .position(|hop| route_matches_slot(hop, route))
            .map(|i| i + 1)
    } else if route.name == eclipse_core::config::DEFAULT_ROUTE
        && (provider_declares_connection(&cfg.provider) || cfg.provider.route.is_empty())
    {
        Some(1)
    } else {
        None
    }
}

fn route_row(
    cfg: &eclipse_core::config::Config,
    route: &eclipse_core::config::NamedRoute,
    base: &RawRouteFacts,
    overlay: Option<&RawRouteFacts>,
) -> serde_json::Value {
    let is_default = route.name == eclipse_core::config::DEFAULT_ROUTE;
    let defined_in = route_defined_in(&route.name, base, overlay);
    let deletable = !is_default && !(overlay.is_some() && defined_in == "base");
    let api_key_literal = route_has_literal_key(cfg, &route.name, base, overlay);
    let api_key_status = route_key_status(
        is_default,
        route.config.api_key_env.as_deref(),
        api_key_literal,
        cfg,
    );
    let label = if is_default {
        cfg.provider.name.clone()
    } else {
        None
    };
    let chain_position = route_chain_position(cfg, route);
    json!({
        "name": route.name,
        "label": label,
        "is_default": is_default,
        "deletable": deletable,
        "base_url": redact_url_userinfo(&route.config.base_url),
        "model": route.config.model,
        "profile": route.config.profile,
        "api_key_env": route.config.api_key_env,
        "api_key_status": api_key_status,
        "api_key_literal": api_key_literal,
        "timeout_secs": route.config.timeout_secs,
        "stream": route.config.stream,
        "reasoning_effort": route.config.reasoning_effort,
        "vision": route.config.vision,
        "max_tokens": route.config.max_tokens,
        "temperature": route.config.temperature,
        "context_budget_tokens": route.config.context_budget_tokens,
        "max_parallel": route.max_parallel,
        "group": route.group,
        "in_chain": chain_position.is_some(),
        "chain_position": chain_position,
        "roles": route_roles_for(cfg, route),
        "defined_in": defined_in,
    })
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Configured role assignments plus their effective resolved routes (matching `Config::chain`).
fn roles_json(cfg: &eclipse_core::config::Config) -> serde_json::Value {
    let eff_fallback: Vec<String> = match cfg.provider.fallback.as_deref() {
        Some(list) if !list.is_empty() => list.to_vec(),
        _ if provider_declares_connection(&cfg.provider) || cfg.provider.route.is_empty() => {
            vec![eclipse_core::config::DEFAULT_ROUTE.to_string()]
        }
        _ => Vec::new(),
    };
    let primary = eff_fallback.first().cloned();
    let eff_aux = cfg.provider.aux.clone().or_else(|| primary.clone());
    let eff_approver = cfg
        .provider
        .approver
        .clone()
        .or_else(|| cfg.provider.aux.clone())
        .or_else(|| primary.clone());
    let eff_title = cfg
        .provider
        .title
        .clone()
        .or_else(|| cfg.provider.aux.clone())
        .or_else(|| primary.clone());
    let eff_judge = cfg
        .provider
        .judge
        .clone()
        .or_else(|| cfg.provider.aux.clone())
        .or_else(|| primary.clone());
    let eff_delegate = cfg.provider.delegate.clone().or(primary);
    let vision_route = non_empty_trimmed(&cfg.vision.route);
    let audio_transcribe = non_empty_trimmed(&cfg.audio.transcribe);
    let audio_speak = non_empty_trimmed(&cfg.audio.speak);
    let eff_flares: Vec<String> = cfg
        .flares
        .routes
        .clone()
        .unwrap_or_else(|| cfg.declared_routes().into_iter().map(|r| r.name).collect());
    let items = json!([
        {
            "key": "fallback",
            "label": "fallback chain",
            "about": eclipse_core::config::about("provider.fallback"),
            "value": cfg.provider.fallback,
            "effective": eff_fallback,
            "kind": "many",
        },
        {
            "key": "aux",
            "label": "housekeeping",
            "about": eclipse_core::config::about("provider.aux"),
            "value": cfg.provider.aux,
            "effective": eff_aux,
            "kind": "one",
        },
        {
            "key": "approver",
            "label": "approval verdicts",
            "about": eclipse_core::config::about("provider.approver"),
            "value": cfg.provider.approver,
            "effective": eff_approver,
            "kind": "one",
        },
        {
            "key": "title",
            "label": "session titles",
            "about": eclipse_core::config::about("provider.title"),
            "value": cfg.provider.title,
            "effective": eff_title,
            "kind": "one",
        },
        {
            "key": "judge",
            "label": "judgements",
            "about": eclipse_core::config::about("provider.judge"),
            "value": cfg.provider.judge,
            "effective": eff_judge,
            "kind": "one",
        },
        {
            "key": "delegate",
            "label": "delegated children",
            "about": eclipse_core::config::about("provider.delegate"),
            "value": cfg.provider.delegate,
            "effective": eff_delegate,
            "kind": "one",
        },
        {
            "key": "vision.route",
            "label": "vision",
            "about": eclipse_core::config::about("vision.route"),
            "value": vision_route,
            "effective": vision_route,
            "kind": "one",
        },
        {
            "key": "audio.transcribe",
            "label": "speech-to-text",
            "about": eclipse_core::config::about("audio.transcribe"),
            "value": audio_transcribe,
            "effective": audio_transcribe,
            "kind": "one",
        },
        {
            "key": "audio.speak",
            "label": "text-to-speech",
            "about": eclipse_core::config::about("audio.speak"),
            "value": audio_speak,
            "effective": audio_speak,
            "kind": "one",
        },
        {
            "key": "flares.routes",
            "label": "flare routes",
            "about": eclipse_core::config::about("flares.routes"),
            "value": cfg.flares.routes,
            "effective": eff_flares,
            "kind": "many",
        },
    ]);
    json!({
        "fallback": cfg.provider.fallback,
        "aux": cfg.provider.aux,
        "approver": cfg.provider.approver,
        "title": cfg.provider.title,
        "judge": cfg.provider.judge,
        "delegate": cfg.provider.delegate,
        "vision.route": vision_route,
        "audio.transcribe": audio_transcribe,
        "audio.speak": audio_speak,
        "flares.routes": cfg.flares.routes,
        "effective": {
            "fallback": eff_fallback,
            "aux": eff_aux,
            "approver": eff_approver,
            "title": eff_title,
            "judge": eff_judge,
            "delegate": eff_delegate,
            "vision.route": vision_route,
            "audio.transcribe": audio_transcribe,
            "audio.speak": audio_speak,
            "flares.routes": eff_flares,
        },
        "items": items,
    })
}

/// Server-owned presets for adding a route, so the page names no wire profile or endpoint of its
/// own. Each preset prefills only what it actually knows and never invents a base URL.
fn route_presets() -> serde_json::Value {
    json!([
        {
            "id": "local",
            "label": "a local server",
            "profile": "custom",
            "base_url": serde_json::Value::Null,
            "api_key_env": serde_json::Value::Null,
        },
        {
            "id": "ollama",
            "label": "Ollama on this machine",
            "profile": "openai",
            "base_url": "http://127.0.0.1:11434/v1",
            "api_key_env": serde_json::Value::Null,
        },
        {
            "id": "ollama-cloud",
            "label": "Ollama Cloud",
            "profile": "ollama-cloud",
            "base_url": "https://ollama.com/v1",
            "api_key_env": "OLLAMA_API_KEY",
        },
        {
            "id": "openai",
            "label": "an OpenAI-compatible API",
            "profile": "openai",
            "base_url": serde_json::Value::Null,
            "api_key_env": serde_json::Value::Null,
        },
        {
            "id": "custom",
            "label": "custom",
            "profile": serde_json::Value::Null,
            "base_url": serde_json::Value::Null,
            "api_key_env": serde_json::Value::Null,
        },
    ])
}

/// Server-owned defaults for a route's optional advanced fields, shown as placeholders rather than
/// written unless the person types a value.
fn route_defaults() -> serde_json::Value {
    let d = eclipse_core::config::ProviderConfig::default();
    json!({
        "timeout_secs": d.timeout_secs,
        "stream": d.stream,
        "reasoning_effort": eclipse_core::reasoning::SHIPPED_DEFAULT,
        "context_budget_tokens": d.context_budget_tokens,
    })
}

/// Built-in wire profiles plus any plugin-declared profiles the live agent loaded.
fn wire_profiles_list(st: &AppState) -> Vec<String> {
    let mut out = vec![
        "openai".to_string(),
        "custom".to_string(),
        "ollama-cloud".to_string(),
    ];
    if let Some(agent) = st.agent() {
        for p in agent.plugins().provider_profiles() {
            if !out.iter().any(|known| known == &p.name) {
                out.push(p.name);
            }
        }
    }
    out
}

enum RouteError {
    Plain(StatusCode, String),
    Referenced {
        name: String,
        referenced_by: Vec<&'static str>,
    },
}

impl RouteError {
    fn into_response(self) -> Response {
        match self {
            RouteError::Plain(status, msg) => error(status, msg).into_response(),
            RouteError::Referenced {
                name,
                referenced_by,
            } => (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": format!(
                        "route `{name}` is still referenced by {}; pass `?detach=true` to \
                         detach and remove it",
                        referenced_by.join(", ")
                    ),
                    "referenced_by": referenced_by,
                })),
            )
                .into_response(),
        }
    }
}

fn route_writer_error(why: String) -> RouteError {
    let status = if why.starts_with("no `[[provider.route]]` entry") {
        StatusCode::NOT_FOUND
    } else if why.contains("is already declared at line") {
        StatusCode::CONFLICT
    } else if why.starts_with("that route is not usable")
        || why.starts_with("an edit does not rename")
        || why.starts_with("that would not load")
        || why.starts_with("the route `")
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    RouteError::Plain(status, why)
}

struct RouteEditDone<T> {
    cfg: eclipse_core::config::Config,
    extra: T,
    base_facts: RawRouteFacts,
    overlay_facts: Option<RawRouteFacts>,
}

/// Read `st.write_path()`, apply `edit`, prove the edited text by re-parsing (`Config::load_with_text`
/// plus `validate_routes` and `check`), write with `save_config_text` (0600), and return the
/// proved config — all inside `st.config_writes` on the blocking pool.
async fn route_edit<T, Edit, Check>(
    st: &AppState,
    edit: Edit,
    check: Check,
) -> Result<RouteEditDone<T>, RouteError>
where
    T: Send + 'static,
    Edit: FnOnce(
            &str,
            Option<&str>,
            Option<&eclipse_core::config::Config>,
        ) -> Result<(String, T), RouteError>
        + Send
        + 'static,
    Check: FnOnce(&eclipse_core::config::Config) -> Result<(), RouteError> + Send + 'static,
{
    let path = route_config_path(st).map_err(|(s, m)| RouteError::Plain(s, m))?;
    let base = st.config_path.clone();
    let profile = st.profile.clone();
    let writes = st.config_writes.clone();
    let written = blocking(move || -> Result<RouteEditDone<T>, RouteError> {
        let _one_writer = writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(RouteError::Plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("{}: {e}", path.display()),
                ))
            }
        };
        let is_overlay = base.as_ref().is_some_and(|base_path| *base_path != path);
        let base_text = is_overlay.then(|| {
            base.as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default()
        });
        let load_from = |edited: &str| {
            if is_overlay {
                eclipse_core::config::Config::load_with_text(
                    base.as_deref(),
                    profile.as_deref(),
                    base_text.as_deref().unwrap_or_default(),
                    Some(edited),
                    &eclipse_core::config::process_env,
                )
            } else {
                eclipse_core::config::Config::load_with_text(
                    base.as_deref(),
                    profile.as_deref(),
                    edited,
                    None,
                    &eclipse_core::config::process_env,
                )
            }
        };
        let current_cfg = load_from(&text).ok();
        let (edited, extra) = edit(&text, base_text.as_deref(), current_cfg.as_ref())?;
        let cfg = load_from(&edited)
            .map_err(|e| RouteError::Plain(StatusCode::BAD_REQUEST, e.to_string()))?;
        cfg.validate_routes()
            .map_err(|e| RouteError::Plain(StatusCode::BAD_REQUEST, e.to_string()))?;
        check(&cfg)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                RouteError::Plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("{}: {e}", dir.display()),
                )
            })?;
        }
        eclipse_core::config::save_config_text(&path, &edited)
            .map_err(|e| RouteError::Plain(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let (base_facts, overlay_facts) = if is_overlay {
            (
                raw_route_facts(base_text.as_deref().unwrap_or_default()),
                Some(raw_route_facts(&edited)),
            )
        } else {
            (raw_route_facts(&edited), None)
        };
        Ok(RouteEditDone {
            cfg,
            extra,
            base_facts,
            overlay_facts,
        })
    })
    .await;
    match written {
        Some(res) => res,
        None => Err(RouteError::Plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the write did not finish".to_string(),
        )),
    }
}

/// `GET /api/routes` — every declared route, its role assignments, effective role resolution and
/// available wire profiles. Never returns a literal API key, and redacts userinfo in `base_url`.
async fn list_routes(State(st): State<Shared>) -> Response {
    let write_path = match route_config_path(&st) {
        Ok(path) => path,
        Err((status, why)) => return error(status, why).into_response(),
    };
    let cfg = match config_now(&st).await {
        Ok(cfg) => cfg,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let home = cfg.home(&eclipse_core::config::process_env);
    let path = short_path(&write_path, home.as_deref());
    let st_layers = st.clone();
    let Some((base_facts, overlay_facts)) = blocking(move || read_route_layers(&st_layers)).await
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the blocking pool did not take the read; try again",
        )
        .into_response();
    };
    let routes: Vec<serde_json::Value> = cfg
        .declared_routes()
        .iter()
        .map(|r| route_row(&cfg, r, &base_facts, overlay_facts.as_ref()))
        .collect();
    Json(json!({
        "profile": cfg.profile_name(),
        "path": path,
        "configured": st.agent().is_some(),
        "routes": routes,
        "roles": roles_json(&cfg),
        "wire_profiles": wire_profiles_list(&st),
        "presets": route_presets(),
        "defaults": route_defaults(),
    }))
    .into_response()
}

/// What `POST /api/routes` and `PUT /api/routes/:name` accept.
///
/// Secret semantics on `api_key`: absent or `null` leaves the stored literal alone; `""` clears
/// it; a non-empty string replaces it. Optional scalar fields use double-option deserialisation so
/// `null` clears them and omitting the field leaves them untouched.
#[derive(Deserialize)]
struct RouteWrite {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "some_option_of")]
    label: Option<Option<String>>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, deserialize_with = "some_option_of")]
    profile: Option<Option<String>>,
    #[serde(default, deserialize_with = "some_option_of")]
    api_key_env: Option<Option<String>>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default, deserialize_with = "some_option_of")]
    reasoning_effort: Option<Option<String>>,
    #[serde(default, deserialize_with = "some_option_of")]
    vision: Option<Option<bool>>,
    #[serde(default, deserialize_with = "some_option_of")]
    max_tokens: Option<Option<u32>>,
    #[serde(default, deserialize_with = "some_option_of")]
    temperature: Option<Option<f64>>,
    #[serde(default)]
    context_budget_tokens: Option<usize>,
    #[serde(default, deserialize_with = "some_option_of")]
    max_parallel: Option<Option<usize>>,
    #[serde(default, deserialize_with = "some_option_of")]
    group: Option<Option<String>>,
    #[serde(default)]
    add_to_fallback: bool,
}

fn clean_opt_string(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn apply_route_fields(route: &mut eclipse_core::config::RouteConfig, body: &RouteWrite) {
    if let Some(url) = &body.base_url {
        route.config.base_url = url.trim().to_string();
    }
    if let Some(model) = &body.model {
        route.config.model = model.trim().to_string();
    }
    if let Some(profile) = &body.profile {
        route.config.profile = clean_opt_string(profile.clone());
    }
    if let Some(env_var) = &body.api_key_env {
        route.config.api_key_env = clean_opt_string(env_var.clone());
    }
    if let Some(key) = &body.api_key {
        route.config.api_key = (!key.is_empty()).then(|| key.clone());
    }
    if let Some(timeout) = body.timeout_secs {
        route.config.timeout_secs = timeout;
    }
    if let Some(stream) = body.stream {
        route.config.stream = stream;
    }
    if let Some(effort) = &body.reasoning_effort {
        route.config.reasoning_effort = clean_opt_string(effort.clone());
    }
    if let Some(vision) = body.vision {
        route.config.vision = vision;
    }
    if let Some(max_tokens) = body.max_tokens {
        route.config.max_tokens = max_tokens;
    }
    if let Some(temp) = body.temperature {
        route.config.temperature = temp;
    }
    if let Some(budget) = body.context_budget_tokens {
        route.config.context_budget_tokens = budget;
    }
    if let Some(max_parallel) = body.max_parallel {
        route.max_parallel = max_parallel;
    }
    if let Some(group) = &body.group {
        route.group = clean_opt_string(group.clone());
    }
}

/// `POST /api/routes` — create one `[[provider.route]]` block, optionally appending it to
/// `[provider] fallback` in the same proved edit.
async fn add_route(State(st): State<Shared>, Json(body): Json<RouteWrite>) -> Response {
    let name = body.name.clone().unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "`name` is required: pick 1–32 letters, digits, `-` or `_`",
        )
        .into_response();
    }
    if let Some(Some(temp)) = body.temperature {
        if let Err((status, why)) = toml_float(temp) {
            return error(status, why).into_response();
        }
    }
    let mut route = eclipse_core::config::RouteConfig {
        name: name.clone(),
        max_parallel: None,
        group: None,
        config: eclipse_core::config::ProviderConfig::default(),
    };
    apply_route_fields(&mut route, &body);
    if let Err(why) = eclipse_core::config::validate_route(&route) {
        return error(StatusCode::BAD_REQUEST, why).into_response();
    }
    let add_to_fallback = body.add_to_fallback;
    let route_name = name.clone();
    let written = route_edit(
        &st,
        move |text, _base_text, current_cfg| {
            if let Some(cfg) = current_cfg {
                if cfg.declared_routes().iter().any(|r| r.name == route_name) {
                    return Err(RouteError::Plain(
                        StatusCode::CONFLICT,
                        format!("route `{route_name}` is already declared"),
                    ));
                }
            }
            let mut edited =
                eclipse_core::config::route_add(text, &route).map_err(route_writer_error)?;
            if add_to_fallback {
                let next_chain: Vec<String> = match current_cfg
                    .and_then(|c| c.provider.fallback.as_ref())
                    .filter(|list| !list.is_empty())
                {
                    Some(existing) => {
                        let mut list = existing.clone();
                        if !list.iter().any(|r| r.trim() == route_name) {
                            list.push(route_name.clone());
                        }
                        list
                    }
                    None => {
                        let has_default =
                            current_cfg.is_some_and(|c| provider_declares_connection(&c.provider));
                        if has_default {
                            vec![
                                eclipse_core::config::DEFAULT_ROUTE.to_string(),
                                route_name.clone(),
                            ]
                        } else {
                            vec![route_name.clone()]
                        }
                    }
                };
                edited = eclipse_core::config::toml_set_value(
                    &edited,
                    "provider",
                    "fallback",
                    &toml_string_list(&next_chain),
                );
            }
            Ok((edited, ()))
        },
        |_| Ok(()),
    )
    .await;
    let done = match written {
        Ok(done) => done,
        Err(err) => return err.into_response(),
    };
    let reload_error = reload_runtime(&st, done.cfg.clone()).await.err();
    let Some(saved) = done
        .cfg
        .declared_routes()
        .into_iter()
        .find(|r| r.name == name)
    else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("route `{name}` was written but did not read back"),
        )
        .into_response();
    };
    let row = route_row(
        &done.cfg,
        &saved,
        &done.base_facts,
        done.overlay_facts.as_ref(),
    );
    (
        StatusCode::CREATED,
        Json(json!({
            "route": row,
            "roles": roles_json(&done.cfg),
            "configured": st.agent().is_some(),
            "applies": eclipse_core::config::Applies::NextRun.as_str(),
            "reload_error": reload_error,
        })),
    )
        .into_response()
}

/// Apply `RouteWrite` directly to `[provider]` lines, leaving comments and keys the form does not
/// carry (`extra_body`, `stop`, `tool_choice`, `top_p`, `seed`, `parallel_tool_calls`, retry keys)
/// untouched.
fn edit_default_provider_text(
    text: &str,
    body: &RouteWrite,
    is_overlay: bool,
) -> Result<String, RouteError> {
    let mut edited = text.to_string();
    let set_opt_str = |edited: String, key: &str, value: &Option<Option<String>>| -> String {
        match value {
            None => edited,
            Some(opt) => match clean_opt_string(opt.clone()) {
                Some(v) => eclipse_core::config::toml_set_string(&edited, "provider", key, &v),
                None if is_overlay => {
                    eclipse_core::config::toml_set_string(&edited, "provider", key, "")
                }
                None => eclipse_core::config::toml_comment_out(&edited, "provider", key),
            },
        }
    };
    edited = set_opt_str(edited, "name", &body.label);
    if let Some(url) = &body.base_url {
        edited = eclipse_core::config::toml_set_string(&edited, "provider", "base_url", url.trim());
    }
    if let Some(model) = &body.model {
        edited = eclipse_core::config::toml_set_string(&edited, "provider", "model", model.trim());
    }
    edited = set_opt_str(edited, "profile", &body.profile);
    edited = set_opt_str(edited, "api_key_env", &body.api_key_env);
    if let Some(key) = &body.api_key {
        if key.is_empty() {
            edited = if is_overlay {
                eclipse_core::config::toml_set_string(&edited, "provider", "api_key", "")
            } else {
                eclipse_core::config::toml_comment_out(&edited, "provider", "api_key")
            };
        } else {
            edited = eclipse_core::config::toml_set_string(&edited, "provider", "api_key", key);
        }
    }
    if let Some(timeout) = body.timeout_secs {
        edited = eclipse_core::config::toml_set_value(
            &edited,
            "provider",
            "timeout_secs",
            &timeout.to_string(),
        );
    }
    if let Some(stream) = body.stream {
        edited = eclipse_core::config::toml_set_value(
            &edited,
            "provider",
            "stream",
            &stream.to_string(),
        );
    }
    edited = set_opt_str(edited, "reasoning_effort", &body.reasoning_effort);
    if let Some(vision) = body.vision {
        edited = match vision {
            Some(b) => {
                eclipse_core::config::toml_set_value(&edited, "provider", "vision", &b.to_string())
            }
            None => eclipse_core::config::toml_comment_out(&edited, "provider", "vision"),
        };
    }
    if let Some(max_tokens) = body.max_tokens {
        edited = match max_tokens {
            Some(n) => eclipse_core::config::toml_set_value(
                &edited,
                "provider",
                "max_tokens",
                &n.to_string(),
            ),
            None => eclipse_core::config::toml_comment_out(&edited, "provider", "max_tokens"),
        };
    }
    if let Some(temp) = body.temperature {
        edited = match temp {
            Some(f) => {
                let rendered = toml_float(f).map_err(|(s, m)| RouteError::Plain(s, m))?;
                eclipse_core::config::toml_set_value(&edited, "provider", "temperature", &rendered)
            }
            None => eclipse_core::config::toml_comment_out(&edited, "provider", "temperature"),
        };
    }
    if let Some(budget) = body.context_budget_tokens {
        edited = eclipse_core::config::toml_set_value(
            &edited,
            "provider",
            "context_budget_tokens",
            &budget.to_string(),
        );
    }
    Ok(edited)
}

/// `PUT /api/routes/:name` — edit a route in place (`default` edits `[provider]`, including its
/// `name` label). Refuses a rename, applies secret semantics for `api_key`, and preserves every
/// key the form does not carry.
async fn update_route(
    State(st): State<Shared>,
    Path(name): Path<String>,
    Json(body): Json<RouteWrite>,
) -> Response {
    if let Some(named) = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        if named != name {
            return error(
                StatusCode::BAD_REQUEST,
                format!(
                    "this is route `{name}`, and an edit does not rename it — remove it and add \
                     `{named}` instead"
                ),
            )
            .into_response();
        }
    }
    if let Some(Some(temp)) = body.temperature {
        if let Err((status, why)) = toml_float(temp) {
            return error(status, why).into_response();
        }
    }
    let is_default = name == eclipse_core::config::DEFAULT_ROUTE;
    if is_default
        && (body.max_parallel.flatten().is_some()
            || body
                .group
                .as_ref()
                .and_then(|g| g.as_deref())
                .is_some_and(|g| !g.trim().is_empty()))
    {
        return error(
            StatusCode::BAD_REQUEST,
            "`max_parallel` and `group` belong on a named `[[provider.route]]`, not under \
             `[provider]`",
        )
        .into_response();
    }
    let target_name = name.clone();
    let written = route_edit(
        &st,
        move |text, base_text, _current_cfg| {
            if is_default {
                let edited = edit_default_provider_text(text, &body, base_text.is_some())?;
                return Ok((edited, ()));
            }
            // Under a profile overlay, a route declared only in base can be overridden by copying
            // its base definition into the overlay and applying the form's fields.
            let in_target = eclipse_core::config::route_names_in_text(text)
                .map(|names| names.iter().any(|n| n == &target_name))
                .unwrap_or(false);
            if !in_target {
                if let Some(base_src) = base_text {
                    if let Ok(base_cfg) = eclipse_core::config::Config::from_toml_str(base_src) {
                        if let Some(mut base_route) = base_cfg
                            .provider
                            .route
                            .into_iter()
                            .find(|r| r.name == target_name)
                        {
                            apply_route_fields(&mut base_route, &body);
                            let edited = eclipse_core::config::route_add(text, &base_route)
                                .map_err(route_writer_error)?;
                            return Ok((edited, ()));
                        }
                    }
                }
            }
            let edited = eclipse_core::config::route_update(text, &target_name, |route| {
                apply_route_fields(route, &body);
            })
            .map_err(route_writer_error)?;
            Ok((edited, ()))
        },
        move |cfg| {
            if is_default && provider_declares_connection(&cfg.provider) {
                let mut check_cfg = cfg.provider.clone();
                check_cfg.fallback = None;
                check_cfg.aux = None;
                check_cfg.approver = None;
                check_cfg.title = None;
                check_cfg.judge = None;
                check_cfg.delegate = None;
                check_cfg.route.clear();
                let probe = eclipse_core::config::RouteConfig {
                    name: eclipse_core::config::DEFAULT_ROUTE.to_string(),
                    max_parallel: None,
                    group: None,
                    config: check_cfg,
                };
                eclipse_core::config::validate_route(&probe)
                    .map_err(|why| RouteError::Plain(StatusCode::BAD_REQUEST, why))?;
            }
            Ok(())
        },
    )
    .await;
    let done = match written {
        Ok(done) => done,
        Err(err) => return err.into_response(),
    };
    let reload_error = reload_runtime(&st, done.cfg.clone()).await.err();
    let Some(saved) = done
        .cfg
        .declared_routes()
        .into_iter()
        .find(|r| r.name == name)
    else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("route `{name}` was written but did not read back"),
        )
        .into_response();
    };
    let row = route_row(
        &done.cfg,
        &saved,
        &done.base_facts,
        done.overlay_facts.as_ref(),
    );
    Json(json!({
        "route": row,
        "roles": roles_json(&done.cfg),
        "configured": st.agent().is_some(),
        "applies": eclipse_core::config::Applies::NextRun.as_str(),
        "reload_error": reload_error,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
struct RouteDeleteQuery {
    #[serde(default)]
    detach: bool,
}

/// `DELETE /api/routes/:name` — remove one `[[provider.route]]` block. Refuses `default` (400),
/// refuses a route named by any role key (409 carrying `referenced_by`) unless `?detach=true`,
/// and under a profile overlay refuses (409) a route that lives only in the base file.
async fn remove_route(
    State(st): State<Shared>,
    Path(name): Path<String>,
    Query(q): Query<RouteDeleteQuery>,
) -> Response {
    if name.trim() == eclipse_core::config::DEFAULT_ROUTE {
        return error(
            StatusCode::BAD_REQUEST,
            "route `default` is `[provider]` itself and cannot be deleted — edit it instead",
        )
        .into_response();
    }
    let target_name = name.clone();
    let detach = q.detach;
    let written = route_edit(
        &st,
        move |text, base_text, current_cfg| {
            let in_target = eclipse_core::config::route_names_in_text(text)
                .map(|names| names.iter().any(|n| n == &target_name))
                .unwrap_or(false);
            if !in_target {
                if let Some(base_src) = base_text {
                    let in_base = eclipse_core::config::route_names_in_text(base_src)
                        .map(|names| names.iter().any(|n| n == &target_name))
                        .unwrap_or(false);
                    if in_base {
                        return Err(RouteError::Plain(
                            StatusCode::CONFLICT,
                            format!(
                                "route `{target_name}` is declared only in the base config, and \
                                 a profile overlay cannot hide a base route — switch to the \
                                 default profile to remove it"
                            ),
                        ));
                    }
                }
                return Err(route_writer_error(
                    eclipse_core::config::route_remove(text, &target_name)
                        .err()
                        .unwrap_or_else(|| {
                            format!("no `[[provider.route]]` entry for `{target_name}`")
                        }),
                ));
            }
            // If this is an overlay and the route also exists in base, deleting from the overlay
            // leaves the base route intact so role keys remain valid. Otherwise check references.
            let also_in_base = base_text.is_some_and(|base_src| {
                eclipse_core::config::route_names_in_text(base_src)
                    .map(|names| names.iter().any(|n| n == &target_name))
                    .unwrap_or(false)
            });
            if !also_in_base {
                let refs = current_cfg
                    .map(|c| c.route_references(&target_name))
                    .unwrap_or_else(|| {
                        eclipse_core::config::route_references_in_text(text, &target_name)
                            .unwrap_or_default()
                    });
                if !refs.is_empty() && !detach {
                    return Err(RouteError::Referenced {
                        name: target_name,
                        referenced_by: refs,
                    });
                }
            }
            if detach && !also_in_base {
                let (edited, detached) =
                    eclipse_core::config::route_detach_and_remove(text, &target_name)
                        .map_err(route_writer_error)?;
                Ok((edited, detached))
            } else {
                let edited = eclipse_core::config::route_remove(text, &target_name)
                    .map_err(route_writer_error)?;
                Ok((edited, Vec::<&'static str>::new()))
            }
        },
        |_| Ok(()),
    )
    .await;
    let done = match written {
        Ok(done) => done,
        Err(err) => return err.into_response(),
    };
    let reload_error = reload_runtime(&st, done.cfg.clone()).await.err();
    Json(json!({
        "name": name,
        "removed": true,
        "detached": done.extra,
        "roles": roles_json(&done.cfg),
        "configured": st.agent().is_some(),
        "applies": eclipse_core::config::Applies::NextRun.as_str(),
        "reload_error": reload_error,
    }))
    .into_response()
}

/// Atomic role update body for `PUT /api/routes/roles`. Omitting a field leaves it untouched;
/// `null` (or `""` for string roles) clears it.
#[derive(Debug, Default, Deserialize)]
struct RolesWrite {
    #[serde(default, deserialize_with = "some_option_of")]
    fallback: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "some_option_of")]
    aux: Option<Option<String>>,
    #[serde(default, deserialize_with = "some_option_of")]
    approver: Option<Option<String>>,
    #[serde(default, deserialize_with = "some_option_of")]
    title: Option<Option<String>>,
    #[serde(default, deserialize_with = "some_option_of")]
    judge: Option<Option<String>>,
    #[serde(default, deserialize_with = "some_option_of")]
    delegate: Option<Option<String>>,
    #[serde(rename = "vision.route", default, deserialize_with = "some_option_of")]
    vision_route: Option<Option<String>>,
    #[serde(
        rename = "audio.transcribe",
        default,
        deserialize_with = "some_option_of"
    )]
    audio_transcribe: Option<Option<String>>,
    #[serde(rename = "audio.speak", default, deserialize_with = "some_option_of")]
    audio_speak: Option<Option<String>>,
    #[serde(rename = "flares.routes", default, deserialize_with = "some_option_of")]
    flares_routes: Option<Option<Vec<String>>>,
}

/// `PUT /api/routes/roles` — one atomic edit across all route role keys (`fallback`, `aux`,
/// `approver`, `title`, `judge`, `delegate`, `vision.route`, `audio.transcribe`, `audio.speak`,
/// `flares.routes`), proved once and answered with configured + effective role values.
async fn update_route_roles(State(st): State<Shared>, Json(body): Json<RolesWrite>) -> Response {
    let written = route_edit(
        &st,
        move |text, base_text, _current_cfg| {
            let mut edited = text.to_string();
            let is_overlay = base_text.is_some();
            let apply_list =
                |edited: String, section: &str, key: &str, value: &Option<Option<Vec<String>>>| {
                    match value {
                        None => edited,
                        Some(None) => eclipse_core::config::toml_comment_out(&edited, section, key),
                        Some(Some(items)) => {
                            let trimmed: Vec<String> =
                                items.iter().map(|s| s.trim().to_string()).collect();
                            eclipse_core::config::toml_set_value(
                                &edited,
                                section,
                                key,
                                &toml_string_list(&trimmed),
                            )
                        }
                    }
                };
            let apply_str = |edited: String,
                             section: &str,
                             key: &str,
                             value: &Option<Option<String>>| {
                match value {
                    None => edited,
                    Some(opt) => match clean_opt_string(opt.clone()) {
                        Some(v) => eclipse_core::config::toml_set_string(&edited, section, key, &v),
                        None if is_overlay => {
                            eclipse_core::config::toml_set_string(&edited, section, key, "")
                        }
                        None => eclipse_core::config::toml_comment_out(&edited, section, key),
                    },
                }
            };
            edited = apply_list(edited, "provider", "fallback", &body.fallback);
            edited = apply_str(edited, "provider", "aux", &body.aux);
            edited = apply_str(edited, "provider", "approver", &body.approver);
            edited = apply_str(edited, "provider", "title", &body.title);
            edited = apply_str(edited, "provider", "judge", &body.judge);
            edited = apply_str(edited, "provider", "delegate", &body.delegate);
            edited = apply_str(edited, "vision", "route", &body.vision_route);
            edited = apply_str(edited, "audio", "transcribe", &body.audio_transcribe);
            edited = apply_str(edited, "audio", "speak", &body.audio_speak);
            edited = apply_list(edited, "flares", "routes", &body.flares_routes);
            Ok((edited, ()))
        },
        |_| Ok(()),
    )
    .await;
    let done = match written {
        Ok(done) => done,
        Err(err) => return err.into_response(),
    };
    let reload_error = reload_runtime(&st, done.cfg.clone()).await.err();
    Json(json!({
        "roles": roles_json(&done.cfg),
        "configured": st.agent().is_some(),
        "applies": eclipse_core::config::Applies::NextRun.as_str(),
        "reload_error": reload_error,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct RouteTestRequest {
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    route: Option<String>,
}

/// `POST /api/routes/test` — probe a draft or saved route with `provider::list_models` (5 s
/// timeout). Answers HTTP 200 even when the probe fails, never echoes the key, and never logs it.
async fn test_route(State(st): State<Shared>, Json(body): Json<RouteTestRequest>) -> Response {
    let cfg = config_now(&st).await.ok();
    let saved = match body
        .route
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        Some(wanted) => {
            let Some(cfg_ref) = cfg.as_ref() else {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "this dashboard was started without a config file",
                )
                .into_response();
            };
            let Some(found) = cfg_ref.route_named(wanted) else {
                return error(
                    StatusCode::NOT_FOUND,
                    format!(
                        "no route is called `{wanted}` (routes that exist: {})",
                        cfg_ref.route_names()
                    ),
                )
                .into_response();
            };
            Some(found)
        }
        None => None,
    };

    let base_url = body
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| {
            saved
                .as_ref()
                .map(|r| r.config.base_url.trim().to_string())
                .filter(|u| !u.is_empty())
        })
        .unwrap_or_default();
    if base_url.is_empty() {
        return error(StatusCode::BAD_REQUEST, "`base_url` is required").into_response();
    }

    let api_key_env = match &body.api_key_env {
        Some(raw) => clean_opt_string(Some(raw.clone())),
        None => saved.as_ref().and_then(|r| r.config.api_key_env.clone()),
    };

    // Validate `base_url` and `api_key_env` using `eclipse-core`'s own route rules (never echoing
    // `api_key_env` in case someone pasted a key into it).
    let draft = eclipse_core::config::RouteConfig {
        name: "test".to_string(),
        max_parallel: None,
        group: None,
        config: eclipse_core::config::ProviderConfig {
            base_url: base_url.clone(),
            model: "probe".to_string(),
            api_key_env: api_key_env.clone(),
            ..Default::default()
        },
    };
    if let Err(why) = eclipse_core::config::validate_route(&draft) {
        return error(StatusCode::BAD_REQUEST, why).into_response();
    }

    let lookup = |var: &str| -> Option<(String, &'static str)> {
        if let Some(v) = eclipse_core::config::process_env(var).filter(|v| !v.is_empty()) {
            return Some((v, "env"));
        }
        if let Some(v) = cfg
            .as_ref()
            .and_then(|c| c.dotenv.values.get(var))
            .filter(|v| !v.is_empty())
        {
            return Some((v.clone(), ".env"));
        }
        None
    };

    let is_default = saved
        .as_ref()
        .is_some_and(|r| r.name == eclipse_core::config::DEFAULT_ROUTE);
    let (resolved_key, api_key_status): (Option<String>, &'static str) =
        if let Some(var) = api_key_env.as_deref() {
            if let Some((v, src)) = lookup(var) {
                (Some(v), src)
            } else if let Some(k) = body.api_key.as_deref().filter(|k| !k.is_empty()) {
                (Some(k.to_string()), "literal")
            } else if body.api_key.is_none() {
                match saved.as_ref().and_then(|r| r.config.api_key.clone()) {
                    Some(k) if !k.is_empty() => (Some(k), "literal"),
                    _ => (None, "unset"),
                }
            } else {
                (None, "unset")
            }
        } else if let Some(k) = body.api_key.as_deref() {
            if k.is_empty() {
                (None, "unset")
            } else {
                (Some(k.to_string()), "literal")
            }
        } else if is_default {
            if let Some((v, src)) = lookup("ECLIPSE_API_KEY") {
                (Some(v), src)
            } else if let Some(k) = saved.as_ref().and_then(|r| r.config.api_key.clone()) {
                (Some(k), "literal")
            } else {
                (None, "unset")
            }
        } else if let Some(k) = saved.as_ref().and_then(|r| r.config.api_key.clone()) {
            (Some(k), "literal")
        } else {
            (None, "unset")
        };

    let started = Instant::now();
    let probed = eclipse_core::provider::list_models(
        &base_url,
        resolved_key.as_deref(),
        Duration::from_secs(5),
    )
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;
    match probed {
        Ok(models) => Json(json!({
            "ok": true,
            "latency_ms": latency_ms,
            "api_key_status": api_key_status,
            "models": models,
            "error": serde_json::Value::Null,
        }))
        .into_response(),
        Err(e) => {
            let mut msg = e.to_string();
            let redacted_url = redact_url_userinfo(&base_url);
            if redacted_url != base_url {
                msg = msg.replace(&base_url, &redacted_url);
            }
            if let Some(secret) = resolved_key.as_deref().filter(|s| !s.is_empty()) {
                msg = msg.replace(secret, "<redacted>");
            }
            Json(json!({
                "ok": false,
                "latency_ms": latency_ms,
                "api_key_status": api_key_status,
                "models": Vec::<String>::new(),
                "error": msg,
            }))
            .into_response()
        }
    }
}

#[derive(Deserialize)]
struct ChatRequest {
    #[serde(default)]
    message: String,
    session_id: Option<String>,
    /// Stop after this many model <-> tool round-trips. Unset means the agent's own budget
    /// (`[agent] max_iterations`); 0 is refused rather than silently read as 1.
    max_iterations: Option<usize>,
    /// What the `+` menu put in the composer (`#239`). Composed into the turn's text by
    /// [`compose_attachments`], so the request stays one JSON body and there is no second path
    /// that reads files behind the model's back.
    #[serde(default)]
    attachments: Vec<Attachment>,
}

/// `POST /api/runs/:id/steer` (`#646`): the words typed while the run is working.
#[derive(Debug, Deserialize)]
struct SteerRequest {
    #[serde(default)]
    message: String,
}

/// One thing the composer attached to a turn (`#239`).
///
/// Three kinds travel, and none of them makes this process read a file. `text` is a file the page
/// itself read — a file picker hands a page bytes and never a path, which is why the browser
/// cannot offer "attach a file by path". `path` is a reference spelled into the message, because
/// the model's own `read_file` is what confines a path to the workspace; `url` is a link, spelled
/// out the same way, because `fetch` is the tool that knows what to do with one.
///
/// `image` travels as the message's own part (`#346`); `audio` is transcribed via
/// `[audio] transcribe` (`#648`) into a labelled block so the model reads a transcript rather than
/// pretending it listened, and any unconfigured or unknown kind is refused honestly by name.
#[derive(Debug, Deserialize)]
struct Attachment {
    /// `text`, `path`, `url`, `image`, `audio` or `file`. Any kind outside that list is refused by
    /// name. `file` is a document, an archive or a video: the bytes are written into the attachments
    /// store and the turn carries its path (`#1349`), because a 20 MB video inlined as base64 would
    /// be 27 MB of text re-sent with every later turn.
    kind: String,
    /// What the chip is labelled with, and what the composed line quotes. Optional for `path` and
    /// `url`, where the value is its own name.
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
}

/// How many things one turn may carry, and how big they may be. The per-item cap is the one a
/// paste already lives under (`PASTE_INLINE_LIMIT` is for the box); the total is what the composed
/// message may add, so a turn cannot quietly become a document.
const MAX_ATTACHMENTS: usize = 8;
const MAX_ATTACHMENT_CHARS: usize = 64 * 1024;
const MAX_ATTACHED_CHARS: usize = 192 * 1024;

/// Fold what the composer attached into the turn's text (`#239`).
///
/// The shape is deliberately dull: one fenced-off block per item, in the order the chips were in,
/// each saying what it is and where it ends. A model reads that as data rather than as part of the
/// person's sentence, and a person reading the transcript later can see exactly what was sent.
///
/// `Err` is a sentence for the operator, not a 500: every refusal here is something the page could
/// have prevented, and the point of the sentence is that it says which item and why.
/// A bounded, single-line attachment label (`#868`): `None` when the page sent something that
/// cannot be a name — empty, over 120 characters, or carrying a control character.
fn one_line_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 120 || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn compose_attachments(
    message: &str,
    items: &[Attachment],
) -> Result<(String, Vec<eclipse_core::message::ImagePart>), String> {
    if items.is_empty() {
        return Ok((message.to_string(), Vec::new()));
    }
    if items.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "at most {MAX_ATTACHMENTS} attachments per turn; this one has {}",
            items.len()
        ));
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut pictures: Vec<eclipse_core::message::ImagePart> = Vec::new();
    let mut added = 0usize;
    for item in items {
        // `#868`: the name is the client's and it is quoted twice in the block below and kept in
        // the transcript, so it is one bounded line. It never falls back to the body — a blank
        // name on a 64 KB `text` item used to inline that body three more times — and a name with
        // a newline in it could forge the delimiters the model reads as structure.
        let name = one_line_name(&item.name).unwrap_or_else(|| {
            match item.kind.as_str() {
                // For these two the value is the name; it is validated in its own arm below.
                "path" | "url" => one_line_name(&item.value).unwrap_or_else(|| "attachment".into()),
                _ => "attachment".to_string(),
            }
        });
        // The label is part of what the turn adds, so it is part of the cap.
        added = added.saturating_add(name.chars().count());
        let block = match item.kind.as_str() {
            "text" => {
                // One trailing newline is the file's, not a second blank line inside the block.
                let body = item.value.trim_end_matches('\n');
                let chars = body.chars().count();
                if chars > MAX_ATTACHMENT_CHARS {
                    return Err(format!(
                        "{name} is {chars} characters and the limit is {MAX_ATTACHMENT_CHARS}: \
                         attach it as a path and let the agent read the part it needs"
                    ));
                }
                added = added.saturating_add(chars);
                format!("--- attached file: {name} ({chars} chars) ---\n{body}\n--- end of {name} ---")
            }
            "path" => {
                let path = item.value.trim();
                if path.is_empty() || path.chars().count() > 512 || path.chars().any(char::is_control) {
                    return Err(format!(
                        "cannot attach {path:?} as a path: a path is one line, at most 512 characters"
                    ));
                }
                format!(
                    "--- attached path: {path} (not inlined; read it with read_file if you need it) ---"
                )
            }
            "url" => {
                let url = item.value.trim();
                let ok = (url.starts_with("http://") || url.starts_with("https://"))
                    && url.chars().count() <= 2048
                    && !url.chars().any(|c| c.is_whitespace() || c.is_control());
                if !ok {
                    return Err(format!(
                        "cannot attach {url:?} as a link: it has to start with http:// or https:// and hold no spaces"
                    ));
                }
                format!("--- attached link: {url} (fetch it if you need it) ---")
            }
            // `#346`: a picture is the one kind that is neither a reference nor text, so it
            // travels as the message's own part and never as a line in the composed body. Its
            // block is a line saying so — the words still have to read sensibly if a model is
            // being sent a description instead.
            "image" => {
                let parts = image_parts(std::slice::from_ref(item))?;
                let part = parts.into_iter().next().expect("one item, one part");
                // The part's own name, not `name`: that fell back to `item.value` for an unnamed
                // item, which for a picture is the entire data URL — so a 2 MB screenshot landed in
                // the message text, the store, the preview and the naming call (`#379`).
                let label = part.name.clone();
                pictures.push(part.clone());
                format!("--- attached picture: {label} ({}) ---", part.mime)
            }
            "audio" => {
                // `#1907`: this used to blame the config whatever it said, but `compose_turn`
                // handles audio before it reaches here — the fact is about routing, not settings.
                return Err(format!(
                    "{name} is transcribed before the turn is composed: an audio attachment \
                     arrives as a transcript block, never as a wire part"
                ));
            }
            // A `file` is written into the store and named by its path, which needs the config and
            // the session id — [`compose_turn`] is the door that has both (`#1349`).
            "file" => {
                return Err(format!(
                    "{name} has to be kept before the turn is composed: a file is stored and \
                     referenced, never inlined"
                ))
            }
            other => {
                return Err(format!(
                    "this page cannot attach {other} yet: the request has no part for one, so it would \
                     be dropped rather than read. Attach a file, a picture, audio, a path or a link."
                ))
            }
        };
        blocks.push(block);
    }
    if added > MAX_ATTACHED_CHARS {
        return Err(format!(
            "the attachments add {added} characters and the limit is {MAX_ATTACHED_CHARS}: \
             send fewer, or attach the paths instead"
        ));
    }
    // A turn may be attachments alone ("this is the file"), and then there is no sentence to
    // separate them from.
    let blocks = blocks.join("\n\n");
    let head = message.trim_end();
    let text = if head.is_empty() {
        blocks
    } else {
        format!("{head}\n\n{blocks}")
    };
    Ok((text, pictures))
}

/// The turn as the model receives it, for the kinds that need the run's own machinery (`#1349`).
///
/// `audio` is transcribed through `[audio] transcribe` (`#648`) and folded in as a labelled
/// transcript. `file` is written into the attachments store, so the message carries a path instead
/// of megabytes of base64 that every later turn of the session would re-send. Everything else is
/// [`compose_attachments`]'s work, one item at a time, in chip order.
async fn compose_turn(
    st: &Shared,
    message: &str,
    items: &[Attachment],
    session: &str,
) -> Result<(String, Vec<eclipse_core::message::ImagePart>), String> {
    let wants_kitchen = items
        .iter()
        .any(|item| matches!(item.kind.as_str(), "audio" | "file"));
    if !wants_kitchen {
        return compose_attachments(message, items);
    }
    if items.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "at most {MAX_ATTACHMENTS} attachments per turn; this one has {}",
            items.len()
        ));
    }
    // A config that will not parse is that error, not "`[audio] transcribe` is not set" (`#775`):
    // `.ok()` dropped the reason, and the person then edited the audio settings instead of the
    // broken file.
    let cfg = match config_now(st).await {
        Ok(cfg) => cfg,
        Err(e) => {
            return Err(if items.iter().any(|item| item.kind == "audio") {
                format!("cannot attach audio: {e}")
            } else {
                format!("cannot attach a file: {e}")
            })
        }
    };
    let env = eclipse_core::config::process_env;
    let store = cfg
        .attachments_dir(&env)
        .map(|dir| eclipse_core::attachments::Store::new(dir, cfg.attachments.max_total_bytes));
    let audio_route = eclipse_core::audio::AudioRoute::transcribe_from(&cfg);
    if items.iter().any(|item| item.kind == "audio") && audio_route.is_none() {
        return Err(
            "cannot attach audio: `[audio] transcribe` is not set — configure a transcription \
             route first"
                .to_string(),
        );
    }
    let max_seconds = cfg.audio.max_seconds;
    let max_output_bytes = cfg.tools.max_output_bytes;

    let mut blocks: Vec<String> = Vec::new();
    let mut pictures: Vec<eclipse_core::message::ImagePart> = Vec::new();
    // The cap is per turn, not per item (`#775`). Composing one item at a time reset the running
    // total, so a turn with one audio chip and eight 64 KB text files carried 512 KB of pasted text
    // that the same turn without audio refused.
    let mut added = 0usize;
    // `#1349`: files have a second, turn-wide budget of their own. They are the only kind whose
    // bytes are big enough that the request body itself is the thing to bound.
    let mut file_bytes = 0usize;
    for item in items {
        match item.kind.as_str() {
            "audio" => {
                let route = audio_route.as_ref().expect("checked above");
                let (clean_name, _mime, bytes) = eclipse_core::audio::decode_audio_data_url(
                    &item.name,
                    &item.value,
                    eclipse_core::audio::MAX_AUDIO_BYTES,
                )?;
                let transcript = eclipse_core::audio::transcribe_bytes(
                    route,
                    &clean_name,
                    &bytes,
                    None,
                    eclipse_core::audio::MAX_AUDIO_BYTES,
                    max_seconds,
                    max_output_bytes,
                )
                .await?;
                let block = eclipse_core::audio::transcript_block(
                    &transcript.filename,
                    &transcript.model,
                    &transcript.text,
                );
                // `#1893`: the cap is per turn, not per item (`#775`), and a transcript is bounded
                // only by `max_output_bytes` — eight maximal chips walked past the 192 KiB ceiling
                // the other kinds respect.
                added = added.saturating_add(block.chars().count());
                if added > MAX_ATTACHED_CHARS {
                    return Err(format!(
                        "the attachments add {added} characters and the limit is \
                         {MAX_ATTACHED_CHARS}: attach a file as a path and let the agent read the \
                         part it needs"
                    ));
                }
                blocks.push(block);
            }
            "file" => {
                let store = store.as_ref().ok_or_else(|| {
                    "cannot attach a file: no attachments directory — set `[attachments] dir` or \
                     `ECLIPSE_HOME`"
                        .to_string()
                })?;
                // The name the page sent, bounded like every other label (`#868`), because it is
                // quoted in the block and written into a file name.
                let name = one_line_name(&item.name).unwrap_or_else(|| "file".to_string());
                let (mime, bytes) =
                    eclipse_core::attachments::decode_data_url(&item.value, MAX_FILE_BYTES)
                        .map_err(|e| format!("{name}: {e}"))?;
                file_bytes = file_bytes.saturating_add(bytes.len());
                if file_bytes > MAX_TURN_FILE_BYTES {
                    return Err(format!(
                        "the files in one turn add up to {} MB and the limit is {} MB: send fewer, \
                         or put the big one in the workspace and attach its path",
                        file_bytes.div_ceil(1024 * 1024),
                        MAX_TURN_FILE_BYTES / (1024 * 1024)
                    ));
                }
                let kept = store
                    .keep_file(session, &name, &mime, &bytes)
                    .map_err(|e| format!("{name}: {e}"))?;
                let note = kept.note(&name, &mime);
                added = added.saturating_add(note.chars().count());
                blocks.push(note);
            }
            _ => {
                let (one_block, mut one_pics) =
                    compose_attachments("", std::slice::from_ref(item))?;
                added = added.saturating_add(one_block.chars().count());
                if added > MAX_ATTACHED_CHARS {
                    return Err(format!(
                        "the attachments add {added} characters and the limit is \
                         {MAX_ATTACHED_CHARS}: attach a file as a path and let the agent read the \
                         part it needs"
                    ));
                }
                if !one_block.is_empty() {
                    blocks.push(one_block);
                }
                pictures.append(&mut one_pics);
            }
        }
    }
    let blocks = blocks.join("\n\n");
    let head = message.trim_end();
    let text = if head.is_empty() {
        blocks
    } else {
        format!("{head}\n\n{blocks}")
    };
    Ok((text, pictures))
}

/// The picture types a page may attach, and how big one may carry (`#346`).
///
/// Turn the composer's `image` rows into parts the message can carry.
///
/// The rule itself lives in the core (`ImagePart::from_data_url`) and is the same one the gateway
/// applies to a caller's `image_url` part (`#364`): the page is the only thing that has read these
/// bytes, so they arrive as a `data:` URL or they are not a picture.
fn image_parts(items: &[Attachment]) -> Result<Vec<eclipse_core::message::ImagePart>, String> {
    items
        .iter()
        .map(|item| {
            eclipse_core::message::ImagePart::from_data_url(item.name.trim(), item.value.trim())
        })
        .collect()
}

enum Out {
    Event(AgentEvent),
    ApprovalRequest {
        id: String,
        tool: String,
        summary: String,
        timeout_secs: u64,
    },
    ApprovalResolved {
        id: String,
        verdict: Verdict,
    },
    /// `#714`: the model asked a question and a card is up until it is answered.
    QuestionRequest {
        id: String,
        question: String,
        options: Vec<eclipse_core::question::Offered>,
        multi: bool,
        timeout_secs: u64,
    },
    /// The card is gone: answered, declined, lapsed, or the run ended.
    QuestionResolved {
        id: String,
    },
    /// The run stopped because it was cancelled (the browser's Stop button, or the
    /// connection closing).
    Cancelled,
    Failed(String),
    Done,
}

#[derive(Deserialize)]
struct Decision {
    approved: bool,
    /// `#1607`: the middle answer — `Allow <tool> for this run`. Absent means `once`, so an older
    /// page that posts only `approved` keeps working.
    #[serde(default)]
    allow_for_run: bool,
}

impl Decision {
    /// What the click was, in the gate's own words.
    fn answer(&self) -> Approval {
        match (self.approved, self.allow_for_run) {
            (true, true) => Approval::ForRun,
            (true, false) => Approval::Once,
            // A refusal is a refusal: `allow_for_run` beside `approved: false` asks to deny.
            (false, _) => Approval::Deny,
        }
    }
}

/// `POST /api/runs/:id/cancel` stops a chat run. The id is the `run_id` from the `session`
/// SSE event. Answers `{"cancelled": true}`; an unknown or already-finished run is 404.
async fn cancel_run(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return error(StatusCode::BAD_REQUEST, "invalid run id").into_response();
    }
    let cancel = st
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .map(|run| run.cancel.clone());
    let dropped = st
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .map(|run| run.steer.clear())
        .unwrap_or(0);
    match cancel {
        Some(cancel) => {
            cancel.cancel();
            // `#646`: a stopped run has no next boundary, so words waiting for one would never be
            // read. Dropped here rather than left for a run that will not come.
            Json(json!({"cancelled": true, "steer_dropped": dropped})).into_response()
        }
        None => error(StatusCode::NOT_FOUND, "no such run").into_response(),
    }
}

/// `POST /api/runs/:id/steer` `{"message": "..."}` — hold words for a run that is already working
/// (`#646`).
///
/// The queue is drained by the run itself at its next iteration boundary, so the page can answer
/// the person immediately and paint the bubble without waiting for the model. A run that has
/// settled is answered as such: the page then sends the words as the next turn, and says so. That
/// is the difference between a message that was late and a message that was lost.
async fn steer_run(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(req): Json<SteerRequest>,
) -> Response {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return error(StatusCode::BAD_REQUEST, "invalid run id").into_response();
    }
    // `#1157`: a `!` line is neither a verb nor prose — `chat` refuses it, and this path queued it
    // as a prompt instead, so `!ls` typed while a run was streaming reached the model as a
    // follow-up. The refusal is answered before the run is looked up: a settled run answers 404,
    // which the page reads as "this becomes the next turn", and that is exactly the road a `!` line
    // must not take. The sentence is `chat`'s own — one table, one wording.
    if let Some(answer) = verb::bang_refusal(&req.message, st.terminal.enabled) {
        return error(StatusCode::CONFLICT, answer.text).into_response();
    }
    let steer = st
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .map(|run| run.steer.clone());
    let Some(steer) = steer else {
        return error(
            StatusCode::NOT_FOUND,
            "that run has settled — the message was not queued, so send it as the next turn",
        )
        .into_response();
    };
    match steer.push(req.message) {
        eclipse_core::steer::SteerPush::Queued { pending } => {
            Json(json!({"queued": pending})).into_response()
        }
        // A full queue and an over-long message are both a refusal the person has to read: the
        // sentence says which, and the page shows it in the transcript.
        eclipse_core::steer::SteerPush::Refused(sentence) => {
            error(StatusCode::CONFLICT, sentence).into_response()
        }
    }
}

/// `POST /api/runs/:id/steer/remove` `{"message": "..."}` — take one message back out of a live
/// run's steer queue (`#1633`).
///
/// The queue belongs to the run, not to the page, so the only place a message can be withdrawn is
/// the queue itself, before the run's next boundary reads it. Until this existed the only way to
/// get rid of a message queued by mistake was `/stop`, which ends the work the message was meant
/// to steer — a whole turn spent to undo one line.
///
/// Answered three ways, and the page says which: `200` with the count still waiting, `404` when the
/// run has settled (there is no queue left to take anything back from), and `409` when that message
/// is no longer waiting — the run read it at the last boundary, or a second press beat this one to
/// it. The middle case is not an error the person caused, and the sentence says so rather than
/// claiming the message was dropped when it was read.
async fn steer_remove(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(req): Json<SteerRequest>,
) -> Response {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return error(StatusCode::BAD_REQUEST, "invalid run id").into_response();
    }
    let steer = st
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .map(|run| run.steer.clone());
    let Some(steer) = steer else {
        return error(
            StatusCode::NOT_FOUND,
            "that run has settled — there is no queue left to take the message back from",
        )
        .into_response();
    };
    if !steer.remove(&req.message) {
        return error(
            StatusCode::CONFLICT,
            "that message is not waiting for this run any more — it was read at the last step, \
             or it was already taken back",
        )
        .into_response();
    }
    Json(json!({"removed": true, "pending": steer.pending()})).into_response()
}

/// Cancel every live dashboard run on `session`, answering how many were stopped and how many
/// queued steers went with them.
///
/// `/stop` reaches the same `Cancel` the run's own stream holds, so a word typed into the composer
/// ends the turn exactly where `POST /api/runs/:id/cancel` ends it (`#645`). A session with nothing
/// in flight is not an error: the caller says so in the transcript. `#646`: a stopped run has no
/// next boundary, so its steer queue is dropped here rather than left for a turn nobody will run.
pub(crate) fn cancel_session_runs(st: &AppState, session: &str) -> Stopped {
    let runs = st.cancels.lock().unwrap_or_else(|e| e.into_inner());
    let mut stopped = Stopped::default();
    for run in runs.values().filter(|run| run.session == session) {
        run.cancel.cancel();
        stopped.runs += 1;
        stopped.steers += run.steer.clear();
    }
    stopped
}

/// What `/stop` did: the runs it ended and the queued messages that went with them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Stopped {
    pub runs: usize,
    pub steers: usize,
}

/// `POST /api/approvals/:id` `{"approved": bool, "allow_for_run": bool}` answers a pending
/// `approval_request`. `allow_for_run` is the third answer (`#1607`): the tool runs unasked for
/// the rest of this run, and the answer dies with it.
async fn decide_approval(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(decision): Json<Decision>,
) -> Response {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return error(StatusCode::BAD_REQUEST, "invalid approval id").into_response();
    }
    if st.approvals.resolve(&id, decision.answer()) {
        Json(json!({"ok": true})).into_response()
    } else {
        error(
            StatusCode::NOT_FOUND,
            "no such pending approval (already answered or expired)",
        )
        .into_response()
    }
}

/// What the card POSTs back (`#714`).
///
/// `answer` carries the words — a label, a list of labels, or the person's own line. `decline`
/// carries the reason they said no. Neither is a boolean: an approval is a yes or no, a question
/// is an answer.
#[derive(Deserialize)]
struct AskedBack {
    #[serde(default)]
    answer: Option<serde_json::Value>,
    #[serde(default)]
    decline: Option<String>,
}

/// `POST /api/questions/<id>` — the card's answer (`#714`).
async fn answer_question(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<AskedBack>,
) -> Response {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return error(StatusCode::BAD_REQUEST, "invalid question id").into_response();
    }
    let answer =
        match (body.answer, body.decline) {
            (Some(_), Some(_)) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "answer a question or decline it, not both",
                )
                .into_response()
            }
            (None, Some(reason)) => eclipse_core::question::Answer::Declined(reason),
            (None, None) => return error(
                StatusCode::BAD_REQUEST,
                "the post carries no answer: `answer` with the words, or `decline` with a reason",
            )
            .into_response(),
            (Some(value), None) => match value {
                serde_json::Value::String(text) => eclipse_core::question::Answer::answered([text]),
                serde_json::Value::Array(items) => {
                    let mut words = Vec::with_capacity(items.len());
                    for item in items {
                        match item {
                            serde_json::Value::String(text) => words.push(text),
                            _ => {
                                return error(
                                    StatusCode::BAD_REQUEST,
                                    "every entry in `answer` must be a string",
                                )
                                .into_response()
                            }
                        }
                    }
                    eclipse_core::question::Answer::answered(words)
                }
                _ => {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "`answer` is a string or an array of strings, never an index",
                    )
                    .into_response()
                }
            },
        };
    if st.questions.resolve(&id, answer) {
        Json(json!({ "ok": true })).into_response()
    } else {
        error(
            StatusCode::NOT_FOUND,
            "no such pending question (already answered or expired)",
        )
        .into_response()
    }
}

fn sse(name: &str, data: serde_json::Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

/// The response body every `POST /api/chat` answer is: one SSE stream, whichever kind of answer it
/// is. Boxed because a command's answer and a run are two different streams in one handler — and
/// an unboxed `impl Stream` cannot be one of two types.
type EventStream = Sse<std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>>;

/// A command's whole answer, as the same kind of stream a run uses: one `notice`, then `done`.
///
/// The page already reads one transport, so a command needs no second one — and a stream that ends
/// with `done` returns the composer to idle by the path it already has.
fn notice_stream(answer: Answer) -> EventStream {
    let events = vec![
        Ok(sse(
            "notice",
            json!({
                "text": answer.text,
                "kind": if answer.refused { "refusal" } else { "command" },
                "clear_session": answer.clear_session,
                // `#285`: the page paints the switch from the server's state, never from what was
                // typed — a tab that echoed the word it sent would show "on" after a refusal.
                "yolo": answer.yolo,
                // `#1612`, `#1613`: the press that authorises it. The page draws the card; this
                // frame is the only way it learns the token, and the answer above is the only
                // thing that happens until the person presses.
                "confirm": answer.confirm.map(|c| json!({
                    "token": c.token,
                    "verb": c.verb,
                })),
            }),
        )),
        Ok(sse("done", json!({}))),
    ];
    Sse::new(stream::iter(events).boxed())
}

/// What a maintenance card POSTs back (`#1612`, `#1613`): `{"answer": "yes"}` or `{"answer": "no"}`.
#[derive(Debug, serde::Deserialize)]
struct MaintenanceAnswer {
    answer: String,
}

/// `POST /api/maintenance/:token` — the press (`#1612`, `#1613`).
///
/// The token is spent here and nowhere else, which is what makes the card the consent rather than
/// the line that was typed: `/restart` cannot queue anything, and this route cannot be reached
/// without a token that a card minted. A "no" spends it too — a card answerable twice is a card
/// that can restart twice.
///
/// The unit is queued on the blocking pool because `systemd-run` is a fork, and the answer is the
/// line the page shows in place of the card.
async fn decide_maintenance(
    State(st): State<Shared>,
    Path(token): Path<String>,
    Json(req): Json<MaintenanceAnswer>,
) -> Response {
    use eclipse_core::maintenance;
    let Some(word) = st.take_maintenance(&token) else {
        return error(
            StatusCode::GONE,
            "this card is no longer live — the gateway may have restarted since; ask again",
        )
        .into_response();
    };
    if req.answer != "yes" {
        return Json(json!({
            "text": "cancelled — nothing was queued, and the gateway is unchanged",
        }))
        .into_response();
    }
    let Some(verb) = maintenance::Verb::from_word(&word) else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unknown maintenance verb `{word}`"),
        )
        .into_response();
    };
    let Some(state) = eclipse_core::config::state_dir(&eclipse_core::config::process_env) else {
        return Json(json!({
            "text": "this box has no state directory, so there is nowhere to leave the answer",
        }))
        .into_response();
    };
    let bin = maintenance::binary(&eclipse_core::config::process_env);
    let who = maintenance::Who::new(eclipse_core::commands::Front::Web);
    let queued = blocking(move || maintenance::queue(&state, &bin, verb, &who)).await;
    let text = match queued {
        Some(Ok(unit)) => format!(
            "queued as {unit} — {}",
            maintenance::meaning(eclipse_core::commands::Front::Web, verb)
        ),
        Some(Err(why)) => format!("{why}"),
        None => "the queueing task did not answer; nothing may have been queued".to_string(),
    };
    Json(json!({ "text": text })).into_response()
}

/// Streams agent progress as server-sent events: `session`, then `md` (the assistant's text
/// and the lines parsed from it, as it is generated, when the provider streams),
/// `tool_call` / `tool_result` as they
/// happen, then `message` (the complete text, always sent) or `error`, then `done`.
/// A tool whose policy is "ask" first sends `approval_request` `{id, tool, summary,
/// timeout_secs}`; the UI answers via `POST /api/approvals/:id`, and `approval_resolved`
/// `{id, outcome}` follows (`approved`, `denied`, `timeout` or `cancelled`).
async fn chat(
    State(st): State<Shared>,
    Json(req): Json<ChatRequest>,
) -> Result<EventStream, ApiError> {
    // A turn needs words or something attached: a file with no sentence beside it is a real turn
    // ("this is the file"), and refusing it would make the `+` menu a decoration (#239).
    if req.message.trim().is_empty() && req.attachments.is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "message is empty"));
    }
    // The commands come first, before the agent is looked for: a verb needs no model. `/help`,
    // `/settings` and `/set` are worth having in a dashboard started without a provider — that is
    // exactly when a person wants to read the keys back — and each verb that *does* need one says
    // so itself, in `verb::serve`'s words rather than this function's 503.
    //
    // The composer speaks the terminal's commands (`#254`), parsed here so a verb cannot mean one
    // thing in the browser and another in a terminal. Three outcomes, and each is the table's:
    //
    //   * `Run` — execute it and answer with one `notice`. No run, so no session lock, no chat
    //     slot and no tokens.
    //   * `Elsewhere` — a real command this surface does not have, refused in the table's own
    //     words. `/bg` is here now; the dashboard used to special-case it in this function.
    //   * `Unknown` — prose, and it reaches the model exactly as before. A line that starts with
    //     `/` is not prose, though: the terminal answers `/nope` with "unknown command; try
    //     /help" rather than asking the model about it, and this surface did the opposite.
    // A `!` line is neither a verb nor prose (`#283`): the dashboard has no bang, and forwarding the
    // line would turn "run this" into "ask the model about this" — see `verb::bang_refusal`.
    if let Some(answer) = verb::bang_refusal(&req.message, st.terminal.enabled) {
        return Ok(notice_stream(answer));
    }
    let parsed = eclipse_core::commands::parse(&req.message, Front::Web);
    // A verb runs on its own. An attachment arriving on a command line would be dropped without a
    // word — the command answers and the chip is gone — and a chip that disappears is worse than
    // one that is refused (#239).
    let command_line = matches!(parsed, Parsed::Run(..) | Parsed::Elsewhere(..))
        || matches!(&parsed, Parsed::Unknown(line) if line.starts_with('/'));
    if command_line && !req.attachments.is_empty() {
        return Ok(notice_stream(Answer::refused(
            "a command runs on its own: remove the attachment, or send it with a message",
        )));
    }
    match parsed {
        Parsed::Run(command, arg) => {
            // `#572`: the id is checked at this boundary like every other path. Nothing reaches
            // here with a bad one today — `loops::state_path` and the store validate again — but
            // the next verb that takes a session would be the one that did not.
            if let Some(id) = req.session_id.as_deref() {
                if let Err(e) = eclipse_core::session::validate_id(id) {
                    return Err(error(StatusCode::BAD_REQUEST, e.to_string()));
                }
            }
            let answer = verb::serve(
                &st,
                Front::Web,
                command,
                arg,
                req.session_id.as_deref(),
                None,
            )
            .await;
            return Ok(notice_stream(answer));
        }
        Parsed::Elsewhere(command) => {
            return Ok(notice_stream(Answer::refused(
                command.unavailable_in(Front::Web),
            )))
        }
        Parsed::Unknown(line) if line.starts_with('/') => {
            return Ok(notice_stream(Answer::refused("unknown command; try /help")))
        }
        Parsed::Unknown(_) => {}
    }
    // What the model is given: the person's words, then one block per attachment, in the order
    // the chips were in (#239). A refusal here is a sentence — a path that is not one, a file over
    // the cap, a kind the wire has no part for — because every one of them is something the page
    // could have caught and the person should be told about rather than see a 500.
    //
    // `#1349`: a `file` is written into the store before the turn is composed, so this needs the
    // session id — hence below the id, not beside the request body.
    let Some(_) = st.agent() else {
        return Err(error(StatusCode::SERVICE_UNAVAILABLE, unconfigured(&st)));
    };
    if req.max_iterations == Some(0) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "max_iterations must be at least 1: a run allowed no request is not a run",
        ));
    }
    // `#425`: the browser chose the loop bound and only 0 was refused, so a page — or anything
    // driving the same route — could ask for ten thousand round-trips and hold the model for as
    // long as it liked. Refused rather than clamped: a client that asked for 5000 and silently got
    // 200 is being lied to, and the number it is told back is the one that runs.
    if let Some(n) = req.max_iterations.filter(|n| *n > MAX_ITERATIONS_BOUND) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            format!(
                "max_iterations is at most {MAX_ITERATIONS_BOUND} (asked for {n}): a bound that \
                 large is a request for the model, not a turn"
            ),
        ));
    }
    let session_id = match req.session_id.filter(|s| !s.is_empty()) {
        Some(id) => {
            eclipse_core::session::validate_id(&id)
                .map_err(|e| error(StatusCode::BAD_REQUEST, e.to_string()))?;
            // `#1510`: the id is the *only* handle this route has on a transcript, and the store is
            // the only place that knows whether one exists. Shape was all that was checked, so a
            // pruned id — or one a client made up — composed the turn anyway: the run started on an
            // empty history and its first append created the row, so the reply landed in a
            // conversation that had lost everything, unannounced. `-s` on the CLI refuses the same
            // id since `#1495`, and `GET /api/sessions/:id` answers 404; this front was the one
            // that treated an unknown id as a new session.
            let store = st.store.clone();
            let asked = id.clone();
            let known = match blocking(move || store.exists(&asked)).await {
                Some(known) => known,
                None => {
                    return Err(error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "the store did not answer",
                    ))
                }
            };
            if !known {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    format!("no session `{id}`: nothing was started, and no row was created"),
                ));
            }
            id
        }
        None => st.store.new_id(),
    };
    let (message, pictures) = compose_turn(&st, &req.message, &req.attachments, &session_id)
        .await
        .map_err(|e| error(StatusCode::BAD_REQUEST, e))?;
    // `#1494`, reversing `#509` on purpose: **the front decides who answers**, and `origin` is
    // provenance — who wrote the row, not who may continue it. This is the dashboard, so the
    // dashboard's agent answers, whichever transcript the person opened; a row a lane wrote still
    // says so in the sidebar (`origin` draws the badge) and the Bots tab still groups by it. The
    // other half of the same rule is the lane, which always answers on its own bot's agent.
    let agent = match st.agent() {
        Some(agent) => agent,
        None => return Err(error(StatusCode::SERVICE_UNAVAILABLE, unconfigured(&st))),
    };

    let Some(permit) = st.try_chat_slot() else {
        return Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many chats in progress; try again shortly",
        ));
    };

    // `#1601`: the run outlives this response.
    //
    // What the page reads is the run's own frame log: every event with a monotonic seq, kept until
    // the run's senders are gone. A reload, a navigation or a dropped connection now costs the page
    // its socket and nothing else — the run keeps going, and the page that comes back attaches to
    // the same log and replays what it missed. `#851` cancelled on hang-up because nothing could
    // reattach, and `#643` before it let the run continue with no way to stop it; this is the
    // version where both are true, because the log is addressable by session as well as by run.
    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
    let sid = session_id.clone();
    let run = st.approvals.next_run.fetch_add(1, Ordering::Relaxed);
    // The browser gets this id in the first frame and stops the run with
    // `POST /api/runs/<run_id>/cancel`, whichever page it is by then.
    let run_id = eclipse_core::token::random_hex(16)
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let cancel = Cancel::new();
    // `#1674`: the watchdog's own handle. The run task below takes `cancel` by value.
    let unread_cancel = cancel.clone();
    // `#646`: one queue per run, handed to the run and kept here so a POST that arrives while the
    // page is streaming can reach it. A turn with no keyboard never fills it.
    let steer = eclipse_core::steer::Steer::new();
    st.cancels.lock().unwrap_or_else(|e| e.into_inner()).insert(
        run_id.clone(),
        LiveRun {
            session: session_id.clone(),
            cancel: cancel.clone(),
            steer: steer.clone(),
        },
    );
    let run_token = run_id.clone();
    // The budget this run gets, decided once: the body's override, else the agent's own.
    // It is reported in the `session` frame so the dashboard never has to guess.
    let budget = req.max_iterations.unwrap_or_else(|| agent.max_iterations());
    // `#1601`: the store row this run's own message will take, read before the run can write it.
    // The pane draws `seq <= start_seq` from the transcript and everything after it from the log,
    // so a reattached pane holds no row twice: the user's line is on screen once, and the tool rows
    // the store already has are not drawn again by the replay.
    let start_seq = {
        let store = st.store.clone();
        let asked = session_id.clone();
        blocking(move || {
            store.load_records(&asked).map(|rows| {
                rows.last()
                    .and_then(|r| r.message.seq)
                    .map_or(0, |seq| seq + 1)
            })
        })
        .await
        .and_then(Result::ok)
        .unwrap_or(0)
    };
    let hub = Arc::new(Hub::new(run_id.clone(), session_id.clone(), start_seq));
    // The first frame of every run, and the first one a reattached page reads: who this is, the
    // budget it has, and which row its own message took.
    hub.push(Frame::new(
        "session",
        json!({
            "session_id": session_id,
            "run_id": run_id,
            "max_iterations": budget,
            "start_seq": start_seq,
        }),
    ));
    st.hubs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(run_id.clone(), hub.clone());
    let opts = RunOptions {
        max_iterations: req.max_iterations,
        // A dashboard turn always carries a prompt: continuing a paused transcript is what
        // `eclipse approve` does, and it is not this path.
        resume: false,
        // No schema: a chat pane has no type to parse into, so asking for a shape here would be a
        // promise nobody checks. `[agent] output_schema` and `run --schema` are the typed door,
        // and both judge what they ask for.
        output_schema: None,
        // The dashboard process outlives the turn, and the name it writes shows up in the sidebar
        // a few seconds later: this is exactly the surface the naming call is for.
        title: true,
        // `#346`: the pictures ride on the user message the run stores, so the transcript still
        // shows them and `[vision]` decides what the model is sent.
        images: pictures,
        // The queue `POST /api/runs/:id/steer` fills while this turn is streaming (`#646`).
        steer,
        // `#1344`: the answer ends the page's turn; the memory write the run has already sent is
        // its own. A page that closes once the answer is painted is not a person cancelling a
        // write, and this stream is the one place where the two used to be the same signal — the
        // body is dropped at the next keepalive, which cancelled the run two seconds before the
        // bank finished storing what it had already received.
        retain_in_background: true,
        // `#1485`: the write reports through the page's own channel. The run returns before the bank
        // answers, so this sink — owned, not borrowed — is the only way `#status` can say
        // `retaining…` and then `🧠 N facts`.
        retain_events: Some(eclipse_core::runtime::RetainSink::new({
            let events = tx.clone();
            move |event: AgentEvent| {
                let _ = events.send(Out::Event(event));
            }
        })),
    };
    // One renderer per run, not one per reader: the markdown parse (`#901`) and the file a call
    // produced (`#812`) are computed once, by the run, and every attachment is handed the same
    // frames — two pages reading one turn cannot disagree about what it said.
    let mut ctx = RenderCtx {
        turn: MdTurn::default(),
        files: HashMap::new(),
        writes: HashMap::new(),
        checkpoints: st.checkpoints.clone(),
        rail: agent.context_reading(None),
        report: agent.reasoning_report(),
        plan_store: st.store.clone(),
        plan_session: sid.clone(),
    };
    let writer_state = st.clone();
    let task_token = run_token.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let _scope = RunScope {
            state: st.clone(),
            run,
            token: task_token,
        };
        let events = tx.clone();
        let sink = move |e: AgentEvent| {
            let _ = events.send(Out::Event(e));
        };
        let approver = WebApprover {
            state: st.clone(),
            run,
            events: tx.clone(),
        };
        match agent
            .run_cancellable_with(Some(&sid), &message, &approver, &sink, &cancel, &opts)
            .await
        {
            Ok(_) => {}
            Err(eclipse_core::Error::Cancelled) => {
                let _ = tx.send(Out::Cancelled);
            }
            Err(e) => {
                let _ = tx.send(Out::Failed(e.to_string()));
            }
        }
        let _ = tx.send(Out::Done);
    });
    // The writer is the run's last sender, so the log ends — and leaves the map — exactly when the
    // stream does, including the memory write that reports after `done` (`#1344`, `#1485`).
    let writer_token = run_token;
    let writer_hub = hub.clone();
    tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            let frame = ctx.frame(item).await;
            writer_hub.push(frame);
        }
        writer_hub.finish();
        writer_state
            .hubs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&writer_token);
    });
    // `#1674`: the run's own watchdog. Same stop as the button presses, for the same reason the
    // button exists — nothing is reading this turn and nobody is coming back for it.
    {
        let unread_hub = hub.clone();
        tokio::spawn(async move {
            let mut unread = Unread::new();
            loop {
                tokio::time::sleep(UNREAD_TICK).await;
                if unread_hub.is_finished() {
                    break;
                }
                if unread.expired(unread_hub.readers(), Instant::now()) {
                    unread_cancel.cancel();
                    break;
                }
            }
        });
    }
    Ok(attach_stream(hub, 0))
}

/// `#1601`: one event of a run, rendered once, for every page that reads the run.
///
/// The rendering lives here rather than inside the response body because the body is now one
/// *reader* of a log the run owns: the markdown parse (`#901`) and the file a call produced
/// (`#812`) are computed by the run, so a page that reloads, or a second tab, is handed the same
/// frames the page that sent the message was handed — two readers of one turn cannot disagree
/// about what it said.
struct RenderCtx {
    turn: MdTurn,
    /// `#812`: the file each call produced, by call id. The result event carries no arguments, so
    /// the path is remembered when the call arrives and answered with when the result does.
    files: HashMap<String, String>,
    /// `#1611`: the arguments of each `write_file` that has not reported yet, by call id. Same
    /// reason as `files`: the result event is the path and the byte count, and the file itself is
    /// only in the call.
    writes: HashMap<String, String>,
    /// `#1611`: the store that can say what a written path held before the call. `None` on a
    /// dashboard whose config has the net off — then a write draws its preview and no diff.
    checkpoints: Option<Arc<eclipse_core::checkpoints::Checkpoints>>,
    rail: Reading,
    report: eclipse_core::reasoning::InForce,
    plan_store: eclipse_core::session::SessionStore,
    plan_session: String,
}

impl RenderCtx {
    async fn frame(&mut self, item: Out) -> Frame {
        let Self {
            turn,
            files,
            writes,
            checkpoints,
            rail,
            report,
            plan_store,
            plan_session,
        } = self;
        match item {
            Out::Event(AgentEvent::ToolCall {
                call_id,
                name,
                arguments,
            }) => {
                // `#1041`: the segment ends here, where the page's `sealLive()` ends it. The
                // line with no newline yet was already painted in the bubble above the call;
                // carrying it into the next segment's first completed line drew it twice.
                turn.seal();
                // The card's headline comes from the one vocabulary every surface reads
                // (`#1179`); `arguments` still travels whole for the toggle.
                let phrase = calls::phrase(&name, &arguments);
                if let Some(path) = calls::deliverable(&name, &arguments) {
                    files.insert(call_id.clone(), path);
                }
                // `#1611`: the arguments are remembered for a `write_file`, because its result
                // carries the path and the byte count but not the file itself — and the diff a row
                // draws is computed from what the model wrote.
                if name == "write_file" {
                    writes.insert(call_id.clone(), arguments.clone());
                }
                Frame::new(
                    "tool_call",
                    json!({
                        "call_id": call_id,
                        "name": name,
                        "arguments": arguments,
                        "phrase": phrase.words,
                        "block": phrase.block,
                        "preview": phrase.preview,
                        "icon": phrase.icon,
                    }),
                )
            }
            Out::Event(AgentEvent::ToolResult {
                call_id,
                name,
                output,
                is_error,
            }) => {
                // `#657`: a `plan` result is the list changing, so the page is handed the list —
                // the same JSON `/api/sessions/:id/plan` answers with. A panel that parsed the
                // prose output would be a second reading of the same text, and the two could
                // disagree about which step is in progress.
                let plan = if name == "plan" && !plan_session.is_empty() {
                    let store = plan_store.clone();
                    let session = plan_session.clone();
                    blocking(move || store.plan(&session))
                        .await
                        .and_then(Result::ok)
                        .flatten()
                } else {
                    None
                };
                let mut body = json!({
                    "call_id": call_id,
                    "name": name,
                    // The verdict is the server's, so a live row and the same row replayed from
                    // the store carry the same mark: `⊘` for a refusal, `✗` for a break, `✓` for a
                    // call that worked. The output travels for the row's toggle, not for the page.
                    "state": calls::outcome(&output, Some(is_error)).as_str(),
                    // `#1179`: what the tool did, counted — the same string the lane prints
                    // under the call, so the two surfaces cannot describe one result twice.
                    "verdict": eclipse_core::present::verdict(&name, &output, is_error),
                    // `#656`: the parse, so the live row and the reloaded row draw the same
                    // rows. `null` for a result that is not an edit. `#1611`: a write's rows come
                    // from its arguments and the store's before-copy, which is why the arguments
                    // were remembered when the call arrived.
                    "change": calls::change(
                        &name,
                        writes.get(&call_id).map(String::as_str).unwrap_or_default(),
                        &output,
                        checkpoints.as_deref(),
                    ),
                    // `#812`: the file this call produced, when it produced one and the call
                    // worked. A failed write offers nothing: "here is your file" over a
                    // refusal is a lie told with confidence.
                    // `#1033`: a tool that *names* the file it wrote (`speak` writes
                    // `speech-ab12.mp3` and says so) delivers it as surely as a `write_file`
                    // whose argument was the path.
                    "file": if is_error {
                        None
                    } else {
                        files
                            .get(&call_id)
                            .cloned()
                            .or_else(|| calls::written(&output))
                    },
                    "output": output,
                    "is_error": is_error,
                });
                // The key exists only on a `plan` result: a `null` on every other tool would be a
                // page that cleared its panel whenever the model read a file.
                if name == "plan" {
                    body["plan"] = plan_json(plan.as_ref());
                }
                Frame::new("tool_result", body)
            }
            // `#901`: the rendered lines ride beside the raw text. A page that can draw them
            // does; one that cannot still has the reply. Both come from the same parse, so the
            // streamed transcript and the replayed one are the same transcript.
            Out::Event(AgentEvent::Delta(text)) => {
                let lines = turn.delta(&text);
                Frame::new("md", json!({ "text": text, "lines": lines }))
            }
            Out::Event(AgentEvent::ReasoningDelta(text)) => {
                Frame::new("reasoning", json!({"text": text}))
            }
            Out::Event(AgentEvent::ToolCallDelta { index, json }) => {
                // The arguments stream before the call does, so the boundary is drawn here too:
                // a provider that emits commentary and then a partial call must not leave the
                // fragment in `pending` for the turn after it (`#1041`).
                turn.seal();
                Frame::new("tool_call_delta", json!({"index": index, "json": json}))
            }
            Out::Event(AgentEvent::Message(text)) => {
                // `#1033`: a file is handed over by name, so the reply's text carries the
                // marker and the page draws the card. The marker line leaves the prose the
                // reader sees — the card is the path, said better.
                let files = eclipse_core::deliver::files(&text);
                let shown = eclipse_core::deliver::strip(&text);
                Frame::new(
                    "message",
                    json!({ "text": text, "md": md::parse(&shown), "files": files }),
                )
            }
            Out::Event(AgentEvent::TurnStats {
                usage,
                context_tokens,
                budget_tokens,
            }) => Frame::new(
                "stats",
                json!({
                    "prompt_tokens": usage.prompt_tokens,
                    "completion_tokens": usage.completion_tokens,
                    "total_tokens": usage.total_tokens,
                    "cached_tokens": usage.cached_tokens,
                    "prompt_ms": usage.prompt_ms,
                    "completion_ms": usage.completion_ms,
                    "latency_ms": usage.latency_ms,
                    "ttft_ms": usage.ttft_ms,
                    "tokens_per_sec": usage.tokens_per_sec(),
                    "context_tokens": context_tokens,
                    "budget_tokens": budget_tokens,
                    "window_tokens": rail.denominator,
                    // The prompt the server counted, else the runtime's estimate — the CLI's
                    // preference, in the CLI's own function.
                    "ctx": Reading::new(
                        usage
                            .prompt_tokens
                            .or((context_tokens > 0).then_some(context_tokens as u64)),
                        rail.denominator,
                        rail.marker,
                        )
                        .text(12),
                        "effort": report.label.clone(),
                        "effort_detail": report.sentence(),
                        "effort_session": report.session,
                }),
            ),
            // The dashboard reports the refusal so a run that took two turns says why it did.
            // There is no schema input here yet, so this can only arrive from a config default.
            Out::Event(AgentEvent::SchemaRejected { error, retrying }) => Frame::new(
                "schema_rejected",
                json!({ "error": error, "retrying": retrying }),
            ),
            // `#646`: the run read the words at its iteration boundary. The bubble the page
            // already drew is marked read here rather than drawn again — the message is one row,
            // and a second one would make the transcript disagree with the store.
            Out::Event(AgentEvent::Recalled { facts }) => {
                Frame::new("recall", json!({ "facts": facts }))
            }
            // `#1485`: the settled memory write, as a status and then a line. It can arrive
            // after the run has returned, which is why it is its own event and not a field on
            // `done` — the page has already painted the answer by the time the bank answers.
            Out::Event(AgentEvent::Retain { report }) => Frame::new(
                "retain",
                json!({
                    "started": report.is_none(),
                    "items": report.as_ref().map(|r| r.items),
                    "ok": report.as_ref().map(|r| r.ok),
                }),
            ),
            Out::Event(AgentEvent::Steered { text, pending }) => {
                Frame::new("steered", json!({ "text": text, "pending": pending }))
            }
            Out::Event(AgentEvent::ContextTrimmed {
                turns,
                messages,
                memory,
                judgement,
            }) => {
                let (memory, memory_error) = match memory {
                    eclipse_core::MemoryStatus::NotUsed => ("not_used", None),
                    eclipse_core::MemoryStatus::Reused => ("reused", None),
                    eclipse_core::MemoryStatus::Saved => ("saved", None),
                    eclipse_core::MemoryStatus::SaveFailed(e) => ("save_failed", Some(e)),
                };
                // The judgement pass is the one part of a trim that a model wrote, so the
                // dashboard says whether it ran, how much of it survived, and why not.
                let (judgement, judgement_bullets, judgement_error) = match judgement {
                    eclipse_core::JudgementStatus::Off => ("off", 0, None),
                    eclipse_core::JudgementStatus::Used { bullets } => ("used", bullets, None),
                    eclipse_core::JudgementStatus::Rejected(e) => ("rejected", 0, Some(e)),
                    eclipse_core::JudgementStatus::Failed(e) => ("failed", 0, Some(e)),
                };
                Frame::new(
                    "context_trimmed",
                    json!({
                        "turns": turns,
                        "messages": messages,
                        "memory": memory,
                        "memory_error": memory_error,
                        "judgement": judgement,
                        "judgement_bullets": judgement_bullets,
                        "judgement_error": judgement_error,
                    }),
                )
            }
            Out::ApprovalRequest {
                id,
                tool,
                summary,
                timeout_secs,
            } => Frame::new(
                "approval_request",
                json!({"id": id, "tool": tool, "summary": summary, "timeout_secs": timeout_secs}),
            ),
            Out::ApprovalResolved { id, verdict } => Frame::new(
                "approval_resolved",
                json!({"id": id, "outcome": verdict.as_str()}),
            ),
            Out::QuestionRequest {
                id,
                question,
                options,
                multi,
                timeout_secs,
            } => Frame::new(
                "question_request",
                json!({
                    "id": id,
                    "question": question,
                    "options": options,
                    "multi": multi,
                    "timeout_secs": timeout_secs,
                }),
            ),
            Out::QuestionResolved { id } => Frame::new("question_resolved", json!({ "id": id })),
            Out::Cancelled => Frame::new("cancelled", json!({})),
            Out::Failed(message) => Frame::new("error", json!({"message": message})),
            Out::Done => Frame::new("done", json!({})),
        }
    }
}

/// `#1601`: the SSE body of a run — the frames from `since` on, then live, then the end.
///
/// Every reader takes this path: the page that posted the message (`since=0`, a log holding one
/// frame), the page that reloaded, and a page whose socket dropped and asks again for the seq it
/// wanted next. `since` is that seq, so a reader that has drawn nothing asks for 0.
fn attach_stream(hub: Arc<Hub>, since: u64) -> EventStream {
    // `#1674`: the run is told how many pages are reading it — this one counts from here, not from
    // the first byte it reads, so a page that has not painted anything yet is still a page waiting.
    let reader = hub.reader();
    let stream = stream::unfold(
        (
            hub,
            since.max(1),
            VecDeque::<(u64, Frame)>::new(),
            false,
            reader,
        ),
        |(hub, next, mut pending, told, reader)| async move {
            loop {
                if let Some((seq, frame)) = pending.pop_front() {
                    return Some((
                        Ok::<_, Infallible>(sse(frame.name, frame.data)),
                        (hub, seq + 1, pending, told, reader),
                    ));
                }
                // `#1673`: registered before the ring is read, and *actually* registered: an async
                // block does nothing until it is polled, and `Notify::notified` takes its place in
                // the queue on the first poll — so awaiting one only after `hub.after` missed a
                // frame pushed in that window, and hung for ever if that frame was the finish.
                // `enable` makes the registration happen here, and answers whether a wakeup was
                // already pending (which the ring read will see anyway). Its own handle, so the
                // registration does not keep `hub` from moving into the state below.
                let waker_hub = hub.clone();
                let mut waiter = Box::pin(waker_hub.notified());
                let woken = waiter.as_mut().enable();
                let read = hub.after(next, REPLAY_BATCH);
                if !told && read.evicted_through >= next && read.evicted_through > 0 {
                    // The oldest frames of a very long run are gone. Say so rather than paint a
                    // transcript with a hole in it and call it the answer.
                    let first = read
                        .frames
                        .first()
                        .map(|(seq, _)| *seq)
                        .unwrap_or(read.evicted_through + 1);
                    return Some((
                        Ok(sse(
                            "truncated",
                            json!({
                                "since": next,
                                "first": first,
                                "lost_through": read.evicted_through,
                            }),
                        )),
                        (hub, first, pending, true, reader),
                    ));
                }
                if !read.frames.is_empty() {
                    pending.extend(read.frames);
                    continue;
                }
                if read.finished {
                    return None;
                }
                // A wakeup that was already pending is a frame the read above has just handed over,
                // so waiting for the next one would be the hang this replaced.
                if !woken {
                    waiter.as_mut().await;
                }
            }
        },
    );
    Sse::new(stream.boxed()).keep_alive(KeepAlive::default())
}

/// `#1674`: how long a run with no page attached keeps going before it is stopped.
///
/// The run is not cancelled when the socket drops — that is what `#1601` is for, and a reload, a
/// navigation within the dashboard or a sleeping laptop all drop it and come back. But "comes back"
/// has to be bounded: an unattended run keeps calling the model, holds one of the four chat slots
/// and, with `approval_timeout = 0`, waits for ever on a card nobody will press. Two minutes is
/// longer than any reload and shorter than a budget.
const UNREAD_GRACE: Duration = Duration::from_secs(120);

/// How often that clock is read. Nothing here needs to be prompt to the second.
const UNREAD_TICK: Duration = Duration::from_secs(5);

/// The clock behind [`UNREAD_GRACE`], as a value a test can drive without waiting two minutes.
struct Unread {
    /// When the last reader left, or `None` while somebody is attached.
    since: Option<Instant>,
}

impl Unread {
    fn new() -> Self {
        Self { since: None }
    }

    /// One tick: `true` when the run has had no reader for the whole grace period. A reader that
    /// comes back clears it, so a reload never shortens the run's life.
    fn expired(&mut self, readers: usize, now: Instant) -> bool {
        if readers > 0 {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now.duration_since(since) >= UNREAD_GRACE
    }
}

/// How many frames one read of the ring hands back. The replay of a long run is walked in batches
/// rather than copied whole: a reader attaching to ten thousand frames should not make the server
/// hold a second copy of them to hand over one at a time.
const REPLAY_BATCH: usize = 64;

#[derive(Deserialize)]
struct SinceQuery {
    /// The seq the reader wants next. Absent means "from the beginning".
    since: Option<u64>,
}

/// `GET /api/runs/:id/stream?since=N` (`#1601`) — attach to a run that is already going.
///
/// The page that sent the message reads its reply from this same stream (its `POST /api/chat`
/// answer is an attachment at `since=0`), so a page that reloaded is not a special case: it asks
/// where the runs in this session are, is given an id, and attaches like any other reader.
async fn stream_run(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<SinceQuery>,
) -> Response {
    let hub = st
        .hubs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();
    match hub {
        Some(hub) => attach_stream(hub, q.since.unwrap_or(0)).into_response(),
        // The run has ended and its log with it. That is not an error worth a page's alarm: the
        // transcript it wrote is in the store, which is where a finished turn is read from.
        None => error(
            StatusCode::NOT_FOUND,
            "no run with that id: it has ended, and what it wrote is in the session",
        )
        .into_response(),
    }
}

/// `GET /api/sessions/:id/run` (`#1601`) — is anything running in this session, and from which row?
///
/// A reloaded page knows the session, because the session is in its URL; it does not know the run
/// id, and `#851`'s answer was that therefore nothing could reattach. `start_seq` closes that: it is
/// the store row the run's own message took, so the pane draws the transcript up to that row and
/// the run from then on, and no row is drawn twice.
async fn live_run(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    if eclipse_core::session::validate_id(&id).is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    let found = st
        .hubs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .find(|hub| hub.session() == id && !hub.is_finished())
        .map(|hub| (hub.run_id().to_string(), hub.start_seq()));
    Json(match found {
        Some((run_id, start_seq)) => json!({ "run_id": run_id, "start_seq": start_seq }),
        None => json!({ "run_id": null }),
    })
    .into_response()
}

/// One reply's markdown, as it streams (`#901`).
///
/// The parse is line-oriented in core, so a completed line can be handed over the moment its
/// newline arrives — the same rule the CLI printer follows. The partial line is held back: half of
/// `**bold**` is not a bold span, and a page that guessed would repaint the line when it closed.
#[derive(Default)]
struct MdTurn {
    parser: md::Parser,
    pending: String,
}

impl MdTurn {
    /// A segment ends where a tool call begins (`#1041`), the way the page's `sealLive()` ends it:
    /// the unfinished line was painted already, so it must not ride into the next segment's first
    /// completed line. The fence state goes with it, because the page resets its own count too.
    fn seal(&mut self) {
        self.parser.reset();
        self.pending.clear();
    }

    /// The lines completed by this chunk, parsed in order so a fence's state carries.
    fn delta(&mut self, text: &str) -> Vec<md::Line> {
        self.pending.push_str(text);
        let mut out = Vec::new();
        while let Some(nl) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=nl).collect();
            out.push(self.parser.line(line.trim_end_matches('\n')));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use eclipse_core::error::Result as CoreResult;
    use eclipse_core::message::Message;
    use eclipse_core::provider::ChatProvider;
    use eclipse_core::session::SessionStore;
    use eclipse_core::tools::{ToolRegistry, ToolSpec};
    use eclipse_core::usage::TurnUsage;
    use tower::ServiceExt;

    struct Canned;

    #[async_trait]
    impl ChatProvider for Canned {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            Ok(Message::assistant("canned reply"))
        }
    }

    /// Says what a warm llama.cpp server says: a prompt with a cached prefix, decode timings,
    /// and a measured wall time. Nothing is estimated here — these are the numbers the footer
    /// has to print, and the ones a browser run is checked against by eye.
    struct Measured;

    #[async_trait]
    impl ChatProvider for Measured {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            unreachable!()
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: eclipse_core::stream::DeltaFn<'_>,
        ) -> CoreResult<Message> {
            // A real pause, so the client's own time-to-first-token is a number rather than 0:
            // the runtime measures `ttft_ms` itself and ignores whatever a provider claims.
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            on_delta(eclipse_core::stream::Delta::Text("measured ".into()));
            on_delta(eclipse_core::stream::Delta::Text("reply".into()));
            Ok(Message::assistant("measured reply"))
        }

        fn take_usage(&self) -> Option<TurnUsage> {
            // Named so the numbers are not bare literals after a `*_tokens` key: a file write
            // that puts `tokens: 30000` on a line reads like a secret assignment to the
            // redactor on the way in.
            let prompt = 30_000_u64;
            let total = 30_120_u64;
            let cached = 19_000_u64;
            Some(TurnUsage {
                prompt_tokens: Some(prompt),
                completion_tokens: Some(120),
                total_tokens: Some(total),
                cached_tokens: Some(cached),
                prompt_ms: Some(300),
                completion_ms: Some(2_500),
                latency_ms: 2_900,
                ttft_ms: Some(1_500),
            })
        }
    }

    /// Replays scripted replies, one per model call.
    struct Scripted(Mutex<Vec<Message>>);

    impl Scripted {
        fn new(mut replies: Vec<Message>) -> Arc<Self> {
            replies.reverse();
            Arc::new(Self(Mutex::new(replies)))
        }
    }

    #[async_trait]
    impl ChatProvider for Scripted {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            Ok(self.0.lock().unwrap().pop().expect("script exhausted"))
        }
    }

    struct Streaming;

    #[async_trait]
    impl ChatProvider for Streaming {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            unreachable!()
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: eclipse_core::stream::DeltaFn<'_>,
        ) -> CoreResult<Message> {
            on_delta(eclipse_core::stream::Delta::Text("tok".into()));
            on_delta(eclipse_core::stream::Delta::Text("ens".into()));
            Ok(Message::assistant("tokens"))
        }
    }

    /// Never answers: a run against it stays in flight until something cancels it.
    /// `entered` is set when the model call starts, `dropped` when that call's future is
    /// dropped — which is exactly what cancellation does to it.
    struct Hangs {
        entered: Arc<std::sync::atomic::AtomicBool>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    struct MarkDropped(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for MarkDropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl ChatProvider for Hangs {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            unreachable!()
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            _: eclipse_core::stream::DeltaFn<'_>,
        ) -> CoreResult<Message> {
            self.entered.store(true, Ordering::SeqCst);
            let _dropped = MarkDropped(self.dropped.clone());
            tokio::time::sleep(Duration::from_secs(600)).await;
            Ok(Message::assistant("too late"))
        }
    }

    /// A dashboard whose provider never answers, plus the two flags to watch it with.
    fn hanging_state(
        dir: &std::path::Path,
    ) -> (
        Shared,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let store = SessionStore::new(dir.join("sessions"));
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let agent = Agent::new(
            Arc::new(Hangs {
                entered: entered.clone(),
                dropped: dropped.clone(),
            }),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        );
        let st = Arc::new(authed(Some(Arc::new(agent)), store, "m", None));
        (st, entered, dropped)
    }

    /// Poll a flag for up to `ms`, so a test never depends on a fixed sleep being enough.
    async fn wait_for(flag: &Arc<std::sync::atomic::AtomicBool>, ms: u64) -> bool {
        for _ in 0..(ms / 20) {
            if flag.load(Ordering::SeqCst) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        flag.load(Ordering::SeqCst)
    }

    fn cancel_req(run_id: &str) -> HttpRequest<Body> {
        HttpRequest::post(format!("/api/runs/{run_id}/cancel"))
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .body(Body::empty())
            .unwrap()
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const LOGIN_ID: &str = "test-login-id";

    fn authed(
        agent: Option<Arc<Agent>>,
        store: SessionStore,
        model: &str,
        config_error: Option<String>,
    ) -> AppState {
        AppState::new(
            agent,
            store,
            model.into(),
            config_error,
            TOKEN.into(),
            std::time::Duration::from_secs(
                eclipse_core::config::DEFAULT_SESSION_TTL_HOURS * 60 * 60,
            ),
        )
        .with_login(LOGIN_ID)
    }

    fn state(dir: &std::path::Path, configured: bool) -> Shared {
        state_with(dir, configured, None)
    }

    /// State whose login throttle waits on test-sized delays instead of seconds.
    fn state_throttled(dir: &std::path::Path, throttle: LoginThrottle) -> Shared {
        match Arc::try_unwrap(state(dir, true)) {
            Ok(mut st) => {
                st.throttle = throttle;
                Arc::new(st)
            }
            Err(_) => panic!("a state built here is not shared yet"),
        }
    }

    /// The same router state, with a config file the settings endpoints can read and write.
    fn state_with(
        dir: &std::path::Path,
        configured: bool,
        config: Option<std::path::PathBuf>,
    ) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let agent = configured.then(|| {
            Arc::new(Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            ))
        });
        Arc::new(
            authed(
                agent,
                store,
                "test-<model>",
                (!configured).then(|| "provider.base_url is not set".into()),
            )
            .with_config_path(config, None),
        )
    }

    /// `#1613`: a card's token is the only door. A press that names none that is live does nothing
    /// at all and says so — this is what a page that reloaded, or a gateway that restarted between
    /// the card and the press, actually sees.
    #[tokio::test]
    async fn a_maintenance_press_without_a_live_token_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), false);
        let gone = decide_maintenance(
            State(st.clone()),
            Path("0123456789abcdef".to_string()),
            Json(MaintenanceAnswer {
                answer: "yes".to_string(),
            }),
        )
        .await;
        assert_eq!(gone.status(), StatusCode::GONE);
        let said = body_text(gone).await;
        assert!(said.contains("no longer live"), "{said}");
    }

    /// `#1613`: a cancel spends the token and queues nothing — the answer says so in the same words
    /// the card promised, and the card cannot be pressed a second time.
    #[tokio::test]
    async fn cancelling_a_maintenance_card_queues_nothing_and_spends_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), false);
        let token = st.ask_maintenance("restart").expect("a token");
        let answered = decide_maintenance(
            State(st.clone()),
            Path(token.clone()),
            Json(MaintenanceAnswer {
                answer: "no".to_string(),
            }),
        )
        .await;
        assert_eq!(answered.status(), StatusCode::OK);
        let body = body_text(answered).await;
        assert!(body.contains("cancelled"), "{body}");
        assert!(body.contains("gateway is unchanged"), "{body}");
        assert!(
            st.take_maintenance(&token).is_none(),
            "a cancel is an answer, and an answer spends the card"
        );
    }

    /// `#1612`, `#1613`: the page half of the contract, asserted on the shipped file the way the
    /// other page tests are. Three pieces: the card exists, an SSE drop paints `restarting` instead
    /// of a dead tab, and the page comes back by itself — polling `/healthz` rather than reloading,
    /// because a reload would lose the transcript.
    #[test]
    fn the_page_draws_the_card_and_waits_out_a_restart() {
        assert!(INDEX_HTML.contains("function maintenanceCard(text, confirm)"));
        assert!(INDEX_HTML.contains("post('/api/maintenance/' + encodeURIComponent(confirm.token)"));
        assert!(INDEX_HTML.contains("the gateway is restarting — waiting for it to come back"));
        assert!(INDEX_HTML.contains("fetch('/healthz', { cache: 'no-store' })"));
        assert!(INDEX_HTML.contains("this page reconnected by itself"));
        // An interrupted run is named as interrupted, never as lost and never left answering.
        assert!(INDEX_HTML.contains("interrupted by the ' + verb"));
        // And the cards the dead process left stop looking answerable, both kinds: a button that
        // can only return `no longer live` is the defect, not the refusal it eventually sends.
        assert!(INDEX_HTML.contains("function staleCards(why)"));
        assert!(INDEX_HTML.contains("staleCards('the ' + verb + ' went ahead"));
        assert!(INDEX_HTML.contains("for (const [id, p] of pendingQuestions)"));
        // And the end of the dead stream must not wipe the line that explains the wait.
        assert!(INDEX_HTML.contains("!retainLine && !gatewayRestarting"));
    }

    /// The response body as text: the refusals are read by a person, so what they say is tested.
    ///
    /// The cap is generous because the page itself is one: it carries the CSS, the palette and the
    /// script, so it grew past 64 KB when the cron pane moved in — and a body over the limit is
    /// silently empty here, which reads as "the server said nothing" rather than "the test was
    /// too small".
    async fn body_text(r: Response) -> String {
        let bytes = axum::body::to_bytes(r.into_body(), 512 * 1024)
            .await
            .unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// The same state, with an update watch over a state directory the test can fill.
    fn state_watching(dir: &std::path::Path, check: eclipse_core::config::UpdateCheck) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let mut st = authed(None, store, "test-<model>", None);
        st.update = Some(eclipse_core::update::Watch::at(
            dir.join("state"),
            &eclipse_core::config::UpdateConfig {
                check,
                track: eclipse_core::config::Track::Release,
                remote: None,
                releases: Some("http://127.0.0.1:1/latest".into()),
            },
        ));
        Arc::new(st)
    }

    /// `GET /api/update` is a read of the two files the CLI reads, and it says the same thing
    /// they say: same numbers, same comparison, no request of its own.
    #[tokio::test]
    async fn api_update_reports_the_cache_the_cli_would_show() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("install.json"),
            r#"{"channel":"release","prefix":"/x","installed_at":"t","version":"0.2.0"}"#,
        )
        .unwrap();
        let now = eclipse_core::session::now_ms() / 1000;
        std::fs::write(
            state.join("update.json"),
            format!(r#"{{"checked_at":{now},"latest":"v0.3.0"}}"#),
        )
        .unwrap();

        let app = router(state_watching(
            dir.path(),
            eclipse_core::config::UpdateCheck::Daily,
        ));
        let resp = app
            .clone()
            .oneshot(get_req("/api/update", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
        assert_eq!(body["installed"], "0.2.0");
        assert_eq!(body["latest"], "v0.3.0");
        assert_eq!(body["behind"], true, "the same answer the CLI badges");
        assert_eq!(body["channel"], "release");
        assert_eq!(body["checked_at"], now);

        // Read-only: the path answers GET and nothing else, so a badge cannot be a button.
        let post = HttpRequest::post("/api/update")
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("origin", "http://127.0.0.1:8787")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(post).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "nothing writes this endpoint"
        );
    }

    /// The switch the user asked for: `[update] check = "off"` means no badge, even though the
    /// cache still holds an answer that would otherwise be one.
    #[tokio::test]
    async fn api_update_shows_nothing_when_the_check_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("install.json"),
            r#"{"channel":"release","prefix":"/x","installed_at":"t","version":"0.2.0"}"#,
        )
        .unwrap();
        let now = eclipse_core::session::now_ms() / 1000;
        std::fs::write(
            state.join("update.json"),
            format!(r#"{{"checked_at":{now},"latest":"v0.3.0"}}"#),
        )
        .unwrap();

        let app = router(state_watching(
            dir.path(),
            eclipse_core::config::UpdateCheck::Off,
        ));
        let resp = app
            .oneshot(get_req("/api/update", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
        assert_eq!(body["behind"], false, "the user said not to be told");
        assert_eq!(body["latest"], serde_json::Value::Null);
    }

    /// `GET /api/sessions/:id` is what the page replays a session from. It carries the stored
    /// messages exactly as the provider would see them, with one statement per tool call in a
    /// `calls` array beside them — so the row on screen is the server's rule, and the arguments
    /// inside the message stay byte-identical to what was stored and what a request would send.
    #[tokio::test]
    async fn a_stored_session_carries_a_statement_beside_each_call() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        let arguments = r#"{"path":"crates/x/src/session.rs","content":"abc"}"#;
        store.append(&id, &Message::user("write it")).unwrap();
        store
            .append(
                &id,
                &Message::assistant_tool_calls(
                    None,
                    vec![eclipse_core::message::ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: eclipse_core::message::FunctionCall {
                            name: "write_file".into(),
                            arguments: arguments.into(),
                        },
                    }],
                ),
            )
            .unwrap();
        store
            .append(&id, &Message::tool_result("c1", "wrote it"))
            .unwrap();
        let app = router(st);

        let r = app
            .clone()
            .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body: Vec<serde_json::Value> = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(body.len(), 3, "the whole transcript, oldest first");
        assert!(
            body[0].get("calls").is_none(),
            "a message with no calls grows no array"
        );
        assert_eq!(
            body[1]["calls"][0]["phrase"], "Writing crates/x/src/session.rs",
            "the statement the page puts on the row"
        );
        assert_eq!(
            body[1]["calls"][0]["state"], "ok",
            "and the verdict, so the row's mark is right on replay and not only live"
        );
        assert_eq!(
            body[1]["calls"][0]["file"], "crates/x/src/session.rs",
            "`#812`: and the file it produced, so a reloaded row offers the same card the run did"
        );
        assert_eq!(
            body[1]["tool_calls"][0]["function"]["arguments"], arguments,
            "and the arguments are exactly what the store holds, for the toggle"
        );
        assert_eq!(body[2]["content"], "wrote it", "a result is unaffected");
    }

    /// `#812`: a write that did not work offers nothing. "Here is your file" over a refusal is a
    /// lie told with confidence, and a replayed row must not tell it either.
    #[tokio::test]
    async fn a_failed_write_offers_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store.append(&id, &Message::user("write it")).unwrap();
        store
            .append(
                &id,
                &Message::assistant_tool_calls(
                    None,
                    vec![eclipse_core::message::ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: eclipse_core::message::FunctionCall {
                            name: "write_file".into(),
                            arguments: r#"{"path":"crates/x/src/session.rs","content":"abc"}"#
                                .into(),
                        },
                    }],
                ),
            )
            .unwrap();
        store
            .append(
                &id,
                &Message::tool_result("c1", "refused: outside the workspace"),
            )
            .unwrap();
        store.set_tool_outcome(&id, "c1", true).unwrap();

        let r = router(st)
            .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        let body: Vec<serde_json::Value> = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(body[1]["calls"][0]["state"], "failed");
        assert!(
            body[1]["calls"][0].get("file").is_none(),
            "the row offers no card for a write that did not land: {}",
            body[1]["calls"][0]
        );
    }

    /// `#657`: a reloaded session's panel equals the live run's, because both are one function —
    /// [`plan_json`] — applied to the same rows. This pins the endpoint to that function: the page
    /// gets the summary line the terminal prints, the revision, and which single step is in
    /// progress. A second `in_progress` cannot reach it: the store's writer normalises the list.
    #[tokio::test]
    async fn a_reloaded_sessions_plan_is_the_json_a_live_plan_result_carries() {
        use eclipse_core::plans::{Item, Status as Step};

        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), false);
        let store = st.store.clone();
        let id = store.new_id();
        store
            .set_plan(
                &id,
                &[
                    Item::new("550", "#550 the header", Step::Done),
                    Item::new("551", "#551 the writer", Step::InProgress),
                    Item::new("552", "#552 the panel", Step::Pending),
                ],
            )
            .unwrap();
        let stored = store.plan(&id).unwrap().unwrap();

        let r = router(st)
            .oneshot(get_req(
                &format!("/api/sessions/{id}/plan"),
                "127.0.0.1:8787",
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(
            body,
            plan_json(Some(&stored)),
            "the endpoint and the live frame are one shape from one function"
        );
        assert_eq!(body["summary"], "plan 1/3 \u{00b7} next #551");
        assert_eq!(body["revision"], 1);
        assert_eq!(body["done"], 1);
        assert_eq!(body["total"], 3);
        let reading: Vec<&str> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["current"] == true)
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            reading,
            ["551"],
            "exactly one step is in progress, and it is the one the live run coloured"
        );
        assert_eq!(
            body["items"][1]["label"], "#551",
            "an issue-number id is shown as a person would type it"
        );
        assert_eq!(body["items"][1]["status"], "in_progress");
    }

    /// A session that has never had a plan answers `null`, which the page draws as no panel:
    /// `plan 0/0` above the composer would be a list the model never wrote.
    #[tokio::test]
    async fn a_session_with_no_plan_answers_null() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), false);
        let id = st.store.new_id();
        st.store.append(&id, &Message::user("hello")).unwrap();
        let r = router(st)
            .oneshot(get_req(
                &format!("/api/sessions/{id}/plan"),
                "127.0.0.1:8787",
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        assert!(
            body.is_null(),
            "no plan is a null, not an empty list: {body}"
        );
    }

    /// `#656`: an edit's rows travel beside the stored output, parsed once in core. The page does
    /// not re-read the diff, and a reload draws the same rows as the live run — with the count on
    /// the row above, so the reloaded transcript says how much changed without opening anything.
    #[tokio::test]
    async fn a_stored_edit_carries_its_rows_and_count() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        let diff = "@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n";
        store.append(&id, &Message::user("fix it")).unwrap();
        store
            .append(
                &id,
                &Message::assistant_tool_calls(
                    None,
                    vec![eclipse_core::message::ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: eclipse_core::message::FunctionCall {
                            name: "patch".into(),
                            arguments: r#"{"path":"src/x.rs","old_string":"two","new_string":"2"}"#
                                .into(),
                        },
                    }],
                ),
            )
            .unwrap();
        store
            .append(&id, &Message::tool_result("c1", diff))
            .unwrap();
        let app = router(st);

        let r = app
            .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        let body: Vec<serde_json::Value> = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(body[1]["calls"][0]["phrase"], "Editing src/x.rs");
        let change = &body[1]["calls"][0]["change"];
        assert_eq!(change["label"], "+1 \u{2212}1", "the count the row carries");
        assert_eq!(
            (change["added"].as_u64(), change["removed"].as_u64()),
            (Some(1), Some(1))
        );
        let rows = change["rows"].as_array().expect("rows, not a string");
        assert_eq!(
            rows.len(),
            5,
            "the header, two context rows, a removal and an addition"
        );
        assert_eq!(rows[0]["kind"], "sep");
        assert_eq!(rows[2]["kind"], "remove");
        assert_eq!(rows[2]["text"], "two");
        assert_eq!(rows[3]["kind"], "add");
        assert_eq!(rows[3]["text"], "2");
        // The output is still there: the toggle shows what the tool said, rows are the drawing.
        assert_eq!(body[2]["content"], diff);
    }

    /// The verdict is read off a stored result because the message carries no `is_error`: a shell
    /// call opens with its exit code and a refusal says the user declined. A call with no result
    /// yet is still running — the state a session that died mid-call should show.
    #[tokio::test]
    async fn a_replayed_session_marks_each_call_the_way_it_ended() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        let call = |id: &str| eclipse_core::message::ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: eclipse_core::message::FunctionCall {
                name: "shell".into(),
                arguments: r#"{"command":"date"}"#.into(),
            },
        };
        store.append(&id, &Message::user("three of them")).unwrap();
        store
            .append(
                &id,
                &Message::assistant_tool_calls(None, vec![call("a"), call("b"), call("c")]),
            )
            .unwrap();
        store
            .append(
                &id,
                &Message::tool_result("a", "exit code: 0\nstdout:\nMon Nov 30\n"),
            )
            .unwrap();
        store
            .append(
                &id,
                &Message::tool_result("b", "exit code: 2\nstdout:\n\nstderr:\nno\n"),
            )
            .unwrap();
        store
            .append(
                &id,
                &Message::tool_result("c", "the user declined to run `shell`: that is a delete"),
            )
            .unwrap();
        let app = router(st);

        let r = app
            .clone()
            .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        let body: Vec<serde_json::Value> = serde_json::from_str(&text(r).await).unwrap();
        let states: Vec<&str> = body[1]["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["state"].as_str().unwrap())
            .collect();
        assert_eq!(
            states,
            ["ok", "failed", "refused"],
            "the exit code and the refusal are read off the text, one mark each"
        );
        assert_eq!(
            body[1]["calls"][2]["phrase"], "Running",
            "and every row still has its statement"
        );
    }

    /// `#447`: a `read_file` that failed stores a bare sentence — no exit code, no denial — so the
    /// text says nothing about whether it worked, and the replayed row drew ✓ over a call that
    /// broke. The verdict is recorded beside the message now, and the text stays the fallback for
    /// sessions written before that was kept.
    #[tokio::test]
    async fn a_replayed_failure_with_no_exit_code_is_marked_failed() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        let call = |call_id: &str| eclipse_core::message::ToolCall {
            id: call_id.into(),
            kind: "function".into(),
            function: eclipse_core::message::FunctionCall {
                name: "read_file".into(),
                arguments: r#"{"path":"gone.txt"}"#.into(),
            },
        };
        store.append(&id, &Message::user("read two files")).unwrap();
        store
            .append(
                &id,
                &Message::assistant_tool_calls(None, vec![call("a"), call("b")]),
            )
            .unwrap();
        // `a`: the record says it broke. `b`: nothing on record, which is the old shape.
        store
            .append(&id, &Message::tool_result("a", "no such file: gone.txt"))
            .unwrap();
        store.set_tool_outcome(&id, "a", true).unwrap();
        store
            .append(&id, &Message::tool_result("b", "no such file: gone.txt"))
            .unwrap();
        let app = router(st);

        let r = app
            .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        let body: Vec<serde_json::Value> = serde_json::from_str(&text(r).await).unwrap();
        let states: Vec<&str> = body[1]["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["state"].as_str().unwrap())
            .collect();
        assert_eq!(
            states,
            ["failed", "ok"],
            "the record decides when there is one; without it the text still guesses"
        );
    }

    /// A call whose result never landed is running, not ok: a session that ended mid-call must not
    /// claim the call worked.
    #[tokio::test]
    async fn a_call_with_no_result_is_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store
            .append(
                &id,
                &Message::assistant_tool_calls(
                    None,
                    vec![eclipse_core::message::ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: eclipse_core::message::FunctionCall {
                            name: "shell".into(),
                            arguments: r#"{"command":"sleep 900"}"#.into(),
                        },
                    }],
                ),
            )
            .unwrap();
        let app = router(st);

        let r = app
            .clone()
            .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        let body: Vec<serde_json::Value> = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(body[0]["calls"][0]["state"], "running");
    }

    #[test]
    fn the_refusal_names_which_check_failed_and_what_arrived() {
        let logins = Logins::new(Duration::from_secs(60));
        let post = Method::POST;
        let at = |h: Option<&str>, o: Option<&str>| {
            arrival_refusal(&logins, &post, "/api/chat", h, o, None, None)
        };

        let no_host = at(None, None).expect("refused");
        assert!(no_host.contains("no Host header"), "{no_host}");
        let foreign = at(Some("dash.example.com"), None).expect("refused");
        assert!(foreign.contains("dash.example.com"), "{foreign}");
        let cross_site =
            at(Some("127.0.0.1:8787"), Some("http://127.0.0.1:9999")).expect("refused");
        assert!(
            cross_site.contains("Origin") && cross_site.contains("9999"),
            "{cross_site}"
        );

        // `null` is its own case and says what it means, because a person reading it has to decide
        // whether they are in an embedded pane or under attack.
        let anonymous = at(Some("127.0.0.1:8787"), Some("null")).expect("refused");
        assert!(anonymous.contains("Origin \"null\""), "{anonymous}");
        assert!(
            anonymous.contains(CSRF_HEADER),
            "and names the token that would have let it through: {anonymous}"
        );

        // A plain navigation sends no Origin; the same authority under either scheme is this
        // dashboard; a trailing dot is the same name.
        assert!(at(Some("localhost:8787"), None).is_none());
        assert!(at(Some("127.0.0.1:8787"), Some("http://127.0.0.1:8787")).is_none());
        assert!(at(Some("127.0.0.1:8787"), Some("https://127.0.0.1:8787")).is_none());
        assert!(at(Some("localhost.:8787"), Some("http://localhost.:8787")).is_none());
    }

    #[test]
    fn reading_is_never_refused_and_signing_in_survives_a_null_origin() {
        let logins = Logins::new(Duration::from_secs(60));
        let at = |m: Method, path: &str, o: Option<&str>| {
            arrival_refusal(&logins, &m, path, Some("127.0.0.1:8787"), o, None, None)
        };
        // A cross-site GET changes nothing, and `SameSite=Strict` means it does not even carry the
        // cookie; refusing it would only break the page that a browser renders inside a frame.
        assert!(at(Method::GET, "/api/sessions", Some("https://evil.example")).is_none());
        // Signing in: the token in the body is the credential, so a sender that names no origin
        // gains nothing a guesser could not.
        assert!(at(Method::POST, "/login", None).is_none());
        assert!(at(Method::POST, "/login", Some("http://127.0.0.1:8787")).is_none());
        // A named foreign origin on the login route is still refused: nothing legitimate does that.
        assert!(at(Method::POST, "/login", Some("https://evil.example")).is_some());
        // `Origin: null` is a sandboxed frame, and it can post here without a cookie — the one thing
        // it could do is spend the single global login throttle (`#849`).
        assert!(at(Method::POST, "/login", Some("null")).is_some());
    }

    #[test]
    fn a_matching_origin_does_not_stand_in_for_the_token() {
        let logins = Logins::new(Duration::from_secs(60));
        let (id, csrf) = logins.create().expect("session");
        let at = |origin: Option<&str>, presented: Option<&str>| {
            arrival_refusal(
                &logins,
                &Method::POST,
                "/api/chat",
                Some("127.0.0.1:8787"),
                origin,
                presented,
                Some(&id),
            )
        };
        // The defect `#849` is about: an origin matching the Host used to be the whole check, and a
        // form post carrying no Origin at all was let through untouched.
        assert!(
            at(Some("http://127.0.0.1:8787"), None).is_some(),
            "the same origin alone is not this session's token"
        );
        assert!(
            at(None, None).is_some(),
            "no Origin at all is exactly what a forged cross-site form sends"
        );
        // With the token it is allowed from either origin, which is the path the page itself takes.
        assert!(at(Some("http://127.0.0.1:8787"), Some(&csrf)).is_none());
        assert!(at(None, Some(&csrf)).is_none());
        // Reading is still free.
        assert!(arrival_refusal(
            &logins,
            &Method::GET,
            "/api/sessions",
            Some("127.0.0.1:8787"),
            None,
            None,
            Some(&id)
        )
        .is_none());
    }

    #[test]
    fn the_csrf_token_is_what_lets_an_anonymous_origin_change_something() {
        let logins = Logins::new(Duration::from_secs(60));
        let (id, csrf) = logins.create().expect("session");
        let at = |o: &str, presented: Option<&str>, session: &str| {
            arrival_refusal(
                &logins,
                &Method::POST,
                "/api/chat",
                Some("127.0.0.1:8787"),
                Some(o),
                presented,
                Some(session),
            )
        };
        assert!(
            at("null", Some(&csrf), &id).is_none(),
            "the session token is the second lock"
        );
        // A named foreign origin is refused even with the right token: the token cannot have come
        // from a page on another site, so the pair means something else went wrong.
        assert!(at("https://evil.example", Some(&csrf), &id).is_some());
        assert!(at("null", None, &id).is_some(), "no token, no entry");
        assert!(at("null", Some("not-the-token"), &id).is_some());
        assert!(at("null", Some(&csrf), "some-other-session").is_some());

        // Another session's token is not this session's token.
        let (other, other_csrf) = logins.create().expect("session");
        assert_ne!(other, id);
        assert!(at("null", Some(&other_csrf), &id).is_some());
    }

    /// A signed-in cookie jar and the page's CSRF token, for a router built on `dir`.
    async fn sign_in(app: &axum::Router) -> (String, String) {
        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/login")
                    .header("host", "127.0.0.1:8787")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("token={TOKEN}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "signed in");
        let cookie = r
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .expect("a session cookie")
            .to_string();
        let jar = cookie.split(';').next().unwrap().to_string();
        let page = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::get("/")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let csrf = csrf_of(&page);
        (jar, csrf)
    }

    #[tokio::test]
    async fn the_settings_endpoints_read_the_file_write_it_and_never_show_a_secret() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"seed\"\n",
        )
        .unwrap();
        let app = router(state_with(dir.path(), true, Some(config_path.clone())));
        let (jar, csrf) = sign_in(&app).await;

        // GET: the catalogue `/settings` prints and `config keys` lists.
        let body = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::get("/api/settings")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        let keys: Vec<&str> = parsed["settings"]
            .as_array()
            .expect("a settings array")
            .iter()
            .filter_map(|s| s["key"].as_str())
            .collect();
        assert!(keys.contains(&"provider.model"), "{keys:?}");

        // POST: one key, typed the way a person types it — the same parse `config set` uses.
        let written = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::post("/api/settings")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .header("x-eclipse-csrf", &csrf)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"key":"provider.model","value":"qwen3-coder"}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&written).expect("json");
        assert_eq!(parsed["key"], "provider.model");
        assert_eq!(parsed["value"], "\"qwen3-coder\"");
        assert_eq!(parsed["is_default"], false);
        // The file, not a copy in memory: this is what the next run loads.
        let on_disk = std::fs::read_to_string(&config_path).unwrap();
        assert!(on_disk.contains("qwen3-coder"), "{on_disk}");
    }

    /// `#571`: under a profile, every dashboard config write landed in the shared base
    /// `config.toml`. `apply_setting` and `mcp_edit` read and saved `config_path` directly, and
    /// `config_path` is the base the process was started with — so a key the profile's overlay
    /// pinned made the reload answer with the *unchanged* value while every other profile's file
    /// was being edited. `config set` under the same profile writes the overlay; the page now asks
    /// the same function.
    #[tokio::test]
    async fn a_settings_write_under_a_profile_lands_in_that_profiles_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home/.eclipse");
        std::fs::create_dir_all(&root).unwrap();
        let base = root.join("config.toml");
        let before = "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"seed\"\n";
        std::fs::write(&base, before).unwrap();
        let overlay = root.join("profiles/work/config.toml");

        let st = match Arc::try_unwrap(state(dir.path(), true)) {
            Ok(st) => st,
            Err(_) => panic!("a state built here is not shared yet"),
        }
        .with_config_path(Some(base.clone()), Some("work".into()))
        .with_config_targets(false, Some(root.clone()));
        let app = router(Arc::new(st));
        let (jar, csrf) = sign_in(&app).await;

        let written = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::post("/api/settings")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .header("x-eclipse-csrf", &csrf)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"key":"provider.model","value":"work-model"}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&written).expect("json")["key"],
            "provider.model",
            "the write answered for the key it was given: {written}"
        );

        // The overlay holds it, and the base file is byte-identical: no other profile moved.
        let overlay_text = std::fs::read_to_string(&overlay).expect("the overlay was written");
        assert!(overlay_text.contains("work-model"), "{overlay_text}");
        assert_eq!(
            std::fs::read_to_string(&base).unwrap(),
            before,
            "the shared base file was not touched"
        );
        // ...and the profile reads it: base + overlay is where this value now comes from. The
        // loader is handed the same root the dashboard was, so this is the answer the page's own
        // read-back gives on a machine where the process env is the one that built the state.
        let home = root.parent().unwrap().display().to_string();
        let env = |key: &str| match key {
            "HOME" => Some(home.clone()),
            _ => None,
        };
        let loaded =
            eclipse_core::config::Config::load_with_profile(Some(&base), Some("work"), &env)
                .expect("the profile loads");
        assert_eq!(loaded.provider.model, "work-model");

        // The MCP pane names the same file, because that is where the entry it writes would go.
        let listing = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::get("/api/mcp")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&listing).expect("json");
        assert_eq!(parsed["config_path"], overlay.display().to_string());
    }

    /// The other half, so "writes go to the overlay" does not become "writes never go to the base":
    /// with no profile served, the same write lands in the file the process was started with.
    #[tokio::test]
    async fn a_settings_write_with_no_profile_still_lands_in_the_file_it_was_started_with() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home/.eclipse");
        std::fs::create_dir_all(&root).unwrap();
        let base = root.join("config.toml");
        std::fs::write(
            &base,
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"seed\"\n",
        )
        .unwrap();

        let st = match Arc::try_unwrap(state(dir.path(), true)) {
            Ok(st) => st,
            Err(_) => panic!("a state built here is not shared yet"),
        }
        .with_config_path(Some(base.clone()), None)
        .with_config_targets(false, Some(root.clone()));
        let st = Arc::new(st);
        let _app = router(st.clone());

        let written = apply_setting(&st, "provider.model", Some("base-model")).await;
        assert!(written.is_ok(), "{written:?}");
        let on_disk = std::fs::read_to_string(&base).unwrap();
        assert!(on_disk.contains("base-model"), "{on_disk}");
        assert!(
            !root.join("profiles").exists(),
            "nothing was created for a profile nobody serves"
        );
    }

    /// `#399`: a setting is a read-edit-write over the whole file, so two of them at once both read
    /// the old text and the later write drops the earlier one — a setting the user saw confirmed,
    /// gone, with no error anywhere. The lock is what serialises them; this holds it and watches the
    /// write wait, which is deterministic where racing two real writes would not be.
    #[tokio::test]
    async fn a_settings_write_waits_for_the_one_already_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"seed\"\n",
        )
        .unwrap();
        let st = state_with(dir.path(), true, Some(config_path.clone()));

        let writes = st.config_writes.clone();
        let holder = tokio::task::spawn_blocking(move || {
            let guard = writes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::thread::sleep(std::time::Duration::from_millis(1000));
            drop(guard);
        });
        // Give the holder the lock before the write asks for it.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = done.clone();
        let writer = tokio::spawn(async move {
            let written = apply_setting(&st, "provider.model", Some("waited")).await;
            finished.store(true, std::sync::atomic::Ordering::SeqCst);
            written
        });
        // Uncontended, the whole read-edit-write takes ~75 ms here even cold; 300 ms into a write
        // whose file another writer is holding means the lock was never consulted.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !done.load(std::sync::atomic::Ordering::SeqCst),
            "the second write finished while the first one held the file"
        );
        holder.await.unwrap();
        let written = writer.await.unwrap();
        assert!(written.is_ok(), "the write failed: {written:?}");
        let on_disk = std::fs::read_to_string(&config_path).unwrap();
        assert!(on_disk.contains("waited"), "{on_disk}");
    }

    #[tokio::test]
    async fn a_key_nothing_reads_is_refused_rather_than_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[provider]\nmodel = \"seed\"\n").unwrap();
        let app = router(state_with(dir.path(), true, Some(path.clone())));
        let (jar, csrf) = sign_in(&app).await;
        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/settings")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", &jar)
                    .header("x-eclipse-csrf", &csrf)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"key":"nope.nope","value":"1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("nope"), "{on_disk}");
    }

    #[tokio::test]
    async fn a_secret_setting_is_listed_without_its_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[provider]\napi_key = \"sk-live-0123456789abcdef\"\n",
        )
        .unwrap();
        let app = router(state_with(dir.path(), true, Some(path)));
        let (jar, _csrf) = sign_in(&app).await;
        let page = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::get("/api/settings")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(!page.contains("sk-live"), "the key leaked: {page}");
        assert!(page.contains("\"secret\":true"), "{page}");
        assert!(page.contains("\"set\":true"), "{page}");
    }
    /// `#267`: a row carries enough for a control — the type, one line of explanation, and the
    /// values a closed set accepts. All three come from the catalogue, so the page can be a view of
    /// it rather than a second table that has to be kept in step.
    #[tokio::test]
    async fn a_setting_row_carries_its_type_its_words_and_its_choices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[provider]\nmodel = \"seed\"\n").unwrap();
        let app = router(state_with(dir.path(), true, Some(path)));
        let (jar, _csrf) = sign_in(&app).await;
        let body = body_text(
            app.oneshot(
                HttpRequest::get("/api/settings")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", &jar)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        let rows = parsed["settings"].as_array().expect("an array");
        let row = |key: &str| {
            rows.iter()
                .find(|r| r["key"] == json!(key))
                .unwrap_or_else(|| panic!("{key} is in the catalogue"))
        };

        // A type the page can switch on, and a sentence it can print.
        assert_eq!(row("agent.trace_content")["kind"], json!("bool"));
        assert_eq!(row("provider.temperature")["kind"], json!("float"));
        assert_eq!(row("provider.model")["kind"], json!("str"));
        assert_eq!(row("tools.deferred")["kind"], json!("list"));

        // The closed sets are the enums' own words, and an open key offers none.
        assert_eq!(
            row("cli.approval")["choices"],
            json!(["ask", "auto", "smart"])
        );
        assert_eq!(
            row("tools.shell")["choices"],
            json!(["deny", "ask", "allow"])
        );
        assert_eq!(
            row("update.check")["choices"],
            json!(["daily", "weekly", "off"])
        );
        assert_eq!(row("provider.model")["choices"], json!([]));

        // `#647`: the two `reasoning_display` keys carry their closed set, so the settings
        // window offers exactly the three words the config refuses to load anything else with.
        assert_eq!(
            row("cli.reasoning_display")["choices"],
            json!(["folded", "full", "hidden"])
        );
        assert_eq!(
            row("web.reasoning_display")["choices"],
            json!(["folded", "full", "hidden"])
        );
        // `#1626`: the tool-call display is the same closed set, on the same three surfaces.
        assert_eq!(
            row("web.tool_display")["choices"],
            json!(["folded", "full", "hidden"])
        );
        assert_eq!(
            row("cli.tool_display")["choices"],
            json!(["folded", "full", "hidden"])
        );
        assert_eq!(
            row("gateway.tool_display")["choices"],
            json!(["folded", "full", "hidden"])
        );

        // Every key says what it does — the invariant a new key has to keep.
        for r in rows {
            let about = r["about"].as_str().unwrap_or("");
            assert!(
                !about.trim().is_empty(),
                "{} has no description: {}",
                r["key"],
                r
            );
        }
    }

    /// `#267`: `{"value": null}` is "back to the default", which the page needs as a button and the
    /// CLI has as `config unset`. Leaving `value` out is a different thing and is refused, because
    /// a reset must never be the thing that happens when a field was forgotten.
    #[tokio::test]
    async fn a_null_value_puts_a_key_back_to_its_default_and_a_missing_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[agent]\nmax_iterations = 3\n").unwrap();
        let app = router(state_with(dir.path(), true, Some(path.clone())));
        let (jar, csrf) = sign_in(&app).await;

        let write = |body: &'static str| {
            let app = app.clone();
            let jar = jar.clone();
            let csrf = csrf.clone();
            async move {
                app.oneshot(
                    HttpRequest::post("/api/settings")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .header("x-eclipse-csrf", &csrf)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        // Set it to something that is not the default, so the reset has something to do.
        let r = write(r#"{"key":"agent.max_iterations","value":"42"}"#).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(std::fs::read_to_string(&path).unwrap().contains("42"));

        // Now unset it: the line is commented out, so the file reads what a default file reads.
        let r = write(r#"{"key":"agent.max_iterations","value":null}"#).await;
        assert_eq!(r.status(), StatusCode::OK);
        let said = body_text(r).await;
        let row: serde_json::Value = serde_json::from_str(&said).expect("json");
        // The catalogue reports the *effective* value, so a key the file no longer sets reads what
        // the resolver fills in — for a turn budget, the word `unlimited`. `is_default` is the
        // button's own claim: this key is back where it started.
        assert_eq!(row["is_default"], json!(true), "{row}");
        assert_eq!(row["value"], json!("\"unlimited\""), "{row}");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk
                .lines()
                .any(|l| l.trim_start().starts_with("max_iterations")),
            "the line is gone or commented: {on_disk}"
        );

        // A body with no `value` at all is not a reset.
        let r = write(r#"{"key":"agent.max_iterations"}"#).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    /// `#267`: a `Bool` is written as a TOML boolean. A page that sends `"true"` would pass the
    /// string through and be refused by `set_in_text` for being the wrong type — so the toggle has
    /// to send a value the parser reads as `true`, and this checks the file, not the answer.
    #[tokio::test]
    async fn a_boolean_is_written_as_a_boolean() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[agent]\nmax_iterations = 3\n").unwrap();
        let app = router(state_with(dir.path(), true, Some(path.clone())));
        let (jar, csrf) = sign_in(&app).await;
        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/settings")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", &jar)
                    .header("x-eclipse-csrf", &csrf)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"key":"agent.trace_content","value":"true"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            on_disk.contains("trace_content = true"),
            "a boolean, not a string: {on_disk}"
        );
    }

    /// `#268`: the editor's list, resolved by the loader. The paths come from the config and the
    /// discovery walk, so a request never names one — and a file that does not exist yet is
    /// reported with where it would be created rather than being invented.
    /// A dashboard whose three context files are all inside `dir`.
    ///
    /// The paths are absolute in `[user]`, on purpose: the dashboard reads `HOME` from the process,
    /// and a test cannot set that for everyone else in the binary. An absolute path wins over the
    /// memory directory (the documented rule), so these tests cannot reach a real `~/.eclipse` —
    /// which they did once, harmlessly, because what they found there was the starter file.
    fn context_fixture(dir: &std::path::Path) -> std::path::PathBuf {
        let workspace = dir.join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("AGENT.md"), "RULE: in the tree\n").unwrap();
        let memory = dir.join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::write(memory.join("USER.md"), "USER FACT: one line").unwrap();
        let path = dir.join(".eclipse/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                "[provider]\nmodel = \"m\"\n[tools]\nworkspace_root = \"{ws}\"\n\
                 [user]\nfile = \"{user}\"\nmemory_file = \"{mem}\"\n",
                ws = workspace.display(),
                user = memory.join("USER.md").display(),
                mem = memory.join("MEMORY.md").display(),
            ),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn the_context_list_resolves_three_files_from_the_config_not_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        let memory = dir.path().join("memory");
        let path = context_fixture(dir.path());

        let app = router(state_with(dir.path(), true, Some(path)));
        let (jar, _csrf) = sign_in(&app).await;
        let body = body_text(
            app.oneshot(
                HttpRequest::get("/api/context")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", &jar)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        let files = parsed["files"].as_array().expect("an array");
        assert_eq!(
            files
                .iter()
                .map(|f| f["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["agent", "user", "memory"]
        );
        let user = &files[1];
        assert_eq!(user["file"], json!("USER.md"));
        assert_eq!(user["exists"], json!(true));
        assert_eq!(user["chars"], json!(19));
        assert_eq!(user["text"], json!("USER FACT: one line"));
        assert_eq!(user["kind"], json!("prose"));
        assert!(
            user["path"].as_str().unwrap().ends_with("memory/USER.md"),
            "{user}"
        );
        // The nearest `AGENT.md` is the one in the workspace, and it exists.
        assert_eq!(files[0]["exists"], json!(true));
        assert!(
            files[0]["path"]
                .as_str()
                .unwrap()
                .ends_with("work/AGENT.md"),
            "{}",
            files[0]["path"]
        );
        // How many wider `AGENT.md` layers are also injected — a number, not a promise: the real
        // `$HOME` always contributes the global one. The counting itself is a core test.
        assert!(files[0]["others"].as_u64().is_some(), "{}", files[0]);
        // The memory file's own budget travels with it; the prose files have none.
        assert_eq!(files[2]["own_budget"], json!(3000));
        assert_eq!(user["own_budget"], serde_json::Value::Null);
        // A file that does not exist yet is still a row that says so, with where it would go.
        assert_eq!(files[2]["exists"], json!(false));
        assert!(
            files[2]["path"]
                .as_str()
                .unwrap()
                .ends_with("memory/MEMORY.md"),
            "{}",
            files[2]["path"]
        );
        // Nothing here is outside the fixture.
        for f in files {
            let shown = f["path"].as_str().unwrap();
            assert!(!shown.contains("/home/mmhorda/.eclipse"), "{shown}");
        }
        let _ = (&workspace, &memory);
    }

    /// `#268`: a name that is not one of the three — a path, a traversal, a typo — is a 400 before
    /// anything touches the disk. This is the whole reason the body carries an id and not a path.
    #[tokio::test]
    async fn a_context_write_may_not_name_a_path_and_lands_where_the_file_belongs() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory");
        let path = context_fixture(dir.path());

        let app = router(state_with(dir.path(), true, Some(path)));
        let (jar, csrf) = sign_in(&app).await;
        let write = |body: &'static str| {
            let app = app.clone();
            let jar = jar.clone();
            let csrf = csrf.clone();
            async move {
                app.oneshot(
                    HttpRequest::post("/api/context")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .header("x-eclipse-csrf", &csrf)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        for bad in [
            r#"{"name":"../../../etc/passwd","text":"x"}"#,
            r#"{"name":"/etc/passwd","text":"x"}"#,
            r#"{"name":"AGENT.md","text":"x"}"#,
            r#"{"name":"skill","text":"x"}"#,
        ] {
            let r = write(Box::leak(bad.to_string().into_boxed_str())).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
            let said = body_text(r).await;
            assert!(
                said.contains("agent"),
                "the refusal names the legal ones: {said}"
            );
        }
        assert!(!dir.path().join("etc/passwd").exists());

        // A legal name writes, and the answer is the file as it now stands.
        let r = write(r#"{"name":"user","text":"USER FACT: written from the page"}"#).await;
        assert_eq!(r.status(), StatusCode::OK);
        let said: serde_json::Value = serde_json::from_str(&body_text(r).await).expect("json");
        assert_eq!(said["file"]["name"], json!("user"));
        assert_eq!(
            said["file"]["text"],
            json!("USER FACT: written from the page")
        );
        assert_eq!(said["applies"], json!("the next run uses it"));
        assert_eq!(
            std::fs::read_to_string(memory.join("USER.md")).unwrap(),
            "USER FACT: written from the page"
        );

        // A memory save keeps the `§` layout the writer owns, and is visible to the memory type.
        let r = write(r#"{"name":"memory","text":"one\n§\ntwo"}"#).await;
        assert_eq!(r.status(), StatusCode::OK);
        let mem = eclipse_core::memory::Memory::new(memory.join("MEMORY.md"), 3000);
        assert_eq!(mem.read().unwrap(), vec!["one", "two"]);
    }

    /// A request may carry more than one `Cookie:` header. Both readers of it — `is_logged_in`
    /// (every header) and the origin guard (the first header only, before this) — have to agree
    /// about who is asking, or a signed-in browser is refused with a sentence about CSRF.
    #[tokio::test]
    async fn two_cookie_headers_are_read_the_same_way_by_the_guard_and_the_login_check() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));

        let r = app.clone().oneshot(login_req(TOKEN)).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let jar = r
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .expect("a session cookie")
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let page = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::get("/")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let csrf = csrf_of(&page);

        // Two headers: a harmless one first, this session's second. Origin null, so the guard has
        // to fall back on the CSRF token — which it can only check if it found the session.
        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/chat")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", "null")
                    .header("cookie", "theme=dark")
                    .header("cookie", &jar)
                    .header(CSRF_HEADER, &csrf)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "message": "hi" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(
            r.status(),
            StatusCode::FORBIDDEN,
            "the second Cookie header carries the session; the guard must see it"
        );
    }

    #[tokio::test]
    async fn signing_in_from_a_page_that_will_not_name_itself_is_refused_but_the_session_still_works(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));

        // `#849`: a sandboxed frame can post to `/login` with no cookie at all, so the one thing it
        // could do is spend the single global login throttle. It is refused before it is counted.
        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/login")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", "null")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("token={TOKEN}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "a frame cannot sign in");
        let said = body_text(r).await;
        assert!(said.contains("throttle"), "{said}");

        // A real tab signs in normally, and the page hands out this session's token.
        let r = app.clone().oneshot(login_req(TOKEN)).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "the ordinary sign-in");
        let cookie = r
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .expect("a session cookie")
            .to_string();
        let jar = cookie.split(';').next().unwrap().to_string();
        let page = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::get("/")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", &jar)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let csrf = csrf_of(&page);
        assert_eq!(csrf.len(), 64, "a real token, not an empty meta tag");

        // That token, not an Origin header, is what carries a later request from a pane that
        // reports `null`.
        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/chat")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", "null")
                    .header("cookie", &jar)
                    .header(CSRF_HEADER, &csrf)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "message": "hi" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(r.status(), StatusCode::FORBIDDEN, "the token opened it");

        // Another session's token — or none at all — is refused, so the token is bound to the
        // cookie rather than being a secret handed to any page that asks.
        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/chat")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", "null")
                    .header("cookie", &jar)
                    .header(CSRF_HEADER, TEST_CSRF)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "message": "hi" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::FORBIDDEN,
            "a foreign token is no token"
        );

        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/chat")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", "null")
                    .header("cookie", &jar)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "message": "hi" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let said = body_text(r).await;
        assert!(said.contains(CSRF_HEADER), "{said}");
    }

    #[tokio::test]
    async fn the_page_hands_the_token_to_every_request_it_makes() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let page = body_text(
            app.clone()
                .oneshot(get_req("/", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            page.contains(&format!("<meta name=\"csrf\" content=\"{TEST_CSRF}\">")),
            "the meta tag the script reads"
        );
        // Every POST in the page goes through the helper that adds the header: model, reasoning,
        // settings, the context files, approval, chat, cancel, steer, sign-out, the session writes
        // (rename, pin, delete), the bot writes (`#509`), the flare cancel (`#171`), the task
        // kill (`#713`), the answer to a question (`#714`), the panel row's stop (`#1166`) and the
        // take-back on a queued steer (`#1633`) — one helper, so another verb cannot be the one
        // request that forgot the token. The flare *reads* are `fetch` and do not count: a GET that
        // changes nothing needs no proof, and the count is of writes for exactly that reason.
        // `#1350` added the pane's two: an upload and a remove, which are the only writes the file
        // pane has and are behind their own key.
        assert_eq!(
            page.matches("await post(").count(),
            22,
            "model, reasoning, settings, context, approval, chat, cancel, steer, the steer \
             take-back, logout, the session writes, the bot writes, the flare cancel, the \
             question answer, the task kill, the panel row's stop, the three route writes (add, \
             edit, test), the pane's upload and remove, and the one write that acts on a \
             confirmation (`#1612`, `#1613`)"
        );
        assert!(page.contains("'X-Eclipse-CSRF': CSRF"), "{page:.0}");
        // The pane is its own script block, so it carries its own copy of the helper — and the same
        // header, spelled with its own token name.
        assert!(page.contains("'X-Eclipse-CSRF': csrf"), "{page:.0}");
        assert!(page.contains("id=\"logout\""), "sign-out is a fetch too");
    }

    /// `#268`: the window's second pane is the three context files — a textarea over the file, a
    /// meter against the budget it is judged by, and a save that names the file by id rather than by
    /// path. The names and the paths come from `GET /api/context`; the page spells none of them.
    #[test]
    fn the_context_pane_edits_the_files_by_id_and_shows_their_budget() {
        assert!(
            INDEX_HTML.contains("area.id = 'filetext'")
                && INDEX_HTML.contains("const area = document.createElement('textarea')"),
            "a textarea, because these are prose"
        );
        assert!(
            INDEX_HTML.contains("fetch('/api/context')"),
            "the list is the server's, not the page's"
        );
        assert!(
            INDEX_HTML.contains("post('/api/context', { name: row.name, text: area.value })"),
            "a save names an id and the text"
        );
        assert!(
            INDEX_HTML.contains("row.own_budget === null"),
            "MEMORY.md is measured against its own budget, not the per-file ceiling"
        );
        assert!(
            INDEX_HTML.contains("a save applies to the next run"),
            "what a save applies to is said once, in the same words the settings rows use"
        );
        assert!(
            INDEX_HTML.contains("entries are separated by a line holding"),
            "the `§` storage format is explained where it is edited"
        );
        // A file name may appear in a comment — the pane has to be explained somewhere — but never
        // as a value the page could send or show on its own, and never as a path.
        for literal in [
            "'USER.md'",
            "'MEMORY.md'",
            "\"USER.md\"",
            ".eclipse/memory",
            "\"agent\"",
            "\"memory\"",
        ] {
            assert!(
                !INDEX_HTML.contains(literal),
                "the page spells {literal}: the names come from `GET /api/context`"
            );
        }
        assert!(
            INDEX_HTML.contains("for (const f of ctxFiles)"),
            "the rail's file entries are built from the server's list"
        );
    }

    #[tokio::test]
    async fn the_sign_in_page_says_when_it_is_inside_a_frame() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), false));
        let framed = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::get("/login")
                        .header("host", "127.0.0.1:8787")
                        .header("sec-fetch-dest", "iframe")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(framed.contains("inside a frame"), "{framed}");
        let plain = body_text(
            app.oneshot(
                HttpRequest::get("/login")
                    .header("host", "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert!(!plain.contains("inside a frame"), "{plain}");
    }

    /// The token the served page carries in its `<meta name="csrf">`.
    fn csrf_of(page: &str) -> String {
        const AT: &str = "name=\"csrf\" content=\"";
        let start = page.find(AT).expect("the page carries a csrf token") + AT.len();
        page[start..].split('"').next().unwrap_or("").to_string()
    }

    // ---------------------------------------------------------------------------------------
    // `#810`: the workspace, read-only — three routes and the four ways out of the tree
    // ---------------------------------------------------------------------------------------

    /// A workspace on disk, a config that names it, and a dashboard that serves it.
    fn fs_state(dir: &std::path::Path, workspace: &std::path::Path) -> Shared {
        let cfg_dir = dir.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg = cfg_dir.join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "[tools]\nworkspace_root = {ws:?}\nshell_isolate_hide = [{secret:?}]\n",
                ws = workspace,
                secret = workspace.join("secret"),
            ),
        )
        .unwrap();
        state_with(dir, true, Some(cfg))
    }

    /// `#1350`: the pane's write routes answer only with the key on and the page's token attached.
    #[tokio::test]
    async fn the_file_pane_writes_only_behind_the_key_and_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let body = json!({"name": "up.txt", "value": "data:text/plain;base64,aGk="});
        let uri = "/api/fs/put?path=.";

        // The key is absent from this config, which reads as off — the default.
        let st = fs_state(dir.path(), &ws);
        let (status, _, raw) = post_raw(Arc::clone(&st), uri, body.clone(), Some(TEST_CSRF)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            String::from_utf8_lossy(&raw).contains("files_write"),
            "the refusal names the key: {}",
            String::from_utf8_lossy(&raw)
        );
        assert!(
            !ws.join("up.txt").exists(),
            "nothing was written with it off"
        );

        // With the key on, a request without the page's token is refused by the arrival guard.
        let cfg_dir = dir.path().join("cfg-on");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg = cfg_dir.join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "[tools]\nworkspace_root = {ws:?}\n[web]\nfiles_write = true\n",
                ws = ws
            ),
        )
        .unwrap();
        let st = state_with(dir.path(), true, Some(cfg));
        let (status, _, raw) = post_raw(Arc::clone(&st), uri, body.clone(), None).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{:?}",
            String::from_utf8_lossy(&raw)
        );
        assert!(!ws.join("up.txt").exists());

        // Both, and the file lands with the bytes the page sent.
        let (status, _, raw) = post_raw(Arc::clone(&st), uri, body, Some(TEST_CSRF)).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&raw));
        assert_eq!(std::fs::read_to_string(ws.join("up.txt")).unwrap(), "hi");
    }

    async fn post_raw(
        st: Shared,
        uri: &str,
        body: serde_json::Value,
        csrf: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = HttpRequest::post(uri)
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header("content-type", "application/json");
        if let Some(token) = csrf {
            req = req.header(CSRF_HEADER, token);
        }
        let r = router(st)
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = r.status();
        let headers = r.headers().clone();
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, bytes.to_vec())
    }

    async fn get_raw(st: Shared, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let r = router(st)
            .oneshot(get_req(uri, "127.0.0.1:8787"))
            .await
            .unwrap();
        let status = r.status();
        let headers = r.headers().clone();
        let body = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, body.to_vec())
    }

    #[tokio::test]
    async fn the_file_routes_list_a_workspace_and_refuse_every_escape() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(ws.join("secret")).unwrap();
        std::fs::write(ws.join("a.txt"), "alpha").unwrap();
        std::fs::write(ws.join("sub").join("b.txt"), "beta").unwrap();
        std::fs::write(ws.join(".env"), "TOKEN=secret").unwrap();
        std::fs::write(ws.join("secret").join("key.txt"), "nope").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", ws.join("out")).unwrap();
        let st = fs_state(dir.path(), &ws);

        let (status, _, body) = get_raw(Arc::clone(&st), "/api/fs/list?path=.").await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let listed = String::from_utf8_lossy(&body);
        assert!(
            listed.contains("a.txt") && listed.contains("sub"),
            "{listed}"
        );
        assert!(!listed.contains(".env"), "a secret is not listed: {listed}");
        assert!(
            !listed.contains("secret"),
            "a hidden path is not listed: {listed}"
        );

        // Four escapes, one per rule: above the root, outside it, through a symlink, and into the
        // hide list. Each is a sentence, never a 500.
        for uri in [
            "/api/fs/list?path=..",
            "/api/fs/list?path=%2Fetc",
            "/api/fs/list?path=out",
            "/api/fs/list?path=secret",
        ] {
            let (status, _, body) = get_raw(Arc::clone(&st), uri).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{uri}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        for uri in [
            "/api/fs/read-text?path=.env",
            "/api/fs/download?path=secret%2Fkey.txt",
        ] {
            let (status, _, _) = get_raw(Arc::clone(&st), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_binary_preview_says_binary_and_a_text_one_answers_text() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("notes.md"), "# hi\nthere").unwrap();
        std::fs::write(ws.join("blob.bin"), [0u8, 159, 146, 150]).unwrap();
        let st = fs_state(dir.path(), &ws);

        let (status, _, body) = get_raw(Arc::clone(&st), "/api/fs/read-text?path=notes.md").await;
        assert_eq!(status, StatusCode::OK);
        let seen = String::from_utf8_lossy(&body);
        assert!(
            seen.contains("\"binary\":false") && seen.contains("# hi"),
            "{seen}"
        );

        let (status, _, body) = get_raw(st, "/api/fs/read-text?path=blob.bin").await;
        assert_eq!(status, StatusCode::OK, "a binary is an answer, not a 500");
        let seen = String::from_utf8_lossy(&body);
        assert!(seen.contains("\"binary\":true"), "{seen}");
        assert!(!seen.contains("text"), "and it carries no mojibake: {seen}");
    }

    #[tokio::test]
    async fn a_file_over_the_preview_cap_is_refused_naming_its_size() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("big.txt"), vec![b'x'; 300 * 1024]).unwrap();
        let st = fs_state(dir.path(), &ws);

        let (status, _, body) = get_raw(st, "/api/fs/read-text?path=big.txt").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let seen = String::from_utf8_lossy(&body);
        assert!(
            seen.contains("307200") && seen.contains("at most"),
            "{seen}"
        );
    }

    #[tokio::test]
    async fn a_download_carries_the_bytes_and_a_name_a_browser_can_save() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // A supported name, not a 500: a space, a quote, two accents.
        std::fs::write(ws.join("résumé 2 \"final\".txt"), "here it is").unwrap();
        let st = fs_state(dir.path(), &ws);

        let (status, headers, body) = get_raw(
            Arc::clone(&st),
            "/api/fs/download?path=r%C3%A9sum%C3%A9%202%20%22final%22.txt",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(body, b"here it is", "the exact bytes on disk");
        let disp = headers
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(disp.starts_with("attachment;"), "{disp}");
        assert!(
            disp.contains("filename*=UTF-8''r%C3%A9sum%C3%A9%202%20%22final%22.txt"),
            "{disp}"
        );
        assert_eq!(
            headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            headers
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        // A name with a newline in it cannot split the response.
        std::fs::write(ws.join("a\nb.txt"), "x").unwrap();
        let (status, headers, _) = get_raw(st, "/api/fs/download?path=a%0Ab.txt").await;
        assert_eq!(status, StatusCode::OK);
        let disp = headers
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(!disp.contains('\n') && !disp.contains('\r'), "{disp:?}");
    }

    #[tokio::test]
    async fn the_file_routes_need_the_pages_own_session() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let st = fs_state(dir.path(), &ws);
        let r = router(st)
            .oneshot(
                HttpRequest::get("/api/fs/list?path=.")
                    .header("host", "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    fn get_req(uri: &str, host: &str) -> HttpRequest<Body> {
        HttpRequest::get(uri)
            .header("host", host)
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .body(Body::empty())
            .unwrap()
    }

    fn model_req(body: serde_json::Value) -> HttpRequest<Body> {
        HttpRequest::post("/api/model")
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// A provider endpoint on a real socket, answering `GET /models` with these names and, when
    /// a window is given, the `context_length` each one advertises. The picker is then tested
    /// against an HTTP reply rather than a canned list, which is the only way to see that the
    /// list really comes from the endpoint.
    async fn serve_models(names: &[(&str, Option<u64>)]) -> String {
        let rows: Vec<serde_json::Value> = names
            .iter()
            .map(|(n, window)| match window {
                Some(w) => json!({ "id": n, "context_length": w }),
                None => json!({ "id": n }),
            })
            .collect();
        let app = Router::new().route(
            "/v1/models",
            get(move || {
                let body = json!({ "data": rows });
                async move { Json(body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/v1")
    }

    /// A dashboard whose agent has a provider configuration, so `set_model` has something to
    /// check a name against. The store still lives in the temp dir; the endpoint is whatever
    /// `base_url` names and is never contacted by a switch.
    fn provider_state(dir: &std::path::Path, base_url: &str, model: &str) -> (Shared, Arc<Agent>) {
        let store = SessionStore::new(dir.join("sessions"));
        let cfg = eclipse_core::config::ProviderConfig {
            base_url: base_url.into(),
            model: model.into(),
            ..Default::default()
        };
        let agent = Arc::new(
            Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_provider_config(cfg),
        );
        (
            Arc::new(authed(Some(agent.clone()), store, model, None)),
            agent,
        )
    }

    fn chat_req(body: serde_json::Value) -> HttpRequest<Body> {
        HttpRequest::post("/api/chat")
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn steer_req(run_id: &str, message: serde_json::Value) -> HttpRequest<Body> {
        HttpRequest::post(format!("/api/runs/{run_id}/steer"))
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "message": message }).to_string()))
            .unwrap()
    }

    /// `#1633`: the press that takes one queued message back.
    fn unsteer_req(run_id: &str, message: serde_json::Value) -> HttpRequest<Body> {
        HttpRequest::post(format!("/api/runs/{run_id}/steer/remove"))
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "message": message }).to_string()))
            .unwrap()
    }

    async fn text(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn anon(method: &str, uri: &str) -> axum::http::request::Builder {
        HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:8787")
    }

    fn login_req(token: &str) -> HttpRequest<Body> {
        anon("POST", "/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "http://127.0.0.1:8787")
            .body(Body::from(format!("token={token}")))
            .unwrap()
    }

    /// The password form's POST (`#266`).
    fn pair_req(user: &str, password: &str) -> HttpRequest<Body> {
        anon("POST", "/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "http://127.0.0.1:8787")
            .body(Body::from(format!("username={user}&password={password}")))
            .unwrap()
    }

    /// A dashboard whose human door is a username and a password.
    /// A dashboard whose human door is a username and a password. The throttle is wide open so a
    /// test about *which* answers are refused is not measuring the throttle instead.
    fn state_with_password(dir: &std::path::Path, user: &str, password: &str) -> Arc<AppState> {
        state_with_password_throttled(
            dir,
            user,
            password,
            LoginThrottle::new(100, Duration::from_millis(1), Duration::from_millis(1)),
        )
    }

    fn state_with_password_throttled(
        dir: &std::path::Path,
        user: &str,
        password: &str,
        throttle: LoginThrottle,
    ) -> Arc<AppState> {
        let mut st = match Arc::try_unwrap(state_with_password_inner(dir, user, password)) {
            Ok(st) => st,
            Err(_) => panic!("a state built here is not shared yet"),
        };
        st.throttle = throttle;
        Arc::new(st)
    }

    fn state_with_password_inner(
        dir: &std::path::Path,
        user: &str,
        password: &str,
    ) -> Arc<AppState> {
        let hash = eclipse_core::auth::hash_password(password).unwrap();
        Arc::new(
            authed(None, SessionStore::new(dir.join("sessions")), "m", None).with_credentials(
                eclipse_core::auth::Credentials::Password {
                    user: user.into(),
                    hash: eclipse_core::auth::Stored::parse(&hash).unwrap(),
                },
            ),
        )
    }

    /// `#266`: the door a person actually walks through. A right pair signs in, and three kinds of
    /// wrong answer all get the same one — telling a wrong user from a wrong password apart would
    /// turn the form into a way to enumerate usernames.
    #[tokio::test]
    async fn a_username_and_password_sign_in_and_every_wrong_answer_is_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state_with_password(dir.path(), "max", "open sesame"));

        let r = app
            .clone()
            .oneshot(pair_req("max", "open sesame"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "the right pair");
        assert!(
            r.headers().get("set-cookie").is_some(),
            "and it hands out the session cookie"
        );

        for (user, password) in [
            ("max", "open sesam"),
            ("mor", "open sesame"),
            ("", "open sesame"),
            ("max", ""),
        ] {
            let r = app.clone().oneshot(pair_req(user, password)).await.unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{user}/{password}");
            let body = text(r).await;
            assert!(body.contains("Wrong user or password."), "{body}");
            assert!(
                !body.contains("Wrong token."),
                "the page does not offer the old wording in this mode: {body}"
            );
        }
    }

    /// `#266`'s last case: the wait is a delay, not a lockout. A wrong pair starts the clock, the
    /// next attempt is refused with the seconds remaining, and once those pass the right pair gets
    /// in — which is also what says the password comparison did not eat the session it had just
    /// created.
    #[tokio::test]
    async fn the_right_pair_gets_in_after_the_failed_attempt_wait() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state_with_password_throttled(
            dir.path(),
            "max",
            "open sesame",
            // Zero free attempts, so the first wrong pair starts the wait; two seconds, not
            // milliseconds, because a PBKDF2 comparison in a debug build is slow enough to outrun
            // a short one — a test that race would be flaky in the way it is meant to disprove.
            LoginThrottle::new(0, Duration::from_secs(2), Duration::from_secs(2)),
        ));

        let wrong = app.clone().oneshot(pair_req("max", "nope")).await.unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        // The attempt clock is running: the next one is refused before any comparison happens.
        let held = app
            .clone()
            .oneshot(pair_req("max", "open sesame"))
            .await
            .unwrap();
        assert_eq!(held.status(), StatusCode::TOO_MANY_REQUESTS);
        let wait: u64 = held
            .headers()
            .get("retry-after")
            .expect("the wait says how long")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(wait >= 1, "at least a second: {wait}");

        // Past the wait, the right pair signs in: the delay is a delay, not a lockout.
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        let r = app.oneshot(pair_req("max", "open sesame")).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
    }

    /// The migration case: an install whose `.env` has only `ECLIPSE_WEB_AUTH_TOKEN` keeps signing
    /// in with it, through the same form, until somebody runs `eclipse web passwd`.
    #[tokio::test]
    async fn a_token_only_install_still_signs_in_through_the_new_form() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let r = app.clone().oneshot(pair_req("", TOKEN)).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "the token still works");
        // And the page says which shape it is, so the username box is not on screen.
        let r = router(state(dir.path(), true))
            .oneshot(anon("GET", "/login").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let html = text(r).await;
        assert!(html.contains("class=\"token\""), "token mode: {html:.0}");
        assert!(html.contains("Enter the dashboard token from"), "{html:.0}");
        assert!(!html.contains("ECLIPSE_WEB_USER"), "no password advice yet");
    }

    /// The password mode's page: two fields a password manager can fill, and no hint of the token.
    #[tokio::test]
    async fn the_password_page_asks_for_a_user_and_a_password() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(state_with_password(dir.path(), "max", "open sesame"))
            .oneshot(anon("GET", "/login").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let html = text(r).await;
        assert!(
            html.contains("class=\"password\""),
            "password mode: {html:.0}"
        );
        assert!(html.contains("autocomplete=\"username\""), "{html:.0}");
        assert!(
            html.contains("autocomplete=\"current-password\""),
            "{html:.0}"
        );
        assert!(
            html.contains("ECLIPSE_WEB_USER"),
            "it names where the user comes from"
        );
        assert!(
            !html.contains("auth_token"),
            "the token is the machine credential; the page does not offer it as a human one"
        );
    }

    /// The point of `blocking` is *where* the work runs: on a worker it stalls every other request
    /// for as long as the disk takes, including the `/healthz` a supervisor polls.
    #[tokio::test]
    async fn blocking_runs_the_work_off_the_async_worker() {
        let here = std::thread::current().id();
        let there = blocking(move || std::thread::current().id()).await;
        assert!(there.is_some(), "the work finished");
        assert_ne!(
            there.unwrap(),
            here,
            "a blocking call must not run on the async worker"
        );
    }

    /// A panicking closure must not take the connection down with it: the endpoint answers 500.
    #[tokio::test]
    async fn blocking_turns_a_panic_into_nothing() {
        let died = blocking(|| -> usize { panic!("the disk went away") }).await;
        assert!(
            died.is_none(),
            "a panic comes back as None, not a dropped request"
        );
    }

    /// Two wrong tokens are a typo and a retry: they stay plain 401s.
    #[tokio::test]
    async fn a_couple_of_wrong_tokens_is_not_an_attack() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        for attempt in 1..=2 {
            let r = app
                .clone()
                .oneshot(login_req("not-the-token"))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "attempt {attempt}");
        }
    }

    /// The third one waits — and the wait is checked *before* the token is compared, so the right
    /// token during the lockout is refused too. That is the whole point: guessing stops being free.
    #[tokio::test]
    async fn a_run_of_wrong_tokens_is_answered_429_and_even_the_right_one_waits() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state_throttled(
            dir.path(),
            LoginThrottle::new(2, Duration::from_secs(1), Duration::from_secs(30)),
        ));
        for _ in 1..=2 {
            let r = app
                .clone()
                .oneshot(login_req("not-the-token"))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        }
        let r = app
            .clone()
            .oneshot(login_req("not-the-token"))
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::UNAUTHORIZED,
            "the 2 free ones, then the wait"
        );

        let r = app.clone().oneshot(login_req(TOKEN)).await.unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            r.headers().contains_key("retry-after"),
            "a 429 without Retry-After is a riddle"
        );
    }

    /// And it is a delay, not a lock: once it has passed, the right token signs in and clears it.
    #[tokio::test]
    async fn the_wait_ends_and_a_right_token_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state_throttled(
            dir.path(),
            LoginThrottle::new(1, Duration::from_millis(30), Duration::from_millis(60)),
        ));
        for _ in 1..=2 {
            let _ = app
                .clone()
                .oneshot(login_req("not-the-token"))
                .await
                .unwrap();
        }
        let r = app.clone().oneshot(login_req(TOKEN)).await.unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "still waiting");

        tokio::time::sleep(Duration::from_millis(70)).await;
        let r = app.clone().oneshot(login_req(TOKEN)).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "the wait is over");
        // Cleared: the counter does not creep back up after a good login.
        let r = app
            .clone()
            .oneshot(login_req("not-the-token"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "free attempts again");
    }

    #[tokio::test]
    async fn everything_but_healthz_and_login_needs_the_cookie() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        for (method, uri) in [
            ("GET", "/"),
            ("GET", "/api/sessions"),
            ("GET", "/api/sessions/s1"),
            ("GET", "/api/models"),
            ("GET", "/api/providers"),
            ("GET", "/api/routes"),
            ("POST", "/api/routes"),
            ("PUT", "/api/routes/r1"),
            ("DELETE", "/api/routes/r1"),
            ("PUT", "/api/routes/roles"),
            ("POST", "/api/routes/test"),
            ("GET", "/api/update"),
            ("POST", "/api/model"),
            ("POST", "/api/chat"),
            ("POST", "/api/approvals/deadbeef"),
            ("POST", "/api/runs/deadbeef/cancel"),
            ("GET", "/nonexistent"),
        ] {
            let r = app
                .clone()
                .oneshot(anon(method, uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        // A cookie value that was never issued is no better than none.
        let r = app
            .clone()
            .oneshot(
                anon("GET", "/api/sessions")
                    .header("cookie", format!("{SESSION_COOKIE}=forged"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        // The token itself is not a valid cookie value either.
        let r = app
            .clone()
            .oneshot(
                anon("GET", "/api/sessions")
                    .header("cookie", format!("{SESSION_COOKIE}={TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        for uri in ["/", "/api/sessions"] {
            let r = app
                .clone()
                .oneshot(get_req(uri, "127.0.0.1:8787"))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{uri} with cookie");
        }
        let r = app
            .clone()
            .oneshot(anon("GET", "/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    /// `#425`: `/healthz` is unauthenticated, and it used to answer the version, whether a provider
    /// is configured, when the model was last reachable and the names of failing cron jobs to
    /// anyone who could reach the port. A probe needs one word; the report is for the signed-in
    /// person who can already see the dashboard.
    #[tokio::test]
    async fn healthz_tells_an_anonymous_caller_only_that_it_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("cron.json"),
            r#"{"jobs": {"backup-everything": {"runs": 1, "last_outcome": "failed"}}}"#,
        )
        .unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Some(Arc::new(Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        )));
        let st = Arc::new(
            authed(agent, store, "test-<model>", None).with_cron_root(dir.path().to_path_buf()),
        );
        let app = router(st);

        let public: serde_json::Value = serde_json::from_str(
            &text(
                app.clone()
                    .oneshot(anon("GET", "/healthz").body(Body::empty()).unwrap())
                    .await
                    .unwrap(),
            )
            .await,
        )
        .unwrap();
        assert_eq!(public, json!({"status": "ok"}), "one word and nothing else");

        let signed_in: serde_json::Value = serde_json::from_str(
            &text(
                app.oneshot(get_req("/healthz", "127.0.0.1:8787"))
                    .await
                    .unwrap(),
            )
            .await,
        )
        .unwrap();
        assert_eq!(signed_in["status"], "ok");
        assert!(signed_in.get("version").is_some(), "{signed_in}");
        assert_eq!(
            signed_in["cron"]["failed_jobs"][0], "backup-everything",
            "the detail is still there for the person who is signed in"
        );
    }

    #[tokio::test]
    async fn unauthenticated_index_is_the_login_form_without_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.store
            .append("s1", &Message::user("secret preview"))
            .unwrap();
        let r = router(st)
            .oneshot(anon("GET", "/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let html = text(r).await;
        // `#266`: the form is a username and a password now. This state has no password hash, so
        // it is still the token door — but the field is named for what a person is typing, and the
        // page says which of the two shapes it is.
        assert!(html.contains("name=\"username\"") && html.contains("name=\"password\""));
        assert!(html.contains("method=\"post\"") && html.contains("class=\"token\""));
        assert!(!html.contains("secret preview") && !html.contains("test-&lt;model"));
        let r = router(state(dir.path(), true))
            .oneshot(anon("GET", "/login").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(text(r).await.contains("name=\"password\""));
    }

    #[tokio::test]
    async fn login_with_the_token_sets_a_strict_httponly_cookie_that_works() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let r = app.clone().oneshot(login_req(TOKEN)).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(r.headers()[header::LOCATION], "/");
        let set = r.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        assert!(set.starts_with(&format!("{SESSION_COOKIE}=")));
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"));
        assert!(set.contains("Path=/") && set.contains("Max-Age="));
        assert!(!set.contains(TOKEN), "the cookie must not carry the token");

        let cookie = set.split(';').next().unwrap();
        // The session's own token, read off the page the browser lands on: `/logout` is a write.
        let page = body_text(
            app.clone()
                .oneshot(
                    HttpRequest::get("/")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let csrf = csrf_of(&page);
        let r = app
            .clone()
            .oneshot(
                anon("GET", "/api/sessions")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // Logging out invalidates the id on the server, not just in the browser.
        let r = app
            .clone()
            .oneshot(
                anon("POST", "/logout")
                    .header("cookie", cookie)
                    .header(CSRF_HEADER, &csrf)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(r.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Max-Age=0"));
        let r = app
            .clone()
            .oneshot(
                anon("GET", "/api/sessions")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn wrong_or_empty_token_is_rejected_without_a_cookie() {
        let dir = tempfile::tempdir().unwrap();
        // Every variant here has to reach the comparison, so this test's throttle does not get in
        // the way: it is about the four shapes of a wrong token, not about the delay between them.
        let app = router(state_throttled(
            dir.path(),
            LoginThrottle::new(8, Duration::from_secs(1), Duration::from_secs(1)),
        ));
        for req in [
            login_req("nope"),
            login_req(""),
            login_req(&TOKEN[..TOKEN.len() - 1]),
            login_req(&format!("{TOKEN}x")),
        ] {
            let r = app.clone().oneshot(req).await.unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
            assert!(r.headers().get(header::SET_COOKIE).is_none());
        }
        let malformed = anon("POST", "/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("other=1"))
            .unwrap();
        let r = app.oneshot(malformed).await.unwrap();
        assert!(r.status().is_client_error());
        assert!(r.headers().get(header::SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn login_from_a_foreign_origin_is_forbidden() {
        let dir = tempfile::tempdir().unwrap();
        let req = anon("POST", "/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "https://evil.example.com")
            .body(Body::from(format!("token={TOKEN}")))
            .unwrap();
        let r = router(state(dir.path(), true)).oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(r.headers().get(header::SET_COOKIE).is_none());
    }

    /// The cookie's lifetime and the server's expiry are one number: if the cookie outlives
    /// the login, the browser keeps handing over a session the server has forgotten.
    #[tokio::test]
    async fn the_login_cookie_lives_as_long_as_the_configured_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let st = AppState::new(
            None,
            store,
            "m".into(),
            None,
            TOKEN.into(),
            Duration::from_secs(3600),
        );
        let req = login_req(TOKEN);
        let r = router(Arc::new(st)).oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let cookie = r
            .headers()
            .get(header::SET_COOKIE)
            .expect("a login sets a cookie")
            .to_str()
            .unwrap()
            .to_string();
        assert!(cookie.contains("Max-Age=3600"), "{cookie}");
        assert!(cookie.contains("HttpOnly"), "{cookie}");
    }

    #[test]
    fn login_ids_expire_and_are_capped() {
        let logins = Logins::new(Duration::from_secs(
            eclipse_core::config::DEFAULT_SESSION_TTL_HOURS * 60 * 60,
        ));
        let first = logins.create().unwrap().0;
        assert!(logins.is_valid(&first));
        for _ in 0..MAX_LOGINS + 5 {
            logins.create().unwrap();
        }
        assert!(logins.lock().len() <= MAX_LOGINS);
        logins.lock().insert(
            "old".into(),
            Session {
                expires: Instant::now() - Duration::from_secs(1),
                csrf: String::new(),
            },
        );
        assert!(!logins.is_valid("old"));
        assert!(!logins.is_valid(""));
    }

    #[tokio::test]
    async fn health_reports_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let resp = router(state(dir.path(), true))
            .oneshot(get_req("/healthz", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v["configured"], true);
    }

    /// `#1324`: the page is served by the gateway and said nothing about it. `/api/status` is the
    /// one answer — uptime, what systemd said about restarts, the endpoints this process serves and
    /// the lanes attached — and it is behind the cookie, because a lane's name and its last error
    /// describe what this machine is doing (`#425`).
    #[tokio::test]
    async fn the_page_can_read_what_the_gateway_is() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.life().set_url("http://127.0.0.1:8787/");
        st.life().set_restarts(Some(3));
        st.lanes().upsert(crate::status::LaneReport {
            lane: "telegram".into(),
            bots: vec!["telegram".into()],
            state: "backoff",
            last_poll_ms: Some(1_700_000_000_000),
            error: Some("getUpdates timed out".into()),
        });

        // Anonymous: the same one word `/healthz` answers. A lane's name is not a probe's business.
        let anon = router(st.clone())
            .oneshot(anon("GET", "/api/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&text(anon).await).unwrap();
        assert_eq!(body, json!({"status": "ok"}));

        let resp = router(st)
            .oneshot(get_req("/api/status", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
        assert_eq!(v["pid"], std::process::id());
        assert!(v["uptime_secs"].as_f64().is_some(), "{v}");
        assert_eq!(v["restarts"]["count"], 3);
        assert_eq!(v["restarts"]["from"], "systemd");
        assert_eq!(v["endpoints"][0]["kind"], "dashboard");
        assert_eq!(
            v["endpoints"][1]["url"],
            "http://127.0.0.1:8787/v1/chat/completions"
        );
        assert_eq!(v["lanes"][0]["lane"], "telegram");
        assert_eq!(v["lanes"][0]["state"], "backoff");
        assert_eq!(v["lanes"][0]["error"], "getUpdates timed out");
    }

    /// `#1324`: no unit to read is `null`, never `0` — "nobody could tell me" and "nothing has
    /// restarted" are different answers, and a dashboard that prints the second when the first is
    /// true is lying about a process it cannot see.
    #[tokio::test]
    async fn a_gateway_with_no_unit_says_it_does_not_know_its_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let resp = router(state(dir.path(), true))
            .oneshot(get_req("/api/status", "127.0.0.1:8787"))
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
        assert!(v["restarts"]["count"].is_null(), "{v}");
        assert_eq!(v["restarts"]["from"], "unknown");
    }

    #[tokio::test]
    async fn health_reports_the_cron_state_when_a_root_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        std::fs::create_dir_all(&root).unwrap();
        let jobs = root.join("cron.json");
        std::fs::write(
            &jobs,
            r#"{"jobs": {"brief": {"runs": 1, "last_started_ms": 1000, "last_finished_ms": 1100, "last_outcome": "failed"}}}"#,
        ).unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Some(Arc::new(Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        )));
        let st = Arc::new(
            authed(agent, store, "test-<model>", None).with_cron_root(dir.path().to_path_buf()),
        );
        let resp = router(st)
            .oneshot(get_req("/healthz", "127.0.0.1:8787"))
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
        assert_eq!(v["cron"]["failed_jobs"][0], "brief");
        assert_eq!(v["cron"]["last_tick_ms"], 1000);
    }

    #[tokio::test]
    async fn index_is_server_rendered_and_escaped() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.store.append("s1", &Message::user("<b>hi</b>")).unwrap();
        let html = text(
            router(st)
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(html.contains("test-&lt;model&gt;"));
        assert!(html.contains("data-id=\"s1\""));
        assert!(
            html.contains("class=\"name\" title=\"&lt;b&gt;hi&lt;/b&gt;\">&lt;b&gt;hi&lt;/b&gt;"),
            "the label is escaped text, not markup — once as the row and once as its title"
        );
        assert!(
            html.contains("data-updated=") && html.contains("class=\"session\""),
            "a row says when it last moved, which is what the page sections by"
        );
        assert!(!html.contains("{{"));
    }

    /// `#1486`: the turn says it was recalled for, before anything else happens in it.
    #[test]
    fn the_page_says_when_the_turn_opened_with_a_recall() {
        let page = include_str!("index.html");
        assert!(
            page.contains("case 'recall':"),
            "the status line has no case for the recall"
        );
        assert!(
            page.contains("'🧠 recalled ' + data.facts"),
            "the line does not say how many"
        );
        assert!(
            page.contains("data.facts === 1 ? ' memory' : ' memories'"),
            "one memory reads as one memory"
        );
    }

    /// `#1817`: the page's inline `<script>` is a **classic** script, where a duplicate `function`
    /// name in one scope is legal and the *later* declaration wins — silently, with no error and no
    /// console warning. `#1595` added a `paintLive()` for the rail's running mark beside `#344`'s
    /// `paintLive(d)` for the stats row, and from that commit the `stats` frame called the rail
    /// painter with a frame it ignored: the row kept the last stored turn's numbers, wearing the
    /// `… ago` suffix a live turn drops, until the page was reloaded.
    ///
    /// The rule here is blunter than JavaScript's, on purpose: no name is declared twice anywhere in
    /// the page. A nested function that shadowed an outer one would be refused too — which is the
    /// shape that should be written under another name anyway — and this needs no understanding of
    /// strings or comments to catch the case that happened.
    #[test]
    fn no_two_functions_in_the_page_share_a_name() {
        let page = include_str!("index.html");
        let names = page_functions(page);
        assert!(
            names.len() > 200,
            "the scan found {} functions in a nine-thousand-line page — it is not reading the script",
            names.len()
        );
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for name in &names {
            *counts.entry(name.as_str()).or_default() += 1;
        }
        let mut twice: Vec<&str> = counts
            .iter()
            .filter(|(_, seen)| **seen > 1)
            .map(|(name, _)| *name)
            .collect();
        twice.sort_unstable();
        assert!(
            twice.is_empty(),
            "declared more than once, and the later declaration wins without saying so: {twice:?}"
        );
    }

    /// Every `function name(` the page writes, in the order it writes them.
    fn page_functions(page: &str) -> Vec<String> {
        let keyword = "function";
        let mut out = Vec::new();
        let mut from = 0;
        while let Some(at) = page[from..].find(keyword).map(|n| n + from) {
            from = at + keyword.len();
            let before = page[..at].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$') {
                continue;
            }
            let mut rest = page[from..].trim_start();
            if let Some(generator) = rest.strip_prefix('*') {
                rest = generator.trim_start();
            }
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                .collect();
            // An anonymous `function (` is not a declaration of a name at all.
            if name.is_empty() {
                continue;
            }
            if rest[name.len()..].trim_start().starts_with('(') {
                out.push(name);
            }
        }
        out
    }

    /// `#1485`: the page draws the settled memory write on the status line, and it is the last word
    /// a turn leaves there — a run's `done` now frees the composer without clearing a line the bank
    /// wrote after it.
    #[test]
    fn the_page_says_what_the_memory_write_did() {
        let page = include_str!("index.html");
        assert!(
            page.contains("case 'retain':"),
            "the status line has no case for the write"
        );
        assert!(page.contains("'retaining…'"), "no start word");
        assert!(
            page.contains("'🧠 ' + data.items") && page.contains("' facts'"),
            "the count is the bank's, and it is spelled"
        );
        assert!(
            page.contains("'🧠 bank unreachable'"),
            "a write that did not land says so rather than nothing"
        );
        assert!(
            page.contains("if (!retainLine && !gatewayRestarting) status.textContent = '';"),
            "the end of the stream must not wipe a line that is newer than the run — and when the \
             gateway died mid-run that line is the one explaining the wait (`#1613`)"
        );
        assert!(
            page.contains("case 'done':"),
            "the composer is freed by `done`, not by the response closing — the write can keep it \
             open for half a minute"
        );
    }

    /// `#1691`: the display mode is a fetch of its own, and a blank session used to paint its first
    /// frames in `folded` before the configured `tool_display` / `reasoning_display` arrived. The
    /// send path owns the pane from its first row, so it waits for the mode first.
    #[test]
    fn a_live_turn_waits_for_the_display_mode() {
        let page = include_str!("index.html");
        assert!(
            page.contains("await displayReady;\n    disownRead();"),
            "`submit()` paints a turn before it knows how the page is configured"
        );
    }

    /// `#1690`: the server refuses to move a directory holding an entry the pane never draws — a
    /// `.env` and its variants, anything under a hidden root — until the client says the person was
    /// told. The page never sent `unseen`, so such a directory could not be removed at all.
    #[test]
    fn the_page_consents_to_the_entries_it_cannot_draw() {
        let page = include_str!("index.html");
        assert!(
            page.contains("body = { entries: rows, unseen: true };"),
            "a directory is removed with the consent the server asks for"
        );
        assert!(
            page.contains("may also hold entries this pane never draws"),
            "and the person is told about them in words before it goes"
        );
    }

    /// `#1688`: `[web] tool_display = hidden` builds a row and never appends it, so the transcript
    /// search in `callRow` found nothing and every result of a hidden call fell through to printing
    /// its raw output — the one thing the mode exists to keep off the page. The row is where the
    /// mark, the verdict and the diff still land, so it is kept by id rather than discarded.
    #[test]
    fn a_hidden_tool_row_is_still_found_by_its_result() {
        let page = include_str!("index.html");
        assert!(
            page.contains("const hiddenRows = new Map();"),
            "nothing remembers a row the page never appended"
        );
        assert!(
            page.contains("if (c.callId) hiddenRows.set(c.callId, el);"),
            "`addCall` must remember the row it built and did not append"
        );
        assert!(
            page.contains("const off = hiddenRows.get(id);"),
            "`callRow` must look outside the transcript"
        );
        assert!(
            page.contains(
                "if (toolMode !== 'hidden') add(data.is_error ? 'error' : 'tool', data.output);"
            ),
            "and a result with no row must not print the raw output that mode hides"
        );
    }

    /// `#1689`: a collapsed row (`×N`) keeps every `call_id` but one set of slots, so the second
    /// result overwrote the first — a failure followed by a success read as ✓, and an earlier
    /// write's diff was wiped by the next result.
    #[test]
    fn a_collapsed_tool_row_keeps_each_calls_outcome() {
        let page = include_str!("index.html");
        assert!(
            page.contains("function recordOutcome(el, id, state) {"),
            "the row has no per-id record of how each call went"
        );
        assert!(
            page.contains("> STATE_RANK[worst]) worst = s;"),
            "the one mark a collapsed row shows must be the worst of its calls"
        );
        assert!(
            page.contains("applyChange(row, data.change, data.call_id)")
                && page.contains("attachOutput(row, data.output, data.call_id)"),
            "each result's body belongs to its own call id"
        );
        assert!(
            page.contains("slots.find(n => n.dataset.call === id)"),
            "and the body slot is chosen by that id, not by whichever arrived first"
        );
    }

    /// `#1509`: `done` frees the composer while the response is still open — a retain rides its own
    /// task (`#1485`) — so a message sent in that window starts a second turn. The first stream's
    /// `finally` then cleared the *second* run's id and busy flag: Stop was painted dead, its status
    /// was wiped, and a third Send started a third concurrent turn instead of steering into the
    /// second. The reset belongs to the stream that still owns the pane.
    #[test]
    fn the_end_of_a_superseded_stream_does_not_reset_the_run_that_replaced_it() {
        let page = include_str!("index.html");
        assert!(
            page.contains("let streaming = null;"),
            "the page has no stream token, so a `finally` cannot tell whose turn it is ending"
        );
        assert!(
            page.contains("const mine = {};") && page.contains("streaming = mine;"),
            "the token is not taken before the request goes out"
        );
        assert!(
            page.contains("try { handle(event, JSON.parse(data), mine); }"),
            "an event does not carry the stream it arrived on"
        );
        assert!(
            page.contains("if (owner && owner !== streaming) return;"),
            "a late `retain`/`recall` from a superseded run still paints the status line"
        );
        assert!(
            page.contains("if (streaming !== mine) return;"),
            "the end of a stream resets whoever is in the composer now, not itself"
        );
    }

    /// `#1332`: the gateway's health is a dot beside the rail toggle and a card behind it, not a
    /// sentence over the composer. The sentence fought the readout for its row, could not wrap, and
    /// was ellipsised exactly where the interesting half lives — and it was grey on grey, so "polling
    /// 4 s ago" and "retrying, getUpdates timed out" read the same. The colour does the scanning now
    /// and every dot sits beside the word that says the same thing.
    #[tokio::test]
    async fn the_gateway_health_is_a_dot_and_a_card_not_a_line_over_the_composer() {
        let page = include_str!("index.html");
        assert!(
            !page.contains("id=\"gateway\""),
            "the status line over the composer is gone, not merely hidden"
        );
        assert!(
            page.contains("id=\"gwbtn\"") && page.contains("<span class=\"dot\""),
            "a button in the stats row carries the health"
        );
        assert!(
            page.contains("id=\"gwpanel\"") && page.contains("id=\"gwrows\""),
            "and the detail is a card it opens"
        );
        for (rule, why) in [
            (
                "#gwbtn.ok .dot { background:var(--ok); }",
                "green: attached",
            ),
            (
                "#gwbtn.warn .dot { background:var(--warn); }",
                "amber: retrying",
            ),
            ("#gwbtn.bad .dot { background:var(--bad); }", "red: failed"),
            ("#gwrows dd .ok { color:var(--ok); }", "the row says it too"),
        ] {
            assert!(page.contains(rule), "{why} — missing `{rule}`");
        }
        assert!(
            page.contains("function laneHealth("),
            "one place decides a lane's colour, so the dot and the row cannot disagree"
        );
        assert!(
            page.contains("fetch('/api/status')"),
            "the card reads the endpoint `#1324` added; this issue adds no new one"
        );
        assert!(
            page.contains("if (!gwpanel.hidden) gwRefresh();"),
            "a closed card does not refresh: one request per tab per tick for a number nobody reads"
        );
    }

    /// `#1336`: the card opens *upward* from the row it hangs from. That row is the last one above
    /// the composer, so a card dropped from its bottom edge landed on the composer and the window's
    /// bottom edge — and the rows past `Up` (restarts, the lanes, the foot) were exactly the ones
    /// cut off. It is the same direction `#238` gave the model menu, for the same reason, and a tall
    /// card scrolls rather than being clipped at the top instead.
    #[tokio::test]
    async fn the_gateway_card_opens_upward_from_the_row_it_hangs_from() {
        let page = include_str!("index.html");
        assert!(
            page.contains("#gwpanel { position:absolute; left:20px; bottom:calc(100% + 6px);"),
            "the card hangs from the row's top edge, so it opens upward"
        );
        assert!(
            !page.contains("#gwpanel { position:absolute; left:20px; top:calc(100% + 6px);"),
            "and nothing drops it downward from that row any more"
        );
        assert!(
            page.contains(
                "\n    max-width:min(420px, 90vw); max-height:min(60vh, 460px); overflow-y:auto;"
            ),
            "a box with many lanes scrolls inside the window instead of running off its top"
        );
        // Dismissal is not part of the placement: Escape, the ✕ and a click outside still close it.
        for needle in [
            "if (!gwpanel.hidden && !gwpanel.contains(e.target)) gwOpen(false);",
            "if (e.key === 'Escape' && !gwpanel.hidden) { gwOpen(false); gwbtn.focus(); }",
        ] {
            assert!(page.contains(needle), "dismiss still works: {needle}");
        }
    }

    /// `#1339`: the fold in the transcript is for a wall, not for ordinary typing. It fired at six
    /// lines **or 160 characters** — the composer chip's limit, a different question — so a one-line
    /// 196-character question was replaced by `1 lines · 196 chars — click to read` and the person's
    /// own words were hidden until they clicked. The rule is height now: ten lines, with the
    /// character count kept only as a backstop for a wall with no newlines in it, and the first line
    /// on the summary so the fold never hides everything.
    #[tokio::test]
    async fn an_ordinary_message_is_not_folded_and_a_wall_is_ten_lines_with_its_first_line_shown() {
        let page = include_str!("index.html");
        assert!(
            page.contains("const PASTE_FOLD_LINES = 10;"),
            "a wall is ten lines, not six"
        );
        assert!(
            page.contains("const PASTE_FOLD_CHARS = 8000;")
                && page.contains("if (lines === 1 || (lines <= PASTE_FOLD_LINES && chars <= PASTE_FOLD_CHARS)) {"),
            "one line never folds, and above that the fold is height with a character backstop"
        );
        assert!(
            !page.contains("chars <= PASTE_LIMIT"),
            "the composer's chip limit (`#220`) is not the transcript's fold rule"
        );
        assert!(
            page.contains("peek.className = 'peek';")
                && page.contains("peek.textContent = text.split('\\n')[0];"),
            "a folded turn still shows its first line, cut by CSS rather than hidden"
        );
        // The chip rule itself is untouched: it is a different surface and a different question.
        assert!(
            page.contains(
                "return pasteLines(text) === 1 && Array.from(text).length <= PASTE_LIMIT;"
            ),
            "one line and 160 characters still stays inline in the composer"
        );
    }

    /// `#1323`: a session row is one line, whatever its title costs. `.name` was
    /// `overflow-wrap:anywhere` with no ceiling, so a 120-character title drew three rows while its
    /// neighbours drew one — the rail became unscannable and the ⋮ drifted away from the name it
    /// belongs to. The tail is cut now, so the whole title has to ride in `title=`, in the markup
    /// the server prints **and** in the row the page builds: the first paint and the first refresh
    /// are the same list and must not disagree about where the rest of a name went.
    #[tokio::test]
    async fn a_session_name_is_one_line_and_its_whole_title_is_on_the_row() {
        let page = include_str!("index.html");
        assert!(
            page.contains(
                "#sessions .name { white-space:nowrap; overflow:hidden; text-overflow:ellipsis; }"
            ),
            "the rail's name is one line, and the rule that let it break anywhere is gone"
        );
        assert!(
            page.contains("name.title = label;"),
            "the row the page builds carries the whole title"
        );

        let long = "Add one durable fact to your memory bank: Eclipse on mmNUC keeps the gateway \
                    and the session store in one process";
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.store.append("s1", &Message::user(long)).unwrap();
        // A name a person typed, not the derived first line: `naming::derive` shortens what it
        // copies, and this test is about a title that *is* long.
        st.store.rename("s1", long).unwrap();
        let html = text(
            router(st)
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            html.contains(&format!("class=\"name\" title=\"{long}\">")),
            "the server's own row carries the whole title in the attribute"
        );
    }

    /// `#1350`: the pane's five kinds come from `eclipse_core::palette` and are handed to the page as
    /// custom properties, beside the accent and the token colours. A sixth entry would be a colour
    /// for "we do not know", so there is none: the unknown kind wears `--fg`.
    #[test]
    fn the_pane_kinds_are_a_column_of_the_table() {
        use eclipse_core::palette as p;
        let css = palette_css();
        for (name, c) in [
            ("dir", p::KIND_DIR),
            ("image", p::KIND_IMAGE),
            ("audio", p::KIND_AUDIO),
            ("video", p::KIND_VIDEO),
            ("code", p::KIND_CODE),
        ] {
            assert!(
                css.contains(&format!("--kind-{name}:rgb({}, {}, {})", c.0, c.1, c.2)),
                "--kind-{name} arrives from the table"
            );
        }
        assert!(
            !css.contains("--kind-other"),
            "a kind nobody classifies wears the body colour, not a colour of its own"
        );
    }

    /// `#1350`: a row says what kind of thing it is twice — in the colour and in a mark — because the
    /// colour is the one cue a greyscale screenshot and a colour-blind reader both lose. The marks
    /// are elements rather than `::before` content, so a test (and a screen reader's neighbour) can
    /// read them back.
    #[test]
    fn a_workspace_row_carries_its_kind_twice() {
        for kind in ["dir", "image", "audio", "video", "code"] {
            assert!(
                INDEX_HTML.contains(&format!(
                    "#filestree .k-{kind} .name {{ color:var(--kind-{kind}); }}"
                )),
                "{kind} names are coloured from the table's property"
            );
        }
        assert!(
            INDEX_HTML.contains("mark.className = 'mark';")
                && INDEX_HTML.contains("mark.setAttribute('aria-hidden', 'true');"),
            "the mark is a real element with the character in it, not a pseudo-element"
        );
        // The size and the date are not coloured: six colours in the right-hand column would stop it
        // reading as one column.
        assert!(INDEX_HTML.contains("#filestree .size, #filestree .when { color:var(--faint);"));
        assert!(
            !INDEX_HTML.contains(".k-other .name"),
            "an unclassified file keeps the body colour"
        );
    }

    /// `#1596`: a row fill is one token, everywhere. The file pane's rows paint what the rail's rows
    /// paint — `#sessions li.active`, the fill a person already has in their eye — and `--rule`, the
    /// page's hairline, never stands in for a surface. The assertion reads the sheet's own text
    /// rather than a constant, so both rules are compared to each other: putting `--rule` back on the
    /// file row, or picking a third token for the next list, fails here.
    #[test]
    fn a_file_row_fills_with_the_token_the_rail_fills_with() {
        // The declaration block of the one rule whose selector list carries `selector` as an item of
        // its own, so `…entry:hover` does not answer with `…entry:hover .verbs`, and a comment
        // between two rules is not read as part of the next one's selector list.
        fn declared(sheet: &str, selector: &str) -> String {
            let mut from = 0;
            while let Some(open) = sheet[from..].find('{').map(|i| i + from) {
                let close = sheet[open..].find('}').expect("a rule ends") + open;
                let after_rule = sheet[..open].rfind('}').map(|i| i + 1).unwrap_or(0);
                let after_comment = sheet[..open].rfind("*/").map(|i| i + 2).unwrap_or(0);
                let list = sheet[after_rule.max(after_comment)..open].trim();
                if list.split(',').any(|item| item.trim() == selector) {
                    return sheet[open + 1..close].to_string();
                }
                from = close + 1;
            }
            panic!("{selector} is not in the sheet");
        }
        // The token a rule paints, read back out of its declaration block.
        fn fill(selector: &str, body: &str) -> String {
            let at = body
                .find("background:var(")
                .unwrap_or_else(|| panic!("{selector} paints no token"));
            let rest = &body[at + "background:".len()..];
            rest[..rest.find(')').expect("a token closes") + 1].to_string()
        }

        let rail = declared(INDEX_HTML, "#sessions li.active");
        let entry = declared(INDEX_HTML, "#filestree button.entry:hover");
        assert_eq!(
            fill("#filestree button.entry:hover", &entry),
            fill("#sessions li.active", &rail),
            "the file row fills with the token the rail's active row fills with"
        );
        assert_eq!(
            fill("#filestree button.entry:hover", &entry),
            "var(--hover)",
            "and that token is the page's row fill, not the hairline"
        );
        // A row reached by keyboard gets the same fill, and its verbs come with it (`:focus-within`,
        // `:497`). One selector list, so the two halves cannot drift to different tokens.
        assert_eq!(
            fill(
                "#filestree button.entry:focus-visible",
                &declared(INDEX_HTML, "#filestree button.entry:focus-visible")
            ),
            "var(--hover)",
            "a focused row paints what a hovered row paints"
        );
        assert!(
            !entry.contains("--rule"),
            "the hairline is not a surface: the row fill is not --rule"
        );
        // The verbs live on that surface, so they carry no fill of their own; the colour change is
        // the cue, the way the rail's ⋮ marks its own hover.
        let verbs = declared(INDEX_HTML, "#filestree .verbs button:hover");
        assert!(
            !verbs.contains("--rule") && !verbs.contains("background:"),
            "a verb on the row's fill paints no second surface: {verbs:?}"
        );
    }

    /// `#1595`: "is this session running" is answered by the kernel, not by a timestamp — the route
    /// reports the sessions a live process holds an `flock` on, and a finished run's leftover lock
    /// file is not one of them. A `SIGKILL` needs nothing to notice it: the lock goes with the
    /// descriptor, which is why this route can be asked every three seconds.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_is_running_because_the_kernel_holds_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let wait = std::time::Duration::from_millis(0);
        let live = st.store.lock("live", wait).await.unwrap();
        // A run that has ended: the file is still there, the lock is not.
        drop(st.store.lock("finished", wait).await.unwrap());

        let body = text(
            router(st.clone())
                .oneshot(get_req("/api/live", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
        let rows = rows.as_array().expect("a list");
        assert_eq!(rows.len(), 1, "{body}");
        assert_eq!(rows[0]["id"], "live");
        assert!(
            rows[0]["holder"]
                .as_str()
                .unwrap_or_default()
                .starts_with("pid "),
            "the holder is what the run wrote into its lock: {body}"
        );

        drop(live);
        let body = text(
            router(st)
                .oneshot(get_req("/api/live", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body.trim(), "[]", "nothing is held once the holder is gone");
    }

    /// `#1595`: the open transcript grows by tail, and the tail is a bound the store answers — the
    /// page asks for the rows from the first one it has not drawn, and every row carries its number
    /// so it can ask again. Without the number the choice is a full replay every tick or no growth.
    #[tokio::test]
    async fn the_tail_starts_after_the_row_the_page_has() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        for line in ["one", "two", "three"] {
            st.store.append("s1", &Message::user(line)).unwrap();
        }
        let all = text(
            router(st.clone())
                .oneshot(get_req("/api/sessions/s1", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let all: serde_json::Value = serde_json::from_str(&all).unwrap();
        let all = all.as_array().expect("a list");
        assert_eq!(
            all.len(),
            3,
            "the whole transcript is still the whole transcript"
        );
        assert_eq!(
            all[2]["seq"], 2,
            "a row carries the number the page asks by"
        );

        // The first read of a session with nothing drawn yet: every row, row zero included.
        let fresh = text(
            router(st.clone())
                .oneshot(get_req("/api/sessions/s1?since=0", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let fresh: serde_json::Value = serde_json::from_str(&fresh).unwrap();
        assert_eq!(
            fresh.as_array().map(Vec::len),
            Some(3),
            "a pane that has drawn nothing asks from row zero: {fresh}"
        );

        let tail = text(
            router(st)
                .oneshot(get_req("/api/sessions/s1?since=2", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let tail: serde_json::Value = serde_json::from_str(&tail).unwrap();
        let tail = tail.as_array().expect("a list");
        assert_eq!(
            tail.len(),
            1,
            "only the rows the page has not drawn: {tail:?}"
        );
        assert_eq!(tail[0]["content"], "three");
        assert_eq!(tail[0]["seq"], 2);
    }

    /// `#1595`: a hidden tab asks for nothing. The check is `document.hidden` itself, at the top of
    /// the tick, before any read — not a promise made once at load — and one timer carries the list,
    /// the locks, the tail and `#723`'s panel, because two timers against related facts drift apart.
    #[test]
    fn a_hidden_tab_asks_for_nothing() {
        let body = function_body(INDEX_HTML, "liveTick").expect("the page has a tick");
        assert!(
            body.split('{')
                .nth(1)
                .unwrap_or_default()
                .trim_start()
                .starts_with("if (document.hidden) return;"),
            "the hidden check is the tick's first statement: {body:?}"
        );
        for poll in ["pollLive()", "pollList()", "pollTail()", "loadPanel("] {
            assert!(
                body.contains(poll),
                "the one tick asks {poll}: a second clock would answer a related fact on its own"
            );
        }
        assert_eq!(
            INDEX_HTML
                .matches("setInterval(liveTick, LIVE_TICK_MS)")
                .count(),
            1,
            "one interval, at 3000 ms"
        );
        assert!(
            !INDEX_HTML.contains("PANEL_TICK_MS"),
            "the panel's clock is this clock"
        );
    }

    /// `#1595`: a list that did not change is not repainted. `refreshSessions` rebuilds the sidebar
    /// through `replaceChildren`, so a blind 3 s rebuild would close an open row menu and jump the
    /// list — the signature is what keeps the clock from touching a list nobody moved. A write this
    /// page made still rebuilds, whatever the signature says.
    #[test]
    fn an_unchanged_list_repaints_nothing() {
        let body =
            function_body(INDEX_HTML, "refreshSessions").expect("the page refreshes the list");
        assert!(
            INDEX_HTML.contains("[s.id, s.updated_ms || 0, s.title || '', s.messages || 0]"),
            "the signature is the four facts a row draws"
        );
        let compare = body
            .lines()
            .find(|l| l.contains("sig === listSig"))
            .expect("the list is compared by its signature");
        assert!(
            compare.contains("force === false") && compare.contains("return false"),
            "an unchanged list returns before anything is rebuilt: {compare:?}"
        );
        let rebuilt = body
            .find("master = rows.map(sessionRow)")
            .expect("the rebuild is still there");
        assert!(
            body.find("sig === listSig").unwrap() < rebuilt,
            "and the comparison comes first"
        );
    }

    /// `#1595`: the tail appends only what the pane has not drawn. The bound is the store's own row
    /// number, and a call the pane already has is updated in place rather than drawn twice — which
    /// is what makes a resent call (its result landed after it) safe to ask for.
    #[test]
    fn the_tail_appends_only_what_the_pane_has_not_drawn() {
        let body = function_body(INDEX_HTML, "pollTail").expect("the page has a tail");
        assert!(
            body.contains("'?since=' + since"),
            "the read is bounded by the last row drawn: {body:?}"
        );
        assert!(
            body.contains("seq <= tailSeq"),
            "a row the pane already drew is not appended again"
        );
        assert!(
            body.contains("updateStored(m)"),
            "a call row the pane already drew is updated, never doubled"
        );
        assert!(
            body.contains("if (!sessionId || busy || tailId !== sessionId) return;"),
            "a session this page is running is painted by its own events, not by the tail"
        );
    }

    /// The palette is the table's, not the page's. `:root` is generated from `eclipse_core::palette`
    /// at render time, so a hex literal in `index.html` would be a second definition of the brand —
    /// which is exactly how the terminal and the dashboard ended up in two colours.
    #[tokio::test]
    async fn the_page_cannot_spell_a_colour_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        let accent = eclipse_core::palette::ACCENT;
        assert!(
            html.contains(&format!(
                "--accent:rgb({}, {}, {})",
                accent.0, accent.1, accent.2
            )),
            "the accent arrives as a custom property from the table"
        );
        assert!(
            !html.to_lowercase().contains("#5aa9ff"),
            "the blue the dashboard used to be is gone, not merely overridden"
        );
        let styles = html.split("</style>").next().unwrap_or_default();
        assert!(
            !styles.contains(":#") && !styles.contains(": #"),
            "no colour literal in the stylesheet: {:?}",
            styles
                .match_indices(":#")
                .map(|(i, _)| &styles[i..(i + 8).min(styles.len())])
                .collect::<Vec<_>>()
        );
    }

    /// `#647`: the page's three ways of drawing reasoning — folded (the default), every block
    /// open, and no block at all. The file is the default; the page reads the same catalogue the
    /// settings window writes and applies it in exactly one place (`addThinking`), so the live
    /// and the replay can never disagree about what a session shows.
    #[test]
    fn the_page_draws_what_the_file_says_about_reasoning() {
        assert!(
            INDEX_HTML.contains("web.reasoning_display"),
            "the page reads the key from the same catalogue `/api/settings` writes"
        );
        assert!(
            INDEX_HTML.contains("if (displayMode === 'hidden') return null;"),
            "hidden draws no block at all"
        );
        assert!(
            INDEX_HTML.contains("if (displayMode === 'full') el.open = true;"),
            "full draws every block open"
        );
        // Folded is the default and the only branch with no check — the same lines every build
        // drew before the key existed.
        assert!(
            INDEX_HTML.contains("let displayMode = 'folded';"),
            "folded is the default"
        );
    }

    /// `#1626`: the page's three ways of drawing a *call*, the same words as the reasoning switch
    /// and the same promise — `hidden` draws no card and stores every call anyway, so the session
    /// is where to read it back. `folded` stays the default, which is what the page drew before
    /// the key existed.
    #[test]
    fn the_page_draws_what_the_file_says_about_tool_calls() {
        assert!(
            INDEX_HTML.contains("web.tool_display"),
            "the page reads the key from the same catalogue `/api/settings` writes"
        );
        assert!(
            INDEX_HTML.contains("let toolMode = 'folded';"),
            "folded is the default"
        );
        assert!(
            INDEX_HTML.contains("const hidden = toolMode === 'hidden';"),
            "hidden is decided once, where the card is built"
        );
        // `#1688`: the card is still built and still never appended — the guarantee this test has
        // always named — and it is kept by id so its result has somewhere to land.
        assert!(
            INDEX_HTML.contains(
                "if (hidden) {\n      // `#1688`: remembered by id, because nothing on the page names \
                 this row any more.\n      if (c.callId) hiddenRows.set(c.callId, el);\n      return el;\n    }"
            ),
            "a hidden card is built and never appended: the verdict still has somewhere to land"
        );
        assert!(
            INDEX_HTML.contains("if (toolMode === 'full') el.open = true;"),
            "full draws the card with its arguments, which are its body"
        );
        // `#166` is not weakened by the new word: a hidden card is not a card that leaks the
        // payload into the line that replaces it.
        assert!(
            INDEX_HTML.contains("if (toolMode === 'hidden') break;"),
            "the composing line goes with the card it would become"
        );
    }

    /// #916: the copy button owns its block. The handler used to read the message's shared
    /// streaming state (`st.pre`), which `fence_end` nulls — so a finished fence copied the
    /// empty string and still said "copied", and two fences in one message copied the last
    /// block from both buttons. The page captures the `pre` it created, falls back when
    /// `navigator.clipboard` is absent (an `http://` origin has none), and claims "copied"
    /// only once the write landed.
    #[test]
    fn the_copy_button_copies_its_own_block_and_claims_success_only_after_the_write() {
        assert!(
            !INDEX_HTML.contains("writeText(st.pre"),
            "the handler must not read the shared streaming state: a finished fence nulls it"
        );
        assert!(
            INDEX_HTML.contains("writeText(text)"),
            "the handler copies the text its own block holds"
        );
        assert!(
            INDEX_HTML.contains("execCommand"),
            "an origin without navigator.clipboard still copies, via the fallback"
        );
        assert!(
            INDEX_HTML.contains("ok ? 'copied' : 'no clipboard'"),
            "the label tells the truth about whether the write landed"
        );
    }

    /// `#339`: the transcript pane decides where the pane is, in one place.
    ///
    /// The bug was nine call sites each ending in the same scroll to the bottom, so every streamed
    /// token dragged the reader back — reading anything older than the newest word was impossible.
    /// One rule now, and this is what keeps it one: a tenth site would pass every behavioural test
    /// (they all go through `follow`) while quietly restoring the drag for its own event.
    #[test]
    fn only_the_pane_decides_where_the_pane_is() {
        let assignments: Vec<&str> = INDEX_HTML
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains("log.scrollTop ="))
            .collect();
        assert_eq!(
            assignments.len(),
            1,
            "the pane is scrolled from `pin()` and nowhere else, found: {assignments:?}"
        );
        // …and `pin()` is the one that holds it.
        let pin = INDEX_HTML
            .split("function pin()")
            .nth(1)
            .expect("the page has a `pin()`");
        let body = pin.split("\n  }").next().unwrap_or_default();
        assert!(
            body.contains("log.scrollTop = log.scrollHeight"),
            "the single assignment lives in `pin()`: {body:?}"
        );
        // The reader's own intent is read from the pane, not inferred.
        assert!(
            INDEX_HTML.contains("log.addEventListener('scroll'"),
            "the page learns where the reader is by listening to the pane"
        );
    }

    /// `#339`: the button that gets a reader back down exists, starts hidden, and is not a tenth
    /// place that scrolls.
    #[test]
    fn the_way_back_down_is_a_button_on_the_stats_row() {
        assert!(
            INDEX_HTML.contains(r#"<button id="jump" type="button" hidden"#),
            "the control starts hidden and says what it is"
        );
        let css = INDEX_HTML
            .split("#statsrow #yolo[hidden] { display:none; }")
            .nth(1)
            .expect("the stats row's rules come before the button's");
        assert!(
            css.contains("#jump { position:absolute") && css.contains("bottom:calc(100% + 8px)"),
            "it floats over the transcript's corner, the way the model menu does"
        );
        assert!(
            INDEX_HTML.contains("jump.addEventListener('click'"),
            "and clicking it is wired"
        );
    }

    /// `#269` / `#265`: every `var(--x)` either page asks for is a `--x` the generated `:root`
    /// emits.
    ///
    /// A property that nobody emitted is not a visible error. The declaration is invalid at
    /// computed-value time, so the property **inherits** — the version label renders at the
    /// accent's full strength and a disabled row looks enabled. `--faint` was asked for four times
    /// in `index.html` and emitted zero times for exactly that reason, and a test that only checks
    /// "the accent arrived" cannot see it. Both pages are scanned: the page nobody reads is the one
    /// that drifts, and it did.
    #[test]
    fn every_token_a_page_asks_for_is_one_the_palette_emits() {
        let css = palette_css();
        // What the block actually declares: `--name:` pairs, read back out of the CSS it emitted
        // rather than out of the table, so a formatter mistake in `palette_css` is caught too.
        let emitted: Vec<&str> = css
            .match_indices("--")
            .filter_map(|(i, _)| {
                let rest = &css[i + 2..];
                let end = rest.find(':')?;
                let name = &rest[..end];
                if name.chars().next()?.is_ascii_alphanumeric() {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        assert!(
            emitted.len() >= 14,
            "the palette block reads back as {emitted:?}"
        );

        for (name, page) in [("index.html", INDEX_HTML), ("login.html", LOGIN_HTML)] {
            let mut asked = std::collections::BTreeSet::new();
            for (i, _) in page.match_indices("var(--") {
                // `var(--fg)`, `var(--fg, red)` and `var(--fg,var(--bg))` all ask for `--fg`: stop
                // at the first character a custom-property name cannot contain.
                let rest = &page[i + "var(--".len()..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                    .unwrap_or(rest.len());
                asked.insert(&rest[..end]);
            }
            assert!(
                asked.len() >= 6,
                "{name} asks for {asked:?} — the scan found almost nothing to check"
            );
            for token in asked {
                assert!(
                    emitted.contains(&token),
                    "{name} uses var(--{token}) and the palette emits no --{token}: \
                     the declaration would be dropped and the property would inherit"
                );
            }
        }
    }

    /// `#582`: a pane that takes the column hides the stats *row*, not the badges inside it.
    ///
    /// `#statsrow` also holds `#yolo`, `#judge`, `#jump`, `#effort`, `#model` and `#models`, so
    /// hiding `#stats` alone left the model picker and every badge sitting at the foot of the
    /// Cron, MCP, Problems, Bots and Flares panes — and `#jump` scrolled a log that was not there.
    #[test]
    fn every_pane_that_takes_the_column_hides_the_stats_row() {
        for pane in ["cron", "mcp", "problems", "bots", "flares"] {
            let head = format!("main.{pane} #log,");
            let at = INDEX_HTML
                .find(&head)
                .unwrap_or_else(|| panic!("no hide rule for main.{pane}"));
            let rest = &INDEX_HTML[at..];
            let rule = &rest[..rest.find('}').expect("the rule has a body")];
            assert!(
                rule.contains(&format!("main.{pane} #statsrow,")),
                "main.{pane} hides {rule:?} — #statsrow is the row; #stats is one badge in it"
            );
            assert!(
                !rule.contains(&format!("main.{pane} #stats,")),
                "main.{pane} still names #stats, so the picker behind it stays on screen"
            );
        }
    }

    /// `#265`: the sign-in page is this brand, not a second one.
    ///
    /// It carried a hand-copied `:root` — `--accent:#5aa2ff`, the old blue, one character from the
    /// `#5aa9ff` the dashboard's own scan test bans — so the only screen a person sees *before*
    /// they trust the dashboard was drawn in another product's colours.
    #[test]
    fn the_sign_in_page_is_the_same_brand() {
        use eclipse_core::palette as p;
        let page = login_html("token", "", "").0;

        assert!(
            page.contains(&format!(
                "--accent:rgb({}, {}, {})",
                p::ACCENT.0,
                p::ACCENT.1,
                p::ACCENT.2
            )),
            "the accent arrives from the table, on this page too"
        );
        // The two colours this page is allowed to add to the block: the error and the ink on the
        // button's accent fill. Both are the table's.
        assert!(page.contains(&format!(
            "--bad:rgb({}, {}, {})",
            p::BAD.0,
            p::BAD.1,
            p::BAD.2
        )));
        assert!(page.contains(&format!(
            "--ink:rgb({}, {}, {})",
            p::INK.0,
            p::INK.1,
            p::INK.2
        )));

        // The header the dashboard draws: the served mark, the word, the version.
        assert!(page.contains("src=\"/logo.svg\""), "the mark is on it");
        assert!(page.contains("class=\"version\""), "and the version");
        assert!(
            page.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))),
            "the version is this build's"
        );

        // Nothing it spells itself. The colours are the block above it or they are nothing.
        let styles = page.split("</style>").next().unwrap_or_default();
        assert!(
            !styles.contains(":#") && !styles.contains(": #"),
            "no colour literal in the sign-in sheet: {:?}",
            styles
                .match_indices(":#")
                .map(|(i, _)| &styles[i..(i + 8).min(styles.len())])
                .collect::<Vec<_>>()
        );
        for gone in ["#5aa2ff", "#5aa9ff"] {
            assert!(
                !page.to_lowercase().contains(gone),
                "{gone} is the blue this page used to be, and is not this brand"
            );
        }
        assert!(
            !page.contains("{{"),
            "a placeholder was left unfilled, and would render literally"
        );
    }

    // ---- `#813`: the terminal socket ----------------------------------------------------------

    /// The socket's client end, in `tokio-tungstenite`'s types: the crate axum's `ws` feature is
    /// built on, so the test's client and the server cannot disagree about the protocol.
    type WsClient = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Give the tests a shell that asks its terminal nothing.
    ///
    /// `$SHELL` on a developer's box is fish here, and fish blocks for ten seconds waiting for a
    /// reply to a Primary Device Attribute query that only a real emulator answers — a test client
    /// is not one, so every shell test would sit on a shell that had not started. `/bin/sh` is the
    /// branch CI already gets, because a service has no `$SHELL` at all, and it is the one this
    /// suite has to work on wherever it runs. `Once` because the write must happen-before every
    /// read: one thread sets it, before any server task that spawns a shell exists.
    fn plain_shell() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| std::env::set_var("SHELL", "/bin/sh"));
    }

    /// A state whose terminal is on, rooted in `dir` — so a shell the tests start lands there.
    fn terminal_state(dir: &std::path::Path) -> Shared {
        match Arc::try_unwrap(state(dir, true)) {
            Ok(mut st) => {
                st.terminal = TerminalSlot::new(true, dir.to_path_buf());
                Arc::new(st)
            }
            Err(_) => panic!("a state built here is not shared yet"),
        }
    }

    /// Serve a dashboard on a real socket, which is the only way to drive a websocket, and say
    /// where. The task is detached: the test's runtime ends it.
    async fn serve(st: Shared) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router(st)).await;
        });
        addr
    }

    /// Connect the way the page does. `None` for the cookie or the origin is what a browser cannot
    /// do, and is how the two gates are proved.
    async fn terminal_client(
        addr: std::net::SocketAddr,
        cookie: Option<&str>,
        origin: Option<&str>,
    ) -> std::result::Result<WsClient, String> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        // `tungstenite::Error` is 136 bytes; a test reads its sentence and nothing else.
        let mut req = format!("ws://{addr}{}", crate::terminal::PATH)
            .into_client_request()
            .map_err(|e| e.to_string())?;
        if let Some(cookie) = cookie {
            req.headers_mut().insert(
                "cookie",
                format!("{SESSION_COOKIE}={cookie}").parse().unwrap(),
            );
        }
        if let Some(origin) = origin {
            req.headers_mut().insert("origin", origin.parse().unwrap());
        }
        let (ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ws)
    }

    /// The code and the sentence a refusal arrived with.
    async fn close_of(ws: &mut WsClient) -> (u16, String) {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
                Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Close(Some(frame))))) => {
                    return (u16::from(frame.code), frame.reason.to_string());
                }
                Ok(Some(Ok(_))) => continue,
                other => panic!("no close frame: {other:?}"),
            }
        }
    }

    /// Type a line into the shell, newline and all.
    async fn send_text(ws: &mut WsClient, text: &str) {
        use futures_util::SinkExt as _;
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            text.to_string(),
        ))
        .await
        .expect("the socket takes a keystroke");
    }

    /// Read the pty's output until `needle` appears, or fail saying what did arrive.
    async fn read_frame_until(ws: &mut WsClient, needle: &str) {
        let mut seen = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
                Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(bytes)))) => {
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                    if seen.contains(needle) {
                        return;
                    }
                }
                Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text)))) => {
                    seen.push_str(&text);
                    if seen.contains(needle) {
                        return;
                    }
                }
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => panic!("the socket failed while waiting for {needle:?}: {e}"),
                Ok(None) => panic!("the socket closed while waiting for {needle:?}; saw {seen:?}"),
                Err(_) => continue,
            }
        }
        panic!("never saw {needle:?} on the socket; saw {seen:?}");
    }

    /// Wait for the slot to report a shell — the spawn is asynchronous with the handshake.
    async fn wait_for_pid(st: &Shared) -> u32 {
        for _ in 0..200 {
            if let Some(pid) = st.terminal.pid() {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no shell appeared in the slot");
    }

    /// `#813` gate 1: a browser with no session gets a sentence, not a shell.
    #[tokio::test]
    async fn the_terminal_socket_refuses_a_browser_with_no_session() {
        let dir = tempfile::tempdir().unwrap();
        let st = terminal_state(dir.path());
        let addr = serve(Arc::clone(&st)).await;
        let mut ws = terminal_client(addr, None, Some(&format!("http://{addr}")))
            .await
            .expect("the upgrade is accepted; the refusal is a websocket close");
        let (code, why) = close_of(&mut ws).await;
        assert_eq!(code, 4401, "{why}");
        assert!(
            why.contains("sign-in"),
            "the pane can say what to do: {why}"
        );
        assert!(
            !st.terminal.claimed(),
            "no shell for a browser with no session"
        );
    }

    /// `#813` gate 2: another site's page cannot open this terminal.
    #[tokio::test]
    async fn the_terminal_socket_refuses_a_foreign_origin() {
        let dir = tempfile::tempdir().unwrap();
        let st = terminal_state(dir.path());
        let addr = serve(Arc::clone(&st)).await;
        let mut ws = terminal_client(addr, Some(LOGIN_ID), Some("http://elsewhere.example"))
            .await
            .expect("the upgrade is accepted");
        let (code, why) = close_of(&mut ws).await;
        assert_eq!(code, 4403, "{why}");
        assert!(why.contains("origin"), "{why}");
        assert!(!st.terminal.claimed(), "a refused origin spawns nothing");
        assert_eq!(st.terminal.pid(), None);
    }

    /// `#813` gate 3: off is off. The sentence names the key, because that is what the reader has
    /// to change.
    #[tokio::test]
    async fn the_terminal_socket_is_off_unless_the_config_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let addr = serve(Arc::clone(&st)).await;
        let mut ws = terminal_client(addr, Some(LOGIN_ID), Some(&format!("http://{addr}")))
            .await
            .expect("the upgrade is accepted");
        let (code, why) = close_of(&mut ws).await;
        assert_eq!(code, 4404, "{why}");
        assert!(
            why.contains("web.terminal"),
            "the sentence names the key to set: {why}"
        );
    }

    /// `#813` gate 4, and the whole point: a command typed into the socket runs in the workspace and
    /// its output comes back.
    ///
    /// The marker is `printf '813-%s\n' hi`, not `echo 813-hi`, because the pty echoes what was
    /// typed: a test that looked for its own sentence would pass with no shell behind it at all. The
    /// typed line reads `813-%s`; only the shell's answer reads `813-hi`.
    #[tokio::test]
    async fn the_terminal_runs_a_command_in_the_workspace() {
        plain_shell();
        let dir = tempfile::tempdir().unwrap();
        let st = terminal_state(dir.path());
        let addr = serve(Arc::clone(&st)).await;
        let mut ws = terminal_client(addr, Some(LOGIN_ID), Some(&format!("http://{addr}")))
            .await
            .expect("a same-origin browser with a session is let in");

        let workspace = dir.path().to_string_lossy().into_owned();
        send_text(&mut ws, "pwd\r\n").await;
        read_frame_until(&mut ws, &workspace).await;

        send_text(&mut ws, "printf '813-%s\\n' hi\r\n").await;
        read_frame_until(&mut ws, "813-hi").await;
    }

    /// `#813`: the pane's size reaches the pty, so `stty size` is the truth and nothing draws to
    /// 80 columns in a 100-column drawer.
    #[tokio::test]
    async fn a_resize_reaches_the_pty() {
        plain_shell();
        let dir = tempfile::tempdir().unwrap();
        let st = terminal_state(dir.path());
        let addr = serve(Arc::clone(&st)).await;
        let mut ws = terminal_client(addr, Some(LOGIN_ID), Some(&format!("http://{addr}")))
            .await
            .expect("let in");
        send_text(&mut ws, r#"{"resize":[100,30]}"#).await;
        send_text(&mut ws, "stty size\r\n").await;
        read_frame_until(&mut ws, "30 100").await;
    }

    /// `#813`: one shell. A second tab is refused rather than typing into the first one's pty, where
    /// two prompts interleaved would look like one shell gone mad.
    #[tokio::test]
    async fn a_second_tab_is_refused_rather_than_sharing_the_shell() {
        plain_shell();
        let dir = tempfile::tempdir().unwrap();
        let st = terminal_state(dir.path());
        let addr = serve(Arc::clone(&st)).await;
        let origin = format!("http://{addr}");

        let first = terminal_client(addr, Some(LOGIN_ID), Some(&origin))
            .await
            .expect("the first tab is let in");
        wait_for_pid(&st).await;

        let mut second = terminal_client(addr, Some(LOGIN_ID), Some(&origin))
            .await
            .expect("the second tab reaches the gate");
        let (code, why) = close_of(&mut second).await;
        assert_eq!(code, 4409, "{why}");
        assert!(why.contains("another tab"), "{why}");

        drop(first);
        // And the refusal did not disturb the shell that was already running.
        assert!(st.terminal.claimed(), "the first tab still holds it");
    }

    /// `#813`: a closed tab leaves no shell behind. The claim is given back and the process is
    /// gone — reaped, so `kill(pid, 0)` is `ESRCH` rather than a zombie that still answers.
    #[tokio::test]
    async fn closing_the_socket_kills_the_shell() {
        plain_shell();
        let dir = tempfile::tempdir().unwrap();
        let st = terminal_state(dir.path());
        let addr = serve(Arc::clone(&st)).await;
        let ws = terminal_client(addr, Some(LOGIN_ID), Some(&format!("http://{addr}")))
            .await
            .expect("let in");
        let pid = wait_for_pid(&st).await;
        assert_eq!(
            unsafe { libc::kill(pid as i32, 0) },
            0,
            "the shell is running"
        );

        drop(ws);

        for _ in 0..100 {
            if unsafe { libc::kill(pid as i32, 0) } != 0 {
                assert!(!st.terminal.claimed(), "the slot was given back too");
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the shell outlived its socket");
    }

    /// `#813`: the slot reports what the config said, and off is the default.
    ///
    /// The point of the flag is that a pane nobody can see is not merely hidden: with it off the
    /// header draws no button and the socket answers `4404`, so there is no shell to reach at all.
    #[tokio::test]
    async fn the_terminal_slot_reports_off_when_the_config_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let build = |cfg: &eclipse_core::config::Config| {
            let store = SessionStore::new(dir.path().join("sessions"));
            AppState::new(
                None,
                store,
                "m".into(),
                None,
                "token".into(),
                Duration::from_secs(60),
            )
            .with_terminal(cfg, &eclipse_core::config::process_env)
        };

        let cfg = eclipse_core::config::Config::default();
        assert!(!cfg.web.terminal, "the shipped default is off");
        let st = build(&cfg);
        assert!(!st.terminal.enabled, "and the slot says so");
        assert!(
            !st.terminal.claimed(),
            "nothing was spawned for a pane that is off"
        );
        assert_eq!(st.terminal.pid(), None);

        let mut asked = eclipse_core::config::Config::default();
        asked.web.terminal = true;
        asked.tools.workspace_root = Some(dir.path().to_path_buf());
        let st = build(&asked);
        assert!(st.terminal.enabled, "the file asked for it");
        assert_eq!(
            st.terminal.cwd(),
            dir.path(),
            "in the workspace the agent uses"
        );
        assert!(!st.terminal.claimed(), "enabled is not running");
    }

    /// `#813`: the terminal's renderer is served, and served without a login.
    ///
    /// The page asks for these three with `defer`, which can beat any cookie the browser keeps;
    /// a 401 there is a terminal that never opens and says nothing. Nothing in them is a secret —
    /// they are `@xterm/xterm` 6.0.0 and `@xterm/addon-fit` 0.11.0 exactly as published.
    #[tokio::test]
    async fn the_terminal_assets_are_served_without_a_login() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));

        for (path, kind, probe) in [
            ("/static/terminal/xterm.js", "javascript", "!function"),
            ("/static/terminal/addon-fit.js", "javascript", "!function"),
            ("/static/terminal/xterm.css", "css", "xterm"),
        ] {
            let r = app
                .clone()
                .oneshot(anon("GET", path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{path}");
            let ct = r.headers()["content-type"]
                .to_str()
                .unwrap_or_default()
                .to_owned();
            assert!(ct.starts_with(&format!("text/{kind}")), "{path}: {ct}");
            assert_eq!(
                r.headers()["cache-control"],
                "public, max-age=31536000, immutable",
                "{path}"
            );
            let body = text(r).await;
            match kind {
                // The two libraries are UMD bundles and open with the wrapper; the stylesheet
                // opens with its own copyright, so it is only asked to name the library.
                "javascript" => assert!(
                    body.starts_with(probe),
                    "{path} does not begin with {probe}, so it is not the library"
                ),
                _ => assert!(body.contains(probe), "{path} does not name xterm"),
            }
        }
    }

    /// `#247`: the mark is served, its colours are the palette's, and the tab has an icon.
    ///
    /// The file on disk names four colours of its own. Serving it verbatim would make the dashboard
    /// a second definition of the brand, which is exactly the drift the palette exists to stop — so
    /// the test reads the served bytes, not the committed file.
    #[tokio::test]
    async fn the_mark_is_served_in_the_palettes_colours() {
        use eclipse_core::palette as p;
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));

        let r = app
            .clone()
            .oneshot(get_req("/logo.svg", "localhost:8787"))
            .await
            .unwrap();
        // No login: a browser asks for this before anyone has signed in, and a mark is not a secret.
        assert_eq!(r.status(), StatusCode::OK);
        assert!(
            r.headers()["content-type"]
                .to_str()
                .unwrap_or_default()
                .starts_with("image/svg+xml"),
            "{:?}",
            r.headers()["content-type"]
        );
        let svg = text(r).await;
        let hex = |c: (u8, u8, u8)| format!("#{:02X}{:02X}{:02X}", c.0, c.1, c.2);
        for (label, colour) in [
            ("the accent", p::ACCENT),
            ("the wordmark's hot end", p::WORDMARK_TOP),
            ("the page background", p::BG),
        ] {
            assert!(
                svg.contains(&hex(colour)),
                "{label} is {} in the served mark",
                hex(colour)
            );
        }
        // None of the file's own four survive: the geometry is the file's, the colour is the table's.
        for literal in ["#FF8A2B", "#FFB45E", "#FFF7E8", "#05060D"] {
            assert!(
                !svg.contains(literal),
                "{literal} is the file's, not the brand's"
            );
        }
        // And the geometry did survive — it is an eclipse, not a substitute circle.
        assert!(
            svg.contains("feGaussianBlur"),
            "the corona's blur is the file's"
        );

        let ico = app
            .clone()
            .oneshot(get_req("/favicon.ico", "localhost:8787"))
            .await
            .unwrap();
        assert_eq!(ico.status(), StatusCode::OK);
        assert_eq!(ico.headers()["content-type"], "image/x-icon");
        let bytes = axum::body::to_bytes(ico.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(
            bytes.len(),
            FAVICON_ICO.len(),
            "the committed icon, byte for byte"
        );
        assert!(bytes.starts_with(&[0, 0, 1, 0]), "an ICO header");

        // Both pages name it, so neither tab is a blank page.
        let page = text(
            app.clone()
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(page.matches("rel=\"icon\"").count(), 1, "one icon link");
        assert!(page.contains("href=\"/favicon.ico\""), "{page:.0}");
        // `get_req` carries the login cookie, and a signed-in request to `/login` is a redirect —
        // the page in question is the one an *anonymous* browser gets.
        let login = text(
            app.oneshot(anon("GET", "/login").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert!(
            login.contains("rel=\"icon\""),
            "the sign-in page too: {:?}",
            &login[..login.len().min(400)]
        );
    }

    /// `#247`: the header says the same three things the terminal's header line does, and the mark is
    /// decorative — the accessible name is the word, not a picture.
    #[tokio::test]
    async fn the_header_carries_the_mark_and_a_readable_name() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        let h1 = html
            .split("<h1>")
            .nth(1)
            .and_then(|rest| rest.split("</h1>").next())
            .expect("the header");
        assert!(h1.contains("id=\"mark\""), "{h1}");
        assert!(h1.contains("src=\"/logo.svg\""), "{h1}");
        assert!(
            h1.contains("aria-hidden=\"true\""),
            "the picture is not the name: {h1}"
        );
        assert!(h1.contains("alt=\"\""), "{h1}");
        assert!(h1.contains(">eclipse"), "the word is still there: {h1}");
        assert!(
            h1.contains(env!("CARGO_PKG_VERSION")),
            "the version is the binary's: {h1}"
        );
    }

    /// `#1303`: the dashboard's prompt grows with what is typed — `rows="2"` plus its padding is the
    /// floor, ten lines (or 40% of a short window) is the ceiling, and past that it scrolls inside
    /// itself. The page's tests are string assertions, so this pins the two ends a string can carry:
    /// the stylesheet's floor and ceiling, and that the `input` event is what measures. The "it
    /// grows" half was proved in a browser at 375x667 and 1440x900 and is recorded in the PR — a
    /// served-page assertion cannot run a layout.
    #[test]
    fn the_composer_grows_to_ten_rows_and_then_scrolls_inside_itself() {
        assert!(
            INDEX_HTML.contains("#input { min-height:") && INDEX_HTML.contains("max-height: 40vh"),
            "the first paint's floor and the window's ceiling are the stylesheet's"
        );
        assert!(
            INDEX_HTML.contains("input.addEventListener('input', () => {\n    sizeComposer();"),
            "the box is measured on the event that changes its text"
        );
        assert!(
            INDEX_HTML.contains("Math.min(input.scrollHeight + border, cap)"),
            "the height is measured, never guessed"
        );
        assert!(
            INDEX_HTML.contains("line * 10 + pad + border"),
            "ten rows, in the font's own line height rather than a pixel count"
        );
        // A box emptied by a send, or refilled by a refusal, is re-measured rather than left at a
        // height that belonged to the last message.
        assert!(
            INDEX_HTML.matches("sizeComposer();").count() >= 5,
            "every path that changes the text re-measures"
        );
    }

    /// `#389`, `#390`, `#391`: the composer's failure paths. There is no JavaScript runtime here, so
    /// these are assertions about the served page, over the region between two markers. Each one
    /// fails if the guard it names is removed; each guard was removed once to prove that.
    #[tokio::test]
    async fn a_turn_that_never_started_gives_the_composer_back() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;

        // `#389`: the composer is emptied before the POST, so the refusal branch has to give back
        // the words, the pastes and the attachments — and take away the bubble it drew, which no
        // store has.
        let refused = html
            .split("if (!resp.ok) {")
            .nth(1)
            .and_then(|rest| {
                rest.split("const finished = await readFrames(resp, mine);")
                    .next()
            })
            .expect("the refusal branch");
        assert!(
            refused.contains("restoreComposer();"),
            "what the press took goes back: {refused}"
        );
        assert!(
            refused.contains("if (echo) echo.remove();"),
            "and the bubble the press drew goes with it"
        );
        assert!(
            html.contains("const restoreComposer = () => {"),
            "the snapshot is taken before anything is cleared"
        );

        // `#390`: a `/command` line belongs to the run that carried it. Every event that could use
        // it has been handled by the time `finally` runs, so it is cleared there whatever happened.
        // `#1601`: the reader is one function now, so what follows the read is the same `finally`
        // it always was — read from the call that ends it rather than from a local that no longer
        // exists.
        let end = html
            .split("const finished = await readFrames(resp, mine);")
            .nth(1)
            .and_then(|rest| rest.split("busy = false;").next())
            .expect("the finally block");
        assert!(
            end.contains("deferredLine = null;"),
            "an unlanded command line is not echoed into the next turn: {end}"
        );

        // `#391`: a malformed event is a row, not the end of the run, and the stream is closed on
        // every way out so this tab stops reading a run it can no longer show. Closing the reader
        // does not cancel the turn — the server carries it to the end.
        assert!(
            html.contains("try { handle(event, JSON.parse(data), mine); }"),
            "one bad event is contained where it happens"
        );
        assert!(
            html.contains("await reader.cancel()"),
            "the connection is closed on the way out"
        );
        assert!(
            html.contains("const reader = resp.body.getReader();"),
            "and the reader lives in the one function that closes it (`#1601`)"
        );
    }

    /// `#264`: the read-out's tripwire is a character, so a page that prints the string as one
    /// text node shows it in the same dim grey as the numbers and nobody sees it. The characters
    /// and their positions stay the server's; this page's whole share is two colours.
    #[test]
    fn the_stats_row_colours_the_tripwire_and_the_fill_past_it() {
        assert!(
            INDEX_HTML.contains("#stats .trip { color:var(--bad); }"),
            "the column where compaction begins is red, as the terminal paints it"
        );
        assert!(
            INDEX_HTML.contains("#stats .past { color:var(--warn); }"),
            "and a fill that has reached it is amber"
        );
        assert!(
            INDEX_HTML.contains("const cls = ch === '│' ? 'trip' : (ch === '▓' ? 'past' : '');"),
            "the split is on the bar's own two characters, never on a second arithmetic"
        );
        assert!(
            !INDEX_HTML.contains("stats.textContent = statsLine"),
            "the row is nodes now: a text node cannot carry a coloured cell"
        );
    }

    /// `#238`: the model is a control in the stats row, not a footnote under the wordmark.
    #[tokio::test]
    async fn the_model_picker_lives_in_the_stats_row() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        // `#964`: the sidebar carries an id now, so the split is on the tag rather than the exact
        // markup — a test that spelled the whole opening tag broke the day the aside got a name.
        let aside = html
            .split("<aside")
            .nth(1)
            .and_then(|rest| rest.split("</aside>").next())
            .expect("the sidebar");
        assert!(
            !aside.contains("id=\"model\""),
            "the sidebar no longer carries a model control: {aside:.0}"
        );
        let row = html
            .split("id=\"statsrow\"")
            .nth(1)
            .and_then(|rest| rest.split("<form id=\"form\"").next())
            .expect("the stats row");
        assert!(
            row.contains("id=\"model\""),
            "the button is in the row: {row}"
        );
        assert!(
            row.contains("id=\"models\""),
            "and its panel is anchored to it"
        );
        assert!(row.contains("role=\"menu\""), "a menu, not a panel");

        // The submenu exists and its rows are live: the level list comes from the route's policy
        // (`GET /api/reasoning`), a pick posts to `/api/reasoning`, and the note says what a pick
        // lasts for (`#275`) — no hardcoded union of levels anywhere in the page.
        assert!(html.contains("showReasoning"), "the reasoning submenu");
        assert!(
            html.contains("fetch('/api/reasoning')"),
            "the words on offer are served, not spelled here"
        );
        assert!(
            !html.contains("const EFFORTS"),
            "the page owns no level list of its own"
        );
        assert!(
            !html.contains("the effort is fixed when eclipse-web starts"),
            "the page is no longer ignorant of the level"
        );
        assert!(
            html.contains("eclipse-web restarts. config.toml is not touched"),
            "the note says what a pick lasts for and what it does not write"
        );
        assert!(
            html.contains("modelRow('effort · '"),
            "a head row that names the level and cannot be picked"
        );
        // The level is in the page before the first turn, from the agent — `not sent` when the
        // configured route cannot take a level, which is a fact about the backend and not an
        // absence (`#276`: an unset file on a route that declares a default says that level).
        assert!(
            html.contains("id=\"effort\""),
            "the row carries the effort the next turn will ask for"
        );
        assert!(html.contains(">effort not sent</span>"), "{html:.0}");
        assert!(
            !html.contains("{{EFFORT}}"),
            "every placeholder is filled on the way out"
        );
        // `#401`: the value is HTML-escaped on the way out, which is right in an attribute and wrong
        // inside a JS string literal — the fallback tooltip read `&#39;`, and a value ending in a
        // backslash made the string unterminated and the whole script dead. The script reads the
        // element that already shows them instead.
        assert!(
            html.contains("const EFFORT0 = effortEl.dataset.label;")
                && html.contains("const EFFORT_DETAIL0 = effortEl.title;"),
            "the level and its sentence are read from the element, not written into the script"
        );
        assert!(
            !html.contains("const EFFORT0 = \""),
            "an interpolated literal is escaped for HTML and then parsed as JavaScript"
        );
        assert!(
            html.contains("data-label=\"not sent\""),
            "the label the script reads rides on the element"
        );
        // `#344`: the context row is not a fact about the page, it is a fact about a turn. The
        // window that used to be rendered here belonged to whichever model was configured when the
        // request came in, which is how one session could show 262K while running and 328K the
        // moment the reader navigated.
        assert!(
            !html.contains("{{CTX}}") && !html.contains("CTX0"),
            "the page-load window is gone, not merely unfilled"
        );
        assert!(
            html.contains("ctx -- · first --"),
            "an unmeasured row states no denominator"
        );
        assert!(
            html.contains("li.dataset.cost = s.cost"),
            "the sidebar's rows carry what the session last cost, so a click needs no request"
        );
        // Keyboard: one level at a time, and focus goes back where it came from.
        assert!(html.contains("focusRow"), "arrows walk the rows");
        assert!(
            html.contains("if (!modelSub.hidden) showModelList();"),
            "esc is one level"
        );
        assert!(html.contains("modelLabel.focus()"), "and focus returns");

        // The page cannot know the level the process loaded, so it must not mark one.
        assert!(
            !html.contains("· current' : level"),
            "no guessed current effort"
        );
    }

    /// `#237`: the transcript and the composer are the pane, and only the person's turn is a block.
    ///
    /// The cap was the bug — `max-width:800px; margin:0 auto` on `.msg` and `840px` on `#form` made
    /// the conversation a ribbon between two gutters while the sidebar ran to its own edge. A test
    /// that asserts the *absence* is the only kind that stops it coming back, because re-adding a
    /// cap looks like a tidy-up.
    #[tokio::test]
    async fn the_transcript_column_is_the_pane() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        let styles = html.split("</style>").next().unwrap_or_default();

        let rule = |selector: &str| -> String {
            styles
                .split(selector)
                .nth(1)
                .and_then(|rest| rest.split('}').next())
                .map(|body| body.to_string())
                .unwrap_or_default()
        };

        for (selector, what) in [(".msg {", "the transcript"), ("#form {", "the composer")] {
            let body = rule(selector);
            assert!(!body.is_empty(), "{selector} is styled");
            assert!(
                !body.contains("max-width"),
                "{what} reaches the pane's edges: {selector} {body}"
            );
            assert!(
                !body.contains("margin:0 auto"),
                "{what} is not centred in a wider row: {selector} {body}"
            );
        }
        // The gutter is the padding on the scroll box, once.
        assert!(
            rule("#log {").contains("padding:20px"),
            "one gutter, on the box that scrolls"
        );

        // The model's answer, the reasoning and tool rows carry no frame; the user's turn does.
        let assistant = rule(".msg.assistant {");
        assert!(!assistant.contains("background"), "{assistant}");
        assert!(!assistant.contains("border"), "{assistant}");
        let user = rule(".msg.user {");
        assert!(user.contains("background:var(--panel)"), "{user}");
        assert!(user.contains("border-left:3px solid var(--user)"), "{user}");
        // A framing turn still gets its padding back, now that `.msg` carries none.
        assert!(user.contains("padding"), "{user}");
        assert!(
            rule(".msg.approval {").contains("padding"),
            "the approval card"
        );
        assert!(
            rule(".msg.error {").contains("padding"),
            "the error verdict"
        );
    }

    /// `#1223`: both interactive cards count down, and a frame with no fuse claims no deadline.
    #[test]
    fn the_interactive_cards_count_down_and_say_when_they_expired() {
        assert!(
            INDEX_HTML.contains("function countdown(note, secs, onExpire)"),
            "the countdown is one helper, not two"
        );
        assert_eq!(
            INDEX_HTML.matches("countdown(").count(),
            3,
            "the helper and the two cards that use it"
        );
        assert!(
            INDEX_HTML.contains("note.textContent = 'expires in ' + left + 's'"),
            "the card ticks"
        );
        assert_eq!(
            INDEX_HTML
                .matches("expired — declined without an answer; the run continued")
                .count(),
            2,
            "both cards say what a lapse was"
        );
        assert!(
            !INDEX_HTML.contains("Declined automatically after ' + d.timeout_secs"),
            "a `0` fuse used to promise a decline after zero seconds"
        );
        assert_eq!(
            INDEX_HTML.matches("p.stop();").count(),
            4,
            "every way out of a card stops its clock: resolved, resolved, and both kinds when the \
             gateway that asked is being replaced (`#1613`)"
        );
    }

    /// `#1301`: a resolved question closes every way into it — the text input included — and says
    /// which of the two happened, with the clock stopped on the same word instead of ticking a
    /// deadline beside a decision that is already made.
    #[test]
    fn a_resolved_question_closes_its_input_and_names_its_outcome() {
        let card = INDEX_HTML
            .split("function resolveQuestion(d) {")
            .nth(1)
            .expect("the question card's resolution");
        let card = card
            .split("function handle(event, data) {")
            .next()
            .expect("the handler after it");
        assert!(
            card.contains("querySelectorAll('button, input')"),
            "the text input is a way into the card too: {card}"
        );
        assert!(
            card.contains("'Answered.'"),
            "an answer is still called an answer: {card}"
        );
        assert!(
            card.contains("'Expired — the run carried on without an answer.'"),
            "a lapse is not an answer: {card}"
        );
        assert!(
            card.contains("p.clock.textContent = p.outcome === 'expired' ? 'expired' : ''"),
            "the clock stops where the note says it did: {card}"
        );
        // The card remembers which way it went, because `question_resolved` carries only the id.
        assert!(
            INDEX_HTML.contains("pending.outcome = 'expired';"),
            "a fuse that ran out is recorded as one"
        );
        assert!(
            INDEX_HTML.contains("pending.outcome = payload.decline ? 'declined' : 'answered';"),
            "so is a decision the person made"
        );
    }

    /// `#646`: two controls for two verbs — Send is never the stop control, and Stop exists only
    /// while there is something to stop. The one-button relabelling is what made "I have another
    /// thought while it works" unexpressible.
    #[tokio::test]
    async fn the_composer_sends_and_stops_with_two_controls() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        let form = html
            .split("<form id=\"form\"")
            .nth(1)
            .and_then(|rest| rest.split("</form>").next())
            .expect("the composer form");

        // One send control and one stop control, both buttons of the composer.
        assert_eq!(form.matches("class=\"go\"").count(), 1, "{form}");
        assert_eq!(form.matches("class=\"stop\"").count(), 1, "{form}");
        assert!(form.contains("id=\"go\""), "{form}");
        assert!(form.contains("id=\"stop\""), "{form}");
        // Stop starts hidden: with nothing running there is nothing to stop.
        assert!(
            form.contains("id=\"stop\" type=\"button\" hidden"),
            "stop is hidden until a run is in flight: {form}"
        );
        assert!(!html.contains("id=\"send\""), "one send control, not two");

        // Both are buttons, not edges of the textarea.
        let styles = html.split("</style>").next().unwrap_or_default();
        let go = styles
            .split("button.go {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .unwrap_or_default();
        assert!(go.contains("align-self:center"), "{go}");
        assert!(go.contains("height:34px"), "{go}");
        let stop = styles
            .split("button.stop {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .unwrap_or_default();
        assert!(stop.contains("align-self:center"), "{stop}");

        // Send is Send in every state; the press is acknowledged, and the control comes back.
        assert!(
            html.contains("setGo('starting')"),
            "the press is acknowledged"
        );
        assert!(html.contains("setGo('idle')"), "and the control comes back");
        assert!(
            !html.contains("setGo('stop')"),
            "Send is never relabelled as Stop — that is the bug this change removes"
        );
        // Stop is its own control, reaching the route the server already has; Send reaches the
        // steer route, which is what makes a press during a run a message rather than a cancel.
        assert!(
            html.contains("stop.addEventListener('click', cancelRun)"),
            "stop is wired to the cancel route"
        );
        assert!(
            html.contains("/cancel"),
            "and posts the route the server has"
        );
        assert!(html.contains("/steer"), "Send joins the run in flight");
        // A run that names itself hands Send back: leaving the state at `starting` greyed out the
        // only send control for the rest of the run, which the browser check caught.
        let shown = html.find("paintStop(true)").expect("stop is painted");
        assert!(
            html[..shown].ends_with("setGo('idle');\n          "),
            "the run's id brings Send back before Stop appears: {}",
            &html[shown.saturating_sub(120)..shown]
        );
        // The bubble is drawn before the request that queues it: the transcript says the words
        // were heard while the server is still being told, and a refusal takes it back out.
        let draws = html
            .find("const bubble = userMessage(said)")
            .expect("the bubble");
        let posts = html.find("'/steer'").expect("the steer route");
        assert!(
            draws < posts,
            "the echo comes before the POST, not after it"
        );
        assert!(
            html.contains("nothing to steer or stop yet"),
            "a press in the gap says so instead of doing nothing"
        );
        // `#1633`: a queued message carries one gesture of its own, and it reaches the route that
        // takes the words back — without the run being touched. The control is drawn with the
        // bubble, because that is the row the person is looking at when they change their mind.
        assert!(
            html.contains("/steer/remove"),
            "a queued bubble can be taken back without stopping the run"
        );
        assert!(
            html.contains("row.btn = queueRemove(row)"),
            "the control is drawn with the bubble it takes back"
        );
    }

    /// `#235`: the cron pane is one view of the main column, and every path that changes that view
    /// closes it. The failure was structural — `main.cron` was a class only the cron button ever
    /// cleared — so the test is structural too: each function that switches the column must route
    /// through `setView`, which sets the class, the button and `aria-expanded` together.
    ///
    /// It cannot see a *new* function forgetting the call; what it can see is the three switches
    /// that exist, and the shape of the helper they must use. The browser sequence is covered in
    /// `TECHNICAL.md`'s dashboard notes and was driven for real when this landed.
    #[tokio::test]
    async fn every_view_switch_closes_the_cron_pane() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;

        // The helper owns every dependent bit, so no caller can set one without the others.
        let helper = function_body(&html, "setView").expect("setView is the one switch");
        for bit in [
            "main').classList.toggle('cron'",
            "cronBtn.classList.toggle('on'",
            "aria-expanded",
            "cronPane.hidden",
        ] {
            assert!(helper.contains(bit), "`setView` sets {bit}: {helper}");
        }
        // And nothing else may write that class.
        let writers = html.matches("classList.toggle('cron'").count();
        assert_eq!(writers, 1, "the class is written in one place, not two");

        // `showCron` is a thin rename, so the button and the interval cannot bypass the helper.
        let wrapper = function_body(&html, "showCron").expect("showCron still exists");
        assert!(
            wrapper.contains("setView(open ? 'cron' : 'session')"),
            "{wrapper}"
        );

        // The three paths that replace the column: a stored session, a new one, a run's first turn.
        let loads = function_body(&html, "loadSession").expect("loadSession");
        assert!(
            loads.contains("setView('session')"),
            "opening a session closes the pane: {loads}"
        );
        let new_session = html
            .split("getElementById('new').addEventListener")
            .nth(1)
            .and_then(|rest| rest.split("\n  });").next())
            .expect("the + New session handler");
        assert!(new_session.contains("setView('session')"), "{new_session}");
        let stream = html
            .split("case 'session':")
            .nth(1)
            .and_then(|rest| rest.split("break;").next())
            .expect("the SSE session case");
        assert!(
            stream.contains("setView('session')"),
            "a run that starts a session takes the column: {stream}"
        );
    }

    /// '#'345: a closed section must stay closed across the rebuild that follows every refresh, and
    /// the rows it holds must still be findable by the three readers that ask "where am I".
    #[tokio::test]
    async fn a_closed_section_reads_its_state_from_outside_the_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;

        // The set of closed sections is module state, not the DOM. `groupList` re-runs after every
        // refresh, so a section that read its own state off the rows it had just rebuilt would
        // reopen itself the moment anything was renamed, pinned or written.
        let groups = function_body(&html, "groupList").expect("groupList is the one partition");
        assert!(
            groups.contains("collapsed.has"),
            "the rebuild consults the closed set: {groups}"
        );
        assert!(
            !groups.contains("saveCollapsed"),
            "the rebuild never writes the set back: {groups}"
        );
        assert!(
            !groups.contains("list.children"),
            "rows come from `master`, not from what is currently on screen: {groups}"
        );
        // One listener for every heading, present and future, because the headings are rebuilt.
        assert!(
            html.contains("closest('.grouptoggle')"),
            "one delegated listener toggles any heading"
        );

        // A heading is a control now, so it is a button carrying `aria-expanded`, and the count is
        // built from the same partition that builds the rows.
        let head = function_body(&html, "header").expect("header builds every heading");
        for bit in [
            "createElement('button')",
            "aria-expanded",
            "grouptoggle",
            "\\u00b7",
        ] {
            assert!(head.contains(bit), "a heading carries {bit}: {head}");
        }

        // Remembered per browser, because a collapse that forgets is the same annoyance as a stats
        // row that forgets.
        assert!(
            html.contains("localStorage.setItem(COLLAPSED_KEY"),
            "the set persists"
        );
        assert!(
            html.contains("localStorage.getItem(COLLAPSED_KEY"),
            "and is read back"
        );

        // The row being read can be off screen, so the mark has two homes.
        let mark = function_body(&html, "markActive").expect("markActive");
        assert!(
            mark.contains("isConnected"),
            "a row that is not in the DOM marks its heading instead: {mark}"
        );
    }

    /// `#643`: the URL is the address of the session on screen — the boot order is asked of the
    /// server, the pane replays what it gets, and the URL follows the pane on every open and on
    /// every blank.
    #[tokio::test]
    async fn the_url_names_the_session_on_screen() {
        let dir = tempfile::tempdir().unwrap();
        let html = text(
            router(state(dir.path(), true))
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;

        // The page reads and writes the URL the same way every time: one function per direction.
        let reader = function_body(&html, "urlSessionId").expect("the URL reader");
        assert!(
            reader.contains("URLSearchParams") && reader.contains("params.has('session')"),
            "the reader keeps the param's presence distinct from its value: {reader}"
        );
        let writer = function_body(&html, "writeUrl").expect("the URL writer");
        assert!(
            writer.contains("history.replaceState"),
            "the writer is a replace, not a navigation: {writer}"
        );

        // The boot asks the server for the decision, once, before the list is read back — the
        // page replays the answer rather than re-deriving the order.
        let boot = function_body(&html, "bootSession").expect("the boot");
        for bit in [
            "fetch('/api/boot",
            "urlSessionId()",
            "openSession(id)",
            "writeUrl(null)",
            "That session is gone",
        ] {
            assert!(boot.contains(bit), "the boot carries {bit}: {boot}");
        }
        let tail = html
            .split("// The server-rendered rows carry no actions")
            .nth(1)
            .map(|rest| rest.split("})();").next().unwrap_or(""))
            .expect("the boot tail");
        let boot_at = tail.find("bootSession()").expect("bootSession runs");
        let list_at = tail
            .find("refreshSessions()")
            .expect("the list is read too");
        assert!(
            boot_at < list_at,
            "the pane opens before the sidebar is read: {tail}"
        );

        // Every path that opens a session writes the URL; every path that blanks the pane
        // clears it. The one carried risk is the writer itself — a URL must never outlive the
        // pane it names.
        let session = function_body(&html, "loadSession").expect("loadSession");
        assert!(
            session.contains("writeUrl(id)"),
            "opening a session writes the URL: {session}"
        );
        let new_handler = html
            .split("getElementById('new').addEventListener")
            .nth(1)
            .and_then(|rest| rest.split("\n  });").next())
            .expect("the + New session handler");
        assert!(
            new_handler.contains("writeUrl(null)"),
            "New clears the URL: {new_handler}"
        );
        assert!(
            new_handler.contains("clearLog()"),
            "New clears the pane: {new_handler}"
        );

        // Deleting the session that is open, and a `/new` answered by the server, are the two
        // other ways the pane stops naming a session.
        let delete_branch = html
            .split("if (act === 'delete')")
            .nth(1)
            .and_then(|rest| rest.split("\n    }\n").next())
            .expect("the delete branch");
        assert!(
            delete_branch.contains("writeUrl(null)"),
            "a deleted session leaves the URL blank: {delete_branch}"
        );
        let cleared = html
            .split("if (data.clear_session)")
            .nth(1)
            .and_then(|rest| rest.split("\n").next())
            .expect("the clear_session line");
        assert!(
            cleared.contains("writeUrl(null)"),
            "`/new` in the run leaves the URL blank: {cleared}"
        );

        // A blank pane says it is new, in the place the open bar lives — the same bar that
        // names a session, so the two states cannot be confused.
        let open = function_body(&html, "showOpen").expect("showOpen");
        assert!(
            open.contains("'New session'"),
            "a blank pane names itself: {open}"
        );
        assert!(
            !open.contains("openbar.hidden = !sessionId"),
            "the bar is not hidden on a blank pane: {open}"
        );
    }

    /// The body of `function <name>(`: a one-liner closes on its own line, a block at its indent.
    fn function_body<'a>(html: &'a str, name: &str) -> Option<&'a str> {
        let start = html.find(&format!("function {name}("))?;
        let rest = &html[start..];
        if let Some(line) = rest.split('\n').next() {
            if line.contains('}') {
                return Some(line);
            }
        }
        let end = rest.find("\n  }")? + 3;
        Some(&rest[..end])
    }

    #[tokio::test]
    async fn rejects_foreign_host_and_origin() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let r = app
            .clone()
            .oneshot(get_req("/healthz", "evil.example.com"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        // The refusal names the header it did not like. A person who typed a LAN name or clicked
        // a proxied link reads why, instead of suspecting their token.
        let said = body_text(r).await;
        assert!(
            said.contains("evil.example.com") && said.contains("127.0.0.1"),
            "{said}"
        );
        assert!(said.contains("SSH tunnel"), "{said}");
        // A read is never refused for its Origin: it changes nothing, and `SameSite=Strict` means a
        // cross-site navigation does not even carry the cookie. Refusing it only broke pages that
        // render inside a frame.
        let req = HttpRequest::get("/healthz")
            .header("host", "127.0.0.1:8787")
            .header("origin", "https://evil.example.com")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::OK
        );

        // A write from a named foreign origin is refused, and the refusal has to be
        // distinguishable from the Host one: same port-less name, different port.
        let req = HttpRequest::post("/api/model")
            .header("host", "127.0.0.1:8787")
            .header("origin", "http://127.0.0.1:9999")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "model": "picked" }).to_string()))
            .unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let said = body_text(r).await;
        assert!(
            said.contains("Origin") && said.contains("9999") && said.contains("8787"),
            "the message names both sides: {said}"
        );
        assert!(
            !said.contains("is not 127.0.0.1"),
            "not the Host refusal: {said}"
        );
        let req = HttpRequest::get("/healthz")
            .header("host", "localhost:8787")
            .header("origin", "http://localhost:8787")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn responses_carry_hardening_headers() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(state(dir.path(), true))
            .oneshot(get_req("/", "127.0.0.1:8787"))
            .await
            .unwrap();
        let csp = r.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("frame-ancestors 'none'") && csp.contains("default-src 'none'"));
        // A player cannot load under `default-src 'none'`: `media-src` is the permission, and
        // `'self'` is the streaming route, not a remote host.
        assert!(
            csp.contains("media-src 'self'"),
            "media is allowed, from this origin"
        );
        // The mark and the tab's icon arrive from this origin; a message's picture arrives as a
        // `data:` URL, and `data:` is the half that was missing — every replayed screenshot was a
        // broken-image box (`#365`). `script-src` is what keeps this from being a hole, so the
        // assertion names it too: an `img-src` that grew a remote host would be a different bug.
        assert!(
            csp.contains("img-src 'self' data:;"),
            "the mark, the icon and a message's picture are loadable: {csp}"
        );
        assert!(!csp.contains("img-src 'self' https:"), "{csp}");
        // `#813` added `'self'` for the terminal's two vendored files; `'unsafe-inline'` is still
        // there for the page's own script, and no remote host is named either way.
        assert!(csp.contains("script-src 'self' 'unsafe-inline';"), "{csp}");
        assert!(!csp.contains("https:"), "{csp}");
        assert_eq!(r.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    }

    /// `#1673`/`#1674`: an unattended run is stopped once its grace has run out, and a run whose page
    /// comes back is not. The clock is driven here instead of slept, so the test costs nothing.
    #[test]
    fn an_unattended_run_is_stopped_when_its_grace_runs_out() {
        let t0 = Instant::now();
        let mut unread = Unread::new();
        assert!(
            !unread.expired(0, t0),
            "the first tick is when the clock starts"
        );
        let half = t0 + UNREAD_GRACE / 2;
        assert!(!unread.expired(0, half));
        assert!(
            !unread.expired(1, half),
            "a page that came back clears the clock"
        );
        assert!(
            !unread.expired(0, half),
            "and it starts again from the return"
        );
        assert!(
            unread.expired(0, half + UNREAD_GRACE),
            "no page for the whole grace: the run is stopped like the button stops it"
        );
    }

    #[tokio::test]
    async fn chat_is_rejected_when_all_slots_are_busy() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let _held = st
            .chat_slots
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_CHATS as u32)
            .await
            .unwrap();
        let r = router(st)
            .oneshot(chat_req(json!({"message": "x"})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn chat_streams_events_and_persists_session() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let resp = router(st.clone())
            .oneshot(chat_req(json!({"message": "hello"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = text(resp).await;
        let order: Vec<_> = ["event: session", "event: message", "event: done"]
            .iter()
            .map(|m| {
                body.find(m)
                    .unwrap_or_else(|| panic!("missing {m} in {body}"))
            })
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]));
        assert!(body.contains("canned reply"));

        let list = st.store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].messages, 2);
    }

    /// `#220`: a big paste is one chip in the composer and one fold in the transcript, the threshold
    /// is the terminal's (`eclipse_core::paste`), and every character of the text still reaches the
    /// model — the chips are a display, and forgetting to expand them sends a placeholder.
    #[tokio::test]
    async fn a_large_paste_is_one_chip_and_the_model_still_gets_the_text() {
        use eclipse_core::paste::{chip_for, expand, fits_inline, Paste, PASTE_INLINE_LIMIT};

        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let page = text(
            router(st.clone())
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;

        // The threshold on the page is the binary's constant, rendered, not a number typed in HTML.
        assert!(
            page.contains(&format!("data-paste-limit=\"{PASTE_INLINE_LIMIT}\"")),
            "the composer reads its limit from `eclipse_core::paste`"
        );
        assert!(
            !page.contains("{{PASTE_LIMIT}}"),
            "the placeholder was filled"
        );
        // The machinery: a paste that does not fit becomes a chip, chips expand on submit, and a
        // folded user turn says how big it is.
        for needle in [
            "function fitsInline",
            "function chipFor",
            "function expandPastes",
            "addEventListener('paste'",
            "function userMessage",
            "PASTE_FOLD_LINES",
        ] {
            assert!(page.contains(needle), "the composer's paste rule: {needle}");
        }

        // The rule itself, on the same text the page would see: 200 lines of a log is not inline,
        // and the chip it becomes names what it stands for.
        let log: String = (1..=200).map(|i| format!("line {i}\n")).collect();
        assert!(!fits_inline(&log));
        let chip = chip_for(&log, 1);
        // The counts are the text's own, not a number written into the test.
        assert_eq!(
            chip,
            format!("[Pasted #1: 200 line(s), {} chars]", log.chars().count())
        );
        assert_eq!(
            expand(
                &format!("why is this failing? {chip}"),
                &[Paste {
                    chip: chip.clone(),
                    text: log.clone(),
                }]
            ),
            format!("why is this failing? {log}")
        );

        // And the wire: a message this size is a normal turn, not a 413, and what the store holds is
        // the text — no chip, nothing truncated.
        let message = format!("here is the log:\n{log}");
        let resp = router(st.clone())
            .oneshot(chat_req(json!({ "message": message })))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(text(resp).await.contains("event: done"));

        let list = st.store.list().unwrap();
        assert_eq!(list.len(), 1);
        let stored = st.store.load(&list[0].id).unwrap();
        let first = &stored[0];
        assert_eq!(first.role, eclipse_core::message::Role::User);
        let content = first.content.as_deref().unwrap_or_default();
        assert_eq!(content, message, "every character, and no chip");
        assert!(
            !content.contains("[Pasted"),
            "a chip is a display, not a message"
        );
    }

    /// `#220`: a turn over the cap is refused by name, before its body is read. The request below
    /// declares five megabytes and carries none — if the refusal came from axum's extractor instead
    /// of from `refuse_oversized`, the sentence would be missing and this would be a bare 413.
    #[tokio::test]
    async fn a_body_over_the_limit_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let too_big = CHAT_BODY_LIMIT * 2;
        let r = router(st)
            .oneshot(
                HttpRequest::post("/api/chat")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                    .header(CSRF_HEADER, TEST_CSRF)
                    .header("content-type", "application/json")
                    .header("content-length", too_big.to_string())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = text(r).await;
        assert!(body.contains("that message is"), "{body}");
        // The limit is quoted from the constant, not typed: it is derived from the picture rules
        // and moved once already (`#382`).
        let named = format!("{:.1} MB limit", CHAT_BODY_LIMIT as f64 / (1024.0 * 1024.0));
        assert!(
            body.contains(&named),
            "the limit is named in the sentence: {body}"
        );
        assert!(
            body.contains("smaller pictures") && body.contains("send its path"),
            "and so is what to do instead: {body}"
        );

        // A turn under the cap is not touched by the guard.
        let r = router(state(dir.path(), true))
            .oneshot(chat_req(json!({ "message": "small" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn chat_emits_a_delta_event_per_chunk_before_the_final_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Agent::new(
            Arc::new(Streaming),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        );
        let st = Arc::new(authed(Some(Arc::new(agent)), store, "m", None));
        let body = text(
            router(st)
                .oneshot(chat_req(json!({"message": "hi"})))
                .await
                .unwrap(),
        )
        .await;
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("missing {needle} in {body}"))
        };
        // `#901`: the streaming event carries the raw text *and* the lines parsed from it, one
        // event per chunk as before — the page draws the lines and ignores the text.
        assert_eq!(body.matches("event: md").count(), 2);
        assert!(at("\"text\":\"tok\"") < at("\"text\":\"ens\""));
        assert!(at("event: md") < at("event: message"));
        // The final message is authoritative and carries the whole reply's parse.
        assert!(body.contains("\"text\":\"tokens\""));
        assert!(
            body.contains("\"md\":[{\"kind\":\"body\""),
            "the reply's parse travels with it: {body}"
        );
    }

    /// `#1033`: a file a turn hands over is a card, and what a browser can play, it plays. The
    /// marker is parsed on the server so the live run and a reload draw the same card, and the
    /// source is the streaming route because a media element seeks — seeking is a `Range` request,
    /// which the download route does not answer.
    #[test]
    fn a_delivered_file_is_a_card_with_a_player() {
        assert!(INDEX_HTML.contains("function fileBox("), "one card builder");
        assert!(
            INDEX_HTML.contains("drawFiles(box, data.files)"),
            "a reply's files are drawn as it lands"
        );
        assert!(
            INDEX_HTML.contains("drawFiles(replyBubble(m), m.files)"),
            "and a reload draws them from the stored message"
        );
        assert!(
            INDEX_HTML.contains("/api/fs/stream?path="),
            "a player reads the streaming route, not the attachment"
        );
        assert!(
            INDEX_HTML.contains("draw.controls = true"),
            "video is a player, not a link"
        );
        assert!(
            INDEX_HTML.contains("box.appendChild(audioPlayer(source))"),
            "audio is the page's own player, not the browser's chrome"
        );
        assert!(
            INDEX_HTML.contains("function audioPlayer(source)"),
            "and it drives the element that does the work"
        );
    }

    /// `#1039`: `/api/providers` handed the page the address as the configuration spells it while
    /// `/api/routes` masked the same value. A route written with userinfo therefore left the
    /// process in clear text on one endpoint and masked on the other.
    #[test]
    fn a_provider_row_redacts_its_address_the_way_a_route_row_does() {
        let p = eclipse_core::router::ProviderInfo {
            name: "default".into(),
            label: "default".into(),
            endpoint: "https://user:hunter2@host:1234/v1".into(),
            lanes: vec!["default".into()],
        };
        let row = provider_row(&p, true);
        let base = row["base_url"].as_str().expect("a string");
        assert_eq!(base, redact_url_userinfo(&p.endpoint));
        assert!(
            !base.contains("hunter2"),
            "the password is not in the answer: {base}"
        );
        assert!(base.ends_with("@host:1234/v1"), "{base}");
    }

    /// `#1043`: the drawer's resize observer outlived the terminal it fitted, so every close threw
    /// `termfit.fit is not a function` and every reopen left another observer watching.
    #[test]
    fn the_terminal_drawer_lets_go_of_its_observer() {
        assert!(
            INDEX_HTML.contains("termresize.disconnect()"),
            "the observer is disconnected on close, not left watching a disposed terminal"
        );
        assert!(
            INDEX_HTML.contains("if (!term || !termfit) return;"),
            "and its callback is guarded: the drawer is still sliding while `termfit` is null"
        );
        assert!(
            INDEX_HTML.contains("termsock.onmessage = null;"),
            "a frame queued behind `close()` writes into a disposed terminal otherwise"
        );
    }

    /// `#1048`: a settings save that could not reach the running agent answered 200 with
    /// `reload_error` in the body, and the row said `written` over an agent still on the old
    /// configuration. The settings window is the writer that stayed silent: the route form and
    /// `verb.rs` both read it.
    #[test]
    fn a_settings_save_that_could_not_reload_says_so_where_the_person_is_looking() {
        let send = INDEX_HTML
            .split("const send = async value => {")
            .nth(1)
            .and_then(|rest| {
                rest.split("if (row.kind === 'bool' && row.optional)")
                    .next()
            })
            .expect("the settings row's own writer");
        assert!(
            send.contains("data.reload_error"),
            "the settings save reports a rebuild it could not do: {send}"
        );
    }

    /// `#1041`: commentary with no trailing newline before a tool call. The page keeps the painted
    /// fragment inside the sealed bubble, so the server has to start the next segment at the call —
    /// otherwise the fragment is the first line of the answer, drawn a second time.
    struct CommentaryThenCall {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ChatProvider for CommentaryThenCall {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            unreachable!("the dashboard streams")
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: eclipse_core::stream::DeltaFn<'_>,
        ) -> CoreResult<Message> {
            use eclipse_core::message::{FunctionCall, ToolCall};
            use eclipse_core::stream::Delta;
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                on_delta(Delta::Text("Let me look at that file —".into()));
                return Ok(Message::assistant_tool_calls(
                    Some("Let me look at that file —".into()),
                    vec![ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "read_file".into(),
                            arguments: r#"{"path":"nope.txt"}"#.into(),
                        },
                    }],
                ));
            }
            on_delta(Delta::Text("Here it is.\n".into()));
            Ok(Message::assistant("Here it is."))
        }
    }

    #[tokio::test]
    async fn the_unfinished_line_before_a_tool_call_is_not_printed_twice() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Arc::new(
            Agent::new(
                Arc::new(CommentaryThenCall {
                    calls: std::sync::atomic::AtomicUsize::new(0),
                }),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                4,
            )
            .with_judgement(false, std::time::Duration::from_secs(5)),
        );
        let st = Arc::new(authed(Some(agent), store, "test-<model>", None));
        let body = text(
            router(st)
                .oneshot(chat_req(json!({ "message": "hi" })))
                .await
                .unwrap(),
        )
        .await;

        let mut lines: Vec<String> = Vec::new();
        for frame in body.split("\n\n") {
            if !frame.lines().any(|l| l == "event: md") {
                continue;
            }
            let Some(data) = frame.lines().find_map(|l| l.strip_prefix("data: ")) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            for line in v["lines"].as_array().cloned().unwrap_or_default() {
                let said: String = line["spans"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|s| s["text"].as_str())
                    .collect();
                lines.push(said);
            }
        }
        assert!(
            lines.iter().any(|l| l == "Here it is."),
            "the answer's line arrives: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("Let me look at that file —")),
            "the fragment closed no line, so no parsed line carries it — the next segment began \
             with it before the fix: {lines:?}"
        );
    }

    /// `#1028`: commentary beside a tool call is a segment of its own. Core emits `Message`
    /// only for a reply with no tool calls, so that text arrives as `md`/`delta` frames and never
    /// as a message of its own. The page used to keep one bubble live across the call, so the next
    /// segment appended to it and the final answer repainted the same box — the commentary showed
    /// for a moment and was gone, while the terminal printed it and a reload drew it.
    #[test]
    fn commentary_beside_a_tool_call_keeps_its_own_row() {
        assert!(
            INDEX_HTML.contains("function sealLive()"),
            "one place that ends a streamed segment"
        );
        // The definition plus both call boundaries: arguments that arrive as deltas, and a call
        // that lands whole. Missing either one is the bug back on half the providers.
        assert_eq!(
            INDEX_HTML.matches("sealLive()").count(),
            3,
            "the definition and the two call boundaries"
        );
        // The sealed bubble keeps its unfinished line: the tail is text, not a cursor, so the seal
        // drops its ownership rather than the span.
        assert!(
            INDEX_HTML.contains("mdTailSpan = null;\n    live = null;"),
            "the tail stays in the segment it belongs to"
        );
    }

    /// `#1020`: the reply's unfinished line is drawn as the delta arrives, not held back until
    /// its newline. `#901` paints completed lines from spans — right for markdown, since half of
    /// `**bold**` is not a bold span — but that made the paint rate proportional to line length:
    /// against a local model writing long paragraphs it was a fraction of a second of silence and
    /// then a whole paragraph at once. The raw delta was on the wire the whole time and the page
    /// threw it away.
    #[test]
    fn the_unfinished_line_is_drawn_as_the_delta_arrives() {
        // The `md` event already carried `text`; the painter has to be given it.
        assert!(
            INDEX_HTML.contains(r"mdTailPaint(live, data.text)"),
            "the raw delta has to reach the painter, or the paint rate is the line rate again"
        );
        // One painter for the open line, and the tail starts where the painted rows stop.
        assert!(
            INDEX_HTML.contains(r"function mdTailPaint("),
            "one painter for the open line"
        );
        assert!(
            INDEX_HTML.contains(r"mdSoFar.lastIndexOf('\n')"),
            "the tail is everything after the last newline, and nothing before it"
        );
        // An open fence swallows the unfinished line, so the tail wears the code font before the
        // closing marker arrives rather than changing shape when it does.
        assert!(
            INDEX_HTML.contains("md-tail-fence"),
            "a fenced tail is drawn as code"
        );
        assert!(
            INDEX_HTML.contains(".msg.md .md-tail-fence {"),
            "and it is styled as code"
        );
        // The definition plus the three boundaries that clear it: the end of a streamed block,
        // a fresh bubble, and the final message. A tool-call turn therefore cannot leave a
        // fragment standing above the call.
        assert_eq!(
            INDEX_HTML.matches("mdTailReset()").count(),
            4,
            "the definition and the three boundaries that clear the tail"
        );
    }

    /// The footer bar reads exactly one event. It has to carry the numbers the terminal line
    /// prints — context fill against the budget, the cache share, first token, wall time, t/s —
    /// so a browser run and a CLI run of the same turn can be compared by eye.
    #[tokio::test]
    async fn the_stats_event_carries_the_numbers_the_footer_prints() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Agent::new(
            Arc::new(Measured),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        );
        let st = Arc::new(authed(Some(Arc::new(agent)), store, "m", None));
        let body = text(
            router(st)
                .oneshot(chat_req(json!({"message": "hi"})))
                .await
                .unwrap(),
        )
        .await;
        assert!(body.contains("event: stats"), "{body}");
        let stats = stats_payload(&body);
        assert_eq!(stats["prompt_tokens"], json!(30000));
        assert_eq!(stats["completion_tokens"], json!(120));
        assert_eq!(stats["cached_tokens"], json!(19000));
        assert_eq!(stats["latency_ms"], json!(2900));
        assert_eq!(
            stats["tokens_per_sec"],
            json!(48.0),
            "120 tokens over the 2.5 s the server timed"
        );
        assert!(
            stats["ttft_ms"].as_u64().unwrap_or(0) >= 20,
            "the client's own first-token time: {}",
            stats["ttft_ms"]
        );
        assert!(
            stats["context_tokens"].as_u64().unwrap() > 0,
            "the assembled prompt is a size, not a placeholder"
        );
        assert_eq!(
            stats["budget_tokens"],
            json!(0),
            "no budget set is 0, and the footer draws that as `ctx <used>` with no denominator"
        );
        // `#264`: what the page prints is `eclipse_core::contextbar`'s answer, not arithmetic done
        // again in JavaScript. With no window stated, the window is not invented — the reading says
        // so in words, exactly as the terminal says it.
        assert_eq!(
            stats["ctx"],
            json!("ctx 30.0K tokens · no budget"),
            "the page's context field is the shared reading: {}",
            stats["ctx"]
        );
        assert_eq!(stats["window_tokens"], json!(0), "nobody stated a window");
        assert_eq!(
            stats["effort"],
            json!("not sent"),
            "this agent has no provider configuration, so nothing is sent — and the label says \
             that rather than naming a level"
        );
        assert_eq!(stats["effort_session"], json!(false), "nothing overrode it");
        assert!(
            !stats["effort_detail"].as_str().unwrap_or("").is_empty(),
            "the long sentence travels for the row's title: {}",
            stats["effort_detail"]
        );
        assert!(
            INDEX_HTML.contains(
                "case 'stats':\n        // A turn in flight is the one row that is current"
            ) && INDEX_HTML.contains("paintLive(data);")
                && INDEX_HTML.contains("if (data.effort) setEffort("),
            "the page has to put the event in the bar, or the numbers go nowhere"
        );
    }

    /// `#264`, the half that was wrong on the dashboard: the bar's end is the model's **window**,
    /// and the compaction threshold is a mark inside it. The old footer divided by the rail — the
    /// only number the event carried — so `ctx 12.3K/279K` claimed a percentage of a number the
    /// model had never been told, and the rail's own share of the window was drawn nowhere.
    #[tokio::test]
    async fn the_context_bar_ends_at_the_window_and_marks_the_threshold_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Agent::new(
            Arc::new(Measured),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        )
        // 328K window, compaction at 85% of it.
        .with_context_policy(0.85, 20, 328_000, 120_000);
        let st = Arc::new(authed(Some(Arc::new(agent)), store, "m", None));
        let body = text(
            router(st)
                .oneshot(chat_req(json!({"message": "hi"})))
                .await
                .unwrap(),
        )
        .await;
        let stats = stats_payload(&body);
        assert_eq!(
            stats["window_tokens"],
            json!(328_000),
            "the window is the end"
        );
        let ctx = stats["ctx"].as_str().unwrap_or_default();
        assert!(
            ctx.starts_with("ctx 30.0K/328K "),
            "the prompt out of the window, not out of the rail: {ctx}"
        );
        assert!(
            ctx.contains('│'),
            "the compaction threshold is a mark inside the bar, not its end: {ctx}"
        );
        assert!(
            ctx.ends_with(" 9%"),
            "the same percentage the CLI prints: {ctx}"
        );
        // The bar's own share of the window is the reading's, so a rail above the window cannot
        // produce a marker: 85% of the *rail* is not a place in the window.
        assert!(!ctx.contains("compacts at"));
    }

    /// The one `stats` event in a chat stream, parsed.
    fn stats_payload(body: &str) -> serde_json::Value {
        let data = body
            .lines()
            .skip_while(|l| *l != "event: stats")
            .nth(1)
            .and_then(|l| l.strip_prefix("data: "))
            .unwrap_or_else(|| panic!("no stats event in {body}"));
        serde_json::from_str(data).unwrap()
    }

    /// A server that reports nothing sends `null`, never `0`: the page draws `--` for a field
    /// that did not arrive, and it cannot tell "nothing" from "zero" if the server invents one.
    #[tokio::test]
    async fn a_silent_server_sends_nulls_and_the_footer_draws_dashes_for_them() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let body = text(
            router(st)
                .oneshot(chat_req(json!({"message": "hi"})))
                .await
                .unwrap(),
        )
        .await;
        for needle in [
            "\"cached_tokens\":null",
            "\"ttft_ms\":null",
            "\"tokens_per_sec\":null",
            "\"prompt_tokens\":null",
        ] {
            assert!(
                body.contains(needle),
                "an unreported field is null, never a made-up number: {needle} in {body}"
            );
        }
        for needle in [
            "id=\"stats\"",
            "const UNKNOWN = '--'",
            // `#264` and `#344`: the context field is the server's own string, and with nothing
            // measured there is no window to fall back to — the page-load one is gone.
            "const ctx = d.ctx || 'ctx --';",
            "'first ' + duration(d.ttft_ms)",
        ] {
            assert!(INDEX_HTML.contains(needle), "the page draws {needle}");
        }
    }

    /// Reasoning and tool-argument fragments are their own events, in the order the turn
    /// produced them: what the model thought, then what it was composing, then its reply.
    /// The dashboard renders them as separate blocks, so the events have to arrive separate.
    #[tokio::test]
    async fn reasoning_and_argument_fragments_are_their_own_events_before_the_reply() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Agent::new(
            Arc::new(ThinksAloud),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        );
        let st = Arc::new(authed(Some(Arc::new(agent)), store, "m", None));
        let body = text(
            router(st)
                .oneshot(chat_req(json!({"message": "hi"})))
                .await
                .unwrap(),
        )
        .await;
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("missing {needle} in {body}"))
        };
        assert!(body.contains("event: reasoning"), "{body}");
        assert!(
            body.contains("data: {\"text\":\"weighing \"}")
                && body.contains("data: {\"text\":\"it\"}"),
            "each reasoning fragment is its own event: {body}"
        );
        assert!(
            body.contains("event: tool_call_delta")
                && body.contains("data: {\"index\":0,\"json\":\"{\\\"path\\\"\"}"),
            "the argument fragment keeps its call index: {body}"
        );
        assert!(
            at("event: reasoning") < at("event: tool_call_delta"),
            "reasoning comes before the call it explains"
        );
        assert!(at("event: tool_call_delta") < at("event: message"));
        // The dashboard has no reasoning panel that could invent one: the page has to handle
        // both events, or the stream is emitted into nothing.
        for handler in [
            "case 'reasoning'",
            "case 'tool_call_delta'",
            "addThinking(",
            "addCall(",
        ] {
            assert!(INDEX_HTML.contains(handler), "the page handles {handler}");
        }
        // Both arrive folded, and a fold that is not a <details> is a fold with no keyboard.
        for rule in ["details.reasoning", "details.tool", "#thinkall"] {
            assert!(INDEX_HTML.contains(rule), "the page styles {rule}");
        }
        assert!(
            INDEX_HTML.contains("function addThinking") && INDEX_HTML.contains("function addCall"),
            "a reload rebuilds the same folds the stream built"
        );
        assert!(
            INDEX_HTML.contains("m.reasoning_content"),
            "a reloaded session shows the reasoning it stored"
        );
    }

    /// `#1611`: a fold announces itself, and only the newest previewable row is open.
    ///
    /// A `<details>` whose marker this page hides for typography is a row nobody knows they can
    /// open — and the page's only other hint was a long user turn's `click to read`, which a
    /// 421-line file never had. Both kinds of fold carry the panel's own caret, and a fold that is
    /// repainted (the thinking header, on every fragment) keeps it.
    #[test]
    fn the_page_marks_its_folds_and_opens_only_the_newest() {
        for needle in [
            "function caretSpan",
            "function syncCaret",
            "caret.textContent = el.open ? '▾' : '▸'",
            "line.append(caretSpan(), mark, face, phrase, verdict, count)",
            "summary.append(caretSpan(), head)",
            "el.addEventListener('toggle', () => syncCaret(el))",
            "function openNewest",
            "openNewest(el);",
            "const DIFF_ROWS = 24;",
            "more.textContent = '▾ ' + (rows.length - DIFF_ROWS) + ' more lines'",
        ] {
            assert!(INDEX_HTML.contains(needle), "the page draws {needle}");
        }
        assert!(
            !INDEX_HTML.contains("body.parentElement.querySelector('summary').textContent"),
            "the thinking header is repainted without erasing its caret"
        );
    }

    /// `#1611`: the placeholder is a clock, and it can die.
    ///
    /// The clock is a character count and elapsed time — never the arguments (`#166` removed the
    /// JSON for a reason, and a count is not a reversal of it). The teardown is the half that was
    /// missing entirely: nulling the pointer left the node standing, so a turn that streamed
    /// arguments and then ended without dispatching that call left `→ working out a tool call…` on
    /// screen forever. That is exactly the `ThinksAloud` shape above.
    #[test]
    fn the_composing_placeholder_counts_and_is_torn_down() {
        for needle in [
            "function composingText",
            "chars · ' + seconds + 's'",
            "composingChars += (data.json || '').length;",
            "function dropComposing",
            "composing.remove();",
            // The write's own content is its own field, never the command block.
            "if (c.preview) el.append(previewBox(c.preview, null));",
            "function notePreview",
        ] {
            assert!(INDEX_HTML.contains(needle), "the page has {needle}");
        }
        assert!(
            !INDEX_HTML.contains("composing.textContent += data.json"),
            "the arguments stay off the screen"
        );
        assert!(
            !INDEX_HTML.contains("thinking = null; composing = null;"),
            "a pointer nulled without removing its node is the placeholder that never dies"
        );
        let calls = INDEX_HTML.matches("dropComposing();").count();
        assert!(
            calls >= 4,
            "every block boundary drops it — endBlocks, delta, md, message: {calls}"
        );
    }

    /// `#1611`: the row does not draw the same content twice.
    ///
    /// A `write_file`'s `arguments` *are* the file, so once the preview is under the row the raw
    /// JSON is that content again — escaped, and one 10 kB line that made the row it belonged to
    /// unreadable. The fold body is kept for every call that has no preview (`shell`'s flags are
    /// how a failed call is understood), which is the `if (!c.preview)` this pins.
    #[test]
    fn a_row_with_a_preview_does_not_also_draw_the_raw_arguments() {
        assert!(
            INDEX_HTML.contains(
                "if (!c.preview) {\n      const body = document.createElement('pre');\n      body.className = 'args';"
            ),
            "the raw arguments are drawn only for a call with no preview"
        );
        assert_eq!(
            INDEX_HTML.matches("body.className = 'args';").count(),
            1,
            "one place appends the fold body"
        );
    }

    /// Emits a reasoning fragment, then a tool-argument fragment, then a plain reply. No
    /// tool call completes, so the run ends with `stop`.
    struct ThinksAloud;

    #[async_trait]
    impl ChatProvider for ThinksAloud {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            unreachable!()
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: eclipse_core::stream::DeltaFn<'_>,
        ) -> CoreResult<Message> {
            on_delta(eclipse_core::stream::Delta::Reasoning("weighing ".into()));
            on_delta(eclipse_core::stream::Delta::Reasoning("it".into()));
            on_delta(eclipse_core::stream::Delta::ToolCallArgs {
                index: 0,
                json: "{\"path\"".into(),
            });
            on_delta(eclipse_core::stream::Delta::Text("done".into()));
            Ok(Message::assistant("done"))
        }
    }

    #[tokio::test]
    async fn context_trimmed_event_reports_the_judgement_pass_and_the_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        for i in 0..3 {
            store
                .append("s", &Message::user(format!("old{i} {}", "y".repeat(400))))
                .unwrap();
            store.append("s", &Message::assistant("ok")).unwrap();
        }
        let agent = Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        )
        .with_context_budget(150)
        .with_judgement(false, std::time::Duration::from_secs(1));
        let st = Arc::new(authed(Some(Arc::new(agent)), store, "m", None));
        let body = text(
            router(st)
                // `s` is the session this store is seeded with — the turn has to continue it for
                // there to be anything to trim.
                .oneshot(chat_req(json!({"message": "hi", "session_id": "s"})))
                .await
                .unwrap(),
        )
        .await;
        assert!(body.contains("event: context_trimmed"), "{body}");
        // The judgement pass is off in this app, and the dashboard says exactly that rather than
        // implying a model wrote something.
        assert!(
            body.contains("\"judgement\":\"off\"")
                && body.contains("\"judgement_bullets\":0")
                && body.contains("\"judgement_error\":null"),
            "{body}"
        );
        assert!(
            body.contains("\"memory\":\"saved\"") && body.contains("\"memory_error\":null"),
            "{body}"
        );
        assert!(
            !body.contains("summarized") && !body.contains("summary_error"),
            "the summary path is gone from the wire too: {body}"
        );
        assert!(body.contains("event: message"));
    }

    /// App whose model asks to write `ws/o.txt` (policy "ask") and then finishes.
    fn approval_app(dir: &std::path::Path, timeout: Duration) -> (Router, Shared) {
        use eclipse_core::config::ToolsConfig;
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        let store = SessionStore::new(dir.join("sessions"));
        let call = Message::assistant_tool_calls(
            None,
            vec![eclipse_core::message::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: eclipse_core::message::FunctionCall {
                    name: "write_file".into(),
                    arguments: r#"{"path":"o.txt","content":"x"}"#.into(),
                },
            }],
        );
        // These tests are about the approval plumbing, not about which calls are worth asking
        // about, so they set a policy that asks rather than relying on the shell's risk list.
        let cfg = ToolsConfig {
            write_file: eclipse_core::config::Policy::Ask,
            ..ToolsConfig::default()
        };
        let agent = Agent::new(
            Scripted::new(vec![call, Message::assistant("finished")]),
            Arc::new(ToolRegistry::from_config(&cfg, dir.join("ws"))),
            store.clone(),
            "sys".into(),
            4,
        );
        let st = Arc::new(
            authed(Some(Arc::new(agent)), store, "m", None).with_approval_timeout(timeout),
        );
        (router(st.clone()), st)
    }

    async fn read_until(
        body: &mut (impl Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin),
        seen: &mut String,
        needle: &str,
    ) {
        while !seen.contains(needle) {
            let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {needle} in {seen}"))
                .unwrap_or_else(|| panic!("stream ended before {needle}: {seen}"))
                .unwrap();
            seen.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    /// Value of the first `"id":"…"` after `event: approval_request`.
    fn request_id(seen: &str) -> String {
        let at = seen.find("event: approval_request").unwrap();
        let data = seen[at..]
            .lines()
            .nth(1)
            .unwrap()
            .trim_start_matches("data: ");
        serde_json::from_str::<serde_json::Value>(data).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The string value of `name` in the first `session` frame of a stream (`#1601`).
    fn field(seen: &str, name: &str) -> String {
        let at = seen.find("event: session").expect("a session frame");
        let data = seen[at..]
            .lines()
            .nth(1)
            .unwrap()
            .trim_start_matches("data: ");
        serde_json::from_str::<serde_json::Value>(data).unwrap()[name]
            .as_str()
            .unwrap_or_else(|| panic!("no {name} in {data}"))
            .to_string()
    }

    /// `#1601`: a page that goes away is not a stop.
    ///
    /// The body is dropped mid-approval — which is exactly what a reload does to it — and the run
    /// has to still be there: addressable by session, replayable from its first frame, and
    /// finishable by a page that never sent the message. `#851` had it the other way, and a reload
    /// silently destroyed the work.
    #[tokio::test]
    async fn a_dropped_page_does_not_stop_the_run_and_the_next_one_replays_it() {
        let dir = tempfile::tempdir().unwrap();
        let (app, st) = approval_app(dir.path(), Duration::from_secs(30));
        let resp = app
            .clone()
            .oneshot(chat_req(json!({ "message": "write it" })))
            .await
            .unwrap();
        let mut body = resp.into_body().into_data_stream();
        let mut seen = String::new();
        read_until(&mut body, &mut seen, "event: approval_request").await;
        let session = field(&seen, "session_id");
        let run = field(&seen, "run_id");
        // The page reloads: the connection closes and nothing else happens.
        drop(body);

        // Nothing running is an answer too, and the one a page that reloads into a quiet session
        // gets: a null run, not a 404 the page would have to read as an error.
        let quiet = app
            .clone()
            .oneshot(get_req("/api/sessions/quiet-session/run", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(quiet.status(), StatusCode::OK);
        let quiet: serde_json::Value = serde_json::from_str(&text(quiet).await).unwrap();
        assert!(quiet["run_id"].is_null(), "{quiet}");
        // An id that is not an id is still refused rather than answered about.
        let refused = app
            .clone()
            .oneshot(get_req("/api/sessions/bad%20id/run", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

        // The run is still the session's live run, and it knows the row its own message took.
        let live = app
            .clone()
            .oneshot(get_req(
                &format!("/api/sessions/{session}/run"),
                "127.0.0.1:8787",
            ))
            .await
            .unwrap();
        let live: serde_json::Value = serde_json::from_str(&text(live).await).unwrap();
        assert_eq!(
            live["run_id"],
            run.as_str(),
            "the run outlived the page that started it: {live}"
        );
        assert_eq!(
            live["start_seq"], 0,
            "a fresh session's own message is row zero: {live}"
        );

        // The page that comes back reads the run from its first frame — the approval card it was
        // never there for included — and then the rest of it, live.
        let back = app
            .clone()
            .oneshot(get_req(
                &format!("/api/runs/{run}/stream?since=0"),
                "127.0.0.1:8787",
            ))
            .await
            .unwrap();
        assert_eq!(back.status(), StatusCode::OK);
        let mut replay = back.into_body().into_data_stream();
        let mut seen = String::new();
        read_until(&mut replay, &mut seen, "event: approval_request").await;
        assert!(
            seen.starts_with("event: session"),
            "the replay starts at the run's first frame: {seen}"
        );
        assert!(
            seen.contains("event: tool_call"),
            "and carries the call that was made while nobody was reading: {seen}"
        );
        // Answering from the new page moves the run on: the approver waits on the run, not on the
        // response that was dropped.
        let id = request_id(&seen);
        app.clone()
            .oneshot(decision_req(&id, json!({ "approved": true })))
            .await
            .unwrap();
        read_until(&mut replay, &mut seen, "event: done").await;
        assert!(
            seen.contains("finished"),
            "the run finished after the reload: {seen}"
        );
        assert!(
            !seen.contains("event: cancelled"),
            "and nothing cancelled it: {seen}"
        );

        // The store has the answer, which is what a page that never reattached reads.
        let rows = st.store.load(&session).unwrap();
        assert!(
            rows.iter()
                .any(|m| m.content.as_deref() == Some("finished")),
            "the answer is stored"
        );
    }

    fn decision_req(id: &str, body: serde_json::Value) -> HttpRequest<Body> {
        HttpRequest::post(format!("/api/approvals/{id}"))
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn run_with_decision(approved: bool) -> (String, bool, usize) {
        let dir = tempfile::tempdir().unwrap();
        let (app, st) = approval_app(dir.path(), Duration::from_secs(30));
        let resp = app
            .clone()
            .oneshot(chat_req(json!({"message": "write it"})))
            .await
            .unwrap();
        let mut body = resp.into_body().into_data_stream();
        let mut seen = String::new();
        read_until(&mut body, &mut seen, "event: approval_request").await;
        read_until(&mut body, &mut seen, "\"tool\":\"write_file\"}").await;
        let id = request_id(&seen);
        // Nothing may have run before the decision.
        assert!(!dir.path().join("ws/o.txt").exists());
        let r = app
            .clone()
            .oneshot(decision_req(&id, json!({"approved": approved})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        while let Some(chunk) = body.next().await {
            seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        }
        // A second answer for the same request is refused.
        let again = app
            .oneshot(decision_req(&id, json!({"approved": true})))
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
        let written = dir.path().join("ws/o.txt").exists();
        (seen, written, st.approvals.len())
    }

    #[tokio::test]
    async fn approving_an_ask_tool_in_the_ui_runs_it() {
        let (events, written, pending) = run_with_decision(true).await;
        assert!(written, "{events}");
        assert!(events.contains(r#""outcome":"approved""#), "{events}");
        assert!(events.contains("event: done") && events.contains("finished"));
        assert_eq!(pending, 0);
        // The card's headline is the server's, in the one vocabulary every surface reads (`#1179`):
        // if this stops travelling, the page falls back to printing the arguments and the card is
        // pointless.
        assert!(
            events.contains(r#""phrase":"Writing o.txt""#),
            "the call's phrase travels with it: {events}"
        );
    }

    #[tokio::test]
    async fn denying_an_ask_tool_in_the_ui_declines_it_and_the_run_continues() {
        let (events, written, pending) = run_with_decision(false).await;
        assert!(!written, "{events}");
        assert!(events.contains(r#""outcome":"denied""#), "{events}");
        assert!(events.contains("declined"), "{events}");
        assert!(events.contains("finished"));
        assert_eq!(pending, 0);
    }

    #[tokio::test]
    async fn unanswered_approval_times_out_declined_and_is_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let (app, st) = approval_app(dir.path(), Duration::from_millis(100));
        let resp = app
            .clone()
            .oneshot(chat_req(json!({"message": "write it"})))
            .await
            .unwrap();
        let events = text(resp).await;
        assert!(events.contains(r#""outcome":"timeout""#), "{events}");
        assert!(events.contains("declined") && events.contains("event: done"));
        assert!(!dir.path().join("ws/o.txt").exists());
        assert_eq!(st.approvals.len(), 0);
        let id = request_id(&events);
        let late = app
            .oneshot(decision_req(&id, json!({"approved": true})))
            .await
            .unwrap();
        assert_eq!(late.status(), StatusCode::NOT_FOUND);
        assert!(!dir.path().join("ws/o.txt").exists());
    }

    /// `#1601`: disconnecting while an approval is pending leaves the run where it was.
    ///
    /// `#851` freed the run — and dropped the approval with it — because nothing could come back
    /// for it. With a frame log it can: the card is still there to answer, and the stop that ends
    /// the run is the Stop button, not the page going away.
    #[tokio::test]
    async fn disconnecting_while_an_approval_is_pending_leaves_it_to_be_answered() {
        let dir = tempfile::tempdir().unwrap();
        let (app, st) = approval_app(dir.path(), Duration::from_secs(60));
        let resp = app
            .clone()
            .oneshot(chat_req(json!({"message": "write it"})))
            .await
            .unwrap();
        let mut body = resp.into_body().into_data_stream();
        let mut seen = String::new();
        read_until(&mut body, &mut seen, "event: approval_request").await;
        let run = field(&seen, "run_id");
        assert_eq!(st.approvals.len(), 1);
        // The page reloads.
        drop(body);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            st.approvals.len(),
            1,
            "the card is still answerable — that is what reattaching is for"
        );
        assert!(
            st.chat_slots.available_permits() < MAX_CONCURRENT_CHATS,
            "and the run still holds its slot"
        );
        assert!(!dir.path().join("ws/o.txt").exists());

        // Stopping it is what ends it, and the card goes with the run.
        let stopped = app.clone().oneshot(cancel_req(&run)).await.unwrap();
        assert_eq!(stopped.status(), StatusCode::OK);
        for _ in 0..100 {
            if st.approvals.len() == 0 && st.chat_slots.available_permits() == MAX_CONCURRENT_CHATS
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(st.approvals.len(), 0);
        assert_eq!(st.chat_slots.available_permits(), MAX_CONCURRENT_CHATS);
        assert!(!dir.path().join("ws/o.txt").exists());
    }

    #[tokio::test]
    async fn approval_endpoint_rejects_bad_ids_and_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let (app, _) = approval_app(dir.path(), Duration::from_secs(1));
        let r = app
            .clone()
            .oneshot(decision_req("deadbeef", json!({"approved": true})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = app
            .clone()
            .oneshot(decision_req("not-hex!", json!({"approved": true})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = app
            .clone()
            .oneshot(decision_req("deadbeef", json!({"approve": true})))
            .await
            .unwrap();
        assert!(r.status().is_client_error());
    }

    /// `#714`, the dashboard's half: the card carries the question and its options, the POST carries
    /// the label, and the tool result the model reads is that label — never a boolean, never an
    /// index.
    #[tokio::test]
    async fn a_question_reaches_the_page_as_a_card_and_the_answer_is_the_words() {
        use eclipse_core::question::Answer;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let app = router(st.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 1,
            events: tx,
        };
        let asked = eclipse_core::question::Asked::parse(&json!({
            "question": "Which crate owns the retry?",
            "options": [
                { "label": "eclipse-core", "description": "the loop's own retries" },
                { "label": "eclipse-gateway" },
            ],
        }))
        .expect("well-formed");
        let answering = tokio::spawn(async move { approver.ask(&asked).await });

        let (id, card) = match rx.recv().await.expect("a question request") {
            Out::QuestionRequest {
                id,
                question,
                options,
                multi,
                ..
            } => {
                let card = json!({ "question": question, "options": options, "multi": multi });
                (id, card)
            }
            _ => panic!("the approver did not ask the page"),
        };
        assert_eq!(card["question"], json!("Which crate owns the retry?"));
        assert_eq!(card["options"][0]["label"], json!("eclipse-core"));
        assert_eq!(
            card["options"][0]["description"],
            json!("the loop's own retries")
        );
        assert_eq!(card["multi"], json!(false));

        // The card's own door: the label, as a string.
        let r = app
            .clone()
            .oneshot(question_req(&id, json!({ "answer": "eclipse-gateway" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            answering.await.unwrap(),
            Answer::Answered(vec!["eclipse-gateway".to_string()]),
            "the model reads the words, not a position"
        );

        // A boolean is not an answer, and neither is an empty post.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 1,
            events: tx,
        };
        let asked = eclipse_core::question::Asked::parse(&json!({
            "question": "Which?",
            "options": [{ "label": "a" }, { "label": "b" }],
        }))
        .unwrap();
        let answering = tokio::spawn(async move { approver.ask(&asked).await });
        let Out::QuestionRequest { id, .. } = rx.recv().await.expect("a request") else {
            panic!("the approver did not ask the page")
        };
        for body in [json!({ "approved": true }), json!({})] {
            let r = app
                .clone()
                .oneshot(question_req(&id, body.clone()))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        // Declining carries the reason, and the model is told what to do instead.
        let r = app
            .clone()
            .oneshot(question_req(&id, json!({ "decline": "not this one" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            answering.await.unwrap(),
            Answer::Declined("not this one".to_string())
        );
    }

    /// `#1223`: a question nobody answers before the fuse ends the run with a decline.
    ///
    /// It deferred instead, which parks the run in `AwaitingApproval` — and the page has no route
    /// to a run that has already paused, so the session was dead until somebody ran
    /// `eclipse approve` from a terminal. An approval that lapses has always been a refusal; the
    /// question now answers the same way, with a sentence that tells the model to proceed on a
    /// stated assumption and name it.
    #[tokio::test]
    async fn an_unanswered_question_lapses_into_a_decline() {
        use eclipse_core::question::Answer;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let st = Arc::new(
            authed(None, store, "m", None).with_approval_timeout(Duration::from_millis(100)),
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 1,
            events: tx,
        };
        let asked = eclipse_core::question::Asked::parse(&json!({ "question": "which crate?", "options": [{ "label": "core" }, { "label": "web" }] }))
            .expect("well-formed");
        assert_eq!(
            approver.ask(&asked).await,
            Answer::Declined("no answer before the deadline".to_string()),
            "a lapsed question is a decline, not a deferral"
        );
        assert_eq!(
            st.questions.lock().len(),
            0,
            "the card is forgotten, so a late answer has nothing to land on"
        );
    }

    fn question_req(id: &str, body: serde_json::Value) -> HttpRequest<Body> {
        HttpRequest::post(format!("/api/questions/{id}"))
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn chat_validates_input_and_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let r = app
            .clone()
            .oneshot(chat_req(json!({"message": "  "})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = app
            .clone()
            .oneshot(chat_req(json!({"message": "x", "session_id": "../x"})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // `#254`: `/bg` is the table's refusal now, not a special case in this handler — a 200
        // with a `notice` whose text says where the verb lives, because a refused command is an
        // answer in the transcript rather than an HTTP error the page has to translate.
        let r = app
            .clone()
            .oneshot(chat_req(json!({"message": "/bg count the files"})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let said = text(r).await;
        assert!(
            said.contains("only in the full-screen interface and the plain REPL"),
            "{said}"
        );

        let r = router(state(dir.path(), false))
            .oneshot(chat_req(json!({"message": "x"})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(text(r).await.contains("base_url"));
    }

    #[tokio::test]
    async fn renamed_sessions_show_their_title() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.store
            .append("s1", &Message::user("first words"))
            .unwrap();
        st.store.rename("s1", "Trip <plan>").unwrap();
        let app = router(st);
        let html = text(
            app.clone()
                .oneshot(get_req("/", "127.0.0.1:1"))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            html.contains("data-id=\"s1\"")
                && html.contains("class=\"name\" title=\"Trip &lt;plan&gt;\">Trip &lt;plan&gt;"),
            "{html}"
        );
        let r = app
            .clone()
            .oneshot(get_req("/api/sessions", "127.0.0.1:1"))
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(v[0]["title"], "Trip <plan>");
        assert_eq!(v[0]["preview"], "first words");
    }

    #[tokio::test]
    async fn search_finds_the_message_and_names_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.store
            .append("s1", &Message::user("the quick brown fox"))
            .unwrap();
        st.store
            .append("s2", &Message::user("nothing here"))
            .unwrap();
        let app = router(st);

        // No query, and a blank one, are both "nothing to look for" — not "everything".
        for path in ["/api/search", "/api/search?q=", "/api/search?q=%20%20"] {
            let r = app
                .clone()
                .oneshot(get_req(path, "127.0.0.1:1"))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{path}");
            assert_eq!(text(r).await.trim(), "[]", "{path}");
        }

        let r = app
            .clone()
            .oneshot(get_req("/api/search?q=brown", "127.0.0.1:1"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = text(r).await;
        assert!(body.contains("\"s1\""), "{body}");
        assert!(
            !body.contains("\"s2\""),
            "only the matching session: {body}"
        );
        assert!(
            body.contains("brown"),
            "the snippet carries the match: {body}"
        );
        assert!(
            body.contains("\"seq\":0"),
            "the hit says where it is: {body}"
        );

        // A word nobody said finds nothing rather than falling over.
        let r = app
            .clone()
            .oneshot(get_req("/api/search?q=zebra", "127.0.0.1:1"))
            .await
            .unwrap();
        assert_eq!(text(r).await.trim(), "[]");
    }

    #[tokio::test]
    async fn search_demands_a_login_like_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), false);
        let app = router(st);
        // No cookie at all: `get_req` would carry a valid one.
        let req = HttpRequest::get("/api/search?q=anything")
            .header("host", "127.0.0.1:1")
            .body(Body::empty())
            .unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    /// `#963`: a picture has one way in and three doors — the picker, a file dropped on the
    /// composer, and the clipboard — so the cap, the accepted types and the chip cannot drift
    /// apart.
    ///
    /// `#1349` widened those doors: a drop now routes by *kind*, so an `.mp3` is transcribed, a
    /// `.md` is read here and a `.pdf` is stored and sent by path, and every door goes through one
    /// `attachFiles`, so a second copy of "what may be attached" cannot reappear beside it.
    #[test]
    fn the_page_attaches_a_picture_from_the_picker_a_drop_and_the_clipboard() {
        assert_eq!(
            INDEX_HTML.matches("async function attachFiles(").count(),
            1,
            "one function owns the routing"
        );
        assert_eq!(
            INDEX_HTML.matches("function kindOf(").count(),
            1,
            "one function decides which door a file takes"
        );
        assert_eq!(
            INDEX_HTML.matches("const PICTURE_MAX_BYTES").count(),
            1,
            "one constant holds the cap"
        );
        for door in [
            "pictureInput.addEventListener('change'",
            "audioInput.addEventListener('change'",
            "attachFile.addEventListener('change'",
            "composerBox.addEventListener('drop'",
            "attachFiles(e.dataTransfer.files)",
        ] {
            assert!(
                INDEX_HTML.contains(door),
                "the attach path opens from {door}"
            );
        }
        // `#1349`: the drop hands every kind to its own door instead of refusing what is not a
        // picture — the sentence a dropped `.mp3` used to get.
        for route in [
            "if (kind === 'image') last = await addPicture(f);",
            "else if (kind === 'audio') last = await addAudio(f);",
            "else if (kind === 'text') last = await addText(f);",
            "const said = await addFile(f, turnFiles);",
        ] {
            assert!(INDEX_HTML.contains(route), "a drop routes: {route}");
        }
        assert!(
            !INDEX_HTML.contains("is not a picture; the drop carries"),
            "a drop no longer answers a document with a type complaint"
        );
        // The picker's own copy of the rules is gone: it calls the one function like the others.
        assert!(
            !INDEX_HTML.contains("attached.push({ kind: 'image', name: f.name"),
            "the picker kept its own copy of the rules"
        );
        // The composer is the drop target, and a drag over it cancels the browser's handling —
        // without that, dropping a PNG opens the picture and the draft is gone.
        for needle in [
            "for (const kind of ['dragenter', 'dragover'])",
            "e.dataTransfer.dropEffect = 'copy'",
            "markDrop(true)",
            "markDrop(false)",
            "if (!composerBox.contains(e.relatedTarget)) markDrop(false)",
        ] {
            assert!(INDEX_HTML.contains(needle), "the drop target has {needle}");
        }
        // A clipboard screenshot has no name at all, and the chip is the only thing that says
        // which picture is on its way.
        assert!(INDEX_HTML.contains("f.name || 'pasted image'"));
        // Text paste is untouched: a sentence still lands at the caret and a big one is a chip.
        assert!(INDEX_HTML.contains("if (!text || fitsInline(text)) return;"));
        assert!(INDEX_HTML.contains("pastes.push({ chip, text });"));
    }

    /// `#964`: the session rail closes, and on a phone it is an overlay rather than a column. The
    /// toggle lives in `main`'s row, because a control inside the thing it hides disappears with
    /// it — the one bug this button cannot have.
    #[test]
    fn the_page_closes_the_session_rail_and_overlays_it_on_a_phone() {
        for needle in [
            "id=\"sessionsrail\"",
            "aria-controls=\"sessionsrail\"",
            "id=\"railtoggle\"",
            "aside#sessionsrail[hidden] { display:none; }",
            "@media (max-width: 719px)",
            "height:100vh; height:100dvh",
            "localStorage.setItem(RAIL_KEY",
            "eclipse.sessionsrail",
            "railBtn.focus()",
        ] {
            assert!(INDEX_HTML.contains(needle), "the rail has {needle}");
        }
        // The overlay, not a column, below the breakpoint.
        let media = INDEX_HTML
            .find("@media (max-width: 719px)")
            .expect("a breakpoint");
        assert!(
            INDEX_HTML[media..].contains("aside#sessionsrail { position:fixed"),
            "below the breakpoint the rail floats over the page"
        );
        // The toggle is served inside the main column: after `<main`, and on the stats row, and not
        // somewhere inside the aside it hides.
        let main_at = INDEX_HTML.find("<main").expect("a main column");
        let row_at = INDEX_HTML.find("id=\"statsrow\"").expect("a stats row");
        let btn_at = INDEX_HTML.find("id=\"railtoggle\"").expect("a toggle");
        assert!(btn_at > main_at, "the toggle is not inside the aside");
        assert!(btn_at > row_at, "the toggle sits on main's own row");
        // Page state, not a route: closing a pane must not put a request on the wire.
        assert!(!INDEX_HTML.contains("'/api/rail"));
        assert!(!INDEX_HTML.contains("'/api/sidebar"));
    }

    /// `#983`: Escape is a document-level key, so the rail's handler sees it wherever it is pressed.
    /// On a wide screen the rail is a column, and Escape belongs to the find bar, the menus and the
    /// attach sheet: the handler must only act on the overlay (#964's phone case).
    #[test]
    fn the_page_leaves_the_rail_alone_when_escape_closes_something_else() {
        let start = INDEX_HTML
            .find("document.addEventListener('keydown', e => {\n      if (e.key !== 'Escape'")
            .expect("the rail's Escape handler");
        let handler = &INDEX_HTML[start..start + 400];
        assert!(
            handler.contains("!narrowRail.matches"),
            "the Escape close is not guarded by the overlay breakpoint: {handler}"
        );
        // The guard is the same fact the tap-outside handler already uses, not a second breakpoint.
        assert!(
            INDEX_HTML.contains("if (rail.hidden || !narrowRail.matches) return;"),
            "the tap-outside handler still checks the viewport"
        );
        // The overlay keeps its way out, focus back on the toggle that closed it.
        assert!(handler.contains("railSet(false);"), "{handler}");
        assert!(handler.contains("railBtn.focus();"), "{handler}");
    }

    /// `#984`: a drop used to read the bytes and only then test the type — a 4 MB `.zip` became a
    /// 5.3 MB data URL before being refused.
    ///
    /// `#1349` removed the refusal itself (a `.zip` is a `file` now, so nothing is turned away for
    /// its type) and kept the rule that mattered: the door is chosen, and every cap is checked,
    /// before a byte is read.
    #[test]
    fn the_page_decides_a_dropped_files_door_before_it_reads_it() {
        let start = INDEX_HTML
            .find("async function attachFiles(")
            .expect("the one routing function");
        let body = &INDEX_HTML[start..];
        let door = body
            .find("const kind = kindOf(f);")
            .expect("the door is chosen first");
        let read = body.find("readDataUrl(f)").expect("the reader");
        assert!(door < read, "the door is chosen before the file is read");

        // Each door refuses by name and size before it reads: a 40 MB video is a sentence, not a
        // 53 MB data URL.
        for door in [
            "async function addPicture(",
            "async function addAudio(",
            "async function addText(",
            "async function addFile(",
        ] {
            let at = INDEX_HTML.find(door).unwrap_or_else(|| panic!("{door}"));
            let tail = &INDEX_HTML[at..(at + 2000).min(INDEX_HTML.len())];
            let cap = tail
                .find("f.size > ")
                .unwrap_or_else(|| panic!("{door} checks the size"));
            let read = tail
                .find("readDataUrl(f)")
                .or_else(|| tail.find("f.text()"))
                .unwrap_or_else(|| panic!("{door} reads"));
            assert!(cap < read, "{door} checks the cap before it reads");
        }
        assert!(INDEX_HTML.contains("attachFiles(e.dataTransfer.files)"));
        // The accepted list is still the one the server enforces.
        assert!(INDEX_HTML.contains(
            "const PICTURE_TYPES = ['image/png', 'image/jpeg', 'image/webp', 'image/gif'];"
        ));
    }

    #[test]
    fn the_page_has_a_cron_pane_that_talks_to_the_cron_routes() {
        for needle in [
            "id=\"cron\"",
            "id=\"cronpane\"",
            "id=\"cronrows\"",
            "id=\"cronform\"",
            "id=\"cr-schedule\"",
        ] {
            assert!(INDEX_HTML.contains(needle), "the pane has {needle}");
        }
        // Every button has a route, and the write carries the token like the rest of the page.
        for route in [
            "'/api/cron'",
            "'/api/cron/' + encodeURIComponent(name) + '/run'",
            "'/api/cron/' + encodeURIComponent(name) + '/enabled'",
            "'/api/cron/' + encodeURIComponent(name) + '/logs?limit=3'",
        ] {
            assert!(INDEX_HTML.contains(route), "the pane calls {route}");
        }
        // A job's own text — its name, its answer, its run body — is written as text, never as
        // markup: `cronrows` and the log body are model- and person-written.
        assert!(!INDEX_HTML.contains("cronRows.innerHTML"));
        assert!(INDEX_HTML.contains("pre.textContent = body.trim()"));
    }

    #[test]
    fn the_page_has_a_find_box_that_draws_hits_as_text() {
        assert!(INDEX_HTML.contains("id=\"find\""), "a box to type in");
        assert!(INDEX_HTML.contains("/api/search?q="), "wired to the route");
        // A snippet is model- and user-written text: it goes in as text, never as markup.
        assert!(INDEX_HTML.contains("snip.textContent ="));
        assert!(
            !INDEX_HTML.contains("list.innerHTML"),
            "no markup is rebuilt from data"
        );
    }

    #[tokio::test]
    async fn search_is_bounded_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        for i in 0..5 {
            st.store
                .append(&format!("s{i}"), &Message::user("repeated needle"))
                .unwrap();
        }
        let app = router(st);
        let r = app
            .clone()
            .oneshot(get_req("/api/search?q=needle&limit=2", "127.0.0.1:1"))
            .await
            .unwrap();
        let body = text(r).await;
        let hits: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 2, "{body}");

        // A silly limit is clamped rather than trusted.
        let r = app
            .clone()
            .oneshot(get_req("/api/search?q=needle&limit=99999", "127.0.0.1:1"))
            .await
            .unwrap();
        let body = text(r).await;
        let hits: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(hits.as_array().unwrap().len() <= 100, "{body}");
    }

    /// `#718`: the same resolver the terminal uses, on the config the issue was written on — one
    /// `base_url` and a `fallback` naming a second route on it is **one** provider with two lanes.
    /// The page used to offer the same model list twice and count it `2`.
    #[tokio::test]
    async fn a_lane_on_one_endpoint_is_one_provider_in_the_page_too() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve_models(&[("small", None), ("big", None)]).await;
        let (_, _) = provider_state(dir.path(), &base, "small");
        let route = |name: &str| {
            let cfg = eclipse_core::config::ProviderConfig {
                base_url: base.clone(),
                model: format!("{name}-model"),
                ..Default::default()
            };
            eclipse_core::runtime::AgentRoute {
                name: name.to_string(),
                label: name.to_string(),
                config: cfg.clone(),
                provider: Arc::new(eclipse_core::provider::OpenAiProvider::new(&cfg).unwrap()),
            }
        };
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Arc::new(
            Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_routes(
                vec![route("default"), route("pc1"), route("aux")],
                eclipse_core::config::ChainSource::Pinned,
            ),
        );
        let app = router(Arc::new(authed(Some(agent), store, "small", None)));
        let r = app
            .oneshot(get_req("/api/providers", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        let rows = v["providers"].as_array().expect("a list");
        assert_eq!(rows.len(), 1, "one address, three lanes: {v}");
        assert_eq!(rows[0]["name"], json!("default"), "{v}");
        assert_eq!(
            rows[0]["label"],
            json!("default"),
            "unnamed: the id is the label"
        );
        assert_eq!(rows[0]["lanes"], json!(["default", "pc1", "aux"]), "{v}");
        assert_eq!(
            v["current"],
            json!("default"),
            "unpinned: the row the next turn goes to"
        );
    }

    /// `#959`: the page offers what the terminal offers. A route declared beside `fallback` is a
    /// provider row here — probed and listed — and pinning it is what `current` then names.
    #[tokio::test]
    async fn a_declared_off_chain_route_is_a_provider_row_in_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve_models(&[("small", None)]).await;
        let off = serve_models(&[("qwen-3.6-35b-a3b", None)]).await;
        let cfg = |url: &str, model: &str| eclipse_core::config::ProviderConfig {
            base_url: url.to_string(),
            model: model.to_string(),
            ..Default::default()
        };
        let main = cfg(&base, "small");
        let off_cfg = cfg(&off, "qwen-3.6-35b-a3b");
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Arc::new(
            Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_routes(
                vec![eclipse_core::runtime::AgentRoute {
                    name: "default".to_string(),
                    label: "default".to_string(),
                    config: main.clone(),
                    provider: Arc::new(eclipse_core::provider::OpenAiProvider::new(&main).unwrap()),
                }],
                eclipse_core::config::ChainSource::Pinned,
            )
            .with_off_chain(vec![eclipse_core::config::NamedRoute {
                name: "ovms".to_string(),
                label: "ovms".to_string(),
                max_parallel: None,
                group: None,
                config: off_cfg.clone(),
            }]),
        );
        let app = router(Arc::new(authed(Some(agent.clone()), store, "small", None)));

        let r = app
            .clone()
            .oneshot(get_req("/api/providers", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        let rows = v["providers"].as_array().expect("a list");
        let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            ["default", "ovms"],
            "the chain, then the route declared beside it: {v}"
        );
        assert_eq!(
            rows[1]["base_url"],
            json!(off),
            "the row carries the address it dials: {v}"
        );
        assert_eq!(
            rows[1]["reachable"],
            json!(true),
            "the stub answers, and the row says so: {v}"
        );
        assert_eq!(v["current"], json!("default"), "nothing is pinned yet: {v}");

        // The pin, made the way a person makes it, moves `current` to the off-chain row.
        agent.set_route(Some("ovms")).expect("ovms is a route");
        let r = app
            .clone()
            .oneshot(get_req("/api/providers", "127.0.0.1:8787"))
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(
            v["current"],
            json!("ovms"),
            "the pinned route is the one in force: {v}"
        );
        let rows = v["providers"].as_array().expect("a list");
        assert_eq!(
            rows[0]["name"],
            json!("ovms"),
            "and it leads, because it is where the next turn goes: {v}"
        );
    }

    /// `#735`: `[provider] name` is published beside the id, and the page sends the id — a click
    /// on the row that says `mmnuc` must reach the route called `default`.
    #[tokio::test]
    async fn a_named_provider_publishes_its_label_beside_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve_models(&[("small", None)]).await;
        let route = |id: &str, label: &str| {
            let cfg = eclipse_core::config::ProviderConfig {
                base_url: base.clone(),
                model: "small".into(),
                ..Default::default()
            };
            eclipse_core::runtime::AgentRoute {
                name: id.to_string(),
                label: label.to_string(),
                config: cfg.clone(),
                provider: Arc::new(eclipse_core::provider::OpenAiProvider::new(&cfg).unwrap()),
            }
        };
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Arc::new(
            Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_routes(
                vec![route("default", "mmnuc")],
                eclipse_core::config::ChainSource::Pinned,
            ),
        );
        let app = router(Arc::new(authed(Some(agent), store, "small", None)));
        let r = app
            .oneshot(get_req("/api/providers", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        let rows = v["providers"].as_array().expect("a list");
        assert_eq!(rows[0]["name"], json!("default"), "what a click sends: {v}");
        assert_eq!(rows[0]["label"], json!("mmnuc"), "what the row says: {v}");
        assert_eq!(v["current"], json!("default"), "the pin is an id: {v}");
    }

    #[tokio::test]
    async fn the_picker_lists_what_the_endpoint_serves_and_names_the_one_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve_models(&[("small", None), ("big", None)]).await;
        let (st, _agent) = provider_state(dir.path(), &base, "small");
        let app = router(st);
        let r = app
            .clone()
            .oneshot(get_req("/api/models", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = text(r).await;
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["models"], json!(["small", "big"]), "{body}");
        assert_eq!(v["model"], "small", "the one the next turn uses: {body}");
        assert_eq!(v["configured"], "small", "{body}");
    }

    /// `#641`: the dashboard's provider step and the terminal's are one resolver — the default route
    /// and every `[[provider.route]]`, in `Agent::route_infos` order — and a pick reaches the wire,
    /// not only the screen.
    #[tokio::test]
    async fn the_provider_step_lists_every_route_and_the_pick_reaches_the_wire() {
        async fn recorder(seen: Arc<Mutex<Vec<serde_json::Value>>>) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = Router::new().route(
                "/v1/chat/completions",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seen = Arc::clone(&seen);
                    async move {
                        seen.lock().unwrap().push(body);
                        Json(json!({
                            "choices": [{"message": {"role": "assistant", "content": "ok"}}]
                        }))
                    }
                }),
            );
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            format!("http://{addr}/v1")
        }

        let dir = tempfile::tempdir().unwrap();
        let main_seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let aux_seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let main = recorder(Arc::clone(&main_seen)).await;
        let aux = recorder(Arc::clone(&aux_seen)).await;

        let route = |name: &str, base: &str, model: &str| {
            let cfg = eclipse_core::config::ProviderConfig {
                base_url: base.to_string(),
                model: model.to_string(),
                ..Default::default()
            };
            let provider = Arc::new(eclipse_core::provider::OpenAiProvider::new(&cfg).unwrap());
            eclipse_core::runtime::AgentRoute {
                name: name.to_string(),
                label: name.to_string(),
                config: cfg,
                provider,
            }
        };
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Arc::new(
            Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_routes(
                vec![
                    route("default", &main, "main-model"),
                    route("aux", &aux, "aux-model"),
                ],
                eclipse_core::config::ChainSource::Pinned,
            ),
        );
        let st = Arc::new(authed(Some(agent.clone()), store, "main-model", None));
        let app = router(st);

        // The step itself: both providers, in the order the terminal's `/model` lists them, with
        // the endpoint and the model each is on.
        let r = app
            .clone()
            .oneshot(get_req("/api/providers", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        let rows = v["providers"].as_array().expect("a list");
        let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["default", "aux"], "{v}");
        assert_eq!(
            v["current"],
            json!("default"),
            "the cursor starts where you are"
        );
        assert_eq!(rows[1]["base_url"], json!(aux), "{v}");
        assert_eq!(
            rows[1]["lanes"],
            json!(["aux"]),
            "one route on that address is one lane: {v}"
        );
        assert_eq!(rows[1]["reachable"], json!(true), "the stub answers: {v}");
        assert_eq!(rows[0]["reachable"], json!(true), "{v}");

        // The pick, through the same endpoint the page posts to.
        let r = app
            .clone()
            .oneshot(model_req(json!({ "model": "aux-model", "route": "aux" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", text(r).await);
        assert_eq!(
            agent.route_infos().first().map(|r| r.name.as_str()),
            Some("aux"),
            "the route moved, not only the model"
        );

        // ...and the next turn's request body lands on that endpoint and not the other.
        agent
            .run(None, "hi", &eclipse_core::tools::DenyAll, &|_| {})
            .await
            .unwrap();
        assert!(
            main_seen.lock().unwrap().is_empty(),
            "the default route was left alone"
        );
        assert_eq!(
            aux_seen.lock().unwrap().len(),
            1,
            "the picked provider answered the turn"
        );
        assert_eq!(
            aux_seen.lock().unwrap()[0]["model"],
            json!("aux-model"),
            "and the model on the wire is the one from that route"
        );
    }

    #[tokio::test]
    async fn choosing_a_model_changes_the_next_turn_and_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        // A port nothing listens on: a switch must not need the endpoint to answer, because the
        // name is checked against the configuration, not against the network.
        let (st, agent) = provider_state(dir.path(), "http://127.0.0.1:9/v1", "configured");
        let app = router(st);
        let r = app
            .clone()
            .oneshot(model_req(json!({ "model": "picked" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = text(r).await;
        assert!(body.contains("\"model\":\"picked\""), "{body}");
        assert_eq!(agent.model().as_deref(), Some("picked"));

        // The header is re-rendered from the agent, not from the startup string.
        let page = text(
            app.clone()
                .oneshot(get_req("/", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        // `#238`: the choice is on the stats row's button now, as the bare name.
        assert!(
            page.contains(">picked</button>") || page.contains(">picked\n"),
            "the model button follows the choice: {page:.0}"
        );

        // Going back is a null, and the runtime choice is gone rather than replaced by a copy of
        // the configured name.
        let r = app
            .clone()
            .oneshot(model_req(json!({ "model": null })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(agent.model().as_deref(), Some("configured"));
        assert!(dir.path().join("sessions").exists(), "state untouched");

        // Nothing was written to a config file: this is a runtime choice only.
        assert!(!dir.path().join("config.toml").exists());
    }

    #[tokio::test]
    async fn a_body_that_names_no_model_is_refused_rather_than_read_as_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let (st, agent) = provider_state(dir.path(), "http://127.0.0.1:9/v1", "configured");
        let app = router(st);
        for body in [json!({}), json!({ "model": "   " }), json!({ "model": "" })] {
            let r = app.clone().oneshot(model_req(body.clone())).await.unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        assert_eq!(agent.model().as_deref(), Some("configured"));
    }

    #[tokio::test]
    async fn a_model_cannot_be_picked_on_an_agent_with_no_provider_configuration() {
        let dir = tempfile::tempdir().unwrap();
        // `state()` builds the agent with a canned provider and no `ProviderConfig`, which is
        // what tests use for the rest of the page; switching has nothing to check a name against.
        let app = router(state(dir.path(), true));
        let r = app
            .clone()
            .oneshot(model_req(json!({ "model": "picked" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(
            text(r)
                .await
                .contains("not built from a provider configuration"),
            "the reason says what is missing"
        );
    }

    #[tokio::test]
    async fn an_endpoint_that_cannot_be_reached_says_so_instead_of_listing_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (st, _agent) = provider_state(dir.path(), "http://127.0.0.1:9/v1", "m");
        let app = router(st);
        let r = app
            .clone()
            .oneshot(get_req("/api/models", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        let body = text(r).await;
        assert!(body.contains("\"error\""), "{body}");
    }

    /// A verb needs no model: a dashboard started without a provider still answers `/help`, and
    /// `/model` says the dashboard has no provider rather than the handler refusing the request
    /// with a 503 before the line is even parsed. Found by running the real binary against a config
    /// with no `provider.base_url`, which is a state `config init` leaves behind.
    #[tokio::test]
    async fn a_command_needs_no_provider() {
        let dir = tempfile::tempdir().unwrap();
        // `false`: the state this helper builds has no agent at all.
        let app = router(state(dir.path(), false));

        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/help"})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events[0].1["kind"], json!("command"), "{events:?}");
        assert!(events[0].1["text"].as_str().unwrap().contains("/settings"));

        // A verb that does need one refuses in its own words, with the reason in it.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/model"})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events[0].1["kind"], json!("refusal"));
        assert!(events[0].1["text"]
            .as_str()
            .unwrap()
            .contains("provider.base_url"));

        // A prompt still cannot run: prose is the agent's, and there is no agent.
        let r = app
            .clone()
            .oneshot(chat_req(json!({"message": "hello"})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// The SSE body of a command's answer, as `(event, json)` pairs.
    async fn notices(resp: Response) -> Vec<(String, serde_json::Value)> {
        let body = text(resp).await;
        let mut out = Vec::new();
        for block in body.split("\n\n") {
            let mut event = "message".to_string();
            let mut data = String::new();
            for line in block.split('\n') {
                if let Some(rest) = line.strip_prefix("event:") {
                    event = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data.push_str(rest.trim());
                }
            }
            if !data.is_empty() {
                out.push((event, serde_json::from_str(&data).unwrap_or_default()));
            }
        }
        out
    }

    /// `#283`: there is no `!command` in the browser, and the composer says so rather than passing
    /// the line on. A forwarded `!ls` would be a prompt the model could answer by calling `shell` —
    /// the person would then approve a command they believed they had already typed.
    #[tokio::test]
    async fn a_bang_line_is_refused_and_nothing_runs() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = eclipse_core::config::ProviderConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "m".into(),
            ..Default::default()
        };
        let (st, _agent) = agent_state(dir.path(), cfg, Default::default());
        let app = router(st);

        for line in ["!ls", "  !rm -rf /", "!!echo hi"] {
            let events = notices(
                app.clone()
                    .oneshot(chat_req(json!({ "message": line })))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(events.len(), 2, "{line}: {events:?}");
            assert_eq!(events[0].0, "notice", "{line}");
            assert_eq!(events[0].1["kind"], json!("refusal"), "{line}: {events:?}");
            let said = events[0].1["text"].as_str().unwrap();
            assert!(said.contains("terminal and nowhere else"), "{line}: {said}");
            // `#813`: this state has no terminal drawn, so the sentence names the key that
            // would give it one rather than a button that is not on the row.
            assert!(
                said.contains("web.terminal = true"),
                "{line}: the key is named when no pane is drawn: {said}"
            );
            // No run, no session, no provider: the stream is the refusal and the return to idle.
            assert_eq!(events[1].0, "done", "{line}: the composer returns to idle");
            assert!(
                !events
                    .iter()
                    .any(|(kind, _)| kind == "session" || kind == "error"),
                "{line}: nothing was started"
            );
        }

        // The rule is the terminal's: only a leading bang. A trailing one is prose, and prose still
        // reaches the model — which, against this fixture's dead provider, is a run that fails
        // inside the stream rather than a refusal from the composer.
        let r = app
            .clone()
            .oneshot(chat_req(json!({ "message": "fix the bug!" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "a message is a message");
        let events = notices(r).await;
        assert!(
            !events
                .iter()
                .any(|(_, data)| data["kind"] == json!("refusal")),
            "prose is not refused by the bang rule: {events:?}"
        );
    }

    /// `#254`: a line the table serves for the dashboard is executed by the server, and its result
    /// is a row — not a turn. `Unknown` prose still reaches the model; a `/` word that is not a
    /// command is refused, exactly as the terminal refuses it.
    #[tokio::test]
    async fn the_composer_speaks_the_table_and_a_command_is_a_row() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = eclipse_core::config::ProviderConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "m".into(),
            ..Default::default()
        };
        let (st, agent) = agent_state(dir.path(), cfg, Default::default());
        let app = router(st);

        // `/help` prints the table for this front: the verbs, and no `!command` line, because the
        // dashboard has no bang.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/help"})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].0, "notice");
        assert_eq!(events[1].0, "done", "the composer returns to idle");
        let help = events[0].1["text"].as_str().unwrap();
        assert_eq!(events[0].1["kind"], json!("command"));
        assert!(help.contains("/reasoning"), "{help}");
        assert!(!help.contains("!command"), "no bang in a browser: {help}");
        assert!(
            !help.contains("/resume"),
            "a terminal-only verb is not in this list: {help}"
        );

        // `/reasoning` reads the dial; `/reasoning high` turns it, and the dial is the one the
        // strip and the submenu read.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/reasoning"})))
                .await
                .unwrap(),
        )
        .await;
        assert!(events[0].1["text"]
            .as_str()
            .unwrap()
            .contains("effort: medium"));
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/reasoning high"})))
                .await
                .unwrap(),
        )
        .await;
        assert!(events[0].1["text"]
            .as_str()
            .unwrap()
            .contains("effort: high"));
        assert_eq!(agent.reasoning().effort(), Some("high".to_string()));

        // A level this route cannot take is refused in the policy's words, in the transcript.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/reasoning none"})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events[0].1["kind"], json!("refusal"));
        assert!(events[0].1["text"]
            .as_str()
            .unwrap()
            .contains("this route takes"));

        // A terminal-only verb says where it lives instead of becoming a question for the model.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/resume"})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events[0].1["kind"], json!("refusal"));
        assert!(events[0].1["text"]
            .as_str()
            .unwrap()
            .contains("only in the full-screen interface"));

        // `/bg` used to be a hardcoded refusal in this handler; it is the table's refusal now.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/bg write me a poem"})))
                .await
                .unwrap(),
        )
        .await;
        assert!(events[0].1["text"]
            .as_str()
            .unwrap()
            .contains("only in the full-screen interface and the plain REPL"));

        // A word the table does not know is a refusal, not prose — the terminal's own sentence.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/nope"})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events[0].1["kind"], json!("refusal"));
        assert_eq!(events[0].1["text"], json!("unknown command; try /help"));

        // `/new` is a promise plus a flag the page acts on.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/new"})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events[0].1["clear_session"], json!(true));
    }

    /// `#285`: the dashboard owns `/yolo` now, and it earns it by being visible — the answer names
    /// the state, the page paints it from the server's flag, and with it on a tool call runs with no
    /// card at all. What must not happen is the old thing: cards off with nothing on screen saying so.
    #[tokio::test]
    async fn yolo_in_the_dashboard_is_a_switch_the_page_can_show() {
        use eclipse_core::approvals::{Decision, Pending};
        use eclipse_core::tools::Approver;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[provider]\nbase_url = \"http://h:1/v1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let cfg = eclipse_core::config::ProviderConfig {
            base_url: "http://h:1/v1".into(),
            model: "m".into(),
            ..Default::default()
        };
        let (st, _agent) = agent_state(dir.path(), cfg, Default::default());
        let st = match Arc::try_unwrap(st) {
            Ok(st) => Arc::new(st.with_config_path(Some(dir.path().join("config.toml")), None)),
            Err(_) => panic!("a state built here is not shared yet"),
        };
        let app = router(st.clone());

        // Off to begin with, and the page says nothing: the chip is in the markup, hidden.
        assert!(!st.yolo.on());
        // Rendered through the same handler the route uses, without the host/auth plumbing the
        // router needs: what is under test is the markup the server paints, not the door.
        let Html(html) = index(
            State(st.clone()),
            HeaderMap::new(),
            Query(BootQuery { session: None }),
        )
        .await;
        assert!(
            html.contains("id=\"yolo\""),
            "the chip exists: {html:.4000}"
        );
        assert!(
            html.contains("id=\"yolo\" hidden"),
            "and it is hidden while approvals are on: {html:.4000}"
        );

        // `/yolo` turns it on, in `Yolo::apply`'s words, and the answer carries the new state.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/yolo"})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events[0].1["kind"], json!("command"));
        let said = events[0].1["text"].as_str().unwrap();
        assert!(said.contains("approvals: auto"), "{said}");
        assert!(
            said.contains("config.toml"),
            "the promise is still there: {said}"
        );
        assert_eq!(
            events[0].1["yolo"],
            json!(true),
            "the page learns the state"
        );

        // The page now renders it visible, because the server is what it asks.
        let Html(html) = index(
            State(st.clone()),
            HeaderMap::new(),
            Query(BootQuery { session: None }),
        )
        .await;
        assert!(
            !html.contains("id=\"yolo\" hidden"),
            "a reload shows a mode that is still in force: {html:.4000}"
        );

        // And a call that would have parked runs instead: no card, no event, counted.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 1,
            events: tx,
        };
        let call = Pending {
            call_id: "c1".into(),
            tool: "shell".into(),
            summary: "echo hi".into(),
            args: "{}".into(),
            facts: Vec::new(),
        };
        let decision = approver.decide(&call).await;
        assert!(
            matches!(decision, Decision::Allow),
            "with yolo on the call runs: {decision:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "and nothing was sent to the browser to click"
        );
        assert_eq!(
            st.unasked.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the count is the honest part"
        );
        assert!(st.approvals.lock().is_empty(), "nothing left waiting");

        // `/yolo off` puts the cards back and the chip away, and the count is reported.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/yolo off"})))
                .await
                .unwrap(),
        )
        .await;
        let said = events[0].1["text"].as_str().unwrap();
        assert!(said.contains("approvals: ask"), "{said}");
        assert!(
            said.contains("1 tool call"),
            "the count rides along: {said}"
        );
        assert_eq!(events[0].1["yolo"], json!(false));

        // Off means the card comes back: the approver parks and sends the request.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 2,
            events: tx,
        };
        let call = Pending {
            call_id: "c2".into(),
            tool: "shell".into(),
            summary: "echo hi".into(),
            args: "{}".into(),
            facts: Vec::new(),
        };
        let asked = tokio::spawn(async move { approver.decide(&call).await });
        // It emits the request and waits; answer it the way the page does.
        let id = match rx.recv().await.expect("an approval request") {
            Out::ApprovalRequest { id, .. } => id,
            // Everything else means the approver did not park the call, which is the failure.
            Out::Event(_) | Out::Done | Out::Cancelled | Out::Failed(_) => {
                panic!("the approver did not ask before running the call")
            }
            Out::ApprovalResolved { .. } => {
                panic!("the approval resolved before it was sent")
            }
            Out::QuestionRequest { .. } | Out::QuestionResolved { .. } => {
                panic!("an approval test saw a question")
            }
        };
        assert_eq!(
            st.unasked.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "a parked call is not an unasked one"
        );
        // The page's own door: POST /api/approvals/:id lands in this same map.
        let sender = st
            .approvals
            .lock()
            .remove(&id)
            .expect("the pending call")
            .decide;
        let _ = sender.send(Approval::Once);
        assert!(
            matches!(asked.await.unwrap(), Decision::Allow),
            "an explicit yes is still an allow"
        );
    }

    /// `#1607`: `Allow <tool> for this run` answers this call, the next one, and dies with the run.
    #[tokio::test]
    async fn allow_for_run_answers_this_call_and_the_next_without_a_card() {
        use eclipse_core::approvals::{Decision, Pending};
        use eclipse_core::tools::Approver;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[provider]\nbase_url = \"http://h:1/v1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let cfg = eclipse_core::config::ProviderConfig {
            base_url: "http://h:1/v1".into(),
            model: "m".into(),
            ..Default::default()
        };
        let (st, _agent) = agent_state(dir.path(), cfg, Default::default());
        let st = match Arc::try_unwrap(st) {
            Ok(st) => Arc::new(st.with_config_path(Some(dir.path().join("config.toml")), None)),
            Err(_) => panic!("a state built here is not shared yet"),
        };
        let call = |id: &str, tool: &str| Pending {
            call_id: id.into(),
            tool: tool.into(),
            summary: format!("{tool} index.html"),
            args: "{}".into(),
            facts: Vec::new(),
        };

        // The first call parks, and the page is sent the card.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 41,
            events: tx,
        };
        let asked = tokio::spawn(async move { approver.decide(&call("c1", "patch")).await });
        let id = match rx.recv().await.expect("an approval request") {
            Out::ApprovalRequest { id, .. } => id,
            _ => panic!("the approver did not ask before running the call"),
        };
        assert!(st.approvals.resolve(&id, Approval::ForRun));
        assert!(
            matches!(asked.await.unwrap(), Decision::Allow),
            "the click runs this call"
        );

        // The next call of that tool in the same run: allowed, and nothing is sent to the page.
        // Bounded, because the failure mode is a card nobody can answer from a test — a hang.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 41,
            events: tx,
        };
        let fast = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            approver.decide(&call("c2", "patch")),
        )
        .await;
        assert!(
            matches!(fast, Ok(Decision::Allow)),
            "a tool the run was allowed is not asked again: {fast:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "a tool the run allowed does not put a second card on screen"
        );
        assert!(
            approver.allowed("patch"),
            "and the gate reports it, which is what the judge asks"
        );

        // A different tool is a different question.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 41,
            events: tx,
        };
        let asked = tokio::spawn(async move { approver.decide(&call("c3", "shell")).await });
        let id = match rx
            .recv()
            .await
            .expect("an approval request for the other tool")
        {
            Out::ApprovalRequest { id, .. } => id,
            _ => panic!("a tool the run was not allowed must still ask"),
        };
        assert!(st.approvals.resolve(&id, Approval::Deny));
        assert!(
            matches!(asked.await.unwrap(), Decision::Deny(_)),
            "and a refusal is still a refusal"
        );

        // The run ends, and the answer goes with it: the same tool asks again next turn.
        st.approvals.forget_run(41);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = WebApprover {
            state: st.clone(),
            run: 41,
            events: tx,
        };
        let asked = tokio::spawn(async move { approver.decide(&call("c4", "patch")).await });
        let id = match rx.recv().await.expect("the next run must ask again") {
            Out::ApprovalRequest { id, .. } => id,
            _ => panic!("a standing answer outlived the run it was given for"),
        };
        assert!(st.approvals.resolve(&id, Approval::Once));
        assert!(matches!(asked.await.unwrap(), Decision::Allow));
    }

    /// `#1607`: the card's three answers over the wire, and the one field that carries the third.
    #[test]
    fn the_card_offers_all_three_answers() {
        let once: Decision = serde_json::from_value(json!({ "approved": true })).unwrap();
        assert_eq!(once.answer(), Approval::Once, "an older page still works");
        let run: Decision =
            serde_json::from_value(json!({ "approved": true, "allow_for_run": true })).unwrap();
        assert_eq!(run.answer(), Approval::ForRun);
        let no: Decision =
            serde_json::from_value(json!({ "approved": false, "allow_for_run": true })).unwrap();
        assert_eq!(no.answer(), Approval::Deny, "a refusal is a refusal");
        // And the page draws and posts it.
        assert!(
            INDEX_HTML.contains("'Allow ' + d.tool + ' for this run'"),
            "the middle answer is drawn"
        );
        assert!(
            INDEX_HTML.contains("allow_for_run: !!allowForRun"),
            "and posted as its own field"
        );
        assert!(
            INDEX_HTML.contains("allow_run: 'Allowed for this run'"),
            "and the card says which answer it was"
        );
    }

    /// The verbs that change something go through the same function their route does — one
    /// implementation, so a line in the composer and a click in a panel cannot disagree.
    #[tokio::test]
    async fn a_verb_and_its_route_are_one_implementation() {
        use eclipse_core::config::ProviderConfig;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[provider]\nbase_url = \"http://h:1/v1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let cfg = ProviderConfig {
            base_url: "http://h:1/v1".into(),
            model: "m".into(),
            ..Default::default()
        };
        let (st, agent) = agent_state(dir.path(), cfg, Default::default());
        let st = match Arc::try_unwrap(st) {
            Ok(st) => Arc::new(st.with_config_path(Some(path.clone()), None)),
            Err(_) => panic!("a state built here is not shared yet"),
        };
        let app = router(st);

        // `/reasoning low` in the composer, then the picker's own `GET /api/reasoning`.
        let _ = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/reasoning low"})))
                .await
                .unwrap(),
        )
        .await;
        let body = json_body(
            app.clone()
                .oneshot(get_req("/api/reasoning", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            body["effort"],
            json!("low"),
            "the route sees the command's pick"
        );

        // `/set` writes the file through `apply_setting`, and `GET /api/settings` reads it back.
        let _ = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/set provider.model other"})))
                .await
                .unwrap(),
        )
        .await;
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("model = \"other\""),
            "the file is the store: {text}"
        );
        let body = json_body(
            app.clone()
                .oneshot(get_req("/api/settings", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let row = body["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["key"] == json!("provider.model"))
            .expect("the key");
        assert_eq!(row["value"], json!("\"other\""));

        // `/model` with no argument is a read-out of what is in force, not a switch.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/model"})))
                .await
                .unwrap(),
        )
        .await;
        assert!(events[0].1["text"]
            .as_str()
            .unwrap()
            .contains("configured:"));
        let _ = agent;
    }

    /// A dashboard whose agent has this provider configuration, and — when given — these plugins,
    /// so a route can be a manifest rather than a built-in.
    fn agent_state(
        dir: &std::path::Path,
        cfg: eclipse_core::config::ProviderConfig,
        plugins: eclipse_core::plugins::Plugins,
    ) -> (Shared, Arc<Agent>) {
        let store = SessionStore::new(dir.join("sessions"));
        let agent = Arc::new(
            Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_provider_config(cfg)
            .with_plugins(plugins),
        );
        (
            Arc::new(authed(Some(agent.clone()), store, "m", None)),
            agent,
        )
    }

    fn reasoning_req(body: serde_json::Value) -> HttpRequest<Body> {
        HttpRequest::post("/api/reasoning")
            .header("host", "127.0.0.1:8787")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
            .header(CSRF_HEADER, TEST_CSRF)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// The reply as JSON: these routes answer with the state a page renders, so a test reads the
    /// fields rather than substrings of a body.
    async fn json_body(resp: Response) -> serde_json::Value {
        serde_json::from_str(&text(resp).await).expect("a JSON reply")
    }

    /// `#275`: the words a person is offered are the route's own, not a union of every level this
    /// build knows. `openai` has four rungs and no off switch — `reasoning_effort: "none"` is a
    /// 400 there — `llamacpp` has three and `none`, a manifest that declares nothing offers
    /// nothing but says so, and the level in force is the shipped default from `#276`.
    #[tokio::test]
    async fn the_submenu_is_served_the_levels_this_route_takes() {
        use eclipse_core::config::ProviderConfig;

        let dir = tempfile::tempdir().unwrap();
        let openai = ProviderConfig {
            base_url: "http://h:1/v1".into(),
            model: "m".into(),
            ..Default::default()
        };
        let (st, _agent) = agent_state(dir.path(), openai, Default::default());
        let body = json_body(
            router(st)
                .oneshot(get_req("/api/reasoning", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            body["levels"],
            json!(["minimal", "low", "medium", "high"]),
            "four rungs, and no off switch to offer"
        );
        assert_eq!(
            body["effort"],
            json!("medium"),
            "the shipped default is what an unconfigured install reasons at"
        );
        assert_eq!(body["effort_default"], json!(true));
        assert_eq!(body["effort_session"], json!(false));
        assert!(
            body["configured"].is_null(),
            "the file sets nothing: {}",
            body["configured"]
        );
        assert_eq!(
            body["described"]["high"],
            json!("sends high"),
            "each row quotes the policy, so a clamp is visible before the click"
        );
        // `openai` has no off switch, and says so rather than letting a switch press into a 400.
        assert_eq!(body["off_word"], json!(null), "no off to offer");
        assert!(
            body["off_why"]
                .as_str()
                .unwrap_or_default()
                .contains("no off switch"),
            "and the switch's title carries the reason: {}",
            body["off_why"]
        );

        // llamacpp: `minimal` is mapped, not a rung, so it is not offered; `none` is its off
        // switch, so it is.
        let dir = tempfile::tempdir().unwrap();
        let llama = ProviderConfig {
            base_url: "http://h:1/v1".into(),
            model: "mmnuc/inkling-2-mini".into(),
            profile: Some("llamacpp".into()),
            ..Default::default()
        };
        let (st, _agent) = agent_state(dir.path(), llama, Default::default());
        let body = json_body(
            router(st)
                .oneshot(get_req("/api/reasoning", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body["levels"], json!(["low", "medium", "high", "none"]));
        assert_eq!(
            body["described"]["none"],
            json!("sends none"),
            "the off switch is named as the wire takes it"
        );
        // `#293`: the switch asks for `none` and the policy turns that into whatever this route
        // actually takes — the page never spells the wire shape.
        assert_eq!(
            body["off_word"],
            json!("none"),
            "this route declares an off, so the switch is live"
        );
        assert_eq!(body["off_why"], json!(""));

        // A profile that declares no reasoning at all: no rows, and the note carries the reason
        // instead of six dead words.
        let dir = tempfile::tempdir().unwrap();
        let plugins_dir = dir.path().join("plugins").join("provider-profile-bare");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("plugin.toml"),
            "name = \"provider-profile-bare\"\nversion = \"0.1.0\"\napi = 1\n\
             description = \"a profile that declares no reasoning control\"\n\n\
             [[provider_profile]]\nname = \"bare\"\n",
        )
        .unwrap();
        let loaded = eclipse_core::plugins::load(&[dir.path().join("plugins")], &[]);
        let bare = ProviderConfig {
            base_url: "http://h:1/v1".into(),
            model: "m".into(),
            profile: Some("bare".into()),
            ..Default::default()
        };
        let (st, _agent) = agent_state(dir.path(), bare, loaded);
        let body = json_body(
            router(st)
                .oneshot(get_req("/api/reasoning", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            body["levels"],
            json!([]),
            "nothing to offer is the honest list for this backend"
        );
        assert!(
            body["note"]
                .as_str()
                .unwrap_or_default()
                .contains("declares no reasoning control"),
            "and the menu says why: {}",
            body["note"]
        );
    }

    /// `#275`: a click changes the level the *next request body* carries, and nothing else about
    /// the request. Two identical prompts against a stub endpoint, one at `low` and one at `high`,
    /// the way `provider.rs`'s dial tests do it — this is the end-to-end version of that.
    #[tokio::test]
    async fn a_pick_changes_the_next_request_body_and_nothing_else() {
        use eclipse_core::config::ProviderConfig;

        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorder = {
            let seen = Arc::clone(&seen);
            Router::new().route(
                "/v1/chat/completions",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seen = Arc::clone(&seen);
                    async move {
                        seen.lock().unwrap().push(body);
                        Json(json!({
                            "choices": [{"message": {"role": "assistant", "content": "ok"}}]
                        }))
                    }
                }),
            )
        };
        tokio::spawn(async move {
            let _ = axum::serve(listener, recorder).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = ProviderConfig {
            base_url: format!("http://{addr}/v1"),
            model: "m".into(),
            stream: false,
            retry_base_delay_ms: 20,
            ..Default::default()
        };
        let (st, agent) = agent_state(dir.path(), cfg, Default::default());
        let app = router(st);
        // A runtime model choice is the path that rebuilds a provider from the configuration —
        // the one a run uses — so the two turns below really go over the socket.
        let r = app
            .clone()
            .oneshot(model_req(json!({ "model": "m" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        for level in ["low", "high"] {
            let r = app
                .clone()
                .oneshot(reasoning_req(json!({ "level": level })))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{level}");
            let body = json_body(r).await;
            assert_eq!(body["effort"], json!(level));
            assert_eq!(body["effort_session"], json!(true), "and it says why");

            let r = app
                .clone()
                .oneshot(chat_req(json!({ "message": "same prompt" })))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            let _ = text(r).await; // drain the turn, so the request has certainly been made
        }

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "one request per turn: {seen:?}");
        assert_eq!(seen[0]["reasoning_effort"], json!("low"), "{:?}", seen[0]);
        assert_eq!(seen[1]["reasoning_effort"], json!("high"), "{:?}", seen[1]);
        // The rest of the two bodies is identical: a pick moves one field, not the request.
        let strip = |mut body: serde_json::Value| {
            body.as_object_mut().unwrap().remove("reasoning_effort");
            body
        };
        assert_eq!(
            strip(seen[0].clone()),
            strip(seen[1].clone()),
            "two identical prompts, and only the level differs"
        );
        assert!(agent.reasoning().overridden(), "a session dial, not a file");
    }

    /// `#293`: the off switch reaches the wire as *this route* spells it. Picking the off word is
    /// what the switch does, and the request body afterwards carries what the policy resolved it
    /// to — `reasoning_effort: "none"` on llamacpp — not a sentinel the page made up.
    #[tokio::test]
    async fn the_off_switch_reaches_the_wire_as_this_route_spells_it() {
        use eclipse_core::config::ProviderConfig;

        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorder = {
            let seen = Arc::clone(&seen);
            Router::new().route(
                "/v1/chat/completions",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seen = Arc::clone(&seen);
                    async move {
                        seen.lock().unwrap().push(body);
                        Json(json!({
                            "choices": [{"message": {"role": "assistant", "content": "ok"}}]
                        }))
                    }
                }),
            )
        };
        tokio::spawn(async move {
            let _ = axum::serve(listener, recorder).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = ProviderConfig {
            base_url: format!("http://{addr}/v1"),
            model: "mmnuc/inkling-2-mini".into(),
            profile: Some("llamacpp".into()),
            stream: false,
            retry_base_delay_ms: 20,
            ..Default::default()
        };
        let (st, agent) = agent_state(dir.path(), cfg, Default::default());
        let app = router(st);
        let r = app
            .clone()
            .oneshot(model_req(json!({ "model": "mmnuc/inkling-2-mini" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // On, then the switch's off.
        for level in ["high", "none"] {
            let r = app
                .clone()
                .oneshot(reasoning_req(json!({ "level": level })))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{level}");
        }
        let r = app
            .clone()
            .oneshot(chat_req(json!({ "message": "same prompt" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let _ = text(r).await;

        let first = seen.lock().unwrap().clone();
        assert_eq!(first.len(), 1, "one request for the turn: {first:?}");
        assert_eq!(
            first[0]["reasoning_effort"],
            json!("none"),
            "the off is the policy's own word on this wire: {:?}",
            first[0]
        );
        assert!(agent.reasoning().overridden(), "still a session dial");

        // `#278`: `omit` is not a level, it is the absence of the field — accepted on every route,
        // including the ones that would refuse `none`, and the body afterwards has no key at all.
        let r = app
            .clone()
            .oneshot(reasoning_req(json!({ "level": "omit" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "omit on the route with a dial");
        let r = app
            .clone()
            .oneshot(chat_req(json!({ "message": "now quiet" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let _ = text(r).await;
        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "one request per turn: {bodies:?}");
        assert!(
            bodies[1].get("reasoning_effort").is_none(),
            "asked for no field, and none is sent: {:?}",
            bodies[1]
        );

        // A route with no off switch refuses the flip instead of sending a level it would 400 on,
        // and the body afterwards is the one the file named.
        let dir = tempfile::tempdir().unwrap();
        let openai = ProviderConfig {
            base_url: format!("http://{addr}/v1"),
            model: "m".into(),
            stream: false,
            retry_base_delay_ms: 20,
            ..Default::default()
        };
        let (st, _agent) = agent_state(dir.path(), openai, Default::default());
        let app = router(st);
        let r = app
            .clone()
            .oneshot(reasoning_req(json!({ "level": "none" })))
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "there is no off to ask for on this route"
        );
        let why = text(r).await;
        assert!(why.contains("not a level this backend takes"), "{why}");

        // ...but `omit` is not that flip: nothing is sent, so there is nothing to refuse.
        let r = app
            .clone()
            .oneshot(reasoning_req(json!({ "level": "omit" })))
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::OK,
            "a route with no off switch can still be told to send nothing"
        );
    }

    /// `#293`, the page's half. The row is a switch in every state, the levels are drawn from the
    /// route's vocabulary with the off word removed (it is the switch now), and the row no longer
    /// folds anything — `#thinkall` keeps that job.
    #[test]
    fn the_reasoning_row_is_a_switch_and_never_a_renamed_verb() {
        for verb in ["show reasoning", "hide reasoning"] {
            assert!(
                !INDEX_HTML.contains(verb),
                "the row is not a phrase that changes {verb:?}"
            );
        }
        assert!(
            INDEX_HTML.contains("switchRow('Reasoning'"),
            "one row, labelled with the setting"
        );
        assert!(
            INDEX_HTML.contains("b.setAttribute('role', 'switch')")
                && INDEX_HTML.contains("b.setAttribute('aria-checked'"),
            "a switch with a state on the control, so Up/Down still reaches it"
        );
        // Off asks the route for its own off word; on asks for a level the route is offering.
        assert!(
            INDEX_HTML.contains("pickEffort(isOff ? restore : offWord)"),
            "the flip posts the route's off word, never a sentinel"
        );
        assert!(
            INDEX_HTML.contains("onClick: offWord ?"),
            "a route with no off gets a switch with no handler"
        );
        assert!(
            INDEX_HTML.contains("if (word === offWord) continue;"),
            "the off word is not also a level row: one dial, one control"
        );
        // The switch is not the transcript's fold control.
        let submenu = INDEX_HTML
            .split("function renderReasoning(")
            .nth(1)
            .and_then(|rest| rest.split("async function showReasoning(").next())
            .expect("the submenu's renderer");
        assert!(
            !submenu.contains("setThinking"),
            "the menu row must not fold a single block: {submenu:.0}"
        );
        assert!(
            INDEX_HTML.contains("id=\"thinkall\""),
            "the fold control is where it was"
        );
    }

    /// `#1631`: the switch is drawn inside `#models`, whose row rule is `#models button` — an id
    /// selector, so it beat `.switchrow`'s `display:flex`. The row went back to a block, `span.track`
    /// stayed inline, a browser ignores width and height on an inline box, and the switch painted as
    /// a bare 12 px knob in its own colour — `--bg` on, `--dim` off — with no pill behind it. Both
    /// states looked wrong for one reason: the track that carries the state was never drawn. The
    /// rule that fixes it has to name the menu as well as the class, or it loses the same fight.
    #[test]
    fn the_reasoning_switch_keeps_its_track_inside_the_model_menu() {
        let styles = INDEX_HTML.split("</style>").next().unwrap_or_default();
        assert!(
            styles.contains("#models button {"),
            "the menu's row rule is what the switch has to out-weigh"
        );
        let rule = styles
            .split("#models .switchrow")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("a .switchrow rule that names the menu as well as the class");
        assert!(
            rule.contains("display:flex"),
            "the row is a flex row here, or the track collapses: {rule:?}"
        );
        assert!(
            rule.contains("justify-content:space-between"),
            "the label and the track are the two ends of the row: {rule:?}"
        );
    }

    /// `#275`: a pick is a fact about this dashboard run. The file is byte-identical afterwards
    /// and the settings page still reports what the file says — the durable path is that page,
    /// and it takes effect on the next start.
    #[tokio::test]
    async fn a_pick_never_writes_the_config_file() {
        use eclipse_core::config::ProviderConfig;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[provider]\nbase_url = \"http://h:1/v1\"\nmodel = \"m\"\nreasoning_effort = \"low\"\n",
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let cfg = ProviderConfig {
            base_url: "http://h:1/v1".into(),
            model: "m".into(),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        let (st, agent) = agent_state(dir.path(), cfg, Default::default());
        let st = match Arc::try_unwrap(st) {
            Ok(st) => Arc::new(st.with_config_path(Some(path.clone()), None)),
            Err(_) => panic!("a state built here is not shared yet"),
        };
        let app = router(st);

        let body = json_body(
            app.clone()
                .oneshot(reasoning_req(json!({ "level": "high" })))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body["effort"], json!("high"));
        assert_eq!(
            body["configured"],
            json!("low"),
            "the row that goes back to the file says what it would go back to"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "a click is not a `config set`"
        );
        assert_eq!(
            agent.reasoning().configured(),
            Some("low".to_string()),
            "the agent still holds the file's level underneath"
        );

        // And the settings page still reports the file, unchanged.
        let body = json_body(
            app.clone()
                .oneshot(get_req("/api/settings", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let rows = body["settings"]
            .as_array()
            .unwrap_or_else(|| panic!("the settings page answers rows: {body}"));
        let row = rows
            .iter()
            .find(|r| r["key"] == json!("provider.reasoning_effort"))
            .expect("the key is on the settings page");
        assert_eq!(
            row["value"],
            json!("\"low\""),
            "the page reports the file, not the dashboard's dial"
        );
    }

    /// `#275` done-when: `null` is "back to the file", and a level this route cannot take is
    /// refused with the sentence the policy already writes — not accepted and quietly dropped.
    #[tokio::test]
    async fn default_goes_back_to_the_file_and_a_level_the_route_lacks_is_refused() {
        use eclipse_core::config::ProviderConfig;

        let dir = tempfile::tempdir().unwrap();
        let cfg = ProviderConfig {
            base_url: "http://h:1/v1".into(),
            model: "m".into(),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        let (st, agent) = agent_state(dir.path(), cfg, Default::default());
        let app = router(st);

        let body = json_body(
            app.clone()
                .oneshot(reasoning_req(json!({ "level": "high" })))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body["effort_session"], json!(true));

        // `null` clears the override: the file is in charge again.
        let body = json_body(
            app.clone()
                .oneshot(reasoning_req(json!({ "level": null })))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body["effort"], json!("low"));
        assert_eq!(body["effort_session"], json!(false));
        assert!(!agent.reasoning().overridden());

        // `none` is not a level this endpoint takes: `openai` has no off switch, and inventing
        // one is the 400 the policy exists to prevent.
        let r = app
            .clone()
            .oneshot(reasoning_req(json!({ "level": "none" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let said = text(r).await;
        assert!(
            said.contains("not sent") && said.contains("this route takes"),
            "the refusal is the policy's sentence plus the vocabulary: {said}"
        );
        assert!(!agent.reasoning().overridden(), "a refusal changes nothing");

        // A body with no `level` at all is a mistake, not a reset.
        let r = app.clone().oneshot(reasoning_req(json!({}))).await.unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_pick_moves_the_context_window_to_the_new_model() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve_models(&[("small", Some(4_096)), ("big", Some(131_072))]).await;
        let (st, agent) = provider_state(dir.path(), &base, "small");
        assert_eq!(agent.context_window(), 0, "nothing probed yet");
        let app = router(st);
        let r = app
            .clone()
            .oneshot(model_req(json!({ "model": "big" })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        // The re-probe runs in the background so a slow endpoint cannot hold the click; give it a
        // moment and then read the rail it decided.
        for _ in 0..100 {
            if agent.context_window() == 131_072 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "the window still reads {} after a pick",
            agent.context_window()
        );
    }

    /// The pane says which session is being read. The sidebar scrolls away from the row that was
    /// clicked, so "which session am I in" cannot be answered by looking at the list — and the name
    /// there is the same `title` the store keeps, so a rename or a name that lands after the first
    /// turn shows up without another route.
    #[test]
    fn the_pane_names_the_session_that_is_open() {
        assert!(
            INDEX_HTML.contains("id=\"openname\"") && INDEX_HTML.contains("id=\"openid\""),
            "a name and its id, above the transcript"
        );
        let script = INDEX_HTML.split("<script>").nth(1).unwrap_or_default();
        assert!(
            script.contains("row.querySelector('.name')"),
            "the name is read off the row the list already drew, not fetched again"
        );
        assert!(
            script.contains("showOpen(parked)"),
            "and it follows every rebuild of the list, naming the row the list may not be showing \
             (#345: the section holding the open session can be closed)"
        );
        assert!(
            INDEX_HTML.contains("#open[hidden] { display:none; }"),
            "an empty bar takes no height"
        );
    }

    /// `#240`: the sidebar's half of the flag. The filter is a checkbox that re-asks the server,
    /// the row menu carries the two words, and an archived row is marked and not the danger one.
    #[test]
    fn the_page_has_the_archive_filter_and_the_row_menu_word() {
        assert!(
            INDEX_HTML.contains("id=\"showarchived\""),
            "the filter exists"
        );
        assert!(
            INDEX_HTML.contains("?archived=1"),
            "and it is the server's list with the filed rows back in it"
        );
        assert!(
            INDEX_HTML.contains("li.dataset.archived"),
            "a row says whether it is filed away"
        );
        assert!(
            INDEX_HTML.contains("data-archived=\""),
            "and the first paint says so too"
        );
        assert!(
            INDEX_HTML.contains("'archive'") && INDEX_HTML.contains("'unarchive'"),
            "the menu offers the write and its undo"
        );
        assert!(
            INDEX_HTML.contains("add('Archived', archived)"),
            "filed rows get their own heading, not a date bucket"
        );
        // The menu row is not the `.danger` one: delete still is, and archive says what it keeps.
        assert!(INDEX_HTML.contains("out of the list, still in the find box"));
        assert!(
            INDEX_HTML.contains("'delete the transcript, its title and its memory', 'danger'"),
            "delete is still the only irreversible row"
        );
    }

    /// `#813`: the terminal is a drawer at the bottom of the chat column, behind a button beside the
    /// folder's.
    ///
    /// Three things are the issue rather than decoration and each is asserted here: the button is
    /// the row's last control and sits immediately after the workspace pane's; the pane is the chat
    /// column's last child, so opening it *moves* the composer up instead of covering it; and closed
    /// it is zero height, which is the layout the page had before this issue to the pixel.
    #[test]
    fn the_terminal_is_a_drawer_below_the_composer() {
        let files = INDEX_HTML
            .find("id=\"filesbtn\"")
            .expect("the folder button");
        let term = INDEX_HTML
            .find("id=\"termbtn\"")
            .expect("the terminal button");
        assert!(term > files, "the terminal's button is after the folder's");
        for (attr, why) in [
            ("aria-controls=\"terminal\"", "it names the pane it opens"),
            ("aria-expanded=\"false\"", "the first paint is closed"),
            ("aria-label=\"the terminal\"", "a glyph needs a name"),
        ] {
            let button = &INDEX_HTML[term..INDEX_HTML.len().min(term + 400)];
            assert!(
                button.contains(attr),
                "the terminal button has no {why}: {button:.200}"
            );
        }
        assert!(
            INDEX_HTML.contains("your shell in the workspace (Ctrl+Shift+`)"),
            "the shortcut left the title"
        );

        // The pane is main's last child: after the composer, so it takes height from the transcript
        // and the chat and composer move up rather than being covered.
        let pane = INDEX_HTML
            .find("id=\"terminal\"")
            .expect("the terminal pane is on the page");
        let form = INDEX_HTML.rfind("</form>").expect("the composer closes");
        let main = INDEX_HTML.rfind("</main>").expect("main closes");
        assert!(pane > form, "the pane is below the composer");
        assert!(pane < main, "the pane is inside the chat column");

        // Closed is nothing at all; open is half the column, and it slides.
        assert!(
            INDEX_HTML.contains("#terminal { flex:0 0 auto; height:0;"),
            "a closed terminal must take no height, or the page is not the page it was"
        );
        assert!(
            INDEX_HTML.contains("#terminal.open { height:50%; }"),
            "the drawer is the chat column's half, not a window of its own"
        );
        assert!(
            INDEX_HTML.contains("transition:height .18s ease"),
            "it slides up rather than snapping"
        );

        // The renderer is vendored and deferred: the page's own script is inline and runs while the
        // document parses, so `Terminal` may only be touched from a handler.
        assert!(
            INDEX_HTML.contains("<script defer src=\"/static/terminal/xterm.js\"></script>")
                && INDEX_HTML
                    .contains("<script defer src=\"/static/terminal/addon-fit.js\"></script>"),
            "the renderer is not loaded the way the page needs it"
        );
        assert!(
            INDEX_HTML.contains("href=\"/static/terminal/xterm.css\""),
            "the emulator's own stylesheet is missing"
        );
    }

    /// `#1010`: the workspace toggle is the row's last control, and it is the rail toggle's shape.
    ///
    /// It sat between `effort` and the model, so a pane switch read as a third setting in a row of
    /// settings, and it was the one control on that row the browser drew itself: a raw user-agent
    /// button, a word wide, a hair taller than the pills beside it.
    #[test]
    fn the_workspace_toggle_is_the_rows_last_control_and_is_drawn_like_the_rails() {
        let files = INDEX_HTML
            .find("id=\"filesbtn\"")
            .expect("the workspace toggle is on the page");
        for after in ["id=\"model\"", "id=\"models\""] {
            assert!(
                files > INDEX_HTML.find(after).unwrap(),
                "the pane toggle comes before {after}: a switch between the settings"
            );
        }
        // A glyph has no words, so the words move: an accessible name, and the shortcut in the title.
        assert!(
            !INDEX_HTML.contains(">files</button>"),
            "the button still carries a text node"
        );
        assert!(
            INDEX_HTML.contains("aria-label=\"the workspace pane\""),
            "a glyph with no accessible name is a button a screen reader cannot describe"
        );
        assert!(
            INDEX_HTML.contains("the workspace the agent writes into (Ctrl+Shift+F)"),
            "the shortcut left the title"
        );
        // An explicit fill would freeze the glyph's colour; `currentColor` lets the one
        // `[aria-expanded="true"]` rule turn it accent with no second rule.
        assert!(INDEX_HTML.contains("fill=\"none\""), "the glyph has a fill");
        assert!(
            INDEX_HTML.contains("stroke=\"currentColor\""),
            "the glyph does not take the button's colour"
        );
        assert!(
            INDEX_HTML
                .contains("#filesbtn[aria-expanded=\"true\"], #termbtn[aria-expanded=\"true\"] {"),
            "both pane toggles take the accent while their pane is open"
        );
        assert!(
            INDEX_HTML.contains("{ color:var(--accent); }"),
            "the open pane is no longer the accent colour"
        );
        // The pane toggles are one control in three places — `#813` put the terminal's beside the
        // folder's — so one rule, one height, one colour, and the same accent while open.
        assert!(
            INDEX_HTML.contains("#railtoggle, #filesbtn, #termbtn {"),
            "the pane toggles no longer share a rule, so they can drift apart"
        );
        // The menu belongs to the pill, not to the row's edge.
        assert!(
            !INDEX_HTML.contains("#models { position:absolute; right:20px"),
            "the menu is still anchored to the row's right edge, which is the toggle's now"
        );
        assert!(
            INDEX_HTML.contains("#modelwrap { position:relative;"),
            "nothing carries the position the menu hangs from"
        );
        // The row itself is unchanged in every other way.
        assert!(
            INDEX_HTML.contains("#statsrow #stats { flex:1;"),
            "the stats column stopped taking the free space"
        );
    }

    #[test]
    fn the_page_has_a_model_picker_wired_to_its_routes() {
        assert!(INDEX_HTML.contains("id=\"model\""), "the label is a button");
        assert!(INDEX_HTML.contains("/api/models"), "asked for the list");
        // #641: the provider step comes before the list, from the endpoint the terminal reads, and
        // its pick carries the route as well as the model — a model name alone cannot say where.
        let providers_at = INDEX_HTML
            .find("/api/providers")
            .expect("the page asks which providers there are");
        let list_at = INDEX_HTML
            .find("async function loadModels")
            .expect("and then lists that provider's models");
        assert!(
            providers_at < list_at,
            "the provider step is drawn before the model list"
        );
        assert!(
            INDEX_HTML.contains("body.route = route"),
            "the pick names the route it came from"
        );
        assert!(
            INDEX_HTML.contains("'/api/model'"),
            "and tells the server a choice"
        );
        // A model name is endpoint- and config-written text; rows are built as text, never markup.
        assert!(INDEX_HTML.contains("b.textContent = text"));
        assert!(!INDEX_HTML.contains("innerHTML"));
        // The settings window goes through the same rules: `/api/settings` both ways, rows as text.
        assert!(
            INDEX_HTML.contains("/api/settings"),
            "the catalogue is asked for"
        );
        assert!(
            INDEX_HTML.contains("name.textContent = row.key"),
            "a key is text, not markup"
        );
        assert!(
            INDEX_HTML.contains("about.textContent = row.about"),
            "a description is text too — it comes from the catalogue"
        );
    }

    /// `#731`: the provider row closed the menu it was drawn in. A row's click handler emptied
    /// `#modellist`, which detached the very `<button>` the click was still bubbling through, so
    /// the document-level dismissal saw a target in neither the panel nor the page, shut the menu
    /// and bumped `modelSeq` — and the fetch's answer was dropped by its own guard. Three parts,
    /// and the page is wrong if any one of them comes back: an outside click on a node this page
    /// has already replaced is not an outside click, no row handler empties the list it lives in,
    /// and a failed `/api/models` says so rather than looking like a menu that never answered.
    #[test]
    fn a_provider_row_does_not_close_the_menu_it_was_drawn_in() {
        let html = INDEX_HTML;

        // 1. The dismissal ignores a target the page has already replaced, and it decides that
        //    before it decides the click was outside the panel.
        let dismissal = html
            .split("models.contains(e.target) || modelLabel.contains(e.target)")
            .next()
            .expect("the document-level dismissal that shuts the menu");
        let just_before = &dismissal[dismissal.len().saturating_sub(240)..];
        assert!(
            just_before.contains("if (!document.contains(e.target)) return;"),
            "the dismissal returns on a detached target before it tests the panel: {just_before}"
        );

        // 2. Neither handler empties the list it is drawn in before its first await.
        for name in ["loadModels", "openModels"] {
            let body = function_body(html, name).unwrap_or_else(|| panic!("{name} is missing"));
            let first_await = body
                .find("await ")
                .unwrap_or_else(|| panic!("{name} awaits something: {body}"));
            let before = &body[..first_await];
            assert!(
                !before.contains("modelList.textContent = ''"),
                "{name} empties #modellist before its first await, which detaches the row that \
                 was clicked while its click is still bubbling (#731): {before}"
            );
        }

        // The wipe still happens, one task later: the click has finished by then, and `modelSeq`
        // still decides whether the redraw is the newest one.
        let redraw = function_body(html, "redrawAfterClick")
            .expect("the one place a row's own redraw clears its list");
        let timer = redraw
            .find("setTimeout(")
            .unwrap_or_else(|| panic!("the redraw waits for the click to finish: {redraw}"));
        let wipe = redraw
            .find("modelList.textContent = ''")
            .unwrap_or_else(|| panic!("the redraw replaces the list: {redraw}"));
        assert!(
            timer < wipe,
            "the list is emptied inside the deferred task, not before it: {redraw}"
        );

        // 3. The two navigation rows still exist and still go where they say.
        assert!(
            html.contains("modelRow('‹ providers', 'dim', openModels)"),
            "a model list still offers the way back to the providers"
        );
        let open = function_body(html, "openModels").expect("openModels");
        assert!(
            open.contains("() => loadModels(p.name, current, label)"),
            "a provider row asks for that provider's models: {open}"
        );

        // 4. A failed answer writes `#modelnote`, so a closed-looking menu cannot be mistaken for
        //    one that never answered.
        let load = function_body(html, "loadModels").expect("loadModels");
        assert!(
            load.contains("modelNote.textContent = data.error || ('HTTP ' + r.status)"),
            "a refused /api/models says which refusal it was: {load}"
        );
        assert!(
            load.contains("modelNote.textContent = String(e)"),
            "a fetch that throws says so too: {load}"
        );
    }

    /// `#282`: the menu is the table, served. The reply is `COMMANDS` filtered to `Front::Web`,
    /// compared against the table rather than against a list written here — a second list is the
    /// drift this route exists to prevent.
    #[tokio::test]
    async fn the_commands_route_is_the_table() {
        use eclipse_core::commands::{Args, Front, COMMANDS};

        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let body = json_body(
            app.oneshot(get_req("/api/commands", "127.0.0.1:1"))
                .await
                .unwrap(),
        )
        .await;
        let served: Vec<&str> = body["commands"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|r| r["name"].as_str().expect("a name"))
            .collect();
        let expected: Vec<&str> = COMMANDS
            .iter()
            .filter(|c| c.serves(Front::Web))
            .map(|c| c.name)
            .collect();
        assert_eq!(served, expected, "the route is the table, in table order");
        assert!(
            !served.contains(&"/resume"),
            "a terminal-only verb is not offered: {served:?}"
        );

        // Every field the menu draws comes from the table, including the spelling of an argument.
        for row in body["commands"].as_array().unwrap() {
            let name = row["name"].as_str().unwrap();
            let command = COMMANDS.iter().find(|c| c.name == name).unwrap();
            assert_eq!(row["label"], json!(command.label()));
            assert_eq!(row["help"], json!(command.help));
            assert_eq!(row["aliases"], json!(command.aliases));
            assert_eq!(row["takes_arg"], json!(command.args.takes()));
            match command.args {
                Args::Shown(args) => assert_eq!(row["args"], json!(args)),
                Args::None | Args::Unshown => assert_eq!(row["args"], serde_json::Value::Null),
            }
        }
        // `/set` is the one row that shows its shape, so the menu can teach the syntax it needs.
        let set = body["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == json!("/set"))
            .expect("/set");
        assert_eq!(set["label"], json!("/set <key> <value>"));
    }

    /// `#282`: the page fetches the menu and owns no command names of its own — the `const EFFORTS`
    /// lesson from `#275`, applied to a list that is longer and easier to copy.
    #[test]
    fn the_command_menu_is_the_servers_list_not_the_pages() {
        use eclipse_core::commands::{Front, COMMANDS};

        assert!(
            INDEX_HTML.contains("fetch('/api/commands')"),
            "the menu asks the server"
        );
        for c in COMMANDS.iter().filter(|c| c.serves(Front::Web)) {
            for quoted in [format!("'{}'", c.name), format!("\"{}\"", c.name)] {
                assert!(
                    !INDEX_HTML.contains(&quoted),
                    "the page spells {} — the menu must come from the table",
                    c.name
                );
            }
        }
        // The keys the issue names, and Escape leaving the line alone.
        for key in ["ArrowDown", "ArrowUp", "'Tab'", "'Escape'"] {
            assert!(
                INDEX_HTML.contains(key),
                "{key} is handled: the menu owns {key}"
            );
        }
        assert!(INDEX_HTML.contains("role=\"listbox\""));
        assert!(INDEX_HTML.contains("aria-activedescendant"));
    }

    /// `#267`: the settings button opens a dialog, and every row it draws is built from the reply —
    /// the control from `kind`, a select's options from `choices`, the sentence from `about`, the
    /// "reset" button from `is_default`. No key is named in this file, so the window cannot drift
    /// from the catalogue the way the old `prompt` did.
    #[test]
    fn the_settings_window_draws_its_rows_from_the_catalogue() {
        use eclipse_core::commands::COMMANDS;

        assert!(
            INDEX_HTML.contains("<dialog id=\"settingswindow\""),
            "a dialog, not a box in the sidebar"
        );
        assert!(INDEX_HTML.contains("setWin.showModal()"));
        assert!(
            INDEX_HTML.contains("for (const choice of row.choices)"),
            "a select's options are the server's words"
        );
        assert!(
            INDEX_HTML.contains("row.kind === 'bool'"),
            "a boolean is a toggle, chosen by kind"
        );
        assert!(
            INDEX_HTML.contains("send(null)"),
            "reset is a null, which the route reads as \"comment the line out\""
        );
        for key in [
            "provider.model",
            "agent.max_iterations",
            "tools.shell",
            "web.port",
            "cli.approval",
        ] {
            assert!(
                !INDEX_HTML.contains(key),
                "the page spells {key} — the rows must come from the catalogue"
            );
        }
        // Nothing here is a config key by accident, and the command table is unrelated but nearby:
        // this catches a stray copy-paste that would otherwise pass the loop above.
        assert!(COMMANDS.iter().any(|c| c.name == "/settings"));
    }

    /// `#297`: the window's frame is a size, not a maximum. A dialog that grows for `all` and
    /// shrinks for a section with six rows reads as a page reload every time a section is picked,
    /// and the fix is two properties the page cannot drift out of without this test saying so.
    #[test]
    fn the_settings_window_keeps_its_frame_whatever_section_is_picked() {
        assert!(
            INDEX_HTML.contains("height:min(760px, 84vh)"),
            "the dialog states a height rather than a maximum, so it cannot be as small as its rows"
        );
        assert!(
            INDEX_HTML.contains("#settingswindow[open] { display:flex; flex-direction:column; }"),
            "and the body is a column that fills it — `[open]`, or the dialog would draw closed"
        );
        assert!(
            INDEX_HTML.contains("scrollbar-gutter:stable"),
            "the rows pane reserves its scrollbar, so picking a long section does not shift the text"
        );
        assert!(
            !INDEX_HTML.contains("max-height:62vh"),
            "the old cap is what let the window collapse: the rows pane scrolls instead"
        );
        // The four things a row says, on two lines rather than four: the provenance rides the
        // control's line, pushed right.
        assert!(
            INDEX_HTML.contains("ctl.appendChild(where)"),
            "`now: …` is on the control's line, not a fourth line under it"
        );
        // A boolean reads as a state without reading the key: a track with a knob, and the state
        // word beside it.
        assert!(
            INDEX_HTML.contains("setAttribute('role', 'switch')"),
            "a boolean is a switch, not a button shaped like `set`"
        );
        assert!(
            INDEX_HTML.contains(".srow .switch[aria-checked=\"true\"] .track"),
            "and the switch has a drawn on-state"
        );
        // Section prose and section order arrive from the server (`about_group`, `section_order`);
        // the old hardcoded `SET_SECTION_ABOUT` table is gone.
        assert!(
            !INDEX_HTML.contains("SET_SECTION_ABOUT"),
            "section prose comes from the server, not a second map in the page"
        );
        assert!(
            INDEX_HTML.contains("row.about_group"),
            "each section renders the server's `about_group` sentence"
        );
        assert!(
            INDEX_HTML.contains("section_order"),
            "the rail orders sections from the server's `section_order`"
        );
    }

    #[test]
    fn the_providers_view_draws_its_cards_from_the_route_surface() {
        assert!(
            INDEX_HTML.contains("fetch('/api/routes')"),
            "the providers view asks `/api/routes`"
        );
        assert!(
            INDEX_HTML.contains("for (const route of routes)"),
            "the view iterates the server's route list"
        );
        assert!(
            INDEX_HTML.contains("buildRouteCard(route, roleLabelByKey)"),
            "one card is built per route from the answer"
        );
        assert!(
            INDEX_HTML.contains("route.api_key_status"),
            "key status comes from the server, never the key"
        );
        assert!(
            INDEX_HTML.contains("route.in_chain"),
            "each card reports whether the route is in the fallback chain"
        );
        assert!(
            INDEX_HTML.contains("route.deletable")
                && INDEX_HTML.contains("referenced_by")
                && INDEX_HTML.contains("?detach=true"),
            "delete confirmation lives in the page and handles 409 referenced_by with detach"
        );
        for literal in [
            "'openai'",
            "\"openai\"",
            "'custom'",
            "\"custom\"",
            "ollama-cloud",
            "llamacpp",
            "'fallback'",
            "\"fallback\"",
            "'aux'",
            "\"aux\"",
            "approver",
            "'delegate'",
            "\"delegate\"",
            "vision.route",
            "audio.transcribe",
            "audio.speak",
            "flares.routes",
            "'cloud'",
            "'mmnuc'",
        ] {
            assert!(
                !INDEX_HTML.contains(literal),
                "the page spells {literal} — routes, profiles and roles come from `/api/routes`"
            );
        }
    }

    #[test]
    fn the_provider_form_tests_before_it_saves() {
        assert!(
            INDEX_HTML.contains("post('/api/routes/test', body)"),
            "the test button probes `/api/routes/test` with the form's current values"
        );
        assert!(
            INDEX_HTML.contains("testBtn.disabled = true"),
            "the test button disables itself while the probe runs"
        );
        assert!(
            INDEX_HTML.contains("post('/api/routes', body)"),
            "adding a provider posts to `/api/routes`"
        );
        assert!(
            INDEX_HTML
                .contains("write('PUT', '/api/routes/' + encodeURIComponent(editing.name), body)"),
            "editing a provider puts to `/api/routes/:name`"
        );
        assert!(
            INDEX_HTML.contains("fName.readOnly = true"),
            "name is read-only on edit because the server refuses renames"
        );
        assert!(
            INDEX_HTML.contains("configure a provider")
                && INDEX_HTML.contains("openSettings({ view: 'routes', openAdd: true })"),
            "first run offers a button that opens the add-provider form"
        );
    }

    #[test]
    fn a_role_names_the_route_it_fills_without_the_page_knowing_which_role_it_is() {
        assert!(
            INDEX_HTML.contains("routeData.roles.items"),
            "roles come from the server's ordered array"
        );
        assert!(
            INDEX_HTML.contains("for (const role of roleItems)"),
            "the roles card iterates the server's array"
        );
        assert!(
            INDEX_HTML.contains("role.kind === 'many'"),
            "multi-route vs single-route controls are chosen from `role.kind`"
        );
        assert!(
            INDEX_HTML.contains("body[role.key]"),
            "saving builds the payload from each item's server key"
        );
        assert!(
            INDEX_HTML.contains("write('PUT', '/api/routes/roles', body)"),
            "saving roles posts once to `PUT /api/routes/roles`"
        );
    }

    #[test]
    fn an_unset_setting_is_a_placeholder_not_a_value() {
        assert!(
            INDEX_HTML.contains("input.placeholder = '(not set)'"),
            "an absent value goes into `placeholder`"
        );
        assert!(
            INDEX_HTML.contains("input.value = '';"),
            "an absent value leaves the input's `value` empty"
        );
        assert!(
            !INDEX_HTML.contains("input.value = '(not set)'"),
            "`(not set)` is never written into `value`"
        );
        assert!(
            INDEX_HTML.contains("row.kind === 'bool' && row.optional"),
            "optional booleans render as three-state controls"
        );
        assert!(
            INDEX_HTML.contains("Array.isArray(row.words) && row.words.length > 0"),
            "rows with non-numeric `words` render as text boxes instead of number inputs"
        );
    }

    #[test]
    fn the_restart_pill_reads_the_servers_word() {
        assert!(
            INDEX_HTML.contains("row.applies && row.applies !== 'next run'"),
            "the pill compares `row.applies` rather than a hardcoded English restart phrase"
        );
        assert!(
            INDEX_HTML.contains("when.textContent = row.applies"),
            "the pill renders the server's own words"
        );
        for stale in [
            "restart the dashboard",
            "needs a dashboard restart",
            "restart the background process",
        ] {
            assert!(
                !INDEX_HTML.contains(stale),
                "the page spells {stale:?} — the restart pill reads `row.applies` from the server"
            );
        }
    }

    /// `#239`: what the `+` menu attaches is folded into the turn's text, and the block says what
    /// it is and where it ends. The four cases that matter: an inlined file, a reference (a path,
    /// a link), a size that is refused with a sentence, and the two kinds the wire cannot carry.
    #[test]
    fn an_attachment_becomes_a_block_the_model_can_tell_from_the_sentence() {
        let said = compose_attachments(
            "here is the trace",
            &[Attachment {
                kind: "text".into(),
                name: "trace.txt".into(),
                value: "ERROR: the pool was rebuilt\n".into(),
            }],
        )
        .unwrap()
        .0;
        assert!(said.starts_with("here is the trace"), "{said}");
        assert!(
            said.contains("--- attached file: trace.txt (27 chars) ---"),
            "the block names the file and its size: {said}"
        );
        assert!(said.contains("ERROR: the pool was rebuilt"), "{said}");
        assert!(
            said.contains("--- end of trace.txt ---"),
            "and says where the file stopped, so the model does not read on: {said}"
        );

        // A path and a link are references, not contents: the tools that own those rules are
        // `read_file` and `fetch`, and neither is replaced here.
        let said = compose_attachments(
            "",
            &[
                Attachment {
                    kind: "path".into(),
                    name: String::new(),
                    value: "crates/eclipse-core/src/session.rs".into(),
                },
                Attachment {
                    kind: "url".into(),
                    name: String::new(),
                    value: "https://example.com/report".into(),
                },
            ],
        )
        .unwrap()
        .0;
        assert!(
            said.contains("attached path: crates/eclipse-core/src/session.rs"),
            "{said}"
        );
        assert!(
            said.contains("read_file"),
            "it says what to do with it: {said}"
        );
        assert!(
            said.contains("attached link: https://example.com/report"),
            "{said}"
        );
        assert!(said.contains("fetch"), "{said}");
        // No text, no words: the block is the whole turn, and it does not start with a blank line.
        assert!(said.starts_with("--- attached path:"), "{said:?}");

        // `#346`: a picture is a part on the message, not a block in the text — the words say one
        // was attached, and the bytes travel where the API puts them.
        let (said, pictures) = compose_attachments(
            "look",
            &[Attachment {
                kind: "image".into(),
                name: "shot.png".into(),
                value: "data:image/png;base64,iVBORw0KGgo=".into(),
            }],
        )
        .unwrap();
        assert_eq!(pictures.len(), 1, "{pictures:?}");
        assert_eq!(pictures[0].name, "shot.png");
        assert_eq!(pictures[0].mime, "image/png");
        assert!(
            said.contains("--- attached picture: shot.png (image/png) ---"),
            "the words still read sensibly when a model is sent a description: {said}"
        );
        // Not a picture, not a `data:` URL, and too big: three refusals with a sentence each.
        assert!(compose_attachments(
            "x",
            &[Attachment {
                kind: "image".into(),
                name: "shot.svg".into(),
                value: "data:image/svg+xml;base64,iVBORw0KGgo=".into(),
            }]
        )
        .unwrap_err()
        .contains("not a picture this build can carry"));
        assert!(compose_attachments(
            "x",
            &[Attachment {
                kind: "image".into(),
                name: "shot.png".into(),
                value: "/tmp/shot.png".into(),
            }]
        )
        .unwrap_err()
        .contains("data: URL"));

        // Bounded, and the sentence says which item and which number.
        let big = "x".repeat(MAX_ATTACHMENT_CHARS + 1);
        let refused = compose_attachments(
            "read this",
            &[Attachment {
                kind: "text".into(),
                name: "huge.log".into(),
                value: big,
            }],
        )
        .unwrap_err();
        assert!(refused.contains("huge.log"), "{refused}");
        assert!(
            refused.contains(&MAX_ATTACHMENT_CHARS.to_string()),
            "{refused}"
        );
        assert!(refused.contains("attach it as a path"), "{refused}");

        // A "url" that is not one, and a path that is a paragraph.
        assert!(compose_attachments(
            "x",
            &[Attachment {
                kind: "url".into(),
                name: String::new(),
                value: "javascript:alert(1)".into(),
            }]
        )
        .is_err());
        assert!(compose_attachments(
            "x",
            &[Attachment {
                kind: "path".into(),
                name: String::new(),
                value: "a path\nwith a newline".into(),
            }]
        )
        .is_err());

        // Nothing attached is the message, untouched — not the message plus a blank line.
        assert_eq!(
            compose_attachments("just words", &[]).unwrap().0,
            "just words"
        );
        let many: Vec<Attachment> = (0..=MAX_ATTACHMENTS)
            .map(|i| Attachment {
                kind: "url".into(),
                name: String::new(),
                value: format!("https://example.com/{i}"),
            })
            .collect();
        assert!(compose_attachments("x", &many)
            .unwrap_err()
            .contains("at most 8"));
    }

    /// `#1349`: a document dropped on the composer is kept in the store and the turn carries its
    /// path.
    ///
    /// The bytes are not inlined: a 20 MB video would be 27 MB of base64 re-sent with every later
    /// turn of the session. And the path is one a reader can open — that is `#1348`'s read root
    /// doing its half, and the reason the store's default home moved under the workspace.
    #[tokio::test]
    async fn a_dropped_document_is_stored_and_the_turn_carries_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!("[attachments]\ndir = \"{}\"\n", store.display()),
        )
        .unwrap();
        let st = state_with(dir.path(), true, Some(cfg));
        let items = vec![Attachment {
            kind: "file".into(),
            name: "roadmap.pdf".into(),
            value: "data:application/pdf;base64,JVBERi0xLjcgaGVsbG8=".into(),
        }];

        let (said, pictures) = compose_turn(&st, "look at this", &items, "s1")
            .await
            .expect("a pdf is a file the wire can carry now");
        assert!(pictures.is_empty(), "a file is not a picture part");
        assert!(
            said.starts_with("look at this\n\n--- attached file: roadmap.pdf"),
            "{said}"
        );
        assert!(said.contains("application/pdf"), "{said}");

        // The turn's path is the file that was sent, and it is inside the store.
        let kept: Vec<std::path::PathBuf> = std::fs::read_dir(store.join("s1"))
            .expect("the store made the session's directory")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        let pdf = kept
            .iter()
            .find(|p| p.extension() == Some("pdf".as_ref()))
            .unwrap_or_else(|| panic!("no pdf in {kept:?}"));
        assert!(said.contains(&pdf.display().to_string()), "{said}");
        assert_eq!(std::fs::read(pdf).unwrap(), b"%PDF-1.7 hello");
    }

    /// `#1349`: the turn's file budget is per turn, and the sentence names the file it refused.
    #[tokio::test]
    async fn files_in_one_turn_share_a_budget() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!("[attachments]\ndir = \"{}\"\n", store.display()),
        )
        .unwrap();
        let st = state_with(dir.path(), true, Some(cfg));
        // Each is under the per-file cap; together they are over the turn's.
        let half = MAX_TURN_FILE_BYTES / 2 + 1024;
        let body = format!(
            "data:application/zip;base64,{}",
            "A".repeat(half / 3 * 4 + 4)
        );
        let items: Vec<Attachment> = (0..3)
            .map(|n| Attachment {
                kind: "file".into(),
                name: format!("part{n}.zip"),
                value: body.clone(),
            })
            .collect();
        let why = compose_turn(&st, "", &items, "s1")
            .await
            .expect_err("three halves are over the turn's file budget");
        assert!(why.contains("the files in one turn add up to"), "{why}");
        assert!(why.contains("limit is"), "{why}");
    }

    /// `#1349`: a file over the per-file cap is refused by name and size, and nothing is stored.
    #[tokio::test]
    async fn a_file_over_the_cap_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!("[attachments]\ndir = \"{}\"\n", store.display()),
        )
        .unwrap();
        let st = state_with(dir.path(), true, Some(cfg));
        let items = vec![Attachment {
            kind: "file".into(),
            name: "movie.mp4".into(),
            // `decode_data_url` refuses on the declared payload length, before decoding it: base64
            // is 4 characters per 3 bytes, so this declares 16 MiB and a byte.
            value: format!(
                "data:video/mp4;base64,{}",
                "A".repeat(MAX_FILE_BYTES / 3 * 4 + 16)
            ),
        }];
        let why = compose_turn(&st, "", &items, "s1")
            .await
            .expect_err("a 16 MB video is over the cap");
        assert!(why.starts_with("movie.mp4: "), "{why}");
        assert!(why.contains("may be 16 MB"), "{why}");
        assert!(
            !store.exists(),
            "a refused file does not leave a store behind: {store:?}"
        );
    }

    /// `#239` end to end through the router: the block the composer produced is the turn the model
    /// was given, and it is what the transcript keeps. A command line carrying a chip is refused
    /// rather than run with the chip quietly dropped.
    #[tokio::test]
    async fn an_attached_file_is_the_turn_the_model_read_and_the_text_the_store_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let app = router(st);

        let r = app
            .clone()
            .oneshot(chat_req(json!({
                "message": "what broke?",
                "attachments": [
                    { "kind": "text", "name": "trace.txt", "value": "ERROR: the pool was rebuilt" },
                    { "kind": "url", "value": "https://example.com/report" }
                ]
            })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "a run, not a refusal");
        // The route answered a run, so this response is the run's stream; `notices` reads its
        // events, and the `session` event names the transcript the turn landed in.
        let events = notices(r).await;
        let session = events
            .iter()
            .find(|(kind, _)| kind == "session")
            .expect("a run opens a session");
        let id = session.1["session_id"].as_str().unwrap().to_string();
        let kept = store.load(&id).unwrap();
        let asked = kept
            .iter()
            .find(|m| m.role == eclipse_core::message::Role::User)
            .and_then(|m| m.content.clone())
            .expect("the turn is stored");
        assert!(asked.starts_with("what broke?"), "{asked}");
        assert!(asked.contains("--- attached file: trace.txt"), "{asked}");
        assert!(asked.contains("ERROR: the pool was rebuilt"), "{asked}");
        assert!(
            asked.contains("--- attached link: https://example.com/report"),
            "the link is a reference in the same turn: {asked}"
        );

        // A verb runs on its own: a chip on a command line is refused, and nothing is stored.
        let r = app
            .clone()
            .oneshot(chat_req(json!({
                "message": "/help",
                "attachments": [{ "kind": "text", "name": "x.txt", "value": "hello" }]
            })))
            .await
            .unwrap();
        let events = notices(r).await;
        assert_eq!(events[0].0, "notice", "{events:?}");
        assert_eq!(events[0].1["kind"], json!("refusal"), "{events:?}");
        assert!(
            events[0].1["text"]
                .as_str()
                .unwrap()
                .contains("a command runs on its own"),
            "{events:?}"
        );

        // `#346`: a picture that did not come from the file picker is a 400 with the sentence,
        // not a run that answers around it. The bytes have to be the page's own reading — a path
        // here would be a reference the model resolves, which is a different thing.
        let r = app
            .clone()
            .oneshot(chat_req(json!({
                "message": "look at this",
                "attachments": [{ "kind": "image", "name": "shot.png", "value": "AAAA" }]
            })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_text(r).await.contains("data: URL"),
            "the refusal says what a picture has to be"
        );

        // A kind nothing can carry is still refused by name.
        let r = app
            .clone()
            .oneshot(chat_req(json!({
                "message": "listen to this",
                "attachments": [{ "kind": "audio", "name": "clip.wav", "value": "AAAA" }]
            })))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_text(r).await.contains("cannot attach audio"),
            "the refusal names the kind"
        );
    }

    /// `#239`, the page's half: the `+` control, its five rows with two disabled and saying why, a
    /// chip per item that can be removed, and a request body that carries exactly the chips.
    #[test]
    fn the_composer_has_a_plus_menu_and_sends_what_its_chips_say() {
        assert!(INDEX_HTML.contains("id=\"plus\""), "the control exists");
        assert!(
            INDEX_HTML.contains("aria-haspopup=\"menu\""),
            "and it says it opens a menu"
        );
        for kind in ["file", "path", "url", "image", "audio"] {
            assert!(
                INDEX_HTML.contains(&format!("data-attach=\"{kind}\"")),
                "the {kind} row exists"
            );
        }
        // `#346` and `#648`: both the picture row and the audio row are now wired; the audio row
        // picks an audio clip, reads it as a data URL, and the server transcribes it via
        // `[audio] transcribe` (or refuses honestly naming the key if unset).
        assert!(
            INDEX_HTML.contains("accept=\"image/png,image/jpeg,image/webp,image/gif\""),
            "the picture picker exists and is limited to what the wire carries"
        );
        assert!(
            INDEX_HTML.contains("id=\"attachaudio\""),
            "the audio picker exists"
        );
        assert!(
            INDEX_HTML.contains("readAsDataURL"),
            "and it reads the bytes here, because the page is the only thing that has them"
        );
        assert!(
            !INDEX_HTML.contains("data-attach=\"image\" disabled"),
            "the picture row is no longer a disabled row"
        );
        assert!(
            !INDEX_HTML.contains("data-attach=\"audio\" disabled"),
            "the audio row is no longer a disabled row"
        );
        // A chip is removable, and the request is built from the chips rather than from anything
        // the page kept aside.
        assert!(INDEX_HTML.contains("function renderAttached()"));
        assert!(INDEX_HTML.contains("attached.splice(i, 1)"));
        assert!(
            INDEX_HTML.contains("const carrying = attached.map"),
            "the body is built from the chips at send time"
        );
        assert!(
            INDEX_HTML.contains("attachments: carrying"),
            "and travels in the same JSON body as the message"
        );
        // The picker's cap and the server's are the same number, and the page refuses before it
        // reads: a 40 MB file should not be a string in a browser tab.
        assert!(INDEX_HTML.contains("const ATTACH_MAX_CHARS = 65536;"));
        assert!(
            INDEX_HTML.contains("attach it as a path instead"),
            "an over-cap file is told what to do instead"
        );
        // Attaching alone is a turn: the words are not required when something is carried.
        assert!(INDEX_HTML.contains("(!text && attached.length === 0)"));
        // Escape closes and hands the keyboard back, the same contract as the `/` menu.
        assert!(INDEX_HTML.contains("closeAttach(); plus.focus();"));
    }

    #[tokio::test]
    async fn session_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.store.append("s1", &Message::user("q")).unwrap();
        let app = router(st);
        let r = app
            .clone()
            .oneshot(get_req("/api/sessions", "127.0.0.1:1"))
            .await
            .unwrap();
        assert!(text(r).await.contains("\"s1\""));
        let r = app
            .clone()
            .oneshot(get_req("/api/sessions/s1", "127.0.0.1:1"))
            .await
            .unwrap();
        assert!(text(r).await.contains("\"q\""));
        let r = app
            .clone()
            .oneshot(get_req("/api/sessions/nope", "127.0.0.1:1"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = app
            .clone()
            .oneshot(get_req("/api/sessions/a.b", "127.0.0.1:1"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn loopback_host_parsing() {
        assert!(is_loopback_host("127.0.0.1:80"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("[::1]:8787"));
        assert!(!is_loopback_host("127.0.0.1.evil.com"));
        assert!(!is_loopback_host("example.com:80"));
        // The root label: `localhost.` is `localhost`, and a browser sends back what it was given.
        assert!(is_loopback_host("localhost.:8787"));
        assert!(is_loopback_host("127.0.0.1.:8787"));
        assert!(!is_loopback_host("localhost.evil.com:8787"));
    }

    #[tokio::test]
    async fn stop_cancels_a_run_in_flight_and_ends_the_stream() {
        use futures_util::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let (st, entered, dropped) = hanging_state(dir.path());

        let resp = router(st.clone())
            .oneshot(chat_req(json!({"message": "hang"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body().into_data_stream();
        let first = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
        let run_id = first
            .split("run_id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_else(|| panic!("no run_id in {first}"))
            .to_string();
        // Only stop once the model call is really in flight, otherwise this tests the
        // wrong path (a run cancelled before it starts).
        assert!(
            wait_for(&entered, 2000).await,
            "the model call never started"
        );

        let r = router(st.clone())
            .oneshot(cancel_req(&run_id))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(text(r).await.contains("\"cancelled\":true"));

        let mut all = String::new();
        while let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_secs(5), body.next()).await
        {
            all.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(all.contains("event: cancelled"), "{all}");
        assert!(all.contains("event: done"), "{all}");
        assert!(
            !all.contains("event: error"),
            "cancelling is not a failure: {all}"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "the provider request must be dropped, not waited out"
        );
        // The prompt stays in the session; no reply was invented for it.
        assert_eq!(st.store.list().unwrap()[0].messages, 1);

        // The finished run is no longer cancellable.
        assert!(wait_for(&dropped, 1000).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let again = router(st).oneshot(cancel_req(&run_id)).await.unwrap();
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
    }

    /// `#646`: a message POSTed to a live run's steer route is read by that run's *next* request,
    /// and the request that was already streaming is not rewritten. The page's own contract is
    /// the `steered` event: it says the words were read, so a bubble that said "queued" stops
    /// saying it.
    #[tokio::test]
    async fn a_steer_posted_while_a_run_streams_reaches_its_next_request() {
        use eclipse_core::message::{FunctionCall, ToolCall};
        use futures_util::StreamExt;

        /// Holds its first request open until the test says the page has posted, answers with a
        /// tool call so the run reaches a boundary, then answers the second request.
        struct TwoBodies {
            seen: Arc<Mutex<Vec<Vec<Message>>>>,
            calls: AtomicU64,
            entered: Arc<std::sync::atomic::AtomicBool>,
            proceed: Arc<std::sync::atomic::AtomicBool>,
        }

        #[async_trait]
        impl ChatProvider for TwoBodies {
            async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
                unreachable!()
            }

            async fn chat_stream_patched(
                &self,
                messages: &[Message],
                _: &[ToolSpec],
                _: eclipse_core::stream::DeltaFn<'_>,
                _: &eclipse_core::hooks::RequestPatch,
            ) -> CoreResult<(Message, Option<TurnUsage>)> {
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(messages.to_vec());
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    // The first request is in flight from here, and its body is already recorded.
                    self.entered.store(true, Ordering::SeqCst);
                    while !self.proceed.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    return Ok((
                        Message::assistant_tool_calls(
                            None,
                            vec![ToolCall {
                                id: "c1".into(),
                                kind: "function".into(),
                                function: FunctionCall {
                                    name: "no_such_tool".into(),
                                    arguments: "{}".into(),
                                },
                            }],
                        ),
                        None,
                    ));
                }
                Ok((Message::assistant("small it is"), None))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let seen: Arc<Mutex<Vec<Vec<Message>>>> = Arc::default();
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let proceed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let provider = TwoBodies {
            seen: seen.clone(),
            calls: AtomicU64::new(0),
            entered: entered.clone(),
            proceed: proceed.clone(),
        };
        // The provider's own bodies are read through the Arc the test holds.
        let agent = Agent::new(
            Arc::new(provider),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            4,
        );
        let st = Arc::new(authed(Some(Arc::new(agent)), store, "m", None));

        let resp = router(st.clone())
            .oneshot(chat_req(json!({"message": "read the big file"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body().into_data_stream();
        let first = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
        let run_id = first
            .split("run_id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_else(|| panic!("no run_id in {first}"))
            .to_string();

        // The page posts while the first request is still open — and only once it is, or the words
        // would join turn zero and the test would prove the opposite of the rule.
        assert!(
            wait_for(&entered, 5000).await,
            "the first request never started"
        );
        let r = router(st.clone())
            .oneshot(steer_req(&run_id, json!("use the smaller file")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(text(r).await.contains("\"queued\":1"));
        proceed.store(true, Ordering::SeqCst);

        let mut all = String::new();
        while let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_secs(10), body.next()).await
        {
            all.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(all.contains("event: steered"), "{all}");
        assert!(all.contains("use the smaller file"), "{all}");

        let (first_body, second_body) = {
            let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(seen.len(), 2, "one run, two requests");
            (seen[0].clone(), seen[1].clone())
        };
        let steered = |body: &[Message]| {
            body.iter()
                .filter(|m| m.content.as_deref() == Some("use the smaller file"))
                .count()
        };
        assert_eq!(
            steered(&first_body),
            0,
            "the streaming request is not rewritten"
        );
        assert_eq!(steered(&second_body), 1, "the next one carries the words");

        // The route answers a settled run as settled, which is what lets the page turn it into the
        // next turn rather than dropping it.
        let gone = router(st)
            .oneshot(steer_req(&run_id, json!("too late")))
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
        assert!(text(gone).await.contains("has settled"));
    }

    /// `#646`: the queue is bounded, and the refusal names the cap in the page's own words.
    #[tokio::test]
    async fn a_full_steer_queue_refuses_in_a_sentence_the_page_can_show() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let steer = eclipse_core::steer::Steer::new();
        st.cancels.lock().unwrap_or_else(|e| e.into_inner()).insert(
            "abc123".to_string(),
            LiveRun {
                session: "s1".into(),
                cancel: Cancel::new(),
                steer: steer.clone(),
            },
        );
        let app = router(st);
        for i in 0..eclipse_core::steer::STEER_CAP {
            let r = app
                .clone()
                .oneshot(steer_req("abc123", json!(format!("message {i}"))))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        let r = app
            .oneshot(steer_req("abc123", json!("one too many")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        assert!(
            text(r)
                .await
                .contains(&eclipse_core::steer::STEER_CAP.to_string()),
            "the sentence has to name the cap"
        );
    }

    /// `#1633`: one message can be taken back out of a live run's queue without stopping the run —
    /// and the run's *next request* is the proof, not the route's own count. A queue that answered
    /// `200` and kept the words would be the same trap the issue reported, one layer down.
    #[tokio::test]
    async fn a_queued_message_can_be_taken_back_and_the_run_never_reads_it() {
        use eclipse_core::message::{FunctionCall, ToolCall};
        use futures_util::StreamExt;

        struct TwoBodies {
            seen: Arc<Mutex<Vec<Vec<Message>>>>,
            calls: AtomicU64,
            entered: Arc<std::sync::atomic::AtomicBool>,
            proceed: Arc<std::sync::atomic::AtomicBool>,
        }

        #[async_trait]
        impl ChatProvider for TwoBodies {
            async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
                unreachable!()
            }

            async fn chat_stream_patched(
                &self,
                messages: &[Message],
                _: &[ToolSpec],
                _: eclipse_core::stream::DeltaFn<'_>,
                _: &eclipse_core::hooks::RequestPatch,
            ) -> CoreResult<(Message, Option<TurnUsage>)> {
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(messages.to_vec());
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.entered.store(true, Ordering::SeqCst);
                    while !self.proceed.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    return Ok((
                        Message::assistant_tool_calls(
                            None,
                            vec![ToolCall {
                                id: "c1".into(),
                                kind: "function".into(),
                                function: FunctionCall {
                                    name: "no_such_tool".into(),
                                    arguments: "{}".into(),
                                },
                            }],
                        ),
                        None,
                    ));
                }
                Ok((Message::assistant("done"), None))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let seen: Arc<Mutex<Vec<Vec<Message>>>> = Arc::default();
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let proceed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let agent = Agent::new(
            Arc::new(TwoBodies {
                seen: seen.clone(),
                calls: AtomicU64::new(0),
                entered: entered.clone(),
                proceed: proceed.clone(),
            }),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            4,
        );
        let st = Arc::new(authed(Some(Arc::new(agent)), store, "m", None));

        let resp = router(st.clone())
            .oneshot(chat_req(json!({"message": "read the big file"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body().into_data_stream();
        let first = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
        let run_id = first
            .split("run_id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_else(|| panic!("no run_id in {first}"))
            .to_string();

        assert!(
            wait_for(&entered, 5000).await,
            "the first request never started"
        );
        // Two messages queued, the wrong one taken back before the boundary reads either.
        for words in ["wrong message", "use the smaller file"] {
            let r = router(st.clone())
                .oneshot(steer_req(&run_id, json!(words)))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        let taken = router(st.clone())
            .oneshot(unsteer_req(&run_id, json!("wrong message")))
            .await
            .unwrap();
        assert_eq!(taken.status(), StatusCode::OK);
        let answer = text(taken).await;
        assert!(answer.contains("\"removed\":true"), "{answer}");
        assert!(
            answer.contains("\"pending\":1"),
            "the run is still waiting for the other one: {answer}"
        );
        // The same words a second time are not waiting any more, and the answer says which of the
        // two reasons it is rather than claiming a drop that did not happen.
        let again = router(st.clone())
            .oneshot(unsteer_req(&run_id, json!("wrong message")))
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::CONFLICT);

        proceed.store(true, Ordering::SeqCst);
        let mut all = String::new();
        while let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_secs(10), body.next()).await
        {
            all.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(
            !all.contains("wrong message"),
            "the run must not be told the words that were taken back: {all}"
        );

        let second = {
            let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(seen.len(), 2, "one run, two requests");
            seen[1].clone()
        };
        let said = |words: &str| {
            second
                .iter()
                .filter(|m| m.content.as_deref() == Some(words))
                .count()
        };
        assert_eq!(said("wrong message"), 0, "taken back, never sent");
        assert_eq!(said("use the smaller file"), 1, "the other one still goes");

        // A run that has settled has no queue to take anything back from.
        let gone = router(st)
            .oneshot(unsteer_req(&run_id, json!("use the smaller file")))
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
        assert!(text(gone).await.contains("has settled"));
    }

    /// `#1155`: the row a reloaded transcript draws carries the same face the terminal draws, and a
    /// tool this build has never heard of carries none. The dashboard used to serialise
    /// `UNKNOWN_TOOL_ICON` here, which the page then painted as `▫️ ` in front of the name — the one
    /// placeholder the terminal had already decided not to draw.
    #[tokio::test]
    async fn a_stored_call_to_a_tool_the_map_does_not_know_is_drawn_with_no_face() {
        use eclipse_core::message::{FunctionCall, ToolCall};
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let id = st.store.new_id();
        st.store.append(&id, &Message::user("go")).unwrap();
        let call = |id: &str, name: &str| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: "{}".into(),
            },
        };
        st.store
            .append(
                &id,
                &Message::assistant_tool_calls(
                    None,
                    vec![call("c1", "no_such_tool"), call("c2", "read_file")],
                ),
            )
            .unwrap();
        let resp = router(st)
            .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
        let calls = body[1]["calls"].as_array().expect("the stored calls");
        assert_eq!(
            calls[0]["icon"], "",
            "no placeholder in front of an unfamiliar tool: {calls:?}"
        );
        assert_eq!(
            calls[1]["icon"],
            eclipse_core::tools::icon("read_file"),
            "a tool the map knows keeps its face"
        );
    }

    /// `#1157`: `chat()` refuses a leading `!` — the dashboard runs no shell, and forwarding the
    /// line would turn "run this" into "ask the model about this". The steer path had no such check
    /// and pushed the text into the run's queue, so `!ls` typed while a run was streaming reached
    /// the model as a follow-up: the exact behaviour `bang_refusal` exists to prevent, reachable by
    /// waiting for a run to start.
    #[tokio::test]
    async fn a_bang_line_is_refused_on_the_steer_path_too() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let steer = eclipse_core::steer::Steer::new();
        st.cancels.lock().unwrap_or_else(|e| e.into_inner()).insert(
            "abc123".to_string(),
            LiveRun {
                session: "s1".into(),
                cancel: Cancel::new(),
                steer: steer.clone(),
            },
        );
        let app = router(st);
        let r = app
            .clone()
            .oneshot(steer_req("abc123", json!("!ls -la")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let said = text(r).await;
        assert!(
            said.contains("`!command` runs a shell in a terminal and nowhere else"),
            "the refusal is the one `chat` gives: {said}"
        );
        assert!(
            steer.waiting().is_empty(),
            "nothing was queued for the model"
        );
        // Words that are not a bang still queue: the refusal is about the `!`, not the steer path.
        let r = app
            .oneshot(steer_req("abc123", json!("use the smaller file")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(steer.waiting().len(), 1);
    }

    /// `#645`: the word reaches the run by the session the composer is holding, because a page has
    /// no run id to name and no keyboard to press. The cancellation is the stream's own token.
    #[tokio::test]
    async fn stop_typed_into_the_composer_cancels_the_session_s_run() {
        use futures_util::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let (st, entered, dropped) = hanging_state(dir.path());

        let resp = router(st.clone())
            .oneshot(chat_req(json!({"message": "hang"})))
            .await
            .unwrap();
        let mut body = resp.into_body().into_data_stream();
        let first = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
        let session_id = first
            .split("session_id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_else(|| panic!("no session_id in {first}"))
            .to_string();
        assert!(
            wait_for(&entered, 2000).await,
            "the model call never started"
        );

        let r = router(st.clone())
            .oneshot(chat_req(
                json!({"message": "/stop", "session_id": session_id}),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let notice = text(r).await;
        assert!(
            notice.contains("stopping the run in flight"),
            "the word has to answer: {notice}"
        );

        let mut all = String::new();
        while let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_secs(5), body.next()).await
        {
            all.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(all.contains("event: cancelled"), "{all}");
        assert!(all.contains("event: done"), "{all}");
        assert!(
            dropped.load(Ordering::SeqCst),
            "the provider request must be dropped, not waited out"
        );
    }

    /// With nothing in flight the word is still answered, once, in the transcript — a verb that
    /// does nothing visible is a verb nobody trusts.
    #[tokio::test]
    async fn stop_with_nothing_running_says_so_and_starts_no_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (st, _entered, _dropped) = hanging_state(dir.path());
        let r = router(st.clone())
            .oneshot(chat_req(
                json!({"message": "/stop", "session_id": "0123456789abcdef0123456789abcdef"}),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let notice = text(r).await;
        assert!(notice.contains("nothing is running"), "{notice}");
        assert!(st.store.list().unwrap().is_empty(), "no turn was written");
    }

    /// `#1601`: a closed connection does not cancel the run — the Stop button does.
    ///
    /// `#851` cancelled on hang-up because a reload dropped the run id and nothing could
    /// reattach; the frame log removed that reason. A page that goes away now costs the page its
    /// socket and nothing else: the model call stays in flight, the run keeps the chat slot it
    /// holds, and the one gesture that stops it still reaches it by the id it was given at the
    /// start.
    #[tokio::test]
    async fn a_closed_connection_leaves_the_run_running_until_it_is_stopped() {
        use futures_util::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let (st, entered, dropped) = hanging_state(dir.path());
        let resp = router(st.clone())
            .oneshot(chat_req(json!({"message": "hang"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body().into_data_stream();
        let first = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
        let run_id = first
            .split("run_id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_else(|| panic!("no run_id in {first}"))
            .to_string();
        assert!(
            wait_for(&entered, 2000).await,
            "the model call never started"
        );

        // The browser reloads: the response body goes away mid-run, and nothing else happens.
        drop(body);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !dropped.load(Ordering::SeqCst),
            "a dropped page is not a stop"
        );
        assert!(
            st.chat_slots.available_permits() < MAX_CONCURRENT_CHATS,
            "the run still holds the chat slot it was given"
        );

        // The stop is the Stop button, and the id from the first frame still reaches the run —
        // which is the whole reason a page may now go away without taking it down.
        let r = router(st.clone())
            .oneshot(cancel_req(&run_id))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(
            wait_for(&dropped, 2000).await,
            "the in-flight call was dropped by the stop"
        );
        for _ in 0..100 {
            if st.chat_slots.available_permits() == MAX_CONCURRENT_CHATS {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            st.chat_slots.available_permits(),
            MAX_CONCURRENT_CHATS,
            "a stopped run gives its chat slot back"
        );
    }

    /// `#852`: two cron writes must not overlap. The lock is taken inside the blocking call, so a
    /// second write waits for the first's rename to land instead of reading the snapshot it is
    /// about to overwrite.
    #[tokio::test]
    async fn two_cron_writes_do_not_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let st = cron_state(dir.path());
        let order: Arc<std::sync::Mutex<Vec<&'static str>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let mark =
            |o: Arc<std::sync::Mutex<Vec<&'static str>>>, a: &'static str, b: &'static str| {
                move || {
                    o.lock().unwrap().push(a);
                    std::thread::sleep(Duration::from_millis(60));
                    o.lock().unwrap().push(b);
                }
            };
        let (one, two) = (
            cron_write(&st, mark(order.clone(), "one start", "one end")),
            cron_write(&st, mark(order.clone(), "two start", "two end")),
        );
        let (a, b) = tokio::join!(one, two);
        assert!(a.is_some() && b.is_some(), "both writes ran");

        let seen = order.lock().unwrap().clone();
        assert!(
            seen == ["one start", "one end", "two start", "two end"]
                || seen == ["two start", "two end", "one start", "one end"],
            "the writes interleaved: {seen:?}"
        );
    }

    /// `#1494`: there is no origin lookup left on the answering path, so an id nothing can parse is
    /// no longer a way to lose a turn — the dashboard answers on its own agent whatever the row id
    /// looks like. (`#850`'s guard was about a *lookup* failing; the lookup is gone.)
    #[test]
    fn an_odd_session_id_still_gets_the_dashboards_agent() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        for session in ["", "an-unknown-session", "has/a/slash"] {
            let picked = st.agent().expect("the dashboard's agent");
            assert!(
                !picked.system_prompt().is_empty(),
                "`{session:?}` has no agent to answer on"
            );
        }
    }

    #[tokio::test]
    async fn cancel_rejects_malformed_and_unknown_run_ids() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        for (uri, want) in [
            ("/api/runs/not-hex/cancel", StatusCode::BAD_REQUEST),
            ("/api/runs/deadbeef/cancel", StatusCode::NOT_FOUND),
        ] {
            let r = router(st.clone())
                .oneshot(
                    anon("POST", uri)
                        .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                        .header(CSRF_HEADER, TEST_CSRF)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), want, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_chat_can_ask_for_its_own_turn_budget_and_hears_what_it_got() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let resp = router(st)
            .oneshot(chat_req(json!({"message": "hello", "max_iterations": 7})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = text(resp).await;
        assert!(
            body.contains("\"max_iterations\":7"),
            "the session event must report the budget that will apply: {body}"
        );
    }

    /// `#425`: the browser chose the loop bound and only 0 was refused, so anything driving this
    /// route could ask for a bound that holds the model for as long as it liked. Refused, not
    /// clamped: the number in the session event is the number that runs.
    #[tokio::test]
    async fn a_chat_asking_for_a_turn_budget_past_the_ceiling_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let resp = router(st)
            .oneshot(chat_req(json!({
                "message": "hello",
                "max_iterations": MAX_ITERATIONS_BOUND + 1
            })))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = text(resp).await;
        assert!(
            body.contains(&MAX_ITERATIONS_BOUND.to_string()),
            "the refusal names the ceiling: {body}"
        );
    }

    #[tokio::test]
    async fn a_chat_asks_for_zero_turns_is_refused_rather_than_silently_corrected() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let resp = router(st)
            .oneshot(chat_req(json!({"message": "hello", "max_iterations": 0})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// A write on a session, as the page sends it: the session cookie, the CSRF token, and an
    /// `Origin: null` that only the token can rescue (a request with no origin at all is
    /// treated as same-origin, so it proves nothing about the guard).
    fn write_session(
        id: &str,
        act: &str,
        csrf: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> HttpRequest<Body> {
        let mut b = HttpRequest::post(format!("/api/sessions/{id}/{act}"))
            .header("host", "127.0.0.1:8787")
            .header("origin", "null")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"));
        if let Some(token) = csrf {
            b = b.header(CSRF_HEADER, token);
        }
        match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        }
    }

    #[tokio::test]
    async fn a_rename_in_the_dashboard_is_the_rename_the_terminal_reads() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store.append(&id, &Message::user("the question")).unwrap();
        let app = router(st);

        let r = app
            .clone()
            .oneshot(write_session(
                &id,
                "rename",
                Some(TEST_CSRF),
                Some(json!({"title": "named in the browser"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", body_text(r).await);

        // One store function behind both surfaces: what the terminal would print is there.
        assert_eq!(
            store.title(&id).unwrap().as_deref(),
            Some("named in the browser")
        );
        let listed = body_text(
            app.oneshot(get_req("/api/sessions", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(listed.contains("named in the browser"), "{listed}");
        assert!(listed.contains(&format!("\"id\":\"{id}\"")), "{listed}");
    }

    #[tokio::test]
    async fn a_pin_in_the_dashboard_puts_a_session_first_and_keeps_a_prune_off_it() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let older = store.new_id();
        store
            .append(&older, &Message::user("the older one"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let newer = store.new_id();
        store
            .append(&newer, &Message::user("the newer one"))
            .unwrap();
        let app = router(st);

        let r = app
            .clone()
            .oneshot(write_session(
                &older,
                "pin",
                Some(TEST_CSRF),
                Some(json!({"pinned": true})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", body_text(r).await);

        let listed = body_text(
            app.oneshot(get_req("/api/sessions", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let rows: Vec<serde_json::Value> = serde_json::from_str(&listed).unwrap();
        assert_eq!(rows[0]["id"], json!(older), "pinned first: {listed}");
        assert_eq!(rows[0]["pinned"], json!(true));
        assert_eq!(rows[1]["id"], json!(newer));

        // `keep only the newest one` would take the pinned one on age alone; the pin wins.
        let now = eclipse_core::session::now_ms();
        let plan = store.prune_candidates(0, 1, now, false).unwrap();
        assert!(!plan.candidates.contains(&older), "{:?}", plan.candidates);
        assert_eq!(plan.pinned_kept, 1);
    }

    /// `#240` end to end through the dashboard: the row leaves `GET /api/sessions`, comes back
    /// marked under `?archived=1`, keeps its transcript and its place in the find box, and a
    /// prune leaves it alone.
    #[tokio::test]
    async fn an_archive_in_the_dashboard_is_the_archive_the_terminal_reads() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store
            .append(&id, &Message::user("the zfs pool was rebuilt"))
            .unwrap();
        store.rename(&id, "the nginx migration").unwrap();
        let app = router(st);

        let r = app
            .clone()
            .oneshot(write_session(
                &id,
                "archive",
                Some(TEST_CSRF),
                Some(json!({"archived": true})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", body_text(r).await);

        // The store is the CLI's: the flag is on the row, and the default listing is empty.
        assert!(store.list().unwrap().is_empty());
        assert!(store.list_with_archived().unwrap()[0].archived);

        let listed = body_text(
            app.clone()
                .oneshot(get_req("/api/sessions", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(listed.trim(), "[]", "out of the list: {listed}");

        // ...and back, marked, when the filter asks for it.
        let all = body_text(
            app.clone()
                .oneshot(get_req("/api/sessions?archived=1", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let rows: Vec<serde_json::Value> = serde_json::from_str(&all).unwrap();
        assert_eq!(rows.len(), 1, "{all}");
        assert_eq!(rows[0]["archived"], json!(true), "{all}");
        assert_eq!(rows[0]["title"], json!("the nginx migration"), "{all}");

        // Still found, still readable, and out of a prune's reach until it is asked for: a day
        // from now the age rule would take it, and the flag is what changes the answer.
        let hits = body_text(
            app.clone()
                .oneshot(get_req("/api/search?q=zfs", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(hits.contains(&id), "the find box still answers: {hits}");
        let transcript = body_text(
            app.clone()
                .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(transcript.contains("zfs pool"), "{transcript}");
        let later = eclipse_core::session::now_ms() + 86_400_000;
        let plan = store.prune_candidates(1, 0, later, false).unwrap();
        assert!(plan.candidates.is_empty(), "{:?}", plan.candidates);
        assert_eq!(plan.archived_kept, 1);
        let asked = store.prune_candidates(1, 0, later, true).unwrap();
        assert_eq!(asked.candidates, vec![id.clone()]);

        // Unarchiving is the same route the other way, and the row is back in the default list.
        let r = app
            .clone()
            .oneshot(write_session(
                &id,
                "archive",
                Some(TEST_CSRF),
                Some(json!({"archived": false})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", body_text(r).await);
        let listed = body_text(
            app.oneshot(get_req("/api/sessions", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(listed.contains(&id), "{listed}");
    }

    /// `#240` in the composer: the same three words the terminal answers, from the same store
    /// call — and a row in the transcript, not a turn.
    #[tokio::test]
    async fn the_composers_archive_verb_files_the_open_session_away() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store
            .append(&id, &Message::user("the nginx migration"))
            .unwrap();
        store.rename(&id, "the nginx migration").unwrap();
        let app = router(st);

        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/archive", "session_id": id})))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(events[0].0, "notice", "{events:?}");
        assert_eq!(events[0].1["kind"], json!("command"));
        let said = events[0].1["text"].as_str().unwrap();
        assert!(said.contains("still in the find box"), "{said}");
        assert!(store.list().unwrap().is_empty(), "the row left the listing");
        assert!(store.list_with_archived().unwrap()[0].archived);

        // `list` names what is filed away instead of claiming nothing is.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/archive list"})))
                .await
                .unwrap(),
        )
        .await;
        let said = events[0].1["text"].as_str().unwrap();
        assert!(
            said.contains(&id) && said.contains("the nginx migration"),
            "{said}"
        );

        // `off` is the way back, and nothing was written to a session's transcript by either.
        let events = notices(
            app.clone()
                .oneshot(chat_req(
                    json!({"message": "/archive off", "session_id": id}),
                ))
                .await
                .unwrap(),
        )
        .await;
        let said = events[0].1["text"].as_str().unwrap();
        assert!(said.contains("back in the list"), "{said}");
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.load(&id).unwrap().len(), 1, "a verb is not a turn");

        // And a word that is not one of the three is refused, with the two that are.
        let events = notices(
            app.oneshot(chat_req(
                json!({"message": "/archive everything", "session_id": id}),
            ))
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(events[0].1["kind"], json!("refusal"));
        let said = events[0].1["text"].as_str().unwrap();
        assert!(said.contains("`list` or `off`"), "{said}");
    }

    #[tokio::test]
    async fn deleting_from_the_dashboard_takes_the_transcript_title_and_memory() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store.append(&id, &Message::user("doomed")).unwrap();
        store.rename(&id, "a name").unwrap();
        let app = router(st);

        let r = app
            .clone()
            .oneshot(write_session(&id, "delete", Some(TEST_CSRF), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", body_text(r).await);
        assert!(!store.exists(&id), "the whole session, not just the row");
        assert!(store.load(&id).is_err(), "the transcript went with it");

        let r = app
            .clone()
            .oneshot(get_req(&format!("/api/sessions/{id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn deleting_a_session_a_run_holds_is_refused_with_409() {
        // The dashboard's delete had no busy guard at all (#751): the row went, the run's next
        // `append_seq` put it back as a headless `native` session holding the rest of the turn.
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store.append(&id, &Message::user("still running")).unwrap();
        let held = store.try_lock(&id).unwrap().expect("fresh session is free");
        let app = router(st);

        let r = app
            .clone()
            .oneshot(write_session(&id, "delete", Some(TEST_CSRF), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT, "{}", body_text(r).await);
        assert!(
            store.exists(&id),
            "the session a live run holds was deleted under it"
        );

        drop(held);
        let r = app
            .oneshot(write_session(&id, "delete", Some(TEST_CSRF), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", body_text(r).await);
        assert!(!store.exists(&id), "a free session still deletes");
    }

    /// `#643`: the boot order is the sidebar's own ordering rule — a URL id opens the session it
    /// names, a stale id is answered with the newest row and `stale: true`, and no `session` at
    /// all is a fresh visit (the newest row, or a blank one when the store is empty). A blank URL
    /// value is the blank one `+ New session` leaves behind, so a reload after starting a new
    /// session lands on the same blank pane.
    #[tokio::test]
    async fn the_boot_order_is_url_id_then_newest_then_blank() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let older = store.new_id();
        store
            .append(&older, &Message::user("the older one"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let newer = store.new_id();
        store
            .append(&newer, &Message::user("the newer one"))
            .unwrap();
        let app = router(st);

        async fn boot(app: axum::Router, uri: &str) -> serde_json::Value {
            let body = body_text(
                app.clone()
                    .oneshot(get_req(uri, "127.0.0.1:8787"))
                    .await
                    .unwrap(),
            )
            .await;
            serde_json::from_str(&body).unwrap()
        }

        // A URL naming a session opens it — the older one, not the newest.
        let body = boot(app.clone(), &format!("/api/boot?session={older}")).await;
        assert_eq!(body["session_id"], json!(older), "{body}");
        assert_eq!(body["stale"], json!(false), "{body}");

        // A URL naming a session that is gone is answered with the newest row and says so.
        let body = boot(app.clone(), "/api/boot?session=gone").await;
        assert_eq!(body["session_id"], json!(newer), "{body}");
        assert_eq!(body["stale"], json!(true), "{body}");

        // No `session` at all is a fresh visit: the newest non-archived row.
        let body = boot(app.clone(), "/api/boot").await;
        assert_eq!(body["session_id"], json!(newer), "{body}");
        assert_eq!(body["stale"], json!(false), "{body}");

        // An empty value is the blank one `+ New session` leaves behind — not the newest, and
        // not a stale one.
        let body = boot(app.clone(), "/api/boot?session=").await;
        assert_eq!(body["session_id"], json!(null), "{body}");
        assert_eq!(body["stale"], json!(false), "{body}");

        // An empty store is blank, whatever the URL says — a dangling bookmark in an empty
        // store lands on the same blank pane a fresh visit does.
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let ghost = store.new_id();
        store.append(&ghost, &Message::user("doomed")).unwrap();
        store.delete(&ghost).unwrap();
        let app = router(st);
        let body = boot(app.clone(), &format!("/api/boot?session={ghost}")).await;
        assert_eq!(body["session_id"], json!(null), "{body}");
        assert_eq!(body["stale"], json!(true), "{body}");
    }

    /// `#643`: the order the boot follows is the order the sidebar draws, so a URL that names a
    /// session the sidebar does not show (pinned past the date buckets, or parked in a closed
    /// section) is still replayed — the URL is a bookmark, not a filter on the list.
    #[tokio::test]
    async fn the_boot_replays_a_url_naming_an_archived_session() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store
            .append(&id, &Message::user("the zfs pool was rebuilt"))
            .unwrap();
        store.set_archived(&id, true).unwrap();
        let app = router(st);

        let body = body_text(
            app.clone()
                .oneshot(get_req(
                    &format!("/api/boot?session={id}"),
                    "127.0.0.1:8787",
                ))
                .await
                .unwrap(),
        )
        .await;
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["session_id"], json!(id), "{body}");
        assert_eq!(body["stale"], json!(false), "{body}");

        // A fresh visit with the same store is still the blank case, not the archived one: the
        // boot order never falls into a session the sidebar does not show.
        let body = body_text(
            app.clone()
                .oneshot(get_req("/api/boot", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["session_id"], json!(null), "{body}");
        assert_eq!(body["stale"], json!(false), "{body}");
    }

    /// `#1524`: `boot_page` read `list()` — the human's rows only — while the sidebar draws
    /// `list_all()`, which `#1494` gave the lanes' conversations too. So a reload with a bot
    /// conversation newer than the last thing a person typed opened an older transcript (or a blank
    /// pane) under a sidebar whose top row was the bot's.
    #[tokio::test]
    async fn the_boot_opens_the_newest_row_the_sidebar_draws() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let human = store.new_id();
        store
            .append(&human, &Message::user("the thing a person typed"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let lane = store.new_id();
        store.begin_bot(&lane, "nox").unwrap();
        store
            .append(&lane, &Message::user("the thing the bot said"))
            .unwrap();

        // The two listings really do disagree, or this test proves nothing.
        assert_eq!(
            store.list().unwrap().first().map(|s| s.id.clone()),
            Some(human.clone()),
            "the human's list is not the older row"
        );
        let newest = store
            .list_all()
            .unwrap()
            .first()
            .map(|s| s.id.clone())
            .expect("a row");
        assert_eq!(newest, lane, "the sidebar's first row is not the lane's");

        let app = router(st);
        let body = body_text(
            app.clone()
                .oneshot(get_req("/api/boot", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body["session_id"],
            json!(newest),
            "the boot opened a row the sidebar does not draw first: {body}"
        );

        // A stale bookmark falls back to the same row, not to the human list's newest.
        let body = body_text(
            app.clone()
                .oneshot(get_req("/api/boot?session=gone", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["session_id"], json!(newest), "{body}");
        assert_eq!(body["stale"], json!(true), "{body}");
    }

    /// `#1510`: the id a browser posts was shape-checked and nothing else, so one the store does not
    /// hold composed the turn anyway — the run started on an empty history and its first append
    /// created the row, landing the reply in a conversation that had lost everything, unannounced.
    /// `-s` on the CLI refuses the same id (`#1495`) and `GET /api/sessions/:id` answers 404.
    #[tokio::test]
    async fn a_chat_naming_a_session_the_store_does_not_hold_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let app = router(st);
        let gone = "0123456789abcdef0123456789abcdef";

        let r = app
            .clone()
            .oneshot(chat_req(json!({"message": "hello", "session_id": gone})))
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::NOT_FOUND,
            "an id the store does not hold was answered like a new session"
        );
        assert!(
            !store.exists(gone),
            "the refused turn created the row it named"
        );

        // A session that does exist is still continued — the check is a read, not a new rule.
        let known = store.new_id();
        store.append(&known, &Message::user("earlier")).unwrap();
        let r = app
            .clone()
            .oneshot(chat_req(json!({"message": "hello", "session_id": known})))
            .await
            .unwrap();
        assert!(
            r.status().is_success(),
            "a stored session was refused: {}",
            r.status()
        );
    }

    #[tokio::test]
    async fn every_session_write_is_refused_without_the_csrf_token() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store.append(&id, &Message::user("untouched")).unwrap();
        let app = router(st);

        for (act, body) in [
            ("rename", Some(json!({"title": "should not land"}))),
            ("pin", Some(json!({"pinned": true}))),
            ("archive", Some(json!({"archived": true}))),
            ("delete", None),
        ] {
            let r = app
                .clone()
                .oneshot(write_session(&id, act, None, body))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{act}");
            let said = body_text(r).await;
            assert!(said.contains(CSRF_HEADER), "{act}: {said}");
        }
        // Nothing ran: the title is unset, the pin is off, the row is still in the list, the
        // transcript is still there.
        assert_eq!(store.title(&id).unwrap(), None);
        assert!(!store.list().unwrap()[0].pinned);
        assert!(!store.list().unwrap()[0].archived);
        assert!(store.exists(&id));
    }

    #[tokio::test]
    async fn a_session_write_names_an_unknown_session_rather_than_creating_one() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let r = app
            .clone()
            .oneshot(write_session(
                "no-such-session",
                "pin",
                Some(TEST_CSRF),
                Some(json!({"pinned": true})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    // -----------------------------------------------------------------------------------------
    // Cron: the same jobs the timer runs
    // -----------------------------------------------------------------------------------------

    /// A dashboard whose cron root is the temp directory the test writes jobs into.
    fn cron_state(dir: &std::path::Path) -> Shared {
        match Arc::try_unwrap(state(dir, true)) {
            Ok(st) => Arc::new(st.with_cron_root(dir.to_path_buf())),
            Err(_) => panic!("a state built here is not shared yet"),
        }
    }

    /// `ECLIPSE_BIN` is process-wide while cargo runs these tests as threads of one process, so the
    /// tests that point it at a stand-in take this first — the same reason the release tests
    /// serialise their scratch directories. A `tokio` mutex rather than a `std` one because the
    /// guard is held across awaits, and clippy is right to refuse that with a std lock.
    fn cron_env() -> &'static tokio::sync::Mutex<()> {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        &LOCK
    }

    fn cron_req(
        method: &str,
        path: &str,
        csrf: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> HttpRequest<Body> {
        let mut b = HttpRequest::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:8787")
            // A page in an embedded pane reports an opaque origin, and the guard treats that as
            // foreign unless the request carries the token it read from this page.
            .header("origin", "null")
            .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"));
        if let Some(token) = csrf {
            b = b.header(CSRF_HEADER, token);
        }
        match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        }
    }

    fn seed_job(dir: &std::path::Path, name: &str, prompt: &str) {
        let job = eclipse_core::cron::Draft {
            name: name.to_string(),
            schedule: "every 30m".to_string(),
            prompt: prompt.to_string(),
            ..Default::default()
        }
        .to_job()
        .unwrap();
        eclipse_core::cron::append_job(dir, &job).unwrap();
    }

    #[tokio::test]
    async fn the_cron_list_is_the_same_job_the_cli_prints() {
        let dir = tempfile::tempdir().unwrap();
        seed_job(dir.path(), "brief", "summarise yesterday");
        let app = router(cron_state(dir.path()));
        let body = body_text(
            app.oneshot(cron_req("GET", "/api/cron", None, None))
                .await
                .unwrap(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert!(parsed["now_ms"].as_i64().unwrap_or(0) > 0, "{body}");
        let jobs = parsed["jobs"].as_array().expect("a jobs array");
        assert_eq!(jobs.len(), 1, "{body}");
        assert_eq!(jobs[0]["name"], "brief");
        // The schedule goes out in the form an editor can submit back, not as a struct the page
        // would have to know how to print.
        assert_eq!(jobs[0]["schedule"], "every 30m");
        assert_eq!(jobs[0]["prompt"], "summarise yesterday");
        assert_eq!(jobs[0]["enabled"], true);
        assert!(jobs[0]["next_ms"].as_i64().is_some(), "{body}");
        assert_eq!(jobs[0]["runs"], 0);
    }

    #[tokio::test]
    async fn a_cron_write_without_the_token_is_refused_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(cron_state(dir.path()));
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/cron",
                None,
                Some(json!({"name": "brief", "schedule": "hourly", "prompt": "x"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let left = eclipse_core::cron::load(dir.path()).unwrap();
        assert!(left.is_empty(), "a refused write wrote {:?}", left.len());
    }

    #[tokio::test]
    async fn a_new_job_is_written_into_the_file_the_timer_reads() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(cron_state(dir.path()));
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/cron",
                Some(TEST_CSRF),
                Some(json!({
                    "name": "brief",
                    "schedule": "daily 07:30",
                    "prompt": "what happened yesterday",
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        let body = body_text(r).await;
        let created: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(created["schedule"], "daily 07:30", "{body}");
        // Through the store, not a second writer: `cron::load` is what `cron list` and the tick
        // both read, so a file it can read is a job the timer will run.
        let jobs = eclipse_core::cron::load(dir.path()).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "brief");
        assert_eq!(jobs[0].prompt, "what happened yesterday");
        assert!(jobs[0].enabled);
    }

    #[tokio::test]
    async fn a_schedule_the_parser_refuses_is_refused_in_the_parsers_words() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(cron_state(dir.path()));
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/cron",
                Some(TEST_CSRF),
                Some(json!({"name": "brief", "schedule": "every tuesday-ish", "prompt": "x"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let body = body_text(r).await;
        // The same sentence `cron add` gives, because it is the same parser saying it — compared
        // decoded, since the JSON escapes the quotes the sentence is built from.
        let from_parser = eclipse_core::cron::Schedule::parse("every tuesday-ish")
            .unwrap_err()
            .to_string();
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["error"], from_parser.as_str(), "{body}");
    }

    #[tokio::test]
    async fn a_job_whose_name_is_taken_is_a_conflict_rather_than_a_second_block() {
        let dir = tempfile::tempdir().unwrap();
        seed_job(dir.path(), "brief", "the first one");
        let app = router(cron_state(dir.path()));
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/cron",
                Some(TEST_CSRF),
                Some(json!({"name": "brief", "schedule": "hourly", "prompt": "the second"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let jobs = eclipse_core::cron::load(dir.path()).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].prompt, "the first one");
    }

    #[tokio::test]
    async fn editing_a_job_rewrites_it_and_keeps_its_name() {
        let dir = tempfile::tempdir().unwrap();
        seed_job(dir.path(), "brief", "the old prompt");
        let app = router(cron_state(dir.path()));
        let r = app
            .clone()
            .oneshot(cron_req(
                "PUT",
                "/api/cron/brief",
                Some(TEST_CSRF),
                Some(json!({
                    "name": "brief",
                    "schedule": "weekly mon 09:00",
                    "prompt": "the new prompt",
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let jobs = eclipse_core::cron::load(dir.path()).unwrap();
        assert_eq!(jobs.len(), 1, "an edit is not an append");
        assert_eq!(
            jobs[0].schedule,
            eclipse_core::cron::Schedule::parse("weekly mon 09:00").unwrap()
        );
        assert_eq!(jobs[0].prompt, "the new prompt");
    }

    #[tokio::test]
    async fn a_rename_through_the_edit_route_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        seed_job(dir.path(), "brief", "keep me");
        let app = router(cron_state(dir.path()));
        let r = app
            .clone()
            .oneshot(cron_req(
                "PUT",
                "/api/cron/brief",
                Some(TEST_CSRF),
                Some(json!({"name": "digest", "schedule": "hourly", "prompt": "moved"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let jobs = eclipse_core::cron::load(dir.path()).unwrap();
        assert_eq!(jobs[0].name, "brief");
        assert_eq!(jobs[0].prompt, "keep me");
    }

    #[tokio::test]
    async fn a_job_switched_off_stays_in_the_file_and_stops_firing() {
        let dir = tempfile::tempdir().unwrap();
        seed_job(dir.path(), "brief", "keep me");
        let app = router(cron_state(dir.path()));
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/cron/brief/enabled",
                Some(TEST_CSRF),
                Some(json!({"enabled": false})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = body_text(r).await;
        let view: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(view["enabled"], false, "{body}");
        assert!(
            view["next_ms"].is_null(),
            "a disabled job has no next fire: {body}"
        );
        let jobs = eclipse_core::cron::load(dir.path()).unwrap();
        assert_eq!(jobs.len(), 1, "switching off is not deleting");
        assert_eq!(jobs[0].prompt, "keep me");
    }

    #[tokio::test]
    async fn removing_a_job_keeps_its_run_logs() {
        let dir = tempfile::tempdir().unwrap();
        seed_job(dir.path(), "brief", "x");
        eclipse_core::cron::write_run(
            dir.path(),
            "brief",
            1_700_000_000_000,
            "# brief\n\n---\n\nit ran\n",
        )
        .unwrap();
        let app = router(cron_state(dir.path()));
        let r = app
            .clone()
            .oneshot(cron_req("DELETE", "/api/cron/brief", Some(TEST_CSRF), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(eclipse_core::cron::load(dir.path()).unwrap().is_empty());
        assert_eq!(
            eclipse_core::cron::recent_runs(dir.path(), "brief", 5).len(),
            1,
            "the record of what ran outlives the job"
        );
        // And a second removal is a 404, not a silent success.
        let r = app
            .clone()
            .oneshot(cron_req("DELETE", "/api/cron/brief", Some(TEST_CSRF), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_logs_route_answers_with_the_text_after_the_header() {
        let dir = tempfile::tempdir().unwrap();
        seed_job(dir.path(), "brief", "x");
        eclipse_core::cron::write_run(
            dir.path(),
            "brief",
            1_700_000_000_000,
            "# brief — 2026-11-13 23:13\n\nschedule every 30m\n\n---\n\nthe answer\n",
        )
        .unwrap();
        let app = router(cron_state(dir.path()));
        let body = body_text(
            app.oneshot(cron_req("GET", "/api/cron/brief/logs?limit=3", None, None))
                .await
                .unwrap(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        let runs = parsed["runs"].as_array().expect("runs");
        assert_eq!(runs.len(), 1, "{body}");
        assert_eq!(runs[0]["answer"], "the answer");
        assert_eq!(runs[0]["truncated"], false);
        assert!(runs[0]["text"].as_str().unwrap().contains("the answer"));
    }

    #[tokio::test]
    async fn run_now_answers_before_the_tick_finishes() {
        let _env = cron_env().lock().await;
        // A stand-in for `eclipse`, in the tree rather than /tmp, that records its arguments and
        // takes a second — long enough that a handler waiting for it would time the request out.
        let dir = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(std::process::id().to_string())
            .join("cron-run");
        std::fs::create_dir_all(&fixture).unwrap();
        let stub = fixture.join("eclipse");
        let seen = fixture.join("seen.txt");
        let _ = std::fs::remove_file(&seen);
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nsleep 2\n",
                seen.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        seed_job(dir.path(), "brief", "x");
        // SAFETY-adjacent: the variable is read only by `eclipse_bin`, and this is the only test
        // that starts a process.
        std::env::set_var("ECLIPSE_BIN", &stub);
        let app = router(cron_state(dir.path()));
        let started = std::time::Instant::now();
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/cron/brief/run",
                Some(TEST_CSRF),
                None,
            ))
            .await
            .unwrap();
        let took = started.elapsed();
        std::env::remove_var("ECLIPSE_BIN");
        let status = r.status();
        let answer = body_text(r).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(
            took < std::time::Duration::from_millis(1500),
            "the handler waited for the tick ({took:?})"
        );
        // The process did start, with the arguments the tick takes.
        let mut seen_text = String::new();
        for _ in 0..50 {
            if let Ok(t) = std::fs::read_to_string(&seen) {
                if t.contains("cron run brief") {
                    seen_text = t;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            seen_text.contains("cron run brief"),
            "the stub saw: {seen_text:?}"
        );

        // `#397`: the answer names the pid, and a `Child` that is dropped is never reaped — so the
        // finished tick stayed a zombie for as long as the dashboard ran, one per click. The stub
        // exits on its own; a process still under /proc well after that is one nobody waited for.
        let parsed: serde_json::Value = serde_json::from_str(&answer).expect("the answer is json");
        let pid = parsed["pid"].as_u64().expect("the answer names the pid");
        let mut reaped = false;
        for _ in 0..40 {
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                reaped = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        assert!(
            reaped,
            "/proc/{pid} is still there: the spawned tick was never reaped"
        );
    }

    /// `#398`: the job was found in *this* dashboard's profile, so the tick has to be started in it.
    /// A child that resolves the default profile instead answers 202 with a pid and runs a job the
    /// page is not polling — the run never appears where the operator is looking.
    #[tokio::test]
    async fn the_started_tick_is_told_the_profile_and_config_this_dashboard_uses() {
        let _env = cron_env().lock().await;
        let dir = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(std::process::id().to_string())
            .join("cron-profile");
        std::fs::create_dir_all(&fixture).unwrap();
        let stub = fixture.join("eclipse");
        let seen = fixture.join("seen.txt");
        let _ = std::fs::remove_file(&seen);
        std::fs::write(
            &stub,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n", seen.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        seed_job(dir.path(), "brief", "x");
        let config = dir.path().join("config.toml");
        let st = Arc::try_unwrap(state(dir.path(), true))
            .unwrap_or_else(|_| panic!("a state built here is not shared yet"))
            .with_cron_root(dir.path().to_path_buf())
            .with_config_path(Some(config.clone()), Some("work".into()));
        std::env::set_var("ECLIPSE_BIN", &stub);
        let r = router(Arc::new(st))
            .oneshot(cron_req(
                "POST",
                "/api/cron/brief/run",
                Some(TEST_CSRF),
                None,
            ))
            .await
            .unwrap();
        std::env::remove_var("ECLIPSE_BIN");
        assert_eq!(r.status(), StatusCode::ACCEPTED);

        let mut said = String::new();
        for _ in 0..50 {
            if let Ok(t) = std::fs::read_to_string(&seen) {
                if t.contains("cron run brief") {
                    said = t;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(said.contains("cron run brief"), "the stub saw: {said:?}");
        assert!(
            said.contains("--profile work"),
            "the tick was started without this dashboard's profile: {said:?}"
        );
        assert!(
            said.contains(&format!("--config {}", config.display())),
            "the tick was started without this dashboard's config: {said:?}"
        );
    }

    /// `#379`: an unnamed picture used to fall back to `item.value` for its name, so a 2 MB
    /// screenshot's whole data URL landed in the message text — and from there in the store, the
    /// preview column, the FTS row and the naming call.
    #[test]
    fn an_unnamed_picture_does_not_put_its_data_url_in_the_text() {
        let (said, pictures) = compose_attachments(
            "what is this?",
            &[Attachment {
                kind: "image".into(),
                name: String::new(),
                value: "data:image/png;base64,iVBORw0KGgo=".into(),
            }],
        )
        .unwrap();
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].name, "picture");
        assert!(
            said.contains("--- attached picture: picture (image/png) ---"),
            "{said}"
        );
        assert!(!said.contains("base64"), "the data URL is not text: {said}");
    }

    /// `#382`: the body cap is derived from what the attachment rules allow. It used to be 4 MiB
    /// while 8 × 2 MiB pictures were promised, so two honest 2 MiB pictures (5.6 MB of base64) were
    /// refused with advice that does not apply to a picture.
    #[test]
    fn the_body_cap_fits_the_pictures_the_rules_allow() {
        let picture_in_base64 = eclipse_core::message::MAX_PICTURE_BYTES / 3 * 4;
        assert!(
            CHAT_BODY_LIMIT > 2 * picture_in_base64,
            "two 2 MiB pictures are {pictures} of data URL and the cap is {CHAT_BODY_LIMIT}",
            pictures = 2 * picture_in_base64
        );
        assert!(
            CHAT_BODY_LIMIT > MAX_ATTACHMENTS / 2 * picture_in_base64,
            "half a turn of pictures must fit: {CHAT_BODY_LIMIT}"
        );
    }

    // -----------------------------------------------------------------------------------------
    // MCP: the same `[[mcp]]` entries `eclipse mcp list` prints
    // -----------------------------------------------------------------------------------------

    /// A dashboard whose `config.toml` is the temp directory's, holding exactly `text`.
    fn mcp_state(dir: &std::path::Path, text: &str) -> Shared {
        std::fs::write(dir.join("config.toml"), text).unwrap();
        state_with(dir, true, Some(dir.join("config.toml")))
    }

    /// The core `mcp.rs` test server, cut down to what a listing needs: it answers `initialize`
    /// and lists two tools, so the pane can show a real handshake and a real count.
    const FAKE_MCP: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid, method = msg.get("id"), msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05",
              "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "0"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo_text", "description": "Echo", "inputSchema": {"type": "object"}},
            {"name": "read_note", "description": "Read", "inputSchema": {"type": "object"}}]}})
"#;

    fn fake_mcp(dir: &std::path::Path) -> String {
        let path = dir.join("fake_mcp.py");
        std::fs::write(&path, FAKE_MCP).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn servers_of(body: &str) -> Vec<serde_json::Value> {
        let parsed: serde_json::Value = serde_json::from_str(body).expect("json");
        parsed["servers"]
            .as_array()
            .expect("a servers array")
            .clone()
    }

    /// `#505`: the endpoint the problems pane reads. Its shape is the contract with the page —
    /// `summary`, `problems[]` with a kind, and `checked[]` so an empty list is visibly a search
    /// that found nothing rather than one that never ran.
    #[tokio::test]
    async fn the_problems_endpoint_answers_the_shape_the_pane_renders() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(mcp_state(dir.path(), "[provider]\nmodel = \"m\"\n"));
        let body = body_text(
            app.oneshot(cron_req("GET", "/api/problems", None, None))
                .await
                .unwrap(),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert!(parsed["summary"].is_string(), "{body}");
        assert!(parsed["problems"].is_array(), "{body}");
        let checked = parsed["checked"].as_array().expect("checked is an array");
        assert!(
            checked
                .iter()
                .any(|c| c.as_str().is_some_and(|s| s.starts_with("skill root:"))),
            "the readout says what was searched: {body}"
        );
        // Every problem that is there carries the two fields the table has columns for.
        for problem in parsed["problems"].as_array().expect("an array") {
            assert!(problem["kind"].is_string(), "{problem}");
            assert!(problem["text"].is_string(), "{problem}");
        }
    }

    /// A config this process could not load is the loudest problem of all, and it is not one of
    /// the loaders': it stopped them from running. The pane puts it first, so it is its own field.
    #[tokio::test]
    async fn a_config_that_did_not_load_is_reported_beside_the_loader_problems() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let app = router(Arc::new(authed(
            None,
            store,
            "test-<model>",
            Some("provider.base_url is not set".into()),
        )));
        let body = body_text(
            app.oneshot(cron_req("GET", "/api/problems", None, None))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            body.contains("provider.base_url is not set"),
            "the loader line is carried: {body}"
        );
    }

    #[tokio::test]
    async fn an_mcp_entry_in_the_file_is_listed_with_its_source_and_tools() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_mcp(dir.path());
        let app = router(mcp_state(
            dir.path(),
            &format!(
                "[[mcp]]\nname = \"docs\"\ncommand = \"python3\"\nargs = [\"{script}\"]\n\
                 timeout_secs = 20\n"
            ),
        ));
        let body = body_text(
            app.oneshot(cron_req("GET", "/api/mcp", None, None))
                .await
                .unwrap(),
        )
        .await;
        let row = servers_of(&body)
            .into_iter()
            .find(|r| r["name"] == "docs")
            .unwrap_or_else(|| panic!("the entry is not in the list: {body}"));
        // The source says which file the row came from — the fact the issue was filed about.
        assert_eq!(row["source"], "config:mcp:docs", "{body}");
        assert_eq!(row["tools"], 2, "{body}");
        assert_eq!(row["started"], true, "{body}");
        // The listing reports what the server answered, not what the file promised.
        assert_eq!(row["protocol"], "2024-11-05", "{body}");
        assert_eq!(row["server_name"], "fake", "{body}");
    }

    #[tokio::test]
    async fn switching_an_mcp_server_off_reaches_the_file_and_the_list_agrees() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(mcp_state(
            dir.path(),
            "[[mcp]]\nname = \"ghost\"\ncommand = \"/nonexistent/eclipse-test-mcp\"\n",
        ));
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/mcp/ghost/enabled",
                Some(TEST_CSRF),
                Some(json!({"enabled": false})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = body_text(r).await;
        let row: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(row["disabled"], true, "{body}");
        // Switched off means *not started*: it must not read as a green row it never earned.
        assert_eq!(row["started"], false, "{body}");
        assert_eq!(row["tools"], 0, "{body}");
        // The file, not the page, is what the next run loads.
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.contains("disabled = true"), "{text}");
        // And a listing built from that file agrees with the row the toggle answered.
        let listed = body_text(
            app.clone()
                .oneshot(cron_req("GET", "/api/mcp", None, None))
                .await
                .unwrap(),
        )
        .await;
        let row = servers_of(&listed)
            .into_iter()
            .find(|r| r["name"] == "ghost")
            .expect("switching off is not deleting");
        assert_eq!(row["disabled"], true, "{listed}");
        // Back on: the writer's counterpart, and the list follows the file again.
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/mcp/ghost/enabled",
                Some(TEST_CSRF),
                Some(json!({"enabled": true})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.contains("disabled = false"), "{text}");
    }

    #[tokio::test]
    async fn adding_a_server_writes_the_entry_a_duplicate_refuses_and_a_removal_takes() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_mcp(dir.path());
        let app = router(mcp_state(
            dir.path(),
            "# mcp servers live below this note\n",
        ));
        let add = json!({"name": "docs", "command": "python3", "args": [script], "policy": "ask"});
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/mcp",
                Some(TEST_CSRF),
                Some(add.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        let body = body_text(r).await;
        let row: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(row["source"], "config:mcp:docs", "{body}");
        assert_eq!(row["tools"], 2, "{body}");
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(
            text.contains("# mcp servers live below this note"),
            "{text}"
        );

        // The same name again is the writer's own refusal, in its own words.
        let r = app
            .clone()
            .oneshot(cron_req("POST", "/api/mcp", Some(TEST_CSRF), Some(add)))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let body = body_text(r).await;
        assert!(body.contains("is already declared at line"), "{body}");
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert_eq!(text.matches("[[mcp]]").count(), 1, "{text}");

        // An entry that mixes the transports is refused by the check the loader runs.
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/mcp",
                Some(TEST_CSRF),
                Some(json!({"name": "mixed", "transport": "http", "command": "python3"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let body = body_text(r).await;
        assert!(body.contains("that entry is not usable"), "{body}");

        // Remove: the block goes, and the list no longer sees a server.
        let r = app
            .clone()
            .oneshot(cron_req("DELETE", "/api/mcp/docs", Some(TEST_CSRF), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(!text.contains("[[mcp]]"), "{text}");
        let listed = body_text(
            app.clone()
                .oneshot(cron_req("GET", "/api/mcp", None, None))
                .await
                .unwrap(),
        )
        .await;
        assert!(servers_of(&listed).is_empty(), "{listed}");

        // And removing what is not there is the writer's sentence, not silence.
        let r = app
            .oneshot(cron_req("DELETE", "/api/mcp/docs", Some(TEST_CSRF), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    /// `#517`: the pane calls itself an editor and can now edit. One field changes, and every
    /// other byte of the file — the neighbouring entry, both comments, the entry's own policy
    /// line — is what it was.
    #[tokio::test]
    async fn editing_an_entry_changes_one_field_and_leaves_the_neighbours_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let before = "# the ghost\n[[mcp]]\nname = \"ghost\"\ncommand = \"/nonexistent/one\"\n\n\
                      # the other one\n[[mcp]]\nname = \"other\"\n\
                      command = \"/nonexistent/two\"\npolicy = \"allow\"\n";
        let app = router(mcp_state(dir.path(), before));
        let r = app
            .clone()
            .oneshot(cron_req(
                "PUT",
                "/api/mcp/other",
                Some(TEST_CSRF),
                Some(json!({
                    "name": "other",
                    "command": "/nonexistent/three",
                    "policy": "allow",
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", body_text(r).await);
        let after = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert_eq!(
            after,
            before.replace("/nonexistent/two", "/nonexistent/three"),
            "an edit is not a remove and an add:\n{after}"
        );

        // The row the page adopts is the row the listing gives.
        let listed = body_text(
            app.clone()
                .oneshot(cron_req("GET", "/api/mcp", None, None))
                .await
                .unwrap(),
        )
        .await;
        let row = servers_of(&listed)
            .into_iter()
            .find(|r| r["name"] == "other")
            .expect("the edited entry is still listed");
        assert_eq!(row["program"], "/nonexistent/three", "{listed}");
        assert_eq!(row["args"], json!([]), "{listed}");
    }

    /// `token_env` is a field of the form now, and the value written is the *variable name*. The
    /// listing says in one word whether that variable resolves — this is where a server that
    /// cannot authenticate is visible without pressing anything.
    #[tokio::test]
    async fn a_token_env_typed_in_the_form_is_written_and_the_listing_says_whether_it_resolves() {
        let dir = tempfile::tempdir().unwrap();
        // The variable lives in the process environment: that is the half of the lookup a test can
        // set without touching the machine's own `~/.eclipse`. The `.env` half is `mcp.rs`'s.
        // A name built at runtime keeps this a test detail rather than a variable the build reads.
        let key = format!("ECLIPSE_TEST_WEB_MCP_TOKEN{}", "_SET");
        std::env::set_var(&key, "kept-here");
        let before = "[[mcp]]\nname = \"ha\"\ntransport = \"http\"\n\
                      url = \"http://127.0.0.1:9/api/mcp\"\n";
        let app = router(mcp_state(dir.path(), before));
        let put = |token: String| {
            json!({
                "name": "ha",
                "transport": "http",
                "url": "http://127.0.0.1:9/api/mcp",
                "token_env": token,
            })
        };
        let r = app
            .clone()
            .oneshot(cron_req(
                "PUT",
                "/api/mcp/ha",
                Some(TEST_CSRF),
                Some(put(key.clone())),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = body_text(r).await;
        let row: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(row["token_env"], key.as_str(), "{body}");
        assert_eq!(row["token"], "env", "it resolves: {body}");
        assert!(
            !body.contains("kept-here"),
            "the row carries the word, never the value: {body}"
        );
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(
            text.contains(&format!("token_env = \"{key}\"")),
            "the variable name is what the file carries: {text}"
        );

        // A variable nothing sets is `unset` in the row, beside the entry it dooms.
        let absent = format!("{key}_UNSET");
        let r = app
            .clone()
            .oneshot(cron_req(
                "PUT",
                "/api/mcp/ha",
                Some(TEST_CSRF),
                Some(put(absent.clone())),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = body_text(r).await;
        let row: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(row["token"], "unset", "{body}");
        assert_eq!(row["token_env"], absent.as_str(), "{body}");
        std::env::remove_var(&key);
    }

    /// An edit that names nothing is a 404 with a sentence, a body that is not JSON never reaches
    /// the writer, and a rename is refused rather than done — none of the three touches the file.
    #[tokio::test]
    async fn an_unknown_entry_is_a_404_a_bad_body_and_a_rename_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let before = "[[mcp]]\nname = \"ghost\"\ncommand = \"/nonexistent/one\"\n";
        let app = router(mcp_state(dir.path(), before));
        let config = dir.path().join("config.toml");

        let r = app
            .clone()
            .oneshot(cron_req(
                "PUT",
                "/api/mcp/nope",
                Some(TEST_CSRF),
                Some(json!({"command": "/nonexistent/any"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let body = body_text(r).await;
        assert!(body.contains("no `[[mcp]]` entry for `nope`"), "{body}");

        // A body axum cannot parse: the handler never runs, so the writer cannot have run either.
        let r = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("PUT")
                    .uri("/api/mcp/ghost")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", "null")
                    .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                    .header(CSRF_HEADER, TEST_CSRF)
                    .header("content-type", "application/json")
                    .body(Body::from("{\"command\": "))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            !r.status().is_success(),
            "a malformed body is not a saved entry: {}",
            body_text(r).await
        );

        let r = app
            .clone()
            .oneshot(cron_req(
                "PUT",
                "/api/mcp/ghost",
                Some(TEST_CSRF),
                Some(json!({"name": "renamed", "command": "/nonexistent/one"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let body = body_text(r).await;
        assert!(body.contains("an edit does not rename"), "{body}");

        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            before,
            "three refusals, and the file is exactly what it was"
        );
    }

    // ---------------------------------------------------------------------------------------
    // `#509`: the Bots tab. A bot is a declaration plus one conversation; these hold the three
    // things the page promises — the tab exists only when a bot does, opening one reuses its
    // session with `origin = bot:<name>`, and that session is not in the human's own list.
    // ---------------------------------------------------------------------------------------

    /// A config with one bot, written to `dir/config.toml`, and the state that serves it. The
    /// instructions are a real file, so the prompt view reads disk rather than a remembered copy.
    fn bot_state(dir: &std::path::Path) -> (Shared, std::path::PathBuf) {
        let ws = dir.join("ws");
        std::fs::create_dir_all(ws.join(".eclipse/skills/one")).unwrap();
        std::fs::write(
            ws.join(".eclipse/skills/one/SKILL.md"),
            "---\nname: one\ndescription: the skill this bot declared\n---\nbody one\n",
        )
        .unwrap();
        let instructions = dir.join("nox.md");
        std::fs::write(&instructions, "you are nox, and this is your own prompt\n").unwrap();
        let config = dir.join("config.toml");
        std::fs::write(
            &config,
            format!(
                r#"
[provider]
base_url = "http://127.0.0.1:1/v1"
model = "test"
api_key = "k"

[sessions]
dir = {sessions:?}

[tools]
workspace_root = {workspace:?}

[bots.nox]
instructions = {instructions:?}
skills = ["one"]
adapter = "telegram"
"#,
                sessions = dir.join("sessions").display().to_string(),
                workspace = ws.display().to_string(),
                instructions = instructions.display().to_string(),
            ),
        )
        .unwrap();
        let cfg = eclipse_core::config::Config::from_file(&config).unwrap();
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env = |key: &str| (key == "HOME").then(|| home.display().to_string());
        let store = SessionStore::new(cfg.sessions_dir(&env).unwrap());
        let agent = Arc::new(Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        ));
        let st = authed(Some(agent), store, "test-<model>", None)
            .with_config_path(Some(config), None)
            .with_bots(&cfg, &env);
        (Arc::new(st), instructions)
    }

    #[tokio::test]
    async fn a_page_with_no_bots_carries_no_bots_tab() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let page = body_text(app.oneshot(get_req("/", "127.0.0.1:8787")).await.unwrap()).await;
        assert!(
            !page.contains("id=\"bots\""),
            "a config with no bots grew a Bots button: the Sessions tab is not unchanged"
        );
        assert!(
            !page.contains("<section id=\"botspane\""),
            "the pane is in the page with no bots"
        );
        assert!(
            page.contains("<ul id=\"sessions\">"),
            "the session list is still there"
        );
    }

    #[tokio::test]
    async fn a_declared_bot_lists_and_opens_one_session_with_its_own_origin() {
        let dir = tempfile::tempdir().unwrap();
        let (st, _) = bot_state(dir.path());
        let app = router(st.clone());

        let listed = body_text(
            app.clone()
                .oneshot(get_req("/api/bots", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let rows: Vec<serde_json::Value> = serde_json::from_str(&listed).unwrap();
        assert_eq!(rows.len(), 1, "{listed}");
        assert_eq!(rows[0]["name"], "nox");
        assert_eq!(
            rows[0]["lane"], "telegram",
            "the declaration's lane is what the row says"
        );
        assert!(rows[0]["last_session"].is_null(), "it has not spoken yet");
        assert!(rows[0]["problem"].is_null(), "{listed}");

        let open = |app: axum::Router| async move {
            body_text(
                app.oneshot(
                    HttpRequest::post("/api/bots/nox/open")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                        .header(CSRF_HEADER, TEST_CSRF)
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .await
        };
        // `#1494`: opening reads a conversation; it does not mint one. A bot that has never spoken
        // says so, because a row made here would be an empty line nobody ever talks in — the
        // dashboard answers what it opens, and the bot answers on its lane.
        let first: serde_json::Value = serde_json::from_str(&open(app.clone()).await).unwrap();
        assert!(
            first["session_id"].is_null(),
            "opening a silent bot handed out a conversation: {first}"
        );
        assert!(
            first["why"]
                .as_str()
                .unwrap_or_default()
                .contains("first message"),
            "the refusal does not say where a conversation comes from: {first}"
        );
        assert!(
            st.store.bot_conversation("nox").unwrap().is_none(),
            "opening the tab minted an empty conversation"
        );

        // Then the bot speaks on its lane: one row, and the tab reads that one — twice, the same one.
        let id = st.store.bot_session("nox").unwrap();
        st.store
            .append(&id, &Message::user("from the lane"))
            .unwrap();
        for _ in 0..2 {
            let shown: serde_json::Value = serde_json::from_str(&open(app.clone()).await).unwrap();
            assert_eq!(
                shown["session_id"].as_str(),
                Some(id.as_str()),
                "the tab did not read the conversation the lane is on: {shown}"
            );
        }
        assert_eq!(
            st.store.origin(&id).unwrap().as_deref(),
            Some("bot:nox"),
            "the row the send path reads its identity from"
        );

        // `#1494`, reversing `#509`: the sidebar carries it now, badged — a conversation held on a
        // phone is one a person can open where they read their own.
        let mine = body_text(
            app.clone()
                .oneshot(get_req("/api/sessions", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            mine.contains(&id),
            "a lane's conversation is missing from the sidebar: {mine}"
        );
        assert!(
            mine.contains("bot:nox"),
            "the row does not say where it came from: {mine}"
        );

        // And the bot itself has an agent with its own prompt, which is what makes the turn run
        // under its instructions rather than the dashboard's.
        let bots = st.bots();
        let agent = bots.agent("nox").unwrap().as_ref().unwrap();
        assert!(agent.system_prompt().contains("you are nox"));
    }

    /// `#1494`, reversing `#573`/`#509` on purpose: **the front decides who answers**, and `origin`
    /// is provenance. A `bot:<name>` row opened in the dashboard runs on the dashboard's agent — its
    /// instructions, its memory, its skills — while the row keeps saying `bot:nox` so the sidebar
    /// and the Bots tab can still show where it came from. The lane is the other half of the rule:
    /// it always answers on its bot's agent, whichever row its pointer names.
    #[tokio::test]
    async fn a_lane_row_in_the_dashboard_runs_on_the_dashboards_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (st, _) = bot_state(dir.path());
        // The conversation the lane is on (`#1494`: the dashboard reads it, it no longer mints one).
        let id = st.store.bot_session("nox").unwrap();
        st.store
            .append(&id, &Message::user("from the lane"))
            .unwrap();

        let bots = st.bots();
        let bot = bots.agent("nox").unwrap().as_ref().unwrap();
        let own = st.agent().expect("the dashboard's own agent");

        // `/compress` is answered by the front's agent, so the row says what happened instead of
        // refusing or compacting the bot's context from the dashboard.
        let answered = crate::verb::serve(
            &st,
            Front::Web,
            eclipse_core::commands::lookup("/compress").expect("the command is in the table"),
            "",
            Some(&id),
            None,
        )
        .await;
        assert!(!answered.refused, "{}", answered.text);
        assert!(answered.text.contains("compacting"), "{}", answered.text);
        assert!(
            own.compaction_armed(),
            "`/compress` in the dashboard did not arm the dashboard's agent"
        );
        assert!(
            !bot.compaction_armed(),
            "the dashboard's `/compress` armed the bot's agent — the front decides, not the row"
        );

        // The same verb handed the lane's bot arms the bot's agent instead: the rule is the front,
        // and both halves of it are one function.
        let answered = crate::verb::serve(
            &st,
            Front::Telegram,
            eclipse_core::commands::lookup("/compress").expect("the command is in the table"),
            "",
            Some(&id),
            Some("nox"),
        )
        .await;
        assert!(!answered.refused, "{}", answered.text);
        assert!(
            bot.compaction_armed(),
            "the lane's `/compress` did not arm its own bot's agent"
        );
        assert!(bot.system_prompt().contains("you are nox"));
    }

    #[tokio::test]
    async fn a_bot_conversation_is_cleared_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (st, _) = bot_state(dir.path());
        let app = router(st.clone());
        let open = |app: axum::Router, uri: &'static str| async move {
            let r = app
                .oneshot(
                    HttpRequest::post(uri)
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                        .header(CSRF_HEADER, TEST_CSRF)
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            (r.status(), body_text(r).await)
        };
        // The conversation exists because the lane wrote it (`#1494`: the dashboard reads, it does
        // not mint).
        let first = st.store.bot_session("nox").unwrap();
        st.store
            .append(&first, &Message::user("from the lane"))
            .unwrap();

        let (status, body) = open(app.clone(), "/api/bots/nox/clear").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let cleared: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(cleared["archived"], 1);
        assert!(
            cleared["session_id"].is_null(),
            "clearing opened the next conversation itself: {body}"
        );
        // Nothing is left to read until the bot speaks again, which is the point: an empty row in
        // the tab is not a conversation.
        assert!(
            st.store.bot_conversation("nox").unwrap().is_none(),
            "a fresh empty conversation was left behind"
        );
        let again: serde_json::Value =
            serde_json::from_str(&open(app.clone(), "/api/bots/nox/open").await.1).unwrap();
        assert!(
            again["session_id"].is_null(),
            "the cleared bot handed out a conversation: {again}"
        );

        // Filed away, not deleted: the old row is still there and says it is archived.
        assert!(st.store.exists(&first), "clearing deleted the transcript");
        let bots = st.store.list_bots().unwrap();
        assert_eq!(bots[0].sessions, 1, "the archived conversation is counted");
        assert!(bots[0].archived, "and the tab can still say it happened");
        assert_eq!(
            bots[0].messages, 1,
            "the archived words are still counted: {bots:?}"
        );
    }

    #[tokio::test]
    async fn the_prompt_view_reads_the_instructions_file_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (st, instructions) = bot_state(dir.path());
        // Edited after startup: the pane answers "who is this bot" as it is now, not as it was
        // when the process was built.
        std::fs::write(
            &instructions,
            "you are nox, rewritten after the process started\n",
        )
        .unwrap();
        let app = router(st);
        let body = body_text(
            app.oneshot(get_req("/api/bots/nox/prompt", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let data: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(data["name"], "nox");
        assert!(
            data["instructions"]["body"]
                .as_str()
                .unwrap_or_default()
                .contains("rewritten after the process started"),
            "{body}"
        );
        assert_eq!(data["skills"], serde_json::json!(["one"]));
        assert_eq!(data["adapter"], "telegram");
    }

    /// `#171`: a person who has never fanned a task out gets the page they had — no button, no
    /// pane, no `main.flares`. The same rule the Bots tab keeps, decided the same way: the server
    /// leaves the markup out, so there is no CSS rule to remember and nothing to reach.
    #[tokio::test]
    async fn a_page_with_no_flare_runs_carries_no_flares_tab() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let page = body_text(app.oneshot(get_req("/", "127.0.0.1:8787")).await.unwrap()).await;
        assert!(
            !page.contains("id=\"flares\""),
            "a person with no flare runs grew a Flares button"
        );
        assert!(
            !page.contains("<section id=\"flarespane\""),
            "the pane is in the page with no runs to show"
        );
        // The stylesheet is one block for every view and stays: it is inert without the pane, the
        // same way the Bots tab's rules are. What must not be there is anything to reach.
        assert!(
            page.contains("main.flares #flarespane"),
            "the tab's styles are part of the page, not spliced with it"
        );
        assert!(
            page.contains("<ul id=\"sessions\">"),
            "the session list is still there"
        );
    }

    /// `#171`: the tab is the run ledger read back — a run, its children, and the one write the
    /// page is allowed. Both child shapes are here, because drawing them the same way is the bug
    /// this test exists for: one that ran (a session, a cost) and one that was **dropped** (no
    /// session, no cost, a reason). A dropped child's tokens are `null`, never `0` — a zero would
    /// read as a flare that ran for free.
    #[tokio::test]
    async fn a_flare_run_lists_its_children_and_a_cancel_reaches_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.store.clone();
        store
            .begin_flare_run(
                "run-1",
                "audit the retry paths",
                &["local".to_string(), "cloud".to_string()],
                2,
                "web",
            )
            .unwrap();
        store.begin_flare("flare-child-1", "run-1", 1).unwrap();
        store
            .flare_job_running("run-1", 1, "local", "flare-child-1")
            .unwrap();
        store
            .flare_job_done(&FlareJobRow {
                run_id: "run-1".into(),
                n: 1,
                route: "local".into(),
                session_id: Some("flare-child-1".into()),
                state: "done".into(),
                prompt_tokens: Some(1200),
                completion_tokens: Some(340),
                iterations: 2,
                why: None,
            })
            .unwrap();
        store
            .flare_job_done(&FlareJobRow {
                run_id: "run-1".into(),
                n: 2,
                route: "cloud".into(),
                session_id: None,
                state: "dropped".into(),
                prompt_tokens: None,
                completion_tokens: None,
                iterations: 0,
                why: Some("the run was cancelled before it started".into()),
            })
            .unwrap();
        store
            .finish_flare_run("run-1", "cancelled", Some(1200), Some(340), 2)
            .unwrap();
        let app = router(st);

        // The other half of the rule above: with a run on the ledger, the button and the pane are
        // in the page. The tab is a class on `<main>`, like every other view.
        let page = body_text(
            app.clone()
                .oneshot(get_req("/", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            page.contains("id=\"flares\""),
            "the sidebar has no Flares button"
        );
        assert!(
            page.contains("<section id=\"flarespane\""),
            "the pane is missing"
        );
        assert!(
            page.contains("main.flares #flarespane"),
            "the pane's styles came with the page"
        );

        let listed = body_text(
            app.clone()
                .oneshot(get_req("/api/flares", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let rows: Vec<serde_json::Value> = serde_json::from_str(&listed).unwrap();
        assert_eq!(rows.len(), 1, "{listed}");
        assert_eq!(rows[0]["id"], "run-1");
        assert_eq!(
            rows[0]["jobs"], 2,
            "the count the run planned, not the children that started"
        );
        assert_eq!(
            rows[0]["routes"],
            serde_json::json!(["local", "cloud"]),
            "the routes the run named"
        );
        assert_eq!(rows[0]["state"], "cancelled");
        assert_eq!(rows[0]["running"], false);
        assert_eq!(rows[0]["prompt_tokens"], 1200);

        let one = body_text(
            app.clone()
                .oneshot(get_req("/api/flares/run-1", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        let one: serde_json::Value = serde_json::from_str(&one).unwrap();
        assert_eq!(
            one["jobs"][0]["session_id"], "flare-child-1",
            "the session a click opens in the transcript view"
        );
        assert_eq!(one["jobs"][0]["completion_tokens"], 340);
        assert!(
            one["jobs"][1]["session_id"].is_null(),
            "a dropped child has no transcript"
        );
        assert!(
            one["jobs"][1]["prompt_tokens"].is_null(),
            "a dropped child costs nothing, and `null` is what the page turns into `?`"
        );
        assert_eq!(
            one["jobs"][1]["why"],
            "the run was cancelled before it started"
        );

        // The one write: the same flag `eclipse flares cancel` sets, answered with the sentence
        // that says what the flag does rather than claiming the children have stopped.
        let cancelled = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/flares/run-1/cancel")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                    .header(CSRF_HEADER, TEST_CSRF)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = cancelled.status();
        let body = body_text(cancelled).await;
        // `#1216`: `run-1` has already ended, so there is nothing to ask it for — the answer is
        // the row's own news, not the sentence a live run gets.
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body.contains("already finished"),
            "a settled run says so instead of reporting a request: {body}"
        );

        // The flag itself still lands on a run that is still going.
        store
            .begin_flare_run("run-live", "a task", &["local".into()], 1, "parent")
            .unwrap();
        let live = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/flares/run-live/cancel")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                    .header(CSRF_HEADER, TEST_CSRF)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let live_status = live.status();
        let live_body = body_text(live).await;
        assert_eq!(live_status, StatusCode::OK, "{live_body}");
        assert!(
            live_body.contains("next boundary"),
            "the answer says what a cancel does, not that it is done: {live_body}"
        );
        assert!(
            store.flare_cancel_requested("run-live").unwrap(),
            "the flag the run checks between children"
        );

        // A run nobody has is a 404 with a sentence, on the read as on the write.
        let missing = app
            .oneshot(get_req("/api/flares/nope", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    /// `#579`: a session title holding a placeholder reaches the page as text, not as template.
    /// The replacements ran in sequence over an already-substituted document, so a title could
    /// splice a real pane — a duplicate `id` and a `getElementById` bound to the broken copy.
    #[tokio::test]
    async fn a_session_title_holding_a_placeholder_reaches_the_page_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store.append(&id, &Message::user("a question")).unwrap();
        store.rename(&id, "{{FLARES_PANE}}").unwrap();
        let page = text(
            router(st)
                .oneshot(
                    HttpRequest::get("/")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(
            page.contains("{{FLARES_PANE}}"),
            "the title is text, and `{{FLARES_PANE}}` is empty in this config, so its absence \
             means the title was read as template"
        );
    }

    /// The same rule at its smallest: a value is copied out, never scanned.
    #[test]
    fn a_value_that_looks_like_a_placeholder_is_never_expanded() {
        let page = fill(
            "{{SESSIONS}}|{{BOTS_PANE}}",
            &[
                ("SESSIONS", "<li>{{BOTS_PANE}}</li>".to_string()),
                ("BOTS_PANE", "<section id=\"botspane\">".to_string()),
            ],
        );
        assert_eq!(
            page, "<li>{{BOTS_PANE}}</li>|<section id=\"botspane\">",
            "one pass over the template only"
        );
    }

    /// `#580`: every browser sends an `Origin` on a form post, so the presence of the header says
    /// nothing. Only `null` is the opaque origin the hint describes.
    #[tokio::test]
    async fn a_wrong_password_from_an_ordinary_origin_does_not_blame_a_null_origin() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let r = app
            .oneshot(
                HttpRequest::post("/login")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", "http://127.0.0.1:8787")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("token=wrong-token"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let page = text(r).await;
        assert!(
            !page.contains("Origin: null"),
            "a red herring for the one failure it describes: {page}"
        );
        assert!(page.contains("Wrong token"), "{page}");
    }

    /// `#581`: search includes archived sessions, so the listing that names the hits has to as
    /// well — otherwise every archived hit is rendered as a raw id.
    #[tokio::test]
    async fn an_archived_session_still_has_a_title_in_the_find_box() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let store = st.agent().unwrap().store().clone();
        let id = store.new_id();
        store
            .append(&id, &Message::user("the walrus migration"))
            .unwrap();
        store.rename(&id, "Harbour notes").unwrap();
        store.set_archived(&id, true).unwrap();
        let body = text(
            router(st)
                .oneshot(
                    HttpRequest::get("/api/search?q=walrus")
                        .header("host", "127.0.0.1:8787")
                        .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(
            body.contains("Harbour notes"),
            "a title, not an id — the query matched the message, so the name comes from the \
             listing: {body}"
        );
    }

    /// `#572`: a slash command carrying a session id is checked at the web boundary like every
    /// other write. Nothing is reachable with a bad id today — which is why the guard belongs here
    /// and not in whichever verb happens to validate next.
    #[tokio::test]
    async fn a_slash_command_with_a_bad_session_id_is_refused_at_the_web_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let resp = router(state(dir.path(), true))
            .oneshot(chat_req(json!({
                "message": "/archive",
                "session_id": "../../etc/passwd"
            })))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let said = text(resp).await;
        assert!(said.contains("invalid session id"), "{said}");
    }

    #[tokio::test]
    async fn audio_settings_appear_in_the_settings_api_catalogue() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, eclipse_core::config::starter_config().unwrap()).unwrap();
        let mut st = Arc::try_unwrap(state(dir.path(), true)).ok().unwrap();
        st.config_path = Some(cfg_path);
        let resp = router(Arc::new(st))
            .oneshot(
                HttpRequest::get("/api/settings")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = text(resp).await;
        for key in [
            "audio.transcribe",
            "audio.speak",
            "audio.allow_cloud",
            "audio.max_seconds",
        ] {
            assert!(body.contains(key), "missing {key} in /api/settings: {body}");
        }
    }

    #[tokio::test]
    async fn an_attached_audio_clip_is_transcribed_and_persisted_in_the_session_store() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let wav = eclipse_core::audio::silent_wav_one_second();
        let wav_url = eclipse_core::message::data_url("audio/wav", &wav);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stt_base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel::<Vec<u8>>();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                let n = s.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(idx) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(idx + 4);
                        let headers = String::from_utf8_lossy(&raw[..idx]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().ok();
                                }
                            }
                        }
                    }
                }
                if let (Some(hend), Some(clen)) = (header_end, content_len) {
                    if raw.len() >= hend + clen {
                        break;
                    }
                }
            }
            let reply = r#"{"text":"ship release notes before noon"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
            let _ = tx.send(raw);
        });

        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n\n\
                 [[provider.route]]\nname = \"aux-audio\"\nbase_url = \"{stt_base}\"\n\
                 model = \"whisper-large-v3\"\n\n[audio]\ntranscribe = \"aux-audio\"\n"
            ),
        )
        .unwrap();

        let mut st = Arc::try_unwrap(state(dir.path(), true)).ok().unwrap();
        st.config_path = Some(cfg_path);
        let store = st.store.clone();
        let resp = router(Arc::new(st))
            .oneshot(chat_req(json!({
                "message": "summarise this memo",
                "attachments": [{
                    "kind": "audio",
                    "name": "memo.wav",
                    "value": wav_url
                }]
            })))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let sse = text(resp).await;
        // `#1510`: a front does not invent a session id — the stream names the one it opened, and
        // that is the one this test reloads.
        let opened = sse
            .split("\"session_id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the stream names the session it opened")
            .to_string();

        let raw_multipart = rx.await.unwrap();
        assert!(String::from_utf8_lossy(&raw_multipart).contains("filename=\"memo.wav\""));
        assert!(raw_multipart
            .windows(wav.len())
            .any(|w| w == wav.as_slice()));

        let reloaded = store.load(&opened).expect("reload session from store");
        let user_msg = reloaded
            .iter()
            .find(|m| m.role == eclipse_core::message::Role::User)
            .and_then(|m| m.content.as_deref())
            .expect("persisted user message");
        assert!(
            user_msg.contains("transcript of memo.wav, written by whisper-large-v3"),
            "{user_msg}"
        );
        assert!(
            user_msg.contains("ship release notes before noon"),
            "{user_msg}"
        );
        assert!(!user_msg.to_ascii_lowercase().contains("i heard"));
    }

    /// `#713`: the dashboard lists the runs the registry holds, and the stop control signals the
    /// process — asserted against a real child, not against a rendered word.
    #[tokio::test]
    async fn the_dashboard_lists_background_runs_and_stops_one() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let registry = eclipse_core::tasks::Registry::new(&state_dir);
        let mut child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("spawn");
        let pid = child.id();
        let mut live = eclipse_core::tasks::Task::spawned("900-1-0", pid, "watch the build");
        live.state = eclipse_core::tasks::State::Running;
        registry.write(&live).unwrap();

        let st = Arc::new(
            authed(
                None,
                SessionStore::new(dir.path().join("sessions")),
                "m",
                None,
            )
            .with_task_root(state_dir),
        );
        let app = router(st);

        let v: serde_json::Value = serde_json::from_str(
            &text(
                app.clone()
                    .oneshot(get_req("/api/tasks", "127.0.0.1:8787"))
                    .await
                    .unwrap(),
            )
            .await,
        )
        .unwrap();
        let rows = v.as_array().expect("a list");
        assert_eq!(rows.len(), 1, "{v}");
        assert_eq!(rows[0]["session"], json!("900-1-0"));
        assert_eq!(rows[0]["state"], json!("running"));
        assert_eq!(rows[0]["alive"], json!(true));
        assert_eq!(rows[0]["prompt"], json!("watch the build"));

        let r = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/tasks/900-1-0/kill")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", format!("{SESSION_COOKIE}={LOGIN_ID}"))
                    .header(CSRF_HEADER, TEST_CSRF)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}", text(r).await);
        child.wait().expect("reap");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the signalled process is gone from the process table"
        );
    }

    /// `#713`: the sidebar line is in the page at zero and says `hidden`; with a run it carries the
    /// count. Asserted on the bytes, which is the only place the rule can be checked before a
    /// browser is involved.
    #[tokio::test]
    async fn the_background_button_is_hidden_at_zero_and_counts_when_there_are_runs() {
        let dir = tempfile::tempdir().unwrap();
        let st = Arc::new(
            authed(
                None,
                SessionStore::new(dir.path().join("sessions")),
                "m",
                None,
            )
            .with_task_root(dir.path().to_path_buf()),
        );
        let page = text(
            router(st)
                .oneshot(get_req("/", "127.0.0.1:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(page.contains("id=\"tasks\""), "the line is in the sidebar");
        assert!(
            page.contains("id=\"tasks\" type=\"button\" aria-expanded=\"false\" hidden"),
            "and it is hidden while the registry is empty"
        );
        assert!(
            page.contains("id=\"taskspane\""),
            "the pane is in the document"
        );
    }

    /// `#1191`: the panel above the composer is one session's, and the dashboard serves it for one
    /// session. The ledger is box-wide, so a run another session fired is history here once it has
    /// finished — and because a failed row is news, drawing one opened the section by itself on a
    /// conversation that had fired nothing.
    #[test]
    fn another_sessions_finished_run_is_neither_drawn_nor_news_on_the_page() {
        let finished = FlareRunRow {
            id: "run-theirs".into(),
            task: "audit the docs".into(),
            state: "failed".into(),
            routes: vec!["local".into()],
            jobs: 1,
            parent: Some("other".into()),
            started_ms: 1,
            finished_ms: Some(2),
            prompt_tokens: Some(10),
            completion_tokens: Some(1),
            iterations: 1,
        };
        let mut going = finished.clone();
        going.id = "run-going".into();
        going.state = "running".into();
        going.finished_ms = None;
        let scope = eclipse_core::panel::Scope::Session(Some("mine"));

        // A finished run of another session is history: no section at all, so nothing to open.
        let html = panel_html(None, &[], &[], &[], std::slice::from_ref(&finished), scope);
        assert!(html.contains("hidden"), "nothing to draw: {html}");
        assert!(!html.contains("run-theirs"), "{html}");

        // A run still going is drawn wherever it was started, and it is not news.
        let html = panel_html(
            None,
            &[],
            &[],
            &[],
            &[finished.clone(), going.clone()],
            scope,
        );
        assert!(
            html.contains("run-going"),
            "a run in flight is drawn: {html}"
        );
        assert!(
            !html.contains("run-theirs"),
            "the finished one is not: {html}"
        );

        // The repaint sees exactly what the served document saw.
        let panel = panel_json(None, &[], &[], &[], &[finished, going], scope);
        let sections = panel["sections"].as_array().expect("a stack");
        assert_eq!(sections.len(), 1, "one section: {panel}");
        assert_eq!(sections[0]["kind"], "flares");
        assert_eq!(sections[0]["rows"].as_array().expect("rows").len(), 1);
        assert_eq!(sections[0]["rows"][0]["run"], "run-going");
        assert_eq!(sections[0]["news"], false, "a run in flight is not news");
    }

    /// `#1191`: the route the page repaints from answers one session's stack. The bug was the
    /// *read*, not the builder — an unscoped `flare_runs` put another session's failed run under a
    /// conversation that had fired nothing, and a failed row is news, so the section opened itself.
    #[tokio::test]
    async fn the_activity_route_draws_only_this_sessions_finished_flares() {
        let dir = tempfile::tempdir().unwrap();
        let st = state_with(dir.path(), true, None);
        st.store
            .begin_flare_run(
                "run-theirs",
                "audit the docs",
                &["local".to_string()],
                1,
                "other-session",
            )
            .unwrap();
        st.store
            .finish_flare_run("run-theirs", "failed", Some(10), Some(1), 1)
            .unwrap();
        let r = router(st)
            .oneshot(get_req("/api/sessions/900-1-0/activity", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = body_text(r).await;
        assert!(
            !body.contains("run-theirs"),
            "another session's run is not this panel's: {body}"
        );
        // The count is the ledger's (zero runs of this session's), and a panel with nothing in it
        // is an empty stack — the section is what would have opened itself.
        assert!(
            body.contains("\"sections\":[]"),
            "no run of its own means no section to open: {body}"
        );
    }

    /// `#1166`: the JSON the page repaints the panel from says, per row, which id stops it — and
    /// only while the row is still going. A flare row's is its run, a background row's is its
    /// session, and a plan step, a queued word or a run that already ended is `null`, so the page
    /// never draws a control that could do nothing.
    #[test]
    fn the_activity_json_says_which_row_can_be_stopped() {
        let run = FlareRunRow {
            id: "run-7".into(),
            task: "audit the docs".into(),
            state: "running".into(),
            routes: vec!["fast".into()],
            jobs: 1,
            parent: Some("s1".into()),
            started_ms: 1,
            finished_ms: None,
            prompt_tokens: None,
            completion_tokens: None,
            iterations: 0,
        };
        let ended = FlareRunRow {
            id: "run-8".into(),
            state: "cancelled".into(),
            finished_ms: Some(2),
            ..run.clone()
        };
        let tasks = vec![
            eclipse_core::tasks::Row {
                session: "900-1-0".into(),
                state: "running",
                alive: true,
                pid: 1,
                age: "1m".into(),
                last: "tool shell".into(),
                prompt: "watch the build".into(),
                detail: String::new(),
            },
            eclipse_core::tasks::Row {
                session: "901-1-0".into(),
                state: "died",
                alive: false,
                pid: 2,
                age: "5m".into(),
                last: "tool shell".into(),
                prompt: "watch the tests".into(),
                detail: "gone".into(),
            },
        ];
        let queued = vec!["hold on".to_string()];
        let children: Vec<eclipse_core::tools_delegate::ChildRun> = Vec::new();
        // `#1191`: the runs a panel may show are this session's, so the fixture names one.
        let panel = panel_json(
            None,
            &tasks,
            &queued,
            &children,
            &[run, ended],
            eclipse_core::panel::Scope::Session(Some("s1")),
        );
        let sections = panel["sections"].as_array().expect("a stack");
        let section = |kind: &str| {
            sections
                .iter()
                .find(|s| s["kind"] == kind)
                .unwrap_or_else(|| panic!("no {kind} section"))
        };
        let stop = |kind: &str, n: usize| section(kind)["rows"][n]["stop"].clone();
        assert_eq!(stop("flares", 0), json!("run-7"), "a running run is stop");
        assert_eq!(
            stop("flares", 1),
            serde_json::Value::Null,
            "a run the ledger says was cancelled has nothing to stop"
        );
        assert_eq!(stop("background", 0), json!("900-1-0"));
        assert_eq!(
            stop("background", 1),
            serde_json::Value::Null,
            "a task that died is a read-out, not a control"
        );
        assert_eq!(stop("queued", 0), serde_json::Value::Null);
        assert_eq!(
            section("flares")["rows"][0]["run"],
            json!("run-7"),
            "the run id is on the row as well, so the page can say what it stopped"
        );
    }

    /// `#723`: the panel is in the bytes the server serves — five headers in the fixed order for a
    /// session that has a plan, a live background task, a message waiting, a finished child and a
    /// flare run the ledger is holding — and a session with one of them gets one header and no
    /// empty ones.
    #[tokio::test]
    async fn the_served_page_carries_the_five_panel_headers_in_their_fixed_order() {
        use eclipse_core::plans::{Item, Status as Step};
        let dir = tempfile::tempdir().unwrap();
        let tasks_root = dir.path().join("tasks");
        let st = match Arc::try_unwrap(state(dir.path(), true)) {
            Ok(mut st) => {
                st.task_root = Some(tasks_root.clone());
                Arc::new(st)
            }
            Err(_) => panic!("a state built here is not shared yet"),
        };
        let id = st.store.new_id();
        st.store
            .append(
                &id,
                &eclipse_core::message::Message::user("write the panel"),
            )
            .unwrap();
        st.store
            .set_plan(
                &id,
                &[
                    Item::new("550", "#550 the header", Step::Done),
                    Item::new("551", "#551 the writer", Step::InProgress),
                ],
            )
            .unwrap();

        // A background run that is alive: this very process, recorded in the registry.
        let background = st.store.new_id();
        let mut task =
            eclipse_core::tasks::Task::spawned(&background, std::process::id(), "watch the build");
        task.last = "tool shell".to_string();
        eclipse_core::tasks::Registry::new(&tasks_root)
            .write_new(&task)
            .unwrap();

        // A child that finished and failed.
        let child = st.store.new_id();
        st.store.begin_subagent(&child, &id, "fast").unwrap();
        st.store
            .record_child(
                &id,
                &eclipse_core::tools_delegate::ChildRun {
                    route: "fast".into(),
                    session_id: child.clone(),
                    prompt_tokens: Some(100),
                    completion_tokens: Some(10),
                    iterations: 2,
                    failed: true,
                },
            )
            .unwrap();

        // A flare run the ledger is holding, started from this session (`#1166`).
        let flare_run = st.store.new_id();
        st.store
            .begin_flare_run(
                &flare_run,
                "audit the docs",
                &["fast".to_string(), "slow".to_string()],
                2,
                &id,
            )
            .unwrap();

        // A message waiting for a run of this session.
        let steer = eclipse_core::steer::Steer::new();
        steer.push("check the tests first");
        st.cancels.lock().unwrap().insert(
            "run-1".into(),
            LiveRun {
                session: id.clone(),
                cancel: eclipse_core::cancel::Cancel::new(),
                steer,
            },
        );

        let r = router(st.clone())
            .oneshot(get_req(&format!("/?session={id}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let html = text(r).await;
        let at = |name: &str| {
            html.find(&format!("data-section=\"{name}\""))
                .unwrap_or_else(|| panic!("no {name} header in the served page"))
        };
        assert!(
            at("plan") < at("background")
                && at("background") < at("flares")
                && at("flares") < at("queued")
                && at("queued") < at("delegates"),
            "the fixed order is plan, background, flares, queued, delegates"
        );

        // The five counts are `eclipse_core::panel`'s, and the same numbers the headers print.
        let counts = eclipse_core::panel::counts(
            st.store.plan(&id).unwrap().as_ref(),
            &eclipse_core::tasks::Registry::new(&tasks_root).rows(),
            &["check the tests first".to_string()],
            &st.store.children(&id).unwrap(),
            &st.store.flare_runs(PANEL_FLARES).unwrap(),
            eclipse_core::panel::Scope::Session(Some(&id)),
        );
        assert_eq!(counts.plan, (1, 2));
        assert_eq!(counts.background, 1);
        assert_eq!(counts.queued, 1);
        assert_eq!(counts.delegates, 1);
        assert_eq!(
            counts.flares, 1,
            "the run the store just recorded is the section the page draws"
        );
        for want in [
            "plan 1/2 · next #551".to_string(),
            // The registry records a task as `starting` from the write until its child reports a
            // first line; that is the live row at the moment the page is served.
            "background · 1 · 1 starting".to_string(),
            "flares · 1 · 1 running".to_string(),
            "queued · 1".to_string(),
            "delegates · 1 · 1 failed".to_string(),
            "check the tests first".to_string(),
            child.clone(),
            "failed".to_string(),
        ] {
            assert!(html.contains(&want), "{want:?} is not in the served page");
        }
        // `#1166`: the row that names fired work carries its stop control, and the one that names
        // a session a person can only read does not.
        assert!(
            html.contains(&format!(
                "class=\"pstop\" type=\"button\" data-kind=\"flares\" data-id=\"{}\"",
                flare_run
            )),
            "no stop control on the flare row: {html}"
        );
        assert!(
            html.contains(&format!(
                "class=\"pstop\" type=\"button\" data-kind=\"background\" data-id=\"{background}\""
            )),
            "no stop control on the background row: {html}"
        );
        assert!(
            !html.contains("data-kind=\"plan\""),
            "a plan step is not something a stop control can act on"
        );

        // A session with a plan and nothing else carries one header and no empty ones. The
        // background registry is the install's, not the session's, so this half gets a state of
        // its own rather than the four-section one above.
        let quiet_dir = tempfile::tempdir().unwrap();
        let quiet = state(quiet_dir.path(), true);
        let alone = quiet.store.new_id();
        quiet
            .store
            .append(&alone, &eclipse_core::message::Message::user("only a plan"))
            .unwrap();
        quiet
            .store
            .set_plan(
                &alone,
                &[Item::new("600", "#600 the one step", Step::Pending)],
            )
            .unwrap();
        let r = router(quiet)
            .oneshot(get_req(&format!("/?session={alone}"), "127.0.0.1:8787"))
            .await
            .unwrap();
        let html = text(r).await;
        assert!(html.contains("data-section=\"plan\""), "the plan is there");
        for empty in ["background", "queued", "delegates"] {
            assert!(
                !html.contains(&format!("data-section=\"{empty}\"")),
                "an empty {empty} section drew a header"
            );
        }
    }

    /// `#723`: the activity route answers the whole panel from the same functions, including the
    /// words waiting for the live run — which leave the list the moment the run drains the queue.
    #[tokio::test]
    async fn the_activity_route_lists_the_waiting_words_and_they_leave_when_the_run_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let id = st.store.new_id();
        st.store
            .append(&id, &eclipse_core::message::Message::user("go"))
            .unwrap();
        let steer = eclipse_core::steer::Steer::new();
        steer.push("check the tests first");
        steer.push("and then the changelog");
        st.cancels.lock().unwrap().insert(
            "run-2".into(),
            LiveRun {
                session: id.clone(),
                cancel: eclipse_core::cancel::Cancel::new(),
                steer: steer.clone(),
            },
        );

        let r = router(st.clone())
            .oneshot(get_req(
                &format!("/api/sessions/{id}/activity"),
                "127.0.0.1:8787",
            ))
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&text(r).await).expect("json");
        assert_eq!(body["counts"]["queued"], json!(2));
        let queued = body["sections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["kind"] == json!("queued"))
            .expect("the queued section");
        let rows: Vec<&str> = queued["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            rows,
            vec!["check the tests first", "and then the changelog"]
        );

        // The run reads one of them: the queue is drained, and the section stops listing it.
        assert_eq!(steer.drain().len(), 2);
        let r = router(st)
            .oneshot(get_req(
                &format!("/api/sessions/{id}/activity"),
                "127.0.0.1:8787",
            ))
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&text(r).await).expect("json");
        assert_eq!(body["counts"]["queued"], json!(0));
        assert!(
            !body["sections"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["kind"] == json!("queued")),
            "an emptied section is absent, not an empty header: {body}"
        );
    }

    // -----------------------------------------------------------------------------------------
    // `/api/routes`, honest settings rows, and live runtime reload
    // -----------------------------------------------------------------------------------------

    #[tokio::test]
    async fn the_route_surface_lists_every_route_and_never_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = "\
[provider]
name = \"main-box\"
base_url = \"https://alice:top-secret-pw@gw.internal/v1\"
model = \"big\"
api_key = \"sk-default-must-never-leak\"
fallback = [\"default\", \"local\"]
aux = \"fast\"

[[provider.route]]
name = \"local\"
base_url = \"http://127.0.0.1:8080/v1\"
model = \"qwen3\"
api_key = \"sk-route-must-never-leak\"
profile = \"custom\"

[[provider.route]]
name = \"fast\"
base_url = \"http://127.0.0.1:8081/v1\"
model = \"gemma-small\"
";
        let app = router(mcp_state(dir.path(), fixture));
        let r = app
            .oneshot(cron_req("GET", "/api/routes", None, None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = body_text(r).await;
        assert!(
            !body.contains("sk-default-must-never-leak"),
            "default literal api_key leaked: {body}"
        );
        assert!(
            !body.contains("sk-route-must-never-leak"),
            "route literal api_key leaked: {body}"
        );
        assert!(
            !body.contains("top-secret-pw"),
            "base_url userinfo leaked: {body}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        let routes = parsed["routes"].as_array().expect("routes array");
        let names: Vec<&str> = routes.iter().filter_map(|r| r["name"].as_str()).collect();
        assert_eq!(names, vec!["default", "local", "fast"]);

        let row = |name: &str| {
            routes
                .iter()
                .find(|r| r["name"] == json!(name))
                .unwrap_or_else(|| panic!("missing route `{name}`: {body}"))
        };
        assert_eq!(row("default")["label"], json!("main-box"));
        assert_eq!(
            row("default")["base_url"],
            json!("https://<redacted>@gw.internal/v1")
        );
        assert_eq!(row("default")["api_key_literal"], json!(true));
        // `ECLIPSE_API_KEY` is looked at for the default route before the literal, and this test
        // machine may legitimately have it in `~/.eclipse/.env` — so the honest assertion is that
        // a key is reported at all, with the route below pinning the literal case on a name no
        // environment defines.
        assert_ne!(
            row("default")["api_key_status"],
            json!("unset"),
            "a literal key is set, so the status cannot say there is none: {body}"
        );
        assert_eq!(row("default")["is_default"], json!(true));
        assert_eq!(row("default")["deletable"], json!(false));
        assert_eq!(row("default")["in_chain"], json!(true));
        assert_eq!(row("default")["chain_position"], json!(1));
        assert!(row("default")["roles"]
            .as_array()
            .unwrap()
            .contains(&json!("fallback#1")));

        assert_eq!(row("local")["label"], serde_json::Value::Null);
        assert_eq!(row("local")["is_default"], json!(false));
        assert_eq!(row("local")["deletable"], json!(true));
        assert_eq!(row("local")["api_key_literal"], json!(true));
        assert_eq!(row("local")["api_key_status"], json!("literal"));
        assert_eq!(row("local")["in_chain"], json!(true));
        assert_eq!(row("local")["chain_position"], json!(2));
        assert!(row("local")["roles"]
            .as_array()
            .unwrap()
            .contains(&json!("fallback#2")));

        assert_eq!(row("fast")["in_chain"], json!(false));
        assert_eq!(row("fast")["chain_position"], serde_json::Value::Null);
        assert!(row("fast")["roles"]
            .as_array()
            .unwrap()
            .contains(&json!("aux")));

        let role_items = parsed["roles"]["items"]
            .as_array()
            .expect("roles.items array");
        assert_eq!(role_items.len(), 10, "{body}");
        assert_eq!(role_items[0]["key"], json!("fallback"));
        assert_eq!(role_items[0]["kind"], json!("many"));
        assert_eq!(role_items[1]["key"], json!("aux"));
        assert_eq!(role_items[1]["kind"], json!("one"));
        assert_eq!(role_items[1]["value"], json!("fast"));
        assert_eq!(role_items[1]["effective"], json!("fast"));
        assert!(
            role_items
                .iter()
                .all(|item| item["label"].is_string() && item["about"].is_string()),
            "every role item carries server label and about: {body}"
        );

        let presets = parsed["presets"].as_array().expect("presets array");
        assert_eq!(presets.len(), 5, "{body}");
        let local_preset = presets
            .iter()
            .find(|p| p["id"] == json!("local"))
            .expect("local preset");
        assert_eq!(local_preset["base_url"], serde_json::Value::Null);
        assert!(parsed["defaults"]["timeout_secs"].is_number(), "{body}");

        let profiles = parsed["wire_profiles"]
            .as_array()
            .expect("wire_profiles array");
        assert!(profiles.contains(&json!("openai")));
        assert!(profiles.contains(&json!("custom")));
        assert!(profiles.contains(&json!("ollama-cloud")));
    }

    #[tokio::test]
    async fn a_route_can_be_added_edited_and_removed_from_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = toml_quote_str(&dir.path().join("sessions").display().to_string());
        let before = format!(
            "# keep this base fixture comment\n\
             [provider]\n\
             base_url = \"http://127.0.0.1:1/v1\"\n\
             model = \"seed\"\n\
             [sessions]\n\
             dir = {sessions}\n"
        );
        let app = router(mcp_state(dir.path(), &before));
        let config_path = dir.path().join("config.toml");

        // Create.
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/routes",
                Some(TEST_CSRF),
                Some(json!({
                    "name": "local",
                    "base_url": "http://127.0.0.1:8080/v1",
                    "model": "qwen3",
                    "api_key": "sk-keep-this-literal",
                    "add_to_fallback": false,
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        let created = body_text(r).await;
        assert!(
            !created.contains("sk-keep-this-literal"),
            "POST response must never echo api_key: {created}"
        );
        let on_disk = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            on_disk.contains("# keep this base fixture comment"),
            "{on_disk}"
        );
        assert!(on_disk.contains("name = \"local\""), "{on_disk}");

        // Duplicate name is 409.
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/routes",
                Some(TEST_CSRF),
                Some(json!({
                    "name": "local",
                    "base_url": "http://127.0.0.1:8080/v1",
                    "model": "qwen3",
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);

        // Edit one key: null/omitted `api_key` preserves the stored literal and comments survive.
        let r = app
            .clone()
            .oneshot(cron_req(
                "PUT",
                "/api/routes/local",
                Some(TEST_CSRF),
                Some(json!({
                    "model": "qwen3-next",
                    "api_key": null,
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let edited_body: serde_json::Value =
            serde_json::from_str(&body_text(r).await).expect("json");
        assert_eq!(edited_body["route"]["model"], json!("qwen3-next"));
        assert_eq!(edited_body["route"]["api_key_literal"], json!(true));
        let on_disk = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            on_disk.contains("# keep this base fixture comment"),
            "{on_disk}"
        );
        assert!(on_disk.contains("model = \"qwen3-next\""), "{on_disk}");
        assert!(
            on_disk.contains("sk-keep-this-literal"),
            "null api_key must leave the stored literal alone: {on_disk}"
        );

        // Deleting `default` is refused with 400.
        let r = app
            .clone()
            .oneshot(cron_req(
                "DELETE",
                "/api/routes/default",
                Some(TEST_CSRF),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        // Delete the added route.
        let r = app
            .clone()
            .oneshot(cron_req(
                "DELETE",
                "/api/routes/local",
                Some(TEST_CSRF),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let on_disk = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            on_disk.contains("# keep this base fixture comment"),
            "{on_disk}"
        );
        assert!(!on_disk.contains("[[provider.route]]"), "{on_disk}");
    }

    #[tokio::test]
    async fn deleting_a_route_a_role_names_is_refused_until_it_is_detached() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = toml_quote_str(&dir.path().join("sessions").display().to_string());
        let fixture = format!(
            "[provider]\n\
             base_url = \"http://127.0.0.1:1/v1\"\n\
             model = \"main\"\n\
             fallback = [\"default\", \"helper\"]\n\
             aux = \"helper\"\n\
             \n\
             [[provider.route]]\n\
             name = \"helper\"\n\
             base_url = \"http://127.0.0.1:2/v1\"\n\
             model = \"small\"\n\
             \n\
             [sessions]\n\
             dir = {sessions}\n"
        );
        let app = router(mcp_state(dir.path(), &fixture));
        let config_path = dir.path().join("config.toml");

        // Without `?detach=true`: 409 carrying `referenced_by`.
        let r = app
            .clone()
            .oneshot(cron_req(
                "DELETE",
                "/api/routes/helper",
                Some(TEST_CSRF),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let conflict: serde_json::Value = serde_json::from_str(&body_text(r).await).expect("json");
        let refs = conflict["referenced_by"]
            .as_array()
            .expect("referenced_by array");
        assert!(refs.contains(&json!("provider.fallback")), "{conflict}");
        assert!(refs.contains(&json!("provider.aux")), "{conflict}");

        // With `?detach=true`: detaches and removes in one edit, and the file still loads.
        let r = app
            .clone()
            .oneshot(cron_req(
                "DELETE",
                "/api/routes/helper?detach=true",
                Some(TEST_CSRF),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let removed: serde_json::Value = serde_json::from_str(&body_text(r).await).expect("json");
        assert_eq!(removed["removed"], json!(true));
        let detached = removed["detached"].as_array().expect("detached array");
        assert!(detached.contains(&json!("provider.fallback")), "{removed}");
        assert!(detached.contains(&json!("provider.aux")), "{removed}");

        let no_env = |_: &str| -> Option<String> { None };
        let loaded =
            eclipse_core::config::Config::load_with_profile(Some(&config_path), None, &no_env)
                .expect("config must load after detach+remove");
        assert!(loaded.provider.route.is_empty());
        assert_eq!(loaded.provider.aux, None);
        assert_eq!(loaded.provider.fallback, Some(vec!["default".to_string()]));
    }

    #[tokio::test]
    async fn the_route_test_endpoint_reports_a_dead_endpoint_without_failing_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = listener.local_addr().unwrap();
        drop(listener);

        let app = router(state(dir.path(), true));
        let started = Instant::now();
        let r = app
            .oneshot(cron_req(
                "POST",
                "/api/routes/test",
                Some(TEST_CSRF),
                Some(json!({
                    "base_url": format!("http://{closed}/v1"),
                    "api_key": "sk-dead-probe-secret",
                })),
            ))
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(
            elapsed < Duration::from_secs(5),
            "dead local port should fail well under the 5 s probe timeout, took {elapsed:?}"
        );
        let raw = body_text(r).await;
        assert!(
            !raw.contains("sk-dead-probe-secret"),
            "probe response must never echo the key: {raw}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(parsed["ok"], json!(false), "{raw}");
        assert_eq!(parsed["api_key_status"], json!("literal"), "{raw}");
        assert_eq!(parsed["models"], json!([]), "{raw}");
        assert!(
            parsed["error"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "expected a non-empty error string: {raw}"
        );
    }

    /// A `NextRun` write (`POST /api/settings` and `POST /api/routes`) rebuilds the live agent
    /// behind `AppState::runtime`, so `current_model()`, `GET /api/providers`, and the `Arc<Agent>`
    /// served to the next turn all change without a process restart; a `RestartProcess` key
    /// (`web.port`) leaves the live `Arc<Agent>` untouched.
    #[tokio::test]
    async fn a_settings_write_rebuilds_the_agent_so_the_next_turn_uses_it() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = toml_quote_str(&dir.path().join("sessions").display().to_string());
        let workspace = toml_quote_str(&dir.path().display().to_string());
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[provider]\n\
                 base_url = \"http://127.0.0.1:1/v1\"\n\
                 model = \"before-model\"\n\
                 [sessions]\n\
                 dir = {sessions}\n\
                 [tools]\n\
                 workspace_root = {workspace}\n"
            ),
        )
        .unwrap();

        let cfg = eclipse_core::config::Config::load_with_profile(
            Some(&config_path),
            None,
            &eclipse_core::config::process_env,
        )
        .unwrap();
        let initial_agent = Arc::new(
            Agent::from_config_reporting(
                &cfg,
                &eclipse_core::config::process_env,
                eclipse_core::hooks::Reporting::default(),
            )
            .unwrap(),
        );
        let store = SessionStore::new(dir.path().join("sessions"));
        let st = Arc::new(
            authed(Some(initial_agent.clone()), store, "before-model", None)
                .with_config_path(Some(config_path), None),
        );
        let app = router(st.clone());

        assert_eq!(st.current_model().as_deref(), Some("before-model"));

        // Write a `NextRun` key (`provider.model`) via `/api/settings`.
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/settings",
                Some(TEST_CSRF),
                Some(json!({"key": "provider.model", "value": "after-model"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body_text(r).await).expect("json");
        assert!(
            body.get("reload_error").is_none_or(|v| v.is_null()),
            "reload should succeed: {body}"
        );

        let rebuilt = st.agent().expect("rebuilt agent");
        assert!(
            !Arc::ptr_eq(&initial_agent, &rebuilt),
            "the live Arc<Agent> must be replaced after a NextRun write"
        );
        assert_eq!(st.current_model().as_deref(), Some("after-model"));
        assert_eq!(st.configured_model().as_deref(), Some("after-model"));

        // Add a fallback route via `/api/routes` and read it back from `GET /api/providers`.
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/routes",
                Some(TEST_CSRF),
                Some(json!({
                    "name": "backup",
                    "base_url": "http://127.0.0.1:2/v1",
                    "model": "backup-model",
                    "add_to_fallback": true,
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);

        let providers: serde_json::Value = serde_json::from_str(
            &body_text(
                app.clone()
                    .oneshot(get_req("/api/providers", "127.0.0.1:8787"))
                    .await
                    .unwrap(),
            )
            .await,
        )
        .expect("json");
        let names: Vec<&str> = providers["providers"]
            .as_array()
            .expect("providers array")
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert!(
            names.contains(&"backup"),
            "GET /api/providers should reflect the rebuilt agent without a restart: {providers}"
        );

        // A `RestartProcess` key (`web.port`) must not rebuild the live agent.
        let before_web_write = st.agent().expect("agent");
        let r = app
            .clone()
            .oneshot(cron_req(
                "POST",
                "/api/settings",
                Some(TEST_CSRF),
                Some(json!({"key": "web.port", "value": "8899"})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let after_web_write = st.agent().expect("agent");
        assert!(
            Arc::ptr_eq(&before_web_write, &after_web_write),
            "web.* writes require a restart and must not rebuild the live agent"
        );
    }

    #[tokio::test]
    async fn a_route_write_without_the_csrf_header_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let before = "\
[provider]
base_url = \"http://127.0.0.1:1/v1\"
model = \"main\"

[[provider.route]]
name = \"local\"
base_url = \"http://127.0.0.1:2/v1\"
model = \"small\"
";
        let app = router(mcp_state(dir.path(), before));
        let config_path = dir.path().join("config.toml");

        for (method, path, body) in [
            (
                "POST",
                "/api/routes",
                Some(json!({"name": "added", "base_url": "http://127.0.0.1:3/v1", "model": "m"})),
            ),
            (
                "PUT",
                "/api/routes/local",
                Some(json!({"model": "changed"})),
            ),
            ("DELETE", "/api/routes/local", None),
            ("PUT", "/api/routes/roles", Some(json!({"aux": "local"}))),
            (
                "POST",
                "/api/routes/test",
                Some(json!({"base_url": "http://127.0.0.1:1/v1"})),
            ),
        ] {
            let r = app
                .clone()
                .oneshot(cron_req(method, path, None, body))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method} {path}");
            let said = body_text(r).await;
            assert!(said.contains(CSRF_HEADER), "{method} {path}: {said}");
        }
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            before,
            "refused writes must not touch config.toml"
        );
    }

    #[tokio::test]
    async fn settings_rows_are_honest_about_unset_values_optional_words_and_section_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"seed\"\n",
        )
        .unwrap();
        let app = router(state_with(dir.path(), true, Some(path)));
        let body: serde_json::Value = serde_json::from_str(
            &body_text(
                app.clone()
                    .oneshot(get_req("/api/settings", "127.0.0.1:8787"))
                    .await
                    .unwrap(),
            )
            .await,
        )
        .expect("json");

        assert!(body["path"].is_string(), "path present: {body}");
        assert_eq!(body["configured"], json!(true), "configured flag: {body}");
        let order = body["section_order"]
            .as_array()
            .expect("section_order array");
        assert_eq!(order.first(), Some(&json!("provider")), "{body}");

        let rows = body["settings"].as_array().expect("settings array");
        let row = |key: &str| {
            rows.iter()
                .find(|r| r["key"] == json!(key))
                .unwrap_or_else(|| panic!("missing `{key}`"))
        };

        // Unset optional keys report `value: null`, never `"(not set)"`.
        assert_eq!(
            row("provider.temperature")["value"],
            serde_json::Value::Null
        );
        assert_eq!(row("provider.temperature")["optional"], json!(true));
        assert_eq!(row("provider.vision")["value"], serde_json::Value::Null);
        assert_eq!(row("provider.vision")["optional"], json!(true));
        assert_eq!(row("agent.trace_content")["optional"], json!(false));

        // Non-numeric words are exposed for `agent.max_iterations`, empty elsewhere.
        let words = row("agent.max_iterations")["words"]
            .as_array()
            .expect("words array");
        assert!(words.contains(&json!("unlimited")), "{words:?}");
        assert_eq!(row("provider.timeout_secs")["words"], json!([]));

        // Section prose comes from `section_about`.
        assert!(
            row("provider.model")["about_group"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "{}",
            row("provider.model")
        );

        // `/set` reports `applies` and never echoes a secret's value.
        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({
                    "message": "/set provider.api_key sk-verb-secret-do-not-echo"
                })))
                .await
                .unwrap(),
        )
        .await;
        let reply = events[0].1["text"].as_str().unwrap();
        assert!(
            !reply.contains("sk-verb-secret-do-not-echo"),
            "/set must never echo a secret: {reply}"
        );
        assert!(reply.contains("(set)"), "{reply}");
        assert!(reply.contains("next run"), "{reply}");

        let events = notices(
            app.clone()
                .oneshot(chat_req(json!({"message": "/set web.port 8999"})))
                .await
                .unwrap(),
        )
        .await;
        let reply = events[0].1["text"].as_str().unwrap();
        assert!(
            reply.contains("restart"),
            "/set must report the server's applies string for web.*: {reply}"
        );
    }

    #[tokio::test]
    async fn route_roles_are_updated_atomically_and_overlay_refuses_deleting_base_route() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home/.eclipse");
        std::fs::create_dir_all(&root).unwrap();
        let base = root.join("config.toml");
        let sessions = toml_quote_str(&dir.path().join("sessions").display().to_string());
        std::fs::write(
            &base,
            format!(
                "[provider]\n\
                 base_url = \"http://127.0.0.1:1/v1\"\n\
                 model = \"main\"\n\
                 \n\
                 [[provider.route]]\n\
                 name = \"shared\"\n\
                 base_url = \"http://127.0.0.1:2/v1\"\n\
                 model = \"small\"\n\
                 \n\
                 [sessions]\n\
                 dir = {sessions}\n"
            ),
        )
        .unwrap();

        // Atomic roles update on base.
        let base_app = router(state_with(dir.path(), true, Some(base.clone())));
        let r = base_app
            .oneshot(cron_req(
                "PUT",
                "/api/routes/roles",
                Some(TEST_CSRF),
                Some(json!({
                    "fallback": ["default", "shared"],
                    "aux": "shared",
                })),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let parsed: serde_json::Value = serde_json::from_str(&body_text(r).await).expect("json");
        assert_eq!(parsed["roles"]["aux"], json!("shared"));
        assert_eq!(parsed["roles"]["approver"], serde_json::Value::Null);
        assert_eq!(
            parsed["roles"]["effective"]["approver"],
            json!("shared"),
            "unset approver resolves to aux: {parsed}"
        );
        assert_eq!(
            parsed["roles"]["effective"]["delegate"],
            json!("default"),
            "unset delegate resolves to primary chain hop: {parsed}"
        );

        // Under a profile overlay, deleting a route that exists only in base is refused (409).
        let st = match Arc::try_unwrap(state(dir.path(), true)) {
            Ok(st) => st,
            Err(_) => panic!("state not shared yet"),
        }
        .with_config_path(Some(base), Some("work".into()))
        .with_config_targets(false, Some(root));
        let overlay_app = router(Arc::new(st));
        let r = overlay_app
            .oneshot(cron_req(
                "DELETE",
                "/api/routes/shared",
                Some(TEST_CSRF),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
    }

    /// `#1103`: a media kind is not a tag name. `createElement('image')` builds an
    /// `HTMLUnknownElement`, which renders nothing and raises nothing — the failure was an empty
    /// box, so the only thing that catches it is the element the card asks for.
    #[test]
    fn an_image_card_builds_an_img_and_never_an_unknown_element() {
        let card = function_body(INDEX_HTML, "fileBox").expect("the one card builder");
        assert!(
            card.contains("createElement(kind === 'image' ? 'img' : 'video')"),
            "the element is named by tag, not by kind: {card}"
        );
        // And no line anywhere may build an element out of the kind again.
        let by_kind: Vec<&str> = INDEX_HTML
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains("createElement(kind)"))
            .collect();
        assert!(by_kind.is_empty(), "`kind` is not a tag name: {by_kind:?}");
    }

    /// `#1102`: two clicks are two fetches, and the slower answer used to win the pane. The guard
    /// is structural because the page has no JS harness: the sequence is taken before the first
    /// `await`, and every point that paints — the error row, the pane, the replay, the URL — is
    /// behind it.
    #[test]
    fn a_slow_session_read_cannot_paint_over_a_newer_click() {
        let loads = function_body(INDEX_HTML, "loadSession").expect("loadSession");
        assert!(
            loads.contains("const seq = ++sessionSeq;"),
            "the load takes a sequence number: {loads}"
        );
        let seq_at = loads.find("const seq = ++sessionSeq;").unwrap();
        let wait_at = loads
            .find("await displayReady")
            .expect("the display load is awaited");
        assert!(
            seq_at < wait_at,
            "the sequence is taken before anything is awaited, or two clicks race the counter"
        );
        let guards = loads.matches("if (!owner()) return;").count();
        assert!(
            guards >= 4,
            "each paint point asks who owns the pane (found {guards}): {loads}"
        );
        // The transcript is parsed once, before the guard, and the replay checks per message:
        // a long replay is exactly the window a second click arrives in.
        assert!(
            loads.contains("const rows = await r.json();"),
            "the body is parsed into rows: {loads}"
        );
        assert!(
            !loads.contains("for (const m of await r.json())"),
            "a body cannot be parsed twice: {loads}"
        );
        let replay = loads.find("for (const m of rows)").expect("the replay");
        let painted = loads[replay..]
            .find("paintStored(m);")
            .expect("the replay draws through the stored-record painter");
        let guarded = loads[replay..]
            .find("if (!owner()) return;")
            .expect("the per-message check");
        assert!(
            guarded < painted,
            "the check comes before the first paint in the loop: {loads}"
        );
        // `#1595`: the painter is one function, so the tail and the replay cannot draw the same
        // stored record two ways — and moving the drawing into it moved the guard's subject with it.
        let painter = function_body(INDEX_HTML, "paintStored").expect("paintStored");
        assert!(
            painter.contains("addThinking(m.reasoning_content)"),
            "the stored-record painter draws thinking: {painter}"
        );
        // `#643` still holds: the URL is written by the owner, after the replay.
        let url_at = loads.find("writeUrl(id)").expect("the URL writer");
        let last_guard = loads[..url_at]
            .rfind("if (!owner()) return;")
            .expect("a guard before it");
        assert!(
            last_guard > replay,
            "the URL is behind the ownership check: {loads}"
        );
    }

    /// `#1156`: the counter is what disowns a read in flight, and only `loadSession` bumped it — so
    /// `+ New session`, a delete and a submitted line emptied the pane and then let the read they had
    /// overtaken paint the transcript it was holding, over the new one, and set `sessionId` back to
    /// the session the person had left. Every takeover bumps the same counter the guard compares
    /// against, and the guard also asks whether a run has taken the pane.
    #[test]
    fn a_new_session_a_delete_and_a_submit_disown_the_read_in_flight() {
        let bump = function_body(INDEX_HTML, "disownRead").expect("one way to disown a read");
        assert!(
            bump.contains("sessionSeq++"),
            "the helper bumps the counter the guard reads: {bump}"
        );
        let loads = function_body(INDEX_HTML, "loadSession").expect("loadSession");
        assert!(
            loads.contains("const owner = () => seq === sessionSeq && !busy;"),
            "the guard is the counter and the run that may have taken the pane: {loads}"
        );
        // `+ New session`: the empty pane is a takeover, and the disown comes before it is emptied.
        let new_btn = INDEX_HTML
            .split("document.getElementById('new').addEventListener")
            .nth(1)
            .expect("the new-session button");
        let disowned = new_btn
            .find("disownRead()")
            .expect("the empty pane disowns a read in flight");
        let cleared = new_btn
            .find("setView('session')")
            .expect("the pane is switched");
        assert!(
            disowned < cleared,
            "the read is disowned before the pane is emptied: {new_btn}"
        );
        // The delete: the list is rebuilt from the store, so a read that started before it cannot
        // paint the pane afterwards.
        let branch = INDEX_HTML
            .split("if (act === 'delete')")
            .nth(1)
            .expect("the delete branch");
        let write = branch
            .find("sessionWrite(id, 'delete')")
            .expect("the write");
        assert!(
            branch[write..].contains("disownRead()"),
            "the delete disowns the read: {branch}"
        );
        // And a submitted line, which takes the pane over from whatever was being read.
        let submit = function_body(INDEX_HTML, "submit").expect("submit");
        assert!(
            submit.contains("disownRead()"),
            "a turn owns the pane it paints into: {submit}"
        );
        assert!(
            INDEX_HTML.matches("disownRead()").count() >= 4,
            "the helper plus the three takeovers"
        );
    }

    /// `#1104`: the stream is read by the wire format, not by a blank line in a string. The old
    /// shape split on `\n\n` and welded `data:` lines with `.trim()`, which tore a multi-line
    /// payload in half and lost the JSON; `\r\n` never framed at all.
    #[test]
    fn the_stream_is_framed_by_the_wire_format_not_by_a_blank_line() {
        let frame = function_body(INDEX_HTML, "nextSseFrame").expect("one frame reader");
        for bit in [
            "buf.indexOf('\\n', at)",
            "line.endsWith('\\r')",
            "data + '\\n' + piece",
            "line.startsWith(':')",
            "return null;",
        ] {
            assert!(frame.contains(bit), "the reader handles `{bit}`: {frame}");
        }
        assert!(
            !INDEX_HTML.contains("buf.indexOf('\\n\\n')"),
            "the blank-line split is gone"
        );
        assert!(
            !INDEX_HTML.contains("data += line.slice(5).trim()"),
            "and the welded join with it"
        );
        // `#391` still holds: one malformed frame is a row, not the end of the run.
        assert!(
            INDEX_HTML.contains("try { handle(event, JSON.parse(data), mine); }"),
            "a bad frame stays contained where it happens"
        );
    }

    /// `#1106`: the session a live turn is writing into is not the page's to delete. The guard is
    /// before the confirmation — asking a question the page will then refuse is its own bug — and
    /// the delete keeps clearing the URL when it does run.
    #[test]
    fn the_running_session_is_not_deleted_under_a_live_turn() {
        let branch = INDEX_HTML
            .split("if (act === 'delete')")
            .nth(1)
            .expect("the delete branch");
        let guard = branch
            .find("if (busy && id === sessionId)")
            .expect("the running session is refused");
        let confirm = branch.find("window.confirm").expect("the confirmation");
        assert!(
            guard < confirm,
            "the refusal comes before the question: {branch}"
        );
        assert!(
            branch.contains("stop it before deleting"),
            "the refusal says what to do instead: {branch}"
        );
        assert!(
            branch.contains("writeUrl(null)"),
            "a deleted session still leaves the URL blank: {branch}"
        );
    }

    /// `#1105`: the transcript is a window and emptying it stops its players. `#log` grew for as
    /// long as a run did, and `clearLog` emptied the text without pausing the `<audio>`/`<video>`
    /// it detached — so a player kept its stream and kept playing from a node nobody could see.
    #[test]
    fn the_transcript_is_a_window_and_media_stops_with_it() {
        let stop = function_body(INDEX_HTML, "stopMedia").expect("one teardown");
        for bit in ["el.pause()", "el.removeAttribute('src')", "el.load()"] {
            assert!(stop.contains(bit), "teardown does `{bit}`: {stop}");
        }
        let clear = function_body(INDEX_HTML, "clearLog").expect("clearLog");
        let at_stop = clear.find("stopMedia(log)").expect("the players stop");
        let at_empty = clear
            .find("log.textContent = ''")
            .expect("the pane is emptied");
        assert!(
            at_stop < at_empty,
            "the players are stopped while they are still in the document: {clear}"
        );

        // The window slides where the pane grows, and only while the reader is following along.
        let follow = function_body(INDEX_HTML, "follow").expect("follow");
        let prune_at = follow.find("pruneLog()").expect("growth prunes");
        let pin_at = follow.find("pin()").expect("growth pins");
        assert!(
            prune_at < pin_at,
            "the window slides before the pane is pinned: {follow}"
        );
        assert!(
            follow.contains("if (pinned) pruneLog();"),
            "and only when the reader is at the bottom: {follow}"
        );

        let prune = function_body(INDEX_HTML, "pruneLog").expect("pruneLog");
        assert!(
            prune.contains("LOG_MAX_ROWS") && prune.contains("LOG_KEEP_ROWS"),
            "the cap and the batch are named: {prune}"
        );
        assert!(
            prune.contains("log.children.length > 1"),
            "the newest row is never dropped — a live delta is still filling it: {prune}"
        );
        assert!(
            prune.contains("stopMedia(oldest)"),
            "a dropped row's players stop with it: {prune}"
        );
        // The one-writer rule for the pane's scroll (`#339`) still holds: pruning does not move it.
        assert!(
            !prune.contains("log.scrollTop"),
            "the window does not scroll the pane: {prune}"
        );
        assert!(
            INDEX_HTML.contains("const LOG_MAX_ROWS = 600;")
                && INDEX_HTML.contains("const LOG_KEEP_ROWS = 500;"),
            "the window is a number, not a literal in the loop"
        );
    }

    /// A transcription endpoint that answers every request with `text` (`#1893`).
    async fn stt_answering_every_turn(text: String) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let text = text.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 64 * 1024];
                    let mut need: Option<usize> = None;
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if need.is_none() {
                            if let Some(idx) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let headers =
                                    String::from_utf8_lossy(&raw[..idx]).to_ascii_lowercase();
                                let len = headers
                                    .lines()
                                    .find_map(|line| line.strip_prefix("content-length:"))
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                                need = Some(idx + 4 + len);
                            }
                        }
                        if need.is_some_and(|need| raw.len() >= need) {
                            break;
                        }
                    }
                    let body = serde_json::json!({ "text": text }).to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                });
            }
        });
        base
    }

    /// `#1893`: a transcript is bounded only by `max_output_bytes`, and the cap is per turn
    /// (`#775`) — eight audio chips in one turn used to walk past the 192 KiB ceiling the other
    /// kinds respect. One transcript still composes normally.
    #[tokio::test]
    async fn transcripts_in_one_turn_share_the_turn_budget() {
        let dir = tempfile::tempdir().unwrap();
        let stt = stt_answering_every_turn("x".repeat(40 * 1024)).await;
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
                 [[provider.route]]\nname = \"stt\"\nbase_url = \"{stt}\"\nmodel = \"whisper\"\n\n\
                 [audio]\ntranscribe = \"stt\"\n\n[tools]\nmax_output_bytes = 32768\n"
            ),
        )
        .unwrap();
        let st = state_with(dir.path(), true, Some(cfg));

        // A 44-byte WAV: the transcript is what this ceiling is about, not the audio.
        let clip =
            "data:audio/wav;base64,UklGRiQAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YQAAAAA=";
        let one: Vec<Attachment> = vec![Attachment {
            kind: "audio".into(),
            name: "memo.wav".into(),
            value: clip.into(),
        }];
        let (said, _) = compose_turn(&st, "", &one, "s1")
            .await
            .expect("one transcript composes normally");
        assert!(said.contains("[transcript of memo.wav"), "{said}");

        let many: Vec<Attachment> = (0..8)
            .map(|n| Attachment {
                kind: "audio".into(),
                name: format!("memo{n}.wav"),
                value: clip.into(),
            })
            .collect();
        let why = compose_turn(&st, "", &many, "s1")
            .await
            .expect_err("eight maximal transcripts are over the turn's attachment budget");
        assert!(why.contains("the attachments add"), "{why}");
        assert!(why.contains("limit is"), "{why}");
    }
}
