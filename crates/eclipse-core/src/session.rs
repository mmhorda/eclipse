//! Session storage: one SQLite database per state directory, one row per message.
//!
//! Why a database rather than the JSONL files this used to write: listing sessions, finding
//! one by what was said in it, keeping a title or a memory summary beside it, and pruning by
//! age are all index problems. Doing them by walking files meant an O(sessions) read of
//! every transcript to render a list, and sidecar files that could be orphaned by a rename
//! or a delete. The database is `sessions.db` in the session directory, `0600`, WAL so a
//! reader never blocks a write.
//!
//! Old `.jsonl` transcripts are imported once, in one transaction, and **left on disk**: a
//! database that turns out to be wrong must never be the reason someone's transcript is
//! gone. `export` still produces the JSONL shape, which makes it the interchange format.

use crate::error::{Error, Result};
use crate::message::{Message, Role};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// Unix milliseconds.
    pub ts: u64,
    pub message: Message,
}

/// What the last turn on a session cost, kept in the store so a row can be honest about a
/// session nothing is running any more (#344).
///
/// The numbers are a **snapshot of one turn**, not a dimension of the session, which is why they
/// live in one JSON column rather than a column per counter: the counter set moves (a cache-write
/// field, reasoning tokens), and a `sessions.db` should not grow a migration every time the usage
/// struct does. A blob that will not parse reads as absent — the same thing the dashboard shows
/// for a session that never ran — so a corrupt record can never be mistaken for a measurement.
///
/// `ctx` is the server's own string (`eclipse_core::contextbar`), rendered when the turn
/// finished. Storing the string rather than its inputs is the point: the dashboard paints what
/// the terminal prints, and neither surface recomputes a denominator (#264).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnCost {
    /// Unix milliseconds, when the turn's accounting was written.
    pub at_ms: u64,
    /// `ctx 121K/262K ██████░░░░│░ 46%`, from the reader the CLI uses.
    pub ctx: String,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    /// Absent when the model counted nothing or the clock did not move.
    #[serde(default)]
    pub tokens_per_sec: Option<f64>,
    /// The denominator that was in force for that turn — a fact about that model, not about the
    /// one selected now.
    #[serde(default)]
    pub window_tokens: Option<u64>,
}

/// Which route and model actually served one turn (`#2425`).
///
/// The answer to "which model served session X turn N" as a row rather than an inference. One row
/// per turn that reached a provider; `served_by` is `primary` when the route in force answered,
/// else the name of the route a fallback hop landed on — the record a mid-conversation hop used
/// to leave nowhere.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRoute {
    /// The run's turn number, 1-based, as `turns` counts it.
    pub turn: usize,
    /// Unix milliseconds when the row was written.
    pub at_ms: u64,
    /// The route in force when the turn started.
    pub route: String,
    /// The model the request named.
    pub model: String,
    /// `primary` when the route in force answered, else the name of the route that did.
    pub served_by: String,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub window_tokens: Option<u64>,
    /// The reasoning effort the request actually went out with (`#2697`).
    #[serde(default)]
    pub effort: Option<String>,
    /// Why this turn ran somewhere other than the run's own route (`#3000`): `policy` when an
    /// `on_model_select` hook chose it, `fallback` when the router moved after a failure, `None`
    /// when the run's own route answered. A policy hop is not a fallback — the route that was
    /// left did not break and nothing was benched — so the two cannot share one word.
    #[serde(default)]
    pub hop_kind: Option<String>,
}

/// Per-session reasoning effort override stored beside `session_pins` (`#2697`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEffort {
    /// Explicit effort level (`Some("high")`, `Some("omit")`), or `None` when the reader returned
    /// to the route's file default.
    #[serde(default)]
    pub effort: Option<String>,
    /// Unix milliseconds when `save_session_effort` was last called (`None` if only
    /// `model_cleared_at_ms` has been recorded on this row).
    #[serde(default)]
    pub effort_at_ms: Option<u64>,
    /// Unix milliseconds when `unpin_session` cleared the session back to the lane/file default.
    #[serde(default)]
    pub model_cleared_at_ms: Option<u64>,
}

/// The route and model one *session* chose (`#2426`).
///
/// A `/model` pick used to live in a `Mutex` on the shared bot agent: it applied to every chat on
/// the lane, was inherited by `/new`, and died at the next gateway restart. Now it is a row beside
/// the transcript — a route *name* and a model *name*, never a credential — so a turn resolves
/// `session pin > lane setting > config.toml` and the pin outlives the process that wrote it.
///
/// Not to be confused with the `pinned` column on `sessions`, which is a *retention* pin ("never
/// prune this row"): that one is about keeping a session, this one is about which route answers it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPin {
    /// The route the session pinned, or `None` for the lane's own.
    #[serde(default)]
    pub route: Option<String>,
    /// The model the session pinned, or `None` for the route's configured one.
    #[serde(default)]
    pub model: Option<String>,
    /// Unix milliseconds when the pin was last written.
    pub at_ms: u64,
}

impl SessionPin {
    /// Whether the pin names neither route nor model: no row, no pin.
    pub fn is_empty(&self) -> bool {
        self.route.is_none() && self.model.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    pub messages: usize,
    /// Unix milliseconds of the last record (0 if empty/unknown).
    pub updated_ms: u64,
    /// First user message, truncated.
    pub preview: String,
    /// Name set with `rename`, if any.
    pub title: Option<String>,
    /// Where the session came from: `native`, `jsonl` (imported) or `subagent:<parent>:<route>`.
    pub origin: String,
    /// Set with `pin`: the session sorts first in every listing and no retention policy
    /// deletes it.
    pub pinned: bool,
    /// Set with `archive`: out of every listing, still in the search, and out of a prune's
    /// reach unless the prune asks for it (`#240`).
    pub archived: bool,
    /// The last turn's numbers, so a row can show what a session cost without a run in flight
    /// (#344). `None` for a session that has never finished a turn.
    pub cost: Option<TurnCost>,
    /// How that turn ended (`#2701`): the one thing the rows above cannot say. `None` for a
    /// session that has never settled a turn, or one written before this was recorded — which
    /// every surface draws as no marker, never as a problem.
    pub verdict: Option<crate::verdict::TurnVerdict>,
    /// `#2994`: the project this session ran in — `[tools] workspace_root` when set, else the
    /// process cwd, the same rule the file tools use. `None` for a row written before this column
    /// existed, and for a session that has no workspace of its own (`api`, a subagent/flare
    /// child). A `NULL` row **matches every workspace**: the filter asks "is this session's
    /// workspace either mine or unrecorded", so nothing disappears after an upgrade.
    pub workspace: Option<String>,
}

/// What a subagent session says about itself: the session whose run started it and the route
/// it ran on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentOrigin<'a> {
    pub parent: &'a str,
    pub route: &'a str,
}

/// One flare run's ledger row (`#171`) — what `flares list` prints and what a cancel addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlareRunRow {
    pub id: String,
    pub task: String,
    /// `running`, `done`, `cancelled` or `failed`.
    pub state: String,
    /// The routes the run's jobs named, deduplicated, in the order they were asked for.
    pub routes: Vec<String>,
    pub jobs: usize,
    pub parent: Option<String>,
    pub started_ms: u64,
    pub finished_ms: Option<u64>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub iterations: usize,
}

impl FlareRunRow {
    pub fn finished(&self) -> bool {
        self.finished_ms.is_some()
    }
}

/// One child of a run, as the ledger keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlareJobRow {
    pub run_id: String,
    pub n: usize,
    pub route: String,
    pub session_id: Option<String>,
    /// `running`, `done`, `failed` or `dropped`.
    pub state: String,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub iterations: usize,
    /// Why a failed or dropped child ended that way, in one line.
    pub why: Option<String>,
}

/// One bot's conversations, as the Bots tab reads them (`#509`).
///
/// The tab lists identities, not sessions: a bot answering on a lane opens one conversation and
/// keeps it, so the row is "this bot, last heard from then, this much said". `sessions` counts
/// every conversation the bot has had — a cleared one is archived, not deleted, and the count is
/// what says it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotSessions {
    pub name: String,
    pub sessions: usize,
    /// Messages in the newest conversation, which is the one the row's label describes.
    pub messages: usize,
    /// The newest conversation: what the row opens.
    pub last_session: String,
    pub last_activity_ms: u64,
    /// Every conversation this bot has is archived: it was cleared, and nothing has been said
    /// since. The row still lists it — an identity does not stop existing because its transcript
    /// was filed away.
    pub archived: bool,
}

/// The prefix of a subagent session's `origin`. Ids contain no `:`, so the parent ends at the
/// first one after it; a route name may contain anything and is last.
const SUBAGENT_ORIGIN: &str = "subagent:";

/// The prefix of a bot's session `origin` (`#509`): `bot:<name>`, one name and no parent. The
/// same shape as `subagent:` on purpose — the store, compaction, search and the cost ledger read
/// a session by its `origin`, so a bot adds a prefix and a parser, not a table.
const BOT_ORIGIN: &str = "bot:";

/// The prefix of a flare's session `origin` (`#171`): `flare:<run>:<n>`, the run's id and the
/// flare's position in it. A run id contains no `:`, so the position is last and parses as a
/// number — a row whose tail is not one is not a flare this build wrote.
const FLARE_ORIGIN: &str = "flare:";

/// What a flare session says about itself: the run that started it and its position in that run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlareOrigin<'a> {
    pub run: &'a str,
    /// 1-based, the order the lead asked for them in — which is how a reader talks about them.
    pub n: usize,
}

impl SessionInfo {
    /// Set when the session is a child that a `delegate` call ran, not a conversation.
    pub fn subagent(&self) -> Option<SubagentOrigin<'_>> {
        let rest = self.origin.strip_prefix(SUBAGENT_ORIGIN)?;
        let (parent, route) = rest.split_once(':')?;
        Some(SubagentOrigin { parent, route })
    }

    /// The bot whose conversation this is, when it is one (`#509`).
    ///
    /// A name with a `:` in it never parses: the name is checked at load for exactly that reason,
    /// and a row written by something else is not allowed to look like two names.
    pub fn bot(&self) -> Option<&str> {
        self.origin
            .strip_prefix(BOT_ORIGIN)
            .filter(|name| !name.is_empty() && !name.contains(':'))
    }

    /// Whether this session belongs to a bot rather than to the person at the keyboard.
    pub fn is_bot(&self) -> bool {
        self.bot().is_some()
    }

    /// The flare run and position this session belongs to, when it is a flare (`#171`).
    ///
    /// The tail must parse as a number: `flare:run:two` is not a flare this build wrote, and
    /// reading it as one would put a row in a run listing under a position nothing can address.
    pub fn flare(&self) -> Option<FlareOrigin<'_>> {
        let rest = self.origin.strip_prefix(FLARE_ORIGIN)?;
        let (run, n) = rest.rsplit_once(':')?;
        let n: usize = n.parse().ok()?;
        (!run.is_empty() && n > 0).then_some(FlareOrigin { run, n })
    }

    /// Whether this session is one worker of a flare run rather than a conversation.
    pub fn is_flare(&self) -> bool {
        self.flare().is_some()
    }

    /// Whether this row was written in `workspace` (`#2994`).
    ///
    /// **The rule for `NULL`:** a row that recorded no workspace — one written before the column
    /// existed, or one with no project of its own — **matches every workspace**. The upgrade
    /// therefore empties nobody's `--continue` and no install reads as empty the morning after the
    /// new build. Pass the canonical root (`Config::workspace_root`: `[tools] workspace_root` when
    /// set, else the process cwd), the same answer the column was stamped from, or two spellings
    /// of one directory would not match.
    pub fn in_workspace(&self, workspace: &str) -> bool {
        match self.workspace.as_deref() {
            Some(recorded) => recorded == workspace,
            None => true,
        }
    }

    /// [`label`](Self::label), with `[subagent · route]` in front of a child's, `[bot · name]` in
    /// front of a bot's and `[flare · run/n]` in front of a flare's — the places that list
    /// sessions beside conversations and have no room for the parent's id.
    pub fn tagged_label(&self) -> String {
        if let Some(o) = self.subagent() {
            return format!("[subagent \u{b7} {}] {}", o.route, self.label());
        }
        if let Some(name) = self.bot() {
            return format!("[bot \u{b7} {name}] {}", self.label());
        }
        if let Some(f) = self.flare() {
            return format!("[flare \u{b7} {}/{}] {}", f.run, f.n, self.label());
        }
        self.label().to_string()
    }

    /// What to call the session in listings: its title, else the preview, else the id.
    pub fn label(&self) -> &str {
        match (&self.title, self.preview.is_empty()) {
            (Some(t), _) => t,
            (None, false) => &self.preview,
            (None, true) => &self.id,
        }
    }
}

/// Who wrote a session's title. The order is the precedence: a name a person typed is never
/// replaced, a name a model wrote is replaced only by a person, and the derived name is a
/// placeholder that either of the other two may take over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TitleSource {
    /// [`crate::naming::derive`]: the opening message's first line, written before any call.
    Derived,
    /// The one small-model call, when its answer survived `naming::clean_reply`.
    Llm,
    /// Typed by a person with `rename` (or the dashboard's ⋮ → rename).
    User,
}

impl TitleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TitleSource::Derived => "derived",
            TitleSource::Llm => "llm",
            TitleSource::User => "user",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Markdown,
}

const MAX_TITLE_CHARS: usize = 200;

/// A tag is a label on a rail row, not a title: short enough to sit beside one (`#3016`).
pub const MAX_TAG_CHARS: usize = 32;

/// Pruning more sessions than this at once needs an explicit `--force` (manual prune) and
/// is refused outright by [`SessionStore::auto_prune`].
pub const PRUNE_CONFIRM_ABOVE: usize = 10;

/// Result of [`SessionStore::auto_prune`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoPrune {
    /// Both retention limits are 0: nothing to apply, nothing deleted.
    NoLimits,
    /// The policy selects no session.
    Nothing,
    /// Deleted `removed` sessions; `failed` could not be deleted. `pinned_kept` matched the
    /// policy and was left alone because it is pinned.
    Pruned {
        removed: usize,
        failed: usize,
        pinned_kept: usize,
    },
    /// The policy would remove `would_remove` sessions, more than
    /// [`PRUNE_CONFIRM_ABOVE`]: nothing was deleted.
    Skipped { would_remove: usize },
}

/// What a retention policy would delete, and what it refuses to touch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrunePlan {
    /// Ids the policy selects, newest first. Nothing is deleted by computing this.
    pub candidates: Vec<String>,
    /// How many sessions matched the policy and were kept anyway because they are pinned.
    pub pinned_kept: usize,
    /// How many matched and were kept because they are archived, and this prune did not ask for
    /// them (`--archived`). Counted apart from `pinned_kept` so the sentence that says why each
    /// one survived can name the flag that would have changed the answer.
    pub archived_kept: usize,
}

/// Title sidecar of a legacy `<id>.jsonl` session: read once, at import.
#[derive(Serialize, Deserialize)]
struct Meta {
    title: String,
}

const MAX_MEMORY_FILE_BYTES: u64 = 64 * 1024;

/// Schema of the stored memory. `1` was the model-written summary alone and, having no
/// `version` field, is what a file without one means; `2` adds the compiled handoff
/// ([`Handoff`]), which is what lets a long session reuse one instead of recompiling it on
/// every request.
pub const MEMORY_VERSION: u32 = 3;

/// The deterministic handoff compiled from the dropped middle, stored beside the summary so the
/// work is done once per covered range rather than once per request.
///
/// It carries the renderer's own version: a handoff written by a build that shaped the text
/// differently is not reused, because reusing it would put two shapes of the same document in one
/// session's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    pub text: String,
    /// [`crate::compact::VERSION`] when it was compiled.
    pub version: String,
    /// Middle turns this document stands in for.
    pub covered_turns: usize,
    /// Middle messages this document stands in for.
    pub covered_messages: usize,
    /// The `seq` of the first and last message the document stands in for, when the caller knew
    /// them. The counts describe a *size*, not a window: [`crate::context::Trimmed`] is relative
    /// to `head_end`, and `head_end` flips between `0` and `first_end` when the budget, the
    /// model or `protect_last_n` changes while the tail shifts to compensate — so "1 turn, 2
    /// messages" names several different windows, and a document reused for the wrong one
    /// describes messages that are still verbatim in the same request.
    #[serde(default)]
    pub covered_from: Option<u64>,
    #[serde(default)]
    pub covered_to: Option<u64>,
    pub generated_at_ms: u64,
    /// The bounded judgement pass's answer, when one survived the validator and went into
    /// [`Handoff::text`]. Kept beside it so the readout and the harness can say what the model
    /// contributed and on whose authority, without parsing the document.
    #[serde(default)]
    pub judgement: Option<Judgement>,
    /// `#2593`: why there is no judgement section, when the pass was asked for and left none.
    ///
    /// The pass can fail four ways — a timeout, a provider error, a validator's sentence, or a
    /// document with no room for the section — and all four used to look exactly like a pass that
    /// was never asked for: `judgement: None`, nothing in the record, nothing in the journal. A
    /// session that paid for the call on every compaction could not say which it had. `None` here
    /// beside `judgement: None` means the pass was not asked for.
    ///
    /// `#[serde(default)]`, so a record written before this field existed still loads.
    #[serde(default)]
    pub judgement_note: Option<String>,
    /// `#657`: the plan revision the plan block was rendered from. A stored handoff is a cache of
    /// a compile, and the plan is store state that moves between two writes — so a handoff is only
    /// usable for the revision it was compiled at, or the block a model reads back would name the
    /// step it finished two turns ago as the one in progress.
    #[serde(default)]
    pub plan_revision: Option<u64>,
}

/// One accepted judgement pass: what the model said about *why*, and which model said it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Judgement {
    pub text: String,
    /// The auxiliary route that answered, as this process named it.
    pub model: String,
    pub generated_at_ms: u64,
}

/// What a compaction has to say about the judgement pass, whether or not it produced a section.
///
/// `#2593`: this is the outcome, not the answer. A handoff stores it as either
/// [`Handoff::judgement`] or [`Handoff::judgement_note`] — never both, and never neither for a pass
/// that was asked for — so the record says which of the three things happened instead of leaving a
/// `null` that means all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgementOutcome {
    /// `[context] judge` did not ask for the pass: no call was made.
    NotAsked,
    /// The answer survived the validator and is a section of the document.
    Used(Judgement),
    /// The pass was asked for and left no section. The sentence is the reason: a timeout, a
    /// provider error, the validator's refusal, or a document with no room for the section.
    Missing(String),
}

impl Handoff {
    /// Usable as-is for `turns`/`messages` only when it was compiled for exactly that range and
    /// by this shape of compiler. A handoff for a *larger* range is not an extension of a
    /// smaller one — the sections are re-rendered, not appended — so a wider document would
    /// describe messages that are still present verbatim.
    ///
    /// The counts alone are not the range: the same pair of numbers names a different window
    /// whenever `head_end` moves. `from`/`to` are the `seq` of the first and last covered
    /// message, and a stored document that does not carry them is not reused — a recompile costs
    /// milliseconds, and a wrong document costs the model's trust in its own history.
    pub fn covers(
        &self,
        turns: usize,
        messages: usize,
        from: Option<u64>,
        to: Option<u64>,
        plan_revision: Option<u64>,
    ) -> bool {
        self.version == crate::compact::VERSION
            && self.covered_turns == turns
            && self.covered_messages == messages
            && self.plan_revision == plan_revision
            && match (self.covered_from, self.covered_to, from, to) {
                (Some(a), Some(b), Some(c), Some(d)) => a == c && b == d,
                _ => false,
            }
    }
}

/// Per-session memory, stored beside the transcript: the compiled handoff that stands in for the
/// dropped middle of the conversation, and what range of the transcript it covers. It never
/// replaces the transcript.
///
/// There is no model-written summary here, and no second shape to choose between: a file written
/// by an older build (v1 or v2) still loads, its summary is ignored, and the next handoff write
/// replaces the record. The only model input compaction has is the judgement pass's bullets,
/// which live inside [`Handoff::judgement`] where they can be attributed and discarded together
/// with the document they belong to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    /// [`MEMORY_VERSION`] as written, or `0` for a file written before the field existed.
    #[serde(default)]
    pub version: u32,
    /// The compiled handoff, absent when none has been stored yet.
    #[serde(default)]
    pub handoff: Option<Handoff>,
}

impl Memory {
    /// The schema this file was written with; a file from before the field existed is v1.
    pub fn schema(&self) -> u32 {
        self.version.max(1)
    }

    /// Why this memory must not be used, if so: a schema this build cannot read, a handoff in a
    /// file that predates handoffs, an empty or untrimmed document, or counts that make no sense.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let schema = self.schema();
        if schema > MEMORY_VERSION {
            return Err(format!(
                "memory schema {schema} is newer than this build understands ({MEMORY_VERSION})"
            ));
        }
        if self.handoff.is_some() && schema < 2 {
            return Err("a handoff in a v1 memory file".into());
        }
        if self.handoff.is_none() {
            return Err("nothing remembered".into());
        }
        if let Some(h) = &self.handoff {
            if h.text.trim().is_empty() {
                return Err("empty handoff".into());
            }
            if h.text.trim() != h.text {
                return Err("handoff is not trimmed".into());
            }
            if h.covered_turns == 0 || h.covered_messages < h.covered_turns {
                return Err("inconsistent handoff counts".into());
            }
            if let Some(j) = &h.judgement {
                if j.text.trim().is_empty() || j.text.trim() != j.text {
                    return Err("empty or untrimmed judgement".into());
                }
            }
            // `#2593`: the reason a section is missing is stored like any other sentence, so it has
            // to be one. A blank note would put the whole problem back: a record that says nothing
            // where it should say why.
            if let Some(note) = &h.judgement_note {
                if note.trim().is_empty() || note.trim() != note {
                    return Err("empty or untrimmed judgement note".into());
                }
            }
        }
        Ok(())
    }

    /// The compiled handoff, if this build can read it and it is structurally sound. Whether it
    /// still covers what is being dropped is [`Handoff::covers`]'s question, not this one's.
    pub fn usable_handoff(&self) -> Option<&Handoff> {
        self.validate().ok()?;
        self.handoff.as_ref()
    }
}

#[derive(Clone)]
pub struct SessionStore {
    dir: PathBuf,
    /// Opened on first use and kept for the life of the store. `None` until then, so
    /// constructing a store cannot fail.
    db: Arc<Mutex<Option<Db>>>,
    /// One lock per session's *plan*, held across a read-merge-write (`#2017`).
    ///
    /// `plan` and `set_plan` each lock the connection for their own call, so a merge that read,
    /// merged and wrote in three calls could lose the other writer's steps: both read the plan as it
    /// was before either wrote. A caller that modifies what it read holds this for the whole
    /// sequence. Apart from the session's own [`SessionLock`] on purpose — a run holds that one for
    /// its whole turn, so taking it again here would wait out [`LOCK_WAIT`] on itself.
    plan_locks: Arc<Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>>,
    /// Where the pictures live, when the caller knows (`#1396`).
    ///
    /// `delete` takes a session's attachments with it, and the store cannot work that root out
    /// from its own directory: since `#1349` the pictures sit under the *workspace*
    /// (`[tools] workspace_root`, `[attachments] dir`) while the sessions sit under the state
    /// directory, and they are not siblings. A caller that has a `Config` hands it over with
    /// [`SessionStore::with_attachments_root`]; without it `delete` falls back to the legacy
    /// sibling guess, which is all a bare store can honestly do.
    attachments_root: Option<PathBuf>,
    /// The project a session written through this store belongs to (`#2994`).
    ///
    /// Set with [`SessionStore::in_workspace`] by a caller that has a `Config`; a bare store has
    /// none, so its sessions record no workspace — the honest answer for a store that was never
    /// told which project it is writing for. `None` here and an unrecorded `NULL` column are the
    /// same thing on purpose: `NULL` matches every workspace.
    workspace: Option<String>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The connection is not printable and carries nothing a caller needs to see.
        f.debug_struct("SessionStore")
            .field("dir", &self.dir)
            .finish()
    }
}

/// How long a run waits for another *process* to release a session before giving up.
pub const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How often the wait re-tries the lock.
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// How many times one lock take may reopen a `lock` path because the inode it locked is no
/// longer the one the path names. A `delete` unlinks the lock file once, so one reopen is the
/// common case; the bound only stops a path that is being replaced in a loop from spinning.
const LOCK_REOPEN_ATTEMPTS: usize = 8;

/// A held session lock. Dropping it releases the lock (the OS does the same if the
/// process dies, so a crash cannot leave a session permanently locked).
#[derive(Debug)]
pub struct SessionLock {
    id: String,
    /// The locked file: closing it drops the `flock`.
    _file: std::fs::File,
    /// The path the file was locked at, so a clean drop can unlink it (`#2408`).
    path: PathBuf,
}

impl SessionLock {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// The file an upgrade holds for the length of its swap (`#3018`).
///
/// Not a `<id>.lock`, so [`held_locks`] never mistakes it for a run and a run never mistakes it for
/// another session: it is `.upgrade.lock`, one per sessions directory, and the dot-name is what
/// `validate_id` already refuses to read.
pub const UPGRADE_LOCK: &str = ".upgrade.lock";

/// The guard an upgrade holds while it replaces the binaries (`#3018`).
///
/// `no_run_in_progress` is a *snapshot*: it asks at one instant and a run that starts a moment
/// later is not stopped — the binary it is running from is replaced underneath it. Holding this
/// lock for the whole swap closes that window from both ends: the upgrade holds it, and
/// [`upgrade_in_progress`] is what a run about to start asks. Dropping it releases the `flock`; the
/// OS does that too if the upgrade dies, so a crashed upgrade cannot leave runs permanently
/// refused.
#[derive(Debug)]
pub struct UpgradeLock {
    /// The locked file: closing it drops the `flock`.
    _file: std::fs::File,
    path: PathBuf,
}

impl UpgradeLock {
    /// Take the swap lock in `dir`, or say which run is in the way (`#3018`).
    ///
    /// `Ok(None)` means a run holds it right now — the caller refuses the upgrade with the
    /// sentence [`no_run_in_progress`](crate) already gives, which is the same decision at a
    /// different instant.
    pub fn take(dir: &Path) -> Result<Option<Self>> {
        std::fs::create_dir_all(dir).map_err(|e| Error::io_write(dir, e))?;
        let path = dir.join(UPGRADE_LOCK);
        let file = open_lock_file(&path)?;
        if !try_lock_exclusive(&file).map_err(|e| Error::io_write(&path, e))? {
            return Ok(None);
        }
        Ok(Some(Self { _file: file, path }))
    }

    /// The path, for a sentence that names what the upgrade is holding.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UpgradeLock {
    fn drop(&mut self) {
        // Unlink while holding the lock, the way a `SessionLock` does (`#2408`): a file left on
        // disk is litter, and `held_locks` reads the directory it sits in.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A run's half of `#3018`: whether an upgrade is swapping the binaries right now.
///
/// A run takes this for the length of its turn — the same window the upgrade holds
/// [`UpgradeLock`] through — so a swap cannot start under it. `Ok(true)` means the swap is in
/// progress and the caller must refuse; the sentence is the same one the upgrade gives.
///
/// `Ok(false)` is the ordinary answer: no upgrade is running, carry on. The lock is released by
/// the `UpgradeLock`'s drop (or by the OS when the upgrade process dies), never by the run.
pub fn upgrade_in_progress(dir: &Path) -> Result<bool> {
    let path = dir.join(UPGRADE_LOCK);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        // No file, no swap: not an error, and not a reason to create one.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io_write(&path, e)),
    };
    Ok(is_locked_by_another(&file))
}

/// `#2408`: the kernel releases the `flock` when the process dies but leaves the file on disk, so
/// a finished run used to leave `<id>.lock` behind until `doctor --fix`. A clean drop unlinks the
/// path while the lock is still held, and only when the path still names the inode this guard
/// locked — the same rule [`remove_stale_lock`] follows, so a `delete` that replaced the file is
/// never unlinked from under its new holder.
impl Drop for SessionLock {
    fn drop(&mut self) {
        let still_ours = path_names_inode(&self.path, &self._file).unwrap_or(false);
        if still_ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A stored `state` word back into the enum. An unknown word reads as `Stopped`: a goal this
/// build cannot name is not one it should keep working on.
fn goal_state(word: String) -> crate::goals::State {
    use crate::goals::State;
    match word.as_str() {
        "active" => State::Active,
        "paused" => State::Paused,
        "done" => State::Done,
        "blocked" => State::Blocked,
        _ => State::Stopped,
    }
}

fn open_lock_file(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|e| Error::io_write(path, e))
}

/// Record who holds the lock, so a refusal elsewhere can name them. Best effort: a failed
/// write must not fail the lock.
fn write_lock_holder(file: &mut std::fs::File) {
    let text = format!("pid {}\n", std::process::id());
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = file.write_all(text.as_bytes());
    let _ = file.flush();
}

#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        // Another process holds it; anywhere else would be a real error.
        Some(libc::EWOULDBLOCK) => Ok(false),
        _ => Err(err),
    }
}

#[cfg(not(unix))]
fn try_lock_exclusive(_file: &std::fs::File) -> std::io::Result<bool> {
    // No portable advisory lock without extra dependencies; the per-process mutex in the
    // runtime is all there is here (see the docs' limitations).
    Ok(true)
}

/// `(device, inode)` for an open file, and for what a path names now.
#[cfg(unix)]
fn file_identity(file: &std::fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn path_identity(path: &Path) -> std::io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some((meta.dev(), meta.ino()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether `path` still names the inode `file` holds locked.
fn path_names_inode(path: &Path, file: &std::fs::File) -> Result<bool> {
    #[cfg(unix)]
    {
        let held = file_identity(file).map_err(|e| Error::io_write(path, e))?;
        let named = path_identity(path).map_err(|e| Error::io_write(path, e))?;
        Ok(named == Some(held))
    }
    #[cfg(not(unix))]
    {
        // No `flock` to compare against; the guard is inert on this target anyway.
        let _ = (path, file);
        Ok(true)
    }
}

/// Take the exclusive lock on `file`, then confirm `path` still names that inode.
///
/// `delete` holds the lock on the `<id>.lock` inode and then unlinks it, so a process that
/// opened the path just before the unlink can win `flock` on the removed inode while the next
/// caller creates a new file at the same path. Both would then "hold" the same session
/// (#1066). A `flock` on an unlinked inode excludes nobody, so after winning it the taker
/// reopens the path and locks whatever it names now; the removed file is simply dropped.
///
/// `Ok(None)` means another holder has the file. An error is returned only if the path keeps
/// being replaced past [`LOCK_REOPEN_ATTEMPTS`], so a pathological path cannot spin forever.
fn lock_and_confirm(path: &Path, mut file: std::fs::File) -> Result<Option<std::fs::File>> {
    for attempt in 0..=LOCK_REOPEN_ATTEMPTS {
        if !try_lock_exclusive(&file).map_err(|e| Error::io_write(path, e))? {
            return Ok(None);
        }
        if path_names_inode(path, &file)? {
            return Ok(Some(file));
        }
        if attempt == LOCK_REOPEN_ATTEMPTS {
            return Err(Error::Session(format!(
                "the lock file {} keeps being replaced; gave up after {LOCK_REOPEN_ATTEMPTS} retries",
                path.display()
            )));
        }
        // The path names a different inode (or nothing): lock the file it names now.
        // Reassigning drops the old descriptor, which releases the flock on the dead inode.
        file = open_lock_file(path)?;
    }
    unreachable!("the loop returns on its last attempt")
}

/// Open the lock path and take the lock on the inode it names, following a `delete` that
/// unlinks that inode — see [`lock_and_confirm`].
fn try_lock_live(path: &Path) -> Result<Option<std::fs::File>> {
    let file = open_lock_file(path)?;
    lock_and_confirm(path, file)
}

/// Remove one stale session lock file, but only while holding the lock it names.
///
/// `doctor --fix` used to clear a list probed a moment earlier; a run could take the file
/// between the probe and the unlink, and unlinking a file another process holds is what let two
/// processes lock the same session (#1066). Taking the exclusive lock itself, re-checking that
/// the path still names that inode, and unlinking *while holding* closes that window.
/// `Ok(false)` means the file is held (or already gone) and was left alone, which is not a
/// failure.
pub fn remove_stale_lock(path: &Path) -> Result<bool> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io_write(path, e)),
    };
    if !try_lock_exclusive(&file).map_err(|e| Error::io_write(path, e))? {
        return Ok(false);
    }
    if !path_names_inode(path, &file)? {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_write(path, e)),
    }
}

/// `#2408`: remove every lock file in `dir` that no live process holds, returning how many went.
///
/// The same safe removal as `doctor --fix` (`remove_stale_lock` takes the lock and re-checks the
/// inode while holding it), run at process start so a crash or restart does not leave a pile for a
/// person to clean by hand. A directory that does not exist or cannot be read is zero removed, not
/// an error: startup must not fail over litter.
pub fn sweep_stale_locks(dir: &Path) -> usize {
    let mut removed = 0;
    for stale in stale_locks(dir) {
        if matches!(remove_stale_lock(&stale.path), Ok(true)) {
            removed += 1;
        }
    }
    removed
}

/// A session some process is running right now, as seen by [`held_locks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldLock {
    pub id: String,
    /// What the holder wrote into the lock file (`pid N`), or `another process`.
    pub holder: String,
}

/// Which sessions in `dir` are locked by a live run.
///
/// A lock file left behind by a finished run is not a lock — the OS drops the `flock` with the
/// process — so each file is probed with a non-blocking *shared* lock: it fails only while an
/// exclusive holder exists, and it never creates a file or waits. A directory that does not
/// exist holds nothing. On non-Unix targets there is no cross-process lock to ask about, and
/// the answer is always empty.
pub fn held_locks(dir: &Path) -> Vec<HeldLock> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut held = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".lock"))
        else {
            continue;
        };
        if validate_id(id).is_err() {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        if is_locked_by_another(&file) {
            let holder = std::fs::read_to_string(&path)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "another process".to_string());
            held.push(HeldLock {
                id: id.to_string(),
                holder,
            });
        }
    }
    held.sort_by(|a, b| a.id.cmp(&b.id));
    held
}

/// A lock file nobody is holding: its holder is gone, so the kernel released the lock and the
/// file is left behind. `eclipse doctor --fix` removes these.
///
/// Not `cfg(unix)` (`#774`): [`stale_locks`] is not, and `doctor` names this type, so the two
/// together were a crate that would not build for a non-unix target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleLock {
    pub path: PathBuf,
    /// The session the lock belongs to, taken from the file name — what `doctor` compares with the
    /// store to tell a leftover from a lock whose session is gone (`#497`).
    pub id: String,
    /// What the file says held it, for the message: `pid 1234`, or `another process`.
    pub holder: String,
}

/// The `<id>.lock` files in `dir` that are *not* held by a live process.
///
/// The counterpart of [`held_locks`]: that one answers "which sessions are in use", this one
/// answers "which leftovers can be cleaned up". A file whose `flock` is free is a file whose
/// holder died, because the kernel releases the lock then and nothing removes the file.
pub fn stale_locks(dir: &Path) -> Vec<StaleLock> {
    stale_locks_with(dir, cfg!(unix))
}

/// [`stale_locks`] with "this platform can ask who holds the file" passed in.
///
/// `#1400`: the answer is a property of the platform, not of the directory, so the rule that
/// depends on it is written once and tested on the box that runs the tests.
fn stale_locks_with(dir: &Path, can_probe: bool) -> Vec<StaleLock> {
    // A platform whose lock probe cannot answer must not be read as "nobody holds this": on the
    // non-Unix build `is_locked_by_another` is a stub returning `false`, so every `<id>.lock` —
    // including a running session's — was reported stale and `remove_stale_lock` would unlink it.
    // `held_locks` already answers empty there for the same reason.
    if !can_probe {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut stale = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".lock"))
        else {
            continue;
        };
        if validate_id(id).is_err() {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        if is_locked_by_another(&file) {
            continue;
        }
        let holder = std::fs::read_to_string(&path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "another process".to_string());
        let id = id.to_string();
        stale.push(StaleLock { path, id, holder });
    }
    stale.sort_by(|a, b| a.path.cmp(&b.path));
    stale
}

#[cfg(unix)]
fn is_locked_by_another(file: &std::fs::File) -> bool {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if rc == 0 {
        // Closing the descriptor drops the probe; nothing to undo.
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

#[cfg(not(unix))]
fn is_locked_by_another(_file: &std::fs::File) -> bool {
    false
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// How long ago a stored timestamp is, in the words a person would use. `0` says nothing
/// rather than claiming 1970: a session imported with no readable record has no time.
pub fn ago_words(at_ms: u64) -> String {
    if at_ms == 0 {
        return String::new();
    }
    let secs = now_ms().saturating_sub(at_ms) / 1000;
    match secs {
        0..=59 => "just now".to_string(),
        60..=3_599 => format!("{}m ago", secs / 60),
        3_600..=86_399 => format!("{}h ago", secs / 3_600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// Ids become file names, so only a conservative character set is accepted.
pub fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(Error::Session(format!("invalid session id {id:?}")))
    }
}

/// A tag's own shape (`#3016`): one word, no whitespace, no control characters, and short enough
/// to draw on a rail row.
///
/// The store's rule, the way [`validate_id`] and `rename`'s title are — so the command line, the
/// dashboard and the test all refuse the same strings with the same sentence. Whitespace is
/// refused rather than trimmed away: `two words` is either a typo or two tags, and guessing which
/// is worse than saying so.
pub fn validate_tag(tag: &str) -> Result<String> {
    let tag = tag.trim();
    if tag.is_empty() {
        return Err(Error::Session("tag is empty".into()));
    }
    if tag.chars().count() > MAX_TAG_CHARS {
        return Err(Error::Session(format!(
            "tag is longer than {MAX_TAG_CHARS} characters"
        )));
    }
    if tag.chars().any(char::is_control) {
        return Err(Error::Session("tag contains control characters".into()));
    }
    if tag.chars().any(char::is_whitespace) {
        return Err(Error::Session("tag contains whitespace".into()));
    }
    Ok(tag.to_string())
}

/// One row of the `sessions` table, read the way every listing reads it: the column order is the
/// one the `SELECT` in `list_rows` and `nearest` share, so the two cannot describe a row
/// differently.
fn session_info(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionInfo> {
    let updated: i64 = r.get(4)?;
    let messages: i64 = r.get(3)?;
    let pinned: i64 = r.get(6)?;
    let archived: i64 = r.get(7)?;
    let cost: Option<String> = r.get(8)?;
    let verdict: Option<String> = r.get(9)?;
    Ok(SessionInfo {
        id: r.get(0)?,
        title: r.get(1)?,
        preview: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        messages: messages.max(0) as usize,
        updated_ms: updated.max(0) as u64,
        origin: r.get(5)?,
        pinned: pinned != 0,
        archived: archived != 0,
        // A blob that will not parse reads as absent: the row then shows `--` rather than a
        // number nobody can vouch for.
        cost: cost.and_then(|s| serde_json::from_str::<TurnCost>(&s).ok()),
        // Same rule as the cost above, for the same reason: a verdict nobody can read is not one.
        verdict: verdict.and_then(|s| serde_json::from_str(&s).ok()),
        // `#2994`: the project row, as written. `NULL` reads as "unrecorded" — never as a guess.
        workspace: r.get(10)?,
    })
}

/// `%` and `_` are what a `LIKE` pattern means, so a typed id that happens to contain one has to
/// bring its own escape — otherwise `-s 1796000000000-4242-0` would be a pattern.
fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// What [`SessionStore::cancel_flare_run`] did (`#1216`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelRun {
    /// A running row was flagged; the run stops at its next boundary.
    Requested,
    /// The row exists and has already ended.
    Settled,
    /// No such run in this ledger.
    Unknown,
}

impl SessionStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            db: std::sync::Arc::new(std::sync::Mutex::new(None)),
            plan_locks: std::sync::Arc::new(
                std::sync::Mutex::new(std::collections::HashMap::new()),
            ),
            attachments_root: None,
            workspace: None,
        }
    }

    /// The lock to hold across a read-merge-write of one session's plan (`#2017`).
    ///
    /// Two `plan` calls that name the same session merge into the same list, and each of `plan` and
    /// `set_plan` is its own locked transaction: without this, the second write dropped what the
    /// first had just merged in. The table never shrinks — one entry per session a process merges —
    /// which is cheaper than a lifetime dance around the guard.
    pub fn plan_lock(&self, session: &str) -> Arc<std::sync::Mutex<()>> {
        let mut table = self.plan_locks.lock().unwrap_or_else(|e| e.into_inner());
        table.entry(session.to_string()).or_default().clone()
    }

    /// Tell the store where the pictures live, so `delete` can take them with it (`#1396`).
    ///
    /// Takes the `Config`'s answer, which is `None` when there is no state directory at all; a
    /// store with no root keeps the legacy behaviour rather than inventing one.
    pub fn with_attachments_root(mut self, root: Option<PathBuf>) -> Self {
        self.attachments_root = root;
        self
    }

    /// Tell the store which project its sessions belong to (`#2994`).
    ///
    /// Takes the canonical workspace root — `Config::workspace_root`, the same answer the file
    /// tools are confined to, so a session's column and the files it wrote name one directory.
    /// A caller that has no `Config`, and every test that builds a bare store, leaves it unset and
    /// records no workspace, which is a `NULL` row: one that matches every workspace.
    pub fn in_workspace(mut self, root: Option<PathBuf>) -> Self {
        self.workspace = root.map(|p| p.to_string_lossy().into_owned());
        self
    }

    /// The workspace to stamp on a row of this `origin`, or `None` for one that has none of its
    /// own (`#2994`).
    ///
    /// A session a person or a bot held belongs to the project this store was told about. A
    /// subagent or flare child (`subagent:…`, `flare:…`) and an API call (`api`) have no project
    /// of their own — the issue's own rule — so they stay `NULL` rather than inherit a guess.
    fn workspace_for_origin(&self, origin: &str) -> Option<&str> {
        if origin == Self::API_ORIGIN
            || origin.starts_with(SUBAGENT_ORIGIN)
            || origin.starts_with(FLARE_ORIGIN)
        {
            return None;
        }
        self.workspace.as_deref()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Sortable, unique-enough id: `<unix-ms>-<pid>-<counter>`.
    pub fn new_id(&self) -> String {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{}-{}-{}", now_ms(), std::process::id(), n)
    }

    fn lock_path(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.dir.join(format!("{id}.lock")))
    }

    /// The sessions directory, for a caller outside this module that has to ask about it (`#3018`).
    ///
    /// `upgrade_in_progress` reads `.upgrade.lock` from here, and the upgrade's own `Setup` builds
    /// the same list from `session_dirs`. `None` when the directory is empty — a store with no
    /// directory on disk has nothing an upgrade would swap under.
    pub fn dir_for_upgrade_check(&self) -> Option<PathBuf> {
        (!self.dir.as_os_str().is_empty()).then(|| self.dir.clone())
    }

    /// Run `f` against the database, opening (and migrating, and importing any legacy
    /// `.jsonl` files) on first use.
    ///
    /// Opening lazily keeps [`SessionStore::new`] infallible — the CLI constructs a store
    /// before it knows whether the state directory is usable — and puts the error where it
    /// can be reported: on the call that needed the data.
    /// `pub(crate)` so the runtime's tests can inject a failure (a rejecting trigger) and
    /// check that a failed memory save is reported instead of breaking the run.
    pub(crate) fn with_db<T>(&self, f: impl FnOnce(&mut Db) -> Result<T>) -> Result<T> {
        let mut guard = self
            .db
            .lock()
            .map_err(|_| Error::Session("session store is poisoned".into()))?;
        if guard.is_none() {
            *guard = Some(Db::open(&self.dir)?);
        }
        f(guard.as_mut().expect("just opened"))
    }

    /// Take an exclusive lock on one session so two *processes* (the CLI and the
    /// dashboard, or two shells) cannot interleave their messages into the same
    /// transcript. Waits up to `wait` for a holder to finish. Dropping the guard releases
    /// it, and the OS releases it if the process dies, so a crashed run leaves nothing
    /// stuck.
    ///
    /// On non-Unix targets no cross-process lock is taken (the guard is inert); within one
    /// process the runtime's own per-session mutex still applies.
    pub async fn lock(&self, id: &str, wait: std::time::Duration) -> Result<SessionLock> {
        let path = self.lock_path(id)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| Error::io_write(&self.dir, e))?;
        let started = std::time::Instant::now();
        loop {
            // Re-run the take from the path on each poll: a holder may have deleted the file
            // since the last attempt, and the lock has to land on whatever inode the path names
            // now (#1066).
            match try_lock_live(&path)? {
                Some(mut file) => {
                    write_lock_holder(&mut file);
                    return Ok(SessionLock {
                        id: id.to_string(),
                        _file: file,
                        path,
                    });
                }
                None => {
                    if started.elapsed() >= wait {
                        let holder = std::fs::read_to_string(&path)
                            .ok()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "another process".to_string());
                        return Err(Error::Session(format!(
                            "session {id} is in use by {holder}; waited {}s",
                            wait.as_secs()
                        )));
                    }
                    tokio::time::sleep(LOCK_POLL).await;
                }
            }
        }
    }

    /// One non-blocking attempt at the same lock [`lock`](Self::lock) takes, for a caller that
    /// has no future to await it in — a UI thread asking "is a run in flight?" before it fires a
    /// `/loop` tick (`#173`). `Ok(Some)` means the caller now holds it and must drop it.
    ///
    /// It is the same primitive, not a second opinion: the lock is `flock`, and a session's lock
    /// file is a session's lock file whether the take is polled or instantaneous.
    pub fn try_lock(&self, id: &str) -> Result<Option<SessionLock>> {
        let path = self.lock_path(id)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| Error::io_write(&self.dir, e))?;
        match try_lock_live(&path)? {
            Some(mut file) => {
                write_lock_holder(&mut file);
                Ok(Some(SessionLock {
                    id: id.to_string(),
                    _file: file,
                    path,
                }))
            }
            None => Ok(None),
        }
    }

    /// `#172`: write a session's goal, replacing whatever was there.
    ///
    /// One goal per session, so this is an upsert rather than an append: `/goal <text>` on a
    /// session that already has one replaces it, which is what "one standing goal" means.
    pub fn set_goal(&self, goal: &crate::goals::Goal) -> Result<()> {
        validate_id(&goal.session)?;
        self.with_db(|db| {
            // The session row exists so the goal has something to belong to. Written alone, a goal
            // insert that then failed left the row behind — an empty session nobody asked for,
            // listed as if they had opened one (`#565`).
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO sessions (id, created_ms, updated_ms, messages, origin, workspace)
                 VALUES (?1, ?2, ?2, 0, 'native', ?3)
                 ON CONFLICT(id) DO NOTHING",
                params![
                    goal.session,
                    goal.created_ms,
                    self.workspace_for_origin("native")
                ],
            )
            .map_err(|e| Error::Session(format!("could not ensure the session row: {e}")))?;
            tx.execute(
                "INSERT INTO goals
                     (session_id, text, gate, budget, turns, state, note, garbage,
                      created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(session_id) DO UPDATE SET
                     text = excluded.text, gate = excluded.gate, budget = excluded.budget,
                     turns = excluded.turns, state = excluded.state, note = excluded.note,
                     garbage = excluded.garbage, updated_ms = excluded.updated_ms",
                params![
                    goal.session,
                    goal.text,
                    goal.gate,
                    goal.budget as i64,
                    goal.turns as i64,
                    goal.state.as_str(),
                    goal.note,
                    goal.garbage as i64,
                    goal.created_ms,
                    goal.updated_ms,
                ],
            )
            .map_err(|e| Error::Session(format!("could not save the goal: {e}")))?;
            tx.commit()?;
            Ok(())
        })
    }

    /// `#657`: replace a session's plan and report the revision it is now at.
    ///
    /// One act, four statements, one transaction: the session row (a plan can exist before the
    /// session has any messages), the revision, the deletion of the old steps, and the new ones.
    /// `#565` is why they are not four autocommit calls — a crash between the delete and the
    /// insert would leave a plan with no steps, which reads as "nothing to do".
    ///
    /// The revision is read back inside the transaction rather than computed here: two writers
    /// racing must not both believe they are at revision 4.
    pub fn set_plan(&self, session: &str, items: &[crate::plans::Item]) -> Result<u64> {
        validate_id(session)?;
        let now = now_ms();
        self.with_db(|db| {
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO sessions (id, created_ms, updated_ms, messages, origin, workspace)
                 VALUES (?1, ?2, ?2, 0, 'native', ?3)
                 ON CONFLICT(id) DO NOTHING",
                params![session, now as i64, self.workspace_for_origin("native")],
            )
            .map_err(|e| Error::Session(format!("could not ensure the session row: {e}")))?;
            tx.execute(
                "INSERT INTO plans (session_id, revision, updated_ms) VALUES (?1, 1, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET
                     revision = revision + 1,
                     updated_ms = excluded.updated_ms",
                params![session, now as i64],
            )
            .map_err(|e| Error::Session(format!("could not save the plan: {e}")))?;
            let revision: i64 = tx
                .query_row(
                    "SELECT revision FROM plans WHERE session_id = ?1",
                    params![session],
                    |r| r.get(0),
                )
                .map_err(|e| Error::Session(format!("could not read the plan revision: {e}")))?;
            tx.execute(
                "DELETE FROM plan_items WHERE session_id = ?1",
                params![session],
            )
            .map_err(|e| Error::Session(format!("could not replace the steps: {e}")))?;
            for (position, item) in items.iter().enumerate() {
                tx.execute(
                    "INSERT INTO plan_items (session_id, id, content, status, parent, position)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        session,
                        item.id,
                        item.content,
                        item.status.as_str(),
                        item.parent,
                        position as i64
                    ],
                )
                .map_err(|e| Error::Session(format!("could not save step `{}`: {e}", item.id)))?;
            }
            tx.commit()?;
            Ok(revision as u64)
        })
    }

    /// `#657`: a session's plan, in the order it was written, if it has one.
    pub fn plan(&self, session: &str) -> Result<Option<crate::plans::Plan>> {
        validate_id(session)?;
        self.with_db(|db| {
            let revision: Option<i64> = db
                .conn
                .query_row(
                    "SELECT revision FROM plans WHERE session_id = ?1",
                    params![session],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(revision) = revision else {
                return Ok(None);
            };
            let mut stmt = db.conn.prepare(
                "SELECT id, content, status, parent FROM plan_items
                   WHERE session_id = ?1 ORDER BY position",
            )?;
            let items = stmt
                .query_map(params![session], |r| {
                    Ok(crate::plans::Item {
                        id: r.get(0)?,
                        content: r.get(1)?,
                        // A status word this build does not know is `pending`, not a failed read:
                        // a newer eclipse that wrote `blocked` must not make an older one refuse
                        // to open the session at all.
                        status: crate::plans::Status::parse(&r.get::<_, String>(2)?)
                            .unwrap_or(crate::plans::Status::Pending),
                        parent: r.get(3)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(Some(crate::plans::Plan {
                revision: revision as u64,
                items,
            }))
        })
    }

    /// `#172`: a session's goal, if it has one.
    pub fn goal(&self, id: &str) -> Result<Option<crate::goals::Goal>> {
        validate_id(id)?;
        self.with_db(|db| {
            let found = db
                .conn
                .query_row(
                    "SELECT text, gate, budget, turns, state, note, garbage, created_ms, updated_ms
                       FROM goals WHERE session_id = ?1",
                    params![id],
                    |r| {
                        Ok(crate::goals::Goal {
                            session: id.to_string(),
                            text: r.get(0)?,
                            gate: r.get(1)?,
                            budget: r.get::<_, i64>(2)? as u32,
                            turns: r.get::<_, i64>(3)? as u32,
                            state: goal_state(r.get::<_, String>(4)?),
                            note: r.get(5)?,
                            garbage: r.get::<_, i64>(6)? != 0,
                            created_ms: r.get(7)?,
                            updated_ms: r.get(8)?,
                        })
                    },
                )
                .optional()?;
            Ok(found)
        })
    }

    /// Remove a session's goal and its judgements (`/goal clear`).
    pub fn clear_goal(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            // One act, two tables. Both deletes apart, a crash in between left the judgements of
            // the goal that was just cleared, and the next goal on this session inherited them —
            // its first turn was judged against somebody else's work (`#565`).
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM goals WHERE session_id = ?1", params![id])
                .map_err(|e| Error::Session(format!("could not clear the goal: {e}")))?;
            tx.execute("DELETE FROM goal_turns WHERE session_id = ?1", params![id])
                .map_err(|e| Error::Session(format!("could not clear the judgements: {e}")))?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Record one judgement, keyed by the turn number it judged.
    pub fn record_goal_turn(&self, id: &str, judgement: &crate::goals::Judgement) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            db.conn
                .execute(
                    "INSERT INTO goal_turns (session_id, turn, verdict, why, at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(session_id, turn) DO UPDATE SET
                         verdict = excluded.verdict, why = excluded.why, at_ms = excluded.at_ms",
                    params![
                        id,
                        judgement.turn as i64,
                        judgement.verdict,
                        judgement.why,
                        judgement.at_ms,
                    ],
                )
                .map_err(|e| Error::Session(format!("could not record the judgement: {e}")))?;
            Ok(())
        })
    }

    /// Every judgement about a session's goal, oldest first.
    pub fn goal_turns(&self, id: &str) -> Result<Vec<crate::goals::Judgement>> {
        validate_id(id)?;
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare(
                    "SELECT turn, verdict, why, at_ms FROM goal_turns
                      WHERE session_id = ?1 ORDER BY turn",
                )
                .map_err(|e| Error::Session(format!("could not read the judgements: {e}")))?;
            let rows = stmt
                .query_map(params![id], |r| {
                    Ok(crate::goals::Judgement {
                        turn: r.get::<_, i64>(0)? as u32,
                        verdict: r.get(1)?,
                        why: r.get(2)?,
                        at_ms: r.get(3)?,
                    })
                })
                .map_err(|e| Error::Session(format!("could not read the judgements: {e}")))?;
            // A row that will not decode is an error, not a row to drop (`#774`): swallowing it
            // shrank a goal's history silently, and every other reader in this file propagates.
            let out: Vec<crate::goals::Judgement> = rows
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| Error::Session(format!("could not read the judgements: {e}")))?;
            Ok(out)
        })
    }

    /// Every goal a process could still work on — `Active` or `Paused`, newest first.
    ///
    /// The dashboard's sweeper asks this each pass: a goal is due when its last turn said
    /// "continue", which is a fact on the row, not a timer in a task.
    pub fn live_goals(&self) -> Result<Vec<crate::goals::Goal>> {
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare(
                    "SELECT session_id, text, gate, budget, turns, state, note, garbage,
                            created_ms, updated_ms
                       FROM goals WHERE state IN ('active', 'paused') ORDER BY updated_ms DESC",
                )
                .map_err(|e| Error::Session(format!("could not list goals: {e}")))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(crate::goals::Goal {
                        session: r.get(0)?,
                        text: r.get(1)?,
                        gate: r.get(2)?,
                        budget: r.get::<_, i64>(3)? as u32,
                        turns: r.get::<_, i64>(4)? as u32,
                        state: goal_state(r.get::<_, String>(5)?),
                        note: r.get(6)?,
                        garbage: r.get::<_, i64>(7)? != 0,
                        created_ms: r.get(8)?,
                        updated_ms: r.get(9)?,
                    })
                })
                .map_err(|e| Error::Session(format!("could not list goals: {e}")))?;
            // Same rule as the judgements above: a goal that will not decode must not vanish from
            // the sweeper's list, where being absent means never being continued (`#774`).
            let out: Vec<crate::goals::Goal> = rows
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| Error::Session(format!("could not list goals: {e}")))?;
            Ok(out)
        })
    }

    /// Whether some process is running this session right now — the busy test `/loop` uses.
    ///
    /// A probe, not a reservation: it takes the lock and releases it, so a run that starts in the
    /// same instant is not blocked by the question. What it answers is "was it free a moment
    /// ago", which is what a tick landing on a busy session needs to know.
    pub fn is_busy(&self, id: &str) -> bool {
        match self.try_lock(id) {
            Ok(Some(lock)) => {
                drop(lock);
                false
            }
            Ok(None) => true,
            // A lock file that cannot be opened is not evidence of a run in flight; the run
            // itself will say what went wrong and that is the better place to report it.
            Err(_) => false,
        }
    }

    /// Whether a session row exists, with a store failure surfaced as one.
    ///
    /// [`exists`](Self::exists) answers a yes/no a caller may only be printing; a caller about to
    /// write needs the difference between "no row" and "the database would not open", or a lock
    /// timeout is reported to the user as `no such session` (`#2192`).
    fn try_exists(&self, id: &str) -> Result<bool> {
        if validate_id(id).is_err() {
            return Ok(false);
        }
        self.with_db(|db| {
            let found: Option<i64> = db
                .conn
                .query_row("SELECT 1 FROM sessions WHERE id = ?1", params![id], |r| {
                    r.get(0)
                })
                .optional()?;
            Ok(found.is_some())
        })
    }

    pub fn exists(&self, id: &str) -> bool {
        self.try_exists(id).unwrap_or(false)
    }

    /// `#2567`: make sure a session row exists for `id`, creating an empty one when it does not.
    ///
    /// A `/model` or `/route` pick in the welcome pane mints the id the first turn will use and
    /// writes that session's pin, and `save_session_pin` refuses an id with no row. This is the
    /// same insert a first message makes, and a no-op once the row is there.
    pub fn ensure_row(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        let now = now_ms() as i64;
        self.with_db(|db| {
            db.conn
                .execute(
                    "INSERT INTO sessions (id, created_ms, updated_ms, messages, origin, workspace)
                     VALUES (?1, ?2, ?2, 0, 'native', ?3)
                     ON CONFLICT(id) DO NOTHING",
                    params![id, now, self.workspace_for_origin("native")],
                )
                .map_err(|e| Error::Session(format!("could not ensure the session row: {e}")))?;
            Ok(())
        })
    }

    /// Record the calls of one assistant message as waiting for an answer.
    ///
    /// A row that already exists keeps its decision: the same call recorded twice has the same
    /// answer or none, and the second recording can arrive while the run that asked is already
    /// stopping, which is exactly when overwriting a decision would lose it.
    pub fn record_pending(
        &self,
        id: &str,
        seq: i64,
        calls: &[crate::approvals::Pending],
    ) -> Result<()> {
        self.record_pending_at(id, seq, 0, calls)
    }

    /// The same, with the position `calls[0]` holds in its assistant message.
    ///
    /// `ord` is half of the row's key, so a caller that records one call at a time has to pass the
    /// position that call actually holds: every call written at 0 collides with the first one, and
    /// `ON CONFLICT DO NOTHING` then drops the rest of the turn silently (#547).
    pub fn record_pending_at(
        &self,
        id: &str,
        seq: i64,
        ord: usize,
        calls: &[crate::approvals::Pending],
    ) -> Result<()> {
        self.record_at_kind(id, seq, ord, calls, crate::approvals::RowKind::Question)
    }

    /// `#3071`: the intent record `#2993` writes for every call of a batch before any is
    /// dispatched, so a death mid-flight leaves something the next run can ask about.
    ///
    /// It is a row of the same shape as a question and it is explicitly **not** one: nobody is
    /// owed an answer for a call that is running, and the runtime deletes the row the moment the
    /// call's result is stored. [`crate::approvals::waiting`] and [`waiting_counts`](Self::waiting_counts)
    /// therefore skip it, and [`defer_pending_at`](Self::defer_pending_at) turns it into the
    /// question it becomes if the gate really does defer the call.
    pub fn record_intent_at(
        &self,
        id: &str,
        seq: i64,
        ord: usize,
        calls: &[crate::approvals::Pending],
    ) -> Result<()> {
        self.record_at_kind(id, seq, ord, calls, crate::approvals::RowKind::Intent)
    }

    fn record_at_kind(
        &self,
        id: &str,
        seq: i64,
        ord: usize,
        calls: &[crate::approvals::Pending],
        kind: crate::approvals::RowKind,
    ) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            let tx = db.conn.transaction()?;
            for (offset, call) in calls.iter().enumerate() {
                tx.execute(
                    "INSERT INTO approvals
                         (session_id, seq, ord, call_id, tool, summary, args, decision, decided_ms, kind)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, ?8)
                     ON CONFLICT(session_id, seq, ord) DO NOTHING",
                    params![
                        id,
                        seq,
                        (ord + offset) as i64,
                        call.call_id,
                        call.tool,
                        call.summary,
                        call.args,
                        kind.as_str()
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// `#3071`: this call was written down as an intent to run and the gate deferred it, so the
    /// row is now a question somebody has to answer.
    ///
    /// The intent row is written first (`#2993`) and its `ON CONFLICT DO NOTHING` leaves an
    /// existing row alone — which is right for a second recording of the same question and wrong
    /// for this promotion, because it would leave a deferred call invisible to every count and to
    /// `eclipse approve --list`. Only the kind moves: a decision that arrived while the run was
    /// stopping is left where it is.
    pub fn defer_pending_at(&self, id: &str, seq: i64, ord: usize) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            db.conn.execute(
                "UPDATE approvals SET kind = 'question'
                  WHERE session_id = ?1 AND seq = ?2 AND ord = ?3 AND kind = 'intent'",
                params![id, seq, ord as i64],
            )?;
            Ok(())
        })
    }

    /// Every recorded call for a session, oldest message first and in the order the model made
    /// them — the order `eclipse approve --index N` counts in.
    pub fn pending_calls(&self, id: &str) -> Result<Vec<crate::approvals::PendingCall>> {
        validate_id(id)?;
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT seq, ord, call_id, tool, summary, args, decision, decided_ms, by, kind
                   FROM approvals WHERE session_id = ?1 ORDER BY seq, ord",
            )?;
            let rows = stmt
                .query_map(params![id], |r| {
                    let stored: Option<String> = r.get(6)?;
                    Ok(crate::approvals::PendingCall {
                        seq: r.get(0)?,
                        ord: r.get::<_, i64>(1)? as usize,
                        call: crate::approvals::Pending::new(
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ),
                        decision: stored.as_deref().map(crate::approvals::Decision::parse),
                        decided_ms: r.get(7)?,
                        by: r.get(8)?,
                        kind: crate::approvals::RowKind::parse(
                            &r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                        ),
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Write the answer for one recorded call. Refused if the call is not recorded: an approval
    /// for a call that does not exist would resolve nothing, and silently accepting it would
    /// tell the user their answer counted.
    pub fn decide_pending(
        &self,
        id: &str,
        seq: i64,
        ord: usize,
        decision: &crate::approvals::Decision,
        by: &str,
    ) -> Result<()> {
        validate_id(id)?;
        // `Defer` has no stored value, and writing one would make "still waiting" look like an
        // answer: the row keeps its `NULL` and nothing goes in the log.
        let Some(stored) = decision.store() else {
            return Ok(());
        };
        let now = now_ms() as i64;
        let changed = self.with_db(|db| {
            // One write, two tables, and the issue's point: the log row is only meaningful
            // *because* the ruling landed, and someone reading the log while the `approvals` row
            // is cleared must never see the answer without the entry that says who gave it.
            // `Immediate` takes the write lock at BEGIN rather than at the first statement, so two
            // processes settle who writes before either has half-written (`#565`).
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                "UPDATE approvals SET decision = ?4, decided_ms = ?5, by = ?6
                  WHERE session_id = ?1 AND seq = ?2 AND ord = ?3",
                params![&id, seq, ord as i64, &stored, now, by],
            )?;
            // The row is deleted once the answer is in the transcript, so the log is what makes
            // "who let this through" answerable afterwards.
            if changed > 0 {
                tx.execute(
                    "INSERT INTO approval_log
                         (session_id, at_ms, call_id, tool, summary, decision, by)
                     SELECT session_id, ?4, call_id, tool, summary, ?5, ?6 FROM approvals
                      WHERE session_id = ?1 AND seq = ?2 AND ord = ?3",
                    params![&id, seq, ord as i64, now, &stored, by],
                )?;
            }
            tx.commit()?;
            Ok(changed)
        })?;
        if changed == 0 {
            return Err(Error::Session(format!(
                "{id}: no tool call recorded at message {seq}, position {ord}"
            )));
        }
        Ok(())
    }

    /// Note a ruling that had no waiting row: a judge's allow or deny (`#340`), a judge's hand-off
    /// to a person and the person's own answer to a card (`#831`).
    ///
    /// Those calls never become pending — nothing is waiting on them — so there is no row to hang
    /// the decider on, and the log is the only place the decision can live. Written best-effort by
    /// the caller: a bookkeeping failure must never turn an approval into a refusal.
    ///
    /// `why` is the sentence a hand-off carries onto the card; it is the only thing stored for a
    /// `Defer`, whose pending-table form is deliberately nothing at all.
    pub fn log_decision(
        &self,
        id: &str,
        call: &crate::approvals::Pending,
        decision: &crate::approvals::Decision,
        why: Option<&str>,
        by: &str,
    ) -> Result<()> {
        validate_id(id)?;
        let Some(stored) = decision.store_ruling(why) else {
            return Ok(());
        };
        let now = now_ms() as i64;
        self.with_db(|db| {
            Ok(db.conn.execute(
                "INSERT INTO approval_log (session_id, at_ms, call_id, tool, summary, decision, by)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    now,
                    &call.call_id,
                    &call.tool,
                    &call.summary,
                    &stored,
                    by
                ],
            )?)
        })?;
        Ok(())
    }

    /// Every ruling recorded for a session, oldest first (`#340`).
    ///
    /// The pending rows are transient by design, so this is the only place "who let this through"
    /// survives. One row per answered call: the decision as stored (`allow`, `deny:<why>`) and who
    /// answered it.
    pub fn approval_log(&self, id: &str) -> Result<Vec<crate::approvals::Ruling>> {
        validate_id(id)?;
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT at_ms, call_id, tool, summary, decision, by FROM approval_log
                  WHERE session_id = ?1 ORDER BY at_ms, rowid",
            )?;
            let rows = stmt
                .query_map(params![id], |r| {
                    Ok(crate::approvals::Ruling {
                        at_ms: r.get(0)?,
                        call_id: r.get(1)?,
                        tool: r.get(2)?,
                        summary: r.get(3)?,
                        decision: crate::approvals::Decision::parse(&r.get::<_, String>(4)?),
                        by: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Forget the recorded calls of a session — the run that asked has answered them in the
    /// transcript, or the session is gone. Returns how many rows went.
    pub fn clear_pending(&self, id: &str) -> Result<usize> {
        validate_id(id)?;
        self.with_db(|db| {
            Ok(db
                .conn
                .execute("DELETE FROM approvals WHERE session_id = ?1", params![id])?)
        })
    }

    /// Forget one recorded call — its answer has been written into the transcript as the tool
    /// result, which is the durable record a reader actually reads.
    pub fn clear_call(&self, id: &str, call_id: &str) -> Result<usize> {
        validate_id(id)?;
        self.with_db(|db| {
            Ok(db.conn.execute(
                "DELETE FROM approvals WHERE session_id = ?1 AND call_id = ?2",
                params![id, call_id],
            )?)
        })
    }

    /// The `seq` a session's transcript ends at, or -1 for an empty one.
    pub fn last_seq(&self, id: &str) -> Result<i64> {
        validate_id(id)?;
        self.with_db(|db| {
            Ok(db.conn.query_row(
                "SELECT COALESCE(MAX(seq), -1) FROM messages WHERE session_id = ?1",
                params![id],
                |r| r.get(0),
            )?)
        })
    }

    /// The newest row of a transcript, or `None` for an empty one.
    ///
    /// One `ORDER BY seq DESC LIMIT 1` rather than [`load`](Self::load) and a pop: this is read
    /// once per settled turn, to tell a Stop pressed between steps from a turn that died holding a
    /// tool call, and a run's whole history is the wrong thing to deserialise for that question.
    pub fn tail_message(&self, id: &str) -> Result<Option<Message>> {
        validate_id(id)?;
        self.with_db(|db| {
            let row = db.conn.query_row(
                "SELECT body FROM messages WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1",
                params![id],
                |r| r.get::<_, String>(0),
            );
            match row {
                Ok(body) => Ok(Some(
                    serde_json::from_str(&body).map_err(|e| Error::Session(e.to_string()))?,
                )),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(Error::Session(e.to_string())),
            }
        })
    }

    /// Append one message to the session, creating it on first use.
    /// How one tool call ended, for the marks a replayed session draws (`#447`).
    ///
    /// The verdict belongs beside the message, not inside it: a `tool` message is the model's wire
    /// shape, and a field there would either be sent to the model or skipped and never stored. The
    /// call id is what a replayed row joins on, so it is the key.
    ///
    /// `#3087`: `cancelled` rides the same row. A call stopped at a person's request is neither a
    /// success nor a failure, and a bool could hold neither reading — the row then drew a
    /// cancelled call as a break. `set_tool_outcome_cancelled` is the one caller that passes `true`.
    pub fn set_tool_outcome(&self, id: &str, call_id: &str, is_error: bool) -> Result<()> {
        self.set_tool_outcome_full(id, call_id, is_error, false)
    }

    /// [`set_tool_outcome`](Self::set_tool_outcome) for a call that was cancelled (`#3087`).
    pub fn set_tool_outcome_cancelled(&self, id: &str, call_id: &str) -> Result<()> {
        self.set_tool_outcome_full(id, call_id, false, true)
    }

    fn set_tool_outcome_full(
        &self,
        id: &str,
        call_id: &str,
        is_error: bool,
        cancelled: bool,
    ) -> Result<()> {
        validate_id(id)?;
        let session = id.to_string();
        let call = call_id.to_string();
        self.with_db(|db| {
            db.conn
                .execute(
                    "INSERT INTO tool_outcomes (session_id, call_id, is_error, cancelled)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (session_id, call_id) DO UPDATE SET is_error = excluded.is_error,
                                                                     cancelled = excluded.cancelled",
                    rusqlite::params![session, call, is_error as i64, cancelled as i64],
                )
                .map_err(|e| Error::Session(e.to_string()))?;
            Ok(())
        })
    }

    /// The change rows one call drew, kept when the call happened (`#2709`).
    ///
    /// The rows belong beside the message and the verdict, not inside either: a `tool` message is
    /// the model's wire shape, and the verdict is a boolean. What this saves is a derivation — a
    /// `write_file`'s rows used to be recomputed on every read from the checkpoint store, which
    /// answered about the file as it is *now* rather than as the call left it, and cost a whole
    /// snapshot's `git diff` per row.
    ///
    /// An empty map is a session recorded before this table existed, and the reader falls back.
    pub fn set_tool_change(&self, id: &str, call_id: &str, rows: &str) -> Result<()> {
        validate_id(id)?;
        let session = id.to_string();
        let call = call_id.to_string();
        let rows = rows.to_string();
        self.with_db(|db| {
            db.conn
                .execute(
                    "INSERT INTO tool_changes (session_id, call_id, rows) VALUES (?1, ?2, ?3)
                     ON CONFLICT (session_id, call_id) DO UPDATE SET rows = excluded.rows",
                    rusqlite::params![session, call, rows],
                )
                .map_err(|e| Error::Session(e.to_string()))?;
            Ok(())
        })
    }

    /// Every recorded change for a session, by call id — the JSON-encoded [`diff::Row`] entries
    /// each call drew, as [`Change::encode`](crate::changes::Change::encode) wrote them.
    ///
    /// One query for the whole transcript, like [`tool_outcomes`](Self::tool_outcomes), because a
    /// page reads it for every row it draws.
    pub fn tool_changes(&self, id: &str) -> Result<std::collections::HashMap<String, String>> {
        validate_id(id)?;
        let session = id.to_string();
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare("SELECT call_id, rows FROM tool_changes WHERE session_id = ?1")
                .map_err(|e| Error::Session(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params![session], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| Error::Session(e.to_string()))?;
            let mut out = std::collections::HashMap::new();
            for row in rows {
                let (call, text) = row.map_err(|e| Error::Session(e.to_string()))?;
                out.insert(call, text);
            }
            Ok(out)
        })
    }

    /// The digest one call's result was reduced to (`#3005`).
    ///
    /// Kept beside the message and the verdict for the same reason [`set_tool_change`] is: the
    /// digest is a fact about the call, decided where the result is produced, and the reader (the
    /// prune) has only the transcript row to go on. The call id is the join key the other two
    /// tables already use, so a replayed row, an outcome mark and a digest agree on one name.
    pub fn set_tool_digest(&self, id: &str, call_id: &str, digest: &str) -> Result<()> {
        validate_id(id)?;
        let session = id.to_string();
        let call = call_id.to_string();
        let digest = digest.to_string();
        self.with_db(|db| {
            db.conn
                .execute(
                    "INSERT INTO tool_digests (session_id, call_id, digest) VALUES (?1, ?2, ?3)
                     ON CONFLICT (session_id, call_id) DO UPDATE SET digest = excluded.digest",
                    rusqlite::params![session, call, digest],
                )
                .map_err(|e| Error::Session(e.to_string()))?;
            Ok(())
        })
    }

    /// Every recorded digest for a session, by call id — one query for the whole transcript, like
    /// [`tool_changes`](Self::tool_changes) and [`tool_outcomes`](Self::tool_outcomes).
    ///
    /// Empty for a session recorded before this build, and the prune then shortens a result the
    /// way it always did: a digest is what makes a stub lossless, not what makes it possible.
    pub fn tool_digests(&self, id: &str) -> Result<std::collections::HashMap<String, String>> {
        validate_id(id)?;
        let session = id.to_string();
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare("SELECT call_id, digest FROM tool_digests WHERE session_id = ?1")
                .map_err(|e| Error::Session(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params![session], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| Error::Session(e.to_string()))?;
            let mut out = std::collections::HashMap::new();
            for row in rows {
                let (call, text) = row.map_err(|e| Error::Session(e.to_string()))?;
                out.insert(call, text);
            }
            Ok(out)
        })
    }

    /// Every recorded verdict for a session, by call id. An empty map is a session recorded before
    /// this table existed, and the reader falls back to reading the text.
    pub fn tool_outcomes(&self, id: &str) -> Result<std::collections::HashMap<String, bool>> {
        validate_id(id)?;
        let session = id.to_string();
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare("SELECT call_id, is_error FROM tool_outcomes WHERE session_id = ?1")
                .map_err(|e| Error::Session(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params![session], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
                })
                .map_err(|e| Error::Session(e.to_string()))?;
            let mut out = std::collections::HashMap::new();
            for row in rows {
                let (call, is_error) = row.map_err(|e| Error::Session(e.to_string()))?;
                out.insert(call, is_error);
            }
            Ok(out)
        })
    }

    /// `#3087`: which calls were cancelled, by call id — the flag beside the verdict in
    /// [`tool_outcomes`](Self::tool_outcomes).
    ///
    /// A call that was stopped on request did not fail and did not succeed, and `is_error` is a
    /// bool that can hold neither: a row painted from it drew a cancelled call as a break on the
    /// terminal and as a red card on the page. A session recorded before this column existed
    /// answers with an empty map, and the reader falls back to the sentence the cancel path writes
    /// ([`crate::cancel::is_cancelled_sentence`]).
    pub fn cancelled_calls(&self, id: &str) -> Result<std::collections::HashSet<String>> {
        validate_id(id)?;
        let session = id.to_string();
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare(
                    "SELECT call_id FROM tool_outcomes WHERE session_id = ?1 AND cancelled = 1",
                )
                .map_err(|e| Error::Session(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params![session], |row| row.get::<_, String>(0))
                .map_err(|e| Error::Session(e.to_string()))?;
            let mut out = std::collections::HashSet::new();
            for row in rows {
                out.insert(row.map_err(|e| Error::Session(e.to_string()))?);
            }
            Ok(out)
        })
    }

    pub fn append(&self, id: &str, message: &Message) -> Result<()> {
        self.append_seq(id, message).map(|_| ())
    }

    /// [`append`](Self::append), returning the `seq` the message was stored under. A pending
    /// approval is keyed by the message that carried the call, so the loop needs the number it
    /// cannot compute itself: the store owns sequence allocation.
    pub fn append_seq(&self, id: &str, message: &Message) -> Result<i64> {
        validate_id(id)?;
        let now = now_ms() as i64;
        let body = serde_json::to_string(message).map_err(|e| Error::Session(e.to_string()))?;
        let role = role_name(message.role);
        // The preview is the first thing the user said; it is captured once, when that
        // message arrives, so listing never has to walk the transcript.
        let preview = (message.role == Role::User)
            .then(|| {
                message
                    .content
                    .as_deref()
                    .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
                    .map(|t| t.chars().take(60).collect::<String>())
            })
            .flatten()
            // An empty string is not a preview. `COALESCE(preview, ?3)` fills only a NULL, so a
            // user row that said nothing (a picture and no text) used to freeze the listing at
            // "untitled" for the rest of the session, even after a real message arrived.
            .filter(|p| !p.trim().is_empty());

        let seq = self.with_db(|db| {
            let tx = db.conn.transaction()?;
            // The session row first: the foreign key on `messages` is immediate, and a
            // message cannot be inserted before the thing it belongs to exists. The row written
            // here is a person's session, so it records the project it was typed in (`#2994`) —
            // the same stamp `begin_row` puts on the row `append` creates.
            let workspace = self.workspace_for_origin("native");
            tx.execute(
                "INSERT INTO sessions
                     (id, created_ms, updated_ms, title, preview, messages, origin, workspace)
                 VALUES (?1, ?2, ?2, NULL, NULL, 0, 'native', ?3)
                 ON CONFLICT(id) DO NOTHING",
                params![id, now, workspace],
            )?;
            let seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), -1) + 1 FROM messages WHERE session_id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO messages (session_id, seq, at_ms, role, body)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, seq, now, role, body],
            )?;
            tx.execute(
                "UPDATE sessions
                    SET updated_ms = ?2,
                        messages   = messages + 1,
                        preview    = COALESCE(preview, ?3)
                  WHERE id = ?1",
                params![id, now, preview],
            )?;
            if db.fts {
                tx.execute(
                    "INSERT INTO messages_fts (session_id, seq, content) VALUES (?1, ?2, ?3)",
                    params![id, seq, searchable(message)],
                )?;
            }
            tx.commit()?;
            Ok(seq)
        })?;
        // `#2602`: a reply that handed a file over on a `MEDIA:` line is served to the card that
        // drew it, wherever the lane wrote the file. Every surface's reply reaches the store here,
        // so this is the one place the delivery can be recorded for all of them; a side file that
        // cannot be written does not fail a turn that was stored.
        if message.role == Role::Assistant {
            if let Some(text) = message.content.as_deref() {
                let _ = crate::deliver::record_delivered(&self.dir, text);
            }
        }
        Ok(seq)
    }

    /// Create the session row for a subagent, marked with where it came from, before it has a
    /// message. The origin is what `sessions list` shows and what `--continue` skips; the
    /// transcript of the parent never mentions the child. A row that already exists is left
    /// as it is.
    pub fn begin_subagent(&self, id: &str, parent: &str, route: &str) -> Result<()> {
        validate_id(parent)?;
        self.begin_row(id, &format!("{SUBAGENT_ORIGIN}{parent}:{route}"))
    }

    /// `#3004`: open the row a cron job continues across its ticks, on the job's own lane.
    ///
    /// `bot:cron:<job>` is the origin, so the session is neither `native` (the person's) nor
    /// another bot's — and the archive's existing `bot:` rule keeps it out of `sessions search`
    /// and the recall ranking without a new one. `begin_row` is `ON CONFLICT DO NOTHING`, so a
    /// second tick against a row that already exists leaves it alone.
    pub fn begin_job_session(&self, id: &str, origin: &str) -> Result<()> {
        self.begin_row(id, origin)
    }

    /// Create the row for one flare of a run (`#171`), before it has a message.    ///
    /// A flare is a child like a subagent's, and the run id is not a session id — it names the
    /// ledger row, not a conversation — so it is only checked for shape here.
    pub fn begin_flare(&self, id: &str, run: &str, n: usize) -> Result<()> {
        if run.is_empty() || run.contains(':') {
            return Err(Error::Config(format!(
                "a flare run id is one word without a colon, not {run:?}"
            )));
        }
        self.begin_row(id, &format!("{FLARE_ORIGIN}{run}:{n}"))
    }

    /// Open the run's ledger row (`#171`), before the first child starts.
    pub fn begin_flare_run(
        &self,
        id: &str,
        task: &str,
        routes: &[String],
        jobs: usize,
        parent: &str,
    ) -> Result<()> {
        let task: String = task.chars().take(500).collect();
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO flare_runs (id, task, state, routes, jobs, parent, started_ms)
                 VALUES (?1, ?2, 'running', ?3, ?4, ?5, ?6)",
                params![
                    id,
                    task,
                    routes.join(","),
                    jobs as i64,
                    parent,
                    now_ms() as i64
                ],
            )?;
            Ok(())
        })
    }

    /// A child has its session and is about to call the model.
    pub fn flare_job_running(&self, run: &str, n: usize, route: &str, session: &str) -> Result<()> {
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO flare_jobs (run_id, n, route, session_id, state)
                 VALUES (?1, ?2, ?3, ?4, 'running')
                 ON CONFLICT(run_id, n) DO UPDATE SET
                   route = excluded.route, session_id = excluded.session_id,
                   state = 'running'",
                params![run, n as i64, route, session],
            )?;
            Ok(())
        })
    }

    /// How that child ended, and what it cost. `state` is one word: done, failed or dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn flare_job_done(&self, done: &FlareJobRow) -> Result<()> {
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO flare_jobs (run_id, n, route, session_id, state, prompt_tokens,
                                         completion_tokens, iterations, why)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(run_id, n) DO UPDATE SET
                   route = excluded.route, session_id = excluded.session_id,
                   state = excluded.state, prompt_tokens = excluded.prompt_tokens,
                   completion_tokens = excluded.completion_tokens,
                   iterations = excluded.iterations, why = excluded.why",
                params![
                    done.run_id,
                    done.n as i64,
                    done.route,
                    done.session_id,
                    done.state,
                    done.prompt_tokens.map(|v| v as i64),
                    done.completion_tokens.map(|v| v as i64),
                    done.iterations as i64,
                    done.why,
                ],
            )?;
            Ok(())
        })
    }

    /// Close the run: its state and what all its children cost together.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_flare_run(
        &self,
        id: &str,
        state: &str,
        prompt: Option<u64>,
        completion: Option<u64>,
        iterations: usize,
    ) -> Result<()> {
        self.with_db(|db| {
            db.conn.execute(
                "UPDATE flare_runs SET state = ?2, finished_ms = ?3, prompt_tokens = ?4,
                        completion_tokens = ?5, iterations = ?6
                  WHERE id = ?1",
                params![
                    id,
                    state,
                    now_ms() as i64,
                    prompt.map(|v| v as i64),
                    completion.map(|v| v as i64),
                    iterations as i64
                ],
            )?;
            Ok(())
        })
    }

    /// Ask a run to stop, from any process. The run checks between children, so a queued flare
    /// is dropped before it starts rather than after it has paid for its first turn.
    ///
    /// `#1216`: the flag is a request, and a run that has already ended cannot be asked for
    /// anything. The update is restricted to a running row — the old one flagged `done`, `failed`
    /// and `cancelled` rows too, so every front said "cancel requested" about a run that was over —
    /// and the settled case is its own answer, so a front can say "already finished" rather than
    /// "no such run".
    pub fn cancel_flare_run(&self, id: &str) -> Result<CancelRun> {
        self.with_db(|db| {
            let n = db.conn.execute(
                "UPDATE flare_runs SET cancel_requested = 1 WHERE id = ?1 AND state = 'running'",
                params![id],
            )?;
            if n > 0 {
                return Ok(CancelRun::Requested);
            }
            let mut stmt = db
                .conn
                .prepare("SELECT state FROM flare_runs WHERE id = ?1")?;
            let mut rows = stmt.query(params![id])?;
            Ok(match rows.next()? {
                Some(_) => CancelRun::Settled,
                None => CancelRun::Unknown,
            })
        })
    }

    /// Whether anyone has asked this run to stop.
    pub fn flare_cancel_requested(&self, id: &str) -> Result<bool> {
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare("SELECT cancel_requested FROM flare_runs WHERE id = ?1")?;
            let mut rows = stmt.query(params![id])?;
            match rows.next()? {
                Some(r) => Ok(r.get::<_, i64>(0)? != 0),
                None => Ok(false),
            }
        })
    }

    /// The runs, newest first — what `flares list` and the dashboard read.
    pub fn flare_runs(&self, limit: usize) -> Result<Vec<FlareRunRow>> {
        let limit = limit.clamp(1, 200) as i64;
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT id, task, state, routes, jobs, parent, started_ms, finished_ms,
                        prompt_tokens, completion_tokens, iterations
                   FROM flare_runs ORDER BY started_ms DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], run_row)?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// The runs this screen can see: its own, and anything still going (`#1183`).
    ///
    /// `flare_runs` carries no `session_id`; the session that fired a run is the `parent` the
    /// writer records (`begin_flare_run`), which is why this is a read and not a schema change.
    /// The second half of the predicate is the argument `#1166` made: a run started in another
    /// process (the dashboard, a shell) belongs on screen *while it is going*, and has nothing to
    /// say about itself once it has finished. `None` — a session that does not exist yet — sees
    /// only what is running now, which is what makes a new screen clean.
    pub fn flare_runs_for(&self, session: Option<&str>, limit: usize) -> Result<Vec<FlareRunRow>> {
        let limit = limit.clamp(1, 200) as i64;
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT id, task, state, routes, jobs, parent, started_ms, finished_ms,
                        prompt_tokens, completion_tokens, iterations
                   FROM flare_runs
                  WHERE state = 'running' OR parent = ?1
                  ORDER BY started_ms DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![session.unwrap_or(""), limit], run_row)?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// One run and its children, in the lead's order.
    pub fn flare_run(&self, id: &str) -> Result<Option<(FlareRunRow, Vec<FlareJobRow>)>> {
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT id, task, state, routes, jobs, parent, started_ms, finished_ms,
                        prompt_tokens, completion_tokens, iterations
                   FROM flare_runs WHERE id = ?1",
            )?;
            let mut rows = stmt.query(params![id])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            let run = run_row(row)?;
            let mut stmt = db.conn.prepare(
                "SELECT n, route, session_id, state, prompt_tokens, completion_tokens,
                        iterations, why
                   FROM flare_jobs WHERE run_id = ?1 ORDER BY n",
            )?;
            let jobs = stmt
                .query_map(params![id], |r| {
                    Ok(FlareJobRow {
                        run_id: id.to_string(),
                        n: r.get::<_, i64>(0)? as usize,
                        route: r.get(1)?,
                        session_id: r.get(2)?,
                        state: r.get(3)?,
                        prompt_tokens: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                        completion_tokens: r.get::<_, Option<i64>>(5)?.map(|v| v as u64),
                        iterations: r.get::<_, Option<i64>>(6)?.unwrap_or(0).max(0) as usize,
                        why: r.get(7)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(Some((run, jobs)))
        })
    }

    /// `#723`: record one child a run has finished delegating.
    ///
    /// Written where the run's in-memory ledger is written, so the two cannot disagree, and
    /// keyed by the parent's session id so a reopened session lists the children it started
    /// yesterday. A child that is still in flight has a session row (`begin_subagent` makes it
    /// before anything runs) but no row here: this is the record of how it *ended*.
    pub fn record_child(
        &self,
        parent: &str,
        child: &crate::tools_delegate::ChildRun,
    ) -> Result<()> {
        validate_id(parent)?;
        validate_id(&child.session_id)?;
        self.with_db(|db| {
            let n: i64 = db.conn.query_row(
                "SELECT COUNT(*) FROM child_runs WHERE parent = ?1",
                params![parent],
                |r| r.get(0),
            )?;
            db.conn.execute(
                "INSERT INTO child_runs
                     (parent, n, route, session_id, prompt_tokens, completion_tokens,
                      iterations, failed, partial, at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(parent, session_id) DO UPDATE SET
                     route = excluded.route,
                     prompt_tokens = excluded.prompt_tokens,
                     completion_tokens = excluded.completion_tokens,
                     iterations = excluded.iterations,
                     failed = excluded.failed,
                     partial = excluded.partial",
                params![
                    parent,
                    n + 1,
                    child.route,
                    child.session_id,
                    child.prompt_tokens.map(|v| v as i64),
                    child.completion_tokens.map(|v| v as i64),
                    child.iterations as i64,
                    i64::from(child.failed),
                    i64::from(child.partial),
                    now_ms() as i64,
                ],
            )?;
            Ok(())
        })
    }

    /// The children one session delegated, oldest first — the rows the panel's delegate section
    /// and the dashboard's children route both draw. A session that delegated nothing answers an
    /// empty list rather than an error: most sessions do.
    pub fn children(&self, parent: &str) -> Result<Vec<crate::tools_delegate::ChildRun>> {
        validate_id(parent)?;
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT route, session_id, prompt_tokens, completion_tokens, iterations, failed,
                        partial
                   FROM child_runs WHERE parent = ?1 ORDER BY n",
            )?;
            let rows = stmt.query_map(params![parent], |r| {
                Ok(crate::tools_delegate::ChildRun {
                    route: r.get(0)?,
                    session_id: r.get(1)?,
                    prompt_tokens: r.get::<_, Option<i64>>(2)?.map(|v| v as u64),
                    completion_tokens: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                    iterations: r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as usize,
                    failed: r.get::<_, i64>(5)? != 0,
                    partial: r.get::<_, i64>(6)? != 0,
                })
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// The flares a run started, in the order the lead asked for them.
    ///
    /// A run that was cancelled part-way has fewer rows than jobs, and that is the honest answer:
    /// a flare that never started has no transcript to open.
    pub fn flares_of(&self, run: &str) -> Result<Vec<SessionInfo>> {
        let prefix = format!("{FLARE_ORIGIN}{run}:");
        let mut out: Vec<SessionInfo> = self
            .list_rows(true, true)?
            .into_iter()
            .filter(|s| s.origin.starts_with(&prefix))
            .collect();
        out.sort_by_key(|s| s.flare().map_or(0, |f| f.n));
        Ok(out)
    }

    /// The origin `POST /v1/chat/completions` writes: a headless call is a run, not a
    /// conversation, and it must not look like one in a listing or in `--continue`.
    pub const API_ORIGIN: &str = "api";

    /// Create the row for an API call, tagged, before it has a message.
    ///
    /// It has to happen *before* the run: `append` creates an untagged row when none exists, and a
    /// row that arrives as `native` can never be told apart from one a person typed. A row that
    /// already exists is left as it is.
    pub fn begin_api(&self, id: &str) -> Result<()> {
        self.begin_row(id, Self::API_ORIGIN)
    }

    /// Where a session came from, or `None` when there is no such row (`#509`).
    ///
    /// Provenance, not routing (`#1494`): the *front* decides who answers a turn — the dashboard
    /// asks the dashboard's agent, a Telegram lane asks the bot it belongs to — so opening a
    /// `bot:<name>` row by id does not make the caller that bot, and a row whose bot has been
    /// removed from `[bots]` is still a readable conversation. What reads this is a listing
    /// drawing a badge beside a name, and the policies that tell a bot's transcript from a
    /// person's. One row rather than a listing — the dashboard answers a request per keystroke
    /// elsewhere and a full list here would be a scan to learn one string.
    pub fn origin(&self, id: &str) -> Result<Option<String>> {
        validate_id(id)?;
        self.with_db(|db| {
            let found = db
                .conn
                .query_row(
                    "SELECT origin FROM sessions WHERE id = ?1",
                    params![id],
                    |r| r.get::<_, String>(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })?;
            Ok(found)
        })
    }

    /// Create the row for a bot's conversation, marked `bot:<name>`, before it has a message
    /// (`#509`).
    ///
    /// The row has to exist first for the same reason an API call's does: `append` creates an
    /// untagged row when none exists, and a bot's conversation that arrived as `native` would sit
    /// in the human's list for the rest of its life.
    pub fn begin_bot(&self, id: &str, name: &str) -> Result<()> {
        self.begin_row(id, &format!("{BOT_ORIGIN}{name}"))
    }

    /// The conversation this bot has right now, if it has one — `bot_session` without the create.
    ///
    /// `#1494`: the dashboard used to *open* a bot by minting its conversation, and the tab left an
    /// empty row behind on every click. Since the front decides who answers, a conversation minted
    /// in the dashboard is one nobody talks in: it starts on the bot's own lane, at its first
    /// message. So the read is a read.
    pub fn bot_conversation(&self, name: &str) -> Result<Option<String>> {
        let origin = format!("{BOT_ORIGIN}{name}");
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT id FROM sessions WHERE origin = ?1 AND archived = 0
                  ORDER BY updated_ms DESC, rowid DESC LIMIT 1",
            )?;
            let mut rows = stmt.query(params![origin])?;
            match rows.next()? {
                Some(row) => {
                    let id: String = row.get(0)?;
                    Ok(Some(id))
                }
                None => Ok(None),
            }
        })
    }

    /// The bot's live conversation, creating one when it has none (`#509`).
    ///
    /// One conversation is what "an identity" means: the Bots tab's open button and every later
    /// send land in the same transcript until it is cleared. A cleared one is archived, not
    /// deleted, so the next open starts a new row beside it and the count the tab shows still says
    /// it happened.
    pub fn bot_session(&self, name: &str) -> Result<String> {
        let origin = format!("{BOT_ORIGIN}{name}");
        let candidate = self.new_id();
        // One row, not the whole list (`#774`): this runs for every bot message and every dashboard
        // open, under the store's mutex, and building a `SessionInfo` — cost blob and all — for
        // every session ever created made the work grow with the archive rather than with the row.
        //
        // `#871`: the read and the create were two `with_db` calls, so two messages for one bot
        // arriving together both answered "none" and each opened a live conversation under its own
        // id — the history split, and every later call took whichever row was newer. One immediate
        // transaction means the second caller sees what the first wrote.
        self.with_db(|db| {
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let found: Option<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM sessions WHERE origin = ?1 AND archived = 0
                      ORDER BY updated_ms DESC, rowid DESC LIMIT 1",
                )?;
                let mut rows = stmt.query(params![origin])?;
                match rows.next()? {
                    Some(row) => Some(row.get::<_, String>(0)?),
                    None => None,
                }
            };
            if let Some(id) = found {
                return Ok(id);
            }
            let workspace = self.workspace_for_origin(&origin);
            tx.execute(
                "INSERT INTO sessions
                     (id, created_ms, updated_ms, title, preview, messages, origin, workspace)
                 VALUES (?1, ?2, ?2, NULL, NULL, 0, ?3, ?4)
                 ON CONFLICT(id) DO NOTHING",
                params![candidate, now_ms() as i64, origin, workspace],
            )?;
            tx.commit()?;
            Ok(candidate.clone())
        })
    }

    /// Whether `id` is this bot's own conversation (`origin = bot:<name>`, `#1494`): what its lane
    /// may file. A person's `native` row, a child, a flare or another bot's conversation is
    /// pointed at, never owned — `/new` drops the pointer and leaves those exactly as they are.
    ///
    /// `#2469`: a store failure — an open that failed, `SQLITE_BUSY` past `busy_timeout` — used to
    /// be swallowed into `false`, which read as "not mine to file" and made `/new` drop the lane
    /// pointer and its grants instead of failing. The error propagates, as [`try_exists`] does.
    ///
    /// [`try_exists`]: Self::try_exists
    pub fn owns_bot_row(&self, bot: &str, id: &str) -> Result<bool> {
        Ok(self
            .origin(id)?
            .is_some_and(|origin| origin == format!("{BOT_ORIGIN}{bot}")))
    }

    /// Where this conversation is pointed (`#1494`): `(bot, chat) → session id`, or `None` for
    /// "the bot's own conversation", which is what every install had before this existed.
    pub fn lane_pointer(&self, bot: &str, chat: i64) -> Result<Option<String>> {
        self.with_db(|db| {
            let id: Option<String> = db
                .conn
                .query_row(
                    "SELECT session FROM lane_pointers WHERE bot = ?1 AND chat = ?2",
                    params![bot, chat],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(id)
        })
    }

    /// Point this conversation at `id`. The row has to exist: a pointer is a claim about a
    /// transcript, and a pointer to nothing is how a turn ends up filed under an id nobody has
    /// (`#1495` is the same mistake on the other front).
    pub fn point_lane(&self, bot: &str, chat: i64, id: &str) -> Result<()> {
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO lane_pointers (bot, chat, session, at_ms) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(bot, chat) DO UPDATE SET session = ?3, at_ms = ?4",
                params![bot, chat, id, now_ms() as i64],
            )?;
            Ok(())
        })
    }

    /// Drop the pointer and touch nothing else: `/new` on a conversation pointed at a transcript
    /// this lane does not own (`#1494`). Filing someone else's conversation is the one line in
    /// this change that can lose work, so the pointer goes and the row stays.
    pub fn drop_lane_pointer(&self, bot: &str, chat: i64) -> Result<()> {
        self.with_db(|db| {
            db.conn.execute(
                "DELETE FROM lane_pointers WHERE bot = ?1 AND chat = ?2",
                params![bot, chat],
            )?;
            Ok(())
        })
    }

    /// The session this conversation's next turn belongs to (`#1494`, `#1672`): the pointer when it
    /// names a row that is still there and still live, otherwise a row this chat owns — one the bot
    /// already has and no chat is on yet, or a fresh one — and the pointer is written before this
    /// returns.
    ///
    /// A pointer at a filed or deleted row is not followed. Filing something is not a way to keep
    /// talking to it, and following a dead id would append a turn to a row nobody can see.
    ///
    /// `#1672`: the pointer is what makes a conversation this chat's. Falling through to
    /// `bot_session` gave every chat of one bot the same transcript while each chat kept its own
    /// `(bot, chat)` grants, so a DM and a group read each other's history and `/new` in one filed
    /// the row the other was talking in. The first chat to speak adopts the bot's own conversation,
    /// so an install with one chat keeps the transcript it is already reading; a row some chat
    /// points at is never adopted by another.
    ///
    /// One `IMMEDIATE` transaction, for the reason `#871` gives on `bot_session`: two messages
    /// arriving together must not read "nothing pointed" and mint two rows.
    pub fn lane_session(&self, bot: &str, chat: i64) -> Result<String> {
        let origin = format!("{BOT_ORIGIN}{bot}");
        let candidate = self.new_id();
        self.with_db(|db| {
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let pointed: Option<String> = tx
                .query_row(
                    "SELECT s.id FROM lane_pointers p JOIN sessions s ON s.id = p.session
                     WHERE p.bot = ?1 AND p.chat = ?2 AND s.archived = 0",
                    params![bot, chat],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = pointed {
                return Ok(id);
            }
            // No live pointer: adopt a row of this bot's that no chat is on, which is the bot's own
            // conversation as it was before a lane could hold a pointer. Newest first, because a
            // store that has several unpointed rows has them from cleared conversations, and the
            // newest is the one the person was reading.
            let adopted: Option<String> = tx
                .query_row(
                    "SELECT s.id FROM sessions s
                     WHERE s.origin = ?1 AND s.archived = 0
                       AND NOT EXISTS (SELECT 1 FROM lane_pointers p WHERE p.session = s.id)
                     ORDER BY s.updated_ms DESC, s.rowid DESC LIMIT 1",
                    params![origin],
                    |r| r.get(0),
                )
                .optional()?;
            let id = match adopted {
                Some(id) => id,
                None => {
                    tx.execute(
                        "INSERT INTO sessions
                             (id, created_ms, updated_ms, title, preview, messages, origin, workspace)
                         VALUES (?1, ?2, ?2, NULL, NULL, 0, ?3, ?4)
                         ON CONFLICT(id) DO NOTHING",
                        params![
                            candidate,
                            now_ms() as i64,
                            origin,
                            self.workspace_for_origin(&origin)
                        ],
                    )?;
                    candidate.clone()
                }
            };
            tx.execute(
                "INSERT INTO lane_pointers (bot, chat, session, at_ms) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(bot, chat) DO UPDATE SET session = ?3, at_ms = ?4",
                params![bot, chat, id, now_ms() as i64],
            )?;
            tx.commit()?;
            Ok(id)
        })
    }

    /// Every conversation `name` has that is still open, newest first: what clearing a bot
    /// archives (`#509`).
    pub fn bot_sessions(&self, name: &str) -> Result<Vec<String>> {
        let origin = format!("{BOT_ORIGIN}{name}");
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT id FROM sessions WHERE origin = ?1 AND archived = 0
                  ORDER BY updated_ms DESC, rowid DESC",
            )?;
            let ids = stmt
                .query_map(params![origin], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| Error::Session(format!("could not read the bot's sessions: {e}")))?;
            Ok(ids)
        })
    }

    /// Create a session row carrying `origin`, before it has a message.
    fn begin_row(&self, id: &str, origin: &str) -> Result<()> {
        validate_id(id)?;
        let now = now_ms() as i64;
        let workspace = self.workspace_for_origin(origin);
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO sessions
                     (id, created_ms, updated_ms, title, preview, messages, origin, workspace)
                 VALUES (?1, ?2, ?2, NULL, NULL, 0, ?3, ?4)
                 ON CONFLICT(id) DO NOTHING",
                params![id, now, origin, workspace],
            )?;
            Ok(())
        })
    }

    /// Delete the API's own sessions older than `cutoff_ms` (unix milliseconds): the ones
    /// `/v1/chat/completions` leaves behind, and nothing else. Returns how many went.
    ///
    /// A script polling the API writes a session per call; without this they accumulate until the
    /// listing and the search degrade. Pinned sessions stay — a person who pinned one meant it —
    /// and so does every session a person started.
    pub fn prune_api_sessions(&self, cutoff_ms: u64) -> Result<usize> {
        let stale: Vec<String> = self
            .list()?
            .into_iter()
            .filter(|s| s.origin == Self::API_ORIGIN && !s.pinned && s.updated_ms < cutoff_ms)
            .map(|s| s.id)
            .collect();
        let mut pruned = 0usize;
        for id in stale {
            match self.delete(&id) {
                Ok(()) => pruned += 1,
                // Gone between the listing and the delete: a sweeper is not a place to care.
                Err(Error::Session(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(pruned)
    }

    /// Load all records in order. A row whose stored body cannot be parsed is an error
    /// naming the session and the record, because silently dropping a message would make
    /// the transcript lie.
    pub fn load_records(&self, id: &str) -> Result<Vec<Record>> {
        self.records(id, None)
    }

    /// The records from row `from` on — what [`load_records`](Self::load_records) answers with, minus
    /// the rows a reader already has (`#1595`).
    ///
    /// The bound is the store's own row number, and it is taken from SQL rather than by loading the
    /// transcript and slicing it: a pane that redraws a session somebody else is running wants the
    /// two rows a tick added, not the megabytes a long session already has. `from` is included, so
    /// the first row a session ever had — row zero — can be asked for like any other, and a reader
    /// that has drawn row N asks next for `N + 1`.
    pub fn load_records_since(&self, id: &str, from: u64) -> Result<Vec<Record>> {
        self.records(id, Some(from))
    }

    /// The last `limit` records of a transcript, oldest first — a page from the end (`#2525`).
    /// `before` bounds the page to rows older than that store row number, so the page above the
    /// window a reader has drawn can be asked for without reading the rows below it.
    ///
    /// The order is ascending like every other reader here (`load`, `load_records`,
    /// `load_records_since`), so the page is drawn oldest first in the window it belongs to. The
    /// query reads the newest rows with `ORDER BY seq DESC LIMIT ?`, then reverses them: SQLite
    /// walks the `(session_id, seq)` index once, bounded by the limit, instead of reading the
    /// whole transcript and slicing the tail in Rust.
    pub fn load_records_page(
        &self,
        id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Record>> {
        validate_id(id)?;
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        let before = before.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT seq, at_ms, body FROM messages \
                 WHERE session_id = ?1 AND (?2 IS NULL OR seq < ?2) \
                 ORDER BY seq DESC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![id, before, limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (seq, at, body) = row?;
                out.push(Self::decode_record(id, seq, at, body)?);
            }
            out.reverse();
            Ok(out)
        })
    }

    /// Whether a row older than `before` exists — what tells a paged pane there is another page
    /// above the window it just drew (`#2525`). One indexed `EXISTS`, no transcript read.
    pub fn has_records_before(&self, id: &str, before: u64) -> Result<bool> {
        validate_id(id)?;
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        let before = i64::try_from(before).unwrap_or(i64::MAX);
        self.with_db(|db| {
            let found: i64 = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1 AND seq < ?2)",
                params![id, before],
                |r| r.get(0),
            )?;
            Ok(found != 0)
        })
    }

    /// One stored row as a record. The row number travels with the message: a compiled handoff
    /// cites `[#N]`, and a ref that cannot be resolved to a row is a dead end dressed up as a
    /// citation.
    fn decode_record(id: &str, seq: i64, at: i64, body: String) -> Result<Record> {
        let mut message: Message =
            serde_json::from_str(&body).map_err(|e| Error::Session(format!("{id}:{seq}: {e}")))?;
        message.seq = Some(seq.max(0) as u64);
        Ok(Record {
            ts: at.max(0) as u64,
            message,
        })
    }

    fn records(&self, id: &str, from: Option<u64>) -> Result<Vec<Record>> {
        validate_id(id)?;
        // An unknown id is an error rather than an empty transcript: "there is nothing
        // here" and "this session does not exist" are different answers, and the second
        // one is what a mistyped id deserves. `#2267`: a store that will not open is not
        // that second answer, so the probe hands its failure back instead of swallowing it.
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        let from = from.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT seq, at_ms, body FROM messages \
                 WHERE session_id = ?1 AND (?2 IS NULL OR seq >= ?2) ORDER BY seq",
            )?;
            let rows = stmt.query_map(params![id, from], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (seq, at, body) = row?;
                out.push(Self::decode_record(id, seq, at, body)?);
            }
            Ok(out)
        })
    }

    #[allow(clippy::unnecessary_wraps)] // kept symmetric with load_records' Result
    pub fn load(&self, id: &str) -> Result<Vec<Message>> {
        Ok(self
            .load_records(id)?
            .into_iter()
            .map(|r| r.message)
            .collect())
    }

    /// The name set with `rename`, if any.
    pub fn title(&self, id: &str) -> Result<Option<String>> {
        validate_id(id)?;
        self.with_db(|db| {
            let title: Option<Option<String>> = db
                .conn
                .query_row(
                    "SELECT title FROM sessions WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(title.flatten())
        })
    }

    /// Give an existing session a title (trimmed; 1-200 characters, no control
    /// characters). The transcript is left untouched.
    ///
    /// A human's title outranks anything the machine writes, so this is the one path that sets
    /// [`TitleSource::User`] — and a later [`set_title`](Self::set_title) from the naming pass
    /// cannot take it back.
    pub fn rename(&self, id: &str, title: &str) -> Result<()> {
        validate_id(id)?;
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::Session("title is empty".into()));
        }
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(Error::Session(format!(
                "title is longer than {MAX_TITLE_CHARS} characters"
            )));
        }
        if title.chars().any(char::is_control) {
            return Err(Error::Session("title contains control characters".into()));
        }
        if !self.set_title(id, title, TitleSource::User)? {
            // `#563`: "the row is there but the write did not land" is not "there is no such
            // session" — blaming the id sends the reader looking for a session that is open in
            // front of them.
            return Err(Error::Session(if self.try_exists(id)? {
                format!("session {id:?} did not accept the rename")
            } else {
                format!("no such session {id:?}")
            }));
        }
        Ok(())
    }

    /// Write a title written by the machine, unless a better-sourced one is already there.
    ///
    /// `derived < llm < user`, enforced here rather than by whoever calls: the naming pass runs in
    /// a task of its own, so a rename landing between the read and the write is normal, and the
    /// database is the only place where "the user's name wins" can be a fact instead of a hope.
    /// Returns whether the row changed.
    pub fn set_title(&self, id: &str, title: &str, source: TitleSource) -> Result<bool> {
        validate_id(id)?;
        self.with_db(|db| {
            let n = db.conn.execute(
                // `derived < llm < user`, spelled out rather than looked up: a CASE here is one
                // statement with the rule inside it, where a helper function would be a second
                // place for the ranking to live.
                "UPDATE sessions SET title = ?2, title_source = ?3, title_note = NULL
                  WHERE id = ?1
                    AND ((CASE title_source WHEN 'user' THEN 3 WHEN 'llm' THEN 2
                                            WHEN 'derived' THEN 1 ELSE 0 END)
                         < (CASE ?3 WHEN 'user' THEN 3 WHEN 'llm' THEN 2
                                    WHEN 'derived' THEN 1 ELSE 0 END)
                         -- `#563`: a person's rename always wins, including over an earlier
                         -- person's title. Without this a session named once could never be
                         -- renamed again, and `rename` blamed the id for it.
                         OR ?3 = 'user')",
                params![id, title, source.as_str()],
            )?;
            Ok(n > 0)
        })
    }

    /// [`set_title`](Self::set_title) for a session found by id, only if nothing names it yet.
    ///
    /// This is stage one: it runs on the turn's own path, costs nothing, and cannot fail. A title
    /// that already exists is left alone whatever wrote it, so an imported or renamed session is
    /// never relabelled by the machine.
    pub fn title_if_unnamed(&self, id: &str, name: &str) -> Result<bool> {
        validate_id(id)?;
        let name = name.trim();
        if name.is_empty() || name.chars().any(char::is_control) {
            return Ok(false);
        }
        self.with_db(|db| {
            let n = db.conn.execute(
                "UPDATE sessions SET title = ?2, title_source = 'derived'
                  WHERE id = ?1 AND title IS NULL",
                params![id, name],
            )?;
            Ok(n > 0)
        })
    }

    /// Take the one naming attempt this session is allowed, or `None` when it has had it.
    ///
    /// The claim is a single `UPDATE`, so two processes racing on the same fresh session cannot
    /// both decide to spend a call — one gets the row, the other gets nothing.
    ///
    /// Two kinds of session are never claimed. A child of `delegate` has a name nobody reads
    /// outside the parent's list, and an `api` session is a headless call: naming one would put a
    /// second request on every programmatic turn, which is exactly the cost the cheap route exists
    /// to avoid. Both still get the derived name, which is free.
    ///
    /// Returns whether this caller owns the one call.
    pub fn claim_title_upgrade(&self, id: &str) -> Result<bool> {
        validate_id(id)?;
        self.with_db(|db| {
            let n = db.conn.execute(
                "UPDATE sessions SET title_note = 'trying'
                  WHERE id = ?1 AND title_source = 'derived' AND title_note IS NULL
                    AND origin NOT LIKE 'subagent:%' AND origin NOT LIKE 'bot:%'
                    AND origin NOT LIKE 'flare:%' AND origin <> 'api'",
                params![id],
            )?;
            Ok(n > 0)
        })
    }

    /// Record why the naming attempt did not land. The derived title stays, and the note is what
    /// stops a second call: the failure is remembered rather than retried on every resume.
    pub fn title_attempt_failed(&self, id: &str, why: &str) -> Result<()> {
        validate_id(id)?;
        let why: String = why.chars().take(300).collect();
        self.with_db(|db| {
            db.conn.execute(
                "UPDATE sessions SET title_note = ?2 WHERE id = ?1",
                params![id, why],
            )?;
            Ok(())
        })
    }

    /// Give up the claim without recording a failure: nothing was tried, so the session is still
    /// eligible if a later run is configured to name it.
    pub fn release_title_claim(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            db.conn.execute(
                "UPDATE sessions SET title_note = NULL WHERE id = ?1 AND title_note = 'trying'",
                params![id],
            )?;
            Ok(())
        })
    }

    /// Record what a turn cost, as one JSON snapshot beside the session (#344).
    ///
    /// `updated_ms` is deliberately untouched: this is bookkeeping about a turn, not activity in
    /// the session, and a write that reordered the list would make a session nobody is talking to
    /// jump to the top of `Today`.
    ///
    /// A write against a session that no longer exists is not an error. The turn had already
    /// happened; the record goes with the transcript it describes, and a run whose session was
    /// deleted mid-flight must not fail over its own bookkeeping.
    pub fn set_last_cost(&self, id: &str, cost: &TurnCost) -> Result<()> {
        validate_id(id)?;
        let body = serde_json::to_string(cost)
            .map_err(|e| Error::Session(format!("a turn's cost did not encode: {e}")))?;
        self.with_db(|db| {
            db.conn.execute(
                "UPDATE sessions SET last_cost = ?2 WHERE id = ?1",
                params![id, body],
            )?;
            Ok(())
        })
    }

    /// How this session's newest turn ended (`#2701`), or `None` when no verdict was recorded.
    ///
    /// `None` is not a failure: a session that has never settled a turn, and every row written
    /// before this column existed, read as absent — which every surface draws as no marker rather
    /// than as a problem.
    pub fn last_verdict(&self, id: &str) -> Result<Option<crate::verdict::TurnVerdict>> {
        validate_id(id)?;
        self.with_db(|db| {
            let raw: Option<String> = db
                .conn
                .query_row(
                    "SELECT last_verdict FROM sessions WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })?;
            Ok(raw.and_then(|b| serde_json::from_str(&b).ok()))
        })
    }

    /// Store the verdict for the turn that just settled (`#2701`).
    ///
    /// Best effort at the call site, never fatal: a store that cannot take this must not fail a
    /// turn that already happened — the same rule `set_last_cost` and `record_turn_route` follow.
    pub fn set_last_verdict(&self, id: &str, verdict: &crate::verdict::TurnVerdict) -> Result<()> {
        validate_id(id)?;
        let body = serde_json::to_string(verdict)
            .map_err(|e| Error::Session(format!("a turn's verdict did not encode: {e}")))?;
        self.with_db(|db| {
            // `#2803`, `#3155`: a verdict is a settled fact with a time on it, so a later write
            // cannot walk it backwards — run the check and update inside an IMMEDIATE transaction
            // so concurrent processes cannot race and overwrite a newer settled verdict.
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let stored: Option<Option<String>> = tx
                .query_row(
                    "SELECT last_verdict FROM sessions WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(stored) = stored else {
                return Err(Error::Session(format!("no such session {id:?}")));
            };
            let newest = stored
                .as_deref()
                .and_then(|raw| serde_json::from_str::<crate::verdict::TurnVerdict>(raw).ok())
                .map(|v| v.at_ms)
                .unwrap_or(0);
            if newest >= verdict.at_ms {
                return Ok(());
            }
            tx.execute(
                "UPDATE sessions SET last_verdict = ?2 WHERE id = ?1",
                params![id, body],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Every notice, newest first — and an unread one above a read one of the same weight.
    ///
    /// No filter, on purpose: a finished job is as much a thing to tell you about as a failed one,
    /// and a feed that hid the ordinary case would be one whose badge could never reach zero.
    /// Severity colours the row; it never removes it.
    ///
    /// A row whose `severity` or `source` this build does not know still reads as *something*
    /// rather than being dropped: `severity` falls back to [`Severity::Info`], which colours it
    /// quiet without hiding the fact that it happened.
    pub fn notices(&self) -> Result<Vec<crate::notice::Notice>> {
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT id, severity, source, title, body, link, at_ms, ack_ms, count
                   FROM notices ORDER BY at_ms DESC",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let id: String = r.get(0)?;
                    let severity: String = r.get(1)?;
                    let source: String = r.get(2)?;
                    let title: String = r.get(3)?;
                    let body: String = r.get(4)?;
                    let link: Option<String> = r.get(5)?;
                    let at_ms: i64 = r.get(6)?;
                    let ack_ms: Option<i64> = r.get(7)?;
                    let count: i64 = r.get(8)?;
                    Ok(crate::notice::Notice {
                        id,
                        severity: match severity.as_str() {
                            "bad" => crate::notice::Severity::Bad,
                            "warn" => crate::notice::Severity::Warn,
                            _ => crate::notice::Severity::Info,
                        },
                        source,
                        title,
                        body,
                        link: link.and_then(|l| serde_json::from_str(&l).ok()),
                        at_ms: at_ms.max(0) as u64,
                        ack_ms: ack_ms.map(|v| v.max(0) as u64),
                        count: count.max(1) as u32,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut notices = rows;
            crate::notice::order(&mut notices);
            Ok(notices)
        })
    }

    /// Raise one or more notices, deduplicated by id.
    ///
    /// This is the only writer. A fact that has already been reported with the same id is *not*
    /// inserted again: the existing row's count goes up and its timestamp moves forward, which is
    /// what makes one row say "this failed twelve times" instead of twelve rows saying it once
    /// each. `crate::notice::merge` holds that rule, so the store and the tests agree on it.
    ///
    /// Best effort at the call site, never fatal — the same rule the verdict write follows: a
    /// notice that could not be stored must not fail the turn or the cron run that produced it.
    pub fn raise_notices(&self, fresh: Vec<crate::notice::Notice>) -> Result<()> {
        if fresh.is_empty() {
            return Ok(());
        }
        self.with_db(|db| {
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for notice in fresh {
                let link = match &notice.link {
                    Some(l) => Some(
                        serde_json::to_string(l)
                            .map_err(|e| Error::Session(format!("a notice link did not encode: {e}")))?,
                    ),
                    None => None,
                };
                // `ON CONFLICT` is the dedupe: one statement, no read-then-write window for a
                // second process to slip through. The count only moves when the occurrence is
                // genuinely newer, so a producer re-reading an old run adds nothing — and an
                // acknowledged row raised again is unread again (`ack_ms` cleared), because the
                // reader dismissed the old fact and this is a new one.
                tx.execute(
                    "INSERT INTO notices (id, severity, source, title, body, link, at_ms, ack_ms, count)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 1)
                     ON CONFLICT(id) DO UPDATE SET
                       severity = excluded.severity,
                       source   = excluded.source,
                       title    = excluded.title,
                       body     = excluded.body,
                       link     = excluded.link,
                       count    = CASE WHEN excluded.at_ms > notices.at_ms
                                       THEN notices.count + 1 ELSE notices.count END,
                       at_ms    = CASE WHEN excluded.at_ms > notices.at_ms
                                       THEN excluded.at_ms ELSE notices.at_ms END,
                       ack_ms   = CASE WHEN excluded.at_ms > notices.at_ms
                                       THEN NULL ELSE notices.ack_ms END",
                    params![
                        notice.id,
                        notice.severity.as_str(),
                        notice.source,
                        notice.title,
                        notice.body,
                        link,
                        notice.at_ms as i64,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Acknowledge one notice. `Ok(false)` when there is no such row, which is a page that was
    /// open on a notice somebody else's surface already pruned, not a failed write.
    pub fn ack_notice(&self, id: &str) -> Result<bool> {
        self.with_db(|db| {
            let changed = db.conn.execute(
                "UPDATE notices SET ack_ms = ?2 WHERE id = ?1 AND ack_ms IS NULL",
                params![id, crate::session::now_ms() as i64],
            )?;
            Ok(changed > 0)
        })
    }

    /// Acknowledge every unread notice, and answer how many moved. This is `Mark all read`: the
    /// one verb a feed of this kind cannot ship without.
    pub fn ack_all_notices(&self) -> Result<usize> {
        self.with_db(|db| {
            let changed = db.conn.execute(
                "UPDATE notices SET ack_ms = ?1 WHERE ack_ms IS NULL",
                params![crate::session::now_ms() as i64],
            )?;
            Ok(changed)
        })
    }

    /// Record which route and model actually served one turn (`#2425`), append-only.
    ///
    /// `set_last_cost` keeps the last turn's numbers in one column and overwrites them, so
    /// "which model served turn N" was an inference from `window_tokens` and a tok/s identity.
    /// This is the answer as a row. `served_by` is `primary` when the route in force answered,
    /// else the name of the route a fallback hop landed on.
    ///
    /// Best effort at the call site, never fatal: a store that cannot take this must not fail a
    /// turn that already happened.
    pub fn record_turn_route(&self, id: &str, row: &TurnRoute) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO turn_routes (session_id, turn, at_ms, route, model, served_by,
                    prompt_tokens, completion_tokens, cached_tokens, window_tokens, effort,
                    hop_kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    id,
                    row.turn as i64,
                    row.at_ms as i64,
                    &row.route,
                    &row.model,
                    &row.served_by,
                    row.prompt_tokens.map(|n| n as i64),
                    row.completion_tokens.map(|n| n as i64),
                    row.cached_tokens.map(|n| n as i64),
                    row.window_tokens.map(|n| n as i64),
                    &row.effort,
                    &row.hop_kind,
                ],
            )?;
            Ok(())
        })
    }

    /// The newest recorded turn for one session, if it has one (`#2697`).
    pub fn last_turn_route(&self, id: &str) -> Result<Option<TurnRoute>> {
        validate_id(id)?;
        self.with_db(|db| {
            let row = db
                .conn
                .query_row(
                    "SELECT turn, at_ms, route, model, served_by, effort, hop_kind
                     FROM turn_routes
                     WHERE session_id = ?1 ORDER BY at_ms DESC, turn DESC LIMIT 1",
                    params![id],
                    |r| {
                        Ok(TurnRoute {
                            turn: r.get::<_, i64>(0)? as usize,
                            at_ms: r.get::<_, i64>(1)? as u64,
                            route: r.get(2)?,
                            model: r.get(3)?,
                            served_by: r.get(4)?,
                            effort: r.get(5)?,
                            hop_kind: r.get(6)?,
                            ..TurnRoute::default()
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
    }

    /// The newest recorded turn for every session that has one (`#2425`), in one query.
    ///
    /// The sidebar reads this for the whole list: `turn_routes` is append-only and ordered by
    /// `at_ms` (a `turn` restarts at 1 per run), so the highest `at_ms` per session is the turn
    /// this session last had answered — the fact the header pill needs to say when a fallback
    /// route, not the session's target, served it.
    pub fn last_turn_routes(&self) -> Result<std::collections::HashMap<String, TurnRoute>> {
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT session_id, turn, at_ms, route, model, served_by, effort, hop_kind
                 FROM turn_routes
                 ORDER BY at_ms DESC, turn DESC",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = std::collections::HashMap::new();
            while let Some(r) = rows.next()? {
                let id: String = r.get(0)?;
                out.entry(id).or_insert(TurnRoute {
                    turn: r.get::<_, i64>(1)? as usize,
                    at_ms: r.get::<_, i64>(2)? as u64,
                    route: r.get(3)?,
                    model: r.get(4)?,
                    served_by: r.get(5)?,
                    effort: r.get(6)?,
                    hop_kind: r.get(7)?,
                    ..TurnRoute::default()
                });
            }
            Ok(out)
        })
    }

    /// Every recorded turn, oldest first: `which model served session X turn N` as a query rather
    /// than an inference (`#2425`).
    ///
    /// Ordered by `at_ms`, not by the `turn` column: `turn` is the attempt number *within one run*
    /// and restarts at 1 for every user message, so ordering by it interleaved a session's runs
    /// and made "turn N" match one row per run. The Nth row of this read is the session's Nth
    /// turn, in the order they were served.
    pub fn turn_routes(&self, id: &str) -> Result<Vec<TurnRoute>> {
        validate_id(id)?;
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT turn, at_ms, route, model, served_by, prompt_tokens, completion_tokens,
                        cached_tokens, window_tokens, effort, hop_kind
                 FROM turn_routes WHERE session_id = ?1 ORDER BY at_ms, turn",
            )?;
            let rows = stmt
                .query_map(params![id], |r| {
                    Ok(TurnRoute {
                        turn: r.get::<_, i64>(0)? as usize,
                        at_ms: r.get::<_, i64>(1)? as u64,
                        route: r.get(2)?,
                        model: r.get(3)?,
                        served_by: r.get(4)?,
                        prompt_tokens: r.get::<_, Option<i64>>(5)?.map(|n| n as u64),
                        completion_tokens: r.get::<_, Option<i64>>(6)?.map(|n| n as u64),
                        cached_tokens: r.get::<_, Option<i64>>(7)?.map(|n| n as u64),
                        window_tokens: r.get::<_, Option<i64>>(8)?.map(|n| n as u64),
                        effort: r.get(9)?,
                        hop_kind: r.get(10)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// One route's health row, or a fresh (usable, no failures) row when there is none (`#2608`).
    ///
    /// A route with no row is a route nothing has failed on — which is the same fact as a closed
    /// row, and reading it as an error would make "never failed" a special case at every caller.
    pub fn route_health(&self, route: &str) -> Result<crate::route_health::Health> {
        self.with_db(|db| {
            let row = db.conn.query_row(
                "SELECT fails, trips, open_until_ms, terminal, last_error, last_at_ms
                 FROM route_health WHERE route = ?1",
                params![route],
                |r| {
                    Ok(crate::route_health::Health {
                        route: route.to_string(),
                        fails: r.get::<_, i64>(0)? as u32,
                        trips: r.get::<_, i64>(1)? as u32,
                        open_until_ms: r.get::<_, i64>(2)? as u64,
                        terminal: r.get::<_, i64>(3)? != 0,
                        last_error: r.get(4)?,
                        last_at_ms: r.get::<_, i64>(5)? as u64,
                    })
                },
            );
            match row {
                Ok(h) => Ok(h),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(crate::route_health::Health {
                    route: route.to_string(),
                    ..crate::route_health::Health::default()
                }),
                Err(e) => Err(Error::Session(format!("reading route health: {e}"))),
            }
        })
    }

    /// Every route with a row, worst first: a terminal route, then a cooling one, then one that
    /// has merely failed and recovered.
    pub fn route_healths(&self) -> Result<Vec<crate::route_health::Health>> {
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT route, fails, trips, open_until_ms, terminal, last_error, last_at_ms
                 FROM route_health ORDER BY terminal DESC, open_until_ms DESC, route",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(crate::route_health::Health {
                        route: r.get(0)?,
                        fails: r.get::<_, i64>(1)? as u32,
                        trips: r.get::<_, i64>(2)? as u32,
                        open_until_ms: r.get::<_, i64>(3)? as u64,
                        terminal: r.get::<_, i64>(4)? != 0,
                        last_error: r.get(5)?,
                        last_at_ms: r.get::<_, i64>(6)? as u64,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Write one route's health row (`#2608`). A cleared row is deleted rather than left as zeros,
    /// so "no row" and "healthy" cannot come to mean two different things.
    pub fn set_route_health(&self, h: &crate::route_health::Health) -> Result<()> {
        let cleared = h.fails == 0
            && h.trips == 0
            && h.open_until_ms == 0
            && !h.terminal
            && h.last_error.is_none()
            && h.last_at_ms == 0;
        self.with_db(|db| {
            if cleared {
                db.conn.execute(
                    "DELETE FROM route_health WHERE route = ?1",
                    params![&h.route],
                )?;
                return Ok(());
            }
            db.conn.execute(
                "INSERT INTO route_health (route, fails, trips, open_until_ms, terminal,
                    last_error, last_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(route) DO UPDATE SET
                   fails = excluded.fails, trips = excluded.trips,
                   open_until_ms = excluded.open_until_ms, terminal = excluded.terminal,
                   last_error = excluded.last_error, last_at_ms = excluded.last_at_ms",
                params![
                    &h.route,
                    h.fails as i64,
                    h.trips as i64,
                    h.open_until_ms as i64,
                    i64::from(h.terminal),
                    &h.last_error,
                    h.last_at_ms as i64,
                ],
            )?;
            Ok(())
        })
    }

    /// `#2637`: read one route's row, apply `f` and write the result, all under the store's own
    /// lock.
    ///
    /// The router used to read the row, wait for the network call and write it back, so two
    /// concurrent runs sharing `sessions.db` both saw `trips = 1` and both wrote `trips = 2` —
    /// skipping a ladder rung — or a late failure overwrote a success that had just cleared the
    /// row. Here the whole transition is one lock and one statement.
    pub fn update_route_health(
        &self,
        route: &str,
        f: impl FnOnce(&crate::route_health::Health) -> crate::route_health::Health,
    ) -> Result<crate::route_health::Health> {
        self.with_db(|db| {
            let before = match db.conn.query_row(
                "SELECT fails, trips, open_until_ms, terminal, last_error, last_at_ms
                 FROM route_health WHERE route = ?1",
                params![route],
                |r| {
                    Ok(crate::route_health::Health {
                        route: route.to_string(),
                        fails: r.get::<_, i64>(0)? as u32,
                        trips: r.get::<_, i64>(1)? as u32,
                        open_until_ms: r.get::<_, i64>(2)? as u64,
                        terminal: r.get::<_, i64>(3)? != 0,
                        last_error: r.get(4)?,
                        last_at_ms: r.get::<_, i64>(5)? as u64,
                    })
                },
            ) {
                Ok(h) => h,
                Err(rusqlite::Error::QueryReturnedNoRows) => crate::route_health::Health {
                    route: route.to_string(),
                    ..crate::route_health::Health::default()
                },
                Err(e) => return Err(Error::Session(format!("reading route health: {e}"))),
            };
            let next = f(&before);
            let cleared = next.fails == 0
                && next.trips == 0
                && next.open_until_ms == 0
                && !next.terminal
                && next.last_error.is_none()
                && next.last_at_ms == 0;
            if cleared {
                db.conn.execute(
                    "DELETE FROM route_health WHERE route = ?1",
                    params![&next.route],
                )?;
            } else {
                db.conn.execute(
                    "INSERT INTO route_health (route, fails, trips, open_until_ms, terminal,
                        last_error, last_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(route) DO UPDATE SET
                       fails = excluded.fails, trips = excluded.trips,
                       open_until_ms = excluded.open_until_ms, terminal = excluded.terminal,
                       last_error = excluded.last_error, last_at_ms = excluded.last_at_ms",
                    params![
                        &next.route,
                        next.fails as i64,
                        next.trips as i64,
                        next.open_until_ms as i64,
                        i64::from(next.terminal),
                        &next.last_error,
                        next.last_at_ms as i64,
                    ],
                )?;
            }
            Ok(next)
        })
    }

    /// Forget one route's health — the operator reset (`eclipse route health --reset <name>`).
    /// Returns `true` when a row was there to remove.
    pub fn reset_route_health(&self, route: &str) -> Result<bool> {
        self.with_db(|db| {
            let n = db
                .conn
                .execute("DELETE FROM route_health WHERE route = ?1", params![route])?;
            Ok(n > 0)
        })
    }

    /// The route and model this session pinned, or `None` when it answered on the configured
    /// default (`#2426`).
    pub fn session_pin(&self, id: &str) -> Result<Option<SessionPin>> {
        validate_id(id)?;
        self.with_db(|db| {
            let pin = db
                .conn
                .query_row(
                    "SELECT route, model, at_ms FROM session_pins WHERE session_id = ?1",
                    params![id],
                    |r| {
                        Ok(SessionPin {
                            route: r.get(0)?,
                            model: r.get(1)?,
                            at_ms: r.get::<_, i64>(2)? as u64,
                        })
                    },
                )
                .optional()?;
            Ok(pin)
        })
    }

    /// Write the pin a `/model` (or a route pick) chose for this session (`#2426`).
    ///
    /// A route *name* and a model *name*, never a credential. `None` for either field clears it,
    /// and a pin with neither is deleted rather than kept as an empty row — "unpinned" is the
    /// absence of a row, which is what a fresh session has.
    pub fn save_session_pin(&self, id: &str, pin: &SessionPin) -> Result<()> {
        validate_id(id)?;
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        if pin.route.is_none() && pin.model.is_none() {
            return self.clear_session_pin(id);
        }
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO session_pins (session_id, route, model, at_ms) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id) DO UPDATE SET
                   route = ?2, model = ?3, at_ms = ?4",
                params![id, &pin.route, &pin.model, now_ms() as i64],
            )?;
            db.conn.execute(
                "UPDATE session_effort SET model_cleared_at_ms = NULL WHERE session_id = ?1",
                params![id],
            )?;
            Ok(())
        })
    }

    /// Drop this session's pin, so the next turn answers on the configured default (`#2426`).
    pub fn clear_session_pin(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            db.conn.execute(
                "DELETE FROM session_pins WHERE session_id = ?1",
                params![id],
            )?;
            Ok(())
        })
    }

    /// Read this session's stored effort override or model-clear marker, if any (`#2697`).
    pub fn session_effort(&self, id: &str) -> Result<Option<SessionEffort>> {
        validate_id(id)?;
        self.with_db(|db| {
            let row = db
                .conn
                .query_row(
                    "SELECT effort, effort_at_ms, model_cleared_at_ms
                     FROM session_effort WHERE session_id = ?1",
                    params![id],
                    |r| {
                        Ok(SessionEffort {
                            effort: r.get(0)?,
                            effort_at_ms: r.get::<_, Option<i64>>(1)?.map(|n| n as u64),
                            model_cleared_at_ms: r.get::<_, Option<i64>>(2)?.map(|n| n as u64),
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
    }

    /// Persist a per-session reasoning effort pick (`Some(level)`) or explicit file-default
    /// reset (`None`) beside `session_pins` (`#2697`).
    pub fn save_session_effort(&self, id: &str, effort: Option<&str>) -> Result<()> {
        validate_id(id)?;
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        let effort = effort
            .map(|l| l.trim().to_lowercase())
            .filter(|l| !l.is_empty());
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO session_effort (session_id, effort, effort_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                   effort = ?2, effort_at_ms = ?3",
                params![id, &effort, now_ms() as i64],
            )?;
            Ok(())
        })
    }

    /// Record that the user explicitly cleared this session back to the lane/configured default,
    /// so an older `turn_routes` row does not re-impose itself (`#2697`).
    pub fn mark_session_model_cleared(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        if !self.try_exists(id)? {
            return Ok(());
        }
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO session_effort (session_id, model_cleared_at_ms)
                 VALUES (?1, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET
                   model_cleared_at_ms = ?2",
                params![id, now_ms() as i64],
            )?;
            Ok(())
        })
    }

    /// Every session that has a stored effort override or clear marker (`#2697`).
    pub fn all_session_efforts(&self) -> Result<std::collections::HashMap<String, SessionEffort>> {
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT session_id, effort, effort_at_ms, model_cleared_at_ms FROM session_effort",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        SessionEffort {
                            effort: r.get(1)?,
                            effort_at_ms: r.get::<_, Option<i64>>(2)?.map(|n| n as u64),
                            model_cleared_at_ms: r.get::<_, Option<i64>>(3)?.map(|n| n as u64),
                        },
                    ))
                })?
                .collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?;
            Ok(rows)
        })
    }

    /// How many calls each session has waiting for an answer (`#3008`).
    ///
    /// One query for the whole sidebar, like the pins beside it: the count is a property of the
    /// list, and asking once per row would be a read of the approvals table for every session the
    /// reader can see. Only undecided rows are counted — a call somebody answered is not waiting,
    /// which is the same question [`pending_calls`](Self::pending_calls) answers per session and
    /// [`crate::approvals::waiting`] answers with the rows themselves.
    ///
    /// `#3071`: and only a *question*. `#2993` writes a row for every call before it is dispatched
    /// and deletes it when the call returns, so an undecided row is the ordinary state of a call
    /// that is running right now — the `kind` column is what tells the two apart, and counting the
    /// intent rows made the dashboard offer to "approve" the call in flight.
    ///
    /// A session with nothing waiting is **absent** from the map rather than present with `0`: the
    /// rail draws nothing for it, and an entry reading zero would make every row say something.
    pub fn waiting_counts(&self) -> Result<std::collections::BTreeMap<String, usize>> {
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT session_id, count(*) FROM approvals WHERE decision IS NULL \
                 AND kind = 'question' GROUP BY session_id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
                })?
                .collect::<rusqlite::Result<std::collections::BTreeMap<_, _>>>()?;
            Ok(rows)
        })
    }

    /// Every tag on every session (`#3016`), one query for the whole rail.
    ///
    /// The same shape as [`waiting_counts`](Self::waiting_counts) and [`all_session_pins`](Self::all_session_pins)
    /// beside it: the tags are a property of the *list* the reader is looking at, so asking once
    /// per row would be a read of `session_tags` for every session on screen. Sorted, so a row's
    /// tags draw in one order on every load.
    pub fn all_session_tags(&self) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare("SELECT session_id, tag FROM session_tags ORDER BY session_id, tag")?;
            let mut out: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                out.entry(r.get::<_, String>(0)?)
                    .or_default()
                    .push(r.get::<_, String>(1)?);
            }
            Ok(out)
        })
    }

    /// The tags one session carries, sorted (`#3016`).
    pub fn session_tags(&self, id: &str) -> Result<Vec<String>> {
        validate_id(id)?;
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare("SELECT tag FROM session_tags WHERE session_id = ?1 ORDER BY tag")?;
            let rows = stmt
                .query_map(params![id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Put a tag on a session (`#3016`). Idempotent: the primary key is the pair, so tagging
    /// twice is one row and a second call is not an error.
    ///
    /// The tag's own shape is the store's rule, the way `rename`'s title is — the same words on
    /// the command line, in the dashboard and in any test, rather than a rule each surface keeps.
    pub fn add_tag(&self, id: &str, tag: &str) -> Result<()> {
        validate_id(id)?;
        let tag = validate_tag(tag)?;
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO session_tags (session_id, tag, at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id, tag) DO NOTHING",
                params![id, &tag, now_ms() as i64],
            )?;
            Ok(())
        })
    }

    /// Take a tag off a session (`#3016`). A tag the session does not carry is not an error —
    /// removing a thing that is not there leaves it not there — but an unknown *session* is.
    pub fn remove_tag(&self, id: &str, tag: &str) -> Result<bool> {
        validate_id(id)?;
        let tag = validate_tag(tag)?;
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        self.with_db(|db| {
            let n = db.conn.execute(
                "DELETE FROM session_tags WHERE session_id = ?1 AND tag = ?2",
                params![id, &tag],
            )?;
            Ok(n > 0)
        })
    }

    /// Every distinct tag any session carries (`#3016`), sorted — the list the rail's filter and
    /// `sessions list --tag` can name.
    pub fn all_tag_names(&self) -> Result<Vec<String>> {
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare("SELECT DISTINCT tag FROM session_tags ORDER BY tag")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Every session that has a pin, and what it pinned (`#2426`).    ///
    /// The read-out side of the same row: "which sessions are pinned and to what" is a question a
    /// list of sessions can answer in one query, rather than one `session_pin` per row. A session
    /// with no entry here answers on the lane default — the distinction the issue asks the
    /// read-outs to draw.
    pub fn all_session_pins(&self) -> Result<std::collections::BTreeMap<String, SessionPin>> {
        self.with_db(|db| {
            let mut stmt = db
                .conn
                .prepare("SELECT session_id, route, model, at_ms FROM session_pins")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        SessionPin {
                            route: r.get(1)?,
                            model: r.get(2)?,
                            at_ms: r.get::<_, i64>(3)? as u64,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<std::collections::BTreeMap<_, _>>>()?;
            Ok(rows)
        })
    }

    /// Record what a model that can see said about one picture on a stored message (`#346`).
    ///
    /// Written once, on the turn that attached the picture, and read back by every later request.
    /// Without it a session that once attached a screenshot pays for the same description on every
    /// turn afterwards, and the prompt for a past turn changes under the conversation that is still
    /// talking about it — two ways to be wrong, both silent.
    /// Returns whether a stored picture was actually changed. `false` is not an error: the message
    /// or the picture is gone, and the description was for a turn that already happened — but the
    /// caller can now tell a write from a no-op, which it could not when this returned `()`.
    pub fn set_image_seen(&self, id: &str, seq: u64, index: usize, text: &str) -> Result<bool> {
        validate_id(id)?;
        let seq = i64::try_from(seq)
            .map_err(|_| Error::Session(format!("sequence {seq} is out of range")))?;
        self.with_db(|db| {
            // One transaction, because the body and the index are one decision: a crash between
            // them left a search hit whose content no longer matched the message it names.
            //
            // `#871`: `unchecked_transaction` is `BEGIN DEFERRED`, and this one reads before it
            // writes — so a writer that committed in between made the lock upgrade fail with
            // `SQLITE_BUSY` at once (`busy_timeout` is not consulted for it) and the "image seen"
            // text was lost, which meant the picture was described again on the next turn.
            let tx = db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row: Option<String> = tx
                .query_row(
                    "SELECT body FROM messages WHERE session_id = ?1 AND seq = ?2",
                    params![id, seq],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(body) = row else {
                return Ok(false);
            };
            let mut message: crate::message::Message = serde_json::from_str(&body)
                .map_err(|e| Error::Session(format!("a stored message did not decode: {e}")))?;
            let Some(image) = message.images.get_mut(index) else {
                return Ok(false);
            };
            image.seen = Some(text.to_string());
            let encoded = serde_json::to_string(&message)
                .map_err(|e| Error::Session(format!("a message did not encode: {e}")))?;
            let n = tx.execute(
                "UPDATE messages SET body = ?3 WHERE session_id = ?1 AND seq = ?2",
                params![id, seq, encoded],
            )?;
            // Guarded like every other FTS write: on a build without FTS5 the virtual table does
            // not exist, and this used to fail *after* the body had been written.
            if db.fts {
                tx.execute(
                    "UPDATE messages_fts SET content = ?3 WHERE session_id = ?1 AND seq = ?2",
                    params![id, seq, searchable(&message)],
                )?;
            }
            tx.commit()?;
            Ok(n > 0)
        })
    }

    /// The last turn's numbers for one session, or `None` — never having run and having lost the
    /// record are the same answer here, because both mean "there is nothing honest to show".
    pub fn last_cost(&self, id: &str) -> Result<Option<TurnCost>> {
        validate_id(id)?;
        self.with_db(|db| {
            let body: Option<String> = db
                .conn
                .query_row(
                    "SELECT last_cost FROM sessions WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            Ok(body.and_then(|s| serde_json::from_str::<TurnCost>(&s).ok()))
        })
    }

    /// Pin or unpin a session: a pinned one sorts first in every listing and no retention
    /// policy deletes it. The transcript is left untouched.
    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            let n = db.conn.execute(
                "UPDATE sessions SET pinned = ?2 WHERE id = ?1",
                params![id, i64::from(pinned)],
            )?;
            if n == 0 {
                return Err(Error::Session(format!("no such session {id:?}")));
            }
            Ok(())
        })
    }

    /// Archive or unarchive a session: an archived one is out of [`list`](Self::list) and out
    /// of every retention policy, and keeps its messages, its title and its place in
    /// [`search`](Self::search).
    ///
    /// The same shape as [`set_pinned`](Self::set_pinned) on purpose — one column, one
    /// `UPDATE`, and one function both surfaces call — so `archived` cannot be a thing the CLI
    /// knows and the dashboard guesses at.
    pub fn set_archived(&self, id: &str, archived: bool) -> Result<()> {
        validate_id(id)?;
        self.with_db(|db| {
            let n = db.conn.execute(
                "UPDATE sessions SET archived = ?2 WHERE id = ?1",
                params![id, i64::from(archived)],
            )?;
            if n == 0 {
                return Err(Error::Session(format!("no such session {id:?}")));
            }
            Ok(())
        })
    }

    /// The session's stored memory. `Ok(None)` if there is none; an error if the row is
    /// unreadable, too large or not valid JSON of the expected shape. The content is not
    /// validated here: see [`Memory::validate`] and [`usable_memory`](Self::usable_memory).
    pub fn memory(&self, id: &str) -> Result<Option<Memory>> {
        validate_id(id)?;
        self.with_db(|db| {
            let body: Option<String> = db
                .conn
                .query_row(
                    "SELECT body FROM memory WHERE session_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(body) = body else { return Ok(None) };
            if body.len() as u64 > MAX_MEMORY_FILE_BYTES {
                return Err(Error::Session(format!(
                    "{id}: memory is larger than {MAX_MEMORY_FILE_BYTES} bytes"
                )));
            }
            serde_json::from_str(&body)
                .map(Some)
                .map_err(|e| Error::Session(format!("{id}: memory: {e}")))
        })
    }

    /// The stored memory if it passes [`Memory::validate`]: a missing, unreadable, corrupt or
    /// invalid row is treated as no memory.
    pub fn readable_memory(&self, id: &str) -> Option<Memory> {
        self.memory(id)
            .ok()
            .flatten()
            .filter(|m| m.validate().is_ok())
    }

    /// Store the compiled handoff for `covered`, replacing whatever the record held.
    ///
    /// An existing memory that does *not* validate is replaced rather than preserved — a
    /// malformed record is not a fact worth defending, and refusing to save would leave the
    /// session with no handoff at all.
    ///
    /// `judged` is the whole outcome of the judgement pass (`#2593`), not its answer: a pass that
    /// was asked for and left no section stores *why* in [`Handoff::judgement_note`], so a record
    /// with no section no longer reads the same as a record whose pass was never asked for.
    pub fn save_handoff(
        &self,
        id: &str,
        covered: crate::context::Trimmed,
        span: (Option<u64>, Option<u64>),
        text: &str,
        judged: JudgementOutcome,
        plan_revision: Option<u64>,
    ) -> Result<()> {
        validate_id(id)?;
        let mut memory = self.current(id);
        let (judgement, judgement_note) = match judged {
            JudgementOutcome::NotAsked => (None, None),
            JudgementOutcome::Used(judgement) => (Some(judgement), None),
            JudgementOutcome::Missing(why) => (None, Some(why)),
        };
        memory.handoff = Some(Handoff {
            text: text.to_string(),
            version: crate::compact::VERSION.to_string(),
            covered_turns: covered.turns,
            covered_messages: covered.messages,
            covered_from: span.0,
            covered_to: span.1,
            generated_at_ms: now_ms(),
            judgement,
            judgement_note,
            plan_revision,
        });
        self.save_memory(id, &memory)
    }

    /// The current memory as the starting point for writing: the stored record when this build
    /// can read it, else a blank record of this build's schema. A record this build cannot read is
    /// replaced rather than preserved — it is not a fact worth defending, and refusing to write
    /// would leave the session with no memory at all.
    fn current(&self, id: &str) -> Memory {
        let mut memory = self.readable_memory(id).unwrap_or(Memory {
            version: MEMORY_VERSION,
            handoff: None,
        });
        // Writing makes this a record of *this* build's schema, so a v1 file that gains a handoff
        // is stamped v3 and an old summary field is left behind, unread.
        memory.version = MEMORY_VERSION;
        memory
    }

    /// Store `memory` for an existing session, replacing any earlier one. The transcript is
    /// never touched. Invalid memory is refused.
    ///
    /// Most callers want [`save_handoff`](Self::save_handoff), which builds the record around the
    /// document being stored; this is the raw setter.
    pub fn save_memory(&self, id: &str, memory: &Memory) -> Result<()> {
        validate_id(id)?;
        memory.validate().map_err(Error::Session)?;
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        let body = serde_json::to_string(memory).map_err(|e| Error::Session(e.to_string()))?;
        // The reader refuses a body over the cap, and `readable_memory` turns that error into "no
        // memory" — so a record written past it is unreadable for the life of the session, and
        // every later `memory()` call errors while the agent silently recompiles on each request.
        // The store may not write what it cannot read back.
        if body.len() as u64 > MAX_MEMORY_FILE_BYTES {
            return Err(Error::Session(format!(
                "{id}: memory would be {} bytes, over the {MAX_MEMORY_FILE_BYTES}-byte record \
                 limit; store less, or raise `MAX_MEMORY_FILE_BYTES` in both the writer and the \
                 reader",
                body.len()
            )));
        }
        self.with_db(|db| {
            db.conn.execute(
                "INSERT INTO memory (session_id, body) VALUES (?1, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET body = ?2",
                params![id, body],
            )?;
            Ok(())
        })
    }

    /// Remove a session's transcript, title and memory. Errors if it does not exist, or if a run
    /// is holding it.
    pub fn delete(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        if !self.try_exists(id)? {
            return Err(Error::Session(format!("no such session {id:?}")));
        }
        // Held for the whole delete, not probed. `is_busy` releases the lock before it answers, so
        // the run it just said was absent could take it — and unlinking the `<id>.lock` inode a
        // live run is flocked on let a second run start on the same id, whose next `append_seq`
        // then re-created the session it had just deleted, truncated (#748).
        let _held = self.try_lock(id)?.ok_or_else(|| {
            Error::Session(format!(
                "session {id} is in use; stop the run before deleting it"
            ))
        })?;
        self.with_db(|db| {
            // One transaction, because the two statements are one decision. `messages` rows go with
            // the session by `ON DELETE CASCADE`, but `messages_fts` is a separate virtual table
            // with no foreign key to lean on: a crash between the two deletes used to leave index
            // rows pointing at messages that no longer existed, and every later `search()` then
            // failed on the first one instead of answering.
            let tx = db.conn.unchecked_transaction()?;
            let n = tx.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
            if n == 0 {
                // The transaction is dropped, which rolls it back: nothing was deleted, so there is
                // nothing to commit.
                return Err(Error::Session(format!("no such session {id:?}")));
            }
            if db.fts {
                tx.execute(
                    "DELETE FROM messages_fts WHERE session_id = ?1",
                    params![id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })?;
        // The pictures go with it (`#774`): `delete` is what the dashboard, `sessions prune` and the
        // API pruner call, and before this only the CLI's own command removed the directory — every
        // other path left up to 2 GB of attachments behind a transcript that no longer existed.
        // After the commit, because a delete that fails on the lock must not take the pictures with
        // it; and not fatal, because the row is already gone and a second attempt would find no
        // session at all.
        //
        // `#1396`: through the root the caller handed over, not the legacy sibling guess. On a
        // current install the store lives under the workspace and the guess names a directory that
        // does not exist, so `sessions prune` and the hourly API sweep deleted transcripts and left
        // their pictures on disk until the LRU prune got round to them.
        let forgotten = match &self.attachments_root {
            Some(root) => crate::attachments::forget_in(root, id),
            None => crate::attachments::forget_beside(&self.dir, id),
        };
        if let Err(e) = forgotten {
            eprintln!("warning: session {id} was deleted but its pictures were not: {e}");
        }
        // The lock file is not in the database, and a stale one would keep naming a
        // session that no longer exists.
        //
        // The legacy files are removed as well, and not for tidiness: the importer adds any
        // `<id>.jsonl` it does not already know, so leaving one behind would resurrect a
        // session the user deleted the next time the store opened.
        for path in [
            self.lock_path(id)?,
            self.dir.join(format!("{id}.jsonl")),
            self.dir.join(format!("{id}.meta.json")),
            self.dir.join(format!("{id}.memory.json")),
        ] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io_write(&path, e)),
            }
        }
        Ok(())
    }

    /// What a retention policy would delete: sessions whose last activity is older than
    /// `keep_days` days, plus all but the newest `keep_count`. A limit of 0 is disabled; both 0
    /// selects nothing. Nothing is deleted here.
    ///
    /// Last activity is the newest record's timestamp. A session imported from a legacy
    /// file with no readable records keeps that file's modification time, so a corrupt old
    /// transcript can still be pruned.
    ///
    /// **A pinned session is never a candidate**, whatever the limits say, and the plan counts
    /// how many that kept out of reach so the caller can say so. A pinned session still holds
    /// its place in the ranking: the policy keeps N sessions, and a pinned one among them is
    /// still one of the N — the same accounting [`auto_prune`](Self::auto_prune)'s `protect` has
    /// always used.
    ///
    /// **An archived session is not a candidate either**, unless `include_archived` says so
    /// (`#240`): archiving is how a finished conversation stops taking a row, and a prune that
    /// quietly deleted the thing a person filed away would be a worse version of the delete it
    /// was chosen over. It keeps its place in the ranking too, like a pin, and is counted in
    /// [`PrunePlan::archived_kept`] so the caller can name the flag that would have taken it.
    pub fn prune_candidates(
        &self,
        keep_days: u64,
        keep_count: usize,
        now_ms: u64,
        include_archived: bool,
    ) -> Result<PrunePlan> {
        if keep_days == 0 && keep_count == 0 {
            return Ok(PrunePlan::default());
        }
        let mut sessions = self.session_ages()?;
        sessions.sort_by(|a, b| b.cmp(a));
        let cutoff = now_ms.saturating_sub(keep_days.saturating_mul(86_400_000));
        let mut plan = PrunePlan::default();
        for (i, (last, id, pinned, archived)) in sessions.into_iter().enumerate() {
            let over = (keep_count > 0 && i >= keep_count) || (keep_days > 0 && last < cutoff);
            if !over {
                continue;
            }
            if pinned {
                plan.pinned_kept += 1;
            } else if archived && !include_archived {
                plan.archived_kept += 1;
            } else {
                plan.candidates.push(id);
            }
        }
        Ok(plan)
    }

    /// `(updated_ms, id, pinned, archived)` for every session, oldest first.
    fn session_ages(&self) -> Result<Vec<(u64, String, bool, bool)>> {
        self.with_db(|db| {
            let mut stmt = db.conn.prepare(
                "SELECT updated_ms, id, pinned, archived FROM sessions ORDER BY updated_ms",
            )?;
            let rows = stmt.query_map([], |r| {
                let ms: i64 = r.get(0)?;
                let id: String = r.get(1)?;
                let pinned: i64 = r.get(2)?;
                let archived: i64 = r.get(3)?;
                Ok((ms.max(0) as u64, id, pinned != 0, archived != 0))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Apply a retention policy unattended, as `[sessions] auto_prune` does at CLI startup.
    /// Mirrors the manual `--force` rule: it deletes only when the policy would remove at
    /// most [`PRUNE_CONFIRM_ABOVE`] sessions, otherwise it deletes nothing and reports
    /// how many it would have removed. With both limits 0 it never deletes. `protect`
    /// (the session about to be resumed) is never deleted, even if it is old.
    ///
    /// An archived session is never deleted here: a policy that runs with nobody watching has
    /// no way to be given `--archived`, so the flag that would allow it is not one this path
    /// can take.
    pub fn auto_prune(
        &self,
        keep_days: u64,
        keep_count: usize,
        now_ms: u64,
        protect: Option<&str>,
    ) -> Result<AutoPrune> {
        if keep_days == 0 && keep_count == 0 {
            return Ok(AutoPrune::NoLimits);
        }
        let plan = self.prune_candidates(keep_days, keep_count, now_ms, false)?;
        let doomed: Vec<String> = plan
            .candidates
            .into_iter()
            .filter(|id| Some(id.as_str()) != protect)
            .collect();
        if doomed.is_empty() {
            return Ok(AutoPrune::Nothing);
        }
        if doomed.len() > PRUNE_CONFIRM_ABOVE {
            return Ok(AutoPrune::Skipped {
                would_remove: doomed.len(),
            });
        }
        let mut removed = 0;
        let mut failed = 0;
        for id in &doomed {
            match self.delete(id) {
                Ok(()) => removed += 1,
                Err(_) => failed += 1,
            }
        }
        Ok(AutoPrune::Pruned {
            removed,
            failed,
            pinned_kept: plan.pinned_kept,
        })
    }

    /// The full stored transcript: every request/response turn and tool call, in order.
    /// The system prompt is not stored in sessions, so it is not included.
    pub fn export(&self, id: &str, format: ExportFormat) -> Result<String> {
        let records = self.load_records(id)?;
        let title = self.title(id).ok().flatten();
        match format {
            ExportFormat::Json => export_json(id, title, &records),
            ExportFormat::Markdown => Ok(export_markdown(id, title.as_deref(), &records)),
        }
    }

    /// Sessions sorted newest first, pinned ones first of all — the list a person reads.
    ///
    /// Every surface lists through this method — `sessions list`, the `/resume` picker and the
    /// dashboard — so pinning is one ordering rule in one place rather than three.
    ///
    /// An **archived** session is not here, and that is the whole of what archiving means
    /// (`#240`): it keeps its messages, [`search`](Self::search) still finds it and
    /// [`list_with_archived`](Self::list_with_archived) still names it, so the one query that
    /// has to know about the flag is this one.
    pub fn list(&self) -> Result<Vec<SessionInfo>> {
        self.list_rows(false, false)
    }

    /// Every session, archived ones included and marked, in the same order.
    ///
    /// For the places that have to *show* an archived row: `sessions list --archived`, the
    /// dashboard's filter, and the name lookups behind `search` and the recall block — a hit in
    /// an archived session is still a hit, and a session named by an id with no title beside it
    /// reads as a session that was deleted.
    pub fn list_with_archived(&self) -> Result<Vec<SessionInfo>> {
        self.list_rows(true, false)
    }

    /// The bot conversations the Bots tab lists (`#509`), newest activity first.
    ///
    /// One query, the same one the human's list reads — a bot's sessions are *in* that list and
    /// filtered out of it, never a second table and never a second ordering rule. A bot's own
    /// row is what the tab groups: the newest conversation, when it last spoke, how much is in it.
    pub fn list_bots(&self) -> Result<Vec<BotSessions>> {
        let mut out: Vec<BotSessions> = Vec::new();
        // Whether the row held for `out[i]` is a live (unarchived) one. The listing sorts pinned
        // first, so the first row for a bot is *not* necessarily its newest conversation: an older
        // pinned row arrives above a newer unpinned one, and the tab then opened a conversation
        // this bot had already finished with while its live one sat below (`#1544`).
        let mut live: Vec<bool> = Vec::new();
        for info in self.list_rows(true, true)? {
            let Some(name) = info.bot() else { continue };
            match out.iter().position(|b| b.name == name) {
                Some(at) => {
                    let bot = &mut out[at];
                    bot.sessions += 1;
                    if !info.archived {
                        bot.archived = false;
                    }
                    // A live row beats an archived one; within the same, the newer activity wins.
                    if (!info.archived, info.updated_ms) > (live[at], bot.last_activity_ms) {
                        live[at] = !info.archived;
                        bot.messages = info.messages;
                        bot.last_session = info.id.clone();
                        bot.last_activity_ms = info.updated_ms;
                    }
                }
                None => {
                    live.push(!info.archived);
                    out.push(BotSessions {
                        name: name.to_string(),
                        sessions: 1,
                        messages: info.messages,
                        last_session: info.id.clone(),
                        last_activity_ms: info.updated_ms,
                        archived: info.archived,
                    });
                }
            }
        }
        Ok(out)
    }

    /// One query, one `WHERE`, so the two listings cannot disagree about ordering.
    ///
    /// `include_bots = false` is what the callers that only want a person's own conversations ask
    /// for — `--continue`, the Bots tab's grouping, the tool-facing search. The lists a person
    /// reads (`sessions list`, the `/resume` picker, the sidebar) pass `true` since `#1494` and draw
    /// `origin` as a badge instead of hiding the row: a bot's conversation is a session, and one a
    /// person had on their phone is one they should be able to find on the box that ran it.
    fn list_rows(&self, include_archived: bool, include_bots: bool) -> Result<Vec<SessionInfo>> {
        self.with_db(|db| {
            // `rowid DESC` is the tiebreak, not `id DESC`: two rows written in the same
            // millisecond tie on `updated_ms`, and an id is text — `…-9` sorts above `…-10`
            // lexically, which named a cleared bot conversation newer than the one opened after
            // it (`#531`). `rowid` is the order the rows were stored in, so a tie is broken by
            // which conversation is actually the later one.
            let mut stmt = db.conn.prepare(
                "SELECT id, title, preview, messages, updated_ms, origin, pinned, archived, last_cost,
                        last_verdict, workspace
                   FROM sessions
                  WHERE (archived = 0 OR ?1) AND (?2 OR origin NOT LIKE 'bot:%')
                  ORDER BY pinned DESC, updated_ms DESC, rowid DESC",
            )?;
            let rows = stmt.query_map(
                params![i64::from(include_archived), i64::from(include_bots)],
                session_info,
            )?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// The row a mistyped id most likely meant (`#1495`), for a refused `-s`.
    ///
    /// Three shapes, because that is how an id gets mistyped rather than invented: the tail the
    /// screen shows (`short_session` prints the last eight characters, so an id copied off the
    /// screen *is* a tail), the millisecond prefix two sessions started in the same second share,
    /// and a title containing what was typed — a remembered name, not a remembered id. A
    /// structural match beats a title match and the newest row wins inside either, so the answer
    /// is one row that can be named in a sentence rather than a wall of candidates.
    pub fn nearest(&self, typed: &str) -> Result<Option<SessionInfo>> {
        let typed = typed.trim();
        if typed.is_empty() {
            return Ok(None);
        }
        let tail: String = typed
            .chars()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        // The typed text is a name, not a pattern: `_` and `%` are matched, not wildcarded.
        let tail_like = format!("%{}", escape_like(&tail));
        let prefix_like = format!(
            "{}-%",
            escape_like(typed.split('-').next().unwrap_or(typed))
        );
        let title_like = format!("%{}%", escape_like(typed));
        let structural = "id LIKE ?1 ESCAPE '\\' OR id LIKE ?2 ESCAPE '\\'";
        self.with_db(|db| {
            let row = db
                .conn
                .query_row(
                    &format!(
                        "SELECT id, title, preview, messages, updated_ms, origin, pinned, archived,
                                last_cost, last_verdict, workspace
                           FROM sessions
                          WHERE {structural} OR COALESCE(title, '') LIKE ?3 ESCAPE '\\'
                          ORDER BY CASE WHEN {structural} THEN 0 ELSE 1 END,
                                   updated_ms DESC, rowid DESC
                          LIMIT 1"
                    ),
                    params![tail_like, prefix_like, title_like],
                    session_info,
                )
                .optional()?;
            Ok(row)
        })
    }

    /// The human's list with the lanes' conversations in it (`#1494`): what `sessions list`, the
    /// TUI `/resume` picker and the dashboard sidebar read now that a conversation held on a phone
    /// is one a person can open. The origin is drawn as a badge rather than filtered out — `#509`
    /// hid these to keep a bot's traffic out of a person's list, and a conversation you had with
    /// your own bot is your traffic.
    pub fn list_all(&self) -> Result<Vec<SessionInfo>> {
        self.list_rows(false, true)
    }

    /// [`list_all`](Self::list_all) with the filed-away rows back in it, marked: the same pair
    /// `list`/`list_with_archived` makes for the human's list.
    pub fn list_all_with_archived(&self) -> Result<Vec<SessionInfo>> {
        self.list_rows(true, true)
    }

    /// Full-text search over the stored messages, newest first.
    ///
    /// Uses SQLite's FTS5 when the bundled library has it and `LIKE` when it does not — both are
    /// behind this one method, so callers never branch on it, and **both answer in the same order**:
    /// newest message first, ties broken by position. Which backend runs depends on how SQLite was
    /// compiled, and two installs must not disagree about what "the first 20 hits" means. FTS5
    /// matches on word boundaries, `LIKE` matches substrings; that difference is the price of the
    /// fallback, and it is one a searcher can see, unlike an arbitrary result order.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        self.search_with(query, limit, false)
    }

    /// [`search`](Self::search), with child conversations in the answer when `include_children`.
    ///
    /// The human's discovery results leave bots and flares out (`#509`, `#171`): a bot answering
    /// on a lane, or a flare reading a crate, writes to
    /// the same archive, and "search my transcripts" that returned someone else's conversation —
    /// one the searcher never had — would be a search that lies about who said it. The agent's
    /// `session_search` exposes the flag; nothing else has a reason to.
    pub fn search_with(
        &self,
        query: &str,
        limit: usize,
        include_children: bool,
    ) -> Result<Vec<SearchHit>> {
        self.search_scoped(query, limit, include_children, None)
    }

    /// [`search_with`](Self::search_with), with the hits restricted to one session.
    ///
    /// The filter lives in the query, not in a pass over a global top-N afterwards: a caller
    /// asking about one session gets that session's hits even when the rest of the archive
    /// fills every slot of a global page.
    pub fn search_in_session(
        &self,
        query: &str,
        limit: usize,
        include_children: bool,
        session: &str,
    ) -> Result<Vec<SearchHit>> {
        self.search_scoped(query, limit, include_children, Some(session))
    }

    fn search_scoped(
        &self,
        query: &str,
        limit: usize,
        include_children: bool,
        session: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 1000) as i64;
        self.with_db(|db| Self::search_in(db, q, limit, db.fts, include_children, session))
    }

    /// Search one backend's way.
    ///
    /// `use_fts = false` is the fallback a build without FTS5 takes. It is a parameter rather than
    /// a read of `db.fts` so the tests can hold the fallback to the same answers on a build that
    /// has FTS5 — the two must agree, because which one runs depends on how SQLite was compiled
    /// and nobody should get different results from two installs.
    fn search_in(
        db: &Db,
        q: &str,
        limit: i64,
        use_fts: bool,
        include_children: bool,
        session: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        let children = i64::from(include_children);
        let mut out = Vec::new();
        // The names first, because "the session I called X" is the strongest thing a search box
        // can be told: a session named `gateway restart loop` should answer to those words even
        // if nothing in its transcript ever used them together. A name hit points at `seq` 0 —
        // the name was made from the opening message, so that is where to read from — and says
        // `title` in the role column rather than pretending to be a message.
        let mut named = db.conn.prepare(
            "SELECT id, title, updated_ms FROM sessions
              WHERE title LIKE '%' || ?1 || '%' ESCAPE '\\'
                AND (?3 = 1 OR (origin NOT LIKE 'bot:%' AND origin NOT LIKE 'flare:%'))
                AND (?4 IS NULL OR id = ?4)
              ORDER BY pinned DESC, archived ASC, updated_ms DESC LIMIT ?2",
        )?;
        let rows = named.query_map(params![like_literal(q), limit, children, session], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (session_id, title, updated_ms) = row?;
            out.push(SearchHit {
                session_id,
                seq: 0,
                at_ms: updated_ms.max(0) as u64,
                role: "title".to_string(),
                snippet: title,
            });
        }

        // Own-tail rows are skipped, and a skipped row does not count toward `limit`, so the read
        // is wider than the answer. If even that page held nothing but the caller's own calls,
        // widen again rather than answer "no match" about a transcript that does match: the last
        // few searches must never be able to hide the archive (`#498`).
        let mut budget = limit.saturating_mul(4).max(limit + 8);
        loop {
            let (found, read) =
                Self::message_hits(db, q, limit, budget, use_fts, include_children, session)?;
            let room_to_widen = read >= budget && budget < OWN_TAIL_BUDGET_CAP;
            if !found.is_empty() || !room_to_widen {
                out.extend(found);
                break;
            }
            budget = (budget * 4).min(OWN_TAIL_BUDGET_CAP);
        }
        Ok(out)
    }

    /// Up to `limit` message hits, read out of `budget` matching rows, and how many rows were read
    /// — the caller widens the budget when a page turned out to hold nothing.
    ///
    /// `use_fts = false` is the fallback a build without FTS5 takes. It is a parameter rather than
    /// a read of `db.fts` so the tests can hold the fallback to the same answers on a build that
    /// has FTS5 — the two must agree, because which one runs depends on how SQLite was compiled
    /// and nobody should get different results from two installs.
    fn message_hits(
        db: &Db,
        q: &str,
        limit: i64,
        budget: i64,
        use_fts: bool,
        include_children: bool,
        session: Option<&str>,
    ) -> Result<(Vec<SearchHit>, i64)> {
        let children = i64::from(include_children);
        let mut found = Vec::new();
        let mut read = 0i64;
        if use_fts {
            // Every term quoted: a search box is not a place to raise a syntax error,
            // and doubled quotes are how FTS5 escapes one.
            let terms: Vec<String> = q
                .split_whitespace()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect();
            let mut stmt = db.conn.prepare(
                // Joined back to `messages` for one reason: the ordering. FTS5 has no clock, and
                // without an ORDER BY it answers in rowid order, so `LIMIT` would cut an arbitrary
                // slice rather than the newest one. `sessions` rides along for the other reason a
                // row is joined: a bot's conversation is not the human's discovery (`#509`).
                "SELECT f.session_id, f.seq, f.content
                 FROM messages_fts f
                 JOIN messages m ON m.session_id = f.session_id AND m.seq = f.seq
                 JOIN sessions s ON s.id = f.session_id
                 WHERE f.messages_fts MATCH ?1
                   AND (?3 = 1 OR (s.origin NOT LIKE 'bot:%' AND s.origin NOT LIKE 'flare:%'))
                   AND (?4 IS NULL OR f.session_id = ?4)
                 ORDER BY m.at_ms DESC, m.seq DESC
                 LIMIT ?2",
            )?;
            let rows =
                stmt.query_map(params![terms.join(" "), budget, children, session], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?;
            for row in rows {
                let (session_id, seq, content) = row?;
                read += 1;
                if is_own_tail(&db.conn, &session_id, seq)? {
                    continue;
                }
                if let Some(found_hit) = hit(&db.conn, session_id, seq, &content)? {
                    found.push(found_hit);
                    if found.len() as i64 >= limit {
                        break;
                    }
                }
            }
        } else {
            // `ESCAPE '\'` and an escaped literal: `%` and `_` mean themselves in a search box, so
            // `100%` finds the text `100%` and not everything containing `100`.
            let mut stmt = db.conn.prepare(
                "SELECT m.session_id, m.seq, m.body FROM messages m
                 JOIN sessions s ON s.id = m.session_id
                 WHERE m.body LIKE '%' || ?1 || '%' ESCAPE '\\'
                   AND (?3 = 1 OR (s.origin NOT LIKE 'bot:%' AND s.origin NOT LIKE 'flare:%'))
                   AND (?4 IS NULL OR m.session_id = ?4)
                 ORDER BY m.at_ms DESC, m.seq DESC LIMIT ?2",
            )?;
            let rows =
                stmt.query_map(params![like_literal(q), budget, children, session], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?;
            for row in rows {
                let (session_id, seq, body) = row?;
                read += 1;
                let message: Message = serde_json::from_str(&body)
                    .map_err(|e| Error::Session(format!("{session_id}:{seq}: {e}")))?;
                if is_own_tail(&db.conn, &session_id, seq)? {
                    continue;
                }
                if let Some(found_hit) = hit(&db.conn, session_id, seq, &searchable(&message))? {
                    found.push(found_hit);
                    if found.len() as i64 >= limit {
                        break;
                    }
                }
            }
        }
        Ok((found, read))
    }

    /// Whether full-text search is available, propagating store open/lock errors (`#3156`).
    pub fn try_has_fts(&self) -> Result<bool> {
        self.with_db(|db| Ok(db.fts))
    }

    /// Whether full-text search is available (the bundled library normally has it).
    pub fn has_fts(&self) -> bool {
        self.try_has_fts().unwrap_or(false)
    }
}

/// One search result: where the match is and enough text to recognise it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub session_id: String,
    /// Position in the session, so the caller can load around it.
    pub seq: usize,
    pub at_ms: u64,
    pub role: String,
    /// The matching message's text, trimmed to a readable length around the match.
    pub snippet: String,
}

/// One hit, or `None` when the message it points at is gone.
///
/// The FTS index can name a row the `messages` table no longer holds — an index written by a build
/// whose delete was two statements, or a crash inside one. That is a stale index entry, not a
/// failure of the query, so it is dropped rather than turned into an error that would take every
/// other hit with it.
fn hit(
    conn: &Connection,
    session_id: String,
    seq: i64,
    content: &str,
) -> Result<Option<SearchHit>> {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT at_ms, role FROM messages WHERE session_id = ?1 AND seq = ?2",
            params![session_id, seq],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some((at_ms, role)) = found else {
        return Ok(None);
    };
    Ok(Some(SearchHit {
        session_id,
        seq: seq.max(0) as usize,
        at_ms: at_ms.max(0) as u64,
        role,
        snippet: snippet(content, 160),
    }))
}

/// The tool whose own calls are never a search result.
///
/// `session_search` searches the archive it is writing to, so every call it makes adds a row the
/// next call finds: the top hit is always the search that just ran, the result set grows, and the
/// model spends a turn re-reading its own tail instead of the answer (`#498`). A call to it, and
/// the answer to one, are the only rows a search drops.
const OWN_TAIL_TOOL: &str = "session_search";

/// How far back to look for the assistant row that made a tool call. A transcript's calls and
/// their answers are adjacent; anything further is another turn's call and cannot be this row's.
const OWN_TAIL_LOOKBACK: i64 = 20;

/// The most rows one search will read to get past the caller's own calls. A page of 512 matching
/// rows that is *all* own tail is not a search problem any more; the answer is "no match".
const OWN_TAIL_BUDGET_CAP: i64 = 512;

/// Whether the row at `(session_id, seq)` is a call to [`OWN_TAIL_TOOL`], or the answer to one.
///
/// Both shapes are dropped: the call row is the `assistant` message carrying the `tool_calls`, and
/// the answer is the `tool` message whose `tool_call_id` names that call. A row we cannot parse is
/// not ours — a search is not the place to fail on a body this build no longer understands.
fn is_own_tail(conn: &Connection, session_id: &str, seq: i64) -> Result<bool> {
    let body: Option<String> = conn
        .query_row(
            "SELECT body FROM messages WHERE session_id = ?1 AND seq = ?2",
            params![session_id, seq],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some(body) = body else {
        return Ok(false);
    };
    let Ok(message) = serde_json::from_str::<Message>(&body) else {
        return Ok(false);
    };
    if message
        .tool_calls
        .iter()
        .any(|call| call.function.name == OWN_TAIL_TOOL)
    {
        return Ok(true);
    }
    let Some(answer_to) = message.tool_call_id.as_deref() else {
        return Ok(false);
    };
    let mut stmt = conn.prepare(
        "SELECT body FROM messages
          WHERE session_id = ?1 AND seq < ?2 AND role = 'assistant'
          ORDER BY seq DESC LIMIT ?3",
    )?;
    let rows = stmt.query_map(params![session_id, seq, OWN_TAIL_LOOKBACK], |r| {
        r.get::<_, String>(0)
    })?;
    for row in rows {
        let Ok(called) = serde_json::from_str::<Message>(&row?) else {
            continue;
        };
        if called
            .tool_calls
            .iter()
            .any(|call| call.id == answer_to && call.function.name == OWN_TAIL_TOOL)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A search string as a `LIKE` literal: `\`, `%` and `_` mean themselves in a search box, and the
/// query's `ESCAPE '\'` is what keeps them from being wildcards.
fn like_literal(q: &str) -> String {
    let mut out = String::with_capacity(q.len());
    for c in q.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The text a message contributes to search: its content plus any tool call arguments,
/// so `git_status`-style calls are findable by what they did.
fn searchable(message: &Message) -> String {
    // The picture's label and any description of it are part of what the session says, so a search
    // can find the turn by what was in the screenshot (`#362`).
    let mut out = message.text_with_pictures();
    for call in &message.tool_calls {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&call.function.name);
        out.push(' ');
        out.push_str(&call.function.arguments);
    }
    out
}

/// The columns [`SessionStore::flare_runs`] and [`SessionStore::flare_run`] both read, in the one
/// order they are selected: six columns, then the cost, in the same shape a session's row has.
fn run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FlareRunRow> {
    let started: i64 = r.get(6)?;
    Ok(FlareRunRow {
        id: r.get(0)?,
        task: r.get(1)?,
        state: r.get(2)?,
        routes: r
            .get::<_, String>(3)?
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        jobs: r.get::<_, i64>(4)?.max(0) as usize,
        parent: r.get(5)?,
        started_ms: started.max(0) as u64,
        finished_ms: r.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u64),
        prompt_tokens: r.get::<_, Option<i64>>(8)?.map(|v| v as u64),
        completion_tokens: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
        iterations: r.get::<_, Option<i64>>(10)?.unwrap_or(0).max(0) as usize,
    })
}

fn snippet(text: &str, max: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        return one;
    }
    one.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// The open database plus what it turned out to support.
///
/// Crate-visible so tests can act on the connection (forcing a write failure); nothing
/// outside this module uses it for anything else.
pub(crate) struct Db {
    pub(crate) conn: Connection,
    /// FTS5 is compiled in and the table exists; otherwise [`SessionStore::search`] falls
    /// back to `LIKE`.
    fts: bool,
}

impl Db {
    fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).map_err(|e| Error::io_write(dir, e))?;
        // Owner-only before the database exists. `-wal` and `-shm` are created by SQLite beside
        // the file with `0666 & ~umask`, and are never chmodded by it: a `0600` `sessions.db` in
        // a `0775` directory is a transcript everybody on the host can read, and the sidecar holds
        // every turn not yet checkpointed. The mode is applied on open as well as on create,
        // because a directory made by an older build (or by hand) is still `0775` now.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = dir.join(DB_FILE);
        let mut conn = Connection::open(&path).map_err(db_err(&path))?;
        // WAL: a reader (the dashboard, a `sessions list`) never blocks the CLI's writes.
        let _: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .map_err(db_err(&path))?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(db_err(&path))?;
        conn.execute_batch(SCHEMA).map_err(db_err(&path))?;
        // The sidecars exist once there has been a write, so this runs after the schema. The
        // directory already keeps them private; this is what keeps them private wherever the
        // files are copied to.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [
                path.clone(),
                path.with_extension("db-wal"),
                path.with_extension("db-shm"),
            ] {
                if f.exists() {
                    let _ = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        // `CREATE TABLE IF NOT EXISTS` does nothing to a table that already exists, so every
        // column added after the first release needs its own step here. Without it an older
        // `sessions.db` keeps opening and simply has no `pinned`, which shows up much later as
        // "no such column" on someone's real state directory.
        {
            // `#570`: one immediate transaction for the whole block. Every step used to commit on its
            // own, so two processes opening an old database could collide on `duplicate column name`,
            // and a crash between an ALTER and the `title_source` backfill left the column added with
            // no backfill — every pre-existing human title at rank 0, and the naming pass free to
            // relabel it. IMMEDIATE takes the write lock at BEGIN, so a second opener waits and then
            // sees the columns the first one added.
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err(&path))?;
            if !has_column(&tx, "sessions", "pinned").map_err(db_err(&path))? {
                tx.execute_batch(
                    "ALTER TABLE sessions ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
                )
                .map_err(db_err(&path))?;
            }
            // `#240`: an archive flag. The `DEFAULT 0` is the whole migration — every session that
            // existed before this column was in the list, and stays there.
            if !has_column(&tx, "sessions", "archived").map_err(db_err(&path))? {
                tx.execute_batch(
                    "ALTER TABLE sessions ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
                )
                .map_err(db_err(&path))?;
            }
            // `#344`: the last turn's numbers, as one JSON snapshot. Nullable on purpose — a session
            // that has never finished a turn has none, and "no record" must not look like a zero.
            // `#340`: who decided. `NULL` on a row written before the column existed is honest —
            // nobody recorded it — and `user` is what every answer through `eclipse approve` writes.
            if !has_column(&tx, "approvals", "by").map_err(db_err(&path))? {
                tx.execute_batch("ALTER TABLE approvals ADD COLUMN by TEXT")
                    .map_err(db_err(&path))?;
            }
            // `#3071`: which kind of row this is. Every row already in the table was a call asking
            // for an answer — the intent record is what `#2993` writes and it is deleted the moment
            // the call returns — so the default is the honest reading of what is there.
            if !has_column(&tx, "approvals", "kind").map_err(db_err(&path))? {
                tx.execute_batch(
                    "ALTER TABLE approvals ADD COLUMN kind TEXT NOT NULL DEFAULT 'question'",
                )
                .map_err(db_err(&path))?;
            }
            if !has_column(&tx, "sessions", "last_cost").map_err(db_err(&path))? {
                tx.execute_batch("ALTER TABLE sessions ADD COLUMN last_cost TEXT")
                    .map_err(db_err(&path))?;
            }
            // `title_source` says who wrote a title and `title_note` says what happened to the naming
            // attempt, which is also what stops a second one. Added as a pair: a database with one and
            // not the other would open and then fail on the first `NULL` it read.
            let title_source_added =
                !has_column(&tx, "sessions", "title_source").map_err(db_err(&path))?;
            if title_source_added {
                tx.execute_batch(
                    "ALTER TABLE sessions ADD COLUMN title_source TEXT;
                 ALTER TABLE sessions ADD COLUMN title_note TEXT;",
                )
                .map_err(db_err(&path))?;
            } else if !has_column(&tx, "sessions", "title_note").map_err(db_err(&path))? {
                tx.execute_batch("ALTER TABLE sessions ADD COLUMN title_note TEXT")
                    .map_err(db_err(&path))?;
            }
            // `#2431`: a child that stopped on its iteration budget answered with a summary. The
            // default keeps every row written before this column `0` — a child that really
            // finished.
            if !has_column(&tx, "child_runs", "partial").map_err(db_err(&path))? {
                tx.execute_batch(
                    "ALTER TABLE child_runs ADD COLUMN partial INTEGER NOT NULL DEFAULT 0",
                )
                .map_err(db_err(&path))?;
            }
            // `#2697`: the reasoning effort the turn actually sent on the wire. Nullable so
            // pre-existing rows read honestly as `None` (nothing recorded) rather than guessing
            // from `config.toml`.
            if !has_column(&tx, "turn_routes", "effort").map_err(db_err(&path))? {
                tx.execute_batch("ALTER TABLE turn_routes ADD COLUMN effort TEXT")
                    .map_err(db_err(&path))?;
            }
            // `#3000`: why a turn ran off the run's own route — `policy` for an `on_model_select`
            // hook, `fallback` for the router's own hop. Nullable: a row written before this
            // existed has no hop recorded, which is not the same thing as "it stayed put" for a
            // turn the reader cannot re-derive.
            if !has_column(&tx, "turn_routes", "hop_kind").map_err(db_err(&path))? {
                tx.execute_batch("ALTER TABLE turn_routes ADD COLUMN hop_kind TEXT")
                    .map_err(db_err(&path))?;
            }
            // `#2701`: how the session's newest turn ended, as one JSON snapshot — the same shape
            // and the same reason as `last_cost`: the verdict's fields will move, and a column per
            // counter is a migration per counter. Nullable on purpose, and absent reads as "no
            // verdict recorded", which is not the same thing as "the turn went wrong".
            if !has_column(&tx, "sessions", "last_verdict").map_err(db_err(&path))? {
                tx.execute_batch("ALTER TABLE sessions ADD COLUMN last_verdict TEXT")
                    .map_err(db_err(&path))?;
            }
            // `#2994`: which project a session belongs to. Additive and nullable — an old row
            // keeps `NULL`, and `NULL` matches every workspace (see `SessionStore::workspace_of`),
            // so no install looks empty after the upgrade and no row is rewritten to guess.
            if !has_column(&tx, "sessions", "workspace").map_err(db_err(&path))? {
                tx.execute_batch("ALTER TABLE sessions ADD COLUMN workspace TEXT")
                    .map_err(db_err(&path))?;
            }
            // `#3087`: whether a call was cancelled. `is_error` is a bool and held neither reading
            // for "stopped at a person's request", so a reloaded row painted a cancelled call as a
            // break. `DEFAULT 0` is the whole migration: every row written before this column is a
            // call that ran to its own end, and the reader falls back to the sentence for them.
            if !has_column(&tx, "tool_outcomes", "cancelled").map_err(db_err(&path))? {
                tx.execute_batch(
                    "ALTER TABLE tool_outcomes ADD COLUMN cancelled INTEGER NOT NULL DEFAULT 0",
                )
                .map_err(db_err(&path))?;
            }
            if title_source_added {
                // Every title that exists before this column came into being was typed by a person:
                // `rename` was the only thing that wrote one. Saying so once, here, is what keeps the
                // naming pass from relabelling somebody's session as machine-named.
                tx.execute_batch(
                    "UPDATE sessions SET title_source = 'user' WHERE title IS NOT NULL",
                )
                .map_err(db_err(&path))?;
            }

            tx.commit().map_err(db_err(&path))?;
        }

        let fts = match conn.execute_batch(FTS_SCHEMA) {
            Ok(()) => true,
            // A build without FTS5 is not an error: search falls back to LIKE.
            //
            // `#2342`: only *that* failure is not an error. A busy database past `busy_timeout`, a
            // read-only file or an I/O fault also fails here, and swallowed as `fts = false` the
            // handle would keep writing `messages` rows and skip every `messages_fts` one — a
            // shared index silently short of rows, with nothing said. Those propagate.
            Err(e) if fts5_missing(&e.to_string()) => false,
            Err(e) => return Err(db_err(&path)(e)),
        };

        let mut db = Self { conn, fts };
        let warnings = db.import_legacy(dir)?;
        for w in warnings {
            eprintln!("warning: {w}");
        }
        Ok(db)
    }

    /// Import every `<id>.jsonl` transcript that is not already in the database, once.
    ///
    /// The files are left exactly where they are: a database that turns out to be wrong
    /// must never be the reason someone's transcript is gone. Import is idempotent —
    /// a session id already present is skipped — so a deleted database re-imports cleanly.
    fn import_legacy(&mut self, dir: &Path) -> Result<Vec<String>> {
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::io(dir, e)),
        };
        let mut files: Vec<PathBuf> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                files.push(path);
            }
        }
        files.sort();
        let mut warnings = Vec::new();
        let tx = import_tx(&mut self.conn, dir)?;
        for path in files {
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if validate_id(id).is_err() {
                warnings.push(format!(
                    "{}: ignoring, not a valid session id",
                    path.display()
                ));
                continue;
            }
            let already: Option<i64> = tx
                .query_row("SELECT 1 FROM sessions WHERE id = ?1", params![id], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(db_err(&path))?;
            if already.is_some() {
                continue;
            }
            match read_legacy(&path) {
                Ok(legacy) => {
                    let first = legacy.records.first().map(|r| r.ts);
                    let last = legacy.records.last().map(|r| r.ts);
                    let mtime = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_millis() as u64);
                    let created = first.unwrap_or(mtime) as i64;
                    let updated = last.unwrap_or(mtime) as i64;
                    let preview = legacy.preview();
                    tx.execute(
                        "INSERT INTO sessions
                           (id, created_ms, updated_ms, title, preview, messages, origin)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'jsonl')",
                        params![
                            id,
                            created,
                            updated,
                            legacy.title,
                            preview,
                            legacy.records.len() as i64
                        ],
                    )
                    .map_err(db_err(&path))?;
                    for (i, rec) in legacy.records.iter().enumerate() {
                        let body = serde_json::to_string(&rec.message)
                            .map_err(|e| Error::Session(e.to_string()))?;
                        tx.execute(
                            "INSERT INTO messages (session_id, seq, at_ms, role, body)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![
                                id,
                                i as i64,
                                rec.ts as i64,
                                role_name(rec.message.role),
                                body
                            ],
                        )
                        .map_err(db_err(&path))?;
                        if self.fts {
                            tx.execute(
                                "INSERT INTO messages_fts (session_id, seq, content)
                                 VALUES (?1, ?2, ?3)",
                                params![id, i as i64, searchable(&rec.message)],
                            )
                            .map_err(db_err(&path))?;
                        }
                    }
                    if let Some(body) = legacy.memory {
                        // Stored as found: an unparseable sidecar is imported so that
                        // `memory()` can report it and `usable_memory()` can refuse it,
                        // rather than disappearing at import time.
                        tx.execute(
                            "INSERT OR REPLACE INTO memory (session_id, body) VALUES (?1, ?2)",
                            params![id, body],
                        )
                        .map_err(db_err(&path))?;
                    }
                    if let Some(w) = legacy.warning {
                        warnings.push(w);
                    }
                }
                Err(e) => {
                    // One unreadable transcript must not stop the import of the rest, and
                    // must not be deleted either.
                    warnings.push(format!("{}: not imported: {e}", path.display()));
                }
            }
        }
        tx.commit().map_err(db_err(dir))?;
        Ok(warnings)
    }
}

/// The database file inside the session directory.
const DB_FILE: &str = "sessions.db";

/// The file a store keeps its sessions in, under the directory it was given.
///
/// Public because a verb that only *counts* them must not open one: [`SessionStore::list`]
/// creates the directory, the database and its schema on first use, and a report is not a write.
pub fn db_path(dir: &Path) -> PathBuf {
    dir.join(DB_FILE)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
  id          TEXT PRIMARY KEY,
  created_ms  INTEGER NOT NULL,
  updated_ms  INTEGER NOT NULL,
  title       TEXT,
  preview     TEXT,
  messages    INTEGER NOT NULL DEFAULT 0,
  origin      TEXT NOT NULL DEFAULT 'native',
  pinned      INTEGER NOT NULL DEFAULT 0,
  archived    INTEGER NOT NULL DEFAULT 0,
  title_source TEXT,
  title_note  TEXT,
  last_cost   TEXT,
  last_verdict TEXT,
  workspace   TEXT
);
CREATE INDEX IF NOT EXISTS sessions_by_activity ON sessions(updated_ms DESC);
CREATE TABLE IF NOT EXISTS messages (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq        INTEGER NOT NULL,
  at_ms      INTEGER NOT NULL,
  role       TEXT NOT NULL,
  body       TEXT NOT NULL,
  PRIMARY KEY (session_id, seq)
);
CREATE TABLE IF NOT EXISTS memory (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  body       TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS approvals (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq        INTEGER NOT NULL,
  ord        INTEGER NOT NULL,
  call_id    TEXT NOT NULL,
  tool       TEXT NOT NULL,
  summary    TEXT NOT NULL,
  args       TEXT NOT NULL,
  decision   TEXT,
  decided_ms INTEGER,
  -- `#3071`: what kind of row this is. `question` (the default, and every row written before the
  -- column existed) is a call asking for an answer; `intent` is the record `#2993` writes for a
  -- call *before* it is dispatched, which is not asking anybody anything. Both have a NULL
  -- decision while undecided, so this is the only column that tells the two apart, and that
  -- difference is the whole of whether a session is waiting for a person.
  kind       TEXT NOT NULL DEFAULT 'question',
  PRIMARY KEY (session_id, seq, ord)
);
CREATE INDEX IF NOT EXISTS approvals_by_call ON approvals(session_id, call_id);
-- `#340`: who answered a call, and a log that outlives the row.
--
-- `approvals` is deliberately transient — `clear_call` deletes the row once the answer is in the
-- transcript, because a row left behind would let a resume replay a call that already ran. That
-- makes it the wrong place to ask what the model waved through last week, so the decider goes
-- on the row (who answered *this* waiting call) and every ruling is also appended here, where
-- nothing ever deletes it.
CREATE TABLE IF NOT EXISTS approval_log (
  session_id TEXT NOT NULL,
  at_ms      INTEGER NOT NULL,
  call_id    TEXT NOT NULL,
  tool       TEXT NOT NULL,
  summary    TEXT NOT NULL,
  decision   TEXT NOT NULL,
  by         TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS approval_log_by_session ON approval_log(session_id, at_ms);
-- `#447`: how a tool call ended, kept beside the message rather than inside it. A stored `tool`
-- message is the model's wire shape and carries no verdict, so a replayed row used to read the
-- mark off the text and call a failed `read_file` a ✓. The call id is the key the dashboard
-- already joins on.
CREATE TABLE IF NOT EXISTS tool_outcomes (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  call_id    TEXT NOT NULL,
  is_error   INTEGER NOT NULL,
  cancelled  INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (session_id, call_id)
);
-- `#2709`: the rows a call's change drew, kept beside the message and the verdict rather than
-- re-derived on every read. A `write_file` result carries neither the file nor what was there
-- first, so the only way to draw the call's diff was to ask the checkpoint store again — against
-- the file as it is *now*, which is a different question once a later call rewrote the same path,
-- and one `git diff` over the whole snapshot for every row (seconds per row on a large project).
-- The answer is a fact about the call, so it is written when the call happens. `rows` is the
-- JSON-encoded `Vec<diff::Row>` the call drew (`Change::encode`), not unified diff text; a session
-- recorded before this table answers with no rows and falls back.
CREATE TABLE IF NOT EXISTS tool_changes (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  call_id    TEXT NOT NULL,
  rows       TEXT NOT NULL,
  PRIMARY KEY (session_id, call_id)
);
-- `#3005`: a compact digest of a tool result, kept beside the message, the verdict and the change
-- rows. The prune (`crate::prune`) shortens old results, and a shortened result used to be only a
-- head-and-tail cut of the text; with a digest stored where the result was produced, the stub can
-- say what ran and how it went — the facts a later reader needs — rather than merely quoting the
-- first and last of it. A new table rather than a column, so an older `sessions.db` opens without
-- a migration step, and a session recorded before this build has no row and prunes exactly as it
-- did before.
CREATE TABLE IF NOT EXISTS tool_digests (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  call_id    TEXT NOT NULL,
  digest     TEXT NOT NULL,
  PRIMARY KEY (session_id, call_id)
);
-- `#172`: one standing goal per session, and every judgement made about it. A new table rather
-- than a column, so an older `sessions.db` opens without a migration step and a session that has
-- never had a goal keeps no row at all. The foreign key is the whole of `deleting a session
-- deletes its goal`.
CREATE TABLE IF NOT EXISTS goals (
  session_id  TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  text        TEXT NOT NULL,
  gate        TEXT,
  budget      INTEGER NOT NULL,
  turns       INTEGER NOT NULL DEFAULT 0,
  state       TEXT NOT NULL,
  note        TEXT,
  garbage     INTEGER NOT NULL DEFAULT 0,
  created_ms  INTEGER NOT NULL,
  updated_ms  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS goal_turns (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  turn       INTEGER NOT NULL,
  verdict    TEXT NOT NULL,
  why        TEXT,
  at_ms      INTEGER NOT NULL,
  PRIMARY KEY (session_id, turn)
);
-- `#657`: the plan — the steps of a job, in priority order, and which one is being done. Two
-- tables for the reason `goals` is two: a status change is then one row updated rather than a blob
-- rewritten, and `position` is the order the model wrote, which means nothing inside a blob and
-- everything to a list. The foreign key is the whole of `deleting a session deletes its plan`.
CREATE TABLE IF NOT EXISTS plans (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  revision   INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS plan_items (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  id         TEXT NOT NULL,
  content    TEXT NOT NULL,
  status     TEXT NOT NULL,
  parent     TEXT,
  position   INTEGER NOT NULL,
  PRIMARY KEY (session_id, id)
);
-- `#171`: a flare run and its N children. A run that cannot be listed after a restart is a run
-- that cannot be cancelled, so the ledger is a table rather than a field on the agent that
-- started it — and it is two tables because the run's cost is a sum over children that may have
-- failed, and a failed child's cost still happened.
CREATE TABLE IF NOT EXISTS flare_runs (
  id          TEXT PRIMARY KEY,
  task        TEXT NOT NULL,
  state       TEXT NOT NULL,
  routes      TEXT NOT NULL,
  jobs        INTEGER NOT NULL,
  parent      TEXT,
  started_ms  INTEGER NOT NULL,
  finished_ms INTEGER,
  prompt_tokens     INTEGER,
  completion_tokens INTEGER,
  iterations  INTEGER,
  cancel_requested INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS flare_runs_by_start ON flare_runs(started_ms DESC);
CREATE TABLE IF NOT EXISTS flare_jobs (
  run_id     TEXT NOT NULL REFERENCES flare_runs(id) ON DELETE CASCADE,
  n          INTEGER NOT NULL,
  route      TEXT NOT NULL,
  session_id TEXT,
  state      TEXT NOT NULL,
  prompt_tokens     INTEGER,
  completion_tokens INTEGER,
  iterations INTEGER,
  why        TEXT,
  PRIMARY KEY (run_id, n)
);

-- `#723`: the children a run *delegated*, in the shape `flare_jobs` keeps a flare's. The panel
-- above the composer lists them, the dashboard's `/api/sessions/<id>/children` reads the same
-- rows, and a child is one record with one state instead of a field that dies with the process
-- that started it. `n` is the order they finished in, which is the order they are read in.
CREATE TABLE IF NOT EXISTS child_runs (
  parent    TEXT NOT NULL,
  n         INTEGER NOT NULL,
  route     TEXT NOT NULL,
  session_id TEXT NOT NULL,
  prompt_tokens     INTEGER,
  completion_tokens INTEGER,
  iterations INTEGER NOT NULL DEFAULT 0,
  failed     INTEGER NOT NULL DEFAULT 0,
  -- `#2431`: the child stopped on its iteration budget with a summary rather than on a final
  -- answer. Neither done nor failed, so it is its own flag.
  partial    INTEGER NOT NULL DEFAULT 0,
  at_ms      INTEGER NOT NULL,
  PRIMARY KEY (parent, session_id)
);
CREATE INDEX IF NOT EXISTS child_runs_by_parent ON child_runs(parent, n);

-- `#1494`: where a conversation is pointed — `(bot, chat) → session id`. One row per conversation,
-- not per bot: a DM and every group the same bot answers are different conversations, which is the
-- key the standing grants already use (`(bot, chat, tool)`) for the same reason. No row means the
-- bot's own conversation, which is what `bot_session` answers, so an install that never resumes
-- anything behaves exactly as it did. The row is a *pointer*, never a copy: dropping it leaves the
-- transcript it named exactly where it was.
CREATE TABLE IF NOT EXISTS lane_pointers (
  bot     TEXT NOT NULL,
  chat    INTEGER NOT NULL,
  session TEXT NOT NULL,
  at_ms   INTEGER NOT NULL,
  PRIMARY KEY (bot, chat)
);

-- `#2426`: the route and model a *session* chose, which is where a `/model` pick belongs. A
-- session setting rather than a lane one: a pick follows the conversation that made it, a fresh
-- session has no row and so starts on the configuration's default, and the row outlives the
-- process that wrote it — which is the whole point, because the pick used to live in a `Mutex`
-- on a shared agent and vanished at the next gateway restart. No secret is ever written here:
-- a route *name* and a model *name* only, never `api_key`.
CREATE TABLE IF NOT EXISTS session_pins (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  route      TEXT,
  model      TEXT,
  at_ms      INTEGER NOT NULL
);

-- `#2697`: per-session reasoning effort overrides and explicit resets beside `session_pins`.
CREATE TABLE IF NOT EXISTS session_effort (
  session_id          TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  effort              TEXT,
  effort_at_ms        INTEGER,
  model_cleared_at_ms INTEGER
);

-- `#2425`: which route and model actually served each turn, append-only.
--
-- `sessions.last_cost` keeps the *last* turn's numbers and nothing else, so which model served
-- turn N was an inference from `window_tokens` and a wall-clock tok/s identity. This is the
-- answer as a row: the route in force when the turn started, the model that answered, who served
-- it (`primary`, or the fallback route a hop landed on), the turn's own token counts, and the
-- effort level the request actually sent.
CREATE TABLE IF NOT EXISTS turn_routes (
  session_id        TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  turn              INTEGER NOT NULL,
  at_ms             INTEGER NOT NULL,
  route             TEXT NOT NULL,
  model             TEXT NOT NULL,
  served_by         TEXT NOT NULL,
  prompt_tokens     INTEGER,
  completion_tokens INTEGER,
  cached_tokens     INTEGER,
  window_tokens     INTEGER,
  effort            TEXT,
  hop_kind          TEXT,
  PRIMARY KEY (session_id, turn, at_ms)
);
CREATE INDEX IF NOT EXISTS turn_routes_by_session ON turn_routes(session_id, turn);

-- `#2608`: route health that outlives a run.
--
-- `turn_routes` above records *which* route served each turn — that answers the past. This
-- answers the future: a route that failed is benched for a cooling-off window so the next run,
-- the next cron tick, the next flare does not pay the dead route's connect timeout again.
-- Keyed by route *name* (`default`, `pc1`, `ollama-cloud`), the same identity `[provider]
-- fallback` and `[[provider.route]] name` use and the same word `describe_hops` prints. No secret
-- is ever written here: a route name, a count, a timestamp and an error string.
CREATE TABLE IF NOT EXISTS route_health (
  route         TEXT PRIMARY KEY,
  fails         INTEGER NOT NULL DEFAULT 0,
  trips         INTEGER NOT NULL DEFAULT 0,
  open_until_ms INTEGER NOT NULL DEFAULT 0,
  terminal      INTEGER NOT NULL DEFAULT 0,
  last_error    TEXT,
  last_at_ms    INTEGER NOT NULL DEFAULT 0
);

-- `#3016`: the tags a session carries. Many per session, so its own table rather than a column
-- beside `session_pins`: a folder would have been one, and one label is a thing a session
-- outgrows. The primary key is the pair, so a tag added twice is one row and nothing has to
-- deduplicate on the way in. Rows are per session, so the cascade on `sessions` takes them.
CREATE TABLE IF NOT EXISTS session_tags (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  tag        TEXT NOT NULL,
  at_ms      INTEGER NOT NULL,
  PRIMARY KEY (session_id, tag)
);
CREATE INDEX IF NOT EXISTS session_tags_by_tag ON session_tags(tag);

-- Notices: the one feed where this install says something went wrong, or finished, without
-- being asked. A row is a fact made visible — a cron job that failed, a turn that died mid-tool —
-- and it is stored rather than derived, so every front reads the same wording and nothing has to
-- go looking in three stores to work out what happened.
--
-- `id` is the dedupe key, and it is the primary key on purpose: the same failure repeated is one
-- row with a raised `count` and a fresh `at_ms`, not a hundred rows nobody will read. `ack_ms` is
-- the read state: the row is the reader, there is nothing to synchronise.
CREATE TABLE IF NOT EXISTS notices (
  id       TEXT PRIMARY KEY,
  severity TEXT NOT NULL,
  source   TEXT NOT NULL,
  title    TEXT NOT NULL,
  body     TEXT NOT NULL DEFAULT '',
  link     TEXT,
  at_ms    INTEGER NOT NULL,
  ack_ms   INTEGER,
  count    INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS notices_by_time ON notices(at_ms DESC);
CREATE INDEX IF NOT EXISTS notices_by_ack ON notices(ack_ms);
";

/// A plain FTS5 table: the message rows themselves stay the source of truth, so a build
/// without FTS5 loses nothing but the index.
const FTS_SCHEMA: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
  session_id UNINDEXED,
  seq        UNINDEXED,
  content
);
";

/// Whether a failed [`FTS_SCHEMA`] means this SQLite simply has no FTS5 module — the one case
/// [`Db::open`] may answer with `fts = false` (`#2342`).
///
/// SQLite says exactly one thing when the module is absent, and it says it while *compiling* the
/// statement: `no such module: fts5`. Everything else that can fail there — `database is locked`
/// past the busy timeout, `attempt to write a readonly database`, a disk error — is a real fault
/// with the store, not a build without an index.
fn fts5_missing(message: &str) -> bool {
    message.contains("no such module: fts5")
}

fn db_err(path: &Path) -> impl Fn(rusqlite::Error) -> Error + '_ {
    move |e| Error::Session(format!("{}: {e}", path.display()))
}

/// The transaction [`Db::import_legacy`] runs in: `IMMEDIATE`, so the write lock is taken before
/// the first read rather than at the first `INSERT`.
///
/// `#1395`: a `DEFERRED` transaction reads under a snapshot and only asks for the write lock when
/// it inserts. In WAL mode that upgrade fails *instantly* with `SQLITE_BUSY` when another process
/// committed in between — the busy timeout is not consulted for a snapshot that can no longer be
/// extended — so two `Db::open` calls racing on the same state directory left the loser with a
/// failed open instead of a queued one. `IMMEDIATE` takes the lock up front, where the timeout does
/// apply.
fn import_tx<'c>(conn: &'c mut Connection, dir: &Path) -> Result<rusqlite::Transaction<'c>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err(dir))
}

/// Whether `table` already has `column`. Used by the migration steps above, which cannot lean
/// on `CREATE TABLE IF NOT EXISTS`: that clause says nothing at all about an existing table.
fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a legacy `.jsonl` file held.
struct Legacy {
    records: Vec<Record>,
    title: Option<String>,
    /// The memory sidecar verbatim; parse failures are reported by `memory()`, not here.
    memory: Option<String>,
    warning: Option<String>,
}

impl Legacy {
    fn preview(&self) -> Option<String> {
        self.records
            .iter()
            .find(|r| r.message.role == Role::User)
            .and_then(|r| r.message.content.as_deref())
            .map(|t| {
                let one_line: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
                one_line.chars().take(60).collect()
            })
    }
}

/// Read one legacy transcript, tolerating an interrupted final line.
///
/// Only an unterminated, unparseable *last* line is tolerated (a crash mid-append). A bad
/// line anywhere else means the file is not trustworthy, and importing part of it would
/// silently drop a message — so the whole file is refused and reported instead.
fn read_legacy(path: &Path) -> Result<Legacy> {
    let bytes = std::fs::read(path).map_err(|e| Error::io(path, e))?;
    let text = String::from_utf8_lossy(&bytes);
    let terminated = text.ends_with('\n');
    let lines: Vec<&str> = text.lines().collect();
    let mut records = Vec::new();
    let mut warning = None;
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Record>(line) {
            Ok(rec) => records.push(rec),
            Err(_) if i + 1 == lines.len() && !terminated => {
                warning = Some(format!(
                    "{}:{}: ignoring truncated trailing line ({} bytes)",
                    path.display(),
                    i + 1,
                    line.len()
                ));
            }
            Err(e) => return Err(Error::Session(format!("line {}: {e}", i + 1))),
        }
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let title = std::fs::read_to_string(dir.join(format!("{id}.meta.json")))
        .ok()
        .and_then(|t| serde_json::from_str::<Meta>(&t).ok())
        .map(|m| m.title);
    let memory = std::fs::read_to_string(dir.join(format!("{id}.memory.json")))
        .ok()
        .filter(|t| t.len() as u64 <= MAX_MEMORY_FILE_BYTES);
    Ok(Legacy {
        records,
        title,
        memory,
        warning,
    })
}

fn export_json(id: &str, title: Option<String>, records: &[Record]) -> Result<String> {
    let doc = serde_json::json!({
        "format": "eclipse-session/1",
        "id": id,
        "title": title,
        "messages": records,
    });
    let mut out = serde_json::to_string_pretty(&doc).map_err(|e| Error::Session(e.to_string()))?;
    out.push('\n');
    Ok(out)
}

/// Fence long enough that nothing inside `text` can close it early.
fn fenced(info: &str, text: &str) -> String {
    let (mut run, mut longest) = (0usize, 0usize);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    let nl = if text.ends_with('\n') { "" } else { "\n" };
    format!("{fence}{info}\n{text}{nl}{fence}\n")
}

fn export_markdown(id: &str, title: Option<&str>, records: &[Record]) -> String {
    use std::collections::HashMap;
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "# {}\n", title.unwrap_or(id).replace('\n', " "));
    let _ = writeln!(out, "- Session: `{id}`");
    let _ = writeln!(out, "- Messages: {}", records.len());
    if let Some(first) = records.first() {
        let _ = writeln!(out, "- Started: {} UTC", format_utc(first.ts));
    }
    out.push_str(
        "\n_The system prompt is not stored in sessions, so it is not part of this transcript._\n",
    );

    let mut tool_names: HashMap<&str, &str> = HashMap::new();
    for r in records {
        for c in &r.message.tool_calls {
            tool_names.insert(&c.id, &c.function.name);
        }
    }
    let mut answered: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for r in records {
        if let Some(id) = r.message.tool_call_id.as_deref() {
            answered.insert(id);
        }
    }

    for (i, r) in records.iter().enumerate() {
        let m = &r.message;
        let who = match m.role {
            Role::System => "System".to_string(),
            Role::User => "User".to_string(),
            Role::Assistant => "Assistant".to_string(),
            Role::Tool => {
                let name = m
                    .tool_call_id
                    .as_deref()
                    .and_then(|c| tool_names.get(c).copied())
                    .unwrap_or("unknown tool");
                format!("Tool result: {name}")
            }
        };
        let _ = writeln!(out, "\n## {}. {who} ({} UTC)\n", i + 1, format_utc(r.ts));
        match m.role {
            Role::Tool => out.push_str(&fenced("", &m.text_with_pictures())),
            _ => {
                let text = m.text_with_pictures();
                if !text.is_empty() {
                    out.push_str(&text);
                    out.push('\n');
                }
            }
        }
        for c in &m.tool_calls {
            let args = &c.function.arguments;
            let _ = writeln!(
                out,
                "\n**Tool call** `{}` (id `{}`){}\n",
                c.function.name.replace('`', "'"),
                c.id.replace('`', "'"),
                if answered.contains(c.id.as_str()) {
                    ""
                } else {
                    " - no result recorded"
                }
            );
            match serde_json::from_str::<serde_json::Value>(args) {
                Ok(v) => out.push_str(&fenced(
                    "json",
                    &serde_json::to_string_pretty(&v).unwrap_or_else(|_| args.clone()),
                )),
                Err(_) => out.push_str(&fenced("", args)),
            }
        }
    }
    out
}

/// Format unix milliseconds as `YYYY-MM-DD HH:MM` (UTC).
pub fn format_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{FunctionCall, ToolCall};

    fn store(dir: &Path) -> SessionStore {
        SessionStore::new(dir.join("sessions"))
    }

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    /// A session with one of each interesting message shape.
    fn transcript(store: &SessionStore, id: &str) {
        store.append(id, &Message::user("hello there")).unwrap();
        store
            .append(
                id,
                &Message::assistant_tool_calls(
                    Some("let me look".into()),
                    vec![call("c1", "read_file", r#"{"path":"a.txt"}"#)],
                ),
            )
            .unwrap();
        store
            .append(id, &Message::tool_result("c1", "file contents"))
            .unwrap();
        store.append(id, &Message::assistant("done")).unwrap();
    }

    /// `#2525`: a page from the end of a transcript, and the page above it, both bounded in SQL and
    /// both oldest-first; `has_records_before` is the cursor's answer for whether another page
    /// exists.
    #[test]
    fn a_transcript_page_reads_the_newest_rows_and_the_page_before_them() {
        let dir = tempfile::tempdir().unwrap();
        let st = store(dir.path());
        for i in 0..5 {
            st.append("s1", &Message::user(format!("m{i}"))).unwrap();
        }
        let tail = st.load_records_page("s1", None, 2).unwrap();
        let tail: Vec<(u64, String)> = tail
            .into_iter()
            .map(|r| {
                (
                    r.message.seq.unwrap(),
                    r.message.content.unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            tail,
            vec![(3, "m3".into()), (4, "m4".into())],
            "the first page is the last two rows, oldest first"
        );
        assert!(st.has_records_before("s1", 3).unwrap());
        assert!(!st.has_records_before("s1", 0).unwrap());

        let older = st.load_records_page("s1", Some(3), 2).unwrap();
        let older: Vec<u64> = older.iter().map(|r| r.message.seq.unwrap()).collect();
        assert_eq!(older, vec![1, 2], "the page above the window");
        assert!(st.has_records_before("s1", 1).unwrap());

        let oldest = st.load_records_page("s1", Some(1), 2).unwrap();
        let oldest: Vec<u64> = oldest.iter().map(|r| r.message.seq.unwrap()).collect();
        assert_eq!(oldest, vec![0]);
        assert!(!st.has_records_before("s1", 0).unwrap());
        assert!(st.load_records_page("nope", None, 2).is_err());
    }

    /// `#1495`: a refused `-s` names the row it probably meant. The tail is what the header draws,
    /// so it is the shape an id comes back in; the millisecond prefix is what survives an id
    /// retyped from memory; the title is what survives when the id is gone entirely.
    #[test]
    fn a_mistyped_id_finds_the_row_it_meant() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let real = "1796939987426-1677740-6";
        transcript(&store, real);
        store
            .rename(real, "Telegram session response times")
            .unwrap();
        transcript(&store, "1796000000000-4242-0");

        // What `short_session` draws: the last eight characters, typed back.
        let found = store.nearest("…677740-6").unwrap().expect("the tail");
        assert_eq!(found.id, real);

        // The millisecond stamp, with the middle of the id invented.
        let found = store
            .nearest("1796939987426-9-9")
            .unwrap()
            .expect("the prefix");
        assert_eq!(found.id, real);

        // A word from the title, for an id nobody wrote down.
        let found = store.nearest("response times").unwrap().expect("the title");
        assert_eq!(found.id, real);

        // A word that matches nothing is still nothing, rather than the newest row.
        assert!(store.nearest("no-such-session").unwrap().is_none());
        assert!(store.nearest("   ").unwrap().is_none());
    }

    /// `#447`: the verdict a replayed row draws, kept beside the message rather than inside it. A
    /// second write of the same call is the same write — the table is keyed by the call id — and a
    /// call nobody recorded simply has no mark.
    #[test]
    fn a_tool_outcome_is_recorded_beside_the_call_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let id = store.new_id();
        store.append(&id, &Message::user("read it")).unwrap();
        assert!(
            store.tool_outcomes(&id).unwrap().is_empty(),
            "nothing recorded is an empty map, not an error"
        );

        store.set_tool_outcome(&id, "c1", true).unwrap();
        store.set_tool_outcome(&id, "c2", false).unwrap();
        store.set_tool_outcome(&id, "c1", true).unwrap();

        let marks = store.tool_outcomes(&id).unwrap();
        assert_eq!(
            marks.len(),
            2,
            "the second write is the same write: {marks:?}"
        );
        assert_eq!(marks.get("c1"), Some(&true));
        assert_eq!(marks.get("c2"), Some(&false));
    }

    /// `#3087`: the cancelled column round-trips beside the verdict, and a row written before the
    /// column existed still reads as cancelled off the sentence the cancel path writes — the
    /// anchored-prefix fallback, which is what makes an older session's reloaded row agree with
    /// the live one it was drawn from.
    #[test]
    fn a_cancelled_call_is_recorded_in_its_own_column_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let id = store.new_id();
        store.append(&id, &Message::user("run two")).unwrap();
        assert!(
            store.cancelled_calls(&id).unwrap().is_empty(),
            "nothing recorded is an empty set, not an error"
        );

        store.set_tool_outcome_cancelled(&id, "a").unwrap();
        store.set_tool_outcome(&id, "b", false).unwrap();
        let cancelled = store.cancelled_calls(&id).unwrap();
        assert!(cancelled.contains("a"), "the stopped call is in the set");
        assert!(!cancelled.contains("b"), "its sibling is not");
        // And it is not an error: a cancelled call did not break, so `is_error` stays false.
        let marks = store.tool_outcomes(&id).unwrap();
        assert_eq!(marks.get("a"), Some(&false), "not a failure");
        assert_eq!(marks.get("b"), Some(&false));

        // Rewriting the same call as an ordinary outcome clears the column — the last write wins,
        // exactly as `is_error` does, so a resumed call that then failed is not stuck cancelled.
        store.set_tool_outcome(&id, "a", true).unwrap();
        assert!(
            !store.cancelled_calls(&id).unwrap().contains("a"),
            "an ordinary outcome replaces the cancelled flag"
        );

        // The fallback: a session written by a build before the column existed. Its row has no
        // cancelled flag, and the sentence is the only record left.
        let said = crate::cancel::cancelled_sentence(
            crate::cancel::Who::User,
            crate::cancel::Phase::InFlight,
        );
        assert!(
            crate::cancel::is_cancelled_sentence(&said),
            "a pre-column row is recognised off its own sentence"
        );
    }

    /// `#3005`: a digest written beside a call is read back, keyed by the same call id the verdict
    /// uses, and a second write for one call is that same write. A session with none answers an
    /// empty map rather than an error, which is what lets a session from before this build prune
    /// the way it always did.
    #[test]
    fn a_tool_digest_is_recorded_beside_the_call_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let id = store.new_id();
        store.append(&id, &Message::user("read it")).unwrap();
        assert!(
            store.tool_digests(&id).unwrap().is_empty(),
            "nothing recorded is an empty map, not an error"
        );

        store
            .set_tool_digest(&id, "c1", "Read notes.md — 120 lines")
            .unwrap();
        store
            .set_tool_digest(&id, "c1", "Read notes.md — 121 lines")
            .unwrap();

        let digests = store.tool_digests(&id).unwrap();
        assert_eq!(digests.len(), 1, "the second write is the same write");
        assert_eq!(
            digests.get("c1").map(String::as_str),
            Some("Read notes.md — 121 lines"),
            "{digests:?}"
        );
    }

    /// Insert a session directly, so age-based pruning can be tested without waiting.
    fn seed(store: &SessionStore, id: &str, updated_ms: u64) {
        store
            .with_db(|db| {
                db.conn.execute(
                    "INSERT INTO sessions (id, created_ms, updated_ms, title, preview, messages, origin)
                     VALUES (?1, ?2, ?2, NULL, 'seeded', 1, 'native')",
                    params![id, updated_ms as i64],
                )?;
                Ok(())
            })
            .unwrap();
    }

    fn legacy_file(dir: &Path, id: &str, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        std::fs::write(&path, body).unwrap();
        path
    }

    fn line(m: &Message, ts: u64) -> String {
        let rec = Record {
            ts,
            message: m.clone(),
        };
        format!("{}\n", serde_json::to_string(&rec).unwrap())
    }

    #[test]
    fn append_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        assert!(!store.exists(&id), "a store knows only what was written");
        transcript(&store, &id);
        assert!(store.exists(&id));

        let messages = store.load(&id).unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0], Message::user("hello there"));
        assert_eq!(messages[1].tool_calls.len(), 1);
        assert_eq!(messages[1].tool_calls[0].function.name, "read_file");
        assert_eq!(messages[1].content.as_deref(), Some("let me look"));
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(messages[2].content.as_deref(), Some("file contents"));
        assert_eq!(messages[3], Message::assistant("done"));
    }

    /// `#2192`: `exists` answers a yes/no for a caller that is only printing one, so it keeps
    /// swallowing the error — but a caller about to *write* used to get the same `false`, and
    /// reported a store that would not open (or a lock timeout) as `no such session`. The internal
    /// probe keeps the failure, and `point_lane` / `save_memory` hand it back as it is.
    #[test]
    fn a_store_that_cannot_open_is_not_an_absent_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        // A regular file where the store's directory belongs: opening the database cannot work.
        std::fs::write(&root, b"not a directory").unwrap();
        let store = SessionStore::new(root);

        assert!(
            !store.exists("abc"),
            "the yes/no probe still answers yes/no"
        );
        let err = store.try_exists("abc").unwrap_err().to_string();
        assert!(
            !err.contains("no such session"),
            "the store failure is not a missing row: {err}"
        );

        let err = store.point_lane("bot", 1, "abc").unwrap_err().to_string();
        assert!(
            !err.contains("no such session"),
            "point_lane surfaces the store failure instead of inventing a missing session: {err}"
        );
        let err = store
            .save_memory("abc", &memory("a handoff", 1, 2))
            .unwrap_err()
            .to_string();
        assert!(
            !err.contains("no such session"),
            "save_memory does the same: {err}"
        );

        // `#2267`: `delete` and `records` — and so `load` and `export`, which read through it —
        // asked the yes/no probe, so the same store failure came back as an id that never was.
        let err = store.delete("abc").unwrap_err().to_string();
        assert!(
            !err.contains("no such session"),
            "delete surfaces the store failure instead of inventing a missing session: {err}"
        );
        let err = store.load_records("abc").unwrap_err().to_string();
        assert!(
            !err.contains("no such session"),
            "records does the same for a reader: {err}"
        );
        let err = store.load("abc").unwrap_err().to_string();
        assert!(
            !err.contains("no such session"),
            "and load, which reads through records: {err}"
        );
        let err = store
            .export("abc", ExportFormat::Json)
            .unwrap_err()
            .to_string();
        assert!(!err.contains("no such session"), "and export: {err}");
    }

    #[test]
    fn every_message_is_one_row_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let records = store.load_records(&id).unwrap();
        let seqs: Vec<usize> = store
            .with_db(|db| {
                let mut stmt = db
                    .conn
                    .prepare("SELECT seq FROM messages WHERE session_id = ?1 ORDER BY seq")?;
                let rows = stmt.query_map(params![id], |r| r.get::<_, i64>(0))?;
                Ok(rows
                    .collect::<std::result::Result<Vec<_>, _>>()?
                    .into_iter()
                    .map(|s| s as usize)
                    .collect())
            })
            .unwrap();
        assert_eq!(seqs, [0, 1, 2, 3], "sequence numbers are dense and ordered");
        assert_eq!(records.len(), 4);
        assert!(
            records.windows(2).all(|w| w[0].ts <= w[1].ts),
            "timestamps do not run backwards"
        );
    }

    #[test]
    fn data_survives_a_new_store_handle() {
        let dir = tempfile::tempdir().unwrap();
        let id;
        {
            let first = store(dir.path());
            id = first.new_id();
            transcript(&first, &id);
            first.rename(&id, "kept title").unwrap();
        }
        let second = store(dir.path());
        assert_eq!(second.load(&id).unwrap().len(), 4);
        assert_eq!(second.title(&id).unwrap().as_deref(), Some("kept title"));
    }

    #[test]
    fn list_orders_newest_first_with_preview() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let a = store.new_id();
        store
            .append(&a, &Message::user("the older question"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = store.new_id();
        store
            .append(&b, &Message::user("the newer question"))
            .unwrap();

        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, b, "newest first");
        assert_eq!(list[0].preview, "the newer question");
        assert_eq!(list[0].messages, 1);
        assert_eq!(list[1].id, a);
        assert_eq!(list[0].label(), "the newer question");
    }

    #[test]
    fn the_preview_is_the_first_user_message_not_the_latest() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store.append(&id, &Message::user("first thing")).unwrap();
        store.append(&id, &Message::user("second thing")).unwrap();
        let info = store.list().unwrap().into_iter().next().unwrap();
        assert_eq!(info.preview, "first thing");
        assert_eq!(info.messages, 2);
    }

    #[test]
    fn prune_candidates_by_age_and_count() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = 1_700_000_000_000u64;
        let day = 86_400_000u64;
        seed(&store, "old", now - 10 * day);
        seed(&store, "mid", now - 2 * day);
        seed(&store, "new", now - day / 24);

        assert_eq!(
            store.prune_candidates(3, 0, now, false).unwrap().candidates,
            ["old"],
            "older than three days"
        );
        assert_eq!(
            store.prune_candidates(0, 2, now, false).unwrap().candidates,
            ["old"],
            "all but the newest two"
        );
        let both = store.prune_candidates(3, 10, now, false).unwrap();
        assert_eq!(
            both.candidates,
            ["old"],
            "a session selected by either rule is pruned once"
        );
        assert!(store
            .prune_candidates(0, 0, now, false)
            .unwrap()
            .candidates
            .is_empty());
    }

    #[test]
    fn a_pinned_session_sorts_first_and_is_never_a_prune_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = 1_700_000_000_000u64;
        seed(&store, "oldest", now - 10 * 86_400_000);
        seed(&store, "newest", now - 86_400_000);

        store.set_pinned("oldest", true).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list[0].id, "oldest", "pinned first, whatever the age");
        assert!(list[0].pinned);
        assert!(!list[1].pinned);

        // The age rule would take it; the pin keeps it and says so.
        let plan = store.prune_candidates(7, 0, now, false).unwrap();
        assert!(plan.candidates.is_empty(), "{:?}", plan.candidates);
        assert_eq!(plan.pinned_kept, 1);

        // And the unattended path agrees with the manual one.
        let outcome = store.auto_prune(7, 0, now, None).unwrap();
        assert_eq!(outcome, AutoPrune::Nothing);
        assert!(store.exists("oldest"));

        store.set_pinned("oldest", false).unwrap();
        assert_eq!(
            store.prune_candidates(7, 0, now, false).unwrap().candidates,
            ["oldest"]
        );
        assert!(!store.list().unwrap()[0].pinned, "unpinning is not sticky");
    }

    /// `#240`: archiving is not a soft delete. The session leaves the list and stays everywhere
    /// else — the search, the detail, the transcript — and a prune leaves it alone until it is
    /// told to take it.
    #[test]
    fn an_archived_session_leaves_the_list_and_stays_in_the_search() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = 1_700_000_000_000u64;
        seed(&store, "kept", now - 86_400_000);
        seed(&store, "filed", now - 10 * 86_400_000);
        store.rename("filed", "the nginx migration").unwrap();
        store
            .append("filed", &Message::user("the zfs pool was rebuilt"))
            .unwrap();
        // Writing a message makes a row the newest one; put it back where the policy will find
        // it, so this test is about the flag and not about the clock.
        store
            .with_db(|db| {
                db.conn.execute(
                    "UPDATE sessions SET updated_ms = ?2 WHERE id = ?1",
                    params!["filed", (now - 10 * 86_400_000) as i64],
                )?;
                Ok(())
            })
            .unwrap();

        store.set_archived("filed", true).unwrap();

        // Out of the list a person reads, in the one that says what happened to every row.
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "kept");
        let all = store.list_with_archived().unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().find(|s| s.id == "filed").unwrap().archived);
        assert!(!all.iter().find(|s| s.id == "kept").unwrap().archived);

        // Still found, by its name and by what was said in it — that is the difference between
        // an archive and a delete.
        assert!(
            store
                .search("nginx", 20)
                .unwrap()
                .iter()
                .any(|h| h.session_id == "filed"),
            "a name hit survives archiving"
        );
        assert!(
            store
                .search("zfs", 20)
                .unwrap()
                .iter()
                .any(|h| h.session_id == "filed"),
            "a message hit survives archiving"
        );
        assert_eq!(
            store.load("filed").unwrap().len(),
            1,
            "the transcript is there"
        );

        // A prune leaves it alone and counts it, and the flag is what changes the answer.
        let plan = store.prune_candidates(7, 0, now, false).unwrap();
        assert!(plan.candidates.is_empty(), "{:?}", plan.candidates);
        assert_eq!(plan.archived_kept, 1);
        assert_eq!(
            plan.pinned_kept, 0,
            "counted apart, so the sentence can differ"
        );
        assert_eq!(
            store.prune_candidates(7, 0, now, true).unwrap().candidates,
            ["filed"]
        );
        // The unattended path has no way to be given the flag, so it never takes one.
        assert_eq!(
            store.auto_prune(7, 0, now, None).unwrap(),
            AutoPrune::Nothing
        );

        // And unarchiving is the same write in the other direction.
        store.set_archived("filed", false).unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
        assert!(matches!(
            store.set_archived("nope", true),
            Err(Error::Session(_))
        ));
    }

    /// The archive flag on a row that was written before it existed: the column arrives with a
    /// default, so an old row is in the list and nothing has to be backfilled.
    #[test]
    fn a_database_from_before_archiving_gains_the_column_in_place() {
        let dir = tempfile::tempdir().unwrap();
        {
            let dir = dir.path().join("sessions");
            std::fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join(DB_FILE)).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
                   title TEXT, preview TEXT, messages INTEGER NOT NULL DEFAULT 0,
                   origin TEXT NOT NULL DEFAULT 'native');
                 INSERT INTO sessions (id, created_ms, updated_ms, preview, messages, origin)
                   VALUES ('s1', 1, 2, 'an old session', 1, 'native');",
            )
            .unwrap();
        }
        let store = store(dir.path());
        let list = store.list().unwrap();
        assert_eq!(
            list.len(),
            1,
            "the old row is in the list, not archived by omission"
        );
        assert!(!list[0].archived);
        store.set_archived("s1", true).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(store.list_with_archived().unwrap()[0].archived);
    }

    #[test]
    fn a_database_from_before_pinning_gains_the_column_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let id;
        {
            // The schema as it was released, written by hand so the test does not depend on
            // this build's `SCHEMA` continuing to be the old one.
            let dir = dir.path().join("sessions");
            std::fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join(DB_FILE)).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
                   title TEXT, preview TEXT, messages INTEGER NOT NULL DEFAULT 0,
                   origin TEXT NOT NULL DEFAULT 'native');
                 INSERT INTO sessions (id, created_ms, updated_ms, preview, messages, origin)
                   VALUES ('s1', 1, 2, 'an old session', 1, 'native');",
            )
            .unwrap();
            id = "s1".to_string();
        }
        let store = store(dir.path());
        let list = store.list().unwrap();
        assert_eq!(list.len(), 1, "the old row still reads");
        assert_eq!(list[0].id, id);
        assert!(!list[0].pinned, "an old row is not pinned");
        store.set_pinned(&id, true).unwrap();
        assert!(store.list().unwrap()[0].pinned);
        assert_eq!(
            store
                .prune_candidates(0, 1, 1_700_000_000_000, false)
                .unwrap(),
            PrunePlan::default(),
            "one session, newest one kept"
        );
    }

    #[test]
    fn a_database_from_before_the_cost_record_gains_the_column_in_place() {
        let dir = tempfile::tempdir().unwrap();
        {
            let dir = dir.path().join("sessions");
            std::fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join(DB_FILE)).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
                   title TEXT, preview TEXT, messages INTEGER NOT NULL DEFAULT 0,
                   origin TEXT NOT NULL DEFAULT 'native');
                 INSERT INTO sessions (id, created_ms, updated_ms, preview, messages, origin)
                   VALUES ('s1', 1, 2, 'an old session', 1, 'native');",
            )
            .unwrap();
        }
        let store = store(dir.path());
        assert!(
            store.last_cost("s1").unwrap().is_none(),
            "an old row has no turn behind it, and no record is not a zero"
        );
        let prompt = 1_234_u64;
        let cost = TurnCost {
            at_ms: 7,
            ctx: "ctx 1.2K/8K ░░░░░░░░░░│░ 15%".to_string(),
            prompt_tokens: Some(prompt),
            ..TurnCost::default()
        };
        store.set_last_cost("s1", &cost).unwrap();
        assert_eq!(store.last_cost("s1").unwrap(), Some(cost));
    }

    /// The row a person reads says what a session cost, and says it after the page that paid for
    /// it is gone (#344). The listing is where it has to arrive: opening a session costs no
    /// request of its own, so the sidebar's row and the stats row cannot describe one session
    /// differently.
    #[test]
    fn a_turn_writes_its_cost_and_the_listing_reads_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        assert!(
            store.list().unwrap()[0].cost.is_none(),
            "a session with no finished turn has nothing to say about one"
        );
        let prompt = 30_000_u64;
        let cached = 28_000_u64;
        let cost = TurnCost {
            at_ms: 1_700_000_000_000,
            ctx: "ctx 30K/262K ██░░░░░░░░│░ 11%".to_string(),
            prompt_tokens: Some(prompt),
            completion_tokens: Some(400),
            cached_tokens: Some(cached),
            ttft_ms: Some(800),
            latency_ms: Some(13_000),
            tokens_per_sec: Some(63.0),
            window_tokens: Some(262_144),
        };
        store.set_last_cost(&id, &cost).unwrap();
        let listed = &store.list().unwrap()[0];
        assert_eq!(listed.cost.as_ref(), Some(&cost));
        let ctx = listed
            .cost
            .as_ref()
            .map(|c| c.ctx.as_str())
            .unwrap_or_default();
        assert!(
            ctx.contains("262K"),
            "the denominator the listing carries is the one that turn ran against: {ctx:?}"
        );
    }

    /// `#2701`: a settled turn's verdict round-trips through the store, and the *listing* reads
    /// it back — the sidebar row is where a person sees that a session went wrong without opening
    /// it, which is the whole point of the field.
    #[test]
    fn a_settled_turn_writes_its_verdict_and_the_listing_reads_it_back() {
        use crate::verdict::{Ended, Kind, TurnVerdict};
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        assert!(
            store.last_verdict(&id).unwrap().is_none(),
            "a session with no settled turn has no verdict to report"
        );

        let verdict = TurnVerdict::of(Ended::Answered, 1_700_000_000_000, None, None);
        store.set_last_verdict(&id, &verdict).unwrap();
        assert_eq!(store.last_verdict(&id).unwrap(), Some(verdict.clone()));

        let listed = &store.list().unwrap()[0];
        assert_eq!(
            listed.verdict.as_ref(),
            Some(&verdict),
            "the row a person clicks already knows how that turn ended"
        );

        // And an interrupted turn — the dropped-stream shape — survives the same round trip as
        // the word it was stored under, not as a re-derived guess.
        let mut asking = Message::assistant("");
        asking.tool_calls.push(call("c9", "shell", "{}"));
        let interrupted = TurnVerdict::of(Ended::Cancelled, 1_700_000_009_000, Some(&asking), None);
        store.set_last_verdict(&id, &interrupted).unwrap();
        let read = store.last_verdict(&id).unwrap().unwrap();
        assert_eq!(read.kind, Kind::Interrupted);
        assert_eq!(read.kind.as_str(), "interrupted");
    }

    /// `#2803`: a settled verdict is a fact with a time on it. An older one replayed over a newer
    /// one leaves the newer one standing, and a write naming a session that is not there is an
    /// error rather than a silent `Ok(())`.
    #[test]
    fn an_older_verdict_does_not_overwrite_a_newer_one_and_a_missing_session_is_refused() {
        use crate::verdict::{Ended, Kind, TurnVerdict};
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);

        let newer = TurnVerdict::of(Ended::Failed, 2_000, None, Some("it died".into()));
        store.set_last_verdict(&id, &newer).unwrap();
        let older = TurnVerdict::of(Ended::Answered, 1_000, None, None);
        store.set_last_verdict(&id, &older).unwrap();
        let read = store.last_verdict(&id).unwrap().unwrap();
        assert_eq!(read.at_ms, 2_000, "the newer verdict stands");
        assert_eq!(read.kind, Kind::Failed);

        // A later one still lands — the guard is on going backwards, not on writing at all.
        store
            .set_last_verdict(&id, &TurnVerdict::of(Ended::Answered, 3_000, None, None))
            .unwrap();
        assert_eq!(
            store.last_verdict(&id).unwrap().unwrap().kind,
            Kind::Answered
        );

        // And a session that is not there: `set_pinned` and `set_archived` refuse it the same way.
        let err = store
            .set_last_verdict("no-such-session", &older)
            .expect_err("a verdict for a session that is not there is not a success");
        assert!(
            err.to_string().contains("no such session"),
            "the refusal names the missing session: {err}"
        );
    }

    /// `#2701` follow-on: notices live in the store, deduplicated by id, and the feed reads them
    /// back in the order a person scans it. This is the whole contract of the table in one test.
    #[test]
    fn a_notice_round_trips_dedupes_by_id_and_reads_back_in_feed_order() {
        use crate::notice::{Link, Notice, Severity, SOURCE_CRON};
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        assert!(
            store.notices().unwrap().is_empty(),
            "a store that never raised a notice has none to show"
        );

        let first = Notice::new(
            "cron:job-a",
            Severity::Bad,
            SOURCE_CRON,
            "job-a failed",
            2_000,
        )
        .with_body("exit 1")
        .with_link(Link::Cron {
            job: "job-a".into(),
        });
        store.raise_notices(vec![first.clone()]).unwrap();
        assert_eq!(store.notices().unwrap(), vec![first.clone()]);

        // The same failure again, later: one row, count 2, the newer moment.
        let again = Notice::new(
            "cron:job-a",
            Severity::Bad,
            SOURCE_CRON,
            "job-a failed",
            3_000,
        )
        .with_body("exit 1")
        .with_link(Link::Cron {
            job: "job-a".into(),
        });
        store.raise_notices(vec![again.clone()]).unwrap();
        let feed = store.notices().unwrap();
        assert_eq!(feed.len(), 1, "one id is one row");
        assert_eq!(feed[0].count, 2);
        assert_eq!(feed[0].at_ms, 3_000);

        // An ack sticks, and the notice stops being news — but the row is still there to read.
        assert!(store.ack_notice("cron:job-a").unwrap());
        let acked = store.notices().unwrap();
        assert!(acked[0].ack_ms.is_some());
        assert_eq!(crate::notice::unread(&acked), 0);

        // Raised once more after being read: unread again, count 3.
        let third = Notice::new(
            "cron:job-a",
            Severity::Bad,
            SOURCE_CRON,
            "job-a failed",
            4_000,
        );
        store.raise_notices(vec![third]).unwrap();
        let feed = store.notices().unwrap();
        assert_eq!(feed[0].count, 3);
        assert_eq!(feed[0].ack_ms, None);
    }

    /// A finished job is a notice like any other: one read returns everything, severity only
    /// colours it, and an unread record counts toward the badge. This is the difference from a
    /// "news only" feed — the badge has to be able to reach zero.
    #[test]
    fn a_finished_job_is_listed_and_counts_as_unread() {
        use crate::notice::{Notice, Severity, SOURCE_CRON};
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store
            .raise_notices(vec![
                Notice::new(
                    "cron:ok-job",
                    Severity::Info,
                    SOURCE_CRON,
                    "ok-job ran",
                    1_000,
                ),
                Notice::new(
                    "cron:bad-job",
                    Severity::Bad,
                    SOURCE_CRON,
                    "bad-job failed",
                    2_000,
                ),
            ])
            .unwrap();
        let feed = store.notices().unwrap();
        assert_eq!(
            feed.len(),
            2,
            "one read returns both, nothing is filtered out"
        );
        assert_eq!(
            crate::notice::unread(&feed),
            2,
            "both are unread; severity does not decide whether the row exists"
        );
        // Newest first, and the bad one keeps its louder severity for the colour.
        assert_eq!(feed[0].id, "cron:bad-job");
        assert_eq!(feed[0].severity, Severity::Bad);
        assert_eq!(feed[1].severity, Severity::Info);
    }

    /// A verdict nobody can parse reads as absent, never as a failure — the same rule `last_cost`
    /// follows, for the same reason: a corrupt blob must not paint a session as broken.
    #[test]
    fn a_corrupt_verdict_reads_as_no_record_rather_than_as_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        store
            .with_db(|db| {
                db.conn
                    .execute(
                        "UPDATE sessions SET last_verdict = '{not json' WHERE id = ?1",
                        params![id],
                    )
                    .map(|_| ())
                    .map_err(|e| Error::Session(e.to_string()))
            })
            .unwrap();
        assert!(store.last_verdict(&id).unwrap().is_none());
        assert!(store.list().unwrap()[0].verdict.is_none());
    }

    /// A cost write is bookkeeping, not activity: a session that is not being talked to must not
    /// jump to the top of `Today` because a turn of its own finished hours ago.
    #[test]
    fn recording_a_cost_does_not_move_the_session_up_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let older = store.new_id();
        let newer = store.new_id();
        transcript(&store, &older);
        transcript(&store, &newer);
        let before: Vec<String> = store.list().unwrap().into_iter().map(|s| s.id).collect();
        let target = before.last().expect("two sessions").clone();
        store
            .set_last_cost(
                &target,
                &TurnCost {
                    at_ms: 1,
                    ctx: "ctx --".to_string(),
                    ..TurnCost::default()
                },
            )
            .unwrap();
        let after: Vec<String> = store.list().unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(
            before, after,
            "the order is the store's, and a cost is not a move"
        );
    }

    /// `derived < llm < user`, and the rule lives in the store because the naming pass runs in a
    /// task of its own: a rename that lands between the read and the write has to win.
    #[test]
    fn a_persons_name_outranks_the_machines_and_outlives_a_later_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);

        assert!(
            store.title_if_unnamed(&id, "the opening message").unwrap(),
            "nothing names it yet, so the derived name lands"
        );
        assert!(
            !store
                .title_if_unnamed(&id, "a second derived name")
                .unwrap(),
            "stage one never relabels a session it has already named"
        );
        assert_eq!(
            store.title(&id).unwrap().as_deref(),
            Some("the opening message")
        );

        assert!(
            store
                .set_title(&id, "the model's name", TitleSource::Llm)
                .unwrap(),
            "a model name replaces a derived one"
        );
        assert!(
            !store
                .set_title(&id, "a second model name", TitleSource::Llm)
                .unwrap(),
            "one naming call means one name: it is not renamed by trying again"
        );

        store.rename(&id, "what I called it").unwrap();
        for source in [TitleSource::Llm, TitleSource::Derived] {
            assert!(
                !store.set_title(&id, "the machine again", source).unwrap(),
                "a person's name is final to {source:?}"
            );
        }
        assert_eq!(
            store.title(&id).unwrap().as_deref(),
            Some("what I called it")
        );
        assert_eq!(
            store.list().unwrap()[0].label(),
            "what I called it",
            "and the listing shows it"
        );
    }

    /// One call per session is a fact about the database: the claim is a single `UPDATE`, so a
    /// resume, a second process or a retry finds it taken. A failure is remembered as the reason
    /// the claim was spent, which is also what keeps the session from being tried again.
    #[test]
    fn the_naming_attempt_is_claimed_once_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        store.title_if_unnamed(&id, "a derived name").unwrap();

        assert!(
            store.claim_title_upgrade(&id).unwrap(),
            "the first caller owns it"
        );
        assert!(
            !store.claim_title_upgrade(&id).unwrap(),
            "and nobody else does"
        );
        store
            .title_attempt_failed(&id, "the reply was not a JSON object")
            .unwrap();
        assert!(
            !store.claim_title_upgrade(&id).unwrap(),
            "a refused answer is not retried on the next run"
        );
        assert_eq!(
            store.title(&id).unwrap().as_deref(),
            Some("a derived name"),
            "and the name is still there: a failure never leaves it empty"
        );

        // Nothing was tried here, so giving the claim back leaves the session eligible.
        let other = store.new_id();
        transcript(&store, &other);
        store.title_if_unnamed(&other, "another name").unwrap();
        assert!(store.claim_title_upgrade(&other).unwrap());
        store.release_title_claim(&other).unwrap();
        assert!(
            store.claim_title_upgrade(&other).unwrap(),
            "released, not failed"
        );
    }

    /// A child session's name is read by the parent's list and nobody types it in. The claim
    /// refuses those, so delegation never spends a call per child.
    #[test]
    fn a_delegated_child_session_is_never_named_by_a_call() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let parent = store.new_id();
        let child = store.new_id();
        store.append(&parent, &Message::user("big job")).unwrap();
        store.begin_subagent(&child, &parent, "fast").unwrap();
        store
            .append(&child, &Message::user("summarise this"))
            .unwrap();
        store.title_if_unnamed(&child, "summarise this").unwrap();
        assert!(
            !store.claim_title_upgrade(&child).unwrap(),
            "a child is named by its opening message and left alone"
        );

        let api = store.new_id();
        store.begin_api(&api).unwrap();
        store.append(&api, &Message::user("headless turn")).unwrap();
        store.title_if_unnamed(&api, "headless turn").unwrap();
        assert!(
            !store.claim_title_upgrade(&api).unwrap(),
            "a headless API session is named for free and never costs a call"
        );
    }

    /// The name answers a search: the session I called X is a lookup, not a scroll, even when no
    /// message in it ever used those words together.
    #[test]
    fn a_search_finds_a_session_by_the_name_it_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store
            .append(&id, &Message::user("something else entirely"))
            .unwrap();
        store.append(&id, &Message::assistant("noted")).unwrap();
        store.rename(&id, "gateway restart loop").unwrap();

        for fts in [true, false] {
            // Both backends, because which one runs depends on how SQLite was compiled and the
            // two must answer the same question the same way.
            let hits = store
                .with_db(|db| SessionStore::search_in(db, "restart loop", 10, fts, false, None))
                .unwrap();
            let named: Vec<_> = hits.iter().filter(|h| h.role == "title").collect();
            assert_eq!(named.len(), 1, "fts={fts}: {:?}", hits);
            assert_eq!(named[0].session_id, id);
            assert_eq!(named[0].snippet, "gateway restart loop");
            assert_eq!(
                named[0].seq, 0,
                "a name is read from the top of the transcript"
            );
        }
        // A query that matches no name still searches the transcript.
        let hits = store.search("noted", 10).unwrap();
        assert!(hits.iter().all(|h| h.role != "title"));
        assert_eq!(hits.len(), 1);
    }

    /// `#498`: the rows a `session_search` writes into its own session are not results, and a page
    /// that holds nothing but them must not be reported as "no match" — the caller would be told
    /// its archive holds nothing while the match sat one row further down.
    #[test]
    fn a_page_of_the_tools_own_calls_does_not_hide_the_match_behind_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store
            .append(&id, &Message::user("the needle is here"))
            .unwrap();
        for i in 0..12 {
            let call = crate::message::ToolCall {
                id: format!("call-{i}"),
                kind: "function".to_string(),
                function: crate::message::FunctionCall {
                    name: "session_search".to_string(),
                    arguments: "{\"query\":\"needle\"}".to_string(),
                },
            };
            store
                .append(&id, &Message::assistant_tool_calls(None, vec![call]))
                .unwrap();
            store
                .append(
                    &id,
                    &Message::tool_result(format!("call-{i}"), "archive: no match for needle"),
                )
                .unwrap();
        }

        for fts in [true, false] {
            // A limit of 1 is a budget of 9 rows, and the twenty-four own-tail rows are newer than
            // the match: without the widening this answers "no match" on both backends.
            let hits = store
                .with_db(|db| SessionStore::search_in(db, "needle", 1, fts, false, None))
                .unwrap();
            assert_eq!(hits.len(), 1, "fts={fts}: {hits:?}");
            assert_eq!(hits[0].role, "user", "fts={fts}: {hits:?}");
        }
    }

    /// A database from before names existed gains the two columns in place, and every title it
    /// already holds is taken to be a person's: nothing else wrote one.
    #[test]
    fn a_database_from_before_names_keeps_its_titles_and_learns_who_wrote_them() {
        let dir = tempfile::tempdir().unwrap();
        {
            let dir = dir.path().join("sessions");
            std::fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join(DB_FILE)).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
                   title TEXT, preview TEXT, messages INTEGER NOT NULL DEFAULT 0,
                   origin TEXT NOT NULL DEFAULT 'native', pinned INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO sessions (id, created_ms, updated_ms, title, preview, messages, origin)
                   VALUES ('named', 1, 2, 'what I called it', 'first words', 2, 'native'),
                          ('bare', 1, 2, NULL, 'first words', 2, 'native');",
            )
            .unwrap();
        }
        let store = store(dir.path());
        let list = store.list().unwrap();
        let named = list.iter().find(|s| s.id == "named").unwrap();
        assert_eq!(
            named.title.as_deref(),
            Some("what I called it"),
            "the title survives"
        );

        assert!(
            !store.title_if_unnamed("named", "a derived name").unwrap(),
            "an old title is a person's, so stage one leaves it"
        );
        assert!(
            !store.claim_title_upgrade("named").unwrap(),
            "and no call is spent on it either"
        );
        assert!(
            store.title_if_unnamed("bare", "a derived name").unwrap(),
            "a session that had no name gets one"
        );
        assert_eq!(
            store.title("bare").unwrap().as_deref(),
            Some("a derived name")
        );
    }

    #[test]
    fn deleting_a_session_removes_its_title_memory_and_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let store = store(dir.path());
        let a = store.new_id();
        let b = store.new_id();
        transcript(&store, &a);
        transcript(&store, &b);
        store.rename(&a, "doomed").unwrap();
        store
            .save_memory(&a, &memory("## Log\na summary", 2, 3))
            .unwrap();
        store
            .with_db(|db| {
                db.conn.execute(
                    "INSERT OR REPLACE INTO memory (session_id, body) VALUES (?1, '{}')",
                    params![a],
                )?;
                Ok(())
            })
            .unwrap();
        let lock = root.join(format!("{a}.lock"));
        std::fs::write(&lock, "pid 1\n").unwrap();

        store.delete(&a).unwrap();
        assert!(!store.exists(&a));
        assert!(store.exists(&b), "the other session is untouched");
        assert!(store.load(&b).unwrap().len() == 4);
        assert_eq!(store.memory(&a).unwrap(), None);
        assert!(!lock.exists(), "the lock file does not outlive the session");
        assert!(store.delete(&a).is_err(), "deleting twice is an error");
    }

    #[test]
    fn a_session_a_live_run_holds_is_not_deletable() {
        // Deleting used to unlink the `.lock` inode the run was flocked on, which let a second run
        // start on the same id; the first run's next `append_seq` then re-created the session as
        // `native` with `seq` back at 0, holding only the rest of the turn (#748).
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        seed(&store, "busy", 1_700_000_000_000);
        transcript(&store, "busy");

        let held = store
            .try_lock("busy")
            .unwrap()
            .expect("a fresh session is free");
        let err = store.delete("busy").unwrap_err();
        assert!(err.to_string().contains("in use"), "{err}");
        assert!(store.exists("busy"), "a refused delete removed the session");
        assert_eq!(
            store.load("busy").unwrap().len(),
            4,
            "the transcript survived intact"
        );

        drop(held);
        // Free again: the delete goes through, and the lock file goes with it.
        store.delete("busy").unwrap();
        assert!(!store.exists("busy"));
        assert!(!dir.path().join("sessions").join("busy.lock").exists());
    }

    #[test]
    fn a_waiter_that_opened_the_lock_path_before_a_delete_ends_up_on_the_new_inode() {
        // #1066: `delete` holds the lock and then unlinks the `.lock` file it holds, so a waiter
        // that had already opened that path could win `flock` on the removed inode while the
        // next caller created a new file at the same path -- two processes "holding" one
        // session. The taker must notice the path no longer names the inode it locked and
        // follow it onto the new file.
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        seed(&store, "moving", 1_700_000_000_000);
        transcript(&store, "moving");
        let path = dir.path().join("sessions").join("moving.lock");

        // The descriptor a waiter's first `open_lock_file` would have held, taken before delete.
        let stale = open_lock_file(&path).unwrap();
        let stale_inode = file_identity(&stale).unwrap();
        // `delete` unlinks the file while holding it. Here nothing holds it, which is the state
        // a waiter sees the instant the holder drops the flock after the unlink.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(path_identity(&path).unwrap(), None);

        // The waiter now wins the flock on the removed inode. Left there it would hold a lock
        // nobody else can see; instead it reopens the path (creating a new file) and holds that.
        let held = lock_and_confirm(&path, stale)
            .unwrap()
            .expect("the re-created path is free");
        let live = path_identity(&path)
            .unwrap()
            .expect("taking the lock re-created the path");
        assert_ne!(
            live, stale_inode,
            "held the unlinked inode, not the live path"
        );
        assert_eq!(
            file_identity(&held).unwrap(),
            live,
            "the guard must hold the inode the path names"
        );

        // The same guarantee through the public take: a second caller is refused while it lives.
        assert!(store.try_lock("moving").unwrap().is_none());
        drop(held);
        assert!(store.try_lock("moving").unwrap().is_some());
    }

    #[test]
    fn clearing_a_stale_lock_takes_the_lock_and_spares_a_held_one() {
        // `doctor --fix` clears a list probed a moment earlier; the removal itself must not
        // unlink a file a run has taken since, which is the other half of #1066.
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let lock = sessions.join("1796000000000-1-0.lock");
        std::fs::write(&lock, "pid 2\n").unwrap();

        let holder = open_lock_file(&lock).unwrap();
        assert!(try_lock_exclusive(&holder).unwrap());
        assert!(
            !remove_stale_lock(&lock).unwrap(),
            "a held lock must be left alone"
        );
        assert!(lock.exists());
        drop(holder);

        assert!(remove_stale_lock(&lock).unwrap(), "a free lock is removed");
        assert!(!lock.exists());
        // A path that is already gone is not an error and must not be re-created.
        assert!(!remove_stale_lock(&lock).unwrap());
        assert!(!lock.exists());
    }

    #[test]
    fn auto_prune_deletes_up_to_ten_sessions_and_refuses_more() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = 1_700_000_000_000u64;
        for i in 0..12 {
            seed(&store, &format!("s{i:02}"), now - (100 - i) * 86_400_000);
        }
        // Twelve candidates: over the limit, so nothing is deleted and the count is reported.
        assert_eq!(
            store.auto_prune(30, 0, now, None).unwrap(),
            AutoPrune::Skipped { would_remove: 12 }
        );
        assert_eq!(store.list().unwrap().len(), 12);
        // Ten is allowed.
        assert_eq!(
            store.auto_prune(0, 2, now, None).unwrap(),
            AutoPrune::Pruned {
                removed: 10,
                failed: 0,
                pinned_kept: 0
            }
        );
        assert_eq!(store.list().unwrap().len(), 2);
    }

    #[test]
    fn auto_prune_never_runs_without_a_limit_and_reports_nothing_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = 1_700_000_000_000u64;
        assert_eq!(
            store.auto_prune(0, 0, now, None).unwrap(),
            AutoPrune::NoLimits
        );
        seed(&store, "fresh", now);
        assert_eq!(
            store.auto_prune(30, 0, now, None).unwrap(),
            AutoPrune::Nothing
        );
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn auto_prune_spares_the_protected_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = 1_700_000_000_000u64;
        seed(&store, "keep-me", now - 90 * 86_400_000);
        seed(&store, "old-1", now - 90 * 86_400_000);
        let outcome = store.auto_prune(7, 0, now, Some("keep-me")).unwrap();
        assert_eq!(
            outcome,
            AutoPrune::Pruned {
                removed: 1,
                failed: 0,
                pinned_kept: 0
            }
        );
        assert!(
            store.exists("keep-me"),
            "the session being resumed survives"
        );
        assert!(!store.exists("old-1"));
    }

    #[test]
    fn rejects_path_traversal_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        for bad in ["../etc/passwd", "a/b", "", "sp ace", "dot.dot"] {
            assert!(
                store.load(bad).is_err(),
                "{bad:?} must be refused before it reaches the database"
            );
            assert!(!store.exists(bad));
        }
    }

    #[test]
    fn a_corrupt_row_is_reported_with_its_session_and_position() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        store
            .with_db(|db| {
                db.conn.execute(
                    "INSERT INTO messages (session_id, seq, at_ms, role, body)
                     VALUES (?1, 99, 0, 'user', '{not json')",
                    params![id],
                )?;
                Ok(())
            })
            .unwrap();
        let err = store.load(&id).unwrap_err().to_string();
        assert!(err.contains(&id) && err.contains("99"), "{err}");
    }

    #[test]
    fn new_ids_are_unique() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let ids: std::collections::HashSet<String> = (0..50).map(|_| store.new_id()).collect();
        assert_eq!(ids.len(), 50);
        for id in &ids {
            validate_id(id).unwrap();
        }
    }

    #[test]
    fn utc_formatting() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(1_700_000_000_000), "2023-11-14 22:13");
    }

    #[test]
    fn rename_sets_title_without_touching_the_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let before = store.load(&id).unwrap();
        store.rename(&id, "  a name  ").unwrap();
        assert_eq!(store.title(&id).unwrap().as_deref(), Some("a name"));
        assert_eq!(store.load(&id).unwrap(), before);
        let listed = store.list().unwrap().into_iter().next().unwrap();
        assert_eq!(listed.label(), "a name", "the title wins over the preview");
    }

    #[test]
    fn rename_rejects_bad_titles_and_unknown_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        for bad in ["", "   "] {
            assert!(store.rename(&id, bad).is_err(), "{bad:?}");
        }
        assert!(store.rename(&id, &"x".repeat(201)).is_err());
        assert!(store.rename(&id, "bad\nname").is_err());
        assert!(store.rename("no-such-session", "fine").is_err());
        assert_eq!(store.title(&id).unwrap(), None);
    }

    #[test]
    fn json_export_is_the_complete_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let out = store.export(&id, ExportFormat::Json).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["format"], "eclipse-session/1");
        assert_eq!(doc["id"], id);
        assert_eq!(doc["messages"].as_array().unwrap().len(), 4);
        assert_eq!(doc["messages"][0]["message"]["role"], "user");
        assert_eq!(
            doc["messages"][1]["message"]["tool_calls"][0]["function"]["name"],
            "read_file"
        );
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn markdown_export_shows_turns_calls_and_results() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let out = store.export(&id, ExportFormat::Markdown).unwrap();
        assert!(out.contains("# "), "a heading, even without a title: {out}");
        assert!(out.contains("## 1. User"));
        assert!(out.contains("## 2. Assistant"));
        assert!(out.contains("**Tool call** `read_file`"));
        assert!(out.contains("## 3. Tool result: read_file"));
        assert!(out.contains("```json"), "arguments are pretty-printed");
        assert!(!out.contains("no result recorded"), "the call was answered");
    }

    #[test]
    fn markdown_export_uses_the_title() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        store.rename(&id, "a named session").unwrap();
        let out = store.export(&id, ExportFormat::Markdown).unwrap();
        assert!(out.starts_with("# a named session\n"), "{out}");
    }

    /// No range endpoints. `Handoff::covers` refuses a document without them on purpose, and none
    /// of these tests is about reuse — they are about what the file holds.
    const NO_SPAN: (Option<u64>, Option<u64>) = (None, None);

    fn handoff(text: &str, turns: usize, messages: usize) -> Handoff {
        Handoff {
            text: text.into(),
            version: crate::compact::VERSION.into(),
            covered_turns: turns,
            covered_messages: messages,
            covered_from: None,
            covered_to: None,
            generated_at_ms: 1_700_000_000_000,
            judgement: None,
            judgement_note: None,
            plan_revision: None,
        }
    }

    fn memory(text: &str, turns: usize, messages: usize) -> Memory {
        Memory {
            version: MEMORY_VERSION,
            handoff: Some(handoff(text, turns, messages)),
        }
    }

    /// A file written by the build that still had a model-written summary: it loads, its summary
    /// is ignored rather than trusted or migrated, and the next handoff write replaces the record
    /// with one of this schema. Nothing is lost that matters — the summary was never the
    /// transcript, and the transcript is untouched.
    #[test]
    fn a_summary_era_memory_file_loads_with_its_summary_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let v2 = r#"{"version":2,"summary":"old news","covered_turns":2,
                     "covered_messages":4,"generated_at_ms":1700000000000}"#;
        store
            .with_db(|db| {
                db.conn.execute(
                    "INSERT INTO memory (session_id, body) VALUES (?1, ?2)",
                    params![id, v2],
                )?;
                Ok(())
            })
            .unwrap();

        let m = store.memory(&id).unwrap().unwrap();
        assert_eq!(m.schema(), 2, "the file says what wrote it");
        assert_eq!(
            m.usable_handoff(),
            None,
            "a summary alone is not a handoff, and there is nothing else to read"
        );
        assert!(
            m.validate().is_err(),
            "a record with nothing in it is not memory"
        );

        store
            .save_handoff(
                &id,
                crate::context::Trimmed {
                    turns: 2,
                    messages: 4,
                },
                NO_SPAN,
                "## Log\n[#0]",
                JudgementOutcome::NotAsked,
                None,
            )
            .unwrap();
        let after = store.memory(&id).unwrap().unwrap();
        assert_eq!(after.schema(), MEMORY_VERSION, "rewritten at this schema");
        assert_eq!(after.handoff.unwrap().text, "## Log\n[#0]");
        let raw = store
            .with_db(|db| {
                Ok(db
                    .conn
                    .query_row(
                        "SELECT body FROM memory WHERE session_id = ?1",
                        params![id],
                        |r| r.get::<_, String>(0),
                    )
                    .unwrap())
            })
            .unwrap();
        assert!(
            !raw.contains("summary"),
            "the field a summary-era build wrote is gone from the file: {raw}"
        );
    }

    #[test]
    fn saving_a_handoff_replaces_the_document_and_never_the_other_way_round() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);

        store
            .save_handoff(
                &id,
                crate::context::Trimmed {
                    turns: 1,
                    messages: 2,
                },
                NO_SPAN,
                "## Log\nA",
                JudgementOutcome::NotAsked,
                None,
            )
            .unwrap();
        assert_eq!(
            store.readable_memory(&id).unwrap().handoff.unwrap().text,
            "## Log\nA"
        );

        // A wider range replaces it whole: a handoff is a document for one drop, not a prefix of
        // the next one.
        store
            .save_handoff(
                &id,
                crate::context::Trimmed {
                    turns: 3,
                    messages: 6,
                },
                NO_SPAN,
                "## Log\nB",
                JudgementOutcome::Used(Judgement {
                    text: "- because the first answer settled it".into(),
                    model: "aux".into(),
                    generated_at_ms: 1,
                }),
                None,
            )
            .unwrap();
        let now = store.readable_memory(&id).unwrap();
        let h = now.handoff.unwrap();
        assert_eq!(h.text, "## Log\nB");
        assert_eq!(h.covered_turns, 3);
        assert_eq!(
            h.judgement.unwrap().model,
            "aux",
            "and the judgement travels with the document it belongs to"
        );
    }

    /// `#2593`: a handoff with no judgement section keeps the reason the section is not there.
    ///
    /// The four ways the pass can fail used to be indistinguishable from a pass nobody asked for:
    /// `judgement: null`, an empty journal line, and — because the call was paid for on every
    /// compaction — a session quietly recompiling a document it could not explain.
    #[test]
    fn a_handoff_that_keeps_no_section_keeps_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let why = "3 bullet(s) named something the digest does not contain";
        store
            .save_handoff(
                &id,
                crate::context::Trimmed {
                    turns: 1,
                    messages: 2,
                },
                NO_SPAN,
                "## Log\nA",
                JudgementOutcome::Missing(why.into()),
                None,
            )
            .unwrap();
        let h = store.readable_memory(&id).unwrap().handoff.unwrap();
        assert_eq!(h.judgement, None, "no section was stored");
        assert_eq!(
            h.judgement_note.as_deref(),
            Some(why),
            "and the reader is told why, instead of reading a `null` that also means \"not asked\""
        );

        // The reason travels in the record itself, so a later reader does not need this process.
        let raw = serde_json::to_string(&h).unwrap();
        assert!(raw.contains("judgement_note"), "{raw}");

        // A note that is not a sentence is refused: the whole point is that the record says
        // something where it used to say nothing.
        let mut blank = handoff("## Log\nB", 1, 2);
        blank.judgement_note = Some("  ".into());
        assert_eq!(
            Memory {
                version: MEMORY_VERSION,
                handoff: Some(blank),
            }
            .validate()
            .unwrap_err(),
            "empty or untrimmed judgement note"
        );
    }

    /// A record written before `judgement_note` existed still loads — and says nothing about a
    /// reason, which is the honest reading of an old file: nobody recorded one.
    #[test]
    fn a_record_from_before_the_reason_existed_still_loads() {
        let body = format!(
            r###"{{"version":3,"handoff":{{"text":"## Log\nA","version":"{}",
                 "covered_turns":1,"covered_messages":2,"covered_from":2,"covered_to":3,
                 "generated_at_ms":7}}}}"###,
            crate::compact::VERSION
        );
        let m: Memory = serde_json::from_str(&body).unwrap();
        assert!(m.validate().is_ok(), "an old record is still usable");
        assert_eq!(
            m.handoff.unwrap().judgement_note,
            None,
            "an absent field is not a reason"
        );
    }

    #[test]
    fn a_memory_from_a_newer_schema_is_refused_rather_than_half_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let mut m = memory("## Log\nC", 1, 2);
        m.version = MEMORY_VERSION + 1;
        let why = m.validate().unwrap_err();
        assert!(why.contains("newer than this build"), "{why}");
        assert!(
            store.save_memory(&id, &m).is_err(),
            "a record this build cannot read is not written either"
        );
    }

    /// The store may not write a record its own reader refuses. Past the cap, `memory()` errors
    /// for ever and `readable_memory` reports "no memory", so the session recompiles on every
    /// request with no way back.
    #[test]
    fn a_memory_too_large_to_read_back_is_refused_at_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let mut big = memory("## Log\n", 1, 2);
        big.handoff.as_mut().unwrap().text = "x".repeat(MAX_MEMORY_FILE_BYTES as usize);
        let err = store
            .save_memory(&id, &big)
            .expect_err("a record the reader would refuse is not written");
        assert!(err.to_string().contains("record limit"), "{err}");
        assert!(
            store.memory(&id).unwrap().is_none(),
            "nothing was stored, and the row did not become unreadable"
        );

        // The boundary itself is allowed: a record that serialises to exactly the cap reads back.
        let mut fits = memory("## Log\n", 1, 2);
        let overhead =
            serde_json::to_string(&fits).unwrap().len() - fits.handoff.as_ref().unwrap().text.len();
        fits.handoff.as_mut().unwrap().text = "x".repeat(MAX_MEMORY_FILE_BYTES as usize - overhead);
        store.save_memory(&id, &fits).expect("the cap itself fits");
        assert!(store.readable_memory(&id).is_some(), "and it reads back");
    }

    /// The counts describe a size, not a window. `Trimmed` is measured from `head_end`, so the
    /// same pair of numbers can name a different drop once the budget moves — and a document
    /// reused for the wrong one mentions messages that are still verbatim in the request.
    #[test]
    fn a_handoff_is_its_range_and_not_just_its_counts() {
        let mut h = handoff("## Log\nsomeone decided something", 1, 2);
        assert!(
            !h.covers(1, 2, Some(2), Some(3), None),
            "a document with no endpoints cannot say which window it described"
        );
        h.covered_from = Some(0);
        h.covered_to = Some(1);
        assert!(h.covers(1, 2, Some(0), Some(1), None));
        assert!(
            !h.covers(1, 2, Some(2), Some(3), None),
            "the same size and the same counts, a different window"
        );
        assert!(
            !h.covers(1, 2, None, None, None),
            "no endpoints on the caller's side either"
        );
        h.covered_to = Some(9);
        assert!(
            !h.covers(1, 2, Some(0), Some(1), None),
            "the end is part of the range"
        );
    }

    #[test]
    fn memory_round_trips_in_its_documented_shape_and_the_database_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        store
            .save_handoff(
                &id,
                crate::context::Trimmed {
                    turns: 2,
                    messages: 4,
                },
                NO_SPAN,
                "## Log\nthey agreed on the plan",
                JudgementOutcome::NotAsked,
                None,
            )
            .unwrap();
        let raw = store
            .with_db(|db| {
                Ok(db
                    .conn
                    .query_row(
                        "SELECT body FROM memory WHERE session_id = ?1",
                        params![id],
                        |r| r.get::<_, String>(0),
                    )
                    .unwrap())
            })
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["version"], MEMORY_VERSION);
        assert_eq!(parsed["handoff"]["covered_turns"], 2);
        assert_eq!(parsed["handoff"]["text"], "## Log\nthey agreed on the plan");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.dir().join("sessions.db"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "the database is owner-only, like the transcripts were"
            );
            // The main file is not the transcript: everything written since the last checkpoint
            // lives in `-wal`, which SQLite creates with the umask. The directory has to be
            // owner-only for that to be a guarantee, and the sidecar itself is chmodded too.
            let dir_mode = std::fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "the session directory is owner-only");
            for sidecar in ["sessions.db-wal", "sessions.db-shm"] {
                let p = store.dir().join(sidecar);
                if !p.exists() {
                    continue;
                }
                let m = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(m, 0o600, "{sidecar} is owner-only");
            }
        }
    }

    #[test]
    fn memory_validation_rejects_nonsense() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let empty = Memory {
            version: MEMORY_VERSION,
            handoff: None,
        };
        assert!(empty.validate().is_err() && store.save_memory(&id, &empty).is_err());
        let mut m = memory(" padded ", 1, 1);
        assert!(m.validate().is_err(), "an untrimmed document is refused");
        m = memory("fine", 2, 1);
        assert!(m.validate().is_err(), "messages < turns is nonsense");
        m.handoff.as_mut().unwrap().covered_messages = 2;
        m.handoff.as_mut().unwrap().covered_turns = 0;
        assert!(m.validate().is_err(), "covering no turn is nonsense");
        m = memory("", 1, 2);
        assert!(m.validate().is_err(), "an empty document is not memory");
        let mut m = memory("fine", 2, 4);
        m.handoff.as_mut().unwrap().judgement = Some(Judgement {
            text: "\n- untrimmed".into(),
            model: "aux".into(),
            generated_at_ms: 1,
        });
        assert!(m.validate().is_err(), "an untrimmed judgement is refused");
        assert!(store.save_memory(&id, &memory("fine", 2, 4)).is_ok());
    }

    #[test]
    fn corrupt_or_invalid_memory_is_not_usable() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        store
            .with_db(|db| {
                db.conn.execute(
                    "INSERT INTO memory (session_id, body) VALUES (?1, 'not json')",
                    params![id],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store.memory(&id).is_err(),
            "corruption is reported, not hidden"
        );
        assert_eq!(store.readable_memory(&id), None, "and never used");

        store
            .save_memory(&id, &memory("valid again", 1, 1))
            .unwrap();
        assert!(store.readable_memory(&id).is_some());
    }

    #[test]
    fn memory_is_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let a = store.new_id();
        let b = store.new_id();
        store.append(&a, &Message::user("a")).unwrap();
        store.append(&b, &Message::user("b")).unwrap();
        store.save_memory(&a, &memory("about a", 1, 1)).unwrap();
        assert!(store.memory(&b).unwrap().is_none());
        assert_eq!(
            store.readable_memory(&a).unwrap().handoff.unwrap().text,
            "about a"
        );
    }

    #[test]
    fn delete_and_prune_remove_the_memory_too() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        store
            .save_memory(&id, &memory("gone with it", 1, 1))
            .unwrap();
        store.delete(&id).unwrap();
        assert!(
            store.load_records(&id).is_err(),
            "the session is gone, not empty"
        );
        assert_eq!(store.memory(&id).unwrap(), None);
    }

    // ---- legacy import ---------------------------------------------------------

    #[test]
    fn a_deleted_legacy_session_does_not_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let path = legacy_file(
            &root,
            "deleted-me",
            &line(&Message::user("doomed"), 1_700_000_000_000),
        );
        let store = SessionStore::new(&root);
        assert!(store.exists("deleted-me"));
        store.delete("deleted-me").unwrap();
        assert!(!path.exists(), "the imported source goes with the session");
        drop(store);

        // A fresh handle over the same directory must not re-import it.
        let again = SessionStore::new(&root);
        assert!(
            !again.exists("deleted-me"),
            "a deleted session must stay deleted across restarts"
        );
        assert!(again.list().unwrap().is_empty());
    }

    #[test]
    fn a_legacy_transcript_is_imported_once_and_the_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let body = format!(
            "{}{}",
            line(&Message::user("from the old world"), 1_700_000_000_000),
            line(&Message::assistant("and the reply"), 1_700_000_001_000)
        );
        let path = legacy_file(&root, "legacy-1", &body);
        std::fs::write(root.join("legacy-1.meta.json"), r#"{"title":"old title"}"#).unwrap();

        let store = SessionStore::new(&root);
        let messages = store.load("legacy-1").unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content.as_deref(), Some("from the old world"));
        assert_eq!(
            store.title("legacy-1").unwrap().as_deref(),
            Some("old title")
        );
        assert!(path.exists(), "importing must not delete the source");

        let info = store.list().unwrap().into_iter().next().unwrap();
        assert_eq!(info.preview, "from the old world");
        assert_eq!(info.updated_ms, 1_700_000_001_000);

        // A second handle over the same directory finds it already imported, not doubled.
        drop(store);
        let again = SessionStore::new(&root);
        assert_eq!(again.load("legacy-1").unwrap().len(), 2);
        assert_eq!(again.list().unwrap().len(), 1);
    }

    #[test]
    fn a_truncated_legacy_tail_is_dropped_and_the_rest_is_imported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let good = line(&Message::user("complete"), 1_700_000_000_000);
        let body = format!("{good}{{\"ts\":1,\"message\":{{\"role\":\"user\"");
        legacy_file(&root, "half-written", &body);
        let store = SessionStore::new(&root);
        let messages = store.load("half-written").unwrap();
        assert_eq!(messages.len(), 1, "the complete record survived");
        assert_eq!(messages[0].content.as_deref(), Some("complete"));
    }

    #[test]
    fn a_complete_final_record_without_a_newline_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let body = line(&Message::user("no trailing newline"), 5)
            .trim_end()
            .to_string();
        legacy_file(&root, "unterminated", &body);
        let store = SessionStore::new(&root);
        assert_eq!(store.load("unterminated").unwrap().len(), 1);
    }

    #[test]
    fn a_legacy_file_corrupt_in_the_middle_is_refused_not_half_imported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let body = format!(
            "{}garbage\n{}",
            line(&Message::user("before"), 1),
            line(&Message::assistant("after"), 2)
        );
        let path = legacy_file(&root, "corrupt-mid", &body);
        let store = SessionStore::new(&root);
        assert!(
            !store.exists("corrupt-mid"),
            "importing part of it would silently drop a message"
        );
        assert!(path.exists(), "and the file is left for a human to look at");
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn an_empty_legacy_transcript_keeps_its_file_time_not_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        legacy_file(&root, "empty-one", "");
        let store = SessionStore::new(&root);
        let info = store.list().unwrap().into_iter().next().unwrap();
        assert_eq!(info.messages, 0);
        assert!(
            info.updated_ms > 1_600_000_000_000,
            "a corrupt transcript still ages from its mtime, not from 1970: {}",
            info.updated_ms
        );
    }

    #[test]
    fn a_legacy_memory_sidecar_is_imported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        legacy_file(
            &root,
            "with-memory",
            &line(&Message::user("hi"), 1_700_000_000_000),
        );
        let m = memory("remembered from before", 2, 4);
        std::fs::write(
            root.join("with-memory.memory.json"),
            serde_json::to_string(&m).unwrap(),
        )
        .unwrap();
        let store = SessionStore::new(&root);
        assert_eq!(store.readable_memory("with-memory"), Some(m));
    }

    #[test]
    fn an_unparseable_legacy_memory_sidecar_is_imported_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        legacy_file(
            &root,
            "bad-memory",
            &line(&Message::user("hi"), 1_700_000_000_000),
        );
        // Truncated JSON: the import has to fail loudly rather than invent an empty record.
        std::fs::write(
            root.join("bad-memory.memory.json"),
            r#"{"version":3,"handoff":{"#,
        )
        .unwrap();
        let store = SessionStore::new(&root);
        assert!(
            store.memory("bad-memory").is_err(),
            "an unparseable sidecar is an error to read, not silence"
        );
        assert_eq!(store.readable_memory("bad-memory"), None);
    }

    // ---- search ----------------------------------------------------------------

    #[test]
    fn search_finds_message_text_and_tool_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store
            .append(&id, &Message::user("the deploy key lives in vault"))
            .unwrap();
        store
            .append(
                &id,
                &Message::assistant_tool_calls(
                    None,
                    vec![call("c9", "shell", r#"{"cmd":"systemctl status nginx"}"#)],
                ),
            )
            .unwrap();
        let other = store.new_id();
        store.append(&other, &Message::user("unrelated")).unwrap();

        let hits = store.search("vault", 10).unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].session_id, id);
        assert_eq!(hits[0].seq, 0);
        assert_eq!(hits[0].role, "user");
        assert!(hits[0].snippet.contains("vault"));

        let hits = store.search("nginx", 10).unwrap();
        assert_eq!(hits.len(), 1, "tool arguments are searchable: {hits:?}");
        assert_eq!(hits[0].seq, 1);

        assert!(store.search("nothing-said-this", 10).unwrap().is_empty());
        assert!(store.search("   ", 10).unwrap().is_empty());
    }

    /// A delete that fails halfway leaves the session alone.
    ///
    /// The index delete is made to fail (here: the index table is gone, which is what a corrupt or
    /// read-only index looks like from the caller's side). On a delete split across two unguarded
    /// statements the session row is already gone by then — by way of `ON DELETE CASCADE`, its
    /// messages too — so the caller is told the delete failed while it has in fact half-happened.
    /// Inside one transaction the rollback takes it back.
    #[test]
    fn a_delete_that_fails_halfway_leaves_the_session_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store
            .append(&id, &Message::user("an undeletable mention of widget"))
            .unwrap();
        if !store.with_db(|db| Ok(db.fts)).unwrap() {
            return; // nothing to fail without an index
        }
        store
            .with_db(|db| {
                db.conn.execute_batch("DROP TABLE messages_fts")?;
                Ok(())
            })
            .unwrap();

        assert!(
            store.delete(&id).is_err(),
            "the failed delete is reported to the caller"
        );

        store
            .with_db(|db| {
                let sessions: i64 = db.conn.query_row(
                    "SELECT count(*) FROM sessions WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                assert_eq!(
                    sessions, 1,
                    "a delete that failed must not have half-happened"
                );
                let messages: i64 = db.conn.query_row(
                    "SELECT count(*) FROM messages WHERE session_id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                assert_eq!(messages, 1, "its messages are still there too");
                Ok(())
            })
            .unwrap();

        // And a second delete is not confused by the corpse: it still reports the session as live.
        assert!(store.delete(&id).is_err());
    }

    /// `#2342`: only a SQLite built without FTS5 may open the store with the index off. Every other
    /// failure of `FTS_SCHEMA` — a database locked past the timeout, a read-only file, an I/O fault —
    /// was read as "no FTS5 either", and that handle then wrote `messages` rows while skipping every
    /// `messages_fts` one: a shared index silently short of rows, with nothing said to anyone.
    #[test]
    fn only_a_missing_fts5_module_opens_the_store_without_an_index() {
        assert!(
            fts5_missing("no such module: fts5"),
            "the one message a build without FTS5 gives"
        );
        for real in [
            "database is locked",
            "attempt to write a readonly database",
            "disk I/O error",
            "database or disk is full",
        ] {
            assert!(!fts5_missing(real), "`{real}` is a fault, not a build");
        }
    }

    /// A stale index row is not a search failure. Index entries can outlive the messages they name —
    /// written by a build whose delete was two statements, or by a crash between them — and the old
    /// `hit()` turned the first such row into an error that took every other hit with it.
    #[test]
    fn a_stale_index_row_is_skipped_rather_than_failing_the_search() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store
            .append(&id, &Message::user("the live mention of widget"))
            .unwrap();

        // Simulate the half-deleted past: the message goes, its index row stays.
        store
            .with_db(|db| {
                db.conn
                    .execute("DELETE FROM messages WHERE session_id = ?1", params![id])?;
                Ok(())
            })
            .unwrap();

        let hits = store.search("widget", 10).unwrap();
        assert!(
            hits.is_empty(),
            "the orphan is dropped, not fatal: {hits:?}"
        );
    }

    /// Deleting a session takes its messages and its index rows together, in one transaction.
    #[test]
    fn deleting_a_session_leaves_nothing_of_it_behind() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store
            .append(&id, &Message::user("a deletable mention of widget"))
            .unwrap();
        let keep = store.new_id();
        store
            .append(&keep, &Message::user("a kept mention of widget"))
            .unwrap();

        store.delete(&id).unwrap();

        store
            .with_db(|db| {
                let messages: i64 = db.conn.query_row(
                    "SELECT count(*) FROM messages WHERE session_id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                assert_eq!(messages, 0, "messages go with the session");
                if db.fts {
                    let indexed: i64 = db.conn.query_row(
                        "SELECT count(*) FROM messages_fts WHERE session_id = ?1",
                        params![id],
                        |r| r.get(0),
                    )?;
                    assert_eq!(indexed, 0, "and so does the index, in the same transaction");
                }
                Ok(())
            })
            .unwrap();

        let hits = store.search("widget", 10).unwrap();
        assert_eq!(hits.len(), 1, "the other session is untouched: {hits:?}");
        assert_eq!(hits[0].session_id, keep);
        assert!(
            store.delete(&id).is_err(),
            "deleting it twice still says there is no such session"
        );
    }

    /// `#657`: a plan is two tables keyed to the session, so the foreign key is the whole of
    /// "deleting a session deletes its plan". Asserted rather than assumed — a cascade that
    /// silently does not fire leaves the next session reading somebody else's steps as its own.
    #[test]
    fn deleting_a_session_deletes_its_plan_and_its_steps() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let doomed = store.new_id();
        let kept = store.new_id();
        let items = vec![
            crate::plans::Item::new("1", "read the audit", crate::plans::Status::Done),
            crate::plans::Item::new("2", "fix the writer", crate::plans::Status::InProgress),
        ];
        assert_eq!(store.set_plan(&doomed, &items).unwrap(), 1);
        assert_eq!(
            store.set_plan(&doomed, &items).unwrap(),
            2,
            "every write bumps the revision, so two surfaces can tell a stale list"
        );
        store.set_plan(&kept, &items).unwrap();
        let read = store.plan(&doomed).unwrap().unwrap();
        assert_eq!(read.revision, 2);
        assert_eq!(read.items, items, "read back in `position` order");

        store.delete(&doomed).unwrap();

        assert!(
            store.plan(&doomed).unwrap().is_none(),
            "the plan goes with the session"
        );
        store
            .with_db(|db| {
                let gone: i64 = db.conn.query_row(
                    "SELECT count(*) FROM plan_items WHERE session_id = ?1",
                    params![doomed],
                    |r| r.get(0),
                )?;
                assert_eq!(gone, 0, "and so do its steps");
                let kept_steps: i64 = db.conn.query_row(
                    "SELECT count(*) FROM plan_items WHERE session_id = ?1",
                    params![kept],
                    |r| r.get(0),
                )?;
                assert_eq!(kept_steps, 2, "the other session's plan is untouched");
                Ok(())
            })
            .unwrap();
    }

    /// Both backends answer "newest first". Without the ORDER BY, FTS5 answers in rowid order — which
    /// is insertion order — so a `LIMIT` cut the oldest hits and two installs disagreed.
    #[test]
    fn search_answers_newest_first_whichever_backend_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let older = store.new_id();
        store
            .append(&older, &Message::user("the older mention of gadget"))
            .unwrap();
        // Distinct milliseconds: `at_ms` is the write time, and a tie would make the assertion
        // about the tie-breaker rather than about recency.
        std::thread::sleep(std::time::Duration::from_millis(3));
        let newer = store.new_id();
        store
            .append(&newer, &Message::user("the newer mention of gadget"))
            .unwrap();

        store
            .with_db(|db| {
                for use_fts in [true, false] {
                    if use_fts && !db.fts {
                        continue;
                    }
                    let hits = SessionStore::search_in(db, "gadget", 1, use_fts, false, None).unwrap();
                    assert_eq!(hits.len(), 1, "fts={use_fts}");
                    assert_eq!(
                        hits[0].session_id, newer,
                        "a limit of one has to take the newest hit, not the first rowid (fts={use_fts})"
                    );
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn search_treats_percent_and_underscore_as_text_not_wildcards() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store
            .append(&id, &Message::user("disk is 100% full"))
            .unwrap();
        store
            .append(&id, &Message::user("disk is 100 percent full"))
            .unwrap();
        store
            .append(&id, &Message::user("the file a_b.txt is here"))
            .unwrap();
        store
            .append(&id, &Message::user("the file axb.txt is not"))
            .unwrap();

        // The fallback is the branch that can promise substrings, so this is the branch where a
        // wildcard would be a lie. (FTS5 is token-based: it would match `100` inside `100 percent`,
        // which is its documented behaviour, not a wildcard.)
        store
            .with_db(|db| {
                let percent = SessionStore::search_in(db, "100%", 10, false, false, None).unwrap();
                assert_eq!(
                    percent.len(),
                    1,
                    "`100%` is a substring, not `100` plus a wildcard: {percent:?}"
                );
                assert!(percent[0].snippet.contains("100% full"));

                let underscore =
                    SessionStore::search_in(db, "a_b.txt", 10, false, false, None).unwrap();
                assert_eq!(
                    underscore.len(),
                    1,
                    "`_` is a character, not any character: {underscore:?}"
                );
                assert!(underscore[0].snippet.contains("a_b.txt"));
                Ok(())
            })
            .unwrap();
    }

    /// The escaping itself, where it can be seen: `\`, `%` and `_` each gain one backslash, and the
    /// query's `ESCAPE '\'` is what makes them text again.
    #[test]
    fn a_like_literal_escapes_every_wildcard_character() {
        assert_eq!(like_literal("plain"), "plain");
        assert_eq!(like_literal("100%"), r"100\%");
        assert_eq!(like_literal("a_b"), r"a\_b");
        assert_eq!(like_literal(r"C:\temp"), r"C:\\temp");
    }

    #[test]
    fn search_survives_query_syntax_that_would_break_fts() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store
            .append(&id, &Message::user(r#"a "quoted" thing AND (parens)"#))
            .unwrap();
        // If these raised, a search box would be a place where users meet SQL errors.
        for q in [r#""quoted""#, "AND (parens)", "*", "a AND OR NOT", "-x"] {
            let _ = store.search(q, 5).unwrap();
        }
        assert_eq!(store.search("quoted", 5).unwrap().len(), 1);
    }

    #[test]
    fn search_results_carry_the_session_and_position() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        transcript(&store, &id);
        let hits = store.search("contents", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, id);
        assert_eq!(hits[0].seq, 2, "the tool result is the third message");
        assert_eq!(hits[0].role, "tool");
        assert!(hits[0].at_ms > 0);
    }

    #[test]
    fn a_subagent_session_says_where_it_came_from_and_a_native_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let parent = store.new_id();
        let child = store.new_id();
        store.append(&parent, &Message::user("big job")).unwrap();
        store.begin_subagent(&child, &parent, "big:v2").unwrap();
        store.append(&child, &Message::user("sub job")).unwrap();

        let list = store.list().unwrap();
        let find = |id: &str| list.iter().find(|s| s.id == id).unwrap();
        assert_eq!(find(&parent).origin, "native");
        assert!(find(&parent).subagent().is_none());
        let origin = find(&child).subagent().unwrap();
        assert_eq!((origin.parent, origin.route), (parent.as_str(), "big:v2"));
        assert_eq!(
            find(&child).preview,
            "sub job",
            "the first message still names it"
        );
    }

    #[test]
    fn beginning_a_subagent_twice_keeps_the_first_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.begin_subagent("c1", "p1", "big").unwrap();
        store.begin_subagent("c1", "p2", "other").unwrap();
        let info = store.list().unwrap().remove(0);
        assert_eq!(info.subagent().unwrap().parent, "p1");
        assert!(store.begin_subagent("c2", "../p", "big").is_err());
    }

    /// An API call is a run, not a conversation: it is tagged before the loop writes to it, so the
    /// row does not arrive as `native` and cannot be mistaken for something a person typed.
    #[test]
    fn an_api_session_keeps_its_tag_when_the_run_writes_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store.begin_api(&id).unwrap();
        store.append(&id, &Message::user("ask")).unwrap();
        store.append(&id, &Message::assistant("answer")).unwrap();

        let info = store.list().unwrap().remove(0);
        assert_eq!(info.id, id);
        assert_eq!(info.origin, SessionStore::API_ORIGIN);
        assert!(info.subagent().is_none(), "tagged, not a child");
        assert_eq!(info.messages, 2, "and the transcript is really there");
    }

    /// The sweep is what keeps a polling script from filling the store: it takes the API's own old
    /// sessions, and nothing else. A session a person started, or pinned, is not the API's.
    #[test]
    fn the_sweep_takes_old_api_sessions_and_leaves_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());

        let old_api = store.new_id();
        store.begin_api(&old_api).unwrap();
        store.append(&old_api, &Message::user("poll")).unwrap();

        let mine = store.new_id();
        store
            .append(&mine, &Message::user("a real conversation"))
            .unwrap();

        let pinned_api = store.new_id();
        store.begin_api(&pinned_api).unwrap();
        store
            .append(&pinned_api, &Message::user("keep me"))
            .unwrap();
        store.set_pinned(&pinned_api, true).unwrap();

        let pruned = store.prune_api_sessions(now_ms() + 1).unwrap();
        assert_eq!(pruned, 1, "only the API's own, unpinned session");
        let left: Vec<String> = store.list().unwrap().into_iter().map(|s| s.id).collect();
        assert!(
            left.contains(&mine),
            "a conversation is never swept: {left:?}"
        );
        assert!(left.contains(&pinned_api), "a pin is a decision: {left:?}");
        assert!(!left.contains(&old_api), "{left:?}");
    }

    /// A cutoff in the future is the same sweep; a cutoff of zero takes everything the API left,
    /// and a store with no API sessions is untouched.
    #[test]
    fn the_sweep_is_empty_when_there_is_nothing_the_api_left() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.append("n1", &Message::user("hello")).unwrap();
        assert_eq!(store.prune_api_sessions(u64::MAX).unwrap(), 0);
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_session_a_live_run_holds_is_reported_as_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let wait = std::time::Duration::from_millis(0);
        let live = store.lock("live", wait).await.unwrap();
        // A finished run unlinks its lock file on drop (`#2408`), and the OS drops the lock.
        drop(store.lock("finished", wait).await.unwrap());

        let held = held_locks(store.dir());
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(held[0].id, "live");
        assert!(held[0].holder.starts_with("pid "), "{held:?}");

        drop(live);
        assert!(held_locks(store.dir()).is_empty());
        assert!(held_locks(&dir.path().join("no-such-dir")).is_empty());
    }

    fn picture_message(text: Option<&str>, name: &str) -> Message {
        let mut m = match text {
            Some(t) => Message::user(t),
            None => Message {
                role: Role::User,
                content: None,
                reasoning: None,
                finish_reason: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                images: Vec::new(),
                seq: None,
            },
        };
        m.images.push(crate::message::ImagePart {
            name: name.into(),
            mime: "image/png".into(),
            url: "data:image/png;base64,AAAA".into(),
            seen: None,
        });
        m
    }

    /// `#384`: a write that changed nothing says so, and the write itself is one transaction — the
    /// body and the index cannot disagree after a crash between them.
    #[test]
    fn describing_a_picture_reports_whether_it_changed_anything() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let id = store.new_id();
        let seq = store
            .append_seq(&id, &picture_message(Some("look"), "shot.png"))
            .unwrap();
        assert!(
            store
                .set_image_seen(&id, seq as u64, 0, "a dashboard with a red chart")
                .unwrap(),
            "a picture that is there was described"
        );
        // The description is part of what the session says, so a search finds it.
        let hits = store.search("red chart", 5).unwrap();
        assert_eq!(hits.len(), 1, "the description is searchable: {hits:?}");
        // A second write of the same description is still a write: the picture exists.
        assert!(store.set_image_seen(&id, seq as u64, 0, "again").unwrap());
        // A message that is not there is not a write, and not an error either.
        assert!(
            !store.set_image_seen(&id, 999, 0, "nowhere").unwrap(),
            "a missing row used to answer Ok(()) — a caller could not tell it from a write"
        );
        // Nor is a picture index the message does not have.
        assert!(!store.set_image_seen(&id, seq as u64, 7, "no").unwrap());
    }

    /// `#388`: a first user row that says nothing must not take the preview slot, because the
    /// listing only fills a NULL and would show an empty title for the rest of the session.
    #[test]
    fn a_first_message_with_no_text_does_not_freeze_the_preview() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let id = store.new_id();
        // `Some("")`, not `None`: empty text is what an embedder sends beside a picture, and it is
        // the case that stored `""` — a `None` content already left the column NULL.
        store
            .append(&id, &picture_message(Some(""), "shot.png"))
            .unwrap();
        store
            .append(&id, &Message::user("actually, summarise yesterday"))
            .unwrap();
        let listed = store.list().unwrap();
        let row = listed.iter().find(|s| s.id == id).expect("listed");
        assert_eq!(
            row.preview.as_str(),
            "actually, summarise yesterday",
            "the first empty row took the preview: {:?}",
            row.preview
        );
    }

    // ---------------------------------------------------------------------------------------
    // `#509`: a bot's conversation is a session with `origin = bot:<name>` — the store, the
    // compaction, the cost ledger and this listing are reused, so the tests here hold the two
    // places the identity changes what the listing answers: whose list it is in, and what a
    // search returns.
    // ---------------------------------------------------------------------------------------

    #[test]
    fn a_bot_conversation_is_not_in_the_humans_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mine = store.new_id();
        store
            .append(&mine, &Message::user("the human asked this"))
            .unwrap();
        let theirs = store.bot_session("nox").unwrap();
        store
            .append(&theirs, &Message::user("the bot said this"))
            .unwrap();

        let listed: Vec<String> = store.list().unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(
            listed,
            vec![mine.clone()],
            "a bot's conversation left the sidebar alone"
        );

        // Archived ones are the other filter, and it does not smuggle bots back in.
        let archived: Vec<String> = store
            .list_with_archived()
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(archived, vec![mine], "`show archived` is not `show bots`");
    }

    // ---------------------------------------------------------------------------------------
    // `#1494`: the lane holds a pointer per conversation, not a derivation. `(bot, chat)` is the
    // key the standing grants already use, so a DM and a group with the same bot are two
    // conversations rather than one.
    // ---------------------------------------------------------------------------------------

    #[test]
    fn a_pointer_moves_the_lane_and_an_empty_one_is_the_bots_own_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let own = store.bot_session("nox").unwrap();

        // No pointer: exactly what every install had before this existed.
        assert_eq!(store.lane_pointer("nox", 42).unwrap(), None);
        assert_eq!(store.lane_session("nox", 42).unwrap(), own);

        // A pointer to a row the person wrote: the next turn lands in it.
        let mine = store.new_id();
        store
            .append(&mine, &Message::user("the human's conversation"))
            .unwrap();
        store.point_lane("nox", 42, &mine).unwrap();
        assert_eq!(store.lane_session("nox", 42).unwrap(), mine);

        // Dropping it is not deleting it: the row is still there and the lane is on its own again.
        store.drop_lane_pointer("nox", 42).unwrap();
        assert!(store.exists(&mine), "a pointer is not a copy");
        assert_eq!(store.lane_session("nox", 42).unwrap(), own);

        // A pointer at a filed row is not followed: filing something is not a way to keep talking.
        store.point_lane("nox", 42, &mine).unwrap();
        store.set_archived(&mine, true).unwrap();
        assert_eq!(store.lane_session("nox", 42).unwrap(), own);
    }

    #[test]
    fn a_dm_and_a_group_with_one_bot_keep_separate_pointers() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let first = store.new_id();
        store.append(&first, &Message::user("in the dm")).unwrap();
        let second = store.new_id();
        store
            .append(&second, &Message::user("in the group"))
            .unwrap();

        // 42 is the DM, -1001 the group: one bot, two conversations.
        store.point_lane("nox", 42, &first).unwrap();
        store.point_lane("nox", -1001, &second).unwrap();
        assert_eq!(store.lane_session("nox", 42).unwrap(), first);
        assert_eq!(store.lane_session("nox", -1001).unwrap(), second);

        // Moving one does not move the other.
        let elsewhere = store.new_id();
        store
            .append(&elsewhere, &Message::user("also the group"))
            .unwrap();
        store.point_lane("nox", -1001, &elsewhere).unwrap();
        assert_eq!(store.lane_session("nox", 42).unwrap(), first);
        assert_eq!(store.lane_session("nox", -1001).unwrap(), elsewhere);

        // Only a row that exists can be pointed at.
        assert!(store.point_lane("nox", 7, "1796000000000-4242-0").is_err());
        assert_eq!(store.lane_pointer("nox", 7).unwrap(), None);
    }

    /// `#1672`: two chats that have never moved still get a conversation each. Before this, both
    /// fell through to `bot_session`, so a DM and a group on one bot read and wrote one
    /// transcript while holding separate `(bot, chat)` grants — and `/new` in either filed the row
    /// the other was still reading.
    #[test]
    fn two_chats_that_never_moved_get_a_conversation_each() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());

        let dm = store.lane_session("nox", 42).unwrap();
        let group = store.lane_session("nox", -1001).unwrap();
        assert_ne!(dm, group, "a DM and a group shared one transcript");
        assert_eq!(
            store.lane_pointer("nox", 42).unwrap(),
            Some(dm.clone()),
            "the chat was left without a pointer to the row its turns land on"
        );
        assert_eq!(
            store.lane_pointer("nox", -1001).unwrap(),
            Some(group.clone())
        );

        // Asking again is the same conversation, not a third row.
        assert_eq!(store.lane_session("nox", 42).unwrap(), dm);
        assert_eq!(store.lane_session("nox", -1001).unwrap(), group);

        // Filing one leaves the other where it is.
        store.set_archived(&dm, true).unwrap();
        store.drop_lane_pointer("nox", 42).unwrap();
        let after = store.lane_session("nox", 42).unwrap();
        assert_ne!(
            after, group,
            "one chat's /new moved the other chat onto its conversation"
        );
        assert_eq!(store.lane_session("nox", -1001).unwrap(), group);
    }

    /// `#1672`: the bot's own conversation is adopted by the first chat that speaks — decided on
    /// the issue — so an install with one chat keeps the transcript it is reading today. A row
    /// some chat already points at is never adopted by another.
    #[test]
    fn the_first_chat_to_speak_adopts_the_bots_own_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let own = store.bot_session("nox").unwrap();
        store
            .append(&own, &Message::user("the history one chat already has"))
            .unwrap();

        assert_eq!(
            store.lane_session("nox", 42).unwrap(),
            own,
            "the first chat to speak was cut off from the conversation it had"
        );
        let group = store.lane_session("nox", -1001).unwrap();
        assert_ne!(group, own, "the second chat adopted a row already in use");
    }

    /// `#1494`: a lane may file its own conversation and nothing else.
    #[test]
    fn only_a_bots_own_row_is_the_lanes_to_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mine = store.new_id();
        store.append(&mine, &Message::user("mine")).unwrap();
        let theirs = store.bot_session("nox").unwrap();
        let other = store.bot_session("lux").unwrap();

        assert!(store.owns_bot_row("nox", &theirs).unwrap());
        assert!(
            !store.owns_bot_row("nox", &mine).unwrap(),
            "a native row is not the lane's"
        );
        assert!(
            !store.owns_bot_row("nox", &other).unwrap(),
            "another bot's is not either"
        );
        assert!(!store.owns_bot_row("nox", "1796000000000-4242-0").unwrap());
    }

    /// `#2469`: `owns_bot_row` swallowed `origin(id)`'s error with `.ok()`, so a store failure
    /// (an open that failed, `SQLITE_BUSY` past `busy_timeout`) read as "not owned by this bot" —
    /// and `/new` dropped the lane pointer and its grants rather than reporting the failure.
    #[test]
    fn a_store_error_is_not_read_as_a_row_this_bot_does_not_own() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        assert!(
            store.owns_bot_row("nox", "not an id").is_err(),
            "the error propagates instead of becoming `false`"
        );
    }

    /// `#1494`: the human's list carries a lane's conversation now — badged, not filtered — while
    /// `list()` keeps the old answer for the callers that still want it (the Bots tab's grouping,
    /// `--continue`).
    #[test]
    fn the_humans_list_carries_a_lanes_conversation_with_its_badge() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mine = store.new_id();
        store.append(&mine, &Message::user("mine")).unwrap();
        let theirs = store.bot_session("nox").unwrap();
        store.append(&theirs, &Message::user("the lane's")).unwrap();

        let listed = store.list_all().unwrap();
        assert_eq!(listed.len(), 2, "the lane's row is in the list: {listed:?}");
        let row = listed
            .iter()
            .find(|s| s.id == theirs)
            .expect("the lane's row");
        assert_eq!(row.tagged_label(), "[bot \u{b7} nox] the lane's");

        assert_eq!(
            store.list().unwrap().len(),
            1,
            "`list()` is the old answer, for the callers that still ask for it"
        );
    }

    #[test]
    fn list_bots_groups_every_conversation_under_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let first = store.bot_session("nox").unwrap();
        store.append(&first, &Message::user("one")).unwrap();
        // Cleared, then opened again: two conversations, one identity.
        for id in store.bot_sessions("nox").unwrap() {
            store.set_archived(&id, true).unwrap();
        }
        let second = store.bot_session("nox").unwrap();
        assert_ne!(
            first, second,
            "a cleared conversation is not the one reopened"
        );
        store.append(&second, &Message::user("two")).unwrap();

        // Another bot, and a human, so the grouping has something to leave out.
        let other = store.bot_session("lux").unwrap();
        store.append(&other, &Message::user("three")).unwrap();
        let mine = store.new_id();
        store.append(&mine, &Message::user("four")).unwrap();

        let bots = store.list_bots().unwrap();
        assert_eq!(bots.len(), 2, "one row per identity: {bots:?}");
        assert_eq!(bots[0].name, "lux", "newest activity first");
        let nox = bots.iter().find(|b| b.name == "nox").unwrap();
        assert_eq!(nox.sessions, 2, "both conversations counted");
        assert_eq!(nox.last_session, second, "the row opens the newest");
        assert_eq!(nox.messages, 1);
        assert!(
            !nox.archived,
            "one archived conversation is not a cleared bot"
        );
    }

    /// Two rows written in the same millisecond tie on `updated_ms`, and the tiebreak used to be
    /// `id DESC` — text, where `…-9` sorts above `…-10`. CI caught it once: a *cleared* bot
    /// conversation was listed as the bot's live one over the conversation opened after it. The
    /// tiebreak is the order the rows were stored in, so this holds for `sessions list` too.
    #[test]
    fn two_sessions_in_the_same_millisecond_are_ordered_by_when_they_were_stored() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.list().unwrap(); // the store exists before a row is written into it
        let at = 1_796_297_799_945_i64;
        // The pair the failure printed, and a human pair whose text order is the wrong way round.
        let rows = [
            ("1796297799945-11001-9", "bot:nox"),
            ("1796297799945-11001-10", "bot:nox"),
            ("1796297799945-11001-2", "native"),
            ("1796297799945-11001-11", "native"),
        ];
        store
            .with_db(|db| {
                for (id, origin) in rows {
                    db.conn.execute(
                        "INSERT INTO sessions (id, created_ms, updated_ms, messages, origin)
                         VALUES (?1, ?2, ?3, 1, ?4)",
                        params![id, at, at, origin],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let listed: Vec<String> = store.list().unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(
            listed,
            ["1796297799945-11001-11", "1796297799945-11001-2"],
            "a tie is broken by which row was stored later, not by its text"
        );

        let nox = store
            .list_bots()
            .unwrap()
            .into_iter()
            .find(|b| b.name == "nox")
            .expect("the bot's two conversations");
        assert_eq!(nox.sessions, 2);
        assert_eq!(
            nox.last_session, "1796297799945-11001-10",
            "the conversation opened second is the live one"
        );
    }

    #[test]
    fn list_bots_reports_the_newest_live_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        // An older conversation somebody pinned and then cleared, and the one opened after it:
        // the pin sorts it above the live row in the one listing `list_bots` reads (`#1544`).
        let pinned = store.bot_session("nox").unwrap();
        store.append(&pinned, &Message::user("one")).unwrap();
        store.set_pinned(&pinned, true).unwrap();
        store.set_archived(&pinned, true).unwrap();
        let live = store.bot_session("nox").unwrap();
        store.append(&live, &Message::user("two")).unwrap();

        let bot = store
            .list_bots()
            .unwrap()
            .into_iter()
            .find(|b| b.name == "nox")
            .expect("the bot's row");
        assert_eq!(bot.sessions, 2, "both conversations counted");
        assert_eq!(
            bot.last_session, live,
            "the tab opens the live conversation, not the pinned one it replaced"
        );
        assert_eq!(bot.messages, 1, "and describes that conversation");
        assert!(!bot.archived, "one live conversation is not a cleared bot");
    }

    #[test]
    fn a_search_leaves_a_bots_conversation_out_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mine = store.new_id();
        store
            .append(&mine, &Message::user("the vault code is in the drawer"))
            .unwrap();
        let bots = store.bot_session("nox").unwrap();
        store
            .append(&bots, &Message::user("the vault code is on the lane"))
            .unwrap();

        let found = store.search("vault", 10).unwrap();
        assert_eq!(
            found.len(),
            1,
            "the human's search found a bot's row: {found:?}"
        );
        assert_eq!(found[0].session_id, mine);

        let asked = store.search_with("vault", 10, true).unwrap();
        assert_eq!(
            asked.len(),
            2,
            "`bots = true` is how a bot's rows are asked for"
        );
        assert!(asked.iter().any(|h| h.session_id == bots));

        // A name search is the other half of the query: it must not leak one either.
        store
            .set_title(&bots, "never mention the vault", TitleSource::User)
            .unwrap();
        let named = store.search("never", 10).unwrap();
        assert!(
            named.is_empty(),
            "a bot's title answered the human's search: {named:?}"
        );
        let named = store.search_with("never", 10, true).unwrap();
        assert_eq!(named.len(), 1);
    }

    #[test]
    fn a_title_is_never_claimed_for_a_bot() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mine = store.new_id();
        store.append(&mine, &Message::user("hello")).unwrap();
        store
            .set_title(&mine, "derived name", TitleSource::Derived)
            .unwrap();
        assert!(
            store.claim_title_upgrade(&mine).unwrap(),
            "a person's conversation may be named by a model"
        );

        let bots = store.bot_session("nox").unwrap();
        store.append(&bots, &Message::user("hello")).unwrap();
        store
            .set_title(&bots, "derived name", TitleSource::Derived)
            .unwrap();
        assert!(
            !store.claim_title_upgrade(&bots).unwrap(),
            "a naming call per turn is the cost this rule exists to avoid"
        );
    }

    #[test]
    fn a_bot_conversation_says_which_bot_it_belongs_to() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.bot_session("nox").unwrap();
        store.append(&id, &Message::user("hello")).unwrap();
        // The row's own `origin` is where the send path reads the identity from, so that is what
        // is asserted on the store: one string, and a name that survives being spelled back into
        // a URL and a prompt.
        assert_eq!(store.origin(&id).unwrap().as_deref(), Some("bot:nox"));

        let info = SessionInfo {
            id,
            messages: 1,
            updated_ms: 0,
            preview: "hello".into(),
            title: None,
            origin: "bot:nox".into(),
            pinned: false,
            archived: false,
            cost: None,
            verdict: None,
            workspace: None,
        };
        assert_eq!(info.bot(), Some("nox"));
        assert!(info.is_bot());
        assert!(info.subagent().is_none());
        assert!(
            info.tagged_label().starts_with("[bot \u{b7} nox]"),
            "{}",
            info.tagged_label()
        );

        // A name with a colon in it is not a name: the origin parser refuses it rather than
        // reading it as two.
        let odd = SessionInfo {
            origin: "bot:a:b".to_string(),
            ..info
        };
        assert_eq!(odd.bot(), None);
        // An empty name is the other mistake: `bot:` with nobody behind it.
        let empty = SessionInfo {
            origin: "bot:".to_string(),
            ..odd
        };
        assert_eq!(empty.bot(), None);
    }

    // ---------------------------------------------------------------------------------------
    // `#171`: a flare run is N sessions with `origin = "flare:<run>:<n>"`, and the position in
    // that string is what a run listing orders by and what the lead's result cites.
    // ---------------------------------------------------------------------------------------

    #[test]
    fn a_flare_run_is_a_set_of_sessions_with_their_positions() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let run = "f-1";
        // Started out of order on purpose: the run starts them in whatever order slots free up,
        // and the listing still reads 1..N.
        let mut ids = Vec::new();
        for n in [2usize, 1, 3] {
            let id = store.new_id();
            store.begin_flare(&id, run, n).unwrap();
            store
                .append(&id, &Message::user(format!("flare {n} reading")))
                .unwrap();
            ids.push((n, id));
        }

        let listed = store.flares_of(run).unwrap();
        assert_eq!(
            listed
                .iter()
                .filter_map(|s| s.flare().map(|f| f.n))
                .collect::<Vec<_>>(),
            vec![1, 2, 3],
            "the run's order is the lead's order, not the order they finished"
        );
        assert_eq!(listed[0].flare().unwrap().run, run);
        assert!(
            listed[0].tagged_label().starts_with("[flare \u{b7} f-1/1]"),
            "{}",
            listed[0].tagged_label()
        );
        // A flare is not a subagent and not a bot: three prefixes, three answers.
        assert!(listed[0].subagent().is_none());
        assert!(!listed[0].is_bot());

        // Another run's flares are not this run's.
        let other = store.new_id();
        store.begin_flare(&other, "f-2", 1).unwrap();
        assert_eq!(store.flares_of(run).unwrap().len(), 3);

        // A run id carries no colon, because the position is the last field.
        let bad = store.new_id();
        assert!(store.begin_flare(&bad, "f:1", 1).is_err());
        // A row whose tail is not a number is not a flare this build wrote.
        let odd = SessionInfo {
            origin: "flare:run:two".into(),
            ..listed[0].clone()
        };
        assert!(odd.flare().is_none());
        assert!(SessionInfo {
            origin: "flare::1".into(),
            ..listed[0].clone()
        }
        .flare()
        .is_none());
    }

    #[test]
    fn a_search_leaves_a_flares_transcript_out_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let mine = store.new_id();
        store
            .append(&mine, &Message::user("the retry loop is in worker.rs"))
            .unwrap();
        let flare = store.new_id();
        store.begin_flare(&flare, "f-9", 1).unwrap();
        store
            .append(&flare, &Message::user("the retry loop is in pool.rs"))
            .unwrap();

        let found = store.search("retry", 10).unwrap();
        assert_eq!(found.len(), 1, "the human found a flare's row: {found:?}");
        assert_eq!(found[0].session_id, mine);

        let asked = store.search_with("retry", 10, true).unwrap();
        assert_eq!(
            asked.len(),
            2,
            "`children = true` is how those rows are asked for"
        );
    }

    #[test]
    fn a_flare_is_never_named_by_a_model() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store.begin_flare(&id, "f-3", 1).unwrap();
        store.append(&id, &Message::user("reading")).unwrap();
        store
            .set_title(&id, "derived name", TitleSource::Derived)
            .unwrap();
        assert!(
            !store.claim_title_upgrade(&id).unwrap(),
            "a transient worker does not get a paid naming call"
        );
    }

    /// Make the named statement fail, the way a crash or a full disk lands between two writes: a
    /// trigger on the second half of a pair the code claims is atomic (`#565`).
    fn refuse(store: &SessionStore, on: &str) {
        store
            .with_db(|db| {
                db.conn.execute_batch(&format!(
                    "CREATE TRIGGER refused {on} BEGIN SELECT RAISE(ABORT, 'refused by the test'); END"
                ))?;
                Ok(())
            })
            .unwrap();
    }

    /// `#774`: `delete` is what the dashboard, `sessions prune` and the API pruner call. Only the
    /// CLI's own command used to remove the pictures, so every other path left up to 2 GB of them
    /// behind a transcript that no longer existed.
    #[test]
    fn deleting_a_session_removes_its_pictures() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store.append(&id, &Message::user("hello there")).unwrap();
        let pictures = dir.path().join("attachments").join(&id);
        std::fs::create_dir_all(&pictures).unwrap();
        std::fs::write(pictures.join("a.png"), b"not really a png").unwrap();

        store.delete(&id).unwrap();
        assert!(
            !pictures.exists(),
            "the session went and its pictures stayed at {}",
            pictures.display()
        );
    }

    /// `#774`: a judgement row that will not decode was dropped by `flatten()`, so a goal's history
    /// shrank without a word and a goal with a bad row vanished from the sweeper's list — a goal
    /// that is not in that list is never continued.
    #[test]
    fn a_judgement_that_will_not_decode_is_an_error_not_a_dropped_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        let goal =
            crate::goals::Goal::new(&id, "ship the release", None, Some(5), 1_700_000_000_000);
        store.set_goal(&goal).unwrap();
        store
            .with_db(|db| {
                db.conn.execute(
                    // A blob where the reader expects text: what a migration that drifts a
                    // column's type leaves behind (`#774`).
                    "INSERT INTO goal_turns (session_id, turn, verdict, why, at_ms)
                     VALUES (?1, 1, x'00', NULL, 0)",
                    params![id],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store.goal_turns(&id).is_err(),
            "a row that will not decode is a read error"
        );
        assert!(
            store.live_goals().is_ok(),
            "the goal row itself decodes and stays listed"
        );
    }

    /// `#565`: `clear_goal` is two deletes under a comment claiming they were one. The second one
    /// is refused here, which is where a crash lands: with autocommit the goal had already gone
    /// and its judgements were left behind, to be inherited by the next goal this session sets.
    #[test]
    fn a_goal_clear_that_fails_on_its_last_delete_clears_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        let goal =
            crate::goals::Goal::new(&id, "ship the release", None, Some(5), 1_700_000_000_000);
        store.set_goal(&goal).unwrap();
        store
            .record_goal_turn(
                &id,
                &crate::goals::Judgement {
                    turn: 1,
                    verdict: "continue".into(),
                    why: None,
                    at_ms: 1_700_000_000_001,
                },
            )
            .unwrap();
        refuse(&store, "BEFORE DELETE ON goal_turns");

        assert!(
            store.clear_goal(&id).is_err(),
            "the second delete was refused, so the clear cannot report itself as done"
        );
        assert!(
            store.goal(&id).unwrap().is_some(),
            "the goal went on its own, leaving its judgements for the next goal to inherit"
        );
        assert_eq!(
            store.goal_turns(&id).unwrap().len(),
            1,
            "the judgements of a goal that was not cleared"
        );
    }

    /// `#565`: `set_goal` writes the session row and then the goal. Written apart, a failure
    /// between them left a session nobody opened, listed as an empty conversation; the row is
    /// there for the goal, so it goes with it.
    #[test]
    fn a_goal_that_cannot_be_saved_does_not_leave_a_session_behind() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        refuse(&store, "BEFORE INSERT ON goals");

        let goal = crate::goals::Goal::new(&id, "ship the release", None, None, 1_700_000_000_000);
        assert!(store.set_goal(&goal).is_err(), "the goal write was refused");

        let rows: i64 = store
            .with_db(|db| {
                Ok(db.conn.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(
            rows, 0,
            "the session row outlived the goal it was written for"
        );
    }

    /// `#565`: the answer on an `approvals` row and its `approval_log` entry are one act — the
    /// comment there said "written in the same transaction as the answer" and the code used two
    /// autocommit statements. When the log row cannot be written, the answer must not be left
    /// behind: the row is deleted once the answer is in the transcript, and "who let this
    /// through" would then have no answer at all.
    #[test]
    fn a_ruling_that_cannot_be_logged_does_not_land() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store.append(&id, &Message::user("run it")).unwrap();
        store
            .record_pending(
                &id,
                1,
                &[crate::approvals::Pending::new(
                    "c1",
                    "shell",
                    "rm -rf build".into(),
                    "{}".into(),
                )],
            )
            .unwrap();
        refuse(&store, "BEFORE INSERT ON approval_log");

        assert!(store
            .decide_pending(&id, 1, 0, &crate::approvals::Decision::Allow, "user")
            .is_err());

        let rows = store.pending_calls(&id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].decision, None,
            "the answer landed without the log row that says who gave it"
        );
    }

    /// `#563`: a session a person named can be named again. The rank rule kept the first user
    /// title forever, and `rename` blamed the id for a row that was open in front of the caller.
    #[test]
    fn a_session_a_person_named_can_be_named_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.new_id();
        store.append(&id, &Message::user("hello")).unwrap();
        store.rename(&id, "first name").unwrap();
        store.rename(&id, "second name").unwrap();
        let seen = store
            .with_db(|db| {
                Ok(db.conn.query_row(
                    "SELECT title, title_source FROM sessions WHERE id = ?1",
                    [&id],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                        ))
                    },
                )?)
            })
            .unwrap();
        assert_eq!(
            seen,
            (Some("second name".into()), Some("user".into())),
            "the second rename is the title, and it is still a person's"
        );
    }

    /// `#570`: the schema migration is one transaction. A crash between the `ALTER` and the
    /// `title_source` backfill used to leave the column committed with no backfill — every title
    /// that existed before it at rank 0, and the naming pass free to relabel somebody's session.
    /// Here the backfill is refused once, which is where that crash lands; then the trigger goes
    /// away and the store is opened again, as it would be after a restart.
    #[test]
    fn a_migration_that_fails_halfway_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let id = {
            let store = SessionStore::new(path.clone());
            let id = store.new_id();
            store.append(&id, &Message::user("hello")).unwrap();
            store.rename(&id, "typed by a person").unwrap();
            id
        };
        let db = path.join("sessions.db");
        {
            let conn = Connection::open(&db).unwrap();
            // The database an older build left behind: no title columns at all.
            conn.execute_batch(
                "ALTER TABLE sessions DROP COLUMN title_source;
                 ALTER TABLE sessions DROP COLUMN title_note;
                 CREATE TRIGGER no_backfill BEFORE UPDATE OF title_source ON sessions
                 BEGIN SELECT RAISE(ABORT, 'the backfill cannot run'); END;",
            )
            .unwrap();
        }

        let refused = SessionStore::new(path.clone()).list();
        assert!(
            refused.is_err(),
            "the migration cannot finish, so opening the store must fail"
        );

        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("DROP TRIGGER no_backfill").unwrap();
        }
        let store = SessionStore::new(path.clone());
        let source: Option<String> = store
            .with_db(|db| {
                Ok(db.conn.query_row(
                    "SELECT title_source FROM sessions WHERE id = ?1",
                    [&id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(
            source.as_deref(),
            Some("user"),
            "a title that existed before the column is a person's — the half-run migration left \
             it unranked, so the naming pass could have relabelled it"
        );
    }

    /// `#723`: a child the run delegated is a session the listing already shows, and its row —
    /// route, what it cost, whether it failed — survives the process that ran it. That is what
    /// lets the panel list a reopened session's children, and what the dashboard's children route
    /// reads.
    #[test]
    fn a_recorded_child_is_a_session_the_listing_shows_and_its_row_survives() {
        use crate::tools_delegate::ChildRun;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let parent = store.new_id();
        store
            .append(&parent, &Message::user("delegate it"))
            .unwrap();
        let first = store.new_id();
        let second = store.new_id();
        let third = store.new_id();
        store.begin_subagent(&first, &parent, "fast").unwrap();
        store.begin_subagent(&second, &parent, "big").unwrap();
        store.begin_subagent(&third, &parent, "slow").unwrap();
        for (id, route, failed, partial) in [
            (&first, "fast", false, false),
            (&second, "big", true, false),
            (&third, "slow", false, true),
        ] {
            store
                .record_child(
                    &parent,
                    &ChildRun {
                        route: route.into(),
                        session_id: id.clone(),
                        prompt_tokens: Some(100),
                        completion_tokens: Some(10),
                        iterations: 2,
                        failed,
                        partial,
                    },
                )
                .unwrap();
        }

        let rows = store.children(&parent).unwrap();
        assert_eq!(rows.len(), 3, "every child, in the order they finished");
        assert_eq!(rows[0].session_id, first);
        assert_eq!(rows[1].route, "big");
        assert!(rows[1].failed, "the failure is part of the record");
        assert!(!rows[1].partial, "a failed child did not stop on a budget");
        assert_eq!(rows[1].prompt_tokens, Some(100));
        // `#2431`: a child that stopped on its budget is recorded as partial, and is neither done
        // nor failed — the row says which it was after the process that ran it is gone.
        assert!(rows[2].partial, "the budget ending survives the process");
        assert!(!rows[2].failed, "a partial child is not a failed one");

        // A child is not a footnote: the listing `sessions` reads already shows it.
        let listed: Vec<String> = store.list().unwrap().into_iter().map(|s| s.id).collect();
        assert!(
            listed.contains(&first) && listed.contains(&second),
            "the children are not in the session listing"
        );
        // A session that delegated nothing answers an empty list, not an error.
        assert!(store.children(&second).unwrap().is_empty());
    }

    /// `#1395`: the import takes its write lock at `BEGIN`, not at its first `INSERT`.
    ///
    /// A `DEFERRED` transaction reads under a snapshot and asks for the write lock late, where a
    /// committed concurrent write makes the upgrade fail instantly — `busy_timeout` is not consulted
    /// for a snapshot that can no longer be extended, so the loser's whole `Db::open` failed. The
    /// probe is another connection, which can only start a write transaction if nobody holds the
    /// write lock yet.
    #[test]
    fn the_import_holds_the_write_lock_before_it_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(dir.path()).unwrap();
        let other = Connection::open(dir.path().join(DB_FILE)).unwrap();
        let tx = import_tx(&mut db.conn, dir.path()).unwrap();
        assert!(
            other.execute_batch("BEGIN IMMEDIATE").is_err(),
            "the import's lock is taken before its first read"
        );
        drop(tx);
        assert!(
            other.execute_batch("BEGIN IMMEDIATE").is_ok(),
            "and released with the transaction"
        );
    }

    /// `#1396`: a store told where the pictures are takes them with the transcript.
    ///
    /// The sibling guess `forget_beside` makes is the *legacy* layout — `<state_dir>/attachments`
    /// beside `<state_dir>/sessions` — and since `#1349` the store lives under the workspace, so
    /// `sessions prune` and the hourly API sweep left the files behind.
    #[test]
    fn deleting_a_session_takes_the_pictures_from_the_root_the_store_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let pictures = dir.path().join("workspace").join("attachments");
        let store = SessionStore::new(dir.path().join("state").join("sessions"))
            .with_attachments_root(Some(pictures.clone()));
        let id = store.new_id();
        store.append(&id, &Message::user("read this")).unwrap();
        let kept = crate::attachments::Store::new(pictures.clone(), u64::MAX)
            .keep_file(&id, "report.txt", "text/plain", b"the bytes")
            .unwrap();
        assert!(kept.path.exists());

        store.delete(&id).unwrap();
        assert!(
            !kept.path.exists(),
            "the file went with the session: {}",
            kept.path.display()
        );
        assert!(
            !pictures.join(&id).exists(),
            "and so did the directory it was in"
        );
    }

    /// `#1400`: a platform that cannot ask who holds a lock reports nothing as stale.
    ///
    /// On the non-Unix build the probe is a stub returning `false`, so every `<id>.lock` — a
    /// running session's included — looked like a leftover and `remove_stale_lock` would unlink it.
    /// This platform *can* probe, so the same file is a leftover here; both halves are asserted so
    /// the rule cannot be satisfied by returning nothing everywhere.
    #[test]
    fn a_lock_nobody_can_probe_is_not_reported_as_stale() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("s1.lock");
        std::fs::write(&lock, "pid 4711\n").unwrap();
        assert!(
            stale_locks_with(dir.path(), false).is_empty(),
            "unknown is not stale"
        );
        assert_eq!(
            stale_locks(dir.path()).len(),
            1,
            "the same file is a leftover where the probe answers"
        );
    }

    /// `#2408`: a finished run leaves no lock file behind, and a start sweeps the ones a crash
    /// or a restart left.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_lock_is_unlinked_and_a_sweep_clears_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let sessions = store.dir().to_path_buf();
        let wait = std::time::Duration::from_millis(0);
        let held = store.lock("held", wait).await.unwrap();
        assert!(sessions.join("held.lock").exists());

        // A lock file whose holder is gone: written directly, no flock on it.
        std::fs::write(sessions.join("orphan.lock"), "pid 999999\n").unwrap();

        // Drop of a live guard removes its own file.
        drop(store.lock("done", wait).await.unwrap());
        assert!(!sessions.join("done.lock").exists());

        // The sweep clears the orphan and leaves the live lock alone.
        assert_eq!(sweep_stale_locks(&sessions), 1);
        assert!(!sessions.join("orphan.lock").exists());
        assert!(sessions.join("held.lock").exists());
        drop(held);
        assert!(!sessions.join("held.lock").exists());
    }

    /// `#2426`: a pin is a row beside the transcript, so a fresh store opened on the same directory
    /// — the gateway after a restart — reads the same pin back. This is the restart survival the
    /// issue asks for, proved at the store: nothing about it lives in a process's memory.
    #[test]
    fn a_session_pin_survives_a_reopened_store() {
        let dir = tempfile::tempdir().unwrap();
        let id = "1796939987426-1677740-6";
        {
            let store = store(dir.path());
            transcript(&store, id);
            store
                .save_session_pin(
                    id,
                    &SessionPin {
                        route: Some("ollama-cloud".into()),
                        model: Some("deepseek-v4.1-flash:1214".into()),
                        at_ms: 0,
                    },
                )
                .unwrap();
        }
        // A second store on the same directory: what a restarted gateway has.
        let reopened = store(dir.path());
        let pin = reopened.session_pin(id).unwrap().expect("the pin");
        assert_eq!(pin.route.as_deref(), Some("ollama-cloud"));
        assert_eq!(pin.model.as_deref(), Some("deepseek-v4.1-flash:1214"));
        // `save_session_pin` stamps the write, so the row says when the pick happened.
        assert!(pin.at_ms > 0, "the write is stamped: {}", pin.at_ms);
    }

    /// `#2567`: a pin written before the first turn needs a row to sit on. `ensure_row` creates
    /// the empty row a first message would, so the pin lands, and it is a no-op on a session that
    /// already has one. `save_session_pin` itself still refuses an unknown id — the fix is the
    /// caller making the row, not the store accepting a pin for nothing.
    #[test]
    fn ensure_row_lets_a_pin_be_written_before_the_first_turn() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = "1798223919676-414385-0";
        assert!(!store.exists(id), "nothing has created the session yet");

        // Without the row the pin is refused — the failure the TUI used to report.
        let refused = store.save_session_pin(
            id,
            &SessionPin {
                route: None,
                model: Some("pc1/mistral-5-nano".into()),
                at_ms: 0,
            },
        );
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| format!("{e}").contains("no such session")),
            "{refused:?}"
        );

        store.ensure_row(id).unwrap();
        assert!(store.exists(id), "the row is there now");
        store
            .save_session_pin(
                id,
                &SessionPin {
                    route: None,
                    model: Some("pc1/mistral-5-nano".into()),
                    at_ms: 0,
                },
            )
            .unwrap();
        let pin = store.session_pin(id).unwrap().expect("the pin");
        assert_eq!(pin.model.as_deref(), Some("pc1/mistral-5-nano"));

        // A second call keeps the row and whatever the session has written since.
        store.ensure_row(id).unwrap();
        assert_eq!(
            store.last_seq(id).unwrap(),
            -1,
            "the row is still the empty one, not a second row"
        );
    }

    /// `#2426`: a fresh session has no row and therefore no pin — the reset `/new` relies on. And
    /// one session's pin is invisible to another, which is the isolation the issue asks for.
    #[test]
    fn a_pin_is_per_session_and_a_new_one_starts_unpinned() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let picked = "1796939987426-1677740-6";
        let fresh = "1796939987427-1677740-7";
        transcript(&store, picked);
        transcript(&store, fresh);

        store
            .save_session_pin(
                picked,
                &SessionPin {
                    route: Some("pc1".into()),
                    model: Some("qwen-3.8-125b".into()),
                    at_ms: 0,
                },
            )
            .unwrap();

        let other = store.session_pin(fresh).unwrap();
        assert!(other.is_none(), "a new session inherits nothing: {other:?}");
        assert_eq!(
            store.session_pin(picked).unwrap().unwrap().route.as_deref(),
            Some("pc1")
        );
    }

    /// `#2426`: a pin that names neither a route nor a model is the absence of a pin — the row is
    /// deleted rather than kept empty, so "unpinned" is one state and not two.
    #[test]
    fn an_empty_pin_deletes_the_row_and_clears_a_pin() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = "1796939987426-1677740-6";
        transcript(&store, id);
        store
            .save_session_pin(
                id,
                &SessionPin {
                    route: Some("pc1".into()),
                    model: None,
                    at_ms: 0,
                },
            )
            .unwrap();
        assert!(store.session_pin(id).unwrap().is_some());

        store
            .save_session_pin(
                id,
                &SessionPin {
                    route: None,
                    model: None,
                    at_ms: 0,
                },
            )
            .unwrap();
        assert!(store.session_pin(id).unwrap().is_none());
        // Clearing again is not an error: `/new` and a lane reset both clear a pin that may be gone.
        store.clear_session_pin(id).unwrap();
    }

    /// `#2608`: the breaker's memory survives a restart. A route benched in one process is still
    /// benched in the next one — which is the whole point, because the state used to live in a
    /// `Mutex` on a per-run `Router` and died with the run.
    #[test]
    fn a_benched_route_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let now = crate::route_health::now_ms();
        let bench = crate::route_health::after_failure(
            &crate::route_health::Health {
                route: "pc1".into(),
                ..crate::route_health::Health::default()
            },
            crate::route_health::Bench::Transient,
            now,
            "timeout",
            1,
            0,
            None,
        );
        {
            // The first process: it writes the bench and goes away.
            let store = store(dir.path());
            store.set_route_health(&bench).unwrap();
        }
        // The second one: a fresh store over the same directory, which is what a restart is.
        let store = store(dir.path());
        let read = store.route_health("pc1").unwrap();
        assert!(read.is_open(now), "{read:?}");
        assert_eq!(read.last_error.as_deref(), Some("timeout"));
        assert!(read.trips >= 1);
    }

    /// `#2608`: a route with no row reads as a usable route, not as an error — "never failed" and
    /// "recovered" are the same fact, and a caller should not have to special-case the first.
    #[test]
    fn a_route_with_no_row_is_a_usable_route() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let h = store.route_health("never-failed").unwrap();
        assert_eq!(h.route, "never-failed");
        assert!(!h.is_open(crate::route_health::now_ms()));
        assert!(store.route_healths().unwrap().is_empty());
    }

    /// `#2608`: a success clears the row by deleting it, so "no row" cannot come to mean two
    /// different things. `--reset` removes one too, and says whether there was one to remove.
    #[test]
    fn a_cleared_route_leaves_no_row_behind() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = crate::route_health::now_ms();
        store
            .set_route_health(&crate::route_health::after_failure(
                &crate::route_health::Health {
                    route: "pc1".into(),
                    ..crate::route_health::Health::default()
                },
                crate::route_health::Bench::Billing,
                now,
                "HTTP 402",
                3,
                0,
                None,
            ))
            .unwrap();
        assert_eq!(store.route_healths().unwrap().len(), 1);

        // The operator reset: one call, and it reports whether anything was there.
        assert!(store.reset_route_health("pc1").unwrap());
        assert!(
            !store.reset_route_health("pc1").unwrap(),
            "and once is enough"
        );
        assert!(store.route_healths().unwrap().is_empty());

        // A success does the same thing without the verb.
        store
            .set_route_health(&crate::route_health::after_failure(
                &crate::route_health::Health {
                    route: "pc1".into(),
                    ..crate::route_health::Health::default()
                },
                crate::route_health::Bench::Transient,
                now,
                "HTTP 503",
                1,
                0,
                None,
            ))
            .unwrap();
        assert_eq!(store.route_healths().unwrap().len(), 1);
        store
            .set_route_health(&crate::route_health::after_success_named("pc1"))
            .unwrap();
        assert!(store.route_healths().unwrap().is_empty());
    }

    /// `#2608`: a terminal row stays open however long passes, and it sorts first — a benched
    /// credential is the row a person needs to see before a cooling-off window.
    #[test]
    fn a_terminal_route_sorts_first_and_never_expires() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = crate::route_health::now_ms();
        for (route, bench) in [
            ("transient", crate::route_health::Bench::Transient),
            ("revoked", crate::route_health::Bench::Revoked),
        ] {
            store
                .set_route_health(&crate::route_health::after_failure(
                    &crate::route_health::Health {
                        route: route.into(),
                        ..crate::route_health::Health::default()
                    },
                    bench,
                    now,
                    "HTTP 401",
                    1,
                    0,
                    None,
                ))
                .unwrap();
        }
        let rows = store.route_healths().unwrap();
        assert_eq!(rows[0].route, "revoked", "the terminal one sorts first");
        assert!(rows[0].is_open(now + 10 * 365 * 24 * 3600 * 1000));
    }

    /// `#2637`: the read-modify-write of a route's health runs under the store's own lock, so two
    /// concurrent failures advance the ladder **once each** instead of both reading `fails = 0`.
    ///
    /// The router used to read the row, wait on the network call and write the result back, so two
    /// runs sharing `sessions.db` (the gateway agent and a `delegate`/cron probe) both saw
    /// `trips = 1` and both wrote `trips = 2` — skipping a rung — and a late failure could
    /// overwrite a success that had just cleared the row.
    #[test]
    fn a_route_health_transition_is_one_lock_and_two_runs_do_not_lose_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let now = crate::route_health::now_ms();
        let policy = crate::router::HealthPolicy {
            soft_trip_after: 1,
            cooldown_secs: 0,
        };
        let log: std::sync::Arc<dyn crate::router::HealthLog> = std::sync::Arc::new(store.clone());

        // Two failures that both read the row before either wrote: the ladder must count two, not
        // one, and the second failure must see the first.
        let fail = |log: &dyn crate::router::HealthLog| {
            log.fail(
                "pc1",
                crate::route_health::Bench::Transient,
                now,
                "HTTP 503",
                policy,
                None,
            );
        };
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| fail(log.as_ref()));
            }
        });

        let row = store.route_health("pc1").unwrap();
        assert_eq!(
            row.trips, 2,
            "two failures are two rungs, even when they race: {row:?}"
        );
        assert_eq!(row.fails, 2, "and both are counted: {row:?}");
        assert!(row.is_open(now), "the route is benched: {row:?}");

        // And a success after them clears the row, not merges with it — the next read is a
        // never-failed route.
        log.write(&crate::route_health::after_success_named("pc1"));
        assert!(
            store.route_healths().unwrap().is_empty(),
            "a success deletes the row rather than writing zeroes"
        );
    }

    /// `#2426`: a pin holds a route *name* and a model *name* and never a credential. The row is
    /// read straight out of SQLite here — if a secret ever reached it, this is what would see it.
    #[test]
    fn a_pin_row_holds_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = "1796939987426-1677740-6";
        transcript(&store, id);
        store
            .save_session_pin(
                id,
                &SessionPin {
                    route: Some("default".into()),
                    model: Some("mmnuc/qwen4-35b-a3b".into()),
                    at_ms: 0,
                },
            )
            .unwrap();

        let db = dir.path().join("sessions").join("sessions.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT route, model FROM session_pins WHERE session_id = ?1")
            .unwrap();
        let (route, model): (Option<String>, Option<String>) = stmt
            .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        // The schema has no column that could hold a key, and these are the only two values in it.
        assert_eq!(route.as_deref(), Some("default"));
        assert_eq!(model.as_deref(), Some("mmnuc/qwen4-35b-a3b"));
        let mut cols = conn
            .prepare("SELECT name FROM pragma_table_info('session_pins')")
            .unwrap();
        let names: Vec<String> = cols
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            names,
            vec!["session_id", "route", "model", "at_ms"],
            "a pin row has no column a credential could hide in"
        );
    }

    /// `#2425`: the sidebar asks one question of the append-only table — which route served each
    /// session's newest turn — and gets one row per session in one read: the highest `at_ms`
    /// wins, so a session that hopped keeps the hop, and a session with no turns is absent.
    #[test]
    fn the_newest_recorded_turn_wins_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let a = "1796939987426-1677740-6";
        let b = "1796939987426-1677741-6";
        transcript(&store, a);
        transcript(&store, b);
        let row = |turn: usize, at_ms: u64, served_by: &str| TurnRoute {
            turn,
            at_ms,
            route: "default".into(),
            model: "mmnuc/muse-glimmer-1.5-30b".into(),
            served_by: served_by.into(),
            ..TurnRoute::default()
        };
        store
            .record_turn_route(a, &row(1, 1_000, "primary"))
            .unwrap();
        store
            .record_turn_route(a, &row(2, 2_000, "ollama-cloud"))
            .unwrap();
        store.record_turn_route(b, &row(1, 1_500, "pc1")).unwrap();

        let newest = store.last_turn_routes().unwrap();
        assert_eq!(newest.len(), 2, "one row per session that has a turn");
        assert_eq!(newest[a].served_by, "ollama-cloud");
        assert_eq!(newest[a].turn, 2);
        assert_eq!(newest[b].served_by, "pc1", "a hop is kept, not flattened");
        assert!(!newest.contains_key("never-ran"), "no turn, no row");
    }

    /// `#2425`: which model served session X turn N is a query on an append-only table, not an
    /// inference from `window_tokens`. The rows accumulate — the last one does not overwrite the
    /// turn before it the way `last_cost` does.
    #[test]
    fn every_turn_route_is_a_row_and_they_accumulate() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = "1796939987426-1677740-6";
        transcript(&store, id);

        let row = |turn: usize, route: &str, served_by: &str, at_ms: u64| TurnRoute {
            turn,
            at_ms,
            route: route.into(),
            model: "mmnuc/qwen4-35b-a3b".into(),
            served_by: served_by.into(),
            prompt_tokens: Some(1000 + turn as u64),
            completion_tokens: Some(50),
            cached_tokens: Some(200),
            window_tokens: Some(327_680),
            effort: Some("medium".into()),
            hop_kind: None,
        };
        store
            .record_turn_route(id, &row(1, "default", "primary", 100))
            .unwrap();
        // Turn 2 started on `default` and was served by a fallback hop to `pc1`.
        store
            .record_turn_route(id, &row(2, "default", "pc1", 200))
            .unwrap();

        let rows = store.turn_routes(id).unwrap();
        assert_eq!(rows.len(), 2, "the history keeps every turn: {rows:?}");
        assert_eq!(rows[0].served_by, "primary");
        assert_eq!(rows[1].served_by, "pc1", "a hop is named, not inferred");
        assert_eq!(rows[1].route, "default", "the route in force is kept too");
        assert_eq!(rows[1].prompt_tokens, Some(1002));
        assert_eq!(rows[0].at_ms, 100);
    }

    /// `#2425`: the turn history of one session says nothing about another's.
    #[test]
    fn turn_routes_are_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let a = "1796939987426-1677740-6";
        let b = "1796939987427-1677740-7";
        transcript(&store, a);
        transcript(&store, b);
        store
            .record_turn_route(
                a,
                &TurnRoute {
                    turn: 1,
                    at_ms: 1,
                    route: "default".into(),
                    model: "m".into(),
                    served_by: "primary".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(store.turn_routes(a).unwrap().len(), 1);
        assert!(store.turn_routes(b).unwrap().is_empty());
    }

    /// `#2697`: a `sessions.db` from before `turn_routes.effort` existed gains the column in
    /// place without touching pre-existing rows (`effort: None`, never guessed) and creates
    /// `session_effort` beside `session_pins`.
    #[test]
    fn a_database_from_before_turn_effort_gains_the_column_in_place() {
        let dir = tempfile::tempdir().unwrap();
        {
            let dir = dir.path().join("sessions");
            std::fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join(DB_FILE)).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
                   title TEXT, preview TEXT, messages INTEGER NOT NULL DEFAULT 0,
                   origin TEXT NOT NULL DEFAULT 'native');
                 CREATE TABLE turn_routes (
                   session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                   turn INTEGER NOT NULL, at_ms INTEGER NOT NULL,
                   route TEXT NOT NULL, model TEXT NOT NULL, served_by TEXT NOT NULL,
                   prompt_tokens INTEGER, completion_tokens INTEGER,
                   cached_tokens INTEGER, window_tokens INTEGER,
                   PRIMARY KEY (session_id, turn, at_ms));
                 INSERT INTO sessions (id, created_ms, updated_ms, preview, messages, origin)
                   VALUES ('s1', 1, 2, 'old session', 1, 'native');
                 INSERT INTO turn_routes (session_id, turn, at_ms, route, model, served_by)
                   VALUES ('s1', 1, 10, 'default', 'pc1/mistral-5-nano', 'primary');",
            )
            .unwrap();
        }
        let store = store(dir.path());
        let old = store
            .last_turn_route("s1")
            .unwrap()
            .expect("old turn_routes row still reads");
        assert_eq!(old.model, "pc1/mistral-5-nano");
        assert_eq!(
            old.effort, None,
            "an older row has no recorded effort and must not guess one"
        );

        store
            .record_turn_route(
                "s1",
                &TurnRoute {
                    turn: 2,
                    at_ms: 20,
                    route: "default".into(),
                    model: "pc1/mistral-5-nano".into(),
                    served_by: "primary".into(),
                    effort: Some("high".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let newest = store.last_turn_route("s1").unwrap().unwrap();
        assert_eq!(newest.turn, 2);
        assert_eq!(newest.effort.as_deref(), Some("high"));

        store.save_session_effort("s1", Some("low")).unwrap();
        assert_eq!(
            store
                .session_effort("s1")
                .unwrap()
                .unwrap()
                .effort
                .as_deref(),
            Some("low")
        );
    }

    /// `#2697`: per-session effort overrides are isolated per session, distinguish an explicit
    /// file-default reset from "never set", and preserve `effort` across `mark_session_model_cleared`.
    #[test]
    fn session_effort_is_per_session_and_preserves_resets() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let a = "1796939987426-1677740-6";
        let b = "1796939987427-1677740-7";
        transcript(&store, a);
        transcript(&store, b);

        assert!(store.session_effort(a).unwrap().is_none());
        store.save_session_effort(a, Some("high")).unwrap();
        let row_a = store.session_effort(a).unwrap().unwrap();
        assert_eq!(row_a.effort.as_deref(), Some("high"));
        assert!(row_a.effort_at_ms.is_some());
        assert!(store.session_effort(b).unwrap().is_none());

        store.mark_session_model_cleared(a).unwrap();
        let row_a = store.session_effort(a).unwrap().unwrap();
        assert_eq!(row_a.effort.as_deref(), Some("high"));
        assert!(row_a.model_cleared_at_ms.is_some());

        store.save_session_effort(a, None).unwrap();
        let row_a = store.session_effort(a).unwrap().unwrap();
        assert_eq!(row_a.effort, None);
        assert!(row_a.effort_at_ms.is_some());
        assert!(row_a.model_cleared_at_ms.is_some());
    }

    /// `#3016`: a tag is a row per session, many per session, and it outlives the process that
    /// wrote it — the three facts the rail's filter is built on. Adding one twice is one row; the
    /// tag's shape is the store's rule, not each surface's.
    #[test]
    fn a_session_carries_many_tags_that_outlive_the_store_that_wrote_them() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let a = "1796939987426-1677740-6";
        let b = "1796939987427-1677740-7";
        transcript(&s, a);
        transcript(&s, b);

        assert!(s.session_tags(a).unwrap().is_empty());
        s.add_tag(a, "release").unwrap();
        s.add_tag(a, "audit").unwrap();
        assert_eq!(
            s.session_tags(a).unwrap(),
            vec!["audit".to_string(), "release".to_string()],
            "both tags, sorted so a row draws in one order"
        );
        // Adding one twice is one row, not an error and not a duplicate.
        s.add_tag(a, "release").unwrap();
        assert_eq!(s.session_tags(a).unwrap().len(), 2);
        // Another session is untouched.
        assert!(s.session_tags(b).unwrap().is_empty());

        // The list read the rail draws from: one query, and a session with no tags is absent
        // rather than present with an empty list.
        let all = s.all_session_tags().unwrap();
        assert_eq!(all.get(a).map(Vec::len), Some(2));
        assert!(!all.contains_key(b));
        assert_eq!(s.all_tag_names().unwrap(), vec!["audit", "release"]);

        // A fresh store on the same directory is what a reload is.
        let reloaded = store(dir.path());
        assert_eq!(
            reloaded.session_tags(a).unwrap(),
            vec!["audit".to_string(), "release".to_string()],
            "the tag is a row in the store, not memory in a process"
        );

        // Taking one off leaves the other, and says whether it was there.
        assert!(s.remove_tag(a, "release").unwrap());
        assert!(!s.remove_tag(a, "release").unwrap(), "already gone");
        assert_eq!(s.session_tags(a).unwrap(), vec!["audit".to_string()]);

        // The shape is the store's rule.
        assert!(s.add_tag(a, "").is_err());
        assert!(s.add_tag(a, "two words").is_err());
        assert!(s.add_tag(a, &"x".repeat(MAX_TAG_CHARS + 1)).is_err());
        assert!(s.add_tag("no-such-session", "release").is_err());
        // And a tag that was fine is unchanged by the refusals above.
        assert_eq!(s.session_tags(a).unwrap(), vec!["audit".to_string()]);
    }

    // ---------------------------------------------------------------------------------------
    // `#2994`: a session records the project it ran in, so `-c` and the rail are not a coin flip
    // across projects.
    // ---------------------------------------------------------------------------------------

    #[test]
    fn a_session_records_the_workspace_it_was_created_in() {
        let dir = tempfile::tempdir().unwrap();
        let project_a = "/tmp/one-project";
        let s = store(dir.path()).in_workspace(Some(PathBuf::from(project_a)));

        // Both create paths, because a session reaches its row through two of them: `append`
        // writes a `native` row itself, and `begin_bot`/`begin_subagent` go through `begin_row`.
        let typed = s.new_id();
        s.append(&typed, &Message::user("hello")).unwrap();
        let bot = s.bot_session("nox").unwrap();
        s.append(&bot, &Message::user("hello")).unwrap();

        let rows = s.list_all().unwrap();
        let typed_row = rows.iter().find(|r| r.id == typed).expect("the typed row");
        assert_eq!(
            typed_row.workspace.as_deref(),
            Some(project_a),
            "a session a person typed records the project it was typed in"
        );
        let bot_row = rows.iter().find(|r| r.id == bot).expect("the bot row");
        assert_eq!(bot_row.workspace.as_deref(), Some(project_a));

        // `origin = 'api'`, a subagent child and a flare child have no project of their own, and
        // the issue's rule is that they stay NULL rather than inherit a guess.
        let api = s.new_id();
        s.begin_api(&api).unwrap();
        let child = s.new_id();
        s.begin_subagent(&child, &typed, "fast").unwrap();
        let flare = s.new_id();
        s.begin_flare(&flare, "f-1", 1).unwrap();
        let rows = s.list_all().unwrap();
        for (id, what) in [
            (&api, "an api call"),
            (&child, "a subagent"),
            (&flare, "a flare"),
        ] {
            let row = rows.iter().find(|r| r.id == *id).expect(what);
            assert_eq!(
                row.workspace, None,
                "{what} has no workspace of its own — it stays NULL"
            );
        }

        // A store never told which project it writes for records none: that is a NULL row, and
        // NULL matches every workspace (`SessionInfo::in_workspace`) — which is what keeps a bare
        // store's sessions, and every session written before this column existed, in `-c`.
        let bare = store(dir.path());
        let loose = bare.new_id();
        bare.append(&loose, &Message::user("hello")).unwrap();
        let found = s
            .list_all()
            .unwrap()
            .into_iter()
            .find(|r| r.id == loose)
            .expect("the row the bare store wrote");
        assert_eq!(found.workspace, None);
        assert!(
            found.in_workspace(project_a),
            "an unrecorded workspace matches every workspace"
        );

        // And the rule itself: a row that recorded one matches only that one, and a row that
        // recorded none matches every one.
        assert!(typed_row.in_workspace(project_a));
        assert!(!typed_row.in_workspace("/tmp/another-project"));
    }

    #[test]
    fn the_migration_adds_the_workspace_column_and_changes_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let (a, b) = {
            let store = SessionStore::new(path.clone()).in_workspace(Some(PathBuf::from("/tmp/a")));
            let a = store.new_id();
            store.append(&a, &Message::user("one")).unwrap();
            let b = store.new_id();
            store.append(&b, &Message::user("two")).unwrap();
            store.rename(&a, "named before the migration").unwrap();
            store.add_tag(&b, "kept").unwrap();
            (a, b)
        };
        let db = path.join("sessions.db");
        // Every column the migration must leave exactly as it found them — everything but the one
        // it adds. A tuple alias rather than a struct: this is a comparison, not a shape the store
        // hands out, and the read sits beside it.
        type Snapshot = (String, Option<String>, i64, Option<String>, i64);
        // The database an older build left behind: no `workspace` column at all, so both rows
        // are what this install's 496 rows are.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("ALTER TABLE sessions DROP COLUMN workspace")
                .unwrap();
        }
        let before: Vec<Snapshot> = {
            let conn = Connection::open(&db).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT id, title, messages, preview, updated_ms FROM sessions ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
        };
        // Opening the store is what runs the migration.
        let store = SessionStore::new(path.clone());
        let rows = store.list_all().unwrap();
        assert_eq!(rows.len(), 2, "the rows are all still there");
        for row in &rows {
            assert_eq!(
                row.workspace, None,
                "a row written before the column existed keeps NULL, which matches every workspace"
            );
        }
        assert_eq!(
            rows.iter().find(|r| r.id == a).map(|r| r.title.clone()),
            Some(Some("named before the migration".to_string())),
            "the title survived"
        );
        assert_eq!(
            store.session_tags(&b).unwrap(),
            vec!["kept".to_string()],
            "the tags survived"
        );
        let after: Vec<Snapshot> = {
            let conn = Connection::open(&db).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT id, title, messages, preview, updated_ms FROM sessions ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
        };
        assert_eq!(
            before, after,
            "the migration adds one column and rewrites nothing else"
        );
        // Additive: the old rows are still findable by the filter the upgrade must not empty.
        assert!(store
            .list_all()
            .unwrap()
            .iter()
            .all(|r| r.in_workspace("/tmp/a")));
    }
}
