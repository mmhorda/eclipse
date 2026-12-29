//! `/restart` and `/upgrade`: the two verbs whose work replaces the process answering them
//! (`#1612`, `#1613`).
//!
//! Both verbs have the same three moves, and this module is where each move lives once:
//!
//! 1. **Answer first.** The line/message lands and the turn ends — so this module is never called
//!    from inside the answer, only after it. A front that queues before it has spoken loses the
//!    answer with the process.
//! 2. **Detach.** The work runs outside the gateway's cgroup, or systemd kills it with the unit it
//!    is supposed to replace. `setsid`/`nohup` do not escape a cgroup kill; a transient unit does
//!    (`systemd-run --user --unit=eclipse-<verb>-<short> --collect -- …`). Measured on the lab box
//!    2026-12-11: systemd 257, user manager running, `eclipse-gateway.service` a user unit, and a
//!    `systemd-run --user` probe starting as a sibling. There is deliberately **no fallback path**
//!    for a box without a user manager: a `--system` unit is Max's decision, not this module's, so
//!    `queue` fails and the front says so in its answer.
//! 3. **Report back.** Whichever binary is about to restart the gateway writes
//!    `<state>/maintenance.last` *before* the restart ([`note_before_restart`]); the gateway that
//!    comes up reads it once ([`take_marker`]), posts one line to the front that asked, and clears
//!    it. Silence after a restart is the defect a person actually notices.
//!
//! Both verbs ask the binary rather than re-implementing it: the detached unit runs
//! `eclipse gateway restart` or `eclipse upgrade`. `restart` is **not** stop+start (`stop` is
//! `disable --now`, so composing it would disable the gateway on the way past), and `upgrade`
//! already restarts the gateway itself (`#184`) — a second restart from here would be two.
//!
//! `/restart` is one verb doing one thing: no config reload, no upgrade, no session clearing.

use crate::commands::Front;
use crate::error::Result;
use crate::session::{held_locks, HeldLock};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// `<state>/maintenance.last`: what just happened, for the gateway that comes up next.
pub const MARKER_FILE: &str = "maintenance.last";
/// `<state>/maintenance.pending`: the unit that was queued and has not finished yet.
const PENDING_FILE: &str = "maintenance.pending";

/// A marker older than this is not an announcement, it is an old file: a gateway restart ten
/// minutes from now was not asked for by anybody and must not speak for a request it never saw.
pub const MAX_AGE_SECS: u64 = 600;

/// How long a marker counts as a request in flight before systemd is asked about its unit
/// (`#2358`): the marker is linked *before* `systemd-run` is spawned, so for a moment the unit is
/// neither listed by the bus nor absent, and a second front that read that moment as "nothing
/// queued" deleted the marker and spawned a duplicate unit under a name of its own.
pub const SPAWN_GRACE_SECS: u64 = 15;

/// How long a detached upgrade waits for live runs to end before it gives up and says so
/// (`#1612`): the lock exists so a session is not lost, so the answer is to wait, never to
/// override it. Five minutes is long enough for a turn to end and short enough that nobody is
/// left wondering.
pub const LOCK_WAIT_SECS: u64 = 300;

/// The environment a detached unit carries to the binary it runs. One spelling, so the writer
/// ([`note_before_restart`]) and the reader cannot drift.
pub const ENV_VERB: &str = "ECLIPSE_MAINTENANCE_VERB";
pub const ENV_FRONT: &str = "ECLIPSE_MAINTENANCE_FRONT";
pub const ENV_CHAT: &str = "ECLIPSE_MAINTENANCE_CHAT";
pub const ENV_BOT: &str = "ECLIPSE_MAINTENANCE_BOT";
pub const ENV_STATE: &str = "ECLIPSE_MAINTENANCE_STATE";
/// The version that was serving when the request was queued (`#2409`), so the back line can say
/// `(was 0.37.7)`. Empty when the front could not tell.
pub const ENV_FROM: &str = "ECLIPSE_MAINTENANCE_FROM";
/// Live turns at the moment the request was queued (`#2409`), as a decimal count.
pub const ENV_TURNS: &str = "ECLIPSE_MAINTENANCE_TURNS";

/// Which maintenance verb, in the words the marker, the unit name and the env var all use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Restart,
    Upgrade,
}

impl Verb {
    /// The word this verb is called by everywhere a person or a file can see it.
    pub fn word(self) -> &'static str {
        match self {
            Verb::Restart => "restart",
            Verb::Upgrade => "upgrade",
        }
    }

    pub fn from_word(word: &str) -> Option<Verb> {
        match word {
            "restart" => Some(Verb::Restart),
            "upgrade" => Some(Verb::Upgrade),
            _ => None,
        }
    }

    /// Present participle, for the line the person reads while it happens.
    pub fn doing(self) -> &'static str {
        match self {
            Verb::Restart => "restarting",
            Verb::Upgrade => "upgrading",
        }
    }
}

/// Who asked, so the "back" line can be addressed to them and nobody else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    pub front: Front,
    /// The chat to answer in, for a lane that has one.
    pub chat: Option<String>,
    /// The bot that owns that chat: a token belongs to a bot, not to the gateway.
    pub bot: Option<String>,
    /// The version serving when the request was queued (`#2409`).
    pub from: String,
    /// Live turns when the request was queued (`#2409`).
    pub turns: usize,
}

impl Who {
    pub fn new(front: Front) -> Who {
        Who {
            front,
            chat: None,
            bot: None,
            from: String::new(),
            turns: 0,
        }
    }

    pub fn in_chat(front: Front, bot: impl Into<String>, chat: impl Into<String>) -> Who {
        Who {
            front,
            chat: Some(chat.into()),
            bot: Some(bot.into()),
            from: String::new(),
            turns: 0,
        }
    }

    /// Attach the version being replaced and the live-turn count (`#2409`).
    pub fn facts(mut self, from: impl Into<String>, turns: usize) -> Who {
        self.from = from.into();
        self.turns = turns;
        self
    }
}

/// `<state>/maintenance.last`, as it is written and read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    /// `restart` or `upgrade` ([`Verb::word`]).
    pub verb: String,
    /// The version that will be serving after the restart, when it is known. Empty means "the
    /// writer could not tell" — the startup line then reports its own version and the age check
    /// alone decides whether the marker is still current.
    #[serde(default)]
    pub version: String,
    /// Unix seconds, when the restart was asked for.
    pub at: u64,
    /// The front that asked: `tui`, `repl`, `web` or `telegram`.
    pub front: String,
    #[serde(default)]
    pub chat: Option<String>,
    #[serde(default)]
    pub bot: Option<String>,
    /// The version serving before this restart, when known (`#2409`).
    #[serde(default)]
    pub from: String,
    /// Config shape before and after a migration (`#2409`); `0` when unknown.
    #[serde(default)]
    pub from_shape: u32,
    #[serde(default)]
    pub to_shape: u32,
    /// Live turns when the maintenance was queued (`#2409`).
    #[serde(default)]
    pub turns: usize,
    /// Unix seconds when the maintenance was queued (`#2409`); `0` when unknown.
    #[serde(default)]
    pub started: u64,
}

/// The unit that was queued. Written before the spawn and removed by whoever consumes the marker,
/// so a second press while one is in flight is refused instead of queued twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub unit: String,
    pub verb: String,
    pub at: u64,
}

/// `#1681`: `now()` in seconds for the name to stay readable, then a per-process counter and the
/// pid so two calls in the same second — in this process or another — differ.
fn nonce() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CALLS: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}{:03x}{:x}",
        now(),
        CALLS.fetch_add(1, Ordering::Relaxed) % 0x1000,
        std::process::id()
    )
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn marker_path(state: &Path) -> PathBuf {
    state.join(MARKER_FILE)
}

pub fn pending_path(state: &Path) -> PathBuf {
    state.join(PENDING_FILE)
}

/// The marker, if there is one. An unreadable or malformed file is `None` rather than an error: it
/// costs one line of courtesy, and refusing to start over it would be absurd.
pub fn read_marker(state: &Path) -> Option<Marker> {
    let text = std::fs::read_to_string(marker_path(state)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write it beside itself and rename over: a gateway that reads a half-written marker announces
/// nonsense, and the announcement is the whole point of the file.
pub fn write_marker(state: &Path, marker: &Marker) -> Result<()> {
    let path = marker_path(state);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| crate::error::Error::io(dir, e))?;
    }
    let text = serde_json::to_string_pretty(marker).map_err(|e| crate::error::Error::Parse {
        path: path.clone(),
        message: e.to_string(),
    })?;
    let tmp = path.with_extension(format!("last.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text + "\n").map_err(|e| crate::error::Error::io(&tmp, e))?;
    std::fs::rename(&tmp, &path).map_err(|e| crate::error::Error::io(&path, e))?;
    Ok(())
}

pub fn clear_marker(state: &Path) {
    let _ = std::fs::remove_file(marker_path(state));
}

/// Take the marker for a gateway that has just started: it is **always removed**, and returned only
/// when it is still current.
///
/// Two ways it is not current, and both must be silent rather than loud:
///
/// * **Too old.** A marker from an hour ago describes a restart this process has nothing to do
///   with; a "back on 0.31.5" an hour late is worse than nothing.
/// * **A different version.** A marker written by an upgrade that then failed, or one left behind
///   by a build that is no longer installed, would have this gateway announce a version it is not
///   running. Comparing against `running` is what makes the line true.
///
/// Cleared once used, so a marker cannot double-fire — two gateway starts from one request would
/// otherwise mean two "back" lines for one restart.
pub fn take_marker(state: &Path, running: &str, at: u64) -> Option<Marker> {
    let marker = read_marker(state);
    clear_marker(state);
    // `#1683`: the consumer clears the pending marker, so it stays through the restart rather than
    // going early. A unit that exits without restarting is covered by `unit_is_active` and
    // `MAX_AGE_SECS` in `queued_already`.
    //
    // `#2839`: this ran unconditionally, before `let marker = marker?`, so *any* restart — a
    // manual `systemctl restart`, a crash, an OOM — deleted `maintenance.pending` while a detached
    // upgrade unit was still waiting for live turns and had not yet written `maintenance.last`.
    // `queued_already` then answered `None` and a second detached unit could be queued. The
    // pending record is only this consumer's to clear once there is a marker to consume.
    let marker = marker?;
    clear_pending(state);
    if at.saturating_sub(marker.at) > MAX_AGE_SECS {
        return None;
    }
    if !marker.version.is_empty() && !running.is_empty() && marker.version != running {
        return None;
    }
    Some(marker)
}

/// Every directory a run could be holding a session lock in — the same walk `eclipse upgrade`
/// guards itself with (`#376`), because the binary being replaced is shared by every profile.
pub fn session_dirs(root: &Path, configured: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = configured.into_iter().collect();
    dirs.push(root.join("state").join("sessions"));
    if let Ok(profiles) = std::fs::read_dir(root.join("profiles")) {
        let mut found: Vec<PathBuf> = profiles
            .flatten()
            .map(|p| p.path().join("state").join("sessions"))
            .collect();
        found.sort();
        dirs.extend(found);
    }
    let mut seen: Vec<PathBuf> = Vec::new();
    dirs.retain(|d| {
        let new = !seen.contains(d);
        seen.push(d.clone());
        new
    });
    dirs
}

/// The live runs, across every profile.
pub fn live_runs(root: &Path, configured: Option<PathBuf>) -> Vec<HeldLock> {
    session_dirs(root, configured)
        .iter()
        .flat_map(|d| held_locks(d))
        .collect()
}

/// What it will cost, in the one sentence the confirmation carries — never hidden, because a
/// restart of the process serving the chat is exactly the sort of thing a person should be told
/// about before it happens.
///
/// The two verbs cost differently and must not share a sentence: a restart **drops** the turns in
/// flight, while an upgrade waits for them and drops nothing (`#1612`).
pub fn cost(verb: Verb, runs: &[HeldLock]) -> String {
    let doing = verb.doing();
    match (verb, runs.len()) {
        (Verb::Restart, 0) => {
            format!("{doing} the gateway — no turn is live, so nothing is dropped")
        }
        (Verb::Restart, 1) => format!("{doing} the gateway — 1 turn is live and is dropped"),
        (Verb::Restart, n) => format!("{doing} the gateway — {n} turns are live and are dropped"),
        (Verb::Upgrade, 0) => {
            format!("{doing} — no turn is live, so the binary moves at once")
        }
        (Verb::Upgrade, 1) => format!(
            "{doing} — 1 turn is live; the binary moves when it ends (waiting up to {} min)",
            LOCK_WAIT_SECS / 60
        ),
        (Verb::Upgrade, n) => format!(
            "{doing} — {n} turns are live; the binary moves when they end (waiting up to {} min)",
            LOCK_WAIT_SECS / 60
        ),
    }
}

/// What the verb means *on this front*, in one sentence.
///
/// The same word does three different things and a verb that hides that is a footgun (`#1613`): from
/// Telegram and the dashboard it *is* the process serving you; from the terminal it is a separate
/// service, so the session in front of you does not restart with it. Said in the answer, once,
/// rather than in a manual nobody reads at the moment it matters.
pub fn meaning(front: Front, verb: Verb) -> &'static str {
    match (verb, front) {
        (Verb::Restart, Front::Tui | Front::Repl) => {
            "this session is its own process and did not restart"
        }
        (Verb::Restart, Front::Web) => "this page reconnects by itself when it is back",
        (Verb::Restart, Front::Telegram) => {
            "back in a few seconds — this chat gets one line when it is"
        }
        (Verb::Upgrade, Front::Tui | Front::Repl) => {
            "this interface keeps the old binary until it is restarted; the gateway comes back on \
             the new one"
        }
        (Verb::Upgrade, Front::Web) => {
            "this page keeps the old build until it is reloaded; the gateway comes back on the new one"
        }
        (Verb::Upgrade, Front::Telegram) => {
            "this chat gets one line, with the version, when the gateway is back"
        }
    }
}

/// The transient unit's name: one family, the verb, a short nonce so two requests a second apart
/// are two units rather than a name clash.
pub fn unit_name(verb: Verb, nonce: &str) -> String {
    format!("eclipse-{}-{nonce}", verb.word())
}

/// What `systemd-run` is handed, after `--`. `restart` is the gateway's own verb (not stop+start);
/// `upgrade` waits for live runs instead of refusing on them, because the wait is the point of
/// detaching — the runs it is waiting for are other people's turns, not its own.
pub fn ask_argv(verb: Verb, bin: &Path) -> Vec<String> {
    match verb {
        Verb::Restart => vec![
            bin.display().to_string(),
            "gateway".to_string(),
            "restart".to_string(),
        ],
        Verb::Upgrade => vec![
            bin.display().to_string(),
            "upgrade".to_string(),
            "--wait-for-idle".to_string(),
            LOCK_WAIT_SECS.to_string(),
        ],
    }
}

/// `systemd-run`'s own arguments, then `--`, then what it runs.
pub fn detach_argv(verb: Verb, unit: &str, bin: &Path, who: &Who, state: &Path) -> Vec<String> {
    let mut argv = vec![
        "--user".to_string(),
        format!("--unit={unit}"),
        // A transient unit that outlives its journal entry is litter; `--collect` removes it on
        // exit, so a finished restart leaves nothing for the next one to trip over.
        "--collect".to_string(),
    ];
    // `--setenv`, not `Command::env` (`#1829`): a transient unit is built from the *manager's*
    // environment, so a variable put on the `systemd-run` process reaches nothing. Without these
    // the detached binary saw no verb, wrote no marker, and the chat that asked for a restart or
    // an upgrade never got its "back on X" line — measured on the lab box, where the same
    // `systemd-run` shape reported the variable as empty.
    for (key, value) in detach_env(verb, who, state) {
        argv.push(format!("--setenv={key}={value}"));
    }
    argv.push("--".to_string());
    argv.extend(ask_argv(verb, bin));
    argv
}

/// The environment the detached unit needs to report back: the verb, who asked, and the state
/// directory (a unit does not inherit the requester's `$ECLIPSE_HOME`, and a profile's gateway is
/// the same binary).
pub fn detach_env(verb: Verb, who: &Who, state: &Path) -> Vec<(String, String)> {
    let mut env = vec![
        (ENV_VERB.to_string(), verb.word().to_string()),
        (ENV_FRONT.to_string(), who.front.word().to_string()),
        (ENV_STATE.to_string(), state.display().to_string()),
    ];
    if let Some(chat) = &who.chat {
        env.push((ENV_CHAT.to_string(), chat.clone()));
    }
    if let Some(bot) = &who.bot {
        env.push((ENV_BOT.to_string(), bot.clone()));
    }
    if !who.from.is_empty() {
        env.push((ENV_FROM.to_string(), who.from.clone()));
    }
    if who.turns > 0 {
        env.push((ENV_TURNS.to_string(), who.turns.to_string()));
    }
    env
}

/// The unit that is in flight, if one is: a second `/upgrade` while the first is queued must not
/// queue a third, and answering it honestly ("one is already running") is better than a race
/// between two installers.
///
/// `active` is asked about the unit by name rather than reading systemd's whole unit list, and the
/// answer is conservative: only a unit systemd says is `active`/`activating`/`deactivating` counts,
/// so a bus that cannot be reached reads as "nothing queued" instead of blocking the verb forever.
///
/// `#2358`: the bus is not asked at all about a marker younger than [`SPAWN_GRACE_SECS`] — the
/// writer links the marker and only then spawns `systemd-run`, so a unit the bus does not list yet
/// is this request's own spawn in flight, not a stale record to delete.
pub fn queued_already(state: &Path, active: impl Fn(&str) -> bool) -> Option<Pending> {
    let text = std::fs::read_to_string(pending_path(state)).ok()?;
    let Ok(pending) = serde_json::from_str::<Pending>(&text) else {
        // `#1937`: a marker that parses as nothing is nobody's request — a crash between the write
        // and the link (or a disk-full truncation) used to leave one behind, and it blocked every
        // later `/restart` and `/upgrade` until it was deleted by hand. `write_pending` now links
        // a whole file into place, so this cannot be a live writer's half-written marker.
        clear_pending(state);
        return None;
    };
    let age = now().saturating_sub(pending.at);
    if age > MAX_AGE_SECS || (age > SPAWN_GRACE_SECS && !active(&pending.unit)) {
        // `#1797`: remove the file that was *read*, not whatever is at the path now. A second
        // front can replace a stale marker with its own between this read and the unlink, and an
        // unconditional remove deleted a marker whose `create_new` had just won.
        clear_pending_if_unchanged(state, &pending);
        return None;
    }
    Some(pending)
}

pub fn clear_pending(state: &Path) {
    let _ = std::fs::remove_file(pending_path(state));
}

/// Remove the pending marker only while it still holds `seen` (`#1797`).
///
/// The read in `queued_already` and this unlink are not one operation, and a marker written in
/// between is somebody else's request rather than the stale one this path noticed.
fn clear_pending_if_unchanged(state: &Path, seen: &Pending) {
    let current = std::fs::read_to_string(pending_path(state))
        .ok()
        .and_then(|text| serde_json::from_str::<Pending>(&text).ok());
    if current.as_ref() == Some(seen) {
        clear_pending(state);
    }
}

/// `#1681`: `create_new` is the exclusivity `queued_already` only pretends to have. Two fronts can
/// both read "nothing queued" before either writes; the loser of that race must not overwrite the
/// winner's file and then spawn a second unit under the same name.
///
/// `#1937`: the marker is written to a private temporary name and only *linked* into place once it
/// is complete. `create_new` on `maintenance.pending` itself left a zero-byte or truncated file
/// behind whenever a crash or a full disk interrupted the write, `queued_already` could not parse
/// it, and every later `write_pending` then failed on it — `/restart` and `/upgrade` stayed refused
/// until somebody deleted the file by hand. The link keeps the race honest: it fails with
/// `AlreadyExists` when another front queued first, and it can never expose half a marker, because
/// the file it names is already whole.
fn write_pending(state: &Path, pending: &Pending) -> Result<()> {
    let path = pending_path(state);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| {
            crate::error::Error::provider(format!(
                "could not make {} for the pending marker: {e}",
                dir.display()
            ))
        })?;
    }
    let text = serde_json::to_string(pending)
        .map_err(|e| crate::error::Error::provider(format!("could not write the marker: {e}")))?;
    // The name is unique per attempt, so two writers never share a temporary file and a leftover
    // one is never mistaken for the marker.
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(
        "{name}.{}.tmp",
        crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
    ));
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        std::io::Write::write_all(&mut file, b"\n")
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(crate::error::Error::provider(format!(
            "could not write the marker: {e}"
        )));
    }
    let linked = std::fs::hard_link(&temp, &path);
    let _ = std::fs::remove_file(&temp);
    linked.map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            // `AlreadyExists` is the race this exists for: somebody else's request is in flight.
            crate::error::Error::provider(format!(
                "another maintenance request was queued first ({e}), so nothing was queued here"
            ))
        } else {
            crate::error::Error::provider(format!("could not write the marker: {e}"))
        }
    })
}

/// `systemctl --user is-active <unit>` — the one question [`queued_already`] asks, answered the way
/// the rest of the tree asks it.
pub fn unit_is_active(unit: &str) -> bool {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "is-active", unit])
        .output();
    match out {
        Ok(out) => matches!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "active" | "activating" | "deactivating" | "reloading"
        ),
        Err(_) => false,
    }
}

/// Can this box queue a unit at all?
///
/// Asked *before* a card is drawn, so a promise is not made on a machine that cannot keep it
/// (`#1612`, `#1613`). Two ways it cannot: `systemd-run` is not installed, or no user manager is
/// answering — and both are the caller's to say in the answer, not to work around. A `--system`
/// unit would need root and is the box owner's decision, so this never falls back to one.
pub fn can_queue() -> std::result::Result<(), String> {
    match std::process::Command::new("systemd-run")
        .arg("--version")
        .output()
    {
        Ok(out) if out.status.success() => {}
        _ => {
            return Err(
                "`systemd-run` is not on PATH here, so there is nowhere detached to run this — \
                 nothing was queued"
                    .to_string(),
            )
        }
    }
    match std::process::Command::new("systemctl")
        .args(["--user", "is-system-running"])
        .output()
    {
        Ok(out) => {
            let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if matches!(state.as_str(), "running" | "degraded" | "starting") {
                Ok(())
            } else {
                Err(format!(
                    "this box's systemd user manager is `{}`, so a detached unit cannot start — \
                     nothing was queued (`loginctl show-user $USER -p Linger` usually says why)",
                    if state.is_empty() {
                        "not answering"
                    } else {
                        &state
                    }
                ))
            }
        }
        Err(e) => Err(format!(
            "could not ask systemd about the user manager ({e}), so nothing was queued"
        )),
    }
}

/// Queue the detached unit. Returns its name so the front can say what was queued.
///
/// The order inside is load-bearing: the pending file is written **before** the spawn, so a unit
/// that starts and finishes faster than this returns is still visible to a second press for the
/// rest of this call; and a spawn that fails removes it again, because a request that never
/// became a unit must not look queued.
pub fn queue(state: &Path, bin: &Path, verb: Verb, who: &Who) -> Result<String> {
    queue_with("systemd-run", state, bin, verb, who)
}

fn queue_with(prog: &str, state: &Path, bin: &Path, verb: Verb, who: &Who) -> Result<String> {
    if let Some(already) = queued_already(state, unit_is_active) {
        return Err(crate::error::Error::provider(format!(
            "a {} is already queued ({}): waiting for it to finish before another can start",
            already.verb, already.unit
        )));
    }
    // `#1681`: `unit_name` promises "a short nonce so two requests a second apart are two units",
    // and a hex of whole seconds is not that — two presses in the same second, or a second one
    // after a unit that exited at once, computed the same name and collided on
    // `systemd-run --unit=`. Seconds keep the name readable; the rest is what makes it unique.
    let nonce = nonce();
    let unit = unit_name(verb, &nonce);
    let pending = Pending {
        unit: unit.clone(),
        verb: verb.word().to_string(),
        at: now(),
    };
    write_pending(state, &pending)?;
    let mut cmd = std::process::Command::new(prog);
    // The environment travels in the argv (`--setenv`), never in this process's own environment:
    // see `detach_argv` for why that distinction cost a whole promise (`#1829`).
    cmd.args(detach_argv(verb, &unit, bin, who, state))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .stdin(std::process::Stdio::null());
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(unit),
        Ok(out) => {
            // `#2358`: only the marker this call wrote. A marker another front linked after it is
            // that front's request, and this failure says nothing about it.
            clear_pending_if_unchanged(state, &pending);
            let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(crate::error::Error::provider(if said.is_empty() {
                format!(
                    "could not queue the {}: `{prog}` exited {} and said nothing. Nothing was \
                     queued, and the gateway is unchanged",
                    verb.word(),
                    out.status
                )
            } else {
                format!(
                    "could not queue the {}: {said}. Nothing was queued, and the gateway is \
                     unchanged — a user manager is what this needs (`loginctl show-user $USER \
                     -p Linger`)",
                    verb.word()
                )
            }))
        }
        Err(e) => {
            clear_pending_if_unchanged(state, &pending);
            Err(crate::error::Error::provider(format!(
                "could not queue the {}: `{prog}` could not be run ({e}). Nothing was queued, and \
                 the gateway is unchanged — this needs a systemd user manager, and a `--system` \
                 unit is a decision for the box's owner",
                verb.word()
            )))
        }
    }
}

/// Called by whichever binary is about to restart the gateway, from inside the detached unit:
/// write the marker, so the gateway that comes up can say "back on X" to the front that asked.
///
/// Read from the environment rather than passed down, because the unit runs an *existing* command
/// (`eclipse gateway restart`, `eclipse upgrade`) whose argv the release notes and the runbook
/// already describe — adding a flag to it for this would make every person type it too.
///
/// `None` when no verb is set: a person typing `eclipse gateway restart` by hand is not owed a
/// message in a chat they did not ask from.
pub fn note_before_restart(env: crate::config::EnvFn, version: &str, at: u64) -> Option<Marker> {
    // Validate the verb here so a marker with no verb is never written.
    Verb::from_word(&env(ENV_VERB)?)?;
    let state = PathBuf::from(env(ENV_STATE)?);
    let facts = Facts {
        from: env(ENV_FROM).unwrap_or_default(),
        from_shape: 0,
        to_shape: 0,
        turns: env(ENV_TURNS)
            .and_then(|t| t.parse::<usize>().ok())
            .unwrap_or(0),
        started: read_pending_at(&state),
    };
    note_before_restart_with(env, version, at, &facts)
}

/// The extra facts a maintenance marker carries so the back line can say what actually changed
/// (`#2409`). Defaults are "unknown", which the reader omits rather than invents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    pub from: String,
    pub from_shape: u32,
    pub to_shape: u32,
    pub turns: usize,
    pub started: u64,
}

/// When the maintenance was queued, from the pending marker; `0` when there is none.
fn read_pending_at(state: &Path) -> u64 {
    std::fs::read_to_string(pending_path(state))
        .ok()
        .and_then(|t| serde_json::from_str::<Pending>(&t).ok())
        .map(|p| p.at)
        .unwrap_or(0)
}

/// [`note_before_restart`] with the facts the detached upgrade knows and the environment cannot
/// carry: the version being replaced and the config shapes on either side of a migration.
pub fn note_before_restart_with(
    env: crate::config::EnvFn,
    version: &str,
    at: u64,
    facts: &Facts,
) -> Option<Marker> {
    let verb = Verb::from_word(&env(ENV_VERB)?)?;
    let front = env(ENV_FRONT).unwrap_or_else(|| "cli".to_string());
    let state = PathBuf::from(env(ENV_STATE)?);
    let marker = Marker {
        verb: verb.word().to_string(),
        version: version.to_string(),
        at,
        front,
        chat: env(ENV_CHAT),
        bot: env(ENV_BOT),
        from: facts.from.clone(),
        from_shape: facts.from_shape,
        to_shape: facts.to_shape,
        turns: facts.turns,
        started: facts.started,
    };
    // `#1683`: `let _ = write_marker(...)` reported a marker that may not exist — the box would
    // come back with nothing to tell the chat, and the failure was the only clue. And the pending
    // marker is cleared by `take_marker`, the consumer (`Pending`'s own doc comment), not here:
    // cleared early, it opened the door to a second maintenance request while this restart was
    // still in flight.
    match write_marker(&state, &marker) {
        Ok(()) => Some(marker),
        Err(e) => {
            eprintln!(
                "[maintenance] the {} restarted without leaving a marker: {e}",
                marker.verb
            );
            // The work still has to happen — a restart with no marker is a smaller loss than a
            // restart that never ran — so the marker is returned anyway, and the journal says it
            // will not be found.
            Some(marker)
        }
    }
}

/// `<state>/maintenance.sweep`: how many stale session locks a starting process cleared
/// (`#2408`, `#2409`), so the back line can name the count.
const SWEEP_FILE: &str = "maintenance.sweep";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Sweep {
    at: u64,
    cleared: usize,
}

/// Record the stale-lock sweep a starting gateway just ran. Best effort: a failure to write the
/// note must never fail startup.
pub fn record_sweep(state: &Path, cleared: usize, at: u64) {
    let path = state.join(SWEEP_FILE);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(text) = serde_json::to_string(&Sweep { at, cleared }) else {
        return;
    };
    let _ = std::fs::write(&path, text + "\n");
}

/// Take the sweep count for a gateway that has just started: removed once read, and only while it
/// is recent — a count from an hour ago is not about this start.
pub fn take_sweep(state: &Path) -> Option<usize> {
    let path = state.join(SWEEP_FILE);
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let sweep: Sweep = serde_json::from_str(&text).ok()?;
    if now().saturating_sub(sweep.at) > MAX_AGE_SECS {
        return None;
    }
    Some(sweep.cleared)
}

/// `#2409`: the `config_version` line currently in the config file, or `None` when it cannot be
/// read. Reads the file `config_path` names (so `ECLIPSE_CONFIG` is honoured) and tolerates a
/// trailing `#` comment.
pub fn config_shape(env: crate::config::EnvFn) -> Option<u32> {
    let path = crate::config::config_path(&env)?;
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("config_version") {
            if let Some(value) = rest.trim().strip_prefix('=') {
                let value = value.split('#').next().unwrap_or("").trim();
                return value.parse::<u32>().ok();
            }
        }
    }
    None
}

/// The `eclipse` binary a detached unit should run: the install record's, else the sibling of
/// whatever is running now.
///
/// The gateway's own `current_exe()` is `eclipse-gateway`, and only the CLI subcommands
/// (`gateway restart`, `upgrade`) know how to do this work — so the answer is the `eclipse` beside
/// it, never the gateway itself.
pub fn binary(env: crate::config::EnvFn) -> PathBuf {
    if let Some(path) = crate::update::InstallMarker::path(env) {
        if let Ok(Some(marker)) = crate::update::InstallMarker::load(&path) {
            let bin = marker.prefix.join("bin").join("eclipse");
            if bin.is_file() {
                return bin;
            }
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            let bin = dir.join("eclipse");
            if bin.is_file() {
                return bin;
            }
        }
    }
    PathBuf::from("eclipse")
}

/// Is there anything newer, asked of the binary that knows how (`eclipse upgrade --check`)?
///
/// A read, and the only maintenance question that never needs a card: `--check` deliberately does
/// not take the lock, so asking it mid-turn is not a conflict (`#1612`).
pub fn check(bin: &Path) -> Result<String> {
    check_with(bin, |bin| {
        std::process::Command::new(bin)
            .args(["upgrade", "--check"])
            .stdin(std::process::Stdio::null())
            .output()
    })
}

/// [`check`], with the one call that leaves the process handed in.
///
/// The parsing is the part worth proving — stdout, stderr, an exit code that is not zero, and a
/// binary that is not there at all are four different sentences — and none of them needs a child
/// to be forked. That matters here rather than being tidiness: a fork in this test binary can hand
/// a copy of another test's lock to a child, which is exactly what `session::remove_stale_lock`'s
/// test cannot survive (see `#1066`).
fn check_with(
    bin: &Path,
    run: impl FnOnce(&Path) -> std::io::Result<std::process::Output>,
) -> Result<String> {
    let out = run(bin).map_err(|e| {
        crate::error::Error::provider(format!(
            "could not run `{} upgrade --check`: {e}",
            bin.display()
        ))
    })?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    // `#1682`: a check that exited non-zero is not a check that found nothing new — it did not
    // run. Answering `Ok` with whatever landed on stdout said "up to date" for a box where the
    // question was never asked, and the stderr that would have said why was dropped whenever the
    // exit was zero.
    let joined = |text: String, err: String| -> String {
        match (text.is_empty(), err.is_empty()) {
            (true, true) => String::new(),
            (true, false) => err,
            (false, true) => text,
            (false, false) => format!("{text}\n{err}"),
        }
    };
    let text = joined(text, err);
    if !out.status.success() {
        return Err(crate::error::Error::provider(if text.is_empty() {
            format!(
                "`{} upgrade --check` exited {} and said nothing, so whether there is an upgrade \
                 is unknown",
                bin.display(),
                out.status
            )
        } else {
            format!(
                "`{} upgrade --check` exited {}: {text}",
                bin.display(),
                out.status
            )
        }));
    }
    Ok(if text.is_empty() {
        "`upgrade --check` said nothing".to_string()
    } else {
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn held(id: &str) -> HeldLock {
        HeldLock {
            id: id.to_string(),
            holder: "pid 42".to_string(),
        }
    }

    /// `#1613`: the confirmation states what the restart costs, and it counts what it is told to
    /// count rather than guessing. Zero is a sentence too — "four turns" and "none" must not read
    /// the same, or the card is decoration.
    #[test]
    fn the_cost_line_counts_the_live_turns() {
        assert!(cost(Verb::Restart, &[]).contains("no turn is live"));
        assert!(cost(Verb::Restart, &[held("a")]).contains("1 turn is live"));
        let said = cost(Verb::Restart, &[held("a"), held("b"), held("c")]);
        assert!(said.contains("3 turns are live"), "{said}");
        assert!(said.contains("dropped"), "{said}");
    }

    /// `#1612`: the two verbs cost differently and must not share a sentence — an upgrade waits for
    /// the turns in flight, a restart drops them. A card that said "dropped" for an upgrade would be
    /// telling a person to stop their work for nothing.
    #[test]
    fn an_upgrade_waits_where_a_restart_drops() {
        let runs = [held("a"), held("b")];
        let restart = cost(Verb::Restart, &runs);
        assert!(restart.contains("are dropped"), "{restart}");
        let upgrade = cost(Verb::Upgrade, &runs);
        assert!(!upgrade.contains("dropped"), "{upgrade}");
        assert!(
            upgrade.contains("waits") || upgrade.contains("moves when they end"),
            "{upgrade}"
        );
        assert!(upgrade.contains('5'), "it states the ceiling: {upgrade}");
        // No live turn is a different sentence for both, and never a zero that reads like a number
        // of turns somebody should worry about.
        assert!(cost(Verb::Upgrade, &[]).contains("at once"));
        assert!(cost(Verb::Restart, &[]).contains("nothing is dropped"));
    }

    /// One `Output`, built without forking: `remove_stale_lock`'s test cannot survive a fork in this
    /// binary (`#1066`), so a test that needs a process answer makes one up.
    fn said(code: i32, out: &str, err: &str) -> std::io::Result<std::process::Output> {
        use std::os::unix::process::ExitStatusExt;
        Ok(std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: out.as_bytes().to_vec(),
            stderr: err.as_bytes().to_vec(),
        })
    }

    /// `#1612`: asking whether there is something newer is a read — it asks the binary and consults
    /// no lock at all, which is what makes `/upgrade check` answerable mid-turn. What it does with
    /// the answer is the part with four branches in it, and each one is a sentence a person reads.
    #[test]
    fn check_turns_the_binarys_answer_into_one_sentence() {
        let bin = Path::new("/usr/local/bin/eclipse");
        let good = check_with(bin, |_| said(0, "3 new commits on origin/develop\n", "")).unwrap();
        assert_eq!(good, "3 new commits on origin/develop");
        // `#1682`: a non-zero exit is a check that did not run, not a check that found nothing.
        // Not zero with nothing on stdout: the stderr is the answer, and it is an error.
        let only_err = check_with(bin, |_| said(1, "", "not a git checkout\n"))
            .unwrap_err()
            .to_string();
        assert!(only_err.contains("not a git checkout"), "{only_err}");
        // Both: neither is thrown away, because the two halves say different things.
        let both = check_with(bin, |_| said(1, "asking origin\n", "no network\n"))
            .unwrap_err()
            .to_string();
        assert!(both.contains("asking origin\nno network"), "{both}");
        // Nothing at all is still a sentence, not a blank card.
        let silent = check_with(bin, |_| said(0, "  \n", "")).unwrap();
        assert!(silent.contains("said nothing"), "{silent}");
        // And a binary that cannot be run names what could not be asked.
        let missing = check_with(bin, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        })
        .unwrap_err()
        .to_string();
        assert!(missing.contains("could not run"), "{missing}");
        assert!(missing.contains("/usr/local/bin/eclipse"), "{missing}");
    }

    /// `#1612`: the unit asks `systemd-run` for a transient user unit that runs the *binary's* own
    /// verb — not a `systemctl` call composed here, and for an upgrade not a bare `upgrade` that
    /// would refuse on the first live run it finds.
    #[test]
    fn the_unit_names_the_binary_and_its_own_verb() {
        let bin = Path::new("/opt/eclipse/bin/eclipse");
        let state = Path::new("/home/someone/.eclipse/state");
        let who = Who::in_chat(Front::Telegram, "eclipse", "-100200");
        let restart = detach_argv(Verb::Restart, "eclipse-restart-1a2b", bin, &who, state);
        assert_eq!(
            restart,
            vec![
                "--user",
                "--unit=eclipse-restart-1a2b",
                "--collect",
                "--setenv=ECLIPSE_MAINTENANCE_VERB=restart",
                "--setenv=ECLIPSE_MAINTENANCE_FRONT=telegram",
                "--setenv=ECLIPSE_MAINTENANCE_STATE=/home/someone/.eclipse/state",
                "--setenv=ECLIPSE_MAINTENANCE_CHAT=-100200",
                "--setenv=ECLIPSE_MAINTENANCE_BOT=eclipse",
                "--",
                "/opt/eclipse/bin/eclipse",
                "gateway",
                "restart",
            ]
        );
        let upgrade = detach_argv(Verb::Upgrade, "eclipse-upgrade-1a2b", bin, &who, state);
        assert_eq!(
            upgrade,
            vec![
                "--user",
                "--unit=eclipse-upgrade-1a2b",
                "--collect",
                "--setenv=ECLIPSE_MAINTENANCE_VERB=upgrade",
                "--setenv=ECLIPSE_MAINTENANCE_FRONT=telegram",
                "--setenv=ECLIPSE_MAINTENANCE_STATE=/home/someone/.eclipse/state",
                "--setenv=ECLIPSE_MAINTENANCE_CHAT=-100200",
                "--setenv=ECLIPSE_MAINTENANCE_BOT=eclipse",
                "--",
                "/opt/eclipse/bin/eclipse",
                "upgrade",
                "--wait-for-idle",
                "300",
            ]
        );
    }

    /// `#1829`: the reader (`note_before_restart`) and the argv must name the *same* variables, and
    /// they must sit before `--` — a `--setenv` after it would be an argument to the binary. This
    /// is the seam that failed live while every test above it was green.
    #[test]
    fn the_unit_carries_every_variable_the_marker_reader_asks_for() {
        let state = Path::new("/s");
        let who = Who::in_chat(Front::Telegram, "eclipse", "7");
        let argv = detach_argv(
            Verb::Upgrade,
            "eclipse-upgrade-1a2b",
            Path::new("/bin/eclipse"),
            &who,
            state,
        );
        let sep = argv.iter().position(|a| a == "--").expect("a separator");
        for name in [ENV_VERB, ENV_FRONT, ENV_STATE, ENV_CHAT, ENV_BOT] {
            let at = argv
                .iter()
                .position(|a| a.starts_with(&format!("--setenv={name}=")))
                .unwrap_or_else(|| panic!("{name} is not carried: {argv:?}"));
            assert!(at < sep, "{name} must precede `--`: {argv:?}");
        }
        for (key, _) in detach_env(Verb::Upgrade, &who, state) {
            assert!(
                argv.iter()
                    .any(|a| a.starts_with(&format!("--setenv={key}="))),
                "{key} came from detach_env and is not in the unit: {argv:?}"
            );
        }
    }

    /// The unit name is one family with the verb in it, so `systemctl --user status
    /// eclipse-restart-*` answers the question people actually ask.
    #[test]
    fn the_unit_name_says_the_verb() {
        assert_eq!(unit_name(Verb::Restart, "9f"), "eclipse-restart-9f");
        assert_eq!(unit_name(Verb::Upgrade, "9f"), "eclipse-upgrade-9f");
    }

    /// `#1613`: the marker is written before the restart and taken exactly once — a second gateway
    /// start from one request must not announce it twice.
    #[test]
    fn the_marker_is_taken_once() {
        let dir = state();
        let marker = Marker {
            verb: "restart".into(),
            version: "0.31.5".into(),
            at: 1_000,
            front: "telegram".into(),
            chat: Some("42".into()),
            bot: Some("nox".into()),
            ..Default::default()
        };
        write_marker(dir.path(), &marker).unwrap();
        assert_eq!(take_marker(dir.path(), "0.31.5", 1_010), Some(marker));
        assert_eq!(take_marker(dir.path(), "0.31.5", 1_020), None);
    }

    /// The trap the design names: a marker that would announce a version this gateway is not
    /// running is cleared silently rather than said out loud.
    #[test]
    fn a_marker_for_another_version_is_not_announced() {
        let dir = state();
        write_marker(
            dir.path(),
            &Marker {
                verb: "upgrade".into(),
                version: "0.31.4".into(),
                at: 1_000,
                front: "telegram".into(),
                chat: Some("42".into()),
                bot: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(take_marker(dir.path(), "0.31.5", 1_005), None);
        // And it is gone either way: a stale file must not sit there waiting to surprise the next
        // start with a line about a restart nobody is thinking about.
        assert!(read_marker(dir.path()).is_none());
    }

    /// A marker older than the window is not news. Ten minutes is the line.
    #[test]
    fn an_old_marker_is_not_announced() {
        let dir = state();
        write_marker(
            dir.path(),
            &Marker {
                verb: "restart".into(),
                version: "0.31.5".into(),
                at: 1_000,
                front: "web".into(),
                chat: None,
                bot: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            take_marker(dir.path(), "0.31.5", 1_000 + MAX_AGE_SECS + 1),
            None
        );
    }

    /// The writer reads the environment the unit was given and nothing else, and says nothing at
    /// all when there is no verb there — a hand-typed `eclipse gateway restart` owes no message to
    /// a chat.
    #[test]
    fn the_writer_speaks_only_when_a_unit_asked() {
        let dir = state();
        let state_dir = dir.path().to_path_buf();
        let env = move |key: &str| -> Option<String> {
            match key {
                ENV_VERB => Some("upgrade".to_string()),
                ENV_FRONT => Some("telegram".to_string()),
                ENV_CHAT => Some("-100123".to_string()),
                ENV_BOT => Some("nox".to_string()),
                ENV_STATE => Some(state_dir.display().to_string()),
                _ => None,
            }
        };
        let marker = note_before_restart(&env, "0.31.5", 1_000).expect("a marker");
        assert_eq!(marker.verb, "upgrade");
        assert_eq!(marker.front, "telegram");
        assert_eq!(marker.chat.as_deref(), Some("-100123"));
        assert_eq!(read_marker(dir.path()), Some(marker));

        let silent = |_: &str| -> Option<String> { None };
        assert_eq!(note_before_restart(&silent, "0.31.5", 1_000), None);
    }

    /// `#1612`: a queued unit that has not finished is the reason a second press is refused. The
    /// question asked of systemd is by name, and "I could not tell" reads as "nothing queued" —
    /// `#1681`: two fronts read "nothing queued" before either writes, so the write itself has to
    /// be the thing that decides. The loser must not overwrite the winner's marker.
    #[test]
    fn a_second_pending_marker_is_refused_not_overwritten() {
        let dir = state();
        let first = Pending {
            unit: "eclipse-restart-1".into(),
            verb: "restart".into(),
            at: now(),
        };
        write_pending(dir.path(), &first).expect("the first write wins");
        let second = Pending {
            unit: "eclipse-upgrade-2".into(),
            verb: "upgrade".into(),
            at: now(),
        };
        let refused = write_pending(dir.path(), &second);
        assert!(refused.is_err(), "a second request overwrote a queued one");
        // The file still names the request that won.
        let held: Pending =
            serde_json::from_str(&std::fs::read_to_string(pending_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(held.unit, first.unit);
    }

    /// `#1681`: `unit_name` promises two requests a second apart are two units, and a hex of whole
    /// seconds is not that — a second press in the same second computed the same name.
    #[test]
    fn two_requests_in_one_second_are_two_units() {
        let a = nonce();
        let b = nonce();
        assert_ne!(a, b, "the same second handed out the same unit");
        assert_ne!(
            unit_name(Verb::Restart, &a),
            unit_name(Verb::Restart, &b),
            "and the names derived from them differ"
        );
    }

    /// `#1682`: a check that exited non-zero did not run, so "nothing to do" is a lie.
    #[test]
    fn a_check_that_fails_is_an_error_and_keeps_its_stderr() {
        let failed = check_with(&PathBuf::from("/bin/eclipse"), |_| {
            Ok(std::process::Output {
                status: std::os::unix::process::ExitStatusExt::from_raw(1 << 8),
                stdout: b"".to_vec(),
                stderr: b"the index is locked".to_vec(),
            })
        });
        let why = failed.expect_err("a failed check answered Ok").to_string();
        assert!(why.contains("the index is locked"), "{why}");

        // A check that worked but was noisy says so rather than dropping the warning.
        let noisy = check_with(&PathBuf::from("/bin/eclipse"), |_| {
            Ok(std::process::Output {
                status: std::os::unix::process::ExitStatusExt::from_raw(0),
                stdout: b"v0.34.0 is available".to_vec(),
                stderr: b"warning: no signature".to_vec(),
            })
        })
        .unwrap();
        assert!(noisy.contains("no signature"), "{noisy}");
    }

    /// `#1683`: the pending marker is cleared by the consumer, so a restart in flight still looks
    /// queued — and a box whose unit exits without restarting falls back to `MAX_AGE_SECS`.
    #[test]
    fn taking_the_marker_clears_the_pending_one() {
        let dir = state();
        write_pending(
            dir.path(),
            &Pending {
                unit: "eclipse-restart-ab".into(),
                verb: "restart".into(),
                at: now(),
            },
        )
        .unwrap();
        let marker = Marker {
            verb: "restart".into(),
            version: "0.33.0".into(),
            at: now(),
            front: "cli".into(),
            chat: None,
            bot: None,
            ..Default::default()
        };
        write_marker(dir.path(), &marker).unwrap();
        assert!(take_marker(dir.path(), "0.33.0", now()).is_some());
        assert!(
            !pending_path(dir.path()).exists(),
            "the pending marker outlived the marker it belonged to"
        );
    }

    /// `#2839`: `take_marker` called `clear_pending` before `let marker = marker?`, so **any**
    /// restart — a manual `systemctl restart`, a crash, an OOM — deleted `maintenance.pending`
    /// while a detached upgrade unit was still waiting for live turns and had not yet written
    /// `maintenance.last`. `queued_already` then answered `None` and a second detached unit could
    /// be queued. The pending record is this consumer's to clear only once there is a marker.
    #[test]
    fn a_restart_with_no_marker_leaves_an_in_flight_unit_pending_record_alone() {
        let dir = state();
        write_pending(
            dir.path(),
            &Pending {
                unit: "eclipse-upgrade-ab".into(),
                verb: "upgrade".into(),
                at: now(),
            },
        )
        .unwrap();

        // A restart that was not a maintenance one: nothing wrote `maintenance.last`.
        assert_eq!(take_marker(dir.path(), "0.33.0", now()), None);
        assert!(
            pending_path(dir.path()).exists(),
            "a non-maintenance restart dropped the in-flight unit's pending record"
        );
        assert!(
            queued_already(dir.path(), |_| true).is_some(),
            "so a second detached unit could be queued beside the one still running"
        );

        // The other side: once a marker *is* there, taking it still clears the pending record.
        let marker = Marker {
            verb: "upgrade".into(),
            version: "0.33.0".into(),
            at: now(),
            front: "cli".into(),
            chat: None,
            bot: None,
            ..Default::default()
        };
        write_marker(dir.path(), &marker).unwrap();
        assert!(take_marker(dir.path(), "0.33.0", now()).is_some());
        assert!(!pending_path(dir.path()).exists());
    }

    /// blocking the verb forever on unreachable bus would be worse than a rare double queue.
    #[test]
    fn a_unit_in_flight_refuses_a_second_request() {
        let dir = state();
        let asked = |at| Pending {
            unit: "eclipse-upgrade-ab".into(),
            verb: "upgrade".into(),
            at,
        };
        write_pending(dir.path(), &asked(now())).unwrap();
        assert!(queued_already(dir.path(), |_| true).is_some());
        // The unit is gone and the marker is older than the spawn grace: the pending record is
        // stale and must not keep refusing.
        clear_pending(dir.path());
        write_pending(
            dir.path(),
            &asked(now().saturating_sub(SPAWN_GRACE_SECS + 1)),
        )
        .unwrap();
        assert!(queued_already(dir.path(), |_| false).is_none());
        assert!(queued_already(dir.path(), |_| true).is_none());
    }

    /// `#2358`: `write_pending` links the marker and only then spawns `systemd-run`, so a marker a
    /// moment old is a request in flight even when the bus does not list its unit yet. Reading that
    /// moment as "nothing queued" deleted the marker and let a second press spawn a duplicate.
    #[test]
    fn a_marker_inside_the_spawn_grace_window_is_still_in_flight() {
        let dir = state();
        let asked = Pending {
            unit: "eclipse-restart-ab".into(),
            verb: "restart".into(),
            at: now(),
        };
        write_pending(dir.path(), &asked).unwrap();
        assert!(
            queued_already(dir.path(), |_| false).is_some(),
            "a unit systemd has not listed yet may still be the spawn in flight"
        );
        assert!(
            pending_path(dir.path()).exists(),
            "the marker was deleted inside its own spawn window"
        );

        // Once the window has passed with no unit on the bus, the record is stale after all.
        clear_pending(dir.path());
        let late = Pending {
            at: now().saturating_sub(SPAWN_GRACE_SECS + 1),
            ..asked
        };
        write_pending(dir.path(), &late).unwrap();
        assert!(queued_already(dir.path(), |_| false).is_none());
        assert!(!pending_path(dir.path()).exists());
    }

    /// `#1937`: a crash or a full disk between `create_new` and the write left a zero-byte or
    /// truncated `maintenance.pending` behind. It parsed as nothing, so `queued_already` said
    /// "nothing queued" while `write_pending` failed on `AlreadyExists` — `/restart` and
    /// `/upgrade` stayed refused until somebody deleted the file by hand. The marker is now
    /// written whole into a temporary name and linked into place, and a leftover that parses as
    /// nothing is nobody's request, so the reader drops it and the next front may queue.
    #[test]
    fn a_marker_that_never_finished_writing_does_not_block_the_next_request() {
        let dir = state();
        // The zero-byte file a crash right after `create_new` leaves.
        std::fs::write(pending_path(dir.path()), "").unwrap();
        assert!(queued_already(dir.path(), |_| true).is_none());
        assert!(
            !pending_path(dir.path()).exists(),
            "a marker that parses as nothing has to go"
        );

        // A body cut off mid-JSON is the same: nobody's request.
        std::fs::write(pending_path(dir.path()), "{\"unit\":\"eclipse-restart-").unwrap();
        assert!(queued_already(dir.path(), |_| true).is_none());
        assert!(!pending_path(dir.path()).exists());

        // ...and with the corrupt file gone, the request it was blocking is queued.
        let pending = Pending {
            unit: "eclipse-restart-ab".into(),
            verb: "restart".into(),
            at: now(),
        };
        write_pending(dir.path(), &pending).unwrap();
        assert_eq!(
            queued_already(dir.path(), |_| true).map(|p| p.unit),
            Some("eclipse-restart-ab".to_string())
        );
        // The temporary file the write went through is not left beside it.
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["maintenance.pending".to_string()], "{names:?}");
    }

    /// `#1613`: the spawn is `systemd-run` with the argv above, and a `systemd-run` that fails is a
    /// refusal in the answer — never a queued thing that will never run.
    #[test]
    fn a_failed_spawn_queues_nothing() {
        let dir = state();
        let bin = Path::new("/opt/eclipse/bin/eclipse");
        let who = Who::new(Front::Telegram);
        // A file that exists and cannot be executed: the same `Err` a missing `systemd-run` gives,
        // reached without forking. Nothing is written and nothing is left looking queued.
        let not_a_program = dir.path().join("systemd-run");
        std::fs::write(&not_a_program, "not one\n").unwrap();
        let err = queue_with(
            &not_a_program.display().to_string(),
            dir.path(),
            bin,
            Verb::Restart,
            &who,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Nothing was queued"), "{err}");
        assert!(queued_already(dir.path(), |_| true).is_none());
        assert!(!dir.path().join("maintenance.pending").exists());
    }

    /// And a `systemd-run` that is not there at all says which door is missing, in one sentence.
    #[test]
    fn a_missing_systemd_run_says_so() {
        let dir = state();
        let bin = Path::new("/opt/eclipse/bin/eclipse");
        let who = Who::new(Front::Tui);
        let err = queue_with(
            "/nonexistent/systemd-run",
            dir.path(),
            bin,
            Verb::Restart,
            &who,
        )
        .unwrap_err();
        assert!(err.to_string().contains("systemd-run"), "{err}");
        assert!(err.to_string().contains("Nothing was queued"), "{err}");
    }

    /// The env a unit carries is exactly the five keys the writer reads, so the two cannot drift.
    #[test]
    fn the_units_environment_is_the_writers() {
        let who = Who::in_chat(Front::Telegram, "nox", "-100123");
        let env = detach_env(Verb::Upgrade, &who, Path::new("/home/ann/.eclipse/state"));
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(get(ENV_VERB).as_deref(), Some("upgrade"));
        assert_eq!(get(ENV_FRONT).as_deref(), Some("telegram"));
        assert_eq!(get(ENV_CHAT).as_deref(), Some("-100123"));
        assert_eq!(get(ENV_BOT).as_deref(), Some("nox"));
        assert_eq!(get(ENV_STATE).as_deref(), Some("/home/ann/.eclipse/state"));
    }

    /// Every directory a profile's runs could be locked in is walked — the `#376` lesson, kept in
    /// one place so `/restart`'s cost count and `eclipse upgrade`'s guard cannot disagree.
    #[test]
    fn every_profile_is_counted() {
        let dir = state();
        let root = dir.path();
        std::fs::create_dir_all(root.join("state/sessions")).unwrap();
        std::fs::create_dir_all(root.join("profiles/work/state/sessions")).unwrap();
        let dirs = session_dirs(root, None);
        assert!(dirs
            .iter()
            .any(|d| d.ends_with("state/sessions") && d.starts_with(root.join("state"))));
        assert!(dirs
            .iter()
            .any(|d| d.ends_with("profiles/work/state/sessions")));
    }

    /// `#1797`: a stale marker is cleared by the front that read it, and a marker that replaced it
    /// in between belongs to whoever wrote it — an unconditional unlink deleted a request that
    /// had just won its own `create_new`.
    #[test]
    fn a_stale_marker_is_cleared_only_while_it_is_still_the_one_that_was_read() {
        let dir = state();
        let stale = Pending {
            unit: "eclipse-restart-old".into(),
            verb: "restart".into(),
            at: 1,
        };
        write_pending(dir.path(), &stale).unwrap();
        let fresh = Pending {
            unit: "eclipse-upgrade-new".into(),
            verb: "upgrade".into(),
            at: now(),
        };
        // The reader's view of the file, then the replacement it cannot see.
        clear_pending_if_unchanged(dir.path(), &stale);
        assert!(!pending_path(dir.path()).exists(), "the stale marker goes");

        write_pending(dir.path(), &stale).unwrap();
        std::fs::write(
            pending_path(dir.path()),
            serde_json::to_string(&fresh).unwrap(),
        )
        .unwrap();
        clear_pending_if_unchanged(dir.path(), &stale);
        let held = queued_already(dir.path(), |_| true).expect("the fresh marker survives");
        assert_eq!(held.unit, "eclipse-upgrade-new");
    }

    /// `#2408`/`#2409`: the sweep count is reported once, and only while it is recent.
    #[test]
    fn a_sweep_count_is_taken_once_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(take_sweep(dir.path()), None);
        record_sweep(dir.path(), 3, now());
        assert_eq!(take_sweep(dir.path()), Some(3));
        assert_eq!(take_sweep(dir.path()), None, "read once");
        record_sweep(dir.path(), 2, now() - MAX_AGE_SECS - 1);
        assert_eq!(
            take_sweep(dir.path()),
            None,
            "stale sweep is not this start"
        );
    }
}
