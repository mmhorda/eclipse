//! `#509` slice 3: the Telegram bot adapter.
//!
//! A long-running gateway adapter driven by `[bots.<name>]` (`adapter = "telegram"`,
//! `token_env = "..."`). Bot tokens live in `.env` (or the process environment), never in
//! `config.toml`.
//!
//! Two invariants shape this module:
//!
//! 1. **The single-lead rule belongs to the lane.** Bots whose `token_env` resolves to the same
//!    Telegram token share one lane — one poller thread, one `getUpdates` offset. When a lane has
//!    two or more bots, only the single addressed bot answers; an unaddressed message is silent.
//! 2. **A wedged long-poll cannot take the dashboard down.** Each lane runs on its own dedicated
//!    OS thread with a private single-threaded Tokio runtime, bounded HTTP/connect timeouts,
//!    `catch_unwind` isolation, and holds no `AppState` lock or chat slot while polling.
//! 3. **A slash line is a command before it is a prompt** (`#1095`). The table in
//!    `eclipse_core::commands` decides what exists, and this lane serves exactly what the
//!    dashboard serves through the dashboard's own handler; the model never sees the line.
//!    Buttons arrive as `callback_query`, not as messages, so `allowed_updates` names both.

use eclipse_core::approvals::{Decider, Decision, Pending};
use eclipse_core::commands::{self, Front, Parsed};
use eclipse_core::config::{Config, EnvFn};
use eclipse_core::runtime::{AgentEvent, RunOptions};
use eclipse_core::steer::{Steer, SteerPush};
use eclipse_core::tools::Approver;
use eclipse_web::app::Shared;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Production Telegram Bot API root. Tests pass a loopback `http://127.0.0.1:<port>` base URL.
pub const DEFAULT_API_BASE: &str = "https://api.telegram.org";

/// Telegram's own maximum long-poll timeout, in seconds.
const MAX_POLL_TIMEOUT_SECS: u64 = 50;
const MIN_POLL_TIMEOUT_SECS: u64 = 1;
/// Hard client-side HTTP grace added on top of `poll_timeout_secs` for `getUpdates`.
const HTTP_GRACE_SECS: u64 = 10;
/// Telegram's `sendMessage` character ceiling.
const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4096;

/// Bounded timeouts and backoff parameters for one Telegram polling lane.
#[derive(Debug, Clone, Copy)]
pub struct PollTimings {
    /// Long-poll `timeout` query parameter sent to Telegram's `getUpdates` (seconds).
    pub poll_timeout_secs: u64,
    /// Hard client-side HTTP ceiling for one `getUpdates` request.
    pub http_timeout: Duration,
    /// Hard TCP connect ceiling.
    pub connect_timeout: Duration,
    /// Hard client-side HTTP ceiling for one `sendMessage` request.
    pub send_timeout: Duration,
    /// First retry delay after a failed or wedged poll.
    pub initial_backoff: Duration,
    /// Ceiling for exponential retry backoff.
    pub max_backoff: Duration,
}

impl PollTimings {
    pub fn from_config(cfg: &Config) -> Self {
        let poll_timeout_secs = cfg
            .gateway
            .telegram_poll_timeout_secs
            .clamp(MIN_POLL_TIMEOUT_SECS, MAX_POLL_TIMEOUT_SECS);
        Self {
            poll_timeout_secs,
            http_timeout: Duration::from_secs(poll_timeout_secs + HTTP_GRACE_SECS),
            connect_timeout: Duration::from_secs(10),
            send_timeout: Duration::from_secs(15),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }
}

/// One Telegram polling lane: a single bot token plus every declared bot that shares it.
#[derive(Clone)]
pub struct LaneSpec {
    pub api_base: String,
    pub token: String,
    pub bots: Vec<String>,
    /// The chats each bot will answer, by Telegram chat id (#754). A bot with no entry here never
    /// reaches the lane: the token is a secret but the bot's `@name` is not, so without a list any
    /// account that found it spent the owner's budget and ran the bot's allow-policy tools.
    pub allowed: std::collections::BTreeMap<String, Vec<i64>>,
    /// Whether each bot marks the message it answers (`#1487`), by bot name. Keyed like `allowed`
    /// because that is where the same consent already lives — and because two bots can share one
    /// token under the single-lead rule, where a lane-wide switch could not tell them apart. A name
    /// missing here reacts: the config default is on.
    pub reactions: std::collections::BTreeMap<String, bool>,
}

impl LaneSpec {
    /// Whether this bot puts a reaction on the message it answers (`#1487`).
    fn reacts(&self, bot: &str) -> bool {
        self.reactions.get(bot).copied().unwrap_or(true)
    }

    fn label(&self) -> String {
        self.bots.join(",")
    }
}

impl fmt::Debug for LaneSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaneSpec")
            .field("api_base", &self.api_base)
            .field("token", &"<redacted>")
            .field("bots", &self.bots)
            .finish()
    }
}

/// Observable health for one running Telegram lane (the bot token is never stored here).
#[derive(Debug, Clone, Default)]
pub struct LaneStatus {
    pub wedged_polls: u64,
    pub consecutive_errors: u64,
    pub last_error: Option<String>,
}

/// Handle to every spawned Telegram lane thread. Shutting down cancels in-flight polls and joins
/// each thread cleanly.
pub struct TelegramAdapters {
    shutdown: watch::Sender<bool>,
    threads: Vec<JoinHandle<()>>,
    /// The turns running on the main runtime, which no poller thread owns (`#2028`).
    turns: LiveTurns,
    #[cfg(test)]
    statuses: Vec<Arc<Mutex<LaneStatus>>>,
}

impl TelegramAdapters {
    pub fn empty() -> Self {
        let (shutdown, _) = watch::channel(false);
        Self {
            shutdown,
            threads: Vec::new(),
            turns: LiveTurns::default(),
            #[cfg(test)]
            statuses: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn statuses(&self) -> Vec<LaneStatus> {
        self.statuses
            .iter()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .collect()
    }

    /// Stop the lanes, then wait for the card edits a cancelled run left behind (`#1772`).
    ///
    /// The wait is the whole point of the `async`: a `/restart` or an `/upgrade` exits this process
    /// seconds after the lanes stop, and a gate card whose expiry edit was still in flight stayed in
    /// the chat with its buttons — which the *next* process then answers with "no longer live".
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        // `#2028`: the gate card's expiry edit is filed by the *turn* being cancelled, and the
        // turns are not the poller threads. Joining the pollers first left the list empty, so this
        // drain exited before the edit existed and the card stayed in the chat with its buttons.
        //
        // Bounded on purpose: the wait is for the cancellation, which is immediate, and not for a
        // wedged 300 s download — a Telegram that stopped answering must not hold a restart.
        let _ = self.turns.wait_idle(TURN_DRAIN).await;
        drain_gate_edits().await;
    }
}

impl Drop for TelegramAdapters {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Group declared `adapter = "telegram"` bots into lanes by resolved token.
///
/// Bots whose `token_env` resolves to the same Telegram token share one lane — one poller thread,
/// one `getUpdates` offset, and the lane's single-lead rule. A bot missing its token variable is
/// logged and skipped rather than failing startup, so the web dashboard stays reachable.
///
/// `default_api_base` is the cloud root; a bot's own `api_base` (`#2311`) replaces it, so one bot
/// can poll a self-hosted `telegram-bot-api --local` server while the rest stay on Telegram. Two
/// bots that share a token but name different bases cannot share the single poller an offset
/// needs, so the second is refused with a line naming both sides rather than silently polled
/// twice.
pub fn build_lanes(cfg: &Config, env: EnvFn<'_>, default_api_base: &str) -> Vec<LaneSpec> {
    let mut lanes: Vec<LaneSpec> = Vec::new();
    for (name, bot) in &cfg.bots {
        if bot.adapter.as_deref() != Some("telegram") {
            continue;
        }
        let Some(var) = bot.token_env.as_deref() else {
            eprintln!(
                "[telegram] bot `{name}` declares adapter = \"telegram\" without `token_env`; \
                 skipping Telegram lane"
            );
            continue;
        };
        let Some(token) = cfg.bot_token(env, bot) else {
            eprintln!(
                "[telegram] bot `{name}`: `token_env = \"{var}\"` is not set in `.env` or the \
                 environment; skipping Telegram lane"
            );
            continue;
        };
        // Absent or empty is the cloud; anything else is this lane's own Bot API root.
        let base = bot
            .api_base
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or(default_api_base)
            .trim_end_matches('/')
            .to_string();
        // No allowlist, no lane (#754). Silently starting one would mean any Telegram account that
        // found the bot's @name could spend the owner's budget and drive its allow-policy tools;
        // this is loud instead, and names the key that fixes it.
        let allowed = bot.allowed_chats.clone();
        if allowed.is_empty() {
            eprintln!(
                "[telegram] bot `{name}`: no `allowed_chats`; refusing to poll Telegram. Add \
                 `allowed_chats = [<your chat id>]` under `[bots.{name}]` — without it, any \
                 account that messages the bot runs it on your budget"
            );
            continue;
        }
        if let Some(existing) = lanes.iter_mut().find(|lane| lane.token == token) {
            if existing.api_base != base {
                eprintln!(
                    "[telegram] bot `{name}`: `api_base = \"{base}\"` but `{}` already polls this \
                     token against `{}`; one token is one `getUpdates` offset, so two bases cannot \
                     share it. Give the bots different tokens, or the same `api_base`",
                    existing.label(),
                    existing.api_base
                );
                continue;
            }
            existing.bots.push(name.clone());
            existing.allowed.insert(name.clone(), allowed);
            existing.reactions.insert(name.clone(), bot.reactions);
        } else {
            let mut map = std::collections::BTreeMap::new();
            map.insert(name.clone(), allowed);
            let mut reactions = std::collections::BTreeMap::new();
            reactions.insert(name.clone(), bot.reactions);
            lanes.push(LaneSpec {
                api_base: base.clone(),
                token,
                bots: vec![name.clone()],
                allowed: map,
                reactions,
            });
        }
    }
    lanes
}

/// Single-lead router owned by the lane (`#509`).
///
/// - When one bot owns the lane, every non-empty message goes to it; a leading address prefix
///   (`@nox`, `nox:`, `nox,`, `/nox`) is stripped cleanly.
/// - When two or more bots share a lane, **only** the single addressed bot answers: a leading
///   address wins first, otherwise the earliest `@<name>` mention on a word boundary wins, and an
///   unaddressed message returns `None` (silence).
pub fn select_lead(bots: &[String], text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() || bots.is_empty() {
        return None;
    }
    if bots.len() == 1 {
        if let Some((bot, rest)) = match_leading_address(bots, trimmed) {
            return (!rest.is_empty()).then_some((bot, rest));
        }
        return Some((bots[0].clone(), trimmed.to_string()));
    }
    if let Some((bot, rest)) = match_leading_address(bots, trimmed) {
        return (!rest.is_empty()).then_some((bot, rest));
    }
    match_inline_mention(bots, trimmed).map(|bot| (bot, trimmed.to_string()))
}

fn is_bot_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Whether `word` — the identifier after a leading slash — names a row of the command table.
///
/// `#1095`: this is the one question the address parser has to ask before it reads `/word` as
/// a bot. A lane whose bot is called `status` used to swallow `/status` whole — the address
/// matched, what was left was empty, and the lane dropped the message — and `model`, `stop` or
/// `help` are all names a bot can plausibly have.
fn is_command_word(word: &str) -> bool {
    let mut line = String::with_capacity(word.len() + 1);
    line.push('/');
    line.push_str(word);
    commands::lookup(&line).is_some()
}

fn find_bot(bots: &[String], candidate: &str) -> Option<String> {
    bots.iter()
        .find(|name| name.eq_ignore_ascii_case(candidate))
        .cloned()
}

/// Match a leading `/name`, `/name@bot_username`, `@name`, `name:`, or `name,` address.
fn match_leading_address(bots: &[String], text: &str) -> Option<(String, String)> {
    if let Some(after_slash) = text.strip_prefix('/') {
        let token_end = after_slash
            .find(char::is_whitespace)
            .unwrap_or(after_slash.len());
        let token = &after_slash[..token_end];
        let name_part = token.split('@').next().unwrap_or(token);
        // A command word is a command, not an address (`#1095`). The address forms that still
        // work for a bot named after one are `stop:`, `@stop`, and `/stop@bot_name` — the `@`
        // split above leaves that last one as `/stop`, which is the point.
        if is_command_word(name_part) {
            // `#2813`: and `/stop@bot_name` was the form that comment promised and this branch
            // threw away. Telegram's own `/` menu sends the targeted spelling in a group, so a
            // multi-bot lane dropped every command picked from it — `/stop@nox` never reached the
            // command table at all. The target names the bot; the *whole line* is the answer,
            // because the dispatcher strips `@target` off itself (`without_target`).
            let target = token
                .split_once('@')
                .map(|(_, t)| t)
                .filter(|t| !t.is_empty());
            let bot = find_bot(bots, target?)?;
            // The line as it arrived, trimmed so the command table sees `/stop@nox`.
            let line = text.trim_end().to_string();
            return Some((bot, line));
        }
        let bot = find_bot(bots, name_part)?;
        let rest = after_slash[token_end..].trim().to_string();
        return Some((bot, rest));
    }
    if let Some(after_at) = text.strip_prefix('@') {
        let ident_end = after_at
            .find(|c: char| !is_bot_ident(c))
            .unwrap_or(after_at.len());
        let candidate = &after_at[..ident_end];
        let bot = find_bot(bots, candidate)?;
        let rest = after_at[ident_end..].trim_start();
        let rest = rest
            .strip_prefix(':')
            .or_else(|| rest.strip_prefix(','))
            .unwrap_or(rest)
            .trim()
            .to_string();
        return Some((bot, rest));
    }
    let ident_end = text.find(|c: char| !is_bot_ident(c)).unwrap_or(text.len());
    if ident_end == 0 || ident_end == text.len() {
        return None;
    }
    let tail = &text[ident_end..];
    let after_punct = tail.strip_prefix(':').or_else(|| tail.strip_prefix(','))?;
    // Require whitespace or end-of-string after `:` / `,` so URLs (`http:...`) never match.
    if !after_punct.is_empty() && !after_punct.starts_with(char::is_whitespace) {
        return None;
    }
    let bot = find_bot(bots, &text[..ident_end])?;
    Some((bot, after_punct.trim().to_string()))
}

/// Match the earliest `@<name>` mention on a left/right identifier boundary (so `foo@nox.com` and
/// `@nox_2` do not match `nox`).
fn match_inline_mention(bots: &[String], text: &str) -> Option<String> {
    let mut prev: Option<char> = None;
    for (idx, ch) in text.char_indices() {
        if ch == '@' && prev.is_none_or(|p| !is_bot_ident(p)) {
            let after = &text[idx + 1..];
            let ident_end = after
                .find(|c: char| !is_bot_ident(c))
                .unwrap_or(after.len());
            if ident_end > 0 {
                let candidate = &after[..ident_end];
                if let Some(bot) = find_bot(bots, candidate) {
                    return Some(bot);
                }
            }
        }
        prev = Some(ch);
    }
    None
}

/// Spawn one dedicated OS thread per Telegram lane.
///
/// Each thread builds its own private `current_thread` Tokio runtime for Telegram HTTP I/O, wraps
/// the loop in `catch_unwind`, and dispatches matched bot turns onto the gateway's Tokio runtime
/// handle without holding any lock or chat slot while polling.
pub fn spawn_lanes(state: Shared, lanes: Vec<LaneSpec>, timings: PollTimings) -> TelegramAdapters {
    if lanes.is_empty() {
        return TelegramAdapters::empty();
    }
    let main_handle = tokio::runtime::Handle::current();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut threads = Vec::with_capacity(lanes.len());
    // One counter for every lane this call starts: a shutdown waits for the turns of all of them.
    let turns = LiveTurns::default();
    #[cfg(test)]
    let mut statuses = Vec::with_capacity(lanes.len());

    for (idx, lane) in lanes.into_iter().enumerate() {
        let status = Arc::new(Mutex::new(LaneStatus::default()));
        #[cfg(test)]
        statuses.push(Arc::clone(&status));
        let st = state.clone();
        let handle = main_handle.clone();
        let rx = shutdown_rx.clone();
        let lane_turns = turns.clone();
        let label = lane.label();
        let thread_label = label.clone();
        let thread_name = format!("tg-lane-{}", idx + 1);
        match std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_lane_thread(
                        st,
                        handle,
                        lane,
                        timings,
                        rx,
                        Arc::clone(&status),
                        lane_turns,
                    );
                }));
                if outcome.is_err() {
                    let msg = "telegram lane thread panicked; exited without affecting the gateway";
                    eprintln!("[telegram] lane ({thread_label}): {msg}");
                    let mut guard = status.lock().unwrap_or_else(|e| e.into_inner());
                    guard.consecutive_errors = guard.consecutive_errors.saturating_add(1);
                    guard.last_error = Some(msg.to_string());
                }
            }) {
            Ok(join) => threads.push(join),
            Err(e) => {
                eprintln!("[telegram] could not spawn thread for lane ({label}): {e}");
            }
        }
    }

    TelegramAdapters {
        shutdown: shutdown_tx,
        threads,
        turns,
        #[cfg(test)]
        statuses,
    }
}

/// The facts a maintenance back line carries (`#2409`): version change, duration, turns affected,
/// sessions intact, config shape, stale locks cleared and the gateway pid. Kept pure so the
/// sentence is testable without a chat.
pub fn back_line(
    marker: &eclipse_core::maintenance::Marker,
    version: &str,
    now: u64,
    sessions: usize,
    swept: usize,
) -> String {
    let upgrade = marker.verb == "upgrade";
    let took = now.saturating_sub(marker.at);
    let total = if marker.started > 0 && marker.started <= now {
        now.saturating_sub(marker.started)
    } else {
        took
    };
    let mut facts: Vec<String> = Vec::new();
    let turn_word = if marker.turns == 1 { "turn" } else { "turns" };
    if upgrade {
        facts.push(format!("{} live {turn_word} finished first", marker.turns));
    } else {
        facts.push(format!("{} live {turn_word} dropped", marker.turns));
    }
    facts.push(format!(
        "{sessions} session{} intact",
        if sessions == 1 { "" } else { "s" }
    ));
    let shape =
        if marker.from_shape != 0 && marker.to_shape != 0 && marker.from_shape != marker.to_shape {
            format!(
                "config {} \u{2192} {} (migrated)",
                marker.from_shape, marker.to_shape
            )
        } else if marker.to_shape != 0 {
            format!("config unchanged ({})", marker.to_shape)
        } else {
            format!(
                "config unchanged ({})",
                eclipse_core::config::CONFIG_VERSION
            )
        };
    facts.push(shape);
    facts.push(format!(
        "{swept} stale lock{} cleared",
        if swept == 1 { "" } else { "s" }
    ));
    facts.push(format!("gateway active (pid {})", std::process::id()));
    let was = if !marker.from.is_empty() && marker.from != version {
        format!(" (was {})", marker.from)
    } else {
        String::new()
    };
    let verb = if upgrade { "upgrade" } else { "restart" };
    let header = if upgrade {
        format!("\u{2705} Back on {version}{was} \u{2014} {verb} {total} s")
    } else {
        format!("\u{1f504} Restarted in {total} s")
    };
    format!("{header} \u{2014} {}", facts.join(", "))
}

/// The one line a restart or an upgrade owes the chat that asked (`#1612`, `#1613`).
///
/// The binary wrote `<state>/maintenance.last` *before* it restarted the gateway; this function
/// spends it on the way up — once, for the front that asked, and only while it is still current
/// ([`eclipse_core::maintenance::take_marker`] compares the version and the age, so a file left by
/// another build or another hour says nothing). Anything else would be a "back on 0.31.5" from a
/// gateway that is running something else.
///
/// A failure to send is a journal line, never a reason not to serve: the dashboard and the API are
/// what this process is for.
pub fn announce_maintenance(cfg: &Config, state_dir: &std::path::Path, sessions: usize) {
    use eclipse_core::maintenance;
    let version = env!("CARGO_PKG_VERSION");
    // Called unconditionally: the marker is cleared here even when there is nothing to say, so it
    // cannot fire again on the next start.
    let Some(marker) = maintenance::take_marker(state_dir, version, maintenance::now()) else {
        return;
    };
    let swept = maintenance::take_sweep(state_dir).unwrap_or(0);
    if marker.front != "telegram" {
        return;
    }
    let (Some(bot), Some(chat)) = (marker.bot.clone(), marker.chat.clone()) else {
        return;
    };
    let Ok(chat_id) = chat.parse::<i64>() else {
        return;
    };
    let lanes = build_lanes(cfg, &eclipse_core::config::process_env, DEFAULT_API_BASE);
    let Some(lane) = lanes
        .into_iter()
        .find(|lane| lane.bots.iter().any(|name| name == &bot))
    else {
        eprintln!(
            "[telegram] maintenance: no lane carries bot `{bot}`, so the \"back\" line was not sent"
        );
        return;
    };
    let text = back_line(&marker, version, maintenance::now(), sessions, swept);
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        if let Err(e) = send_message(
            &client,
            &lane.api_base,
            &lane.token,
            chat_id,
            Reply::answer(&text, None, None),
            Duration::from_secs(20),
        )
        .await
        {
            let clean = sanitize(&e, &lane.token);
            eprintln!("[telegram] maintenance: could not send the \"back\" line: {clean}");
        }
    });
}

/// Convenience entry point used by `eclipse-gateway`'s `main`.
pub fn spawn_from_config(state: Shared, cfg: &Config) -> TelegramAdapters {
    let lanes = build_lanes(cfg, &eclipse_core::config::process_env, DEFAULT_API_BASE);
    if lanes.is_empty() {
        return TelegramAdapters::empty();
    }
    spawn_lanes(state, lanes, PollTimings::from_config(cfg))
}

fn run_lane_thread(
    state: Shared,
    main_handle: tokio::runtime::Handle,
    lane: LaneSpec,
    timings: PollTimings,
    mut shutdown_rx: watch::Receiver<bool>,
    status: Arc<Mutex<LaneStatus>>,
    turns: LiveTurns,
) {
    let label = lane.label();
    // `#1324`: this lane's row in `/api/status`, written by the thread that knows the answer. A
    // page that asked the network itself would be a second poller, and a page that read the journal
    // would be a person with a terminal open.
    let bots = lane.bots.clone();
    let lanes = state.lanes();
    let mut last_poll_ms: Option<u64> = None;
    // Owned, not borrowed: the lane's own name and bot list travel with the closure into the
    // runtime below, where `label` is already spoken for by the log lines.
    let (mine, my_bots) = (label.clone(), bots.clone());
    let publish = move |word: &'static str, polled: Option<u64>, error: Option<String>| {
        lanes.upsert(eclipse_web::status::LaneReport {
            lane: mine.clone(),
            bots: my_bots.clone(),
            state: word,
            last_poll_ms: polled,
            error,
        });
    };
    // Nothing has been polled yet: `stopped` until the first `getUpdates` comes back, which is the
    // truth about a lane that is still publishing its command menu.
    publish("stopped", None, None);
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let msg = format!("could not build private runtime: {e}");
            eprintln!("[telegram] lane ({label}): {msg}");
            record_error(&status, msg.clone(), false);
            publish("failed", None, Some(msg));
            return;
        }
    };
    let client = match reqwest::Client::builder()
        .connect_timeout(timings.connect_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            let msg = sanitize(&e.without_url().to_string(), &lane.token);
            eprintln!("[telegram] lane ({label}): could not build HTTP client: {msg}");
            record_error(&status, msg.clone(), false);
            publish("failed", None, Some(msg));
            return;
        }
    };

    eprintln!(
        "[telegram] lane ({label}) started (poll timeout {}s, hard HTTP ceiling {}s)",
        timings.poll_timeout_secs,
        timings.http_timeout.as_secs()
    );

    rt.block_on(async move {
        // Before the first poll: the "/" menu is what makes a command discoverable (`#1095`).
        match set_my_commands(&client, &lane.api_base, &lane.token, timings.send_timeout).await {
            Ok(n) => eprintln!("[telegram] lane ({label}): {n} command(s) published to the menu"),
            Err(err) => {
                let clean = sanitize(&err, &lane.token);
                eprintln!("[telegram] lane ({label}): no command menu: {clean}");
            }
        }
        let mut offset: i64 = 0;
        let mut backoff = timings.initial_backoff;
        // Chats already reported as not allowed, so a stranger messaging in a loop is one line.
        let mut refused: std::collections::HashSet<i64> = std::collections::HashSet::new();
        // `#1960`: one FIFO per `(bot, chat)`, for the life of the lane.
        let chats: ChatQueues = ChatQueues::default();
        // `#2374`: the steer queue of each conversation's running turn, live only while it runs.
        let steers: ChatSteers = ChatSteers::default();
        // `#2388`: the message each queued steer was sent as, so a leftover turn answers it.
        let steer_origins: ChatSteerOrigins = ChatSteerOrigins::default();
        // `#2431`: what a turn needs to queue its continuation — the same map, runtime and counter
        // this loop hands every turn.
        let queue = TurnQueue {
            queues: Arc::clone(&chats),
            handle: main_handle.clone(),
            turns: turns.clone(),
        };

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let poll_future = poll_updates(&client, &lane, offset, timings);
            let outer_ceiling = timings.http_timeout + Duration::from_millis(250);
            let polled = tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = tokio::time::timeout(outer_ceiling, poll_future) => res,
            };

            let updates = match polled {
                Ok(Ok(updates)) => {
                    backoff = timings.initial_backoff;
                    reset_errors(&status);
                    // `#1324`: a long-poll that came back is the only proof this lane is attached,
                    // and the page reads it here rather than from a log line.
                    last_poll_ms = Some(eclipse_core::session::now_ms());
                    publish("polling", last_poll_ms, None);
                    updates
                }
                Ok(Err(PollError::TimedOut)) | Err(_) => {
                    let msg = format!(
                        "getUpdates timed out after {:?} (wedged poll); retrying",
                        timings.http_timeout
                    );
                    let snap = record_error(&status, msg, true);
                    publish("backoff", last_poll_ms, snap.last_error.clone());
                    eprintln!(
                        "[telegram] lane ({label}): {} (wedged #{}, consecutive #{})",
                        snap.last_error.as_deref().unwrap_or(""),
                        snap.wedged_polls,
                        snap.consecutive_errors
                    );
                    if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                        break;
                    }
                    backoff = (backoff.saturating_mul(2)).min(timings.max_backoff);
                    continue;
                }
                Ok(Err(PollError::Other(msg))) => {
                    let clean = sanitize(&msg, &lane.token);
                    let snap = record_error(&status, clean, false);
                    publish("backoff", last_poll_ms, snap.last_error.clone());
                    eprintln!(
                        "[telegram] lane ({label}): {} (consecutive #{})",
                        snap.last_error.as_deref().unwrap_or(""),
                        snap.consecutive_errors
                    );
                    if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                        break;
                    }
                    backoff = (backoff.saturating_mul(2)).min(timings.max_backoff);
                    continue;
                }
            };

            for update in updates {
                offset = offset.max(update.update_id.saturating_add(1));
                // `#1095`: a press is the other half of a card, and it is not a message — it
                // must never become a prompt. It is still acknowledged: Telegram spins the
                // client until `answerCallbackQuery` arrives, so one left unanswered is a card
                // that looks stuck for ever. Nothing draws a button until the two gates do, so
                // the only press that can arrive today is a stale one.
                if let Some(query) = update.callback_query {
                    // `#1143`: the acknowledgement goes first, inside `serve_press`, because
                    // `press` can spend seconds on the network and the client spins until it is
                    // answered.
                    let press_state = state.clone();
                    let press_client = client.clone();
                    let press_base = lane.api_base.clone();
                    let press_token = lane.token.clone();
                    let press_label = label.to_string();
                    let press_timeout = timings.send_timeout;
                    main_handle.spawn(serve_press(
                        press_state,
                        press_client,
                        press_base,
                        press_token,
                        press_timeout,
                        press_label,
                        query,
                    ));
                    continue;
                }
                // `#1095`: being added to a chat, or taken out of one, is not a question. The
                // line is the whole point — a bot that joined a group it is not allowed to answer
                // used to be indistinguishable from a bot that was never invited.
                if let Some(member) = update.my_chat_member {
                    let was = member
                        .old_chat_member
                        .as_ref()
                        .map(|s| s.status.as_str())
                        .unwrap_or("");
                    let now = member
                        .new_chat_member
                        .as_ref()
                        .map(|s| s.status.as_str())
                        .unwrap_or("");
                    let allowed = lane
                        .allowed
                        .values()
                        .any(|chats| chats.contains(&member.chat.id));
                    eprintln!(
                        "[telegram] lane ({label}): {}",
                        membership_note(
                            member.chat.id,
                            member.chat.title.as_deref(),
                            was,
                            now,
                            allowed
                        )
                    );
                    continue;
                }
                // An edit is not a new question: re-running it would spend a turn and leave two
                // answers to one message. Saying so is one line and closes the loop (`#1095`).
                if let Some(edited) = update.edited_message {
                    let Some(words) = edited.words() else {
                        continue;
                    };
                    let Some((bot_name, _)) = select_lead(&lane.bots, words) else {
                        continue;
                    };
                    let allowed = lane
                        .allowed
                        .get(&bot_name)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    if !allowed.contains(&edited.chat.id) {
                        continue;
                    }
                    let edit_client = client.clone();
                    let edit_base = lane.api_base.clone();
                    let edit_token = lane.token.clone();
                    let edit_label = label.to_string();
                    let edit_timeout = timings.send_timeout;
                    let chat = edited.chat.id;
                    let message_id = edited.message_id;
                    // `#2273`: an edit inside a forum topic is answered in that topic, not in
                    // General — the same rule the turn path follows.
                    let thread = edited.message_thread_id;
                    main_handle.spawn(async move {
                        let said =
                            "an edit is not a new message — send it again if the ask changed";
                        if let Err(err) = send_message(
                            &edit_client,
                            &edit_base,
                            &edit_token,
                            chat,
                            Reply::answer(said, Some(message_id), thread),
                            edit_timeout,
                        )
                        .await
                        {
                            let clean = sanitize(&err, &edit_token);
                            eprintln!(
                                "[telegram] lane ({edit_label}): could not answer an edit: {clean}"
                            );
                        }
                    });
                    continue;
                }
                let Some(message) = update.message else {
                    continue;
                };
                if message.from.as_ref().is_some_and(|u| u.is_bot) {
                    continue;
                }
                // `#1095`: the words are optional now. A photo with no caption, a voice note, a
                // forwarded file — the message is what it carried, and dropping it because there
                // is no sentence was the lane answering a question nobody asked.
                //
                // `#2140`: but only when it carried something. A sticker, a pin notice, somebody
                // joining the group carries neither words nor a picture or file this lane can
                // hand a model, and the synthetic line below spent a whole turn answering it.
                let carries_something = message.photo.as_ref().is_some_and(|p| !p.is_empty())
                    || message.attached().is_some();
                let words = match message.words() {
                    Some(words) => words,
                    None if carries_something => "(no text — the message is the attachment)",
                    None => continue,
                };
                // `#2407`: a pending secret prompt takes a text reply in its chat — only a message
                // quoting the prompt (or any plain text in the bot's own DM), never a command, a
                // photo or another person's message in a group. The person's message is deleted
                // too, so the secret does not linger in the chat.
                let secret_key = lane.bots.iter().find_map(|bot| {
                    let key = (bot.clone(), message.chat.id);
                    let map = pending_secrets().lock().unwrap_or_else(|e| e.into_inner());
                    let entry = map.get(&key)?;
                    // `#2815`: `answers_open_secret` refuses a waiter whose prompt has not been
                    // posted yet (`prompt_message == 0`) — see its note.
                    answers_open_secret(entry, &message).then_some(key)
                });
                if let Some(key) = secret_key {
                    let text = message.text.clone().unwrap_or_default();
                    let waiter = pending_secrets()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&key);
                    if let Some(entry) = waiter {
                        let _ = entry.tx.send(text);
                    }
                    let delete_client = client.clone();
                    let delete_base = lane.api_base.clone();
                    let delete_token = lane.token.clone();
                    let delete_chat = message.chat.id;
                    let delete_message_id = message.message_id;
                    let delete_timeout = timings.send_timeout;
                    main_handle.spawn(async move {
                        let _ = delete_message(
                            &delete_client,
                            &delete_base,
                            &delete_token,
                            delete_chat,
                            delete_message_id,
                            delete_timeout,
                        )
                        .await;
                    });
                    continue;
                }
                let Some((bot_name, prompt)) = select_lead(&lane.bots, words) else {
                    continue;
                };
                // `#1141`: "is this a command?" is a question about the words the person typed,
                // so the line the table will be asked about is kept before anything is prefixed
                // to it. `/stop` sent as a reply used to arrive as `[reply to …]\n/stop` and go
                // to the model — the command table never saw a word of it.
                let line = prompt.clone();
                // `#1070`: the words may have come from a photo's caption, and a reply carries the
                // message it quotes as context — the turn needs to see what it is answering.
                let prompt = message.with_quote(prompt);
                // Only the chats this bot's owner listed get a turn (#754). Said once per chat:
                // a stranger who keeps sending is one line, not one per message.
                let allowed = lane
                    .allowed
                    .get(&bot_name)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if !allowed.contains(&message.chat.id) {
                    if refused.insert(message.chat.id) {
                        eprintln!(
                            "[telegram] lane ({label}): chat {} is not on `{bot_name}`'s \
                             allowed_chats; ignoring its messages",
                            message.chat.id
                        );
                    }
                    continue;
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                // `#1960`: the turn is queued, not spawned. Telegram hands several updates to one
                // poll, so one `spawn` per message is not an order: `/resume` used to be answered
                // inline here, ahead of a turn already spawned, and two messages in one chat could
                // reach `lane_session` in either order — the first landing in the session the
                // second had just opened. Every turn now goes to the queue of its own `(bot, chat)`
                // and that queue's worker runs one at a time, so arrival order is the order the
                // work happens in. The poll loop still never waits for a turn (`#868`): queueing is
                // a lock and a send, and the lane keeps reading.
                //
                // `/stop` is the one line that does not queue. It is sent to end the turn a FIFO
                // would put *ahead* of it, so the command runs here, in the poll loop's order, and
                // only its answer travels through the queue — behind the stopped turn's own last
                // message.
                let stop_answer = if names_stop(&line) {
                    match lane_command(state.clone(), &bot_name, message.chat.id, &line).await {
                        Some(answer) => Some(answer),
                        // A `/stop` nothing answered is not prose: the word never goes to the model
                        // as if it were a question.
                        None => continue,
                    }
                } else {
                    None
                };
                // `#2374`: while this chat's turn is working, plain words sent now join that turn
                // at its next iteration boundary — the same queue the interface's Enter and the
                // dashboard's composer fill — instead of waiting behind it as a second turn. A
                // command, a photo, a file or a steer the queue refused still takes its turn in
                // the FIFO below.
                if stop_answer.is_none()
                    && steerable(&message, &line)
                    && push_steer(&steers, &steer_origins, &bot_name, &message, &prompt)
                {
                    continue;
                }
                let job = TurnJob {
                    state: state.clone(),
                    bot: bot_name.clone(),
                    client: client.clone(),
                    api_base: lane.api_base.clone(),
                    token: lane.token.clone(),
                    label: label.to_string(),
                    status: Arc::clone(&status),
                    timeout: timings.send_timeout,
                    shutdown: shutdown_rx.clone(),
                    steers: Arc::clone(&steers),
                    steer_origins: Arc::clone(&steer_origins),
                    chat_id: message.chat.id,
                    message,
                    line,
                    prompt,
                    answered: stop_answer,
                    // `#1487`: whether *this* bot marks the message, decided here because the lane
                    // spec is what knows — two bots can share the token, and the switch is per bot.
                    reacts: lane.reacts(&bot_name),
                    // `#2431`: the queue a continuation of this turn goes to.
                    queue: queue.clone(),
                };
                queue.send(job);
            }
        }
    });
}

/// Whether the line names `/stop` — the one command that must not wait its turn (`#1960`).
///
/// `without_target` first, because in a group the word arrives as `/stop@bot_username` and the
/// table knows the bare one.
fn names_stop(line: &str) -> bool {
    without_target(line).split_whitespace().next() == Some("/stop")
}

/// One turn, owned, as its conversation's queue carries it (`#1960`).
///
/// Everything the poll loop used to capture for a spawned task is a field here, because the queue
/// holds the turn after the loop has moved on to the next update — which is the whole point.
///
/// `Clone` is for the one thing that needs a copy: a steer the run never reached is re-run as the
/// next turn from this same template (`#2374`).
#[derive(Clone)]
struct TurnJob {
    state: Shared,
    bot: String,
    client: reqwest::Client,
    api_base: String,
    token: String,
    label: String,
    status: Arc<Mutex<LaneStatus>>,
    timeout: Duration,
    shutdown: watch::Receiver<bool>,
    /// This lane's map of live steer queues (`#2374`); the worker arms it around a model turn.
    steers: ChatSteers,
    /// Where a leftover steer's message was (`#2388`). The steer queue holds the words alone, so
    /// the message they were sent as waits here for the turn that has to answer them.
    steer_origins: ChatSteerOrigins,
    chat_id: i64,
    /// The update as Telegram sent it: `ingest` downloads whatever it carried.
    message: TelegramMessage,
    /// The words the command table is asked about — before the quote and before any transcript
    /// prefix (`#1141`).
    line: String,
    /// The same words as the model is given them.
    prompt: String,
    /// An answer the poll loop already gave (`/stop`, `#1960`), which this turn only delivers.
    answered: Option<LaneAnswer>,
    /// Whether this bot marks the message it answers (`#1487`).
    reacts: bool,
    /// `#2431`: where a continuation of this turn is queued — the Continue button a
    /// budget-exhausted reply carries presses into the same conversation's FIFO.
    queue: TurnQueue,
}

impl TurnJob {
    /// The same conversation carrying `text` as its prompt instead of the update's words —
    /// the shape a steer that arrived after the run's last request takes (`#2374`, `#2388`).
    ///
    /// The steer it answers was plain words by construction (`steerable`), so this is a text-only
    /// message: carrying the first turn's `message` forward would make `ingest` download its
    /// attachment a second time, echo its transcript again, and hang its file notes on an answer
    /// that has nothing to do with them (`#2388`). The ids are the steer's own, so the ⚡/🔥 mark
    /// lands on the message the person actually sent and the reply hangs under it — the first
    /// turn's message is finished and is left alone.
    fn follow_up(&self, text: String) -> TurnJob {
        let origin = self
            .steer_origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(self.bot.clone(), self.chat_id));
        let (message_id, thread) = match origin {
            Some(origin) => (origin.message_id, origin.thread),
            // Nothing recorded — a steer from the dashboard, which has no chat message to point
            // at. The answer still belongs to this conversation, so it answers its first turn.
            None => (self.message.message_id, self.message.message_thread_id),
        };
        let message = TelegramMessage {
            message_id,
            chat: self.message.chat.clone(),
            from: self.message.from.clone(),
            text: Some(text.clone()),
            caption: None,
            message_thread_id: thread,
            reply_to_message: None,
            photo: None,
            document: None,
            voice: None,
            audio: None,
            video: None,
        };
        TurnJob {
            line: text.clone(),
            prompt: text,
            answered: None,
            message,
            ..self.clone()
        }
    }

    /// The same conversation carrying `text` as a plain new turn under the message this job's
    /// first turn answered — what a `▶ Continue` press builds (`#2474`).
    ///
    /// Unlike `follow_up` this never reads or removes the `(bot, chat)` entry in `steer_origins`:
    /// a `Continue` card keeps the ended turn's job, and a *different* turn of the same
    /// conversation may have recorded a live `SteerOrigin` since. Removing it here would steal
    /// that turn's steer message and leave its own leftover follow-up falling back to its
    /// `message_id`. So the ids are this job's own, and the steer map is left alone.
    fn continued(&self, text: String) -> TurnJob {
        let message = TelegramMessage {
            message_id: self.message.message_id,
            chat: self.message.chat.clone(),
            from: self.message.from.clone(),
            text: Some(text.clone()),
            caption: None,
            message_thread_id: self.message.message_thread_id,
            reply_to_message: None,
            photo: None,
            document: None,
            voice: None,
            audio: None,
            video: None,
        };
        TurnJob {
            line: text.clone(),
            prompt: text,
            answered: None,
            message,
            ..self.clone()
        }
    }

    /// Forget the message a steer came from when no follow-up turn will answer it (`#2388`).
    ///
    /// The run read that steer at a boundary, so it was answered inside the turn it steered; the
    /// record must not reach a later follow-up that has an origin of its own.
    fn forget_steer(&self) {
        self.steer_origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(self.bot.clone(), self.chat_id));
    }
}

/// Every conversation's queue on one lane, by `(bot, chat)`.
///
/// Two bots can share one token and one person can hold two conversations, so the key is both:
/// ordering is a promise to *one* conversation, and nothing here may make another wait.
type ChatQueues = Arc<
    Mutex<std::collections::HashMap<(String, i64), tokio::sync::mpsc::UnboundedSender<TurnJob>>>,
>;

/// The `Steer` queue of each conversation's running model turn, by `(bot, chat)` (`#2374`).
///
/// The conversation's worker puts the queue in just before the run starts and takes it out when
/// the run returns — the queue a run drains, the queue the poll loop pushes a mid-run message
/// into, and the queue the dashboard's `LiveRun` reaches through `POST /api/runs/:id/steer` are
/// all one handle.
type ChatSteers = Arc<Mutex<HashMap<(String, i64), Steer>>>;

/// The message a steer was sent as, by `(bot, chat)` (`#2388`).
///
/// A `Steer` holds the words alone — that is what the run reads, and the queue is the runtime's,
/// not this lane's. The follow-up turn that runs what a finished turn could not reach needs more
/// than the words: the message to mark ⚡/🔥 and to answer under. It is kept here, one per
/// conversation, written when the steer is queued and taken by `follow_up`.
type ChatSteerOrigins = Arc<Mutex<HashMap<(String, i64), SteerOrigin>>>;

/// Where a leftover steer was sent: the message id it answers, in the topic it was asked in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SteerOrigin {
    message_id: i64,
    thread: Option<i64>,
}

/// Takes the conversation's live queue back out when the turn ends, however it ends.
struct LiveSteer<'a> {
    steers: &'a ChatSteers,
    key: (String, i64),
}

impl<'a> LiveSteer<'a> {
    fn arm(steers: &'a ChatSteers, bot: &str, chat: i64, steer: Steer) -> Self {
        let key = (bot.to_string(), chat);
        steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), steer);
        Self { steers, key }
    }
}

impl Drop for LiveSteer<'_> {
    fn drop(&mut self) {
        self.steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

/// Whether a message that arrived while its chat is working can join the turn in flight: plain
/// words, not a command, and carrying no photo or file (`#2374`).
///
/// A command is answered by the table and a photo or a file has to be fetched and possibly
/// transcribed — work the turn already running cannot do at an iteration boundary — so both keep
/// their place in the FIFO as a turn of their own.
fn steerable(message: &TelegramMessage, line: &str) -> bool {
    !line.trim_start().starts_with('/')
        && message.photo.as_ref().is_none_or(|p| p.is_empty())
        && message.attached().is_none()
}

/// Push `text` into the chat's live steer queue, answering whether it was taken.
///
/// `false` covers both "no turn is working in this chat" and a refusal (the cap or the length):
/// in either case the message is still owed a turn, and the caller queues it as one.
///
/// A steer that is taken also records its own `message_id` beside the queue (`#2388`): if the run
/// returns without reading it, the follow-up turn answers *that* message rather than the one the
/// finished turn is already marked for.
fn push_steer(
    steers: &ChatSteers,
    origins: &ChatSteerOrigins,
    bot: &str,
    message: &TelegramMessage,
    text: &str,
) -> bool {
    let key = (bot.to_string(), message.chat.id);
    let steer = steers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned();
    let queued = matches!(
        steer.map(|s| s.push(text.to_string())),
        Some(SteerPush::Queued { .. })
    );
    if queued {
        let origin = SteerOrigin {
            message_id: message.message_id,
            thread: message.message_thread_id,
        };
        origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, origin);
    }
    queued
}
/// Hand one turn to its conversation's worker, starting the worker on first use.
///
/// One sender and one task per conversation, kept for the life of the lane: the set of keys is
/// what `allowed_chats` names, so it is a handful of entries, and a worker that ended would be a
/// turn with nowhere to go.
/// Where a turn goes to be run: the conversation's FIFO, the runtime that owns the worker, and the
/// counter a shutdown waits on (`#2028`).
///
/// `#2431`: bundled and carried on the turn itself, so a press can hand the *next* turn to the same
/// queue — the Continue button on a budget-exhausted reply runs in the chat's own order instead of
/// being spawned beside a turn already queued for it.
#[derive(Clone)]
struct TurnQueue {
    queues: ChatQueues,
    handle: tokio::runtime::Handle,
    turns: LiveTurns,
}

impl TurnQueue {
    /// Hand `job` to its conversation's worker, starting the worker on first use. `false` when the
    /// worker is gone, which only a shutdown makes possible.
    fn send(&self, job: TurnJob) -> bool {
        enqueue_turn(&self.queues, &self.handle, &self.turns, job)
    }
}

fn enqueue_turn(
    queues: &ChatQueues,
    handle: &tokio::runtime::Handle,
    turns: &LiveTurns,
    job: TurnJob,
) -> bool {
    let mut queues = queues.lock().unwrap_or_else(|e| e.into_inner());
    let key = (job.bot.clone(), job.chat_id);
    let sender = queues.entry(key.clone()).or_insert_with(|| {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<TurnJob>();
        let turns = turns.clone();
        handle.spawn(async move {
            while let Some(job) = rx.recv().await {
                // Counted from here, so a shutdown waits for what is actually running (`#2028`).
                let live = turns.enter();
                // `#2374`: words that arrived after the run's last model request are still in the
                // queue when it returns; they become the next turn, as they do in the interface.
                let mut next = job;
                loop {
                    let leftover = run_turn(next.clone()).await;
                    if leftover.is_empty() {
                        // `#2388`: a steer the run read at a boundary was answered inside it, so
                        // the message it came from is owed no follow-up turn.
                        next.forget_steer();
                        break;
                    }
                    next = next.follow_up(leftover.join("\n\n"));
                }
                drop(live);
            }
        });
        tx
    });
    // A worker only ends when every sender is gone, which on this lane is the process ending:
    // the send is here so a turn cannot vanish silently if that ever changes.
    if sender.send(job).is_err() {
        eprintln!(
            "[telegram] lane ({}): chat {} has no worker left; the turn was not answered",
            key.0, key.1
        );
        return false;
    }
    true
}

/// What a finished run hands the worker as the next turn (`#2374`, `#2642`).
///
/// A steer still queued when the run returned is work the person asked for, so it becomes the
/// next turn — unless the run was **stopped**. The worker turns a non-empty answer here into
/// `next.follow_up(…)`, which is a brand-new model turn: a `/stop` with anything left in the
/// queue would have run that turn before delivering `/stop`'s own reply, which is the opposite of
/// what stopping means. The queue is drained either way, so nothing stale survives the stop.
fn leftover_for_next_turn(was_stopped: bool, steer: &Steer) -> Vec<String> {
    let queued = steer.drain();
    if was_stopped {
        return Vec::new();
    }
    queued
}

/// Run one queued turn: everything the poll loop used to do inside its `spawn`.
///
/// Answers the words a steer left in the queue when the run returned (`#2374`) — they arrived
/// after the run's last model request, so the worker runs them as the next turn.
async fn run_turn(job: TurnJob) -> Vec<String> {
    // `#2431`: the turn as it arrived, kept whole so the Continue card a budget-exhausted reply
    // draws carries a template that can build this conversation's next turn.
    let template = job.clone();
    let TurnJob {
        state: turn_state,
        bot: turn_bot,
        client: turn_client,
        api_base: turn_base,
        token: turn_token,
        label: turn_label,
        status: turn_status,
        timeout: send_timeout,
        shutdown: turn_rx,
        steers: turn_steers,
        // `#2388`: read by the worker that re-runs a leftover steer, not by the turn itself.
        steer_origins: _,
        chat_id,
        message,
        line,
        prompt,
        answered: turn_answered,
        reacts: turn_reacts,
        // `#2431`: not read here — the card a budget-exhausted reply draws carries the turn, and
        // with it this queue, so the press that continues the work lands in the same FIFO.
        queue: _,
    } = job;
    // `#2141`: a turn that was already queued when a shutdown was signalled is dropped where it
    // stands. The lane thread that owns the poll loop is gone, so nothing this turn says can be
    // waited for — and starting it would mark the message, download an attachment of up to 50 MB
    // and run a command during the drain, for a process that is leaving.
    if *turn_rx.borrow() {
        return Vec::new();
    }
    let reply_to = message.message_id;
    let thread = message.message_thread_id;
    let turn_lane = Lane {
        client: turn_client.clone(),
        api_base: turn_base.clone(),
        token: turn_token.clone(),
        bot: turn_bot.clone(),
        chat_id,
        thread,
        timeout: send_timeout,
        gate: Duration::from_secs(GATE_SECS),
        // `#1670`: what the progress block may draw is decided by the chat.
        dm: message.chat.is_dm(),
        requester: message.from.as_ref().and_then(|u| u.id),
    };
    // `#1487`: ⚡ before anything else, and before `ingest` in particular — a
    // 300 s download is exactly the wait this answers. A reaction costs no
    // message, no notification and no scroll, so it says *it landed* without
    // spending the chat's attention.
    let reactor = Reactor::new(turn_lane.clone(), reply_to, turn_reacts);
    reactor.set(Stage::Accepted).await;
    // `#1095`, `#3168`: check `turn_answered` (e.g. `/stop` answered in the poll loop) and
    // `lane_command` BEFORE running `ingest`, so slash commands sent as media captions never waste
    // download/transcription work or echo transcripts before discarding them.
    let mut turn: Option<Reactor> = None;
    let mut stopped = false;
    let mut leftover: Vec<String> = Vec::new();
    let (outcome, command) = match turn_answered {
        // The answer `/stop` already gave in the poll loop (`#1960`).
        Some(answer) => (Ok(answer), Some(reactor)),
        None => match lane_command(turn_state.clone(), &turn_bot, chat_id, &line).await {
            // `#1487`: a command the table answered is a finished turn too.
            Some(answer) => (Ok(answer), Some(reactor)),
            // A model turn: now download/transcribe attachments and run the turn.
            None => {
                // `#1138`: the bytes are fetched inside the turn, so the lane has already
                // asked Telegram for the next update while this one is still downloading.
                let got = ingest(
                    &turn_state,
                    &turn_client,
                    &turn_base,
                    &turn_token,
                    &message,
                    send_timeout,
                )
                .await;
                // `#1174`: say what was heard before the answer. A transcript nobody sees is a
                // fact the turn is acting on that the person cannot check.
                for heard in &got.heard {
                    let line = transcript_echo(heard);
                    if let Err(err) = send_message(
                        &turn_client,
                        &turn_base,
                        &turn_token,
                        chat_id,
                        Reply::progress(&line, thread),
                        send_timeout,
                    )
                    .await
                    {
                        let clean = sanitize(&err, &turn_token);
                        eprintln!(
                            "[telegram] lane ({turn_label}): could not echo a transcript: {clean}"
                        );
                    }
                }
                let prompt = if got.notes.is_empty() {
                    prompt
                } else {
                    format!("{}\n\n{prompt}", got.notes.join("\n"))
                };
                // `#2374`: the queue this run drains, reachable by the poll loop while it works
                // and by the dashboard's `steer` row while it is live.
                let steer = Steer::new();
                let live = LiveSteer::arm(&turn_steers, &turn_bot, chat_id, steer.clone());
                let (outcome, was_stopped) = run_bot_turn(
                    turn_state,
                    turn_bot.clone(),
                    prompt,
                    got.images,
                    turn_lane,
                    reactor.clone(),
                    steer.clone(),
                    turn_rx,
                )
                .await;
                // The row leaves with the run before the queue is read: a push that arrives
                // after this point sees no live turn and is queued as the next turn instead.
                drop(live);
                // `#2642`: a run that was **stopped** does not hand its unconsumed steer on. The
                // worker turns a leftover steer into `next.follow_up(…)` — a brand-new model turn
                // — so a `/stop` followed by anything left in the queue ran that turn ahead of
                // delivering `/stop`'s own reply. Stopping is a fact about the chat's work, not
                // about one run, so what was queued for the run stops with it.
                leftover = leftover_for_next_turn(was_stopped, &steer);
                turn = Some(reactor);
                stopped = was_stopped;
                // `#2431`: a turn that spent its iteration budget says what it did and offers a way
                // to carry on — a card with a Continue button, in the same machinery `/model` and a
                // gate already use, so the person does not have to know which word resumes it.
                let answer = outcome.map(|reply| {
                    if reply.budget_reached {
                        budget_card(&turn_bot, reply.text, template)
                    } else {
                        LaneAnswer::Text(reply.text)
                    }
                });
                (answer, None)
            }
        },
    };
    // Whether the turn itself failed, kept because `answer` keeps only the text.
    let failed = outcome.is_err();
    let answer = match outcome {
        Ok(answer) => answer,
        // The offset has already moved past this update, so Telegram will not
        // redeliver it: a silent failure lost the message and left the lane reading
        // healthy (#753). Say it in the chat — in chunks, because an error longer
        // than 4096 characters is a 400 — and record it as a failed send is.
        Err(why) => {
            let clean = sanitize(&why, &turn_token);
            record_error(&turn_status, clean.clone(), false);
            eprintln!("[telegram] lane ({turn_label}): bot `{turn_bot}` turn failed: {clean}");
            LaneAnswer::Text(format!("I could not answer that turn: {clean}"))
        }
    };
    // `#1095`: a reply hands files over the way every Eclipse surface does — a
    // `MEDIA:/path` line — and the words that explain them stay in the prose. This
    // is the lane's half of `deliver`; the web's half already existed.
    //
    // `#2274`: whether one of them landed is remembered, because a reply that is *only* those
    // lines has no words left once `answer_messages` strips them, and an empty answer must not
    // read as a turn that failed after the file reached the chat.
    let mut delivered_file = false;
    if let LaneAnswer::Text(text) = &answer {
        for path in eclipse_core::deliver::files(text) {
            match send_file(
                &turn_client,
                &turn_base,
                &turn_token,
                chat_id,
                thread,
                &path,
            )
            .await
            {
                Ok(()) => delivered_file = true,
                Err(err) => {
                    let clean = sanitize(&err, &turn_token);
                    eprintln!("[telegram] lane ({turn_label}): could not deliver {path}: {clean}");
                    let said = format!("could not deliver `{path}`: {clean}");
                    let _ = send_message(
                        &turn_client,
                        &turn_base,
                        &turn_token,
                        chat_id,
                        Reply::answer(&said, Some(reply_to), thread),
                        send_timeout,
                    )
                    .await;
                }
            }
        }
    }
    let chunks = answer_messages(&answer);
    if chunks.is_empty() {
        // Nothing to say is not delivered: a command whose answer was empty says
        // nothing was answered (`#1773`), and so is a turn with no words. A file that was handed
        // over is the exception (`#2274`): the reply reached the chat, so the turn is done.
        if let Some(reactor) = command.or(turn.filter(|_| !stopped)) {
            reactor.finish(if delivered_file && !failed {
                Stage::Done
            } else {
                Stage::Failed
            });
        }
        return leftover;
    }
    // `#1095`: a picker takes the place of the picker before it. `/model` run
    // twice used to leave two cards in the chat and two live tokens behind them;
    // one prompt that is redrawn is what a shell does, and what a chat should.
    let previous = match &answer {
        LaneAnswer::Card {
            slot: Some(slot), ..
        } => card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&slot_key(&slot.key.0, chat_id, &turn_base)),
        _ => None,
    };
    if let Some(old) = &previous {
        cards()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&old.token);
    }
    let mut drawn: Option<i64> = None;
    for (i, chunk) in chunks.iter().enumerate() {
        let sent = match (&answer, previous.as_ref().filter(|_| i == 0)) {
            // The card this replaces: redraw it, buttons and all.
            (LaneAnswer::Card { markup, .. }, Some(prev)) => {
                let edited = edit_message_text(
                    &turn_client,
                    &turn_base,
                    &turn_token,
                    chat_id,
                    prev.message_id,
                    Reply::redraw(chunk, markup),
                    send_timeout,
                )
                .await;
                match edited {
                    Ok(()) => Ok(prev.message_id),
                    // Too old to edit, or deleted by hand: a fresh card beats
                    // none, and the old one is already out of the registry.
                    Err(_) => {
                        send_message(
                            &turn_client,
                            &turn_base,
                            &turn_token,
                            chat_id,
                            Reply::card(chunk, Some(reply_to), thread, markup),
                            send_timeout,
                        )
                        .await
                    }
                }
            }
            (LaneAnswer::Card { markup, .. }, None) => {
                send_message(
                    &turn_client,
                    &turn_base,
                    &turn_token,
                    chat_id,
                    Reply::card(chunk, Some(reply_to), thread, markup),
                    send_timeout,
                )
                .await
            }
            (LaneAnswer::Text(_), _) => {
                send_message(
                    &turn_client,
                    &turn_base,
                    &turn_token,
                    chat_id,
                    Reply::answer(chunk, Some(reply_to), thread),
                    send_timeout,
                )
                .await
            }
        };
        match sent {
            Ok(id) => {
                if drawn.is_none() {
                    drawn = Some(id);
                }
            }
            Err(err) => {
                let clean = sanitize(&err, &turn_token);
                eprintln!(
                    "[telegram] lane ({turn_label}): sendMessage for `{turn_bot}` \
                     failed: {clean}"
                );
                record_error(&turn_status, clean, false);
            }
        }
    }
    // `#1773`, `#2030`: and only now the finish mark, on what actually happened.
    // A reply that reached the chat is done; one that failed everywhere it was sent
    // is failed, because the message is still sitting there unanswered. A stopped
    // turn keeps the stage it had — 💀 would blame the model for somebody's
    // `/stop`.
    if let Some(reactor) = command.or(turn.filter(|_| !stopped)) {
        reactor.finish(if drawn.is_some() && !failed {
            Stage::Done
        } else {
            Stage::Failed
        });
    }
    // The card is in the chat now, so the slot knows which message to redraw next
    // time — and which to delete if it is closed (`#1095`).
    if let (
        Some(id),
        LaneAnswer::Card {
            slot: Some(slot), ..
        },
    ) = (drawn, &answer)
    {
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                (slot.key.0.clone(), slot.key.1.clone(), turn_base.clone()),
                LiveCard {
                    token: slot.token.clone(),
                    message_id: id,
                },
            );
    } else if drawn.is_none() {
        if let LaneAnswer::Card { markup, slot, .. } = &answer {
            // `#1523`, `#3167`: the send failed, so there is no message to press — remove the token
            // from `CARDS` whether the card took a conversation slot (`slot: Some`) or not (e.g.
            // `budget_card`'s `CardKind::Continue`, `slot: None`, which holds a boxed `TurnJob`).
            let mut map = cards().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = slot {
                map.remove(&slot.token);
                drop(map);
                forget_card(&slot.key.0, chat_id, &turn_base, &slot.token);
            } else if let Some(rows) = markup
                .get("inline_keyboard")
                .and_then(serde_json::Value::as_array)
            {
                for row in rows {
                    if let Some(buttons) = row.as_array() {
                        for btn in buttons {
                            if let Some(tok) = btn
                                .get("callback_data")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|d| d.split(':').next())
                            {
                                map.remove(tok);
                            }
                        }
                    }
                }
            }
        }
    }
    leftover
}

/// The turns in flight on one adapter set, so a shutdown can wait for them (`#2028`).
///
/// A turn is not a poller thread: it runs on the main runtime and it owns whatever gate card the
/// run drew, and the card's expiry edit is filed when that run is cancelled. Joining the pollers
/// and then draining the edits therefore drained a list the turns had not written to yet.
#[derive(Clone, Default)]
struct LiveTurns(Arc<LiveTurnsInner>);

#[derive(Default)]
struct LiveTurnsInner {
    count: std::sync::Mutex<usize>,
    /// Permits rather than waiters: `notify_one` leaves one behind when nothing is waiting, so a
    /// turn that ends between a waiter's count read and its await is not missed.
    idle: tokio::sync::Notify,
}

impl LiveTurns {
    /// Count one turn as running until the guard is dropped.
    fn enter(&self) -> LiveTurn {
        *self.0.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        LiveTurn(Arc::clone(&self.0))
    }

    /// How many turns are running right now.
    fn running(&self) -> usize {
        *self.0.count.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait until no turn is running, no longer than `limit`. `false` on the timeout.
    async fn wait_idle(&self, limit: Duration) -> bool {
        tokio::time::timeout(limit, async {
            loop {
                if self.running() == 0 {
                    return;
                }
                self.0.idle.notified().await;
            }
        })
        .await
        .is_ok()
    }
}

/// One running turn; dropping it is the turn ending.
struct LiveTurn(Arc<LiveTurnsInner>);

impl std::ops::Deref for LiveTurn {
    type Target = LiveTurnsInner;
    fn deref(&self) -> &LiveTurnsInner {
        &self.0
    }
}

impl Drop for LiveTurn {
    fn drop(&mut self) {
        let idle = {
            let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
            *count = count.saturating_sub(1);
            *count == 0
        };
        if idle {
            self.idle.notify_one();
        }
    }
}

async fn sleep_or_shutdown(delay: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        _ = shutdown_rx.changed() => *shutdown_rx.borrow(),
    }
}

fn record_error(status: &Arc<Mutex<LaneStatus>>, msg: String, wedged: bool) -> LaneStatus {
    let mut guard = status.lock().unwrap_or_else(|e| e.into_inner());
    if wedged {
        guard.wedged_polls = guard.wedged_polls.saturating_add(1);
    }
    guard.consecutive_errors = guard.consecutive_errors.saturating_add(1);
    guard.last_error = Some(msg);
    guard.clone()
}

fn reset_errors(status: &Arc<Mutex<LaneStatus>>) {
    let mut guard = status.lock().unwrap_or_else(|e| e.into_inner());
    guard.consecutive_errors = 0;
}

/// Scrub the bot token from any diagnostic string before it touches stderr or status.
fn sanitize(text: &str, token: &str) -> String {
    if token.is_empty() {
        text.to_string()
    } else {
        text.replace(token, "<redacted>")
    }
}

enum PollError {
    TimedOut,
    Other(String),
}

#[derive(Deserialize)]
struct ApiResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<TelegramMessage>,
    /// A button press (`#1095`). Telegram delivers a press here and nowhere else, and only
    /// when `allowed_updates` names `callback_query` — which is why nothing on this lane could
    /// be pressed at all.
    #[serde(default)]
    callback_query: Option<CallbackQuery>,
    /// An edited message (`#1095`). Subscribing to it is the difference between "nobody
    /// answered" and "the model answered the typo": an edit is a *second* message in Telegram's
    /// model, and re-running it would double-answer, so the lane says which it is.
    #[serde(default)]
    edited_message: Option<TelegramMessage>,
    /// The bot's own membership of a chat (`#1095`). Without this subscription a bot could be
    /// added to a group — where it then refused every message, because the chat id was not in
    /// `allowed_chats` — or kicked from one, and the lane looked identical either way. The chat
    /// id in it is the one thing that cannot be learned from outside the chat.
    #[serde(default)]
    my_chat_member: Option<Membership>,
}

/// The half of a button Telegram sends when someone presses it.
///
/// `id` is what `answerCallbackQuery` answers — until then the client shows a spinner. The
/// card's own payload (`data`) is not read yet: nothing in this slice draws a button, and a
/// field nobody reads is a field that rots.
#[derive(Deserialize)]
struct CallbackQuery {
    id: String,
    /// The card's payload — `"<token>:<choice>"`, where the token names the entry in
    /// `CARDS` and the choice says which button (`#1095`).
    #[serde(default)]
    data: Option<String>,
    /// The card itself, so a press can rewrite the message it came from.
    #[serde(default)]
    message: Option<TelegramMessage>,
}

/// One size of a picture (`#1095`). Telegram sends several and the largest is the only one
/// worth carrying: the rest are the client's thumbnails.
#[derive(Debug, Clone, Deserialize)]
struct PhotoSize {
    file_id: String,
    #[serde(default)]
    file_size: Option<u64>,
}

/// A file someone attached (`#1095`). Telegram's `document`, `video`, `audio` and `voice`
/// differ only in which of these fields are filled, so one struct reads all four.
#[derive(Debug, Clone, Deserialize)]
struct SentFile {
    file_id: String,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    /// Seconds of speech or video, when Telegram says (`#1095`): a voice note's length is
    /// part of what the model is being told, and the byte count the download reports is not.
    #[serde(default)]
    duration: Option<u32>,
    /// What Telegram says the file weighs, before anything is downloaded (`#1139`): a declared
    /// 2 GB is a "no" this box can say without spending a byte of a RAM-backed `/tmp`.
    #[serde(default)]
    file_size: Option<u64>,
}

#[derive(Clone, Deserialize)]
struct TelegramMessage {
    message_id: i64,
    chat: TelegramChat,
    from: Option<TelegramUser>,
    text: Option<String>,
    /// What Telegram puts with a photo or a document (`#1070`): a screenshot with a question is a
    /// message whose words are here, not in `text`, and the lane dropped it for having none.
    #[serde(default)]
    caption: Option<String>,
    /// The forum topic the message was sent in (`#1095`). The answer carries it back: without
    /// it, a question asked in a topic is answered in General, away from the conversation.
    #[serde(default)]
    message_thread_id: Option<i64>,
    /// The message this one replies to, when the sender quoted one (`#1070`). Boxed because a reply
    /// may itself be a reply and the shape is recursive; only one level of it is ever read.
    #[serde(default)]
    reply_to_message: Option<Box<TelegramMessage>>,
    #[serde(default)]
    photo: Option<Vec<PhotoSize>>,
    #[serde(default)]
    document: Option<SentFile>,
    #[serde(default)]
    voice: Option<SentFile>,
    #[serde(default)]
    audio: Option<SentFile>,
    #[serde(default)]
    video: Option<SentFile>,
}

/// How much of a quoted message travels along as context: enough to know what "fix that" meant,
/// not a second copy of the conversation (`#1070`).
const QUOTED_CHARS: usize = 200;

impl TelegramMessage {
    /// The words this message carries: `text`, or the `caption` Telegram puts with a photo or a
    /// document.
    fn words(&self) -> Option<&str> {
        self.text
            .as_deref()
            .or(self.caption.as_deref())
            .map(str::trim)
            .filter(|words| !words.is_empty())
    }

    /// `prompt`, with the message it replies to as one prefixed line of context (`#1070`).
    ///
    /// A reply is how a person points at a screenshot two messages up and says "fix that"; without
    /// the quote the turn arrives with nothing to point at. One line, flattened and clipped, and
    /// only one level deep — a quoted quote would grow without bound.
    fn with_quote(&self, prompt: String) -> String {
        let Some(quoted) = self.reply_to_message.as_deref() else {
            return prompt;
        };
        let Some(quote) = quoted.words().map(clip_quote) else {
            return prompt;
        };
        format!("[reply to {}: {quote}]\n{prompt}", quoted.sender())
    }

    /// What to call the sender of this message in a quoted line.
    fn sender(&self) -> String {
        self.from
            .as_ref()
            .map(TelegramUser::name)
            .unwrap_or_else(|| "someone".to_string())
    }
}

/// A quoted message on one line, and no longer than [`QUOTED_CHARS`] characters of it.
fn clip_quote(quoted: &str) -> String {
    let flat = quoted.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(QUOTED_CHARS) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

#[derive(Debug, Clone, Deserialize)]
struct TelegramChat {
    id: i64,
    /// A group or channel's name, when Telegram sends one: a log line that names the chat is one a
    /// person can act on (`#1095`).
    #[serde(default)]
    title: Option<String>,
    /// What kind of chat this is — `private`, `group`, `supergroup`, `channel` (`#1670`). Bot API
    /// 7 sends it with every `Chat`; it was left unread until something had to know whether a
    /// group could see what the block was about to draw.
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

impl TelegramChat {
    /// Whether this is the bot's own private conversation with the person (`#1670`).
    ///
    /// Absent or unrecognised is *not* private: the only caller draws a tool's raw arguments, and
    /// a group has more readers than the person whose workspace they came from. Fail closed.
    fn is_dm(&self) -> bool {
        self.kind.as_deref() == Some("private")
    }
}

/// One side of a membership change (`#1095`): `member`, `administrator`, `left`, `kicked`, …
#[derive(Debug, Deserialize)]
struct MembershipState {
    #[serde(default)]
    status: String,
}

/// `my_chat_member`: this bot was added to a chat, removed from one, or had its rights changed.
///
/// The update is only ever about the polling bot itself, so every one of them is worth a line.
#[derive(Debug, Deserialize)]
struct Membership {
    chat: TelegramChat,
    #[serde(default)]
    old_chat_member: Option<MembershipState>,
    #[serde(default)]
    new_chat_member: Option<MembershipState>,
}

/// What the lane says about a membership change — one line, in the gateway's log.
///
/// A chat the lane cannot answer is the case that needed saying out loud: the bot is in the group,
/// the person talks to it, and nothing happens, with no way to find the reason. Naming the id is
/// the whole fix, because that id is what `allowed_chats` is a list of.
fn membership_note(chat: i64, title: Option<&str>, was: &str, now: &str, allowed: bool) -> String {
    let named = match title {
        Some(t) if !t.is_empty() => format!("{t} ({chat})"),
        _ => chat.to_string(),
    };
    let leaving = matches!(now, "left" | "kicked");
    let arriving = matches!(now, "member" | "administrator")
        && matches!(was, "" | "left" | "kicked" | "restricted");
    if arriving {
        if allowed {
            format!("added to {named}; messages there are answered")
        } else {
            format!(
                "added to {named}; this chat is not in `allowed_chats`, so its messages are \
                 ignored — add {chat} there to allow it"
            )
        }
    } else if leaving {
        format!("no longer a member of {named} ({now}); it will not answer there")
    } else {
        format!("membership of {named} is now {now}")
    }
}

#[derive(Clone, Deserialize)]
struct TelegramUser {
    /// `#3166`: sender user id, used to verify group secret-prompt replies belong to the requester.
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    is_bot: bool,
    /// Names who was quoted in a reply (`#1070`); absent in fixtures that only check routing.
    #[serde(default)]
    first_name: Option<String>,
    #[serde(default)]
    username: Option<String>,
}

impl TelegramUser {
    /// The first name, else the handle, else "someone".
    fn name(&self) -> String {
        self.first_name
            .as_deref()
            .or(self.username.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("someone")
            .to_string()
    }
}

#[derive(Serialize)]
struct SendMessagePayload<'a> {
    chat_id: i64,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to_message_id: Option<i64>,
    /// The forum topic the message belongs to (`#1095`).
    #[serde(skip_serializing_if = "Option::is_none")]
    message_thread_id: Option<i64>,
    /// `Markdown` for an answer the model wrote, so code and emphasis render instead of
    /// arriving with their asterisks. Telegram's markdown is a parser, not a renderer, so this
    /// is always retried without it — see `send_message`.
    #[serde(skip_serializing_if = "Option::is_none")]
    parse_mode: Option<&'a str>,
    /// Inline keyboards (`#1095`): the buttons under a card, and the empty keyboard that
    /// removes them once the card has been answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_markup: Option<&'a serde_json::Value>,
}

/// One message on its way to a chat: the words, and where they belong (`#1095`).
///
/// A struct rather than three more parameters: `send_message` already takes six, and a call
/// spelled `None, None, Some(..)` is a call nobody can read.
struct Reply<'a> {
    text: &'a str,
    reply_to: Option<i64>,
    thread: Option<i64>,
    parse_mode: Option<&'a str>,
    markup: Option<&'a serde_json::Value>,
    /// Whether a `400` on the entities may be answered by sending the same words without them
    /// (`#1174`). True for an answer, whose words survive losing their markdown; false for the
    /// progress block, whose plain form is a different rendering rather than the same text with
    /// `<b>` left in it — that fallback belongs to the block, and it owns both renderings.
    downgrade: bool,
}

impl<'a> Reply<'a> {
    /// The lane's ordinary message: a chunk of the answer, replying to the message that asked,
    /// in the topic it was asked in, in the model's own markdown.
    fn answer(text: &'a str, reply_to: Option<i64>, thread: Option<i64>) -> Self {
        Self {
            text,
            reply_to,
            thread,
            parse_mode: Some("Markdown"),
            markup: None,
            downgrade: true,
        }
    }

    /// A card: words with buttons attached (`#1095`).
    fn card(
        text: &'a str,
        reply_to: Option<i64>,
        thread: Option<i64>,
        markup: &'a serde_json::Value,
    ) -> Self {
        Self {
            text,
            reply_to,
            thread,
            parse_mode: Some("Markdown"),
            markup: Some(markup),
            downgrade: true,
        }
    }

    /// `#2413`: a card whose words are already HTML — the approval gate, drawn like the progress
    /// block's tool cards. `downgrade` is on for the same reason it is on the Markdown card: a
    /// refused tag is answered by the same words without a parser, never by a missing card.
    fn card_html(
        text: &'a str,
        reply_to: Option<i64>,
        thread: Option<i64>,
        markup: &'a serde_json::Value,
    ) -> Self {
        Self {
            text,
            reply_to,
            thread,
            parse_mode: Some("HTML"),
            markup: Some(markup),
            downgrade: true,
        }
    }

    /// A card rewritten in place: no reply, no topic, because the message already sits where
    /// it belongs.
    fn redraw(text: &'a str, markup: &'a serde_json::Value) -> Self {
        Self {
            text,
            reply_to: None,
            thread: None,
            parse_mode: Some("Markdown"),
            markup: Some(markup),
            downgrade: true,
        }
    }

    /// The turn's progress block (`#1170`): the lane's own lines, in the topic the turn came
    /// from, with no quote and no markdown. It is sent once and rewritten in place, so a tool's
    /// output cannot carry an unbalanced `*` into a 400, and the answer underneath it stays the
    /// only message that replies to the person who asked.
    fn progress(text: &'a str, thread: Option<i64>) -> Self {
        Self {
            text,
            reply_to: None,
            thread,
            parse_mode: None,
            markup: None,
            downgrade: false,
        }
    }

    /// The same block with its weight (`#1174`): bold words, a `<pre>` for a command, and a
    /// `<blockquote>` for the verdict under it.
    ///
    /// Safe for arbitrary text for the reason `progress` was safe with no parser at all: every
    /// value is escaped before it reaches the text, and `downgrade: false` keeps this message from
    /// being retried as the same tags with no parser — the block draws its own plain fallback.
    fn progress_html(text: &'a str, thread: Option<i64>) -> Self {
        Self {
            text,
            reply_to: None,
            thread,
            parse_mode: Some("HTML"),
            markup: None,
            downgrade: false,
        }
    }
}

async fn poll_updates(
    client: &reqwest::Client,
    lane: &LaneSpec,
    offset: i64,
    timings: PollTimings,
) -> Result<Vec<Update>, PollError> {
    let mut url = format!(
        "{}/bot{}/getUpdates?timeout={}&allowed_updates=%5B%22message%22%2C%22edited_message%22%2C%22callback_query%22%2C%22my_chat_member%22%5D",
        lane.api_base, lane.token, timings.poll_timeout_secs
    );
    if offset > 0 {
        url.push_str(&format!("&offset={offset}"));
    }
    let resp = client
        .get(&url)
        .timeout(timings.http_timeout)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                PollError::TimedOut
            } else {
                PollError::Other(sanitize(&e.without_url().to_string(), &lane.token))
            }
        })?;
    let status = resp.status();
    let bytes = resp.bytes().await.map_err(|e| {
        if e.is_timeout() {
            PollError::TimedOut
        } else {
            PollError::Other(sanitize(&e.without_url().to_string(), &lane.token))
        }
    })?;
    if !status.is_success() {
        let detail = serde_json::from_slice::<ApiResponse<serde_json::Value>>(&bytes)
            .ok()
            .and_then(|r| r.description)
            .unwrap_or_default();
        let msg = if detail.is_empty() {
            format!("getUpdates answered HTTP {}", status.as_u16())
        } else {
            format!("getUpdates answered HTTP {}: {detail}", status.as_u16())
        };
        return Err(PollError::Other(sanitize(&msg, &lane.token)));
    }
    let parsed: ApiResponse<Vec<Update>> = serde_json::from_slice(&bytes)
        .map_err(|e| PollError::Other(format!("getUpdates returned invalid JSON: {e}")))?;
    if !parsed.ok {
        let desc = parsed
            .description
            .unwrap_or_else(|| "Telegram API returned ok = false".to_string());
        return Err(PollError::Other(sanitize(&desc, &lane.token)));
    }
    Ok(parsed.result.unwrap_or_default())
}

/// One `sendMessage`, with the retries a chat platform needs (`#868`).
///
/// One attempt turned a 429 or a transient 5xx into a lost chunk, and the caller stopped at the
/// first failure — so a long answer lost its tail while the offset had already moved past the
/// update. Three attempts, honouring `retry_after`; a 400 on the reply-to is retried without it,
/// because the usual cause is the person deleting the message being answered.
async fn send_message(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    chat_id: i64,
    reply: Reply<'_>,
    timeout: Duration,
) -> Result<i64, String> {
    let url = format!("{api_base}/bot{token}/sendMessage");
    let mut reply_to = reply.reply_to;
    // One unbalanced `*` in a model's answer is Telegram's `400 can't parse entities` — and a
    // lost reply. The first attempt carries the markdown; every retry after a 400 drops it, so
    // the answer arrives plain rather than not at all.
    let mut parse_mode = reply.parse_mode;
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let payload = SendMessagePayload {
            chat_id,
            text: reply.text,
            reply_to_message_id: reply_to,
            message_thread_id: reply.thread,
            parse_mode,
            reply_markup: reply.markup,
        };
        let sent = client
            .post(&url)
            .timeout(timeout)
            .json(&payload)
            .send()
            .await;
        let (wait, said) = match sent {
            Ok(resp) if resp.status().is_success() => {
                // The message id is what a card needs to rewrite itself (`#1095`); `0` when
                // the answer is a shape this lane has never seen, which costs only the edit.
                let sent = resp.json::<serde_json::Value>().await.unwrap_or_default();
                return Ok(sent["result"]["message_id"].as_i64().unwrap_or(0));
            }
            Ok(resp) => {
                let status = resp.status();
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok());
                let detail = sanitize(&resp.text().await.unwrap_or_default(), token);
                let detail: String = detail.trim().chars().take(300).collect();
                let said = if detail.is_empty() {
                    format!("sendMessage answered HTTP {}", status.as_u16())
                } else {
                    format!("sendMessage answered HTTP {}: {detail}", status.as_u16())
                };
                if status.as_u16() == 400
                    && reply.downgrade
                    && (parse_mode.is_some() || reply_to.is_some())
                {
                    // `#2136`: which field the 400 is about is the question its description
                    // answers, and guessing it costs a retry. `can't parse entities` is the
                    // model's markdown; `message to be replied not found` is the message the
                    // person answered, deleted under the turn. Dropping the mode first turned a
                    // deleted `reply_to` into a plain answer whose one remaining attempt carried
                    // the same dead quote.
                    let complaint = said.to_ascii_lowercase();
                    let about_entities = complaint.contains("entit") || complaint.contains("parse");
                    if about_entities {
                        if parse_mode.is_none() {
                            return Err(said);
                        }
                        parse_mode = None;
                    } else if reply_to.is_some() {
                        reply_to = None;
                    } else if parse_mode.is_some() {
                        // A 400 this lane does not recognise: the plain words it has always
                        // fallen back to, rather than no answer at all.
                        parse_mode = None;
                    } else {
                        return Err(said);
                    }
                    (Duration::from_millis(200), said)
                } else if status.as_u16() == 429 || status.is_server_error() {
                    // A ceiling on the server's own instruction: a reply held for an hour is a
                    // reply the person has stopped waiting for, and the answer is in the store.
                    let asked = retry_after.unwrap_or(1).clamp(1, 30);
                    (Duration::from_secs(asked), said)
                } else {
                    return Err(said);
                }
            }
            Err(e) => (
                Duration::from_millis(500 * u64::from(attempt)),
                sanitize(&e.without_url().to_string(), token),
            ),
        };
        if attempt >= 3 {
            return Err(said);
        }
        tokio::time::sleep(wait).await;
    }
}

/// A picture bigger than this is refused as a picture, not as a turn: the model's window is
/// the binding constraint, and a 40 MB scan is a file to open, not an image to look at.
const MAX_PICTURE_BYTES: u64 = 10 * 1024 * 1024;

/// The most one attachment may cost this box (`#1139`). The public Bot API serves nothing over
/// 20 MB, a local `--local` server allows far more, and the inbox lives under `temp_dir()` —
/// a tmpfs on a Linux box, so those bytes are RAM and nothing reclaims them on its own.
const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// What one chat's inbox may hold before its oldest files go (`#1139`). Two bounds, because a
/// thousand screenshots and one video are different ways to fill a disk.
const INBOX_MAX_BYTES: u64 = 128 * 1024 * 1024;
const INBOX_MAX_FILES: usize = 32;

/// What a message carried besides words (`#1095`).
#[derive(Default)]
struct Ingested {
    /// Lines for the prompt: where a file landed, and what a voice note said.
    notes: Vec<String>,
    /// Pictures, as the runtime's own part — the model sees the bytes, not a path.
    images: Vec<eclipse_core::message::ImagePart>,
    /// The clips the chat is told it heard (`#1174`). The transcript used to exist only inside the
    /// prompt: whoever spoke got an answer and no evidence of what was understood, so a mis-hearing
    /// could be caught only after the turn had spent money acting on it.
    heard: Vec<Heard>,
}

/// One clip, as the chat is told about it (`#1174`).
struct Heard {
    /// What it said, or `None` when no transcription route answered for it.
    words: Option<String>,
    /// Seconds Telegram reported, when it said.
    seconds: Option<u32>,
}

impl TelegramMessage {
    /// The one file-shaped thing this message carries, if any.
    fn attached(&self) -> Option<(&SentFile, &'static str)> {
        if let Some(f) = self.document.as_ref() {
            return Some((f, "file"));
        }
        if let Some(f) = self.video.as_ref() {
            return Some((f, "video"));
        }
        if let Some(f) = self.audio.as_ref() {
            return Some((f, "audio"));
        }
        if let Some(f) = self.voice.as_ref() {
            return Some((f, "voice note"));
        }
        None
    }

    /// Whether this is speech, whichever of the two shapes Telegram chose.
    fn spoken(&self) -> bool {
        self.voice.is_some() || self.audio.is_some()
    }
}

/// A name a file system and a prompt both accept: no separators, nothing exotic, and short.
fn safe_name(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.').to_string();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.chars().take(80).collect()
    }
}

/// Where an attachment lands: one directory per chat, under the platform's temp root.
///
/// Ephemeral on purpose. What the transcript keeps is the path, and a re-run of an old turn
/// that needs the file again is a turn whose answer said so.
fn inbox(chat: i64) -> std::path::PathBuf {
    eclipse_core::attachments::lane_inbox_root().join(chat.to_string())
}

#[derive(Deserialize)]
struct FileRef {
    #[serde(default)]
    file_path: Option<String>,
}

/// A byte count as the megabytes a person reads in a chat (`#1139`).
fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Fetch a file's bytes through the Bot API (`#1095`): `getFile` names a path and the same
/// server serves it back at `/file/bot<token>/<path>`. The public API and a local `--local`
/// server spell it the same way, which is why the lane needs no second base URL.
///
/// `ceiling` is a hard bound, not a hint (`#1139`): the body is read a chunk at a time and the
/// read stops the moment the bytes would pass it, so a server that lies about its
/// `content-length` cannot buffer a gigabyte into a `Vec<u8>` first.
async fn fetch_file(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    file_id: &str,
    timeout: Duration,
    ceiling: u64,
) -> Result<(String, Vec<u8>), String> {
    let named: ApiResponse<FileRef> = client
        .post(format!("{api_base}/bot{token}/getFile"))
        .timeout(timeout)
        .json(&serde_json::json!({ "file_id": file_id }))
        .send()
        .await
        .map_err(|e| sanitize(&e.without_url().to_string(), token))?
        .json()
        .await
        .map_err(|e| {
            // `#1959`: this error goes into the prompt the model reads, and a `reqwest::Error`
            // carries the URL it failed on — which is this request's, and the bot token is in it.
            sanitize(
                &format!(
                    "getFile answered something that is not an answer: {}",
                    e.without_url()
                ),
                token,
            )
        })?;
    if !named.ok {
        // The description is Telegram's own words, and a refused `getFile` describes the *token*
        // it refused: the same reason the line above strips the URL.
        return Err(sanitize(
            &named
                .description
                .unwrap_or_else(|| "getFile refused".to_string()),
            token,
        ));
    }
    let path = named
        .result
        .and_then(|f| f.file_path)
        .ok_or_else(|| "getFile named no path".to_string())?;
    // A download is not a poll: the poll's ceiling is a liveness bound, and a 50 MB video is a
    // transfer that takes minutes on a phone line.
    let mut resp = client
        .get(format!("{api_base}/file/bot{token}/{path}"))
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| sanitize(&e.without_url().to_string(), token))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("the download answered HTTP {}", status.as_u16()));
    }
    // A `content-length` is a hint, not a promise: refuse early on it, then count the bytes that
    // actually arrive, because a server that sends none still has to be bounded.
    if let Some(len) = resp.content_length() {
        if len > ceiling {
            return Err(format!(
                "it is {:.1} MB, past the {} MB this lane will download",
                megabytes(len),
                ceiling / (1024 * 1024)
            ));
        }
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        // `#1959`: a chunk error carries the request URL, and that URL is `/file/bot<token>/…`.
        .map_err(|e| sanitize(&format!("the download failed: {}", e.without_url()), token))?
    {
        if bytes.len() as u64 + chunk.len() as u64 > ceiling {
            return Err(format!(
                "it is past the {} MB this lane will download",
                ceiling / (1024 * 1024)
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err("the file arrived empty".to_string());
    }
    Ok((path, bytes))
}

/// Keep the bytes and answer with the path the prompt names.
fn keep_bytes(
    dir: &std::path::Path,
    name: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("could not make {}: {e}", dir.display()))?;
    let path = dir.join(name);
    std::fs::write(&path, bytes).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    Ok(path)
}

/// Keep one chat's inbox inside its bound (`#1139`): the oldest files go first, leaving room for
/// the one on its way in.
///
/// The directory is under `temp_dir()`, which is a tmpfs on a Linux box — so an unbounded inbox
/// is unbounded RAM, and nothing else was ever going to prune it. Returns how many files went.
fn prune_inbox(dir: &std::path::Path, incoming: u64, max_bytes: u64, max_files: usize) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let at = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((at, meta.len(), entry.path()))
        })
        .collect();
    files.sort_by_key(|(at, _, _)| *at);
    let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    let mut count = files.len();
    let mut removed = 0;
    for (_, len, path) in files {
        if total + incoming <= max_bytes && count < max_files {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            count = count.saturating_sub(1);
            removed += 1;
        }
    }
    removed
}

/// Turn whatever the message carried into prompt lines and pictures (`#1095`).
///
/// Never fails the turn: a download that dies becomes a line saying so, because a photo that
/// could not be fetched is not a reason to ignore the person who sent it.
async fn ingest(
    state: &Shared,
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    message: &TelegramMessage,
    timeout: Duration,
) -> Ingested {
    let mut got = Ingested::default();
    let dir = inbox(message.chat.id);
    let mention = |what: &str,
                   name: &str,
                   size: usize,
                   path: Option<&std::path::Path>,
                   said: Option<&str>| {
        let mb = size as f64 / (1024.0 * 1024.0);
        let mut line = match path {
            Some(p) => format!(
                "the user sent a {what}: `{name}` ({mb:.1} MB) — it is on disk at {}",
                p.display()
            ),
            None => format!("the user sent a {what}: `{name}` ({mb:.1} MB)"),
        };
        if let Some(text) = said {
            line.push_str(&format!("\nwhat it says, transcribed: {text}"));
        }
        line
    };

    // A picture: the biggest size Telegram offers, carried as bytes the model can look at.
    if let Some(biggest) = message
        .photo
        .as_ref()
        .and_then(|sizes| sizes.iter().max_by_key(|p| p.file_size.unwrap_or(0)))
    {
        // `#1139`: the size Telegram declares is answered before a byte is asked for — the
        // bytes used to arrive whole and be measured afterwards, which is RAM spent on a file
        // that was never going to be carried.
        if biggest.file_size.unwrap_or(0) > MAX_PICTURE_BYTES {
            got.notes.push(format!(
                "(a picture arrived but is {:.1} MB, past the {} MB a turn can carry — ask for it \
                 as a file instead)",
                megabytes(biggest.file_size.unwrap_or(0)),
                MAX_PICTURE_BYTES / (1024 * 1024)
            ));
        } else {
            match fetch_file(
                client,
                api_base,
                token,
                &biggest.file_id,
                timeout,
                MAX_PICTURE_BYTES,
            )
            .await
            {
                Ok((_, bytes)) => {
                    use base64::Engine as _;
                    let url = format!(
                        "data:image/jpeg;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(&bytes)
                    );
                    match eclipse_core::message::ImagePart::from_data_url("photo.jpg", &url) {
                        Ok(part) => got.images.push(part),
                        Err(why) => got.notes.push(format!(
                            "(a picture arrived and could not be carried: {why})"
                        )),
                    }
                }
                Err(why) => got.notes.push(format!(
                    "(a picture arrived and could not be fetched: {why})"
                )),
            }
        }
    }

    // A file, a video, or speech. Kept on disk; the prompt says where.
    if let Some((file, what)) = message.attached() {
        let name = safe_name(
            file.file_name.as_deref().unwrap_or(match what {
                "video" => "video.mp4",
                "voice note" => "voice.ogg",
                "audio" => "audio.mp3",
                _ => "file.bin",
            }),
            "file.bin",
        );
        // Two files with the same name in one chat would overwrite each other: the message id is
        // the only thing in an update that is unique per chat.
        let stored = format!("{}-{name}", message.message_id);
        // `#1139`: a declared size past the ceiling is a note, not a download. Nothing after this
        // point runs for such a message, so it leaves here rather than nesting one more block.
        //
        // `#1892`: a voice note over the transcription ceiling is refused *from its declared size*
        // too. It used to be fetched whole — up to 50 MiB into RAM and again into tmpfs, evicting
        // other files from the inbox — for a result that was knowable before the request.
        if message.spoken()
            && file.file_size.unwrap_or(0) > eclipse_core::audio::MAX_AUDIO_BYTES as u64
            && transcription_configured(state)
        {
            got.notes.push(format!(
                "(a {what} arrived but is {:.1} MB, past the {} MB a transcription can carry — \
                 send a shorter note, or the file as a document)",
                megabytes(file.file_size.unwrap_or(0)),
                eclipse_core::audio::MAX_AUDIO_BYTES / (1024 * 1024)
            ));
            return got;
        }
        if file.file_size.unwrap_or(0) > MAX_FILE_BYTES {
            got.notes.push(format!(
                "(a {what} arrived but is {:.1} MB, past the {} MB this lane will download — \
                 send a link instead)",
                megabytes(file.file_size.unwrap_or(0)),
                MAX_FILE_BYTES / (1024 * 1024)
            ));
            return got;
        }
        match fetch_file(
            client,
            api_base,
            token,
            &file.file_id,
            timeout,
            MAX_FILE_BYTES,
        )
        .await
        {
            Ok((_, bytes)) => {
                let bytes_len = bytes.len();
                prune_inbox(&dir, bytes.len() as u64, INBOX_MAX_BYTES, INBOX_MAX_FILES);
                match keep_bytes(&dir, &stored, &bytes) {
                    Ok(path) => {
                        // Speech is transcribed when a route is configured: a voice note is a
                        // question, and a path is not an answer to it.
                        let said = if message.spoken() {
                            match transcribe(state, &name, &bytes).await {
                                Ok(words) => words,
                                Err(why) => {
                                    // `#1871`: the reason is the person's to read — an over-cap
                                    // note and an install with no route used to say the same thing.
                                    got.notes.push(format!(
                                        "(a {what} arrived but could not be transcribed: {why})"
                                    ));
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        if message.spoken() {
                            got.heard.push(Heard {
                                words: said.clone(),
                                seconds: file.duration,
                            });
                        }
                        let mut line =
                            mention(what, &name, bytes_len, Some(&path), said.as_deref());
                        if let Some(secs) = file.duration {
                            line.push_str(&format!("\n(it runs {secs} seconds)"));
                        }
                        got.notes.push(line);
                        // A picture sent as a file is still a picture the model can look at.
                        if let Some(mime) = file.mime_type.as_deref() {
                            if mime.starts_with("image/") && bytes_len as u64 <= MAX_PICTURE_BYTES {
                                use base64::Engine as _;
                                let url = format!(
                                    "data:{mime};base64,{}",
                                    base64::engine::general_purpose::STANDARD.encode(&bytes)
                                );
                                if let Ok(part) =
                                    eclipse_core::message::ImagePart::from_data_url(&name, &url)
                                {
                                    got.images.push(part);
                                }
                            }
                        }
                    }
                    Err(why) => got
                        .notes
                        .push(format!("(a {what} arrived but could not be kept: {why})")),
                }
            }
            Err(why) => got.notes.push(format!(
                "(a {what} arrived and could not be fetched: {why})"
            )),
        }
    }

    got
}

/// The config this gateway was started with (`#1144`).
///
/// Not `Config::load(None)`, which resolves the default path for whatever `HOME` the process
/// happens to have: a gateway started with `--config`/`ECLIPSE_CONFIG`, or with a profile overlay
/// that sets `[audio] transcribe`, would have transcribed a voice note on a different route than
/// the agent it feeds — or not at all. `AppState` holds the two facts that name it.
///
/// `None` is said out loud once: the old `.ok()?` dropped a load error with no line anywhere.
fn lane_config(state: &Shared) -> Option<eclipse_core::config::Config> {
    match eclipse_core::config::Config::load_with_profile(
        state.config_path.as_deref(),
        state.profile.as_deref(),
        &eclipse_core::config::process_env,
    ) {
        Ok(cfg) => Some(cfg),
        Err(why) => {
            eprintln!("[telegram] could not read the config for a voice note: {why}");
            None
        }
    }
}

/// A voice note, as words — when this install has a transcription route (`#1095`).
///
/// `Ok(None)` is not a failure of the message: an install with no `[audio] transcribe` keeps the
/// file and says where it is, and the model can still answer about it. `Err` is a note the caller
/// puts in the message (`#1871`: the reason used to be printed to stderr and collapsed into the
/// same "not transcribed" sentence as a missing route).
///
/// The ceiling is `[audio] max_seconds`, tightened to [`TELEGRAM_VOICE_CEILING`] — `#1871`: a
/// literal `300` was passed where the configured value belongs, so `max_seconds = 60` still let a
/// five-minute note upload and `max_seconds = 600` refused a 301–600 s one with a sentence naming
/// 300 s. A chat message that takes five minutes to understand is a message somebody sent by
/// mistake, so the tighter chat ceiling is deliberate and `docs/USER.md` states it.
async fn transcribe(state: &Shared, name: &str, bytes: &[u8]) -> Result<Option<String>, String> {
    let cfg = match lane_config(state) {
        Some(cfg) => cfg,
        None => return Ok(None),
    };
    let route = match eclipse_core::audio::AudioRoute::transcribe_from(&cfg) {
        Some(route) => route,
        None => return Ok(None),
    };
    match eclipse_core::audio::transcribe_bytes(
        &route,
        name,
        bytes,
        None,
        eclipse_core::audio::MAX_AUDIO_BYTES,
        voice_ceiling(&cfg),
        cfg.tools.max_output_bytes,
    )
    .await
    {
        Ok(heard) => Ok(Some(heard.text)),
        Err(why) => Err(why),
    }
}

/// The tighter ceiling a voice note arriving in a chat is held to (`#1871`).
const TELEGRAM_VOICE_CEILING: u64 = 300;

/// `[audio] max_seconds`, but never looser than [`TELEGRAM_VOICE_CEILING`].
fn voice_ceiling(cfg: &eclipse_core::config::Config) -> u64 {
    cfg.audio.max_seconds.min(TELEGRAM_VOICE_CEILING)
}

/// Whether this install would transcribe a voice note at all (`#1892`: a note past the audio
/// ceiling is refused from its declared size, but only when there is a lane to hand it to).
fn transcription_configured(state: &Shared) -> bool {
    lane_config(state)
        .is_some_and(|cfg| eclipse_core::audio::AudioRoute::transcribe_from(&cfg).is_some())
}

/// What a file becomes in the chat (`#1174`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// A picture the client draws.
    Picture,
    /// The round player with a waveform: `sendVoice`, which takes Ogg/Opus and nothing else.
    Voice,
    /// The audio player with a progress bar: `sendAudio`, which takes MP3 and M4A.
    Audio,
    /// A file to download.
    Document,
}

/// Audio this lane will spend an `ffmpeg` run on before handing it over (`#1174`). Past this it is
/// a file to send, not a clip to convert.
const MAX_VOICE_SOURCE_BYTES: usize = 25 * 1024 * 1024;

/// How a file should be handed over, from what it is rather than what it is called (`#1174`).
///
/// The extension is the fallback, not the answer: a speech route that answers WAV to a request for
/// MP3 has already made a name a lie once (`#1071`, `#1154`), and a chat that plays a file in place
/// is a better delivery than one that hands over a download.
fn delivery_of(ext: &str, bytes: &[u8]) -> Delivery {
    if matches!(ext, "jpg" | "jpeg" | "png" | "webp") && bytes.len() <= MAX_PICTURE_BYTES as usize {
        return Delivery::Picture;
    }
    match eclipse_core::audio::sniff_media(bytes).map(|container| container.name) {
        Some("Ogg") => Delivery::Voice,
        Some("MP3" | "M4A" | "AAC" | "WAV" | "FLAC") => Delivery::Audio,
        _ => match ext {
            "ogg" | "opus" => Delivery::Voice,
            "mp3" | "m4a" | "aac" | "wav" | "flac" => Delivery::Audio,
            _ => Delivery::Document,
        },
    }
}

/// Whether `sendAudio` will take these bytes (`#1211`).
///
/// `sendAudio` plays MP3, M4A and AAC. `delivery_of` already sniffed the container eight lines
/// above; re-deciding from the extension sent WAV bytes named `.mp3` to a method that refuses them,
/// and downgraded MP3 bytes named `.wav` to a download the chat could have played. The extension is
/// the answer only when there is no header to read.
fn plays_in_place(bytes: &[u8], ext: &str) -> bool {
    match eclipse_core::audio::sniff_media(bytes).map(|container| container.name) {
        Some(name) => matches!(name, "MP3" | "M4A" | "AAC"),
        None => matches!(ext, "mp3" | "m4a" | "aac"),
    }
}

/// Where one upload goes (`#1174`): the five facts every media send shares.
///
/// A struct rather than five more parameters: `post_media` is a shim over one Bot API call, and a
/// call spelled `None, None, "sendPhoto"` is a call nobody can read.
#[derive(Clone, Copy)]
struct Hop<'a> {
    client: &'a reqwest::Client,
    api_base: &'a str,
    token: &'a str,
    chat_id: i64,
    thread: Option<i64>,
}

/// Hand a file to the chat (`#1095`, `#1174`).
///
/// A picture goes as a picture. Speech goes as a **voice bubble** — the round player a phone puts
/// under a thumb — which means Ogg/Opus: a speech route writes MP3 or WAV, so the bytes are
/// converted with `ffmpeg` (already this tree's tool for pictures, `attachments.rs`) and a box
/// without it still gets a playable audio file rather than a download. Anything else is a file,
/// because `sendVideo` re-encodes on some clients and a chat is a delivery, not a preview.
async fn send_file(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    chat_id: i64,
    thread: Option<i64>,
    path: &str,
) -> Result<(), String> {
    let file = std::path::Path::new(path);
    // `#2816`: the size is read from the metadata *before* the bytes are, the way the inbound
    // `ingest` does it. `std::fs::read` grew the whole file into a `Vec` first, and the only
    // ceiling in sight — `MAX_VOICE_SOURCE_BYTES` — was checked afterwards and gated `ffmpeg`
    // rather than the read, so a `MEDIA:` line naming a very large file or an unbounded special
    // file was memory the gateway held until it died.
    let meta = std::fs::metadata(file).map_err(|e| format!("{path}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{path} is not a regular file"));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{path} is {} MiB, over the {} MiB a chat can take",
            meta.len() / (1024 * 1024),
            MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(file).map_err(|e| format!("{path}: {e}"))?;
    if bytes.is_empty() {
        return Err(format!("{path} is empty"));
    }
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();
    let ext = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut kind = delivery_of(&ext, &bytes);
    let mut body = bytes;
    let mut file_name = name;
    if kind == Delivery::Voice {
        // Already Ogg/Opus: the container is right, and only the name a chat shows has to say so.
        file_name = ogg_name(&file_name);
    } else if kind == Delivery::Audio && body.len() <= MAX_VOICE_SOURCE_BYTES {
        // `#1174`: off the runtime thread — a subprocess is a second of wall clock, and the lane's
        // runtime also carries the poll and the other chats.
        let source = body.clone();
        if let Ok(Some(ogg)) =
            tokio::task::spawn_blocking(move || to_voice_container(&source)).await
        {
            body = ogg;
            file_name = ogg_name(&file_name);
            kind = Delivery::Voice;
        }
    }
    let hop = Hop {
        client,
        api_base,
        token,
        chat_id,
        thread,
    };
    let extra = duration_field(&body);
    match kind {
        Delivery::Picture => post_media(hop, "sendPhoto", "photo", &file_name, body, &[]).await,
        Delivery::Voice => post_media(hop, "sendVoice", "voice", &file_name, body, &extra).await,
        // `sendAudio` accepts MP3 and M4A only. Anything else that is audio — an FLAC, a WAV the
        // converter above could not turn into a bubble — is the file it is.
        Delivery::Audio if plays_in_place(&body, &ext) => {
            post_media(hop, "sendAudio", "audio", &file_name, body, &extra).await
        }
        Delivery::Audio | Delivery::Document => {
            post_media(hop, "sendDocument", "document", &file_name, body, &[]).await
        }
    }
}

/// One media upload, whichever method carries it (`#1174`).
async fn post_media(
    hop: Hop<'_>,
    method: &str,
    field: &str,
    name: &str,
    bytes: Vec<u8>,
    extra: &[(&str, String)],
) -> Result<(), String> {
    let mut form = reqwest::multipart::Form::new()
        .text("chat_id", hop.chat_id.to_string())
        .part(
            field.to_string(),
            reqwest::multipart::Part::bytes(bytes).file_name(name.to_string()),
        );
    for (key, value) in extra {
        form = form.text(key.to_string(), value.clone());
    }
    if let Some(thread) = hop.thread {
        form = form.text("message_thread_id", thread.to_string());
    }
    let sent = hop
        .client
        .post(format!("{}/bot{}/{method}", hop.api_base, hop.token))
        .timeout(Duration::from_secs(300))
        .multipart(form)
        .send()
        .await
        .map_err(|e| sanitize(&e.without_url().to_string(), hop.token))?;
    let status = sent.status();
    let answer: ApiResponse<serde_json::Value> = sent.json().await.unwrap_or(ApiResponse {
        ok: status.is_success(),
        result: None,
        description: None,
    });
    if !answer.ok {
        // `#1959`: the same scrub the send error just above already gets — Telegram's refusal
        // describes the token it refused, and this string reaches the chat.
        return Err(sanitize(
            &answer
                .description
                .unwrap_or_else(|| format!("{method} refused the file")),
            hop.token,
        ));
    }
    Ok(())
}

/// `duration`, when the file says how long it is (`#1174`): Telegram draws `0:00` on a clip it has
/// to guess, and a voice message that claims to be empty is a delivery that reads as broken.
fn duration_field(bytes: &[u8]) -> Vec<(&'static str, String)> {
    match eclipse_core::audio::duration_seconds(bytes) {
        Some(seconds) if seconds >= 0.5 => {
            vec![("duration", format!("{}", seconds.round() as u32))]
        }
        _ => Vec::new(),
    }
}

/// How long one `ffmpeg` conversion may run before it is killed (`#1891`).
const VOICE_CONVERT_LIMIT: Duration = Duration::from_secs(30);

/// The converter this box runs: `ffmpeg`, or what `ECLIPSE_FFMPEG` names.
///
/// The suite puts a script there — the same seam it already uses for `systemctl` — so the
/// conversion path is exercised by a test rather than assumed (`#1901`).
fn converter_binary() -> String {
    std::env::var("ECLIPSE_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string())
}

/// A private scratch directory for one conversion (`#1891`).
///
/// The old code built both file names from `pid` plus a nanosecond stamp in the shared temp
/// directory: two sends in the same tick — or after the `duration_since` fallback returned zero —
/// collided, and a failed write returned through `.ok()?` leaving the half-written `.in` behind.
/// A directory of its own is unique by construction, and its drop removes whatever is in it.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Option<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "eclipse-voice-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).ok()?;
        Some(Self(dir))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Wait for `child` at most `limit`, killing it on timeout (`#1891`: `Command::output()` has no
/// deadline, so a malformed clip that keeps `ffmpeg` spinning blocked the delivery worker for as
/// long as it ran).
fn wait_bounded(
    child: &mut std::process::Child,
    limit: Duration,
) -> Option<std::process::ExitStatus> {
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Speech as Ogg/Opus, the one container Telegram draws as a voice bubble (`#1174`).
///
/// Best effort and bounded, on a scratch directory that is removed either way: this box may have no
/// `ffmpeg`, and a clip that will not convert is still an audio file the chat can play, so the
/// caller falls back rather than refusing the delivery.
fn to_voice_container(bytes: &[u8]) -> Option<Vec<u8>> {
    let scratch = ScratchDir::new()?;
    let input = scratch.file("input");
    let output = scratch.file("output.ogg");
    std::fs::write(&input, bytes).ok()?;
    let mut child = match std::process::Command::new(converter_binary())
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(&input)
        .args([
            "-vn", "-c:a", "libopus", "-b:a", "48k", "-ar", "24000", "-ac", "1",
        ])
        .arg(&output)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(why) => {
            eprintln!("[telegram] no ffmpeg for a voice bubble ({why}); sending audio as a file");
            return None;
        }
    };
    let status = match wait_bounded(&mut child, VOICE_CONVERT_LIMIT) {
        Some(status) => status,
        None => {
            eprintln!(
                "[telegram] ffmpeg did not finish a voice bubble within {}s; sending audio as a file",
                VOICE_CONVERT_LIMIT.as_secs()
            );
            return None;
        }
    };
    if !status.success() {
        let mut said = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            use std::io::Read as _;
            let _ = stderr.read_to_string(&mut said);
        }
        eprintln!(
            "[telegram] ffmpeg could not make a voice bubble: {}",
            said.trim().chars().take(200).collect::<String>()
        );
        return None;
    }
    std::fs::read(&output)
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

/// A file name with the extension a voice bubble needs, for the name the chat shows.
fn ogg_name(name: &str) -> String {
    let stem = std::path::Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("voice");
    format!("{stem}.ogg")
}
/// Publish the lane's commands to the client (`#1095`).
///
/// Without this the "/" menu is empty and the whole surface is undiscoverable: a person has to
/// guess that `/help` exists before it can tell them what exists. Sent once per lane, before the
/// first poll; a refusal is logged and the lane carries on, because a menu is not a turn.
async fn set_my_commands(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    timeout: Duration,
) -> Result<usize, String> {
    #[derive(Serialize)]
    struct Row {
        command: String,
        description: String,
    }
    // Telegram's own spelling: the word without its slash, lowercase, and a description well
    // inside its 256-character cap — the table's lines are one sentence each.
    let rows: Vec<Row> = commands::COMMANDS
        .iter()
        .filter(|c| c.serves(Front::Telegram))
        .map(|c| Row {
            command: c.name.trim_start_matches('/').to_string(),
            description: c.help.to_string(),
        })
        .collect();
    let sent = client
        .post(format!("{api_base}/bot{token}/setMyCommands"))
        .timeout(timeout)
        .json(&serde_json::json!({ "commands": rows }))
        .send()
        .await
        .map_err(|e| sanitize(&e.without_url().to_string(), token))?;
    let status = sent.status();
    if !status.is_success() {
        return Err(format!("setMyCommands answered HTTP {}", status.as_u16()));
    }
    Ok(rows.len())
}

/// What one Bot API attempt came back with (`#1143`).
enum Attempted {
    /// The call answered, and this is its body (`Value::Null` when the method says little).
    Ok(serde_json::Value),
    /// A 429 or a 5xx: the platform asked for the same call again, after `retry_after`.
    Asked(Duration, String),
    /// A refusal a retry cannot fix.
    Failed(String),
}

/// One POST of one Bot API method, classified (`#1143`).
///
/// `send_message` grew a retry policy because a 429 or a transient 5xx used to lose a chunk of
/// an answer; `answerCallbackQuery`, `editMessageText` and `deleteMessage` never did, so a press
/// during a busy minute was simply dropped. This is that policy in one place, so the four cannot
/// drift apart again.
async fn attempt(
    client: &reqwest::Client,
    token: &str,
    url: &str,
    payload: &serde_json::Value,
    timeout: Duration,
) -> Attempted {
    let sent = match client.post(url).timeout(timeout).json(payload).send().await {
        Ok(sent) => sent,
        Err(e) => return Attempted::Failed(sanitize(&e.without_url().to_string(), token)),
    };
    let status = sent.status();
    if status.is_success() {
        return match sent.json::<serde_json::Value>().await {
            Ok(body) => Attempted::Ok(body),
            Err(_) => Attempted::Ok(serde_json::Value::Null),
        };
    }
    // A ceiling on the server's own instruction: a reply held for an hour is a reply the person
    // has stopped waiting for, and the card's outcome is in the chat either way.
    let wait = sent
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, 30);
    let detail = sanitize(&sent.text().await.unwrap_or_default(), token);
    let said = format!(
        "HTTP {}: {}",
        status.as_u16(),
        detail.trim().chars().take(300).collect::<String>()
    );
    if status.as_u16() == 429 || status.is_server_error() {
        Attempted::Asked(Duration::from_secs(wait), said)
    } else {
        Attempted::Failed(said)
    }
}

/// A card call with the retries the platform needs (`#1143`): three attempts, honouring
/// `retry_after` on a 429 or a 5xx.
async fn call_with_retry(
    client: &reqwest::Client,
    token: &str,
    url: &str,
    payload: &serde_json::Value,
    timeout: Duration,
    what: &str,
) -> Result<serde_json::Value, String> {
    let mut tries = 0u32;
    loop {
        tries += 1;
        match attempt(client, token, url, payload, timeout).await {
            Attempted::Ok(body) => return Ok(body),
            Attempted::Asked(wait, _) if tries < 3 => tokio::time::sleep(wait).await,
            Attempted::Asked(_, said) => return Err(format!("{what} answered {said}")),
            Attempted::Failed(said) => return Err(format!("{what} answered {said}")),
        }
    }
}

/// Take a message away (`#1095`): how a closed card stops being furniture.
async fn delete_message(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    chat_id: i64,
    message_id: i64,
    timeout: Duration,
) -> Result<(), String> {
    let payload = serde_json::json!({ "chat_id": chat_id, "message_id": message_id });
    let url = format!("{api_base}/bot{token}/deleteMessage");
    call_with_retry(client, token, &url, &payload, timeout, "deleteMessage")
        .await
        .map(|_| ())
}

/// The vocabulary a turn wears on the message it came from (`#1487`). One table: a lane that wants
/// different words changes them here.
///
/// Telegram allows a bot **one reaction per message** ("as non-premium users, bots can set up to
/// one reaction per message"), so this is a stage machine over a single slot — every stage replaces
/// the last. Any standard emoji is allowed in a private chat (`available_reactions` is omitted
/// there, which the API defines as "all emoji reactions are allowed"), which is why the words are
/// this program's own rather than another agent's 👀/👍/👎.
const REACT_ACCEPTED: &str = "⚡";
const REACT_MEMORY: &str = "🧠";
const REACT_DONE: &str = "🔥";
const REACT_FAILED: &str = "💀";

/// Where one turn has got to, as the chat sees it (`#1487`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// The lane has the message and the model is about to draw. Says *it landed* independently of
    /// how long the run takes — which is the whole question a chat with a 5–28 s retain in it
    /// raises.
    Accepted,
    /// The bank is being consulted or written. A turn that never touches it skips this rather than
    /// lying about it.
    Memory,
    /// The turn answered.
    Done,
    /// The turn died.
    Failed,
}

impl Stage {
    fn glyph(self) -> &'static str {
        match self {
            Stage::Accepted => REACT_ACCEPTED,
            Stage::Memory => REACT_MEMORY,
            Stage::Done => REACT_DONE,
            Stage::Failed => REACT_FAILED,
        }
    }

    /// `is_big` on the one glyph that deserves the animation: a finished turn is the only moment
    /// the big one is honest.
    fn big(self) -> bool {
        self == Stage::Done
    }

    /// An outcome is the last word. `#1485` hands the memory write to the background, so its
    /// `AgentEvent::Retain` can land *after* the run returned — without this, a slow bank would
    /// paint 🧠 over 🔥 and the chat would read a finished turn as still thinking.
    fn terminal(self) -> bool {
        matches!(self, Stage::Done | Stage::Failed)
    }
}

/// Whether this event means the bank was touched (`#1487`): a memory write starting or settling
/// (`#1485`'s event), or the model reaching for the `memory` tool, which is `recall` and `reflect`.
///
/// Deliberately not "any tool that mentions memory": the point of 🧠 is that a person can see the
/// bank being used, and an event that does not use it must not claim it did.
fn touches_memory(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::Retain { .. } => true,
        // `#1486`: a per-turn recall *is* the bank being consulted, so 🧠 is as true of it as of a
        // retain or a `memory` call.
        AgentEvent::Recalled { .. } => true,
        AgentEvent::ToolCall { name, .. } => name == "memory",
        _ => false,
    }
}

/// The single-slot stage machine behind one message's reaction (`#1487`).
///
/// Cheap to clone: the run's progress task and the turn's own task both drive it, and they are not
/// the same task. Everything is a no-op when the bot's `reactions` is off, so a lane that does not
/// want marks pays one branch per stage.
#[derive(Clone)]
struct Reactor {
    lane: Lane,
    message_id: i64,
    enabled: bool,
    shown: std::sync::Arc<tokio::sync::Mutex<Shown>>,
}

/// What the chat is currently showing, and whether this lane may still ask.
#[derive(Default)]
struct Shown {
    stage: Option<Stage>,
    /// A refused reaction is logged once and never retried for the rest of the turn — the rule the
    /// progress block already follows for a muted edit. A deleted message or a missing right must
    /// not cost a Bot API call per stage.
    muted: bool,
}

impl Reactor {
    fn new(lane: Lane, message_id: i64, enabled: bool) -> Self {
        Self {
            lane,
            message_id,
            enabled,
            shown: std::sync::Arc::new(tokio::sync::Mutex::new(Shown::default())),
        }
    }

    /// Move the turn to `stage`, if the chat is allowed to see it.
    async fn set(&self, stage: Stage) {
        if !self.enabled {
            return;
        }
        // Held across the await so two stages cannot race for the one slot: the progress task's 🧠
        // and the turn task's 🔥 arrive from different tasks, and "one live reaction" is a fact
        // about the order these land in.
        let mut shown = self.shown.lock().await;
        if shown.muted || shown.stage == Some(stage) {
            return;
        }
        if shown.stage.is_some_and(Stage::terminal) {
            return;
        }
        match set_message_reaction(&self.lane, self.message_id, stage).await {
            Ok(()) => shown.stage = Some(stage),
            Err(why) => {
                shown.muted = true;
                eprintln!(
                    "[telegram] lane ({}): no more reactions this turn: {why}",
                    self.lane.bot
                );
            }
        }
    }

    /// Paint the turn's last stage without making anybody wait for it (`#1505`).
    ///
    /// The answer is ready the moment the run returns, and a mark explaining that the run is over
    /// is worth at most one round trip to somebody else's server — not one the person's answer
    /// queues behind. The stage machine is shared and the clone paints into the same one slot, so
    /// the ordering rule above still decides what the chat ends up showing: a background retain's
    /// 🧠 that lands after this cannot walk a finished turn back to busy.
    fn finish(&self, stage: Stage) {
        if !self.enabled {
            return;
        }
        let reactor = self.clone();
        tokio::spawn(async move { reactor.set(stage).await });
    }
}

/// How long one mark may cost the turn (`#1505`).
///
/// A reaction is a courtesy drawn on somebody else's message: it says what the turn is doing
/// without costing a message, a notification or a scroll. That is worth one attempt on a short
/// clock — not the retry policy the card calls share (`#1143`), whose failures lose something.
/// A mark that fails is already muted for the rest of the turn.
const REACT_TIMEOUT: Duration = Duration::from_secs(3);

/// Put one glyph on a message (`#1487`; Bot API 7.0+).
///
/// One call, never remove-then-add: Telegram keeps at most one reaction *per bot per message*, so
/// a second one replaces the first. (Another agent does remove-then-add because it also speaks
/// platforms that stack a sender's reactions; this lane speaks Telegram and nothing else.)
///
/// `#1505`: one attempt, straight through [`attempt`], never `call_with_retry`. A 429 on a
/// reaction used to spend three attempts and two `retry_after` sleeps under the reactor's mutex —
/// up to a minute and a half on the answer's critical path — and the glyph it was drawing is
/// replaced by the next stage anyway. The ⚡ before `ingest` is the same call, so a throttled
/// mark also used to hold a 300 s attachment download.
async fn set_message_reaction(lane: &Lane, message_id: i64, stage: Stage) -> Result<(), String> {
    let payload = serde_json::json!({
        "chat_id": lane.chat_id,
        "message_id": message_id,
        "reaction": [{ "type": "emoji", "emoji": stage.glyph() }],
        "is_big": stage.big(),
    });
    let url = format!("{}/bot{}/setMessageReaction", lane.api_base, lane.token);
    let clock = lane.timeout.min(REACT_TIMEOUT);
    match attempt(&lane.client, &lane.token, &url, &payload, clock).await {
        Attempted::Ok(_) => Ok(()),
        Attempted::Asked(_, said) | Attempted::Failed(said) => {
            Err(format!("setMessageReaction answered {said}"))
        }
    }
}

/// Acknowledge a button press (`#1095`).
///
/// Telegram keeps the client's spinner up until this answers, so every press gets one —
/// including a press on a card nobody in this process drew, which is the only kind this slice
/// can receive.
async fn answer_callback_query(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    query_id: &str,
    text: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    let mut payload = serde_json::json!({ "callback_query_id": query_id });
    if let Some(text) = text {
        payload["text"] = serde_json::json!(text);
    }
    let url = format!("{api_base}/bot{token}/answerCallbackQuery");
    call_with_retry(
        client,
        token,
        &url,
        &payload,
        timeout,
        "answerCallbackQuery",
    )
    .await
    .map(|_| ())
}

/// Rewrite the message a card was drawn on (`#1095`): the card becomes the outcome, and its
/// buttons are removed, so nothing is left to press twice.
async fn edit_message_text(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    chat_id: i64,
    message_id: i64,
    reply: Reply<'_>,
    timeout: Duration,
) -> Result<(), String> {
    let url = format!("{api_base}/bot{token}/editMessageText");
    let mut parse_mode = reply.parse_mode;
    // Three retries for a 429 or a 5xx, on the same policy `send_message` follows (`#1143`). A
    // 400 is a different question: the usual cause is one unbalanced `*`, so the mode is dropped
    // and the call goes again — the card still says something rather than nothing.
    let mut tries = 0u32;
    loop {
        let mut payload = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": reply.text,
        });
        if let Some(mode) = parse_mode {
            payload["parse_mode"] = serde_json::json!(mode);
        }
        if let Some(markup) = reply.markup {
            payload["reply_markup"] = markup.clone();
        }
        match attempt(client, token, &url, &payload, timeout).await {
            Attempted::Ok(_) => return Ok(()),
            Attempted::Asked(wait, _) if tries < 3 => {
                tries += 1;
                tokio::time::sleep(wait).await;
            }
            // A press that rewrites a card into what it already says is not a failure: Telegram
            // refuses the no-op edit, and the card is right either way.
            Attempted::Failed(said) if said.contains("message is not modified") => return Ok(()),
            // `#1209`: a `downgrade: false` is a promise only on the path that honours it.
            // `send_message` checks it; this path did not, so a 400 resent the raw `<b>` tags and
            // the chat kept showing them.
            Attempted::Failed(said)
                if said.contains("HTTP 400") && parse_mode.is_some() && reply.downgrade =>
            {
                parse_mode = None;
            }
            Attempted::Failed(said) => return Err(format!("editMessageText answered {said}")),
            Attempted::Asked(_, said) => {
                return Err(format!("editMessageText answered {said}"));
            }
        }
    }
}

/// Split a reply into Telegram-sized chunks (<= `max_units` **UTF-16 code units**), preferring
/// newline boundaries when available.
///
/// `#1142`: the Bot API's 4096 is counted in UTF-16 code units, not Unicode scalar values, so
/// every astral-plane character — an emoji, `𝕏`, most of what a chat reply is decorated with —
/// costs two. Counting `chars()` let a reply of 2049–4096 emoji pass as one chunk of up to 8192
/// units, `sendMessage` answered 400 `message is too long`, and the retry policy does not make a
/// 400 go away: the answer was lost after the turn had already run.
fn split_telegram_chunks(text: &str, max_units: usize) -> Vec<&str> {
    if max_units == 0 || text.encode_utf16().count() <= max_units {
        return vec![text];
    }
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.encode_utf16().count() <= max_units {
            chunks.push(rest);
            break;
        }
        // The byte offset where the chunk ends: whole characters, counted the way Telegram
        // counts them.
        let mut used = 0usize;
        let mut hard_byte = rest.len();
        for (i, ch) in rest.char_indices() {
            let width = ch.len_utf16();
            if used + width > max_units {
                hard_byte = i;
                break;
            }
            used += width;
        }
        let split_at = rest[..hard_byte]
            .rfind('\n')
            .filter(|pos| *pos > 0)
            .unwrap_or(hard_byte);
        let (head, tail) = rest.split_at(split_at);
        if !head.is_empty() {
            chunks.push(head);
        }
        rest = tail.strip_prefix('\n').unwrap_or(tail);
    }
    chunks
}

/// The messages one answer becomes (`#1293`): text is split, a card is clipped.
///
/// A card cannot be split — every chunk would need the buttons, and a press resolves by the
/// message it sits on — so it goes out as one message under the ceiling. It used to go out
/// *whole*: a card over 4096 UTF-16 units was `400 message is too long`, the retry policy does
/// not retry a 400, and the card never appeared at all.
fn answer_messages(answer: &LaneAnswer) -> Vec<String> {
    match answer {
        LaneAnswer::Text(text) => {
            let shown = eclipse_core::deliver::strip(text);
            let shown = tables_for_markdown(&shown);
            if shown.trim().is_empty() {
                return Vec::new();
            }
            split_telegram_chunks(&shown, TELEGRAM_MAX_MESSAGE_CHARS)
                .into_iter()
                .map(str::to_string)
                .collect()
        }
        // A card is one message: its chunks would each need the buttons.
        LaneAnswer::Card { text, .. } => vec![clip_card(text, TELEGRAM_MAX_MESSAGE_CHARS)],
    }
}

/// `#2718`: a GFM pipe table, drawn in the markup Telegram's legacy `Markdown` mode can read.
///
/// That mode has no table syntax at all, so a table arrived as raw pipes and a `|---|---|` line.
/// The cells are the reply's own words and the frame is ours, so the frame is drawn here: one
/// bullet a row, the head row bold, the cells separated by a dot — and a surface that draws no
/// table still reads every cell of it. A `| a | b |` with no delimiter row under it is prose and
/// is left exactly as the model wrote it.
fn tables_for_markdown(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    // `#2817`: a fenced code block is literal, and a GFM table example inside one is the model
    // showing a table rather than drawing one. This rewrite had no fence state at all, so every
    // pipe row in a ```` ``` ```` or `~~~` block came out as `*head · col*` and `• row · val`
    // inside the fence. The fence rule lives in `md::Parser` — one place, and the one the parser
    // the surfaces draw from uses — so it is driven here instead of restated.
    let mut fence = eclipse_core::md::Parser::default();
    while i < lines.len() {
        fence.line(lines[i]);
        if fence.in_fence() || is_fence_line(lines[i]) {
            out.push(lines[i].to_string());
            i += 1;
            continue;
        }
        let head = eclipse_core::md::table_cells(lines[i]);
        let aligns = head.as_ref().and_then(|cells| {
            lines
                .get(i + 1)
                .and_then(|delim| eclipse_core::md::table_aligns(delim, cells.len()))
        });
        let (Some(cells), Some(_)) = (head, aligns) else {
            out.push(lines[i].to_string());
            i += 1;
            continue;
        };
        // The delimiter itself is the rule, and legacy Markdown has no rule: spent, not printed.
        out.push(format!("*{}*", cells.join(" · ")));
        i += 2;
        while i < lines.len() {
            let Some(row) = eclipse_core::md::table_cells(lines[i]) else {
                break;
            };
            out.push(format!("• {}", row.join(" · ")));
            i += 1;
        }
    }
    out.join("\n")
}

/// Whether a line is a fence's own opening or closing run — read as a fence by `md::Parser`, so
/// the caller can emit it verbatim without asking whether a fence just opened or just closed
/// (`#2817`).
fn is_fence_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let Some(ch) = trimmed.chars().next().filter(|c| matches!(c, '`' | '~')) else {
        return false;
    };
    trimmed.chars().take_while(|&c| c == ch).count() >= 3
}

/// A card's text, clipped to `max` UTF-16 units with the size of the cut said in the body
/// (`#1293`, `#1522`).
///
/// The mark is inside the message on purpose: a body that stops mid-sentence reads as the whole
/// answer, and a person deciding on a button under it cannot see the part that was dropped. It
/// names how much was dropped as well as that something was: "clipped" alone leaves the reader
/// guessing whether a clause or a page went missing.
fn clip_card(text: &str, max_units: usize) -> String {
    let total = text.encode_utf16().count();
    if total <= max_units {
        return text.to_string();
    }
    // Room for the mark at its widest — a count that never fits inside the ceiling it is there to
    // respect would be the same 400 in a smaller box.
    const HEAD: &str = "\n… (clipped, ";
    const TAIL: &str = " more)";
    let room = max_units.saturating_sub(HEAD.len() + TAIL.len() + 12);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > room {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push_str(&format!("{HEAD}{}{TAIL}", total - used));
    out
}

/// The lane's answer to one line: words, or words with buttons attached (`#1095`).
#[derive(Clone)]
enum LaneAnswer {
    Text(String),
    Card {
        text: String,
        markup: serde_json::Value,
        /// Where this card lives, when the next one should take its place (`#1095`): a picker
        /// is a prompt, and running `/model` twice should redraw one prompt, not leave two.
        slot: Option<CardSlot>,
    },
}

/// The place a picker card occupies: one per conversation (`#1095`).
#[derive(Clone)]
struct CardSlot {
    /// `(bot, chat)` — a conversation has one prompt open at a time.
    key: (String, String),
    /// This card's own token, and its message once it exists, so the slot can tell one card
    /// from the next.
    token: String,
}

/// A card that is on screen in one conversation (`#1095`, `#1127`).
struct LiveCard {
    /// The token the card's *current* buttons carry. A press that redraws the card mints a new
    /// one, so this field is rewritten with it — a slot naming a token no message carries is how
    /// `✖ Close` came to delete nothing and still say "closed" (`#1127`).
    token: String,
    message_id: i64,
}

/// The live picker per conversation: `(bot, chat, api_base)` → its card (`#1095`).
///
/// One entry per conversation, not per token (`#1127`). The token identifies a *card*, and the map
/// used to be keyed by it, so a slot was recovered with an arbitrary `HashMap::iter().find()` and
/// went stale the first time a press redrew the card under a new token. The lane stays in the key:
/// a chat id is only unique per Telegram bot account, and two accounts can front one eclipse bot.
type Slots = std::sync::Mutex<std::collections::HashMap<(String, String, String), LiveCard>>;

/// Where a pressed card lives (`#1127`): one prompt per conversation, per lane.
fn slot_key(bot: &str, chat: i64, api_base: &str) -> (String, String, String) {
    (bot.to_string(), chat.to_string(), api_base.to_string())
}

fn card_slots() -> &'static Slots {
    static SLOTS: std::sync::OnceLock<Slots> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// `#2431`: what a model turn came back with — its words, and whether it stopped on the iteration
/// budget rather than on a final answer. The lane needs the second fact to attach a way forward; a
/// `Result<String, String>` had nowhere to keep it.
struct TurnReply {
    text: String,
    budget_reached: bool,
}

/// `#2431`: the answer a budget-exhausted turn gets — its summary, one line naming what happened,
/// and a Continue button (`CardKind::Continue`) that carries the work on in this conversation.
fn budget_card(bot_name: &str, summary: String, template: TurnJob) -> LaneAnswer {
    let Some(token) = card_token() else {
        // No token is no button: the summary still goes out as a message rather than being lost
        // to a refusal to draw a card.
        return LaneAnswer::Text(summary);
    };
    remember(
        &token,
        PendingCard {
            bot: bot_name.to_string(),
            kind: CardKind::Continue {
                template: Box::new(template),
            },
        },
    );
    LaneAnswer::Card {
        text: format!(
            "{summary}\n\n⏸ the iteration budget ran out — this is what got done, not the whole \
job. Press Continue to carry on in this conversation, or ask for something else."
        ),
        markup: keyboard(&[("▶ Continue".to_string(), format!("{token}:0"))]),
        // No slot: a budget card is not a picker, and taking the conversation's slot would let it
        // replace a `/model` prompt the person is still looking at.
        slot: None,
    }
}

/// A card whose buttons are still live (`#1095`).
///
/// A press arrives as its own update on the same lane, so a card has to remember what its
/// buttons mean: which bot it belongs to, which step of the picker it is, and the options in the
/// order they were drawn. A press *takes* the entry, so a second tap on the same card is stale by
/// construction — which is what a double tap in a chat looks like from here.
struct PendingCard {
    bot: String,
    kind: CardKind,
}

enum CardKind {
    /// The provider step: the routes the config declares, drawn as `RouteRow`s so the card can be
    /// redrawn from what was remembered instead of looking the endpoints up a second time.
    ///
    /// `#2473`: the chat's pin (`model_card`'s `pin_route` / `pin_model`) travels with the card, so
    /// a press redraws the markers the header names instead of the lane's configured default.
    Routes {
        rows: Vec<RouteRow>,
        pin_route: Option<String>,
        pin_model: Option<String>,
    },
    /// The model step: what that route's endpoint said it serves, as they were drawn.
    Models {
        route: Option<String>,
        options: Vec<String>,
        /// Whether a `Back` button was drawn under them.
        back: bool,
        /// The provider step this card came from, so going back is the *same* card and not a
        /// second, subtly different one (`#1123`).
        routes: Vec<RouteRow>,
        /// The chat's pin (`#2473`): what the model list marks and what `Back` redraws with, so a
        /// scope line cannot turn back into the lane default without it.
        pin_route: Option<String>,
        pin_model: Option<String>,
    },
    /// A gate (`#1095`): something in the run is *waiting* on this press. `done[i]` is what the
    /// card says once button `i` is pressed, and `reply` is where the choice goes.
    Gate {
        done: Vec<String>,
        reply: Option<tokio::sync::oneshot::Sender<usize>>,
    },
    /// `/new` asking first (`#1462`): the conversation a press would file, by id. Nothing has
    /// happened yet when this card is on screen — the grants are still there and the row is still
    /// open — and only the first button changes that.
    NewSession { archive: String },
    /// `/restart` and `/upgrade` (`#1612`, `#1613`): the press is the consent, and the verb is what
    /// the queued unit will run. Nothing has been queued when this card is on screen.
    Maintenance { verb: String },
    /// `#2431`: a turn that spent its iteration budget answered with a summary and offered the one
    /// thing the person needs — a press that carries the work on. The template is the turn that
    /// just ended, so the continuation is a new turn in the same conversation with a fresh budget,
    /// under the message that asked.
    Continue { template: Box<TurnJob> },
}

static CARDS: OnceLock<Mutex<HashMap<String, PendingCard>>> = OnceLock::new();

fn cards() -> &'static Mutex<HashMap<String, PendingCard>> {
    CARDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember(token: &str, card: PendingCard) {
    let mut map = cards().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(token.to_string(), card);
}

/// The keyboard, laid out a row at a time. The payload is `"<token>:<choice>"` — Telegram caps
/// `callback_data` at 64 bytes, and a token plus two digits is nowhere near it.
fn keyboard_rows(rows: &[Vec<(String, String)>]) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let buttons: Vec<serde_json::Value> = row
                .iter()
                .map(|(label, data)| serde_json::json!({ "text": label, "callback_data": data }))
                .collect();
            serde_json::Value::Array(buttons)
        })
        .collect();
    serde_json::json!({ "inline_keyboard": rows })
}

/// One button per row: a model name is long, and two in a row turns both into ellipses.
fn keyboard(buttons: &[(String, String)]) -> serde_json::Value {
    let rows: Vec<Vec<(String, String)>> =
        buttons.iter().map(|button| vec![button.clone()]).collect();
    keyboard_rows(&rows)
}

/// The empty keyboard: what removes the buttons from a card that has been answered.
fn no_keyboard() -> serde_json::Value {
    serde_json::json!({ "inline_keyboard": [] })
}

/// The token that authorises a press (`#1095`). Six bytes was 48 bits — enough that guessing is
/// hopeless but not enough to be comfortable with, given the token is the only thing standing
/// between a stranger in a group chat and a button that runs a command. Sixteen bytes.
fn card_token() -> Option<String> {
    // `#1671`: `random_hex` fails only when the system RNG does, which no test can stage — so a
    // test build can break the mint on purpose, on its own thread and only for as long as a guard
    // says so. Nothing of this survives into a release build.
    #[cfg(test)]
    {
        if NO_CARD_TOKEN.with(|broken| broken.get()) {
            return None;
        }
    }
    eclipse_core::token::random_hex(16).ok()
}

#[cfg(test)]
thread_local! {
    /// Whether `card_token` is broken on this thread (`#1671`). A thread-local rather than a
    /// `static` on purpose: a test that fails the mint must not reach a press another test is
    /// running beside it.
    static NO_CARD_TOKEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Breaks `card_token` on this thread until it is dropped (`#1671`).
#[cfg(test)]
struct NoCardToken(bool);

#[cfg(test)]
impl NoCardToken {
    fn set() -> Self {
        Self(NO_CARD_TOKEN.with(|broken| broken.replace(true)))
    }
}

#[cfg(test)]
impl Drop for NoCardToken {
    fn drop(&mut self) {
        let was = self.0;
        NO_CARD_TOKEN.with(|broken| broken.set(was));
    }
}

/// One row of the provider step: an endpoint, the lanes that share it, and how many models it
/// serves (`#1123`).
///
/// The count is the reason to pick one endpoint over another, so it belongs on the row. `None` is
/// an endpoint that would not answer in time — saying nothing is honest about that, and a `0` is
/// not.
#[derive(Clone)]
struct RouteRow {
    id: String,
    label: String,
    models: Option<usize>,
}

impl RouteRow {
    /// What the button says. No icon: a button is already a button, and a glyph in front of every
    /// row in a list of three is decoration (`#1123`).
    fn text(&self) -> String {
        match self.models {
            Some(1) => format!("{} · 1 model", self.label),
            Some(n) => format!("{} · {n} models", self.label),
            None => self.label.clone(),
        }
    }

    /// The same row wearing the marker (`#2246`): this is the endpoint a run would answer on.
    ///
    /// A trailing `· current`, because a Telegram button has no colour and the label is the only
    /// place the marker can live — and because the count is the reason to pick one endpoint over
    /// another, so it stays on the row the marker is on. No glyph in front: every row would then
    /// wear one, which is the decoration `#1123` refused.
    fn current_text(&self) -> String {
        format!("{} · current", self.text())
    }
}

/// How long one endpoint gets to say how many models it serves. A picker that waits on a dead
/// endpoint is worse than a picker without that row's count.
const COUNT_TIMEOUT: Duration = Duration::from_millis(1500);

/// The provider step, in one place, so the first `/model` and a `Back` press cannot drift.
///
/// `current` is the model in force: the same line the first card carries, kept on the way back so
/// the card a person returns to is the card they left. `in_force` is the **row** that model is
/// answered on (`#2246`) — a route id, not a model name, because two lanes on one endpoint can
/// serve the same model and a row that happens to come first must not wear the marker (`#718`).
fn routes_card(
    rows: &[RouteRow],
    token: &str,
    current: Option<&str>,
    in_force: Option<&str>,
) -> (String, serde_json::Value) {
    let buttons: Vec<(String, String)> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let label = if Some(row.id.as_str()) == in_force {
                row.current_text()
            } else {
                row.text()
            };
            (label, format!("{token}:{i}"))
        })
        .collect();
    let head = match current {
        Some(model) => format!(
            "model: {model}\n{} endpoint(s) — pick the provider:",
            rows.len()
        ),
        None => format!("{} endpoint(s) — pick the provider:", rows.len()),
    };
    // `picker_keyboard` is the one with `✖ Close`: every way into this card has a way out.
    (head, picker_keyboard(&buttons, token))
}

/// `#2426`: the model a session pin puts in force, or `None` when the pin names only a route (the
/// route's own configured model answers then).
fn row_model(
    agent: &eclipse_core::runtime::Agent,
    pin: &eclipse_core::session::SessionPin,
) -> Option<String> {
    pin.model.clone().or_else(|| {
        let route = pin.route.as_deref()?;
        agent
            .route_infos_all()
            .into_iter()
            .find(|r| r.name == route)
            .map(|r| r.model)
    })
}

/// `#2426`: swap the head line of a picker card for the scope line, so every `/model` card says the
/// same thing about *which* conversation the pick is on.
fn with_scope(text: String, scope: &str) -> String {
    match text.split_once('\n') {
        Some((_, rest)) if text.starts_with("model: ") => format!("{scope}\n{rest}"),
        _ => format!("{scope}\n{text}"),
    }
}

/// The lane a run would start on (`#2246`): the `/route` pin, or the first route while nothing is
/// pinned. A pin outside the chain is already first in `route_infos_all` (`#920`), so the fallback
/// cannot name a second, different lane.
fn route_in_force(agent: &eclipse_core::runtime::Agent, pin_route: Option<&str>) -> Option<String> {
    // `#2473`: the chat's session pin decides the lane in force — a `/model` pick writes that
    // row and leaves the lane's own pin at the configured default, so the lane's `/route` pin is
    // only the fallback for a session that pinned no route of its own.
    pin_route
        .map(str::to_string)
        .or_else(|| agent.pinned_route())
        .or_else(|| agent.route_infos_all().first().map(|r| r.name.clone()))
}

/// The provider row in force, by the id a press would send (`#2246`).
///
/// `providers_all` folds every lane on one endpoint into a single row, named after `default` or
/// the first lane on that address, so a run pinned to a folded lane (`aux` on the endpoint whose
/// row is `default`) matches no row id at all. The row is therefore the one whose **endpoint**
/// carries the lane in force — the same grouping the card was drawn from.
fn provider_in_force(
    agent: &eclipse_core::runtime::Agent,
    pin_route: Option<&str>,
) -> Option<String> {
    let lead = route_in_force(agent, pin_route)?;
    let endpoint = agent
        .route_infos_all()
        .into_iter()
        .find(|r| r.name == lead)?
        .endpoint;
    agent
        .providers_all()
        .into_iter()
        .find(|p| p.endpoint.trim_end_matches('/') == endpoint.trim_end_matches('/'))
        .map(|p| p.name)
}

/// The model the model step may mark (`#2246`), on the card drawn for `route`.
///
/// A model name is meaningful on its route alone: the same name can be served by two lanes, and a
/// card that would pin another endpoint must not claim a model this press would not pick. So the
/// marker is the current model only when `route` is the lane in force; `None` for a card that lists
/// the endpoint in force under no pin (`model_card`'s single-endpoint drawing).
fn model_in_force(
    agent: &eclipse_core::runtime::Agent,
    route: Option<&str>,
    pin_route: Option<&str>,
    pin_model: Option<&str>,
) -> Option<String> {
    // `#2473`: the model in force is the session pin's — the one it names, or else the pinned
    // route's configured model — and the lane default only for a chat that pinned nothing.
    let in_force = pin_model.map(str::to_string).or_else(|| agent.model());
    match route {
        Some(route) if route_in_force(agent, pin_route).as_deref() == Some(route) => in_force,
        Some(_) => None,
        None => in_force,
    }
}

/// The routes the config declares, each with the size of the model list its endpoint reports.
async fn route_rows(agent: &eclipse_core::runtime::Agent) -> Vec<RouteRow> {
    let mut rows = Vec::new();
    for (id, label) in eclipse_web::verb::providers_on(agent) {
        let models = tokio::time::timeout(
            COUNT_TIMEOUT,
            eclipse_web::verb::models_on(agent, Some(&id)),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .map(|models| models.len());
        rows.push(RouteRow { id, label, models });
    }
    rows
}

/// A picker's keyboard: one row per name, and the way out on the last row (`#1095`).
fn picker_keyboard(buttons: &[(String, String)], token: &str) -> serde_json::Value {
    let mut rows: Vec<Vec<(String, String)>> =
        buttons.iter().map(|button| vec![button.clone()]).collect();
    rows.push(vec![("✖ Close".to_string(), format!("{token}:x"))]);
    keyboard_rows(&rows)
}

/// A model step's keyboard: one row per name, then one row for both ways out (`#1128`).
///
/// `⬅ Back` and `✖ Close` leave the step, so they belong on a row of their own — stacked they read
/// as two more models, and the card grows a fifth row for buttons nobody picks. `⬅` and not `←`
/// because a button label wants the emoji-presentation arrow; `⬅` and not `‹` because the tiny
/// glyph read as decoration (`#1124`).
fn model_keyboard(buttons: &[(String, String)], token: &str, back: bool) -> serde_json::Value {
    let mut rows: Vec<Vec<(String, String)>> =
        buttons.iter().map(|button| vec![button.clone()]).collect();
    let mut nav: Vec<(String, String)> = Vec::new();
    if back {
        nav.push(("⬅ Back".to_string(), format!("{token}:b")));
    }
    nav.push(("✖ Close".to_string(), format!("{token}:x")));
    rows.push(nav);
    keyboard_rows(&rows)
}

/// The model step's buttons: one per name, and the one a pick would *keep* says so (`#2246`).
///
/// The payload stays `"{token}:{i}"` — that is what resolves the press — so the marker lives in
/// the label, the only field a Telegram button can wear it in.
fn buttons_for(options: &[String], token: &str, current: Option<&str>) -> Vec<(String, String)> {
    options
        .iter()
        .enumerate()
        .map(|(i, option)| {
            let label = if Some(option.as_str()) == current {
                format!("{option} · current")
            } else {
                option.clone()
            };
            (label, format!("{token}:{i}"))
        })
        .collect()
}

/// `/new`'s two answers (`#1462`): the press that files the conversation, and the one that leaves
/// it alone. Glyphs on both, because this card asks the same kind of question the approval gate
/// does (`#1095`) and a bare `Cancel` beside a bare `Start` reads as two lines of text, not as a
/// decision (`#1476`). No `✖ Close`: Cancel *is* the way out, and two buttons that both did nothing
/// would be a card with a riddle in it.
fn confirm_keyboard(token: &str) -> serde_json::Value {
    // One decision, one row (`#1095`): the gate puts ✅ and ⛔ side by side because they answer a
    // single question, and stacking them reads as two separate choices (`#1480`). The picker's
    // one-per-row shape is for names, which are long; a yes/no is not.
    keyboard_rows(&[vec![
        ("✅ Start a new session".to_string(), format!("{token}:0")),
        ("⛔ Cancel".to_string(), format!("{token}:1")),
    ]])
}

/// `/restart` and `/upgrade`'s card (`#1612`, `#1613`): what it costs, what it means here, and two
/// buttons.
///
/// Nothing is queued while this is on screen. A message is one slip away from restarting a
/// production gateway, so the press is the consent — and the button's word says the verb rather
/// than "yes", because a yes to what?
fn maintenance_card(
    state: &Shared,
    bot: &str,
    chat: i64,
    verb: eclipse_core::maintenance::Verb,
) -> LaneAnswer {
    maintenance_card_if(
        state,
        bot,
        chat,
        verb,
        eclipse_core::maintenance::can_queue(),
    )
}

/// The card, given the answer to "can this box queue a unit at all".
///
/// The probe is a parameter because it is the one fact this function cannot establish for itself,
/// and because a test that had to have a systemd user manager to draw a card would be a test that
/// skips on CI. The lane asks the real box; the tests ask with a hand-written answer.
fn maintenance_card_if(
    state: &Shared,
    bot: &str,
    chat: i64,
    verb: eclipse_core::maintenance::Verb,
    queueable: std::result::Result<(), String>,
) -> LaneAnswer {
    use eclipse_core::maintenance;
    // A box that cannot queue says so *here*, rather than promising a "back" line that would never
    // come (`#1613`: a queued thing that never runs must not look queued).
    if let Err(why) = queueable {
        return LaneAnswer::Text(why);
    }
    let runs = eclipse_core::session::held_locks(state.store.dir());
    let cost = maintenance::cost(verb, &runs);
    let Some(token) = card_token() else {
        return LaneAnswer::Text(
            "could not ask before doing it: this process has no token to offer".to_string(),
        );
    };
    remember(
        &token,
        PendingCard {
            bot: bot.to_string(),
            kind: CardKind::Maintenance {
                verb: verb.word().to_string(),
            },
        },
    );
    let title = match verb {
        maintenance::Verb::Restart => "🔄 Restart the gateway?",
        maintenance::Verb::Upgrade => "⬆️ Upgrade this install?",
    };
    LaneAnswer::Card {
        text: card_body(
            title,
            &[
                cost,
                maintenance::meaning(Front::Telegram, verb).to_string(),
            ],
        ),
        markup: maintenance_keyboard(&token, verb),
        slot: Some(CardSlot {
            key: (bot.to_string(), chat.to_string()),
            token,
        }),
    }
}

/// Two answers, side by side, and the first one names the verb.
fn maintenance_keyboard(token: &str, verb: eclipse_core::maintenance::Verb) -> serde_json::Value {
    let yes = match verb {
        eclipse_core::maintenance::Verb::Restart => "✅ Restart the gateway".to_string(),
        eclipse_core::maintenance::Verb::Upgrade => "✅ Upgrade now".to_string(),
    };
    keyboard_rows(&[vec![
        (yes, format!("{token}:0")),
        ("⛔ Cancel".to_string(), format!("{token}:1")),
    ]])
}

/// A card's body: the header line, a blank line, then one fact per line (`#1463`, `#1476`). No
/// prose — a read-out that explains itself is a read-out nobody reads twice — and the blank line is
/// what makes the glyph'd header read as the card's own line rather than the first fact.
fn card_body(title: &str, facts: &[String]) -> String {
    let mut out = title.to_string();
    if !facts.is_empty() {
        out.push_str("\n\n");
        out.push_str(&facts.join("\n"));
    }
    out
}

/// The `/model` card (`#1095`).
///
/// A model name is validated against the endpoint that will serve it, so where to look comes
/// before what to look at (`#641`) — but only when there is more than one *endpoint* to choose
/// between, because with one a provider step is a click that decides nothing. Lanes that share
/// an endpoint are one row under it (`#718`, `#959`), so two routes on one endpoint are still one
/// row: the step is about which endpoint will answer.
///
/// The agent is the *bot's*, not the dashboard's: `/model` in a chat must change the model the
/// chat answers on.
/// `chat` is the conversation the card belongs to: a picker takes the place of the one before
/// it, and a place is a conversation (`#1095`).
async fn model_card(state: &Shared, bot_name: &str, chat: i64) -> LaneAnswer {
    let bots = state.bots();
    let agent = match bots.agent(bot_name) {
        Some(Ok(agent)) => agent,
        Some(Err(why)) => {
            return LaneAnswer::Text(format!("bot `{bot_name}` cannot run: {why}"));
        }
        None => return LaneAnswer::Text(format!("bot `{bot_name}` is not declared")),
    };
    // `#2426`: a `/model` pick belongs to the conversation, so the card reads that session's pin
    // first — `model: X (this session)` — and says so plainly rather than presenting the lane
    // default as if it were the pick in force. A chat with no row yet answers on the lane default.
    let pinned = lane_row(state, bot_name, chat)
        .and_then(|row| agent.session_pin(&row.id))
        .map(|pin| (row_model(agent, &pin), pin));
    // `#2473`: the markers are drawn from the same resolution as the header. A `· current` on the
    // lane default while `model: X (this session)` sits above it is the card calling two things
    // current at once — and a `Back` that lost the scope line was the same disagreement.
    let pin_route = pinned.as_ref().and_then(|(_, pin)| pin.route.clone());
    let pin_model = pinned.as_ref().and_then(|(model, _)| model.clone());
    let current = match &pinned {
        Some((Some(model), _)) => model.clone(),
        Some((None, _)) => agent.model().unwrap_or_else(|| "(none)".to_string()),
        None => agent.model().unwrap_or_else(|| "(none)".to_string()),
    };
    let scope = match &pinned {
        Some((_, pin)) => format!(
            "model: {current} (this session — {}; a new session starts on the configured default)",
            pin.route
                .as_deref()
                .map(|r| format!("route `{r}`"))
                .unwrap_or_else(|| "lane route".to_string())
        ),
        None => format!("model: {current} (lane default — no pin on this session yet)"),
    };
    // One row per endpoint, with the lanes that share it named in the row (`#718`, `#959`) —
    // `aux` and `pc1` sit on the endpoint `default` already serves, so they are a detail of
    // that row, not two more providers with the same model list under each.
    let providers = eclipse_web::verb::providers_on(agent);
    let Some(token) = card_token() else {
        return LaneAnswer::Text("could not draw a picker: no token".to_string());
    };
    if providers.len() > 1 {
        let rows = route_rows(agent).await;
        remember(
            &token,
            PendingCard {
                bot: bot_name.to_string(),
                kind: CardKind::Routes {
                    rows: rows.clone(),
                    pin_route: pin_route.clone(),
                    pin_model: pin_model.clone(),
                },
            },
        );
        let (text, markup) = routes_card(
            &rows,
            &token,
            Some(&current),
            provider_in_force(agent, pin_route.as_deref()).as_deref(),
        );
        return LaneAnswer::Card {
            text: with_scope(text, &scope),
            markup,
            slot: Some(CardSlot {
                key: (bot_name.to_string(), chat.to_string()),
                token: token.clone(),
            }),
        };
    }
    // One endpoint is nothing to choose between: the route in force is the one that answers, so
    // the pick does not pin one (`#718`). A pinned id that the agent does not know — a bare
    // provider built without a chain — would also be a route it cannot list models for.
    let route: Option<String> = None;
    let label = route.as_deref().unwrap_or("default");
    match eclipse_web::verb::models_on(agent, route.as_deref()).await {
        Ok(models) if models.is_empty() => LaneAnswer::Text(format!(
            "the endpoint on `{label}` lists no models — /model <name> still sets one"
        )),
        Ok(models) => {
            remember(
                &token,
                PendingCard {
                    bot: bot_name.to_string(),
                    kind: CardKind::Models {
                        route: route.clone(),
                        options: models.clone(),
                        back: false,
                        // One endpoint: there is no provider step above this card to return to.
                        routes: Vec::new(),
                        pin_route: pin_route.clone(),
                        pin_model: pin_model.clone(),
                    },
                },
            );
            LaneAnswer::Card {
                text: format!("{scope}\npick the model for `{label}`:"),
                // One endpoint, and it is the one in force: the model this agent answers with is
                // the model this card would keep, so the marker is honest here (`#2246`).
                markup: picker_keyboard(
                    &buttons_for(
                        &models,
                        &token,
                        model_in_force(agent, None, pin_route.as_deref(), pin_model.as_deref())
                            .as_deref(),
                    ),
                    &token,
                ),
                slot: Some(CardSlot {
                    key: (bot_name.to_string(), chat.to_string()),
                    token,
                }),
            }
        }
        Err(why) => LaneAnswer::Text(format!(
            "the endpoint on `{label}` would not list its models: {why}"
        )),
    }
}

/// What a new conversation answers on (`#1463`): the header, then one fact per line. A message,
/// not a card (`#1480`): a read-out has nothing to press, so it mints no token, holds no slot, and
/// wears no `✖ Close` — that button's only job was deleting a message Telegram deletes on a long
/// press anyway.
///
/// `session` is the id in force — `None` right after `/new`, because the message after it is what
/// starts one — and `filed` is the conversation `/new` put away, named so `/resume` can reach it.
async fn session_readout(
    state: &Shared,
    bot_name: &str,
    session: Option<&str>,
    filed: Option<&str>,
) -> Result<String, String> {
    let bots = state.bots();
    let agent = match bots.agent(bot_name) {
        Some(Ok(agent)) => agent,
        Some(Err(why)) => return Err(format!("bot `{bot_name}` cannot run: {why}")),
        None => return Err(format!("bot `{bot_name}` is not declared")),
    };
    // The title when the store has one; otherwise the two facts that make this read-out worth
    // drawing — that it is a new conversation, and which bot is answering it. The header carries
    // the type glyph the lane gives every message of a kind (`🔐` asks, `❓` questions, `⌛`
    // expires), so a glance says which conversation this is.
    let title = format!(
        "🆕 {}",
        session
            .and_then(|id| state.store.title(id).ok().flatten())
            .unwrap_or_else(|| format!("new session · {bot_name}"))
    );
    let mut facts = eclipse_web::verb::session_facts(state, agent.as_ref(), session);
    if let Some(id) = filed {
        // First, because it is the one line about the conversation that just ended and nobody
        // else in the lane can say it.
        facts.insert(0, format!("filed: {id} — /resume reaches it"));
    }
    Ok(card_body(&title, &facts))
}

/// What a press needs to answer in the chat it came from (`#1095`): closing a card deletes it,
/// and only the bot's own client and token can do that.
#[derive(Clone)]
struct Transport {
    client: reqwest::Client,
    api_base: String,
    token: String,
    timeout: Duration,
    /// The message the press came from, so work deferred to `Pressed::after` can put its own outcome
    /// on the card it belongs to (`#1770`). `None` when the update carried no message to rewrite.
    message_id: Option<i64>,
}

/// What one press did: the sentence the client shows, and the card it rewrote.
struct Pressed {
    toast: String,
    redraw: Option<(String, serde_json::Value)>,
    /// Work that must happen only once the answer has been delivered (`#1612`, `#1613`): a restart
    /// queued *before* the redraw is a restart that can kill the process before the chat hears
    /// why, which is the whole defect these verbs exist to fix.
    after: Option<After>,
}

/// The work a press owes after its answer, as a future so it can await a blocking spawn.
type After =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

fn stale_press() -> Pressed {
    Pressed {
        toast: "⌛ this card is no longer live — /model draws a fresh one".to_string(),
        redraw: None,
        after: None,
    }
}

/// What a `✖ Close` says when there is nothing left to delete (`#1127`): the card is gone, or the
/// message is. A second press on that button is the person doing what it offered, twice.
fn closed_press() -> Pressed {
    Pressed {
        toast: "closed".to_string(),
        redraw: None,
        after: None,
    }
}

/// Point the conversation's slot at the card that was just drawn in it (`#1127`).
///
/// A `Back` and a provider press both redraw the same message under a fresh token. The slot is
/// what `✖ Close` deletes by, so it has to name the card that is *live*, not the one that was
/// pressed.
///
/// `#2137`: and only while it still names the card that was pressed (`from`). A press that awaits
/// a provider runs while `/model`, `/new` or `/restart` in the same chat can draw a newer card and
/// take the slot; that card's token is the live one, and the older press must not put its own
/// back — `forget_card` guards the same way from the other direction (`#1523`).
fn retoken(bot: &str, chat: i64, api_base: &str, from: &str, token: &str) {
    let mut slots = card_slots().lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot) = slots.get_mut(&slot_key(bot, chat, api_base)) else {
        return;
    };
    if slot.token == from {
        slot.token = token.to_string();
    }
}

/// Whether the conversation's slot still names the card a press is answering (`#2137`).
///
/// A picker card is written into the slot only once its message reaches the chat, so a live
/// picker always has one; a press whose token the slot has moved past is a press on a card the
/// chat has stopped looking at.
fn slot_still_names(bot: &str, chat: i64, api_base: &str, token: &str) -> bool {
    card_slots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&slot_key(bot, chat, api_base))
        .is_some_and(|slot| slot.token == token)
}

/// A card that has been answered is no longer a picker: the message stays, the slot goes
/// (`#1127`), so the next `/model` draws a fresh card instead of editing a dead one.
///
/// `#1523`: only when the slot still names *this* card. The slot is per conversation while `CARDS`
/// is per token, so a press on an older card (or on a gate card, which never takes a slot) must not
/// take the live picker's slot with it — that is the same dead slot from the other direction.
fn forget_card(bot: &str, chat: i64, api_base: &str, token: &str) {
    let mut slots = card_slots().lock().unwrap_or_else(|e| e.into_inner());
    let key = slot_key(bot, chat, api_base);
    if slots.get(&key).is_some_and(|slot| slot.token == token) {
        slots.remove(&key);
    }
}

/// A press whose card becomes a plain message (`#1523`): the outcome, the text, and no slot.
///
/// Every arm that answers without a keyboard is a card nobody can press again — a route that
/// listed no models, a bot that cannot run, an archive the store refused. Leaving the slot behind
/// meant the *next* `/model` or `/new` in that chat rewrote the dead message in place and the
/// person never saw a fresh card.
fn settled(
    bot: &str,
    chat: i64,
    api_base: &str,
    token: &str,
    toast: String,
    text: String,
) -> Pressed {
    forget_card(bot, chat, api_base, token);
    Pressed {
        toast,
        redraw: Some((text, no_keyboard())),
        after: None,
    }
}

/// A press on a maintenance card (`#1612`, `#1613`).
///
/// The press is the consent, and the answer is delivered **before** anything is queued: the unit
/// replaces the process that would send it, so a queue inside this function is a queue that can
/// lose its own answer. That is what `Pressed::after` exists for.
async fn press_maintenance(
    state: &Shared,
    bot: String,
    chat: i64,
    api_base: &str,
    token: String,
    choice: &str,
    verb: &str,
) -> Pressed {
    use eclipse_core::maintenance;
    let Some(verb) = maintenance::Verb::from_word(verb) else {
        return stale_press();
    };
    if choice == "1" {
        return settled(
            &bot,
            chat,
            api_base,
            &token,
            "cancelled".to_string(),
            "cancelled — nothing was queued, and the gateway is unchanged".to_string(),
        );
    }
    if choice != "0" {
        return stale_press();
    }
    let headline = match verb {
        maintenance::Verb::Restart => "restarting the gateway serving this chat",
        maintenance::Verb::Upgrade => "upgrading now",
    };
    let said = format!(
        "{headline}\n{}",
        maintenance::meaning(Front::Telegram, verb)
    );
    let after_bot = bot.clone();
    let after_verb = verb;
    // `#2409`: the version serving now and the live-turn count travel to the marker, so the back
    // line can say what the restart replaced and what it dropped.
    let turns = eclipse_core::session::held_locks(state.store.dir()).len();
    let from = env!("CARGO_PKG_VERSION").to_string();
    let after: After = Box::new(move || {
        Box::pin(async move {
            let queued = tokio::task::spawn_blocking(move || {
                let Some(dir) = eclipse_core::config::state_dir(&eclipse_core::config::process_env)
                else {
                    return Err("this box has no state directory".to_string());
                };
                let bin = eclipse_core::maintenance::binary(&eclipse_core::config::process_env);
                let who =
                    maintenance::Who::in_chat(Front::Telegram, after_bot.clone(), chat.to_string())
                        .facts(from, turns);
                eclipse_core::maintenance::queue(&dir, &bin, after_verb, &who)
                    .map_err(|e| format!("{e}"))
            })
            .await;
            // `#1666`: `if let Ok(Err(why))` also swallowed a queue task that never answered — a
            // `spawn_blocking` that panicked reported nothing at all.
            match queued {
                Ok(Ok(_)) => {}
                Ok(Err(why)) => {
                    // Nothing was queued, so nothing will restart and no "back" line is owed: the
                    // chat's next message answers normally. The card is already redrawn, so a
                    // second edit would be a correction nobody reads — the journal is where this
                    // goes.
                    eprintln!(
                        "[telegram] maintenance: the {} was not queued: {why}",
                        after_verb.word()
                    );
                }
                Err(err) => {
                    eprintln!(
                        "[telegram] maintenance: the {} queue task ended without an answer: {err}",
                        after_verb.word()
                    );
                }
            }
        })
    });
    // `#1666`: the card has been answered, so the conversation's slot must stop naming it. Left
    // in place, the next `/model` or `/new` in this chat redraws *this* message instead of drawing
    // its own — a card about a restart that already happened.
    forget_card(&bot, chat, api_base, &token);
    Pressed {
        toast: "queued".to_string(),
        redraw: Some((said, no_keyboard())),
        after: Some(after),
    }
}

/// One press on one card (`#1095`): a route chosen, a model chosen, back, or nothing.
///
/// `chat` and `api_base` are the conversation the pressed message is in, because the *slot* is
/// rewritten here as well as the message (`#1127`).
async fn press(
    state: Shared,
    transport: Option<Transport>,
    chat: i64,
    api_base: &str,
    data: &str,
) -> Pressed {
    let Some((token, choice)) = data.split_once(':') else {
        return stale_press();
    };
    let card = cards()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(token);
    let Some(card) = card else {
        // `✖ Close` on a card that is already gone is not a lost card — it is the second press
        // on a button that did what it offered (`#1127`).
        return match choice {
            "x" => closed_press(),
            _ => stale_press(),
        };
    };
    // `#2431`: a Continue card needs no agent looked up either — its template already carries the
    // conversation, the timings and the queue, so the press is a send and nothing else. Answered
    // here, before the agent lookup, so a budget-exhausted turn in a chat whose bot has just been
    // reconfigured still has its button.
    if let CardKind::Continue { ref template } = card.kind {
        let Some(0) = choice.parse::<usize>().ok() else {
            return stale_press();
        };
        // `#2374`, `#2388`: the template is the turn that ended, so `continued` builds the next one
        // in the same conversation, under *its* message — with the budget fresh, because a budget
        // is per run (`RunOptions::budget`). `#2474`: it must not go through `follow_up`, which
        // would remove whatever `SteerOrigin` this `(bot, chat)` has recorded now — a live steer
        // of a *later* turn in the same conversation.
        let next = template.continued(eclipse_core::BUDGET_CONTINUE_PROMPT.to_string());
        if !template.queue.send(next) {
            return stale_press();
        }
        return Pressed {
            toast: "continuing".to_string(),
            redraw: Some((
                "▶ continuing — the next answer lands here".to_string(),
                no_keyboard(),
            )),
            after: None,
        };
    }
    // `#1612`, `#1613`: a maintenance card needs no model — a gateway whose provider is unreachable
    // still has to be restartable — so it is answered before the agent is looked for.
    if let CardKind::Maintenance { ref verb } = card.kind {
        return press_maintenance(
            &state,
            card.bot.clone(),
            chat,
            api_base,
            token.to_string(),
            choice,
            verb,
        )
        .await;
    }
    let bots = state.bots();
    // Cloned, not borrowed: the work a press defers runs after the card is edited, which is after
    // this function has returned (`#1770`).
    let agent = match bots.agent(&card.bot) {
        Some(Ok(agent)) => std::sync::Arc::clone(agent),
        Some(Err(why)) => {
            // `#1205`: the card is live, so it is redrawn without buttons rather than left as a
            // picker that cannot act.
            let said = format!("bot `{}` cannot run: {why}", card.bot);
            return settled(&card.bot, chat, api_base, token, said.clone(), said);
        }
        None => return stale_press(),
    };
    // `✖ Close` (`#1095`): the card goes away, and so does the right to press it. A prompt you
    // have finished with should not sit in the chat with live buttons under it.
    //
    // The slot is keyed by the *conversation*, so this deletes the card the person pressed
    // (`#1127`). It used to search the map for a matching token, which after a `Back` found
    // nothing — the redraw had minted a token the slot never learned — so the live card stayed on
    // screen and the toast claimed it was closed.
    if choice == "x" {
        // `#3169`: only remove and delete the conversation's slot when this press's token is still
        // the live slot holder, matching `retoken` and `forget_card`.
        let slot = {
            let mut slots = card_slots().lock().unwrap_or_else(|e| e.into_inner());
            let key = slot_key(&card.bot, chat, api_base);
            if slots.get(&key).is_some_and(|s| s.token == token) {
                slots.remove(&key)
            } else {
                None
            }
        };
        // `#2198`: `deleteMessage` is network I/O, and the press has to be acknowledged before the
        // work it starts (`#1143`) — so the delete is deferred the way a restart is (`#1612`). The
        // token is already out of `CARDS`: the right to press the card must not wait for the
        // network either.
        let after: Option<After> = match (slot, transport) {
            (Some(slot), Some(transport)) => Some(Box::new(move || {
                Box::pin(async move {
                    let deleted = delete_message(
                        &transport.client,
                        &transport.api_base,
                        &transport.token,
                        chat,
                        slot.message_id,
                        transport.timeout,
                    )
                    .await
                    .is_ok();
                    if deleted {
                        return;
                    }
                    // Older than 48 hours, or not this bot's message: the card stays, so it is
                    // rewritten into the sentence and loses its buttons (`#1205`) — a live button
                    // under a dead token is the lie, and the toast alone never arrived because the
                    // callback had already been answered once.
                    let said = "closed — the message itself stays";
                    let _ = edit_message_text(
                        &transport.client,
                        &transport.api_base,
                        &transport.token,
                        chat,
                        slot.message_id,
                        Reply::redraw(said, &no_keyboard()),
                        transport.timeout,
                    )
                    .await;
                })
            })),
            _ => None,
        };
        let mut pressed = closed_press();
        pressed.after = after;
        return pressed;
    }
    let picked = |len: usize| -> Option<usize> {
        let i: usize = choice.parse().ok()?;
        (i < len).then_some(i)
    };
    match card.kind {
        // Answered above, before the agent was looked for: a maintenance card needs no model. The
        // arm exists so a new variant cannot be added without deciding what a press does.
        CardKind::Maintenance { .. } => stale_press(),
        // The same, for `#2431`: a Continue card's press was handled above, with no agent needed.
        CardKind::Continue { .. } => stale_press(),
        CardKind::Gate { done, reply } => {
            let Some(i) = picked(done.len()) else {
                return stale_press();
            };
            // `#1770`: the press *is* the answer to the run, and the run used to be answered before
            // the card said so — a message Telegram refused to edit left the tool running while the
            // chat still showed the buttons that asked. `deliver_press` runs this only once the card
            // took the answer.
            //
            // `#2814`: so a card that refuses the edit does *not* leave the run to its deadline —
            // the press has already taken the entry out of `CARDS`, and the sender dropping with
            // `after` wakes `Lane::gate` at once with the fail-closed denial. That is the answer we
            // want; what was wrong is what the chat was told, because `settled` stayed false and the
            // drop guard painted `expired` — "nobody answered" — over a press that had been made.
            // `gate` now rewrites the expiry sentence for this case.
            //
            // `#2139`: the answer can also fail. `send` is refused exactly when the run stopped
            // waiting, and the deadline can land between the card edit and this line — so the
            // card that says `✅ allowed` is corrected, rather than left over a call the run
            // refused.
            let spot = transport.as_ref().and_then(|t| t.message_id);
            let after: After = Box::new(move || {
                Box::pin(async move {
                    let Some(reply) = reply else {
                        return;
                    };
                    if reply.send(i).is_ok() {
                        return;
                    }
                    let said = "⌛ the run stopped waiting — nothing was allowed";
                    match (transport, spot) {
                        (Some(t), Some(id)) => {
                            let _ = edit_message_text(
                                &t.client,
                                &t.api_base,
                                &t.token,
                                chat,
                                id,
                                Reply::redraw(said, &no_keyboard()),
                                t.timeout,
                            )
                            .await;
                        }
                        _ => eprintln!(
                            "[telegram] lane: a press arrived after the run stopped waiting for it"
                        ),
                    }
                })
            });
            // A gate card never takes a slot (the run that drew it is the one waiting), so this
            // only keeps a *press on it* from being the exception to the rule above (`#1523`).
            forget_card(&card.bot, chat, api_base, token);
            Pressed {
                toast: String::new(),
                redraw: Some((done[i].clone(), no_keyboard())),
                after: Some(after),
            }
        }
        CardKind::Routes {
            rows,
            pin_route,
            pin_model,
        } => {
            let Some(i) = picked(rows.len()) else {
                return stale_press();
            };
            let route = rows[i].id.clone();
            // The card this press was on, before the redraw mints its own token (`#2137`).
            let was = token.to_string();
            let list = eclipse_web::verb::models_on(&agent, Some(&route)).await;
            // `#2137`, `#2199`: `models_on` can spend seconds on an endpoint, and `/model`,
            // `/new` or `/restart` in the same chat can draw a newer card while it runs. When the
            // list arrives, this press is answering a card the conversation has left — redrawing
            // it would overwrite the newer one and take its slot. Every way the call can come
            // back is that same press, so the check is here, before the list is matched — `settled`
            // included, which leaves a slot it does not name alone but still rewrites the message.
            if !slot_still_names(&card.bot, chat, api_base, &was) {
                return stale_press();
            }
            match list {
                Ok(models) if models.is_empty() => settled(
                    &card.bot,
                    chat,
                    api_base,
                    token,
                    format!("route `{route}` lists no models"),
                    format!("route `{route}` lists no models — /model <name> still sets one"),
                ),
                Ok(models) => {
                    // `#1671`: `press` has already taken this card's token out of `CARDS`, so a
                    // mint that fails leaves the message on screen with buttons that reach
                    // nothing, and the conversation's slot naming the token nobody can press. A
                    // card that cannot be redrawn is closed, not left standing.
                    let Some(token) = card_token() else {
                        let said =
                            "⌛ this card is no longer live — /model draws a fresh one".to_string();
                        return settled(&card.bot, chat, api_base, token, said.clone(), said);
                    };
                    let back = rows.len() > 1;
                    // `#2246`: the marker is on the model this agent would keep — but only when
                    // the route being listed *is* the route in force. A model name is meaningful on
                    // its route alone: marked on a card that would pin another endpoint, it would
                    // claim a model that press would not pick.
                    // `#2473`: the same resolution the first card used — the chat's pin, not the
                    // lane's default — so a model step opened from a pinned chat marks the model
                    // the header names.
                    let current = model_in_force(
                        &agent,
                        Some(route.as_str()),
                        pin_route.as_deref(),
                        pin_model.as_deref(),
                    );
                    // The model list closes as well as climbs (`#1124`); `Back` is not a way out
                    // of the picker, only of that step of it. Both sit on the last row (`#1128`):
                    // they leave the step, so they are buttons, not two more models.
                    let markup = model_keyboard(
                        &buttons_for(&models, &token, current.as_deref()),
                        &token,
                        back,
                    );
                    // `#2029`: the redrawn card is registered only once the message took it. A
                    // token put in `CARDS` (and in the conversation's slot) before the edit is a
                    // token whose buttons are on no screen — the old, dead ones are still up — and
                    // it lives in the registry for the rest of the process.
                    let after: After = Box::new({
                        let bot = card.bot.clone();
                        let base = api_base.to_string();
                        let token = token.clone();
                        let route_name = route.clone();
                        // `#2473`: the redrawn model step keeps the chat's pin, so its `Back` comes
                        // back to the card the header described rather than the lane's default.
                        let pin_route = pin_route.clone();
                        let pin_model = pin_model.clone();
                        move || {
                            Box::pin(async move {
                                remember(
                                    &token,
                                    PendingCard {
                                        bot: bot.clone(),
                                        kind: CardKind::Models {
                                            route: Some(route_name),
                                            options: models,
                                            back,
                                            routes: rows.clone(),
                                            pin_route,
                                            pin_model,
                                        },
                                    },
                                );
                                // The redrawn card answers to a new token, and the slot has to
                                // follow it — otherwise the next `✖ Close` deletes nothing
                                // (`#1127`), and only if the slot is still on this press's card
                                // (`#2137`).
                                retoken(&bot, chat, &base, &was, &token);
                            })
                        }
                    });
                    Pressed {
                        toast: String::new(),
                        redraw: Some((format!("route: `{route}`\npick the model:"), markup)),
                        after: Some(after),
                    }
                }
                Err(why) => settled(
                    &card.bot,
                    chat,
                    api_base,
                    token,
                    "the endpoint would not list its models".to_string(),
                    format!("the endpoint would not list its models on `{route}`: {why}"),
                ),
            }
        }
        CardKind::Models {
            route,
            options,
            back,
            routes,
            pin_route,
            pin_model,
        } => {
            if choice == "b" && back {
                // The card this press was on, before the redraw mints its own token (`#2137`).
                let was = token.to_string();
                // `#1671`: the same dead token as the provider step above — the card on screen
                // loses its buttons here for the same reason.
                let Some(token) = card_token() else {
                    let said =
                        "⌛ this card is no longer live — /model draws a fresh one".to_string();
                    return settled(&card.bot, chat, api_base, token, said.clone(), said);
                };
                // The rows the first card was drawn from, not a second look at the endpoints —
                // and the same renderer, so the card comes back whole: counts, model line, and
                // the `✖ Close` the first one had (`#1123`).
                // `#2473`: the scope line and the markers are the chat's pin, the same resolution
                // the first card used. A `Back` that read `agent.model()` put `model: <lane
                // default>` back over a session that answers on something else — a header that
                // contradicted the card it was drawn from.
                let current = pin_model
                    .clone()
                    .or_else(|| agent.model())
                    .unwrap_or_else(|| "(none)".to_string());
                let scope = match &pin_route {
                    None if pin_model.is_none() => {
                        format!("model: {current} (lane default — no pin on this session yet)")
                    }
                    route => format!(
                        "model: {current} (this session — {}; a new session starts on the configured default)",
                        route
                            .as_deref()
                            .map(|r| format!("route `{r}`"))
                            .unwrap_or_else(|| "lane route".to_string())
                    ),
                };
                let (text, markup) = routes_card(
                    &routes,
                    &token,
                    Some(&current),
                    provider_in_force(&agent, pin_route.as_deref()).as_deref(),
                );
                let text = with_scope(text, &scope);
                let routes_back = routes.clone();
                let pin_route_back = pin_route.clone();
                let pin_model_back = pin_model.clone();
                // `#2029`: registered only once the message took the redraw. A `Back` whose edit
                // failed used to leave the freshly minted token in `CARDS` and in the slot while
                // the old, dead buttons stayed on screen — a live card nobody can reach.
                let after: After = Box::new({
                    let bot = card.bot.clone();
                    let base = api_base.to_string();
                    let token = token.clone();
                    move || {
                        Box::pin(async move {
                            remember(
                                &token,
                                PendingCard {
                                    bot: bot.clone(),
                                    kind: CardKind::Routes {
                                        rows: routes_back,
                                        pin_route: pin_route_back,
                                        pin_model: pin_model_back,
                                    },
                                },
                            );
                            retoken(&bot, chat, &base, &was, &token);
                        })
                    }
                });
                return Pressed {
                    toast: String::new(),
                    redraw: Some((text, markup)),
                    after: Some(after),
                };
            }
            let Some(i) = picked(options.len()) else {
                return stale_press();
            };
            let model = options[i].clone();
            // The card has been answered: the message becomes the answer and stops being a
            // picker (`#1127`).
            forget_card(&card.bot, chat, api_base, token);
            // `#1770`: the switch is the work, and it used to happen here — before `deliver_press`
            // tried to edit the card. A message Telegram refused to edit then left the model
            // changed under a picker that still offered the old one. The card draws the sentence the
            // switch produces, and the switch itself waits for the card to take it; a switch that
            // fails corrects the card it sits on.
            // `#2426`: the pick belongs to the conversation the chat is on, so the session's row is
            // what it writes. `#2425`: the journal line comes from `pick_model`'s one path.
            //
            // A chat with no row yet mints the one its next turn will use (`lane_session`), so a
            // pick from the card is a pin too and not the lane default every other chat shares.
            let pin_to = match lane_row(&state, &card.bot, chat).map(|row| row.id) {
                Some(id) => Some(id),
                None => state.store.lane_session(&card.bot, chat).ok(),
            };
            let said = match pin_to {
                Some(_) => eclipse_web::verb::model_sentence_for_session(&model),
                None => eclipse_web::verb::model_sentence(&model),
            };
            let spot = transport.as_ref().and_then(|t| t.message_id);
            let after: After = Box::new(move || {
                Box::pin(async move {
                    if let Err(why) = eclipse_web::verb::pick_model(
                        &agent,
                        &model,
                        route.as_deref(),
                        pin_to.as_deref(),
                        "telegram",
                    )
                    .await
                    {
                        let said = format!("could not switch: {why}");
                        match (transport, spot) {
                            (Some(t), Some(id)) => {
                                let _ = edit_message_text(
                                    &t.client,
                                    &t.api_base,
                                    &t.token,
                                    chat,
                                    id,
                                    Reply::redraw(&said, &no_keyboard()),
                                    t.timeout,
                                )
                                .await;
                            }
                            _ => eprintln!("[telegram] lane: {said}"),
                        }
                    }
                })
            });
            Pressed {
                toast: "model switched".to_string(),
                redraw: Some((said, no_keyboard())),
                after: Some(after),
            }
        }
        CardKind::NewSession { archive } => match picked(2) {
            // The press *is* the confirmation (`#1462`): this is the only place the grants go and
            // the row gets filed, which is what makes a slip recoverable.
            Some(0) => {
                // `#1503`: the card names the row it was drawn for, and the chat can have moved
                // since — a `/resume` neither invalidates a `NewSession` card nor takes its slot.
                // Filing the row named on a card nobody is looking at any more, with the grants of
                // the row they *are* on, is three wrong outcomes out of one stale press.
                if !still_on(&state, &card.bot, chat, &archive) {
                    let said = format!(
                        "⌛ this card was drawn for `{archive}` and this chat is no longer on it — \
                         nothing was filed. `/new` draws a fresh card."
                    );
                    return settled(&card.bot, chat, api_base, token, said.clone(), said);
                }
                // The message the question left becomes the read-out (`#1463`), and it becomes a
                // message again: a read-out has nothing to press, so it carries no card and no
                // keyboard (`#1480`). The slot goes with the card — nothing here can be answered,
                // and a live `✖ Close` was a button whose only job was deleting the message.
                forget_card(&card.bot, chat, api_base, token);
                let (toast, text) =
                    match session_readout(&state, &card.bot, None, Some(&archive)).await {
                        Ok(text) => ("new session".to_string(), text),
                        Err(why) => (why.clone(), why),
                    };
                // `#1770`, `#1504`: filing the row is the work, and it used to run before the card
                // took the answer — a message Telegram refused to edit left the session filed and
                // the chat still asking whether to file it. The grants go only once the row really
                // was filed; a store error corrects the read-out on the card it sits on, because the
                // card has already said the row is filed and that is the sentence that has to be
                // true.
                let st = state.clone();
                let bot = card.bot.clone();
                let filed = archive.clone();
                let spot = transport.as_ref().and_then(|t| t.message_id);
                let after: After = Box::new(move || {
                    Box::pin(async move {
                        match st.store.set_archived(&filed, true) {
                            Ok(()) => {
                                forget_grants(&bot, chat);
                                // `#1494`: the row that was filed is the row this chat was pointed
                                // at, so the pointer goes with it — a pointer at a filed
                                // conversation is not followed, and leaving it behind would say
                                // "this chat is on X" about a transcript it left.
                                if st.store.lane_pointer(&bot, chat).ok().flatten().as_deref()
                                    == Some(filed.as_str())
                                {
                                    let _ = st.store.drop_lane_pointer(&bot, chat);
                                }
                            }
                            Err(why) => {
                                let said = format!("could not start a new session: {why}");
                                match (transport, spot) {
                                    (Some(t), Some(id)) => {
                                        let _ = edit_message_text(
                                            &t.client,
                                            &t.api_base,
                                            &t.token,
                                            chat,
                                            id,
                                            Reply::redraw(&said, &no_keyboard()),
                                            t.timeout,
                                        )
                                        .await;
                                    }
                                    _ => eprintln!("[telegram] lane: {said}"),
                                }
                            }
                        }
                    })
                });
                Pressed {
                    toast,
                    redraw: Some((text, no_keyboard())),
                    after: Some(after),
                }
            }
            Some(1) => {
                // Saying so is the whole of the cancel: the store row is still open and the grants
                // are still there, because nothing in this arm touched either.
                forget_card(&card.bot, chat, api_base, token);
                Pressed {
                    toast: "the session is untouched".to_string(),
                    redraw: Some((
                        format!(
                            "⛔ cancelled — the session is untouched: `{archive}` is still open, \
                             and its grants too"
                        ),
                        no_keyboard(),
                    )),
                    after: None,
                }
            }
            _ => stale_press(),
        },
    }
}

/// Answer one press (`#1095`, `#1143`): acknowledge the client, then do the work.
///
/// `answerCallbackQuery` is what stops the client's spinner, and its window is measured in
/// seconds — while `press` can spend seconds of its own on the network (a model list, a delete).
/// So the acknowledgement goes first and empty, and the outcome travels in the card the press
/// rewrites; a press with nothing to rewrite (a stale card, a closed one) says its piece in a
/// second answer, which is the only channel left to it.
///
/// `#2198`: both network calls are out of the path to that first answer. A provider press cannot
/// draw its card before `models_on` returns, so it is acknowledged here, before the list is asked
/// for; a `✖ Close` deletes the message only once the answer is on its way (`Pressed::after`).
async fn serve_press(
    state: Shared,
    client: reqwest::Client,
    api_base: String,
    token: String,
    timeout: Duration,
    label: String,
    query: CallbackQuery,
) {
    let Some(data) = query.data.as_deref() else {
        let _ = answer_callback_query(
            &client,
            &api_base,
            &token,
            &query.id,
            Some("this card is no longer live"),
            timeout,
        )
        .await;
        return;
    };
    let transport = Transport {
        client: client.clone(),
        api_base: api_base.clone(),
        token: token.clone(),
        timeout,
        message_id: query.message.as_ref().map(|message| message.message_id),
    };
    // `#1127`: a slot is a conversation, so a press has to name the one its message is in — a
    // press never carries a chat of its own.
    let chat = query
        .message
        .as_ref()
        .map(|message| message.chat.id)
        .unwrap_or_default();
    // A press that names no live card does no work at all — `press` only has a sentence to hand
    // back — so its sentence is the answer, and there is still exactly one.
    //
    // `#2198`: which card it names also says whether that answer can wait. `Some(true)` is a
    // provider press that will await `models_on` before it can draw anything — the one press whose
    // spinner would otherwise turn for the length of somebody else's endpoint.
    let live = data.split_once(':').and_then(|(token, choice)| {
        cards()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .map(|card| match &card.kind {
                CardKind::Routes { rows, .. } => {
                    choice.parse::<usize>().is_ok_and(|i| i < rows.len())
                }
                _ => false,
            })
    });
    let Some(provider) = live else {
        let pressed = press(state, Some(transport), chat, &api_base, data).await;
        if !pressed.toast.is_empty() {
            let toast = pressed.toast;
            let _ =
                answer_callback_query(&client, &api_base, &token, &query.id, Some(&toast), timeout)
                    .await;
        }
        return;
    };
    // `#2198`: empty, and before the list is asked for. A failed answer is not fatal — the press
    // still draws its card, and `deliver_press` gets a second try at the toast below.
    let answered = provider
        && answer_callback_query(&client, &api_base, &token, &query.id, None, timeout)
            .await
            .is_ok();
    let pressed = press(state, Some(transport), chat, &api_base, data).await;
    deliver_press(
        &PressTarget {
            client: &client,
            api_base: &api_base,
            token: &token,
            timeout,
        },
        &label,
        &query,
        pressed,
        !answered,
    )
    .await;
}

/// The endpoint and credentials a press is delivered to (`#2198`).
struct PressTarget<'a> {
    client: &'a reqwest::Client,
    api_base: &'a str,
    token: &'a str,
    timeout: Duration,
}

/// Answer one press in the chat it came from (`#1095`, `#1143`, `#1666`): acknowledge the client,
/// rewrite the card, and only then run the work the press deferred.
///
/// The order is the point of all three. The acknowledgement stops the spinner, the rewrite is the
/// sentence that says what the press did, and the work — a restart, an upgrade — replaces the
/// process that would send it. Split out of `serve_press` so that ordering is one function with one
/// test, and so the deferred work can be watched without a real queue behind it.
///
/// `answer` is false when the press already acknowledged the client itself (`#2198`): exactly one
/// answer per `callback_query.id` (`#1205`), and there is nothing left to answer with.
///
/// `#1666`: the work is skipped when the card would not take the answer. A restart queued under a
/// card still showing `Restart the gateway?` is exactly the failure `#1612`'s ordering exists to
/// prevent — the message died with the old buttons on it.
async fn deliver_press(
    target: &PressTarget<'_>,
    label: &str,
    query: &CallbackQuery,
    pressed: Pressed,
    answer: bool,
) {
    let PressTarget {
        client,
        api_base,
        token,
        timeout,
    } = *target;
    // `#1205`: exactly one answer per `callback_query.id`, and the toast rides it. The lane used to
    // answer here and then answer *again* with the toast on every path that drew nothing;
    // Telegram refuses the second answer, so "closed — the message itself stays" never appeared.
    if answer {
        let toast = (!pressed.toast.is_empty()).then_some(pressed.toast.as_str());
        if let Err(err) =
            answer_callback_query(client, api_base, token, &query.id, toast, timeout).await
        {
            let clean = sanitize(&err, token);
            eprintln!("[telegram] lane ({label}): answerCallbackQuery failed: {clean}");
        }
    }
    // The card becomes the answer: what was chosen, or why nothing was.
    //
    // `#1666`: a press with nothing to redraw has already said its sentence — the answer above
    // carried it (`#1205`) — so only a failed edit leaves the chat untold.
    //
    // `#2198`: a press that answered its own client has no second channel, so a stale one (the
    // conversation has moved to a newer card) says nothing and rewrites nothing — the newer card
    // is what the chat is looking at, and it is the one that must keep its buttons.
    let mut on_screen = true;
    if let (Some((text, markup)), Some(card)) = (pressed.redraw, query.message.as_ref()) {
        if let Err(err) = edit_message_text(
            client,
            api_base,
            token,
            card.chat.id,
            card.message_id,
            Reply::redraw(&text, &markup),
            timeout,
        )
        .await
        {
            let clean = sanitize(&err, token);
            eprintln!("[telegram] lane ({label}): editMessageText failed: {clean}");
            on_screen = false;
        }
    }
    // `#1612`, `#1613`: and only now, with the answer on screen, the work that replaces this
    // process. A queue before the edit is a queue that can kill the message explaining the verb.
    //
    // `#1666`: which is why a failed edit stops it. The chat was not told, and the card it is
    // looking at still offers the button it pressed — restarting under that is the lie.
    let Some(after) = pressed.after else {
        return;
    };
    if on_screen {
        after().await;
    } else {
        eprintln!(
            "[telegram] lane ({label}): the card would not take the answer, so the work behind the \
             press was not queued"
        );
    }
}

/// The conversation this chat is on, as the store holds it right now — `None` when it has none
/// (`#1507`, `#1672`).
///
/// Read, never created. `lane_session` answers the same question by *minting* a row, so asking it
/// "is there anything to file?" answered "yes" on a chat that had never spoken — and `/new` asked
/// a person to confirm filing a row it had just created. The pointer rule is `lane_session`'s: a
/// pointer at a filed or deleted row is not followed.
///
/// Since `#1672` the answer hangs on the pointer alone. It used to fall back to
/// `bot_conversation(bot)`, the bot's newest row, which was right when a bot had one conversation
/// and is a guess at someone else's once several chats have their own: `/new` in a chat that never
/// spoke filed the row another chat was talking in, and the card it drew named a transcript this
/// chat had never seen.
fn lane_row(state: &Shared, bot: &str, chat: i64) -> Option<eclipse_core::session::SessionInfo> {
    let id = state.store.lane_pointer(bot, chat).ok().flatten()?;
    state
        .store
        .list_all_with_archived()
        .ok()?
        .into_iter()
        .find(|row| row.id == id && !row.archived)
}

/// Whether this chat is still on `id` — the row a card was drawn for (`#1503`).
fn still_on(state: &Shared, bot: &str, chat: i64, id: &str) -> bool {
    lane_row(state, bot, chat).is_some_and(|row| row.id == id)
}

/// The answer to a line that names a command, or `None` when the line is prose (`#1095`).
///
/// The table in `eclipse_core::commands` decides what exists and which fronts have it. This
/// lane serves exactly what the dashboard serves, because it answers with the dashboard's own
/// `verb::serve` — one implementation, so `/model` in a chat and `/model` in the browser cannot
/// drift. A chat has no composer to return to, so every outcome here is one message: the
/// answer, a refusal, or the sentence that says where a command lives.
async fn lane_command(
    state: Shared,
    bot_name: &str,
    chat: i64,
    prompt: &str,
) -> Option<LaneAnswer> {
    if !prompt.trim_start().starts_with('/') {
        return None;
    }
    let line = without_target(prompt);
    // The conversation is the row this chat is pointed at, or the bot's own when nothing is
    // (`#1494`), so a command acts on the transcript the person is actually reading — the rule
    // `/compress` follows in the dashboard (`#573`).
    //
    // `#1507`: read, never create. This was `lane_session`, which *mints* the bot's row on demand,
    // so every command in a fresh chat left an empty conversation behind and `/new` could never
    // tell "nothing to file" from "a row exists". Both lookups here are reads.
    // `#3171`: run synchronous SQLite lookups off the lane's `current_thread` poll runtime so
    // `/stop` never blocks polling for other bots/chats sharing the lane.
    let session = tokio::task::spawn_blocking({
        let state = state.clone();
        let bot = bot_name.to_string();
        move || lane_row(&state, &bot, chat).map(|row| row.id)
    })
    .await
    .ok()
    .flatten();
    match commands::parse(&line, Front::Telegram) {
        // `/model` is the lane's own (`#1095`): it draws a picker, and it acts on the *bot's*
        // agent. `verb::serve` would answer with the dashboard's read-out sentence and, worse,
        // move the dashboard's agent — the model a chat answers on is the bot's.
        Parsed::Run(command, arg) if command.name == "/model" => {
            if arg.trim().is_empty() {
                return Some(model_card(&state, bot_name, chat).await);
            }
            let bots = state.bots();
            let agent = match bots.agent(bot_name) {
                Some(Ok(agent)) => agent,
                Some(Err(why)) => {
                    return Some(LaneAnswer::Text(format!(
                        "bot `{bot_name}` cannot run: {why}"
                    )));
                }
                None => {
                    return Some(LaneAnswer::Text(format!(
                        "bot `{bot_name}` is not declared"
                    )))
                }
            };
            // `#2426`: the pick is the *conversation's* pin, so a chat with no row yet must get the
            // row the next turn will use — `lane_session` is that lookup, and it is deliberate
            // here: a pick before the first message is the natural flow, and without a row it fell
            // to the lane default, which every other chat shares and a restart drops.
            let session = match session {
                Some(id) => Some(id),
                None => match state.store.lane_session(bot_name, chat) {
                    Ok(id) => Some(id),
                    Err(e) => {
                        return Some(LaneAnswer::Text(format!(
                            "could not open this conversation: {e}"
                        )))
                    }
                },
            };
            let said = match eclipse_web::verb::pick_model(
                agent,
                arg,
                None,
                session.as_deref(),
                "telegram",
            )
            .await
            {
                Ok(said) => said,
                Err(why) => format!("could not switch: {why}"),
            };
            Some(LaneAnswer::Text(said))
        }
        // `#1462`: `/new` files the transcript and drops the grants given for it, and neither can be
        // taken back — so this lane asks first, in the card the pickers already use. Only a press
        // archives; a cancel leaves the row *and* the grants exactly as they were.
        //
        // `#1494`: unless the transcript is not the lane's. A pointer at a `native` row is a
        // conversation the person started somewhere else; `/new` drops the pointer and leaves the
        // row alone, because filing somebody else's conversation is the one thing here that can
        // lose work. No card: nothing is about to be filed, so there is nothing to confirm.
        Parsed::Run(command, arg) if command.name == "/new" => {
            // `#1507`: the lookup that guards "nothing to file" must not be the one that creates
            // the row it tests — `lane_session` mints a row and points at it (`#1672`). A row with
            // no messages is not a conversation yet either (the rule `/resume`'s list applies), so
            // a chat that has never spoken gets the promise instead of a card asking it to confirm
            // filing an empty row, which the ✅ then archived.
            // `#1668`: the pointer is what has to be inspected, and the filter below cannot see it.
            // `lane_row` answers `None` for a filed or deleted row and the filter drops an empty
            // one, so a pointer at a conversation that is gone, filed, or another bot's with
            // nothing in it fell through to the promise underneath — which promises a new session
            // and leaves the pointer and the grants exactly where they were, so the next message
            // went back into that conversation with the chat's standing approvals still armed.
            if let Some(id) = state.store.lane_pointer(bot_name, chat).ok().flatten() {
                match state.store.owns_bot_row(bot_name, &id) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Some(LaneAnswer::Text(unpoint(
                            &state,
                            bot_name,
                            chat,
                            &id,
                            "which is not mine to file",
                        )));
                    }
                    // `#2469`: a store failure is not "not mine to file" — dropping the pointer
                    // and its grants over a `SQLITE_BUSY` would lose the lane's own transcript.
                    Err(why) => {
                        return Some(LaneAnswer::Text(format!(
                            "could not check which conversation this is: {why}"
                        )));
                    }
                }
                if lane_row(&state, bot_name, chat).is_none() {
                    return Some(LaneAnswer::Text(unpoint(
                        &state,
                        bot_name,
                        chat,
                        &id,
                        "which is filed or gone",
                    )));
                }
            }
            let Some(row) = lane_row(&state, bot_name, chat).filter(|row| row.messages > 0) else {
                // `#2138`: an empty row is still a row this chat is pointed at. `/resume` can
                // point a chat at a conversation that has nothing in it, and this branch used to
                // promise a new session while leaving the pointer — and the chat's standing
                // grants — exactly where they were, so the next message went back into the empty
                // row with its approvals still armed. The pointer goes when there is one, and the
                // grants go once it really went (`#1504`).
                if let Some(id) = state.store.lane_pointer(bot_name, chat).ok().flatten() {
                    return Some(LaneAnswer::Text(unpoint(
                        &state,
                        bot_name,
                        chat,
                        &id,
                        "which has no messages in it yet",
                    )));
                }
                // No conversation to file and no grant to drop: the answer is the promise it always
                // was, and a card asking about nothing would be friction with no slip to prevent.
                let answer = eclipse_web::verb::serve(
                    &state,
                    Front::Telegram,
                    command,
                    arg,
                    None,
                    Some(bot_name),
                )
                .await;
                return Some(LaneAnswer::Text(answer.text));
            };
            let id = row.id;
            match state.store.owns_bot_row(bot_name, &id) {
                Ok(true) => {}
                Ok(false) => {
                    return Some(LaneAnswer::Text(unpoint(
                        &state,
                        bot_name,
                        chat,
                        &id,
                        "which is not mine to file",
                    )));
                }
                Err(why) => {
                    return Some(LaneAnswer::Text(format!(
                        "could not check which conversation this is: {why}"
                    )));
                }
            }
            let Some(token) = card_token() else {
                return Some(LaneAnswer::Text(
                    "could not ask before starting a new session: no token".to_string(),
                ));
            };
            // The title when the conversation has one, the id otherwise: the card has to name what
            // is about to be filed, or it is asking about nothing in particular.
            let named = state
                .store
                .title(&id)
                .ok()
                .flatten()
                .unwrap_or_else(|| id.clone());
            remember(
                &token,
                PendingCard {
                    bot: bot_name.to_string(),
                    kind: CardKind::NewSession { archive: id },
                },
            );
            Some(LaneAnswer::Card {
                text: format!(
                    "🆕 Start a new session?\n\nFiles **{named}** and drops the grants given for \
                     it; the next message starts the new one."
                ),
                markup: confirm_keyboard(&token),
                slot: Some(CardSlot {
                    key: (bot_name.to_string(), chat.to_string()),
                    token,
                }),
            })
        }
        Parsed::Run(command, arg) if command.name == "/resume" => {
            Some(resume_in_lane(&state, bot_name, chat, arg).await)
        }
        // `#1612`: `check` is a read — no card, and `--check` deliberately does not take the lock,
        // so a chat can ask mid-run. It is answered off the worker: `upgrade --check` fetches.
        Parsed::Run(command, arg) if command.name == "/upgrade" && arg.trim() == "check" => {
            let bin = eclipse_core::maintenance::binary(&eclipse_core::config::process_env);
            let said = tokio::task::spawn_blocking(move || eclipse_core::maintenance::check(&bin))
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_else(|| {
                    "could not ask whether there is a newer build: `upgrade --check` did not \
                     answer"
                        .to_string()
                });
            Some(LaneAnswer::Text(said))
        }
        Parsed::Run(command, arg) if command.name == "/upgrade" && !arg.trim().is_empty() => Some(
            LaneAnswer::Text("/upgrade takes `check`, or nothing".to_string()),
        ),
        // `#1613`, `#1612`: both verbs replace the process serving this chat, and a message is one
        // slip away from restarting a production gateway — so the lane asks first, in the same card
        // the pickers use, and states what it will drop.
        Parsed::Run(command, _) if command.name == "/restart" || command.name == "/upgrade" => {
            let verb = if command.name == "/restart" {
                eclipse_core::maintenance::Verb::Restart
            } else {
                eclipse_core::maintenance::Verb::Upgrade
            };
            Some(maintenance_card(&state, bot_name, chat, verb))
        }
        Parsed::Run(command, arg) => {
            let answer = eclipse_web::verb::serve(
                &state,
                Front::Telegram,
                command,
                arg,
                session.as_deref(),
                Some(bot_name),
            )
            .await;
            if answer.clear_session {
                // `#1494`: `(bot, chat) → session id` is a pointer, so starting a new conversation
                // is "drop the pointer", and only a row the lane owns gets filed on the way out.
                // This arm is unreachable for `/new` today (it has its own arm above); it is kept
                // pointer-safe so a command that grows `clear_session` cannot file someone else's
                // transcript by accident.
                forget_grants(bot_name, chat);
                if let Some(id) = session.as_deref() {
                    match state.store.owns_bot_row(bot_name, id) {
                        Ok(true) => {
                            if let Err(why) = state.store.set_archived(id, true) {
                                return Some(LaneAnswer::Text(format!(
                                    "could not start a new session: {why}"
                                )));
                            }
                        }
                        Ok(false) => {}
                        Err(why) => {
                            return Some(LaneAnswer::Text(format!(
                                "could not start a new session: {why}"
                            )));
                        }
                    }
                    if let Err(why) = state.store.drop_lane_pointer(bot_name, chat) {
                        return Some(LaneAnswer::Text(format!(
                            "could not start a new session: {why}"
                        )));
                    }
                }
            }
            Some(LaneAnswer::Text(answer.text))
        }
        Parsed::Elsewhere(command) => {
            Some(LaneAnswer::Text(command.unavailable_in(Front::Telegram)))
        }
        // A slash line the table does not know is not prose: answering it as a prompt is how
        // `/hep` becomes a question about help. The dashboard made the same call (`#254`).
        Parsed::Unknown(_) => Some(LaneAnswer::Text(
            "unknown command — /help lists what this lane serves".to_string(),
        )),
    }
}

/// The `/resume` list each chat was last shown (`#1506`), by `(store, bot, chat)`.
///
/// `n → id` is a promise about the message on screen, so it has to be the list that message drew.
/// Re-reading the store when the number arrives renumbers the rows under the person's thumb: their
/// own next message, another chat or the CLI appending, or a pin moves every row by one, and the
/// chat lands on a transcript nobody chose. The same snapshot rule `TECHNICAL.md` states for the
/// model picker ("re-reading the endpoint between the card and the press could renumber what the
/// person is looking at").
type ResumeRows = Mutex<HashMap<(std::path::PathBuf, String, i64), Vec<String>>>;

static RESUME_ROWS: OnceLock<ResumeRows> = OnceLock::new();

fn resume_rows() -> &'static ResumeRows {
    RESUME_ROWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The key a chat's list lives under: a numbering is a view of *a* store, and two stores in one
/// process (a test binary, a second front) must not share one (`#1506`).
fn resume_key(state: &Shared, bot: &str, chat: i64) -> (std::path::PathBuf, String, i64) {
    (state.store.dir().to_path_buf(), bot.to_string(), chat)
}

/// `/resume` in the lane (`#1494`): the numbered list, and the move.
///
/// A chat has no picker, so `commands.rs` keeps `/resume` off every front without a screen — this
/// is the same promise without a keyboard: `1..N` of the store's conversations, and `<n|id>` to
/// move this chat onto one. The pointer it writes belongs to `(bot, chat)`, which is the key the
/// standing grants already use, so a group and a DM with the same bot keep separate conversations.
///
/// `#1506`: the list is drawn once and remembered, and a number resolves against *that* — see
/// [`resume_rows`].
async fn resume_in_lane(state: &Shared, bot: &str, chat: i64, arg: &str) -> LaneAnswer {
    // `#1494`: the same list a person reads everywhere else — a lane's own conversation is in it,
    // badged, so `/resume` can move this chat back onto one it filed.
    let rows = match state.store.list_all() {
        Ok(rows) => rows,
        Err(why) => return LaneAnswer::Text(format!("could not read the store: {why}")),
    };
    // A row with no messages is not a conversation yet — the lane's own row exists from the moment
    // this chat runs a command, and offering it here would push every real conversation down a
    // number. It stays reachable by id, which is the precise form.
    let rows: Vec<_> = rows.into_iter().filter(|r| r.messages > 0).collect();
    let arg = arg.trim();
    if arg.is_empty() {
        if rows.is_empty() {
            return LaneAnswer::Text("🗂 nothing stored yet — the next message starts one".into());
        }
        // The list is capped: a chat message is not a page, and an id is the precise form for
        // anything this does not reach.
        const SHOWN: usize = 20;
        // `#1506`: remember the whole list, not just the twenty printed — every number that worked
        // before still works, and each one now means the row it meant when the message went out.
        resume_rows()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                resume_key(state, bot, chat),
                rows.iter().map(|row| row.id.clone()).collect(),
            );
        let mut text = format!(
            "🗂 {} stored — `/resume <n>` moves this chat onto one\n\n",
            rows.len()
        );
        for (i, row) in rows.iter().take(SHOWN).enumerate() {
            text.push_str(&format!("{}. {}\n", i + 1, resume_row(row)));
        }
        if rows.len() > SHOWN {
            text.push_str(&format!(
                "\n…and {} more — `/resume <id>` takes any of them",
                rows.len() - SHOWN
            ));
        }
        return LaneAnswer::Text(text);
    }
    let id = match arg.parse::<usize>() {
        Ok(n) => {
            // `#1506`: the number resolves against the list this chat was shown, not against a
            // fresh read of the store. A chat that has not listed anything since this process
            // started has no numbers to count from, and guessing would be the same bug with a
            // different ordering.
            let listed = resume_rows()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&resume_key(state, bot, chat))
                .cloned();
            match listed {
                Some(ids) if n >= 1 && n <= ids.len() => ids[n - 1].clone(),
                _ => {
                    return LaneAnswer::Text(format!(
                        "no session at `{n}` — `/resume` with no argument lists them"
                    ))
                }
            }
        }
        _ => {
            // An id is the precise form, and the only way to reach a row the list leaves out —
            // a filed one, which is exactly what `/new`'s read-out names.
            if !state.store.exists(arg) {
                return LaneAnswer::Text(format!(
                    "no session `{arg}` — `/resume` with no argument lists them"
                ));
            }
            arg.to_string()
        }
    };
    // Resuming a filed conversation puts it back in play: `filed: <id> — /resume reaches it` is a
    // sentence the lane already writes, and a conversation nobody can see is not reached.
    if let Err(why) = state.store.set_archived(&id, false) {
        return LaneAnswer::Text(format!("could not resume `{id}`: {why}"));
    }
    if let Err(why) = state.store.point_lane(bot, chat, &id) {
        return LaneAnswer::Text(format!("could not resume `{id}`: {why}"));
    }
    // `#1520`: the standing answers go with the pointer. "Allow for this session" was given about
    // the conversation this chat was on, and a resumed row is a different one — auto-approving a
    // tool in a transcript nobody was asked about is the one thing a grant must never do. `/new`
    // and `unpoint` already clear them; a move is the same event, and only after it succeeded
    // (`#1504`).
    forget_grants(bot, chat);
    let label = match state.store.title(&id).ok().flatten() {
        Some(title) if !title.trim().is_empty() => title,
        _ => id.clone(),
    };
    LaneAnswer::Text(format!(
        "📌 this chat is on `{id}` ({label}) — the next message continues it; `/new` starts another."
    ))
}

/// Drop the pointer `/new` was pointed at, and say what that did — and did not — do (`#1494`,
/// `#1668`).
///
/// `why` is what the pointer was: a conversation this lane does not own, or one that is filed or
/// gone. Both are pointers that may not be followed, and a sentence naming the wrong reason sends
/// the person looking for the wrong problem.
fn unpoint(state: &Shared, bot: &str, chat: i64, id: &str, why: &str) -> String {
    match state.store.drop_lane_pointer(bot, chat) {
        Ok(()) => {
            // `#1504`: the grants go only once the pointer really went. Taken first, a store error
            // left the chat's standing approvals gone and the conversation they were given for
            // still the one it answers into — fail-closed, but silently, and nothing said so.
            //
            // "For this session" was answered about a conversation this chat is leaving, and
            // re-asking is the fail-closed side of that.
            forget_grants(bot, chat);
            format!(
                "🆕 new session — this chat was pointed at `{id}`, {why}. The pointer is dropped \
                 and that conversation is untouched; the next message starts one of mine."
            )
        }
        Err(why) => format!("could not start a new session: {why}"),
    }
}

/// One line of the lane's `/resume` list: how long ago, how big, what it is called, and the id —
/// the id is the precise form, and a list you cannot copy an id out of is a list you cannot leave.
fn resume_row(row: &eclipse_core::session::SessionInfo) -> String {
    let size = match row.messages {
        1 => "1 message".to_string(),
        n => format!("{n} messages"),
    };
    let age = eclipse_core::session::ago_words(row.updated_ms);
    let label = row.label();
    let named = if label == row.id {
        format!("`{}`", row.id)
    } else {
        format!("{label} · `{}`", row.id)
    };
    if age.is_empty() {
        format!("{size} · {named}")
    } else {
        format!("{age} · {size} · {named}")
    }
}

/// `prompt` with Telegram's group spelling of a command (`/help@bot_username`) reduced to the
/// word the table knows.
///
/// Only the first word: an `@` later in the line is a handle the person typed, and rewriting
/// their sentence to answer it would be an edit, not an answer.
fn without_target(prompt: &str) -> Cow<'_, str> {
    let trimmed = prompt.trim();
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    match trimmed[..end].split_once('@') {
        Some((word, _)) if word.len() > 1 => {
            let mut out = String::with_capacity(trimmed.len());
            out.push_str(word);
            out.push_str(&trimmed[end..]);
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(trimmed),
    }
}

/// The options a Telegram turn runs under, apart from what the message itself decides.
///
/// `#1485`: the retain flag is set here rather than at the call site, because a flag that is only
/// ever set where nobody can read it is a flag no test can hold. The owned sink rides along for the
/// same reason: the block draws the write's line, and the write outlives the run that started it.
fn lane_options(
    images: Vec<eclipse_core::message::ImagePart>,
    progress_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    retain_started: &Arc<AtomicBool>,
    steer: Steer,
    calls: eclipse_core::cancel::CallCancels,
) -> RunOptions {
    RunOptions {
        resume: false,
        title: false,
        // `#346` already carries pictures on a run; the lane simply never had any to give it.
        images,
        // `#1485`: the answer is the turn. This was the one front that waited for the bank — 5–28 s
        // on this box — and only then called `sendMessage`, so a finished turn left the chat empty.
        // The dashboard (`#1344`) and the gateway's OpenAI route already answered first; the
        // asymmetry was the bug.
        retain_in_background: true,
        // And the write still reports, through a sink it can hold after the run has returned.
        retain_events: Some(eclipse_core::runtime::RetainSink::new({
            let tx = progress_tx.clone();
            let started = Arc::clone(retain_started);
            move |event: AgentEvent| {
                if matches!(event, AgentEvent::Retain { .. }) {
                    started.store(true, Ordering::Relaxed);
                }
                let _ = tx.send(event);
            }
        })),
        // `#2374`: the queue this turn's own mid-run messages (and the dashboard's `steer` row)
        // join, drained by the run at its next iteration boundary.
        steer,
        // `#3087`: and the per-call registry the `#868` row holds, so a `×` on a card this turn
        // draws reaches the call it belongs to.
        calls,
        ..RunOptions::default()
    }
}

/// Run one Telegram message on the addressed bot's agent, reusing its `origin = "bot:<name>"`
/// session and sharing the gateway's chat concurrency semaphore.
///
/// `#1170`: the turn also owns a progress message, and this function does not return until that
/// message has stopped being rewritten. The caller sends the answer next, and an answer that
/// arrived before its own progress would read as a turn running backwards.
///
/// `#2030`: what it returns is `(outcome, stopped)` — the mark is not painted here. The progress
/// message is not the answer: a reply Telegram refused to deliver still ended on `🔥`, and the
/// caller is the only frame that knows whether the words reached the chat.
#[allow(clippy::too_many_arguments)]
async fn run_bot_turn(
    state: Shared,
    bot_name: String,
    prompt: String,
    images: Vec<eclipse_core::message::ImagePart>,
    lane: Lane,
    reactor: Reactor,
    steer: Steer,
    shutdown_rx: watch::Receiver<bool>,
) -> (Result<TurnReply, String>, bool) {
    bot_turn(
        state,
        bot_name,
        prompt,
        images,
        lane,
        reactor,
        steer,
        shutdown_rx,
    )
    .await
}

/// One turn, and whether it was stopped rather than finished (`#1487`) — the caller paints the
/// outcome, and the two endings are not the same glyph.
#[allow(clippy::too_many_arguments)]
async fn bot_turn(
    state: Shared,
    bot_name: String,
    prompt: String,
    images: Vec<eclipse_core::message::ImagePart>,
    lane: Lane,
    reactor: Reactor,
    steer: Steer,
    mut shutdown_rx: watch::Receiver<bool>,
) -> (Result<TurnReply, String>, bool) {
    let bots = state.bots();
    let agent = match bots.agent(&bot_name) {
        Some(Ok(agent)) => Arc::clone(agent),
        Some(Err(why)) => return (Err(format!("bot `{bot_name}` cannot run: {why}")), false),
        None => return (Err(format!("bot `{bot_name}` is not declared")), false),
    };
    let Some(_slot) = state.try_chat_slot() else {
        return (
            Err("all chat slots are busy; try again shortly".to_string()),
            false,
        );
    };
    // `#1494`: the pointer this chat holds, or the bot's own conversation when it holds none —
    // one lookup, so the turn and the commands around it cannot disagree about which row it is.
    let session_id = match state.store.lane_session(&bot_name, lane.chat_id) {
        Ok(id) => id,
        Err(e) => return (Err(format!("could not open this conversation: {e}")), false),
    };
    // `#868`: a Telegram turn used to allocate a private `Cancel` watched only by the lane's
    // shutdown, so `/stop` in a dashboard showing that bot's session answered "nothing is running"
    // while the turn kept spending. It is registered where every other run is.
    // `#2374`: registered with the queue this turn drains, so the dashboard's `steer` row reaches
    // the run instead of a queue nothing reads.
    let (registration, cancel, calls) =
        eclipse_web::app::ForeignRun::register(&state, &session_id, steer.clone());
    let cancel_watch = cancel.clone();
    let watcher = tokio::spawn(async move {
        if *shutdown_rx.borrow() {
            cancel_watch.cancel();
            return;
        }
        while shutdown_rx.changed().await.is_ok() {
            if *shutdown_rx.borrow() {
                cancel_watch.cancel();
                break;
            }
        }
    });
    // A turn can take minutes and a chat shows nothing for it; a typing action every few
    // seconds is the smallest honest sign that something is happening (`#1095`).
    let typing_stop = Arc::new(AtomicBool::new(false));
    let typing = {
        let lane = lane.clone();
        let stop = Arc::clone(&typing_stop);
        tokio::spawn(async move {
            loop {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let _ = send_chat_action(&lane).await;
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
        })
    };
    // `#1170`: the progress goes into one message the chat can watch. A run's sink is a
    // synchronous `Fn(AgentEvent)`, so the one thing it can do is hand the event to a task — that
    // task owns the message, and the answer waits for it at the end of the turn.
    let (progress_tx, progress_rx) = tokio::sync::mpsc::unbounded_channel();
    // `#1521`: whether the block has said its first word yet, so the turn knows when it may detach.
    let drew = Arc::new(tokio::sync::Notify::new());
    // `#1174`: a tool this build has never heard of is described by the tool itself, so the block
    // needs the registry the run dispatches through.
    // `#1626`: `[gateway] tool_display` is read from the same file the agent is running with, so
    // the block draws what that config says rather than what the process that spawned it had.
    // `#2508`: and so is `[gateway] progress_display`, from the same read.
    let config = lane_config(&state);
    let display = config
        .as_ref()
        .map(|cfg| cfg.gateway.tool_display)
        .unwrap_or_default();
    let progress_display = config
        .as_ref()
        .map(|cfg| cfg.gateway.progress_display)
        .unwrap_or_default();
    let progress = tokio::spawn(progress_block(
        lane.clone(),
        Some(Arc::clone(agent.tools())),
        reactor.clone(),
        progress_rx,
        Arc::clone(&drew),
        display,
        progress_display,
    ));
    // `#1485`: the sender is cloned rather than moved, because the memory write reports through this
    // same channel from a task that outlives the run — and the block is what draws its line.
    let retain_started = Arc::new(AtomicBool::new(false));
    let on_event = {
        let tx = progress_tx.clone();
        move |event: AgentEvent| {
            // A closed receiver means the block is gone; losing an event then is the state this lane
            // was in before `#1170`, never an error.
            let _ = tx.send(event);
        }
    };
    // `#1095`: the gate is a card in this chat, so the run gets the lane it came from.
    let approver = TelegramApprover {
        lane,
        session: session_id.clone(),
        last: std::sync::Mutex::new(None),
        // `#2272`: the card reads the same key the block does.
        display,
    };
    let opts = lane_options(images, &progress_tx, &retain_started, steer, calls);
    let result = agent
        .run_cancellable_with(
            Some(&session_id),
            &prompt,
            &approver,
            &on_event,
            &cancel,
            &opts,
        )
        .await;
    watcher.abort();
    drop(registration);
    typing_stop.store(true, Ordering::Relaxed);
    typing.abort();
    // The block finishes before the answer does. `on_event` holds the sender, so dropping it is
    // what ends the task's loop; the wait is bounded because a Telegram that stopped answering
    // must not hold the answer a person is waiting for.
    drop(on_event);
    // The write's sender goes last, because it is what lets the block draw the last line: `opts`
    // holds one clone and this scope holds another, and both are dropped before the block is left
    // to finish.
    drop(opts);
    drop(progress_tx);
    settle_progress(
        progress,
        drew,
        retain_started.load(Ordering::Relaxed),
        progress_display == eclipse_core::config::ProgressDisplay::Full,
    )
    .await;
    (
        result
            // `#2431`: the ending travels with the words, so the lane can attach a way to carry on
            // when the turn stopped at its iteration budget instead of dropping the flag.
            .map(|run| TurnReply {
                text: run.reply,
                budget_reached: run.ended.budget_reached(),
            })
            .map_err(|e| format!("{e:#}")),
        // `#1487`: `/stop`, Ctrl-C or a shutdown drops the run — that is not a failure, and the
        // message keeps whatever stage it had.
        cancel.is_cancelled(),
    )
}

/// Finish the block before the answer goes out (`#1170`, `#1485`, `#1521`).
///
/// A turn with no write to report settles its block, then answers. A turn that handed a memory
/// write to the background cannot: the write's 🧠 line arrives after the run, and an answer that
/// overtook it put "🧠 retaining…" below the reply as a second notification ping.
///
/// So the block is detached instead — but only once it has said its first word. It used to be
/// detached the moment the run returned, which was before its first `sendMessage` had come back,
/// and the answer went out during it (`#1521`). `drew` is what the block notifies when that
/// attempt has been made, successfully or not; the wait is bounded, because a Telegram that
/// stopped answering must not hold the answer.
async fn settle_progress(
    mut progress: tokio::task::JoinHandle<Option<i64>>,
    drew: Arc<tokio::sync::Notify>,
    retain_started: bool,
    draws_every_event: bool,
) {
    if retain_started {
        // `#1485`: the block's last line is the write's, and the write can take half a minute — the
        // answer is ready now and must not wait for a bank. An edit does not notify, so the block
        // gains its line where it sits, above the answer, and costs no second ping.
        //
        // `#2641`: the wait is only for a block that will actually draw. `drew` is notified when
        // the block has sent its *first message* (`#1521`), and `Progress::apply` answers `false`
        // for `AgentEvent::Retain` under `progress_display = "quiet"` (and for every event under
        // `off`, and for a turn that draws no row at all) — so the notify never came and every
        // such reply stalled the full `PROGRESS_SETTLE` (10 s) before it was sent. Wait only when
        // the block really draws every event.
        if draws_every_event {
            let _ = tokio::time::timeout(PROGRESS_SETTLE, drew.notified()).await;
        }
        tokio::spawn(async move {
            tokio::select! {
                _ = &mut progress => {}
                _ = tokio::time::sleep(PROGRESS_RETAIN_TAIL) => progress.abort(),
            }
        });
    } else {
        tokio::select! {
            _ = &mut progress => {}
            _ = tokio::time::sleep(PROGRESS_SETTLE) => progress.abort(),
        }
    }
}

/// How often the progress block may be rewritten while a turn runs (`#1170`).
///
/// The first thing a turn does goes out at once — the point of the block is that a chat stops
/// being blind — and everything after it is coalesced. `editMessageText` is a Bot API call like
/// any other, and one per token or per event is a lane spending its rate limit on itself: two
/// seconds reads as live, and a twenty-call turn costs ten edits instead of forty messages.
const PROGRESS_EDIT_EVERY: Duration = Duration::from_millis(2_000);

/// How long the answer waits for the block to finish (`#1170`).
///
/// The block is rewritten once more when the run ends, and that rewrite has to land before the
/// answer does or the chat reads the turn backwards. Bounded, because a Telegram that stopped
/// answering must not hold the answer.
const PROGRESS_SETTLE: Duration = Duration::from_secs(10);

/// How long the block may stay alive after the answer, waiting for the memory write's line
/// (`#1485`).
///
/// Not `PROGRESS_SETTLE`: the write is measured in tens of seconds on a local bank, and the answer
/// has already been sent by then, so this bounds a task rather than a person. Long enough for a
/// retain that is slow, short enough that a block cannot outlive the conversation it describes.
const PROGRESS_RETAIN_TAIL: Duration = Duration::from_secs(60);

/// What the block may occupy inside the Bot API's 4096 **UTF-16 code units** (`#1142`).
///
/// Under the ceiling on purpose: the block is trimmed by whole lines and the newest line kept, so
/// this is the budget the trimmer aims at, not a size it will hit.
const PROGRESS_BUDGET_UNITS: usize = TELEGRAM_MAX_MESSAGE_CHARS - 512;

/// What one entry of the block is, kept as its parts rather than as a finished string (`#1174`).
///
/// Two renderings come out of the same entries — HTML for the chat, and a plain one for the day a
/// chat refuses the entities — and neither is the other with tags left in.
enum Piece {
    /// The model's own text between two calls.
    Said(String),
    /// A call, in the phrase [`eclipse_core::present::call`] gave it.
    Call {
        icon: &'static str,
        words: String,
        /// A command that belongs in its own block, unclipped.
        block: Option<String>,
        /// False for the second of two back-to-back commands: one block under another reads as a
        /// run, while six identical `💻 Running` headers read as noise.
        header: bool,
        /// How many identical calls this line stands for, so a retry loop is one row and not forty.
        count: usize,
    },
    /// What a call produced, under it (`#3170`: three-state outcome so cancelled calls paint `■`).
    Verdict { state: VerdictState, text: String },
    /// `#1485`: the settled memory write, as its own last line — the only line in the block that is
    /// about the turn rather than about what the model did with it.
    Retain(String),
    /// `#1486`: what the turn opened with, from the bank. Its own kind rather than a `Retain` line
    /// because it belongs at the *top*: it is the first thing the turn did, and a block that read
    /// the recall last would say the archive was consulted after the answer.
    Recall(String),
    /// `#2426`: a sentence the run said about itself — today the notice that the session's pinned
    /// route is gone and this turn answers on the configured default. Italic, like the recall
    /// line, and never the answer: `pending` is what the caller sends, and this must not be in it.
    Notice(String),
    /// `#1611`: a call being written — the arguments are still arriving and there is no tool name
    /// yet. One line, in the *call's* slot: the `ToolCall` that follows replaces it, so a call is
    /// never two lines. The payload itself never reaches a phone (`#166`); the count and the clock
    /// are what is left to say, and neither of them is a byte of it.
    Composing {
        /// Characters of arguments received so far.
        chars: usize,
        /// When the first fragment arrived, so the line can say how long this has taken.
        since: Instant,
    },
}

/// Which rendering of the block is being drawn (`#1174`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavour {
    /// Bold words, a `<pre>` for a command, a quote for a verdict.
    Html,
    /// The same words with nothing around them: what a chat that refused the entities gets, and
    /// the only thing [`progress_block`] falls back to.
    Plain,
}

/// The block a running turn writes into the chat (`#1170`).
///
/// A lane used to hand `run_cancellable_with` a sink that did nothing and send `run.reply` alone:
/// the model's commentary, every tool call and every result reached the store and nothing a
/// person could see, so a chat watched a typing tick for minutes and then got one answer. This
/// keeps those events in one message, rewritten as they arrive — the call, the verdict under it,
/// and the sentence the model wrote before it.
///
/// The rule that keeps it honest is where text goes: text is *commentary* only until a tool call
/// follows it, because a streaming provider sends the final answer down the same `Delta` channel.
/// Text still pending when the run ends is the answer, which the caller sends as its own message;
/// showing it in both places would be worse than not showing it here at all.
#[derive(Default)]
struct Progress {
    /// One entry per thing that happened, oldest first.
    pieces: Vec<Piece>,
    /// Which entry each call owns, by the id the model gave it (`#366`), so a verdict lands under
    /// the call it belongs to even when two calls were in flight.
    calls: HashMap<String, usize>,
    /// Text seen since the last tool call: commentary if a call follows, the answer if not.
    pending: String,
    /// The registry the run dispatches through (`#1174`). A tool this build has never heard of is
    /// described by the tool itself, which is what keeps a plugin or an MCP server from being
    /// drawn as the JSON it was called with. `None` in a test that feeds its own events.
    registry: Option<Arc<eclipse_core::tools::ToolRegistry>>,
    /// `#1626`: how much of a call this block draws — `[gateway] tool_display`. `folded` is what it
    /// has always drawn, `full` puts the arguments in the block under the call, and `hidden` keeps
    /// the commentary and the answer and draws no call at all. The verdict line goes with the call:
    /// a `✔ 14 lines` with nothing above it is a sentence about a call the reader cannot see.
    display: eclipse_core::config::ToolDisplay,
    /// `#1670`: whether this chat is the bot's own private conversation with the person. `full`
    /// draws a tool's raw arguments — a file's contents, the paths the model typed — and a group
    /// has more readers than the person whose workspace they came from. `false` is the default,
    /// so a block built without asking draws the phrase and nothing more.
    dm: bool,
    /// `#2508`: how much of the block is drawn — `[gateway] progress_display`. `full` is the block
    /// every release before the key drew, `quiet` keeps the call rows and drops everything around
    /// them, and `off` draws no block at all. Filtering here, at the one place every event enters,
    /// is what makes the mode a fact about the whole block rather than about one arm of it.
    progress: eclipse_core::config::ProgressDisplay,
}

impl Progress {
    /// Draw from a registry, so a tool this file has never heard of speaks for itself.
    fn with_registry(mut self, registry: Arc<eclipse_core::tools::ToolRegistry>) -> Self {
        self.registry = Some(registry);
        self
    }

    /// `#1626`: `[gateway] tool_display` — how much of a call the block draws.
    fn with_display(mut self, display: eclipse_core::config::ToolDisplay) -> Self {
        self.display = display;
        self
    }

    /// `#1670`: whether the chat is the bot's own DM, which is the only place `full` draws a
    /// tool's raw arguments.
    fn with_dm(mut self, dm: bool) -> Self {
        self.dm = dm;
        self
    }

    /// `#2508`: `[gateway] progress_display` — how much of the block is drawn.
    fn with_progress(mut self, progress: eclipse_core::config::ProgressDisplay) -> Self {
        self.progress = progress;
        self
    }

    /// Fold one event in, and say whether the block changed.
    fn apply(&mut self, event: AgentEvent) -> bool {
        // `#2508`: `[gateway] progress_display` decides what the block carries at all, and it is a
        // filter over the *event* rather than a flag in each arm below — an arm that forgot to read
        // it would put the commentary or a memory line back under `quiet`, which is the one thing
        // the key exists to stop. `off` is the strictest reading of the same rule: nothing reaches
        // the chat, and the answer is the only thing the turn says.
        //
        // `quiet` draws the call rows and nothing around them. A verdict is a sentence *about* a
        // call rather than the row itself, so it goes; the call's slot is still released, because a
        // map that holds a dead id is a leak in the one structure the turn keeps rebuilding.
        match self.progress {
            eclipse_core::config::ProgressDisplay::Full => {}
            eclipse_core::config::ProgressDisplay::Off => return false,
            eclipse_core::config::ProgressDisplay::Quiet => match event {
                AgentEvent::ToolCall { .. } | AgentEvent::ToolCallDelta { .. } => {}
                AgentEvent::ToolResult { call_id, .. } => {
                    self.calls.remove(&call_id);
                    return false;
                }
                _ => return false,
            },
        }
        match event {
            // A streamed fragment. Held, never shown on its own: it is either the commentary the
            // next call introduces or the answer, which gets its own message.
            AgentEvent::Delta(text) => {
                self.pending.push_str(&text);
                false
            }
            // A reply the provider did not stream. The answer arrives this way too, so it is kept
            // only when nothing was streamed into `pending` — `#1042` emits the commentary first.
            AgentEvent::Message(text) => {
                if self.pending.is_empty() {
                    self.pending = text;
                }
                false
            }
            AgentEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                // `#1611`: the clock line is the call's own slot, so the call takes its place
                // rather than being pushed under it. Popping (rather than editing in place) also
                // leaves the repeat check below looking at the *previous* call, which is where a
                // second identical `📄 Reading` has to land.
                let popped = if matches!(self.pieces.last(), Some(Piece::Composing { .. })) {
                    self.pieces.pop();
                    true
                } else {
                    false
                };
                let said = std::mem::take(&mut self.pending);
                let said = said.trim();
                if !said.is_empty() {
                    self.pieces.push(Piece::Said(clip_units(said, 400)));
                }
                // `#1626`: `[gateway] tool_display = "hidden"` draws no call in the block. The
                // clock line goes with it — a placeholder for a row that will never arrive is
                // worse than nothing — but the commentary stays, because those are the model's
                // words and not the call's. Taking `pending` above is what keeps a hidden call
                // from carrying its predecessor's sentence into the next visible one.
                if self.display == eclipse_core::config::ToolDisplay::Hidden {
                    self.calls.remove(&call_id);
                    return popped || !said.is_empty();
                }
                // `#1174`: the phrase, from core, with the tool's own one-liner for a name this
                // build has never heard of. The arguments never reach the chat as JSON.
                let described = self
                    .registry
                    .as_ref()
                    .and_then(|registry| registry.describe(&name, &arguments));
                let mut call = eclipse_core::present::call(&name, &arguments, described.as_deref());
                // `#1626`: `full` is the call **plus its arguments**. A call that already draws
                // them — a command, a program — keeps its own block: the same content twice is
                // noise, which is the rule the page and the terminal follow for this key.
                //
                // `#1670`: and only in the bot's own DM. The arguments are the JSON the model
                // wrote — a file's contents for `write_file`, every path it touched — and a group
                // chat is not the place for either. A group keeps the call row; it just does not
                // get what the call was handed.
                //
                // `#2272`: and `full` is the whole call, not its first 400 units. The block's own
                // budget is the ceiling a message has to fit, and `render`/`render_clipped` trim it
                // there; cutting at 400 hid the tail of a command the mode exists to show.
                if self.display == eclipse_core::config::ToolDisplay::Full
                    && self.dm
                    && call.block.is_none()
                    && arguments.trim() != "{}"
                    && !arguments.trim().is_empty()
                {
                    call.block = Some(clip_units(&arguments, PROGRESS_BUDGET_UNITS));
                }
                // The same call again — a loop asking for one file forty times — is that row with
                // a count, not forty rows.
                if let Some(Piece::Call {
                    icon, words, count, ..
                }) = self.pieces.last_mut()
                {
                    if *icon == call.icon && *words == call.words {
                        *count += 1;
                        return true;
                    }
                }
                let header = match self.pieces.last() {
                    Some(Piece::Call {
                        icon: previous,
                        block: Some(_),
                        ..
                    }) => *previous != call.icon,
                    _ => true,
                };
                self.pieces.push(Piece::Call {
                    icon: call.icon,
                    words: call.words,
                    block: call.block,
                    header,
                    count: 1,
                });
                self.calls.insert(call_id, self.pieces.len() - 1);
                true
            }
            AgentEvent::ToolResult {
                call_id,
                name,
                output,
                is_error,
            } => {
                // `#1626`: the verdict belongs under its call; with `hidden` there is no call, and
                // a `✔ 14 lines` under nothing is a sentence about something the reader never saw.
                if self.display == eclipse_core::config::ToolDisplay::Hidden {
                    self.calls.remove(&call_id);
                    return false;
                }
                let state = if eclipse_core::cancel::is_cancelled_sentence(&output) {
                    VerdictState::Cancelled
                } else if is_error {
                    VerdictState::Failed
                } else {
                    VerdictState::Ok
                };
                let piece = Piece::Verdict {
                    state,
                    text: eclipse_core::present::verdict(&name, &output, is_error),
                };
                match self.calls.remove(&call_id) {
                    // Directly under its own call. The verdict replaces nothing, so a call and its
                    // outcome are both readable a minute later.
                    Some(at) => {
                        // `#3102`: the call under this verdict has returned, so its row reads in
                        // the past tense — `Ran`, not `Running` — the way the terminal's does
                        // (`#2919`). The bot was the second surface that kept the present-tense
                        // phrase over a settled call, and `✔ ⏺ 💻 Running` with `exit 0` under it
                        // is a row contradicting itself.
                        if let Some(Piece::Call { words, .. }) = self.pieces.get_mut(at) {
                            *words = eclipse_core::present::settled_words(words);
                        }
                        let at = at + 1;
                        self.pieces.insert(at, piece);
                        for index in self.calls.values_mut() {
                            if *index >= at {
                                *index += 1;
                            }
                        }
                    }
                    // A call this block never watched announce itself. Still worth a line.
                    None => self.pieces.push(piece),
                }
                true
            }
            // `#1486`: the recall the turn opened with, at the top of the block and once. A second
            // one in the same turn (a retry, a resumed call) does not stack: it is the same fact.
            AgentEvent::Recalled { facts } => {
                let words = if facts == 1 {
                    "🧠 recalled 1 memory".to_string()
                } else {
                    format!("🧠 recalled {facts} memories")
                };
                if !self
                    .pieces
                    .iter()
                    .any(|piece| matches!(piece, Piece::Recall(_)))
                {
                    self.pieces.insert(0, Piece::Recall(words));
                    // A verdict is placed by the index of its call, and everything moved up one.
                    for index in self.calls.values_mut() {
                        *index += 1;
                    }
                }
                true
            }
            // `#1485`: the memory write. The start appends its line at the bottom of the block and
            // the finish replaces that line, so the block says what the bank is doing for as long
            // as it is doing it and ends with what it kept — one line, never two.
            AgentEvent::Retain { report } => {
                let words = retain_words(report.as_ref());
                match self.pieces.last_mut() {
                    Some(Piece::Retain(last)) => *last = words,
                    _ => self.pieces.push(Piece::Retain(words)),
                }
                true
            }
            // `#1611`: the arguments are arriving and the call does not exist yet, so the block
            // says that — and only that. One line in the call's own slot, counting characters and
            // seconds: the payload stays off the phone (`#166`), and `tool_call_delta` carries no
            // tool name, so the line cannot name one. `PROGRESS_BUDGET_UNITS` is untouched because
            // this line is replaced by the call, never added beside it.
            AgentEvent::ToolCallDelta { json, .. } => {
                // `#1626`: the clock line is a call being drawn, so `hidden` draws none of it. The
                // call it belongs to will be dropped too, and a placeholder that never becomes a
                // row is the one thing worse than silence.
                if self.display == eclipse_core::config::ToolDisplay::Hidden {
                    return false;
                }
                let arrived = json.chars().count();
                match self.pieces.last_mut() {
                    Some(Piece::Composing { chars, .. }) => *chars += arrived,
                    _ => self.pieces.push(Piece::Composing {
                        chars: arrived,
                        since: Instant::now(),
                    }),
                }
                true
            }
            // `#2426`: a sentence about the run itself that no surface may swallow. Its own row in
            // the block, above the answer, so the notice that a pin no longer resolves is read
            // rather than lost behind the reply (audit of `#2426`).
            AgentEvent::Notice(text) => {
                self.pieces.push(Piece::Notice(text));
                true
            }
            // Reasoning is the model's own thinking; everything else (`TurnStats`, `ContextTrimmed`,
            // `Steered`, `SchemaRejected`) is bookkeeping that belongs in the dashboard, not a
            // phone.
            _ => false,
        }
    }

    /// The block as the chat reads it, trimmed to the budget by dropping the oldest entries.
    fn render(&self, flavour: Flavour) -> String {
        let mut start = 0usize;
        loop {
            let text = self.render_from(start, flavour);
            if text.encode_utf16().count() <= PROGRESS_BUDGET_UNITS {
                return text;
            }
            if start + 1 >= self.pieces.len() {
                // `#1210`: dropping the oldest entries is not enough when one entry is over the
                // budget by itself — a shell command goes into the block unclipped.
                //
                // `#1292`: clipping the *finished* string is not enough either. A cut that lands
                // inside `<pre>` goes out as `<pre>…`, Telegram answers `400 can't parse
                // entities`, and the block mutes to `Plain` for the rest of the turn. The wrapper
                // is the part that has to stay whole, so the text inside it is what gets clipped.
                return self.render_clipped(start, flavour);
            }
            start += 1;
        }
    }

    /// Clip a run of text to `max` UTF-16 units (`#1210`), never leaving half an HTML entity.
    ///
    /// What arrives here is text as Telegram will receive it: escaped already where the flavour
    /// needed it, `<` as `&lt;`, so the count is the count that matters.
    fn clip_units(text: &str, max: usize) -> String {
        if text.encode_utf16().count() <= max {
            return text.to_string();
        }
        let budget = max.saturating_sub(1);
        let mut out = String::new();
        let mut used = 0usize;
        for ch in text.chars() {
            let width = ch.len_utf16();
            if used + width > budget {
                break;
            }
            out.push(ch);
            used += width;
        }
        // A cut through an entity (`&lt;` → `&l`) is not text Telegram accepts.
        if let Some(at) = out.rfind('&') {
            if !out[at..].contains(';') {
                out.truncate(at);
            }
        }
        out.push('…');
        out
    }

    /// [`render`](Self::render) from entry `start` on, saying how much was left out: a bare `…`
    /// read as a rendering glitch, and the reader had no way to tell a quiet turn from a trimmed
    /// block.
    fn render_from(&self, start: usize, flavour: Flavour) -> String {
        let mut out = self.earlier(start);
        let body = self.range_text(start, self.pieces.len(), flavour);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&body);
        out
    }

    /// The pieces `start..end` as the chat reads them, joined with no marker above them
    /// (`#2509`) — what a rolled block's frozen half is, and what [`render_from`](Self::render_from)
    /// is a marker in front of.
    fn range_text(&self, start: usize, end: usize, flavour: Flavour) -> String {
        let mut out = String::new();
        for piece in &self.pieces[start.min(self.pieces.len())..end.min(self.pieces.len())] {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&self.piece_text(piece, flavour));
        }
        out
    }

    /// `#2509`: the leading pieces that fill the budget, and the text they read as — what a roll
    /// freezes into the message already on screen. `None` when the whole block fits, so there is
    /// nothing to roll.
    ///
    /// A roll never cuts a call off its own verdict: the boundary stops before the earliest call
    /// this block is still waiting on, so a verdict still lands under the row it belongs to
    /// (`a_verdict_lands_under_its_own_call` holds across the seam). When even that boundary is
    /// the block's first entry the guard gives way, because a row the person is reading vanishing
    /// is the fault this exists to stop.
    fn frozen_prefix(&self, flavour: Flavour) -> Option<(usize, String, String)> {
        if self.pieces.len() < 2 {
            return None;
        }
        let whole = self.range_text(0, self.pieces.len(), flavour);
        if whole.encode_utf16().count() <= PROGRESS_BUDGET_UNITS {
            return None;
        }
        // The largest prefix that fits in a message of its own. Never all of them: the block that
        // comes after the roll has to have something in it.
        let mut fits = 0usize;
        for end in 1..self.pieces.len() {
            if self.range_text(0, end, flavour).encode_utf16().count() > PROGRESS_BUDGET_UNITS {
                break;
            }
            fits = end;
        }
        if fits == 0 {
            // One entry is over the budget by itself — a shell command goes into the block
            // unclipped. Freezing it would put the same text in two messages; `render`'s clipped
            // fallback (`#1210`, `#1292`) is the honest renderer for that, and the `… N earlier
            // lines` marker it carries is the only place that marker survives a roll.
            return None;
        }
        // A call still waiting for its verdict keeps its row with it: stop the cut before the
        // earliest such call rather than after it, so the verdict still has a row to sit under. A
        // call at the block's very first index has nothing above it to freeze, and a prefix of
        // nothing would roll on every tick for ever — the cut then goes where the budget says, and
        // the verdict lands at the foot of the new block instead of under a row two messages up.
        let cut = match self.calls.values().copied().min() {
            Some(pending) if pending > 0 => fits.min(pending),
            _ => fits,
        };
        Some((
            cut,
            self.range_text(0, cut, flavour),
            self.range_text(0, cut, Flavour::Plain),
        ))
    }

    /// Drop the first `count` pieces, which have just been frozen into the message on screen
    /// (`#2509`).
    ///
    /// A call whose row moved out of the live block is forgotten rather than renumbered: there is
    /// no row here to hang its verdict under, and a verdict that landed at a renumbered index
    /// would sit under somebody else's call.
    fn forget(&mut self, count: usize) {
        let count = count.min(self.pieces.len());
        self.pieces.drain(..count);
        self.calls.retain(|_, index| *index >= count);
        for index in self.calls.values_mut() {
            *index -= count;
        }
    }

    /// The `… N earlier lines` marker a trimmed block opens with.
    fn earlier(&self, start: usize) -> String {
        if start == 0 {
            return String::new();
        }
        let noun = if start == 1 { "line" } else { "lines" };
        format!("… {start} earlier {noun}\n")
    }

    /// One entry as the chat reads it, whole.
    fn piece_text(&self, piece: &Piece, flavour: Flavour) -> String {
        let mut out = String::new();
        match (piece, flavour) {
            (Piece::Said(text), Flavour::Html) => out.push_str(&escape(text)),
            (Piece::Said(text), Flavour::Plain) => out.push_str(text),
            (Piece::Retain(text), Flavour::Html) => out.push_str(&escape(text)),
            (Piece::Retain(text), Flavour::Plain) => out.push_str(text),
            // `#1486`: one italic line, above everything the model did — it is what the turn
            // started with, not a step in it.
            (Piece::Recall(text), Flavour::Html) => {
                out.push_str("<i>");
                out.push_str(&escape(text));
                out.push_str("</i>\n");
            }
            (Piece::Recall(text), Flavour::Plain) => {
                out.push_str(text);
                out.push('\n');
            }
            // `#2426`: italic, like the recall line, and its own row — a notice is about the turn,
            // not about what the model said.
            (Piece::Notice(text), Flavour::Html) => {
                out.push_str("<i>");
                out.push_str(&escape(text));
                out.push_str("</i>\n");
            }
            (Piece::Notice(text), Flavour::Plain) => {
                out.push_str(text);
                out.push('\n');
            }
            (
                Piece::Call {
                    icon,
                    words,
                    block,
                    header,
                    count,
                },
                Flavour::Html,
            ) => {
                if *header {
                    let head = eclipse_core::present::line(icon, words);
                    out.push_str(&format!("<b>{}</b>", escape(&head)));
                    if *count > 1 {
                        out.push_str(&format!(" ×{count}"));
                    }
                    if block.is_some() {
                        out.push('\n');
                    }
                }
                if let Some(block) = block {
                    out.push_str(&format!("<pre>{}</pre>", escape(block)));
                }
            }
            (
                Piece::Call {
                    icon,
                    words,
                    block,
                    header,
                    count,
                },
                Flavour::Plain,
            ) => {
                if *header {
                    out.push_str(&eclipse_core::present::line(icon, words));
                    if *count > 1 {
                        out.push_str(&format!(" ×{count}"));
                    }
                }
                if let Some(block) = block {
                    if *header {
                        out.push('\n');
                    }
                    out.push_str(block);
                }
            }
            (Piece::Verdict { state, text }, Flavour::Html) => {
                out.push_str(&format!(
                    "<blockquote>{} {}</blockquote>",
                    mark(*state),
                    escape(text)
                ));
            }
            (Piece::Verdict { state, text }, Flavour::Plain) => {
                out.push_str(&format!("   {} {text}", mark(*state)));
            }
            // `#1611`: drawn the way a call is drawn — a bold header through `present::line`, whose
            // empty face leaves no dangling space (`#1124`) — and never a `<pre>`: there is no
            // tool to ask for a face, and no code belongs on a phone.
            (Piece::Composing { chars, since }, Flavour::Html) => {
                let head = eclipse_core::present::line("", &composing_words(*chars, *since));
                out.push_str(&format!("<b>{}</b>", escape(&head)));
            }
            (Piece::Composing { chars, since }, Flavour::Plain) => {
                out.push_str(&composing_words(*chars, *since));
            }
        }
        out
    }

    /// [`render_from`](Self::render_from) with its one entry's inner text clipped (`#1292`).
    ///
    /// Only a single over-budget entry reaches here — [`render`](Self::render) still drops older
    /// entries first — so there is one piece under the marker and the rest of the budget is its.
    fn render_clipped(&self, start: usize, flavour: Flavour) -> String {
        let mut out = self.earlier(start);
        let piece = &self.pieces[start];
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let room = PROGRESS_BUDGET_UNITS.saturating_sub(out.encode_utf16().count());
        out.push_str(&self.piece_clipped(piece, flavour, room));
        out
    }

    /// One entry with the text inside its wrapper clipped to `room`, wrapper whole (`#1292`).
    ///
    /// The count is of what Telegram receives: `<pre>` and `</pre>` are eleven of the units, the
    /// blockquote and its mark twenty-seven, and both stay in the string whatever is left for the
    /// words. Everything else is one plain run of text and is clipped as such.
    fn piece_clipped(&self, piece: &Piece, flavour: Flavour, room: usize) -> String {
        match (piece, flavour) {
            (Piece::Said(text), Flavour::Html) => Self::clip_units(&escape(text), room),
            (
                Piece::Call {
                    icon,
                    words,
                    block: Some(block),
                    header,
                    count,
                },
                Flavour::Html,
            ) => {
                let mut out = String::new();
                let mut room = room;
                if *header {
                    let head = eclipse_core::present::line(icon, words);
                    let suffix = if *count > 1 {
                        format!(" ×{count}")
                    } else {
                        String::new()
                    };
                    let line = format!("<b>{}</b>{suffix}", escape(&head));
                    // `#1410`: the newline under the header is a unit of the message too, so both
                    // come out of the budget together. Testing the line alone let the *equal* case
                    // through to `room -= used + 1` — an underflow, which panics in a debug build
                    // and wraps to `usize::MAX` in a release one, where the `<pre>` clip below then
                    // had no ceiling at all and Telegram answered `400`.
                    let Some(left) = room.checked_sub(line.encode_utf16().count() + 1) else {
                        // The wrapper is kept whole and the *words inside it* are clipped. Clipping
                        // the rendered line instead cut through `<b>` and left it unclosed, which is
                        // `400 can't parse entities` and mutes the block to plain for the rest of
                        // the turn — the rule the `<pre>` arm below already follows.
                        return Self::header_fitted(&head, &suffix, room);
                    };
                    room = left;
                    out.push_str(&line);
                    out.push('\n');
                }
                // `<pre>` and `</pre>` are eleven units and neither is ever the part that is cut.
                let inner = Self::clip_units(&escape(block), room.saturating_sub(11));
                out.push_str(&format!("<pre>{inner}</pre>"));
                out
            }
            // `#2031`: a call header with no block under it — a `describe_call`, or a display mode
            // that draws no arguments — is still a `<b>` line, and `clip_units` cut through the tag.
            // Telegram answers `400 can't parse entities` and mutes the whole block to plain for the
            // rest of the turn, so the *words* are what gets clipped, the wrapper stays whole.
            (
                Piece::Call {
                    icon,
                    words,
                    block: None,
                    header,
                    count,
                },
                Flavour::Html,
            ) => {
                if !*header {
                    // A row with neither header nor block draws nothing, and always has.
                    return String::new();
                }
                let head = eclipse_core::present::line(icon, words);
                let suffix = if *count > 1 {
                    format!(" ×{count}")
                } else {
                    String::new()
                };
                Self::header_fitted(&head, &suffix, room)
            }
            (Piece::Verdict { state, text }, Flavour::Html) => {
                // Two blockquote tags and the mark with its space are twenty-seven.
                let inner = Self::clip_units(&escape(text), room.saturating_sub(27));
                format!("<blockquote>{} {inner}</blockquote>", mark(*state))
            }
            // `#1611`: the clock line is short enough never to reach here, but a `<b>` cut in half
            // is a `400`, so the words inside it are what gets clipped if it ever does.
            (Piece::Composing { chars, since }, Flavour::Html) => {
                let head = composing_words(*chars, *since);
                format!(
                    "<b>{}</b>",
                    Self::clip_units(&escape(&head), room.saturating_sub(7))
                )
            }
            _ => Self::clip_units(&self.piece_text(piece, flavour), room),
        }
    }

    /// A header too long to sit beside the block it introduces (`#1410`).
    ///
    /// `<b>` and `</b>` are seven of the units and they stay whole whatever is left for the words: a
    /// clip that falls inside a tag is a message Telegram refuses. Below eight units there is no room
    /// for the wrapper either, and drawing nothing is better than drawing half a tag — the `<pre>`
    /// block still carries what the call did, which is the part a person reads.
    fn header_fitted(head: &str, suffix: &str, room: usize) -> String {
        let Some(inner) = room.checked_sub(7).filter(|left| *left > 0) else {
            return String::new();
        };
        let mut out = format!("<b>{}</b>", Self::clip_units(&escape(head), inner));
        // `×N` says a retry loop is one row rather than forty. It is kept when it fits beside the
        // words and dropped when the header has already spent the budget on them.
        if out.encode_utf16().count() + suffix.encode_utf16().count() <= room {
            out.push_str(suffix);
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerdictState {
    Ok,
    Failed,
    Cancelled,
}

/// `✔`/`■`/`✖`, the three-state marks every Eclipse surface draws a verdict with (`#3170`).
fn mark(state: VerdictState) -> &'static str {
    match state {
        VerdictState::Ok => "✔",
        VerdictState::Cancelled => "■",
        VerdictState::Failed => "✖",
    }
}

/// `#1611`: what a phone is told while a call is being written — the words, a count and a clock,
/// and never a fragment of the arguments (`#166`).
///
/// `present::line("")` puts the same words on every surface's shelf; an unknown tool's face is
/// already empty, so there is no dangling space to trim (`#1124`). There is no face here at all: a
/// face comes from the icon table, and during composition there is no tool to ask.
fn composing_words(chars: usize, since: Instant) -> String {
    format!(
        "working out a tool call… {} chars · {}s",
        count_chars(chars),
        since.elapsed().as_secs()
    )
}

/// `4.1k`, not `4128`: past the first decimal the digits are noise on a line the block rewrites
/// every two seconds.
fn count_chars(chars: usize) -> String {
    if chars < 1000 {
        return chars.to_string();
    }
    format!("{:.1}k", chars as f64 / 1000.0)
}

/// The three characters Telegram's HTML mode reads as markup (`#1174`).
///
/// Nothing else in the block is formatted: a tool's output is arbitrary text, and a rendering
/// that guessed at it would be one `400` waiting for the first stray angle bracket. This is the
/// whole reason the block may carry a parser at all.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// `#2413`: the approval card as the chat draws it — Telegram HTML, the same shape the progress
/// block's tool cards use. A bold title naming the call, the arguments in a `<pre>` block (which
/// the client draws as a code card with a copy button), and beneath it only the summary lines
/// neither of those already says. Everything interpolated is escaped, so a command carrying `<`,
/// `>` or `&` renders instead of breaking the parse.
fn gate_card_html(icon: &str, tool: &str, summary: &str, args: &str) -> String {
    const PRE_OPEN: &str = "\n\n<pre>";
    const PRE_CLOSE: &str = "</pre>";
    const QUOTE_OPEN: &str = "\n\n<blockquote>";
    const QUOTE_CLOSE: &str = "</blockquote>";
    let head = format!("<b>🔐 {} {} wants to run</b>", escape(icon), escape(tool));
    let mut out = head.clone();
    let units = |text: &str| text.encode_utf16().count();
    let mut room = TELEGRAM_MAX_MESSAGE_CHARS.saturating_sub(units(&head));
    // `#2472`: the ceiling is respected *inside* the tags. The tags themselves are never cut and
    // neither is an entity (`&lt;`), because Telegram answers `can't parse entities` to a card cut
    // through either, and the resend then falls back to raw markup with the policy block gone.
    // The policy lines are what the person decides on, so they are paid for first; the arguments
    // take what is left, clipped inside their own `<pre>` the way the progress block clips a tool
    // card.
    let details = gate_details(tool, summary, args);
    let shown = if details.is_empty() {
        String::new()
    } else {
        let wrap = units(QUOTE_OPEN) + units(QUOTE_CLOSE);
        clip_html_text(&details, room.saturating_sub(wrap))
    };
    if !shown.is_empty() {
        room = room.saturating_sub(units(QUOTE_OPEN) + units(QUOTE_CLOSE) + units(&shown));
    }
    let plain = gate_args(args);
    if !plain.is_empty() {
        let wrap = units(PRE_OPEN) + units(PRE_CLOSE);
        let shown_args = clip_html_text(&escape(&plain), room.saturating_sub(wrap));
        if !shown_args.is_empty() {
            out.push_str(PRE_OPEN);
            out.push_str(&shown_args);
            out.push_str(PRE_CLOSE);
        }
    }
    if !shown.is_empty() {
        out.push_str(QUOTE_OPEN);
        out.push_str(&shown);
        out.push_str(QUOTE_CLOSE);
    }
    out
}

/// `#2472`: `text` — already escaped Telegram HTML — clipped to `room` UTF-16 units without
/// cutting a character pair and without cutting an entity, whose `;` is what makes the parser read
/// `&lt;` as one character instead of a stray `&`. The size of the cut is said in the body, the
/// way `clip_card` says it.
fn clip_html_text(text: &str, room: usize) -> String {
    let total = text.encode_utf16().count();
    if total <= room {
        return text.to_string();
    }
    const HEAD: &str = "\n… (clipped, ";
    const TAIL: &str = " more)";
    // Room for the mark at its widest — counted the way `clip_card` counts it.
    let Some(keep) = room.checked_sub(HEAD.len() + TAIL.len() + 12) else {
        return String::new();
    };
    let mut out = String::new();
    let mut used = 0usize;
    // `</code>` is 7 units that must fit for every code tag the cut leaves open, so it is
    // reserved before the piece that would open it is taken.
    let mut open_code = 0usize;
    let mut rest = text;
    while !rest.is_empty() {
        let piece = match rest.strip_prefix('&') {
            // An entity travels whole or not at all: half of `&lt;` is not text, it is a 400.
            Some(_) => match rest.find(';') {
                Some(end) if end <= 8 => &rest[..=end],
                _ => &rest[..1],
            },
            // `#2472`: a tag is atomic for the same reason an entity is — a cut through
            // `<code>`/`</code>` is `can't parse entities` too.
            None if rest.starts_with('<') => match rest.find('>') {
                Some(end) if end <= 16 => &rest[..=end],
                _ => &rest[..1],
            },
            None => {
                let ch = rest.chars().next().unwrap_or(' ');
                &rest[..ch.len_utf8()]
            }
        };
        let width = piece.encode_utf16().count();
        // What the open code tags would cost to close after this piece.
        let after = match piece {
            "<code>" => open_code + 1,
            "</code>" => open_code.saturating_sub(1),
            _ => open_code,
        };
        if used + width + after * "</code>".len() > keep {
            break;
        }
        open_code = after;
        out.push_str(piece);
        used += width;
        rest = &rest[piece.len()..];
    }
    // A `<code>` opened but not closed would be an unparsable card: close what the cut left
    // open.
    for _ in 0..open_code {
        out.push_str("</code>");
    }
    out.push_str(&format!("{HEAD}{}{TAIL}", total - used));
    out
}

/// The summary lines the card still has to say: a line that names the tool is the title over
/// again, and a line the arguments already carry is the code block over again. What is left is
/// the policy part (`may call without another card: …`, `shell: yes — …`), and a card whose
/// summary adds nothing renders with no quote panel at all.
fn gate_details(tool: &str, summary: &str, args: &str) -> String {
    let plain = gate_args(args);
    summary
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| !line.starts_with(tool))
        .filter(|line| !plain.contains(*line))
        .map(inline_code)
        .collect::<Vec<_>>()
        .join("\n")
}

/// One summary line with its `backticked` words as `<code>`, HTML-escaped first.
fn inline_code(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for (i, part) in line.split('`').enumerate() {
        if i % 2 == 1 {
            out.push_str(&format!("<code>{}</code>", escape(part)));
        } else {
            out.push_str(&escape(part));
        }
    }
    out
}

/// The arguments as the `<pre>` block shows them: a JSON object is one `key: value` line per
/// field with the string escapes resolved, so a command or a program reads as itself and not as a
/// quoted JSON string. Anything that is not an object is shown as it arrived.
fn gate_args(args: &str) -> String {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(args) else {
        return args.to_string();
    };
    let mut out = String::new();
    for (key, value) in &map {
        if !out.is_empty() {
            out.push('\n');
        }
        match value {
            serde_json::Value::String(text) if text.contains('\n') => {
                out.push_str(&format!("{key}:\n{text}"));
            }
            serde_json::Value::String(text) => out.push_str(&format!("{key}: {text}")),
            other => out.push_str(&format!("{key}: {other}")),
        }
    }
    out
}

/// What the chat is told it heard, before the answer it is about to be given (`#1174`).
///
/// Plain text on purpose: a transcript is whatever the person said, and the one message that can
/// never afford a `400` on its entities is the one that says what was understood.
fn transcript_echo(heard: &Heard) -> String {
    let length = match heard.seconds.filter(|seconds| *seconds > 0) {
        Some(seconds) => format!(" ({})", clip_clock(seconds)),
        None => String::new(),
    };
    match heard.words.as_deref().map(str::trim) {
        Some(words) if !words.is_empty() => {
            format!("\u{1F399}\u{FE0F} \"{}\"{length}", clip_units(words, 600))
        }
        _ => format!("\u{1F399}\u{FE0F} voice note{length} — not transcribed"),
    }
}

/// `0:11`, the way every player in the chat draws a clip.
fn clip_clock(seconds: u32) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// One line of text, clipped to `max` UTF-16 code units and flattened: the block is a list of
/// lines and a tool result is a document.
fn clip_units(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.encode_utf16().count() <= max {
        return flat;
    }
    let mut used = 0usize;
    let mut cut = flat.len();
    for (i, ch) in flat.char_indices() {
        let width = ch.len_utf16();
        // One unit is held back for the ellipsis, counted the way the Bot API counts (`#1142`).
        if used + width + 1 > max {
            cut = i;
            break;
        }
        used += width;
    }
    match flat[..cut].trim_end() {
        "" => "…".to_string(),
        head => format!("{head}…"),
    }
}

/// The progress block for one turn (`#1170`): send it on the first change, rewrite it after that.
///
/// Takes the receiver rather than being handed events, because the run's sink is synchronous —
/// the one thing it can do is hand the event over. This is the task on the other end, and the task
/// the answer waits for.
///
/// `drew` is notified once the block has *attempted* its first message (`#1521`): the turn detaches
/// the block when a memory write is in flight, and it must not do that while that first
/// `sendMessage` is still on the wire — the 🧠 line would land below the answer as a second ping.
///
/// `#1174`: drawn in HTML, with a plain rendering of the same entries behind it. The fallback is
/// not `send_message`'s — dropping a parse mode off an HTML payload shows a person `<blockquote>`
/// for the rest of the turn — so the block owns both and stays plain once it has fallen back.
async fn progress_block(
    lane: Lane,
    registry: Option<Arc<eclipse_core::tools::ToolRegistry>>,
    reactor: Reactor,
    mut events: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    drew: Arc<tokio::sync::Notify>,
    display: eclipse_core::config::ToolDisplay,
    progress: eclipse_core::config::ProgressDisplay,
) -> Option<i64> {
    // `#2508`: `progress_display = "off"` draws no block at all — the chat gets the typing tick and
    // then the answer. The task is still spawned and the receiver still drained, because the run's
    // sink hands every event to this channel and a closed one is not a shape any lane should have
    // to expect. `drew` is notified at once: `#1521` makes the answer wait for the block's first
    // message so the two cannot land backwards, and there is no message here for it to overtake.
    if progress == eclipse_core::config::ProgressDisplay::Off {
        drew.notify_one();
        while events.recv().await.is_some() {}
        return None;
    }
    let mut state = match registry {
        Some(registry) => Progress::default().with_registry(registry),
        None => Progress::default(),
    }
    .with_display(display)
    .with_dm(lane.dm)
    .with_progress(progress);
    let mut message_id: Option<i64> = None;
    let mut flavour = Flavour::Html;
    // What the chat is currently showing: an edit that repeats it is a Bot API call for nothing.
    let mut shown = String::new();
    // A refused send or edit silences the block rather than retrying it every tick — a block that
    // cannot be rewritten has said what it can, and arguing with a 400 is not progress.
    let mut muted = false;
    let mut tick = tokio::time::interval(PROGRESS_EDIT_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // `#2509`: whether the answer has been told the block said its first word (`#1521`). Once.
    let mut notified = false;
    loop {
        // `break` and `continue` inside a `select!` branch belong to the macro's own loop, so the
        // one exit is a flag read after the select.
        let mut over = false;
        tokio::select! {
            event = events.recv() => match event {
                // The run is over. Anything still pending is the answer, which the caller sends.
                None => over = true,
                Some(event) => {
                    // `#1487`: 🧠 is the one stage the block owns, because it is the one that
                    // watches the events a bank shows up in. It replaces ⚡ rather than sitting
                    // beside it — the Bot API gives a bot one reaction per message.
                    if touches_memory(&event) {
                        reactor.set(Stage::Memory).await;
                    }
                    if state.apply(event) && !muted && message_id.is_none() {
                        let drawn = draw_progress(&lane, None, &state, flavour).await;
                        // A send with no id is a shape this lane has never seen: the words are out,
                        // and there is nothing to rewrite.
                        muted = drawn.muted || drawn.message_id.is_none();
                        message_id = drawn.message_id;
                        flavour = drawn.flavour;
                        shown = drawn.text;
                        // `#1521`: the first word is in the chat (or the chat refused it, which is
                        // just as final). The turn's own task is waiting on this before it lets the
                        // answer go. Once, and only once — a rolled block sends a second message
                        // and that one is not what the answer is waiting for.
                        if !notified {
                            drew.notify_one();
                            notified = true;
                        }
                    }
                }
            },
            _ = tick.tick() => {
                if !muted {
                    // `#2509`: a block that has filled is frozen where it stands — its last edit —
                    // and the turn carries on in a fresh message below it. A row the person is
                    // still reading never leaves the chat.
                    if message_id.is_some() {
                        roll_progress(&lane, &mut state, &mut message_id, &mut flavour, &mut muted, &mut shown).await;
                    }
                    if !muted && state.render(flavour) != shown {
                        let drawn = draw_progress(&lane, message_id, &state, flavour).await;
                        muted = drawn.muted;
                        message_id = drawn.message_id;
                        flavour = drawn.flavour;
                        if !muted {
                            shown = drawn.text;
                        }
                    }
                }
            }
        }
        if over {
            break;
        }
    }
    // One last rewrite, so the block ends with every verdict in it before the answer goes out.
    // `#2509`: and a block that filled between the last tick and the end rolls here too, rather
    // than trimming — a fast burst of events can overrun the budget without a tick landing in the
    // middle of it, and the last message a person reads should not be the one that dropped rows.
    if !muted {
        roll_progress(
            &lane,
            &mut state,
            &mut message_id,
            &mut flavour,
            &mut muted,
            &mut shown,
        )
        .await;
        if !muted && state.render(flavour) != shown {
            let drawn = draw_progress(&lane, message_id, &state, flavour).await;
            message_id = drawn.message_id;
        }
    }
    message_id
}

/// `#2509`: freeze the part of the block that has filled, and carry the turn on in a fresh
/// message below it.
///
/// Until this, the block kept itself under `PROGRESS_BUDGET_UNITS` by dropping its oldest entries,
/// so on a long tool-heavy turn a row the person was reading vanished the moment the next verdict
/// landed. A full block is now left exactly as it stands — the chat reads as an append-only log —
/// and every later piece goes into a new message sent under it, which is the only editable one
/// from then on.
///
/// A burst of events with no tick between them can fill more than one message. The first chunk
/// freezes into the message already on screen; a chunk after that is a message of its own, sent
/// whole and never rewritten; the rest stays in the live block, which the caller sends.
///
/// Nothing is frozen unless a roll is real: a block that fits, or one whose single entry is over
/// the budget by itself, is the ordinary case and keeps the trimmed rendering (`#1210`).
async fn roll_progress(
    lane: &Lane,
    state: &mut Progress,
    message_id: &mut Option<i64>,
    flavour: &mut Flavour,
    muted: &mut bool,
    shown: &mut String,
) {
    loop {
        let Some((count, html, plain)) = state.frozen_prefix(*flavour) else {
            return;
        };
        // The chunk goes out as the rendering this turn is using, with the other one behind it:
        // the plain text is the same entries with no markup, so a chat that refused the entities
        // gets a chunk it will take instead of falling back to a trimmed block (`#1174`).
        let (attempts, fallback) = match *flavour {
            Flavour::Html => (html, Some(plain)),
            Flavour::Plain => (plain, None),
        };
        let written = draw_once(lane, *message_id, &attempts, *flavour).await;
        let mut fell_back = false;
        let mut refusal: Option<String> = None;
        let result = match (written, fallback) {
            (Ok(id), _) => Ok(id),
            (Err(why), Some(plainer)) => {
                match draw_once(lane, *message_id, &plainer, Flavour::Plain).await {
                    Ok(id) => {
                        fell_back = true;
                        Ok(id)
                    }
                    Err(other) => {
                        refusal = Some(format!(
                            "{} / {}",
                            sanitize(&why, &lane.token),
                            sanitize(&other, &lane.token)
                        ));
                        Err(())
                    }
                }
            }
            (Err(why), None) => {
                refusal = Some(sanitize(&why, &lane.token));
                Err(())
            }
        };
        if let Err(()) = result {
            eprintln!(
                "[telegram] lane ({}): a rolled progress block was refused, so the block stays as it was: {}",
                lane.bot,
                refusal.unwrap_or_default()
            );
            *muted = true;
            return;
        }
        if fell_back {
            eprintln!(
                "[telegram] lane ({}): a rolled progress block fell back to plain text",
                lane.bot
            );
            *flavour = Flavour::Plain;
        }
        // The chunk is in the chat and the pieces it holds are gone from the live block, so what
        // comes next is a new send rather than an edit of the message this just filled.
        state.forget(count);
        *message_id = None;
        *shown = String::new();
    }
}

/// `#1485`: the memory write as one line — what the bank is doing, and what it kept.
///
/// A failed write says so instead of saying nothing: a bank that is down and a retain that stored
/// zero facts look identical from a chat otherwise, and only one of them is a fault.
fn retain_words(report: Option<&eclipse_core::memory_bank::RetainReport>) -> String {
    match report {
        None => "🧠 retaining…".to_string(),
        Some(report) if !report.ok => "🧠 bank unreachable".to_string(),
        Some(report) if report.items == 1 => "🧠 1 fact".to_string(),
        Some(report) => format!("🧠 {} facts", report.items),
    }
}

/// What one drawing of the block came to.
struct Drawn {
    message_id: Option<i64>,
    flavour: Flavour,
    text: String,
    muted: bool,
}

/// Draw the block once, falling back from HTML to the plain rendering when the chat refuses it
/// (`#1174`). The flavour that worked is returned so the rest of the turn keeps it: re-learning a
/// refused parse mode every two seconds is a lane spending its rate limit on itself.
async fn draw_progress(
    lane: &Lane,
    message_id: Option<i64>,
    state: &Progress,
    flavour: Flavour,
) -> Drawn {
    let text = state.render(flavour);
    let said = match draw_once(lane, message_id, &text, flavour).await {
        Ok(id) => {
            return Drawn {
                message_id: id,
                flavour,
                text,
                muted: false,
            }
        }
        Err(why) => sanitize(&why, &lane.token),
    };
    if flavour == Flavour::Html {
        let plain = state.render(Flavour::Plain);
        match draw_once(lane, message_id, &plain, Flavour::Plain).await {
            Ok(id) => {
                eprintln!(
                    "[telegram] lane ({}): progress block fell back to plain text: {said}",
                    lane.bot
                );
                return Drawn {
                    message_id: id,
                    flavour: Flavour::Plain,
                    text: plain,
                    muted: false,
                };
            }
            Err(why) => {
                eprintln!(
                    "[telegram] lane ({}): progress block is neither HTML nor plain: {}",
                    lane.bot,
                    sanitize(&why, &lane.token)
                );
            }
        }
    } else {
        eprintln!(
            "[telegram] lane ({}): progress block failed: {said}",
            lane.bot
        );
    }
    Drawn {
        message_id,
        flavour: Flavour::Plain,
        text,
        muted: true,
    }
}

/// One send (`message_id` is `None`) or one rewrite of the block, in the flavour given.
async fn draw_once(
    lane: &Lane,
    message_id: Option<i64>,
    text: &str,
    flavour: Flavour,
) -> Result<Option<i64>, String> {
    let reply = match flavour {
        Flavour::Html => Reply::progress_html(text, lane.thread),
        Flavour::Plain => Reply::progress(text, lane.thread),
    };
    match message_id {
        None => send_message(
            &lane.client,
            &lane.api_base,
            &lane.token,
            lane.chat_id,
            reply,
            lane.timeout,
        )
        .await
        .map(Some),
        Some(id) => edit_message_text(
            &lane.client,
            &lane.api_base,
            &lane.token,
            lane.chat_id,
            id,
            reply,
            lane.timeout,
        )
        .await
        .map(|()| Some(id)),
    }
}

/// How long a gate card waits for a press (`#1095`). Long enough to read a refusal on a phone
/// and answer it; short enough that a card someone walked away from cannot hold a turn all day.
/// Standing "allow for this session" grants (`#1095`, `#1145`): which tool a person has already
/// said yes to, in the conversation they said it in.
///
/// In memory, keyed by `(bot, chat, tool)` — the conversation, which is what the button says. It
/// used to be keyed by the *session id*, and `bot_session` is one row per bot (`origin =
/// "bot:<name>"`): in a group chat one person pressing `🟢 Allow for this session` therefore
/// auto-approved that tool for the same bot in every allowed chat, including a DM with someone
/// else, and the grant never died. A restart is still a fresh conversation, and a permission
/// nobody remembers giving should not outlive the process that showed the card.
type Grants = std::sync::Mutex<std::collections::HashMap<(String, i64, String), ()>>;

fn chat_grants() -> &'static Grants {
    static GRANTS: std::sync::OnceLock<Grants> = std::sync::OnceLock::new();
    GRANTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn grant_for_chat(bot: &str, chat: i64, tool: &str) {
    chat_grants()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((bot.to_string(), chat, tool.to_string()), ());
}

fn chat_granted(bot: &str, chat: i64, tool: &str) -> bool {
    chat_grants()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&(bot.to_string(), chat, tool.to_string()))
}

/// Forget every grant made in one conversation (`#1145`): `/new` files the transcript that the
/// grant belonged to, so the permission goes with it.
fn forget_grants(bot: &str, chat: i64) {
    chat_grants()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|key, _| key.0 != bot || key.1 != chat);
}

const GATE_SECS: u64 = 300;

/// How long a shutdown waits for the running turns before draining the gate-card edits (`#2028`).
///
/// Longer than a progress block's own settle (`PROGRESS_SETTLE`), and shorter than the 300 s a
/// download or a gate card may take: the edit being waited for is filed the moment the run is
/// cancelled, so this is a ceiling on unlucky scheduling rather than a wait on the network.
const TURN_DRAIN: Duration = Duration::from_secs(20);

/// Where a run talks back to the chat it came from (`#1095`).
///
/// The approval gate, the question gate and the typing tick all need the same facts; one struct
/// means a gate cannot answer in the wrong chat, and the bot's name travels with the card.
#[derive(Clone)]
struct Lane {
    client: reqwest::Client,
    api_base: String,
    token: String,
    bot: String,
    chat_id: i64,
    thread: Option<i64>,
    timeout: Duration,
    /// How long a gate card waits for a press (`#1095`). A field rather than a constant so a
    /// test can spend a second on the deadline instead of five minutes of wall clock.
    gate: Duration,
    /// Whether this chat is the bot's own private conversation with the person (`#1670`).
    ///
    /// The only reader is the progress block, which draws a tool's raw arguments under `full`. A
    /// group has more readers than the person whose workspace they came from, so the block asks
    /// this before it draws them.
    dm: bool,
    /// `#3166`: the Telegram user id that triggered this turn, so group secret prompts accept only
    /// replies from the requesting user.
    requester: Option<i64>,
}

/// A gate card a run is waiting on (`#1140`).
///
/// The entry is in `CARDS` from before the message is even sent, and it has to leave on every
/// exit: a press, the deadline, a refused send — and the run being cancelled, which is the one
/// that was forgotten. `/stop`, Ctrl-C or a gateway shutdown drops the `gate` future while it is
/// suspended on the receiver, so the entry stayed, the token stayed live, and the buttons stayed
/// under a message whose call would never run: the next press then rewrote the card to
/// `✅ allowed — running it` for nothing, and to a person the decision looked recorded.
///
/// `Drop` is the only exit every path shares, so it owns both halves — take the entry out, and
/// (best effort) rewrite the card the same way the deadline does.
struct PendingGate {
    token: String,
    /// The card's message, once it is in the chat; `None` while the send is in flight.
    message_id: Option<i64>,
    lane: Lane,
    /// What the card says when the wait ends without a press — or, `#2814`, when a press could
    /// not be shown on the card and the run therefore refused the call.
    expired: String,
    /// Set once the wait ended on its own terms — a press, which rewrites the card itself.
    settled: bool,
}

impl Drop for PendingGate {
    fn drop(&mut self) {
        cards()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.token);
        if self.settled {
            return;
        }
        let Some(message_id) = self.message_id else {
            return;
        };
        // A cancelled run may be dropped outside a runtime; the entry is the half that matters.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let lane = self.lane.clone();
        let expired = self.expired.clone();
        // `#1772`: tracked, not fired and forgotten. `Handle::spawn` gives back the join handle, and
        // the lane's shutdown waits on it — a process that exits with this edit in flight leaves the
        // card on screen with live buttons that the next process answers as stale.
        let edit = handle.spawn(async move {
            let _ = edit_message_text(
                &lane.client,
                &lane.api_base,
                &lane.token,
                lane.chat_id,
                message_id,
                Reply::redraw(&expired, &no_keyboard()),
                lane.timeout,
            )
            .await;
        });
        let mut edits = gate_edits().lock().unwrap_or_else(|e| e.into_inner());
        edits.retain(|(_, edit)| !edit.is_finished());
        edits.push((tokio::runtime::Handle::current().id(), edit));
    }
}

/// The gate-card edits a dropped run still owes the chat (`#1772`), filed by the runtime that
/// spawned them.
///
/// `PendingGate::drop` cannot await — it runs on whatever task dropped the gate, and often on the
/// way out of the process. The join handles are kept here so the lane's shutdown can wait for them
/// before the binary swaps itself; finished ones are pruned as the next is filed, so a long-lived
/// gateway does not collect them.
///
/// **The runtime id is the scope, not decoration.** A process can host more than one runtime — the
/// gateway does in tests, one per `#[tokio::test]`, in parallel — and a drain that took every
/// handle would wait on another test's edits, or find the list non-empty straight after draining
/// it because a neighbour filed one in between. That is exactly how
/// `a_dropped_gate_card_edit_is_waited_for_by_the_shutdown` failed on a loaded runner: nothing was
/// wrong with the shutdown, the registry was shared.
/// One filed edit: the runtime that owns it, and the task rewriting the card.
type GateEdit = (tokio::runtime::Id, tokio::task::JoinHandle<()>);

fn gate_edits() -> &'static std::sync::Mutex<Vec<GateEdit>> {
    static EDITS: std::sync::OnceLock<std::sync::Mutex<Vec<GateEdit>>> = std::sync::OnceLock::new();
    EDITS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// How many card edits this runtime still owes — the number a shutdown is about to wait for.
#[cfg(test)]
fn pending_gate_edits() -> usize {
    let Ok(owner) = tokio::runtime::Handle::try_current() else {
        return 0;
    };
    let owner = owner.id();
    let mut edits = gate_edits().lock().unwrap_or_else(|e| e.into_inner());
    edits.retain(|(_, edit)| !edit.is_finished());
    edits.iter().filter(|(id, _)| *id == owner).count()
}

/// Wait for every card edit a cancelled run started (`#1772`), two seconds each — this runtime's
/// edits only, so a neighbour's are neither waited on nor credited to this shutdown.
async fn drain_gate_edits() {
    let Ok(owner) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let owner = owner.id();
    let waiting: Vec<tokio::task::JoinHandle<()>> = {
        let mut edits = gate_edits().lock().unwrap_or_else(|e| e.into_inner());
        let (mine, rest): (Vec<_>, Vec<_>) = edits.drain(..).partition(|(id, _)| *id == owner);
        // A neighbour's finished handle is not worth keeping; an unfinished one is its shutdown's
        // to wait for, not ours.
        *edits = rest
            .into_iter()
            .filter(|(_, edit)| !edit.is_finished())
            .collect();
        mine.into_iter().map(|(_, edit)| edit).collect()
    };
    for edit in waiting {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), edit).await;
    }
}

impl Lane {
    /// Draw a card whose button `i` means `done[i]`, and wait for the press.
    ///
    /// `None` is "nobody pressed": the deadline passed, the card stopped being live in the same
    /// breath — a press after this point must not answer a question the run has given up on — and
    /// the card is rewritten to say so.
    /// `inline` puts every choice on one row — a yes/no/a-dozen-times question reads as one
    /// decision, while a list of model names has to stay one per row to be legible.
    /// `html` says the words are already Telegram HTML (`#2413`), which is the approval card and
    /// not the question card: a question is the model's and the person's words, escaped Markdown.
    async fn gate(
        &self,
        text: &str,
        labels: &[String],
        done: &[String],
        expired: &str,
        inline: bool,
        html: bool,
    ) -> Option<usize> {
        let token = card_token()?;
        let buttons: Vec<(String, String)> = labels
            .iter()
            .enumerate()
            .map(|(i, label)| (label.clone(), format!("{token}:{i}")))
            .collect();
        // `#1522`: a card is one message (`#1293`), and a question the person cannot see is a
        // question that was never asked — `sendMessage` answers 400 to a body past 4096 units, a
        // 400 is not retried, and this returned `None`, which reads as "nobody answered" and
        // denies the call. The command list in an approval card is as long as the command is.
        let body = clip_card(text, TELEGRAM_MAX_MESSAGE_CHARS);
        let (tx, rx) = tokio::sync::oneshot::channel::<usize>();
        // `#1140`: everything from here to the answer is owned by one guard, so a cancelled run
        // cannot leave a live card behind.
        let mut card = PendingGate {
            token: token.clone(),
            message_id: None,
            lane: self.clone(),
            expired: expired.to_string(),
            settled: false,
        };
        remember(
            &token,
            PendingCard {
                bot: self.bot.clone(),
                kind: CardKind::Gate {
                    done: done.to_vec(),
                    reply: Some(tx),
                },
            },
        );
        let markup = if inline {
            keyboard_rows(std::slice::from_ref(&buttons))
        } else {
            keyboard(&buttons)
        };
        let sent = send_message(
            &self.client,
            &self.api_base,
            &self.token,
            self.chat_id,
            if html {
                Reply::card_html(&body, None, self.thread, &markup)
            } else {
                Reply::card(&body, None, self.thread, &markup)
            },
            self.timeout,
        )
        .await;
        let message_id = match sent {
            // A refused send leaves on the guard's way out, with no message to paint.
            Ok(id) => id,
            Err(_) => return None,
        };
        card.message_id = Some(message_id);
        match tokio::time::timeout(self.gate, rx).await {
            Ok(Ok(index)) => {
                // The press has already taken the entry and is rewriting the card itself.
                card.settled = true;
                Some(index)
            }
            // `#2814`: the sender was dropped without an answer, which is a press that *was* made
            // and a card that refused the edit (`deliver_press` skips `after` when the edit
            // fails, dropping the sender with it). The fail-closed denial this returns is the
            // right answer — nobody saw the choice land, so the call must not run — but the
            // sentence the guard paints is not: "nobody answered" blames the person who pressed.
            Ok(Err(_)) => {
                card.expired = "⌛ the press could not be shown on the card, so the call was \
                                refused"
                    .to_string();
                None
            }
            // The deadline, and a cancelled run, land here together: the guard writes the expiry.
            _ => None,
        }
    }
}

/// `text` at most `n` characters on one line: a card is read on a phone, and a tool's arguments
/// run to paragraphs.
fn clip(text: &str, n: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

/// Tell the chat that something is happening (`#1095`). Best effort: a refused typing action is
/// not a reason to fail a turn.
async fn send_chat_action(lane: &Lane) -> Result<(), String> {
    #[derive(Serialize)]
    struct Payload {
        chat_id: i64,
        action: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        message_thread_id: Option<i64>,
    }
    let url = format!("{}/bot{}/sendChatAction", lane.api_base, lane.token);
    let sent = lane
        .client
        .post(&url)
        .timeout(lane.timeout)
        .json(&Payload {
            chat_id: lane.chat_id,
            action: "typing",
            message_thread_id: lane.thread,
        })
        .send()
        .await
        .map_err(|e| sanitize(&e.without_url().to_string(), &lane.token))?;
    let status = sent.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("sendChatAction answered HTTP {}", status.as_u16()))
    }
}

/// `#2407`: a secret prompt waiting for a plain-text reply in one chat. The channel takes the next
/// message from that chat as the answer, deletes both the reply and the prompt, and never files
/// either as a turn or in the transcript.
type PendingSecrets = std::sync::Mutex<std::collections::HashMap<(String, i64), SecretWaiter>>;

/// One open secret prompt: where the answer goes, which message a reply must quote, and a
/// generation so a guard only removes the entry it inserted.
struct SecretWaiter {
    tx: tokio::sync::oneshot::Sender<String>,
    prompt_message: i64,
    generation: u64,
    /// `#3166`: user id of the requester; required to match in non-DM chats.
    requester: Option<i64>,
}

/// Whether `message` is the answer to an open secret prompt in `bot`'s chat.
///
/// `#2407`: a pending secret prompt takes a text reply in its chat — only a message quoting the
/// prompt (or any plain text in the bot's own DM), never a command, a photo or another person's
/// message in a group.
///
/// `#2815`: and only once the prompt has actually been posted. The waiter is in the map *before*
/// `send_message` is awaited — that is what stops a second `ask_secret` in the same chat opening
/// on top of the first — so for the length of that round trip `prompt_message` is still `0` and
/// there is nothing in the chat to reply to. A DM takes any plain text as the secret, so a message
/// sent in that window was swallowed as the password and deleted, the person never having seen a
/// prompt.
///
/// Pulled out of the poll loop so this question has one answer and a test can drive it: the loop
/// carries the message, not the decision.
fn answers_open_secret(entry: &SecretWaiter, message: &TelegramMessage) -> bool {
    if entry.prompt_message == 0 {
        return false;
    }
    let text_only = message
        .text
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty() && !t.trim_start().starts_with('/'));
    if !text_only {
        return false;
    }
    if message.chat.is_dm() {
        return true;
    }
    let quotes_prompt = message
        .reply_to_message
        .as_ref()
        .is_some_and(|r| r.message_id == entry.prompt_message);
    // `#3166`: in group chats, require both quoting the prompt AND matching the requester's user id.
    let same_sender =
        entry.requester.is_some() && message.from.as_ref().and_then(|u| u.id) == entry.requester;
    quotes_prompt && same_sender
}

fn pending_secrets() -> &'static PendingSecrets {
    static MAP: std::sync::OnceLock<PendingSecrets> = std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn next_secret_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A secret prompt's prompt message, deleted when the wait ends however it ends.
struct SecretPrompt {
    key: (String, i64),
    generation: u64,
    message_id: Option<i64>,
    lane: Lane,
}

impl Drop for SecretPrompt {
    fn drop(&mut self) {
        let mut map = pending_secrets().lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&self.key)
            .is_some_and(|entry| entry.generation == self.generation)
        {
            map.remove(&self.key);
        }
        drop(map);
        let Some(message_id) = self.message_id else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let lane = self.lane.clone();
        handle.spawn(async move {
            let _ = delete_message(
                &lane.client,
                &lane.api_base,
                &lane.token,
                lane.chat_id,
                message_id,
                lane.timeout,
            )
            .await;
        });
    }
}

/// The two gates on a chat lane (`#1095`): a card with buttons, and a wait for the press.
struct TelegramApprover {
    lane: Lane,
    /// The session whose transcript this turn extends (`#1095`). A standing grant is keyed by the
    /// conversation, not by this (`#1145`); the id is what the log and `last` name.
    session: String,
    /// Which card a person last answered, as `(session, tool)`. A bare bool could not tell two
    /// cards in one turn apart: one lane's timeout wrote `false` under another lane's yes, and the
    /// log recorded a person's decision as the clock's — the very confusion `#848` was about. The
    /// key makes the answer belong to the question.
    last: std::sync::Mutex<Option<(String, String)>>,
    /// `#2272`: `[gateway] tool_display` — how much of the call the card carries. `full` hands the
    /// arguments over whole and lets [`Lane::gate`] clip the message at the API's ceiling, instead
    /// of stopping at 400 units in the middle of a command the person is deciding on; `hidden`
    /// draws none, the same calls the progress block silences. A group draws none either way.
    display: eclipse_core::config::ToolDisplay,
}

/// Remember that this card was answered by a person, and which card it was.
fn note(last: &std::sync::Mutex<Option<(String, String)>>, session: &str, call: &Pending) {
    *last.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((session.to_string(), call.tool.clone()));
}

#[async_trait::async_trait]
impl Approver for TelegramApprover {
    /// `#1095`: the gate is a card. `Allow` runs the call in this turn, `Deny` refuses it with a
    /// reason the model can read, and a card nobody answers refuses it too — fail-closed, but said
    /// in the chat rather than decided silently.
    async fn decide(&self, call: &Pending) -> Decision {
        // A standing yes from earlier in this conversation: the person already answered this
        // question, and asking it again on every call of a long task is how a card becomes
        // something to dismiss without reading (`#1095`).
        if chat_granted(&self.lane.bot, self.lane.chat_id, &call.tool) {
            note(&self.last, &self.session, call);
            return Decision::Allow;
        }
        // `#1095`, `#1670`, `#1771`: the card names the call and what it touches. A tool's arguments
        // are a command line — a path, a flag, sometimes a credential on one — and this card is
        // sent with `Markdown`, so they appear in a DM, where the person who asked is the only
        // reader, and are left out of a group, where the whole conversation would see them.
        //
        // `#2272`: and how much of them is `[gateway] tool_display`'s answer, like the progress
        // block's. `full` carries the whole call — `Lane::gate` clips the message at the Bot API's
        // ceiling, which is the guard that keeps a card sendable — while `folded` keeps the 400
        // units a phone can read and `hidden` draws none of them.
        let args = match (self.display, self.lane.dm) {
            (eclipse_core::config::ToolDisplay::Hidden, _) | (_, false) => String::new(),
            (eclipse_core::config::ToolDisplay::Full, true) => call.args.clone(),
            (eclipse_core::config::ToolDisplay::Folded, true) => clip(&call.args, 400),
        };
        // `#2413`: the card is drawn the way the progress block's tool cards are — a bold title, the
        // arguments in a `<pre>` block, and only the summary lines neither already says. The
        // question card (`ask`) stays Markdown: its words are not ours to shape.
        let text = gate_card_html(
            eclipse_core::tools::icon(&call.tool),
            &call.tool,
            &call.summary,
            &args,
        );
        let labels = [
            "✅ Allow".to_string(),
            "🟢 Allow for this session".to_string(),
            "⛔ Deny".to_string(),
        ];
        let done = [
            "✅ allowed — running it".to_string(),
            format!(
                "🟢 allowed — `{}` will not ask again this session",
                call.tool
            ),
            "⛔ denied".to_string(),
        ];
        match self
            .lane
            .gate(
                &text,
                &labels,
                &done,
                "⌛ expired — nobody answered, so the call was refused",
                // One decision, one row: short labels, and a refusal beside the yes is what
                // makes it a choice rather than a wall.
                true,
                true,
            )
            .await
        {
            Some(0) => {
                note(&self.last, &self.session, call);
                Decision::Allow
            }
            Some(1) => {
                grant_for_chat(&self.lane.bot, self.lane.chat_id, &call.tool);
                note(&self.last, &self.session, call);
                Decision::Allow
            }
            Some(_) => {
                note(&self.last, &self.session, call);
                Decision::Deny("you refused this call in the chat".to_string())
            }
            None => {
                self.last.lock().unwrap_or_else(|e| e.into_inner()).take();
                Decision::Deny(
                    "nobody answered the approval card in the chat, so this call was not run — \
                     ask again if it is still wanted"
                        .to_string(),
                )
            }
        }
    }

    /// Who gave the verdict: the person who pressed, or the lane's clock (`#1095`, `#848`).
    async fn answer(&self, call: &Pending) -> eclipse_core::approvals::Answered {
        let decision = self.decide(call).await;
        let mine = (self.session.clone(), call.tool.clone());
        let by = if *self.last.lock().unwrap_or_else(|e| e.into_inner()) == Some(mine) {
            Decider::User
        } else {
            Decider::Policy
        };
        eclipse_core::approvals::Answered { decision, by }
    }

    /// A card is a person, so a judge wrapped around this gate has somewhere to escalate to.
    fn can_ask(&self) -> bool {
        true
    }

    /// `#1607`: `🟢 Allow for this session` is the person's own answer, so it is asked *above* the
    /// judge. It was only checked inside `decide`, which the judge reaches after a ruling — the
    /// grant stopped the card and not the ruling, so a tool the chat had allowed could still be
    /// denied by a model on the next call.
    fn allowed(&self, tool: &str) -> bool {
        chat_granted(&self.lane.bot, self.lane.chat_id, tool)
    }

    /// `#1095`: the question tool's menu, as one button per option. A `multi` question is
    /// answered with one label — the chat has no way to collect several presses before the run
    /// moves on — and the card says so rather than pretending to be a checklist.
    async fn ask(&self, asked: &eclipse_core::question::Asked) -> eclipse_core::question::Answer {
        use eclipse_core::question::Answer;
        // A number per option: the card is a menu, and a menu without numbers reads like a
        // list of links (`#1095`).
        const NUMBERS: [&str; 10] = ["1️⃣", "2️⃣", "3️⃣", "4️⃣", "5️⃣", "6️⃣", "7️⃣", "8️⃣", "9️⃣", "🔟"];
        let mut labels: Vec<String> = asked
            .options
            .iter()
            .enumerate()
            .map(|(i, o)| format!("{} {}", NUMBERS.get(i).copied().unwrap_or("▫️"), o.label))
            .collect();
        labels.push("🚫 Decline".to_string());
        let mut done: Vec<String> = asked
            .options
            .iter()
            .map(|o| format!("chosen: {}", o.label))
            .collect();
        done.push("🚫 declined".to_string());
        let text = format!(
            "❓ {}\n\n{}{} option(s)",
            asked.question,
            if asked.multi {
                "this question allows more than one answer; this pick is one of them\n"
            } else {
                ""
            },
            asked.options.len()
        );
        match self
            .lane
            .gate(
                &text,
                &labels,
                &done,
                "⌛ expired — nobody answered",
                false,
                false,
            )
            .await
        {
            Some(i) if i < asked.options.len() => {
                Answer::answered([asked.options[i].label.clone()])
            }
            Some(_) => Answer::Declined("you declined to choose in the chat".to_string()),
            None => Answer::Declined(
                "nobody answered the question in the chat — proceed on a stated assumption and \
                 name it, or stop and say what you need"
                    .to_string(),
            ),
        }
    }

    /// `#2407`: post a prompt and take the chat's next message as the secret. Both the reply and
    /// the prompt are deleted; neither reaches the transcript, the store or a tool result.
    async fn ask_secret(
        &self,
        asked: &eclipse_core::question::SecretAsked,
    ) -> eclipse_core::question::SecretAnswer {
        use eclipse_core::question::SecretAnswer;
        let key = (self.lane.bot.clone(), self.lane.chat_id);
        let generation = next_secret_generation();
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut map = pending_secrets().lock().unwrap_or_else(|e| e.into_inner());
            if map.contains_key(&key) {
                // Another prompt is open in this chat: overwriting it would orphan its waiter
                // and make the next reply a model turn.
                return SecretAnswer::Declined(
                    "another secret prompt is already open in this chat".to_string(),
                );
            }
            map.insert(
                key.clone(),
                SecretWaiter {
                    tx,
                    prompt_message: 0,
                    generation,
                    requester: self.lane.requester,
                },
            );
        }
        let text = format!(
            "\u{1f512} {}\nReply to this message with the secret. It is used for this call only \
             and never saved; the message and this prompt are deleted after.",
            asked.summary()
        );
        let sent = send_message(
            &self.lane.client,
            &self.lane.api_base,
            &self.lane.token,
            self.lane.chat_id,
            Reply::answer(&text, None, self.lane.thread),
            self.lane.timeout,
        )
        .await;
        let Ok(message_id) = sent else {
            let mut map = pending_secrets().lock().unwrap_or_else(|e| e.into_inner());
            if map
                .get(&key)
                .is_some_and(|entry| entry.generation == generation)
            {
                map.remove(&key);
            }
            return SecretAnswer::Declined(
                "could not post the secret prompt in the chat".to_string(),
            );
        };
        if let Ok(mut map) = pending_secrets().lock() {
            if let Some(entry) = map.get_mut(&key) {
                if entry.generation == generation {
                    entry.prompt_message = message_id;
                }
            }
        }
        let mut prompt = SecretPrompt {
            key,
            generation,
            message_id: Some(message_id),
            lane: self.lane.clone(),
        };
        let outcome = match tokio::time::timeout(self.lane.gate, rx).await {
            Ok(Ok(secret)) if !secret.is_empty() => SecretAnswer::Answered(secret),
            Ok(Ok(_)) => SecretAnswer::Declined("the reply was empty".to_string()),
            Ok(Err(_)) => SecretAnswer::Deferred,
            Err(_) => SecretAnswer::Declined(format!(
                "no secret arrived in the chat within {} s",
                self.lane.gate.as_secs()
            )),
        };
        // Take the prompt down whether it was answered, declined or timed out.
        if let Some(id) = prompt.message_id.take() {
            let _ = delete_message(
                &self.lane.client,
                &self.lane.api_base,
                &self.lane.token,
                self.lane.chat_id,
                id,
                self.lane.timeout,
            )
            .await;
        }
        drop(prompt);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use eclipse_core::config::{BotConfig, Policy};
    use eclipse_core::error::Result as CoreResult;
    use eclipse_core::message::Message;
    use eclipse_core::provider::ChatProvider;
    use eclipse_core::runtime::Agent;
    use eclipse_core::session::SessionStore;
    use eclipse_core::tools::{Tool, ToolError, ToolRegistry, ToolSpec};
    use eclipse_web::app::AppState;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    const WEB_TOKEN: &str = "0123456789abcdef0123456789abcdef";

    /// A provider that echoes a bot's name and the last user message, counting calls.
    struct NamedEcho {
        name: String,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ChatProvider for NamedEcho {
        async fn chat(&self, messages: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let last_user = messages
                .iter()
                .rev()
                .find(|m| m.role == eclipse_core::message::Role::User)
                .and_then(|m| m.content.as_deref())
                .unwrap_or("");
            Ok(Message::assistant(format!("{}: {last_user}", self.name)))
        }
    }

    struct Canned;

    #[async_trait]
    impl ChatProvider for Canned {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            Ok(Message::assistant("dashboard reply"))
        }
    }

    /// A provider that answers with exactly one sentence (`#2274`): `NamedEcho` always prefixes
    /// its name, and a reply whose only content is a `MEDIA:` line has no room for a prefix.
    struct Says(String);

    #[async_trait]
    impl ChatProvider for Says {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            Ok(Message::assistant(self.0.clone()))
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedSend {
        chat_id: i64,
        text: String,
        thread: Option<i64>,
        /// The message this one quoted, when it quoted one (`#2136`): a retry that drops a
        /// deleted `reply_to` has to be distinguishable from one that keeps it.
        reply_to: Option<i64>,
        parse_mode: Option<String>,
        /// The keyboard under the message, when it was a card.
        markup: Option<serde_json::Value>,
    }

    /// `#1095`: a bot added to a group it may not answer says exactly that, and the id to add.
    #[test]
    fn a_membership_change_is_named_with_the_chat_id_to_allow() {
        let added = membership_note(12_345, Some("Family chat"), "", "member", false);
        assert!(added.contains("Family chat (12345)"), "{added}");
        assert!(added.contains("not in `allowed_chats`"), "{added}");
        assert!(
            added.contains("add 12345 there"),
            "the id is the actionable half: {added}"
        );

        let fine = membership_note(12_345, Some("Family chat"), "", "member", true);
        assert!(
            fine.contains("answered") && !fine.contains("allowed_chats"),
            "{fine}"
        );

        let removed = membership_note(-1001, None, "member", "kicked", false);
        assert!(
            removed.contains("-1001") && removed.contains("kicked"),
            "{removed}"
        );
        assert!(
            !removed.contains("allowed_chats"),
            "a removal is not an allowlist problem: {removed}"
        );

        let demoted = membership_note(7, None, "administrator", "member", true);
        assert!(demoted.contains("now member"), "{demoted}");
    }

    /// The update has to deserialize: a subscription that parses to nothing is the failure this
    /// slice exists to fix, and the Bot API's shape is the one thing a stub can be wrong about.
    #[test]
    fn a_membership_update_deserializes_and_is_not_a_message() {
        let update: Update = serde_json::from_str(
            r#"{"update_id":9,"my_chat_member":{"chat":{"id":-1001234567890,"title":"Ops","type":"supergroup"},
                "from":{"id":5,"is_bot":false,"first_name":"Max"},
                "date":1765000000,"old_chat_member":{"status":"left","user":{"id":1,"is_bot":true}},
                "new_chat_member":{"status":"member","user":{"id":1,"is_bot":true}}}}"#,
        )
        .expect("the Bot API's my_chat_member shape");
        let member = update.my_chat_member.expect("the membership is carried");
        assert_eq!(member.chat.id, -1001234567890);
        assert_eq!(member.chat.title.as_deref(), Some("Ops"));
        assert_eq!(member.old_chat_member.unwrap().status, "left");
        assert_eq!(member.new_chat_member.unwrap().status, "member");
        assert!(
            update.message.is_none(),
            "a membership change is not a prompt"
        );
    }

    /// Minimal loopback Telegram Bot API stub: serves queued `getUpdates` batches and records
    /// every `sendMessage` payload.
    struct FakeTelegram {
        base_url: String,
        sent: Arc<Mutex<Vec<RecordedSend>>>,
        offsets: Arc<Mutex<Vec<Option<i64>>>>,
        /// Every `answerCallbackQuery` this stub was handed, by query id.
        answered: Arc<Mutex<Vec<String>>>,
        /// When set, the next `sendMessage` carrying `parse_mode` is refused the way Telegram
        /// refuses unbalanced markdown.
        reject_markdown: Arc<AtomicBool>,
        /// When set, the next `sendMessage` that quotes a message is refused the way Telegram
        /// refuses a quote whose message was deleted (`#2136`).
        reject_reply: Arc<AtomicBool>,
        /// Every `editMessageText`, as `(message_id, text)` — a press that rewrites its card.
        edited: Arc<Mutex<Vec<(i64, String)>>>,
        /// The command names the lane published with `setMyCommands`.
        published: Arc<Mutex<Vec<String>>>,
        /// Every `setMessageReaction` the lane **asked for**, as `(message_id, emoji, is_big)` in
        /// order (`#1487`). Asked for, not accepted: a refused one is recorded too, because "how
        /// many calls did this cost" is the question the muting rule answers.
        reactions: Arc<Mutex<Vec<(i64, String, bool)>>>,
        /// Methods a test has asked to refuse with a 400 — a message deleted under the turn, or a
        /// bot without the right. Unlike `throttle` this is not retried by the lane.
        refuse: Arc<Mutex<Vec<String>>>,
        /// How many replies have gone out, as a value a test can *await* (`#1176`): the count is
        /// what those tests assert, but polling a number inside a window is what made them fail on
        /// a loaded runner with nothing wrong in the lane.
        sent_count: Arc<tokio::sync::watch::Sender<usize>>,
        /// Every upload, as `(method, file name)` — what a reply handed over (`#1095`).
        uploaded: Arc<Mutex<Vec<(String, String)>>>,
        /// Every `deleteMessage`, by id — how a closed card leaves the chat (`#1095`).
        deleted: Arc<Mutex<Vec<i64>>>,
        /// What `/getFile` and the download answer: the bytes a message carried.
        served: Arc<Mutex<Vec<u8>>>,
        /// The batches `getUpdates` still has to hand out, so a test can make an update
        /// arrive after it has read what the first one produced.
        queue: Arc<Mutex<VecDeque<serde_json::Value>>>,
        /// A gate the test can hold the file download open with (`#1138`), so "the lane got on
        /// with something else first" is a fact rather than a race.
        held_download: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
        /// How many times `/file/bot` was asked for bytes (`#1139`): zero proves a file was
        /// refused before it was fetched.
        downloads: Arc<AtomicUsize>,
        /// A gate a test can hold `deleteMessage` open with (`#1143`): the press cannot finish
        /// until the test says so.
        held_delete: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
        /// A gate a test can hold the *closing* mark open with (`#1505`): the answer must not wait
        /// for the stage that only says the turn is over.
        held_reaction: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
        /// Methods a test has asked to refuse with a 429 once (`#1143`), by method name.
        throttle: Arc<Mutex<HashMap<String, usize>>>,
    }

    impl FakeTelegram {
        async fn start(batches: Vec<serde_json::Value>) -> Self {
            let queue = Arc::new(Mutex::new(VecDeque::from(batches)));
            let sent = Arc::new(Mutex::new(Vec::<RecordedSend>::new()));
            // `#1176`: the same count as a value a test can wait on. `send` keeps the latest one,
            // so a waiter that arrives late still sees it.
            let sent_count = Arc::new(tokio::sync::watch::channel(0usize).0);
            let offsets = Arc::new(Mutex::new(Vec::<Option<i64>>::new()));
            let answered = Arc::new(Mutex::new(Vec::<String>::new()));
            let reject_markdown = Arc::new(AtomicBool::new(false));
            let reject_reply = Arc::new(AtomicBool::new(false));
            let edited = Arc::new(Mutex::new(Vec::<(i64, String)>::new()));
            let published = Arc::new(Mutex::new(Vec::<String>::new()));
            let reactions = Arc::new(Mutex::new(Vec::<(i64, String, bool)>::new()));
            let refuse = Arc::new(Mutex::new(Vec::<String>::new()));
            let uploaded = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
            let deleted = Arc::new(Mutex::new(Vec::<i64>::new()));
            let served = Arc::new(Mutex::new(Vec::<u8>::new()));
            let held_download: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>> =
                Arc::new(Mutex::new(None));
            let downloads = Arc::new(AtomicUsize::new(0));
            let held_delete: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>> =
                Arc::new(Mutex::new(None));
            let held_reaction: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>> =
                Arc::new(Mutex::new(None));
            let throttle = Arc::new(Mutex::new(HashMap::<String, usize>::new()));

            let q = Arc::clone(&queue);
            let s = Arc::clone(&sent);
            let notice = Arc::clone(&sent_count);
            let o = Arc::clone(&offsets);
            let a = Arc::clone(&answered);
            let rej = Arc::clone(&reject_markdown);
            let rej_reply = Arc::clone(&reject_reply);
            let e = Arc::clone(&edited);
            let pubd = Arc::clone(&published);
            let reacted = Arc::clone(&reactions);
            let refuse_list = Arc::clone(&refuse);
            let upd = Arc::clone(&uploaded);
            let del = Arc::clone(&deleted);
            let srv = Arc::clone(&served);
            let hold_dl = Arc::clone(&held_download);
            let fetched = Arc::clone(&downloads);
            let hold_del = Arc::clone(&held_delete);
            let hold_react = Arc::clone(&held_reaction);
            let thr = Arc::clone(&throttle);
            // The stub answers on a thread and a runtime of its own (`#1138`). A test that holds
            // one route open and then joins the lane blocks its *own* runtime in the join; a stub
            // served from that runtime could then never finish the held response, and the lane
            // and the test would wait on each other for ever.
            let (bound, addr) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(listener) => listener,
                    Err(_) => return,
                };
                let _ = bound.send(listener.local_addr().expect("a bound port"));
                while let Ok((mut sock, _)) = listener.accept().await {
                    let q = Arc::clone(&q);
                    let s = Arc::clone(&s);
                    let notice = Arc::clone(&notice);
                    let o = Arc::clone(&o);
                    let a = Arc::clone(&a);
                    let rej = Arc::clone(&rej);
                    let rej_reply = Arc::clone(&rej_reply);
                    let e = Arc::clone(&e);
                    let pubd = Arc::clone(&pubd);
                    let reacted = Arc::clone(&reacted);
                    let refused = Arc::clone(&refuse_list);
                    let upd = Arc::clone(&upd);
                    let del = Arc::clone(&del);
                    let srv = Arc::clone(&srv);
                    let hold_dl = Arc::clone(&hold_dl);
                    let fetched = Arc::clone(&fetched);
                    let hold_del = Arc::clone(&hold_del);
                    let hold_react = Arc::clone(&hold_react);
                    let thr = Arc::clone(&thr);
                    tokio::spawn(async move {
                        let req = read_http_request(&mut sock).await;
                        let first_line = req.lines().next().unwrap_or("");
                        let path = first_line.split_whitespace().nth(1).unwrap_or("");
                        // `#1143`: a method the test has asked to refuse answers 429 with
                        // `retry-after: 1`, so the retry policy is proved rather than assumed.
                        let method = path
                            .split('?')
                            .next()
                            .unwrap_or("")
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_string();
                        let throttled = {
                            let mut left = thr.lock().unwrap();
                            match left.get_mut(&method) {
                                Some(left) if *left > 0 => {
                                    *left -= 1;
                                    true
                                }
                                _ => false,
                            }
                        };
                        // A download is bytes; every other answer is JSON. The two cannot share
                        // one `String`, and a JPEG that went through `from_utf8_lossy` is not a
                        // JPEG — which is exactly what `ImagePart` catches.
                        let mut raw: Option<Vec<u8>> = None;
                        let (status, body) = if throttled {
                            (
                                "429 Too Many Requests",
                                r#"{"ok":false,"description":"Too Many Requests: retry after 1"}"#
                                    .to_string(),
                            )
                        } else if path.contains("/getUpdates") {
                            let offset = path.split_once('?').and_then(|(_, qs)| {
                                qs.split('&').find_map(|pair| {
                                    pair.strip_prefix("offset=")
                                        .and_then(|v| v.parse::<i64>().ok())
                                })
                            });
                            o.lock().unwrap().push(offset);
                            // `#1130`: an update is redelivered until the client asks past it,
                            // which is what real Telegram does with `offset`. Popping the batch as
                            // soon as it was served lost it for good whenever the *response*
                            // never arrived — the lane's poll ceiling is 250 ms, shorter than a
                            // loaded runner takes to schedule a task, so one wedged poll ate an
                            // update and the test waited five seconds for a reply that could not
                            // come. Nothing is popped here; the offset is the ack.
                            let batch = {
                                let mut pending = q.lock().unwrap();
                                while let Some(front) = pending.front() {
                                    let acked = match (offset, front.as_array()) {
                                        (Some(offset), Some(updates)) => match updates.last() {
                                            None => true,
                                            Some(last) => last["update_id"]
                                                .as_i64()
                                                .map(|id| id < offset)
                                                .unwrap_or(false),
                                        },
                                        _ => false,
                                    };
                                    if !acked {
                                        break;
                                    }
                                    pending.pop_front();
                                }
                                pending
                                    .front()
                                    .cloned()
                                    .unwrap_or_else(|| serde_json::json!([]))
                            };
                            (
                                "200 OK",
                                serde_json::json!({ "ok": true, "result": batch }).to_string(),
                            )
                        } else if path.contains("/sendMessage") {
                            let raw_body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                            let ok = r#"{"ok":true,"result":{"message_id":99}}"#.to_string();
                            match serde_json::from_str::<serde_json::Value>(raw_body) {
                                Ok(v) => {
                                    let turned_down = refused
                                        .lock()
                                        .unwrap()
                                        .iter()
                                        .any(|m| m == "sendMessage");
                                    let parse_mode = v["parse_mode"].as_str().map(str::to_string);
                                    let quotes = v["reply_to_message_id"].is_i64();
                                    let markup =
                                        v.get("reply_markup").filter(|m| !m.is_null()).cloned();
                                    // `#1522`: the ceiling, the way Telegram enforces it — a body
                                    // past 4096 UTF-16 units is a 400 the lane does not retry, so a
                                    // card that went out whole never went out at all.
                                    let units =
                                        v["text"].as_str().unwrap_or("").encode_utf16().count();
                                    if units > TELEGRAM_MAX_MESSAGE_CHARS {
                                        (
                                            "400 Bad Request",
                                            format!(
                                                "{{\"ok\":false,\"description\":\"Bad Request: \
                                                 message is too long ({units})\"}}"
                                            ),
                                        )
                                    } else if turned_down {
                                        // `#1773`: a message this bot may not send to this chat —
                                        // the chat is gone, the bot was removed.
                                        (
                                            "400 Bad Request",
                                            r#"{"ok":false,"description":"Bad Request: chat not found"}"#
                                                .to_string(),
                                        )
                                    } else if quotes && rej_reply.swap(false, Ordering::SeqCst) {
                                        // `#2136`: the message the person answered was deleted
                                        // before the answer went out.
                                        (
                                            "400 Bad Request",
                                            r#"{"ok":false,"description":"Bad Request: message to be replied not found"}"#
                                                .to_string(),
                                        )
                                    } else if parse_mode.is_some() && rej.swap(false, Ordering::SeqCst)
                                    {
                                        // Telegram's own answer to unbalanced markdown.
                                        (
                                            "400 Bad Request",
                                            r#"{"ok":false,"description":"Bad Request: can't parse entities"}"#
                                                .to_string(),
                                        )
                                    } else {
                                        let len = {
                                            let mut sent = s.lock().unwrap();
                                            sent.push(RecordedSend {
                                                chat_id: v["chat_id"].as_i64().unwrap_or(0),
                                                text: v["text"].as_str().unwrap_or("").to_string(),
                                                thread: v["message_thread_id"].as_i64(),
                                                reply_to: v["reply_to_message_id"].as_i64(),
                                                parse_mode,
                                                markup,
                                            });
                                            sent.len()
                                        };
                                        let _ = notice.send(len);
                                        ("200 OK", ok)
                                    }
                                }
                                Err(_) => ("200 OK", ok),
                            }
                        } else if path.contains("/deleteMessage") {
                            // `#1143`: a test can hold the delete open, so "the press was
                            // acknowledged first" is provable instead of a race.
                            let held = hold_del.lock().unwrap().clone();
                            if let Some(sem) = held {
                                let _ = sem.acquire().await;
                            }
                            if let Some(id) = req.split("\"message_id\":").nth(1).and_then(|rest| {
                                let digits: String = rest
                                    .trim_start()
                                    .chars()
                                    .take_while(char::is_ascii_digit)
                                    .collect();
                                digits.parse::<i64>().ok()
                            }) {
                                del.lock().unwrap().push(id);
                            }
                            ("200 OK", r#"{"ok":true,"result":true}"#.to_string())
                        } else if path.contains("/getFile") {
                            (
                                "200 OK",
                                r#"{"ok":true,"result":{"file_path":"in/b1.jpg"}}"#.to_string(),
                            )
                        } else if path.contains("/file/bot") {
                            // `#1138`: a test can hold the download open — the bytes are what a
                            // slow link delays, and the lane must not wait on them.
                            let held = hold_dl.lock().unwrap().clone();
                            if let Some(sem) = held {
                                let _ = sem.acquire().await;
                            }
                            fetched.fetch_add(1, Ordering::SeqCst);
                            raw = Some(srv.lock().unwrap().clone());
                            ("200 OK", String::new())
                        } else if path.contains("/sendDocument")
                            || path.contains("/sendPhoto")
                            || path.contains("/sendVoice")
                            || path.contains("/sendAudio")
                        {
                            let method = path.rsplit('/').next().unwrap_or("").to_string();
                            let name = req
                                .split("filename=\"")
                                .nth(1)
                                .and_then(|rest| rest.split('"').next())
                                .unwrap_or("")
                                .to_string();
                            upd.lock().unwrap().push((method, name));
                            (
                                "200 OK",
                                r#"{"ok":true,"result":{"message_id":99}}"#.to_string(),
                            )
                        } else if path.contains("/setMyCommands") {
                            let raw_body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw_body) {
                                let names: Vec<String> = v["commands"]
                                    .as_array()
                                    .map(|rows| {
                                        rows.iter()
                                            .filter_map(|r| {
                                                r["command"].as_str().map(str::to_string)
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                pubd.lock().unwrap().extend(names);
                            }
                            ("200 OK", r#"{"ok":true,"result":true}"#.to_string())
                        } else if path.contains("/setMessageReaction") {
                            // `#1487`: one glyph per call, recorded in order — a test reads the
                            // whole stage history and the one-slot rule from the same list.
                            let raw_body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw_body) {
                                let emoji = v["reaction"]
                                    .as_array()
                                    .and_then(|rows| rows.first())
                                    .and_then(|row| row["emoji"].as_str())
                                    .unwrap_or("")
                                    .to_string();
                                reacted.lock().unwrap().push((
                                    v["message_id"].as_i64().unwrap_or(0),
                                    emoji,
                                    v["is_big"].as_bool().unwrap_or(false),
                                ));
                            }
                            // `#1505`: a test can hold the *closing* mark open, so "the answer
                            // did not wait for the stage that only says the turn is over" is a
                            // fact and not a stopwatch. The first mark of a turn (⚡) is the one
                            // the lane is allowed to wait for: it precedes the download.
                            let held = hold_react.lock().unwrap().clone();
                            if let Some(sem) = held {
                                if reacted.lock().unwrap().len() >= 2 {
                                    let _ = sem.acquire().await;
                                }
                            }
                            let turned_down = refused
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|m| m == "setMessageReaction");
                            if turned_down {
                                (
                                    "400 Bad Request",
                                    r#"{"ok":false,"description":"Bad Request: message to react not found"}"#.to_string(),
                                )
                            } else {
                                ("200 OK", r#"{"ok":true,"result":true}"#.to_string())
                            }
                        } else if path.contains("/editMessageText") {
                            let raw_body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw_body) {
                                e.lock().unwrap().push((
                                    v["message_id"].as_i64().unwrap_or(0),
                                    v["text"].as_str().unwrap_or("").to_string(),
                                ));
                            }
                            // `#1666`: a card the bot may not rewrite — too old, deleted by hand,
                            // or a bot without the right in a group — is a 400, not a retry.
                            let turned_down = refused
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|m| m == "editMessageText");
                            if turned_down {
                                (
                                    "400 Bad Request",
                                    r#"{"ok":false,"description":"Bad Request: message can't be edited"}"#
                                        .to_string(),
                                )
                            } else {
                                ("200 OK", r#"{"ok":true,"result":{}}"#.to_string())
                            }
                        } else if path.contains("/audio/transcriptions") {
                            // `#1144`: what the route the config names answers, so a voice note
                            // proves which config it was read against.
                            (
                                "200 OK",
                                r#"{"text":"transcribed by the lane's own config"}"#.to_string(),
                            )
                        } else if path.contains("/models") {
                            // The provider endpoint the picker asks, served by the same stub:
                            // an OpenAI-shaped list is all `list_models_for` reads.
                            (
                                "200 OK",
                                serde_json::json!({ "data": [{ "id": "small" }, { "id": "big" }] })
                                    .to_string(),
                            )
                        } else if path.contains("/answerCallbackQuery") {
                            let raw_body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw_body) {
                                a.lock().unwrap().push(
                                    v["callback_query_id"].as_str().unwrap_or("").to_string(),
                                );
                            }
                            ("200 OK", r#"{"ok":true,"result":true}"#.to_string())
                        } else {
                            (
                                "200 OK",
                                r#"{"ok":false,"description":"unknown method"}"#.to_string(),
                            )
                        };
                        let (content_type, payload) = match raw {
                            Some(bytes) => ("application/octet-stream", bytes),
                            None => ("application/json", body.into_bytes()),
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n{}connection: close\r\n\r\n",
                            payload.len(),
                            if throttled { "retry-after: 1\r\n" } else { "" }
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&payload).await;
                    });
                }
                });
            });
            let addr = addr.recv().expect("the stub binds a port");

            Self {
                base_url: format!("http://{addr}"),
                sent,
                sent_count,
                offsets,
                answered,
                reject_markdown,
                reject_reply,
                edited,
                published,
                reactions,
                refuse,
                uploaded,
                deleted,
                served,
                queue,
                held_download,
                downloads,
                held_delete,
                held_reaction,
                throttle,
            }
        }

        /// Make `deleteMessage` wait until the test hands back a permit (`#1143`).
        fn hold_delete(&self) -> Arc<tokio::sync::Semaphore> {
            let sem = Arc::new(tokio::sync::Semaphore::new(0));
            *self.held_delete.lock().unwrap() = Some(Arc::clone(&sem));
            sem
        }

        /// Make the *second* `setMessageReaction` of a turn wait until the test hands back a
        /// permit (`#1505`). The first one is ⚡, which the lane may wait for; the second is the
        /// mark that says the turn is over, and the answer must not queue behind it.
        fn hold_closing_mark(&self) -> Arc<tokio::sync::Semaphore> {
            let sem = Arc::new(tokio::sync::Semaphore::new(0));
            *self.held_reaction.lock().unwrap() = Some(Arc::clone(&sem));
            sem
        }

        /// Refuse the next `times` calls of one method with a 429 (`#1143`).
        fn throttle_next(&self, method: &str, times: usize) {
            self.throttle
                .lock()
                .unwrap()
                .insert(method.to_string(), times);
        }

        /// Refuse every `setMessageReaction` with a 400, the way Telegram refuses a message that
        /// is no longer there (`#1487`). Not retried by the lane, unlike `throttle_next`.
        fn refuse_reactions(&self) {
            self.refuse_method("setMessageReaction");
        }

        /// Refuse every call of one method with a 400 (`#1666`): a card that may not be rewritten,
        /// a message that is no longer there. Not retried by the lane, unlike `throttle_next`.
        fn refuse_method(&self, method: &str) {
            self.refuse.lock().unwrap().push(method.to_string());
        }

        /// How many downloads the lane asked for (`#1139`).
        fn downloads(&self) -> usize {
            self.downloads.load(Ordering::SeqCst)
        }

        /// Make the file download wait until the test hands back a permit (`#1138`).
        fn hold_download(&self) -> Arc<tokio::sync::Semaphore> {
            let sem = Arc::new(tokio::sync::Semaphore::new(0));
            *self.held_download.lock().unwrap() = Some(Arc::clone(&sem));
            sem
        }

        /// Make the next `sendMessage` that carries `parse_mode` fail the way Telegram fails
        /// unbalanced markdown, so the plain-text retry can be proved.
        fn reject_markdown_next(&self) {
            self.reject_markdown.store(true, Ordering::SeqCst);
        }

        /// Make the next `sendMessage` that quotes a message fail the way Telegram fails a quote
        /// whose message was deleted (`#2136`), so which field the retry drops can be proved.
        fn reject_reply_next(&self) {
            self.reject_reply.store(true, Ordering::SeqCst);
        }

        /// Hand the lane another update after a test has read what the last one produced — the
        /// press a person makes on the card they were just shown.
        fn push(&self, batch: serde_json::Value) {
            self.queue.lock().unwrap().push_back(batch);
        }
    }

    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = match tokio::time::timeout(Duration::from_secs(2), sock.read(&mut tmp)).await {
                Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                Ok(Ok(n)) => n,
            };
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    for line in head.lines() {
                        if let Some(rest) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            content_len = rest.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn fast_timings() -> PollTimings {
        PollTimings {
            poll_timeout_secs: 1,
            http_timeout: Duration::from_millis(250),
            connect_timeout: Duration::from_millis(250),
            send_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(30),
            max_backoff: Duration::from_millis(100),
        }
    }

    fn test_state_with_bots(dir: &std::path::Path, bots: Vec<(&str, Arc<AtomicUsize>)>) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let main_agent = Arc::new(Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        ));
        let st = AppState::new(
            Some(main_agent),
            store.clone(),
            "test-model".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        );
        for (name, counter) in bots {
            let bot_agent = Arc::new(Agent::new(
                Arc::new(NamedEcho {
                    name: name.to_string(),
                    calls: counter,
                }),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                format!("you are {name}"),
                3,
            ));
            let mut bot_cfg = BotConfig::default();
            bot_cfg.adapter = Some("telegram".into());
            bot_cfg.token_env = Some("TG_TOKEN".into());
            st.register_bot(name, bot_cfg, Ok(bot_agent));
        }
        Arc::new(st)
    }

    /// A provider whose model never stops calling tools (`#2431`): every tool-calling turn spends
    /// one of the bot's iterations, and the tool-less summary call is the one that answers
    /// `summary`. That is the shape a real install hit with `max_iterations = 200`.
    struct Looping {
        summary: String,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ChatProvider for Looping {
        async fn chat(&self, messages: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            if messages
                .iter()
                .any(|m| m.content.as_deref() == Some(eclipse_core::BUDGET_SUMMARY_NUDGE))
            {
                return Ok(Message::assistant(self.summary.clone()));
            }
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Message::assistant_tool_calls(
                None,
                vec![eclipse_core::message::ToolCall {
                    id: format!("c{n}"),
                    kind: "function".to_string(),
                    function: eclipse_core::message::FunctionCall {
                        name: "nope".to_string(),
                        arguments: format!("{{\"probe\":{n}}}"),
                    },
                }],
            ))
        }
    }

    /// `#2431`: a state whose one bot spends its whole iteration budget on tool calls, so its turn
    /// ends on the summary `Looping` answers — the reply the Continue card carries.
    fn test_state_exhausting_budget(dir: &std::path::Path, bot: &str, summary: &str) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let main_agent = Arc::new(Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        ));
        let st = AppState::new(
            Some(main_agent),
            store.clone(),
            "test-model".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        );
        let bot_agent = Arc::new(Agent::new(
            Arc::new(Looping {
                summary: summary.to_string(),
                calls: AtomicUsize::new(0),
            }),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            format!("you are {bot}"),
            // Two tool turns and the budget is gone, so the summary call is the third request.
            2,
        ));
        let mut bot_cfg = BotConfig::default();
        bot_cfg.adapter = Some("telegram".into());
        bot_cfg.token_env = Some("TG_TOKEN".into());
        st.register_bot(bot, bot_cfg, Ok(bot_agent));
        Arc::new(st)
    }

    /// The same state, with the one bot's model answering with exactly `reply` (`#2274`).
    fn test_state_saying(dir: &std::path::Path, bot: &str, reply: &str) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let main_agent = Arc::new(Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        ));
        let st = AppState::new(
            Some(main_agent),
            store.clone(),
            "test-model".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        );
        let bot_agent = Arc::new(Agent::new(
            Arc::new(Says(reply.to_string())),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            format!("you are {bot}"),
            3,
        ));
        let mut bot_cfg = BotConfig::default();
        bot_cfg.adapter = Some("telegram".into());
        bot_cfg.token_env = Some("TG_TOKEN".into());
        st.register_bot(bot, bot_cfg, Ok(bot_agent));
        Arc::new(st)
    }

    /// A `Shared` over `store`, for the tests that need a store which cannot answer (`#1504`).
    fn state_on(store: SessionStore) -> Shared {
        let agent = Arc::new(Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        ));
        Arc::new(AppState::new(
            Some(agent),
            store,
            "test-model".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        ))
    }

    /// A press as the chat sees it (`#1770`): `deliver_press` edits the card first and runs the
    /// deferred work only when that edit succeeded, so a test that asserts what a press *did* has to
    /// run it the same way. A test that asserts what a press *would* do can read `after` itself.
    async fn delivered(pressed: Pressed) -> Pressed {
        let Pressed {
            toast,
            redraw,
            after,
        } = pressed;
        if let Some(after) = after {
            after().await;
        }
        Pressed {
            toast,
            redraw,
            after: None,
        }
    }

    /// `#1770`: the press *is* the answer, and a card Telegram would not rewrite must not answer a
    /// run on the person's behalf — the tool then runs with nothing on screen saying they agreed.
    #[tokio::test]
    async fn a_gate_press_whose_card_would_not_take_the_answer_leaves_the_run_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", calls)]);
        let tg = FakeTelegram::start(vec![]).await;
        // A chat of its own — see `a_gate_press_allows_the_call_and_is_recorded_as_the_persons_answer`.
        let gate = gate_in_chat(&tg, "s-test", 45);
        let pending = Pending::new("", "shell", "rm -rf /tmp/x".to_string(), String::new());

        let asked = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        let data = button_at(&sent[0], 0).expect("an Allow button");
        let query: CallbackQuery = serde_json::from_value(serde_json::json!({
            "id": "press-1770",
            "data": data,
            "message": { "message_id": 5, "chat": { "id": 45, "type": "private" } },
        }))
        .expect("a callback query");

        // The card is gone, or too old, or this bot may not edit it: the answer never lands.
        tg.refuse_method("editMessageText");
        let pressed = press(st, None, 45, &tg.base_url, &data).await;
        deliver_press(
            &PressTarget {
                client: &reqwest::Client::new(),
                api_base: &tg.base_url,
                token: "111:test-secret",
                timeout: Duration::from_secs(2),
            },
            "nox",
            &query,
            pressed,
            true,
        )
        .await;

        // And so the run is not answered at all: it waits out its deadline and denies.
        let answered = asked.await.unwrap();
        assert!(
            matches!(answered.decision, Decision::Deny(_)),
            "a press on a card that was never rewritten answered the run: {:?}",
            answered.decision
        );
    }

    /// `#1770`: the switch is the work, not the sentence. A press draws the sentence the switch will
    /// produce and leaves the agent alone until the card has taken the answer.
    #[tokio::test]
    async fn a_model_press_switches_only_after_the_card_took_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));
        remember(
            "tok-model-1770",
            PendingCard {
                bot: "nox".into(),
                kind: CardKind::Models {
                    route: None,
                    options: vec!["small".into(), "big".into()],
                    back: false,
                    routes: Vec::new(),
                    pin_route: None,
                    pin_model: None,
                },
            },
        );
        // The conversation's pin, which is what a press on its card writes (`#2426`) — not the
        // lane's model slot, which stays the configured default so a `/new` cannot inherit a pick
        // (`#2426` retires the lane-wide design of `#1095`).
        let model = |st: &Shared| {
            let row = lane_row(st, "nox", 42)?;
            st.store
                .session_pin(&row.id)
                .ok()
                .flatten()
                .and_then(|pin| pin.model)
        };
        let before = model(&st);

        let pressed = press(st.clone(), None, 42, &tg.base_url, "tok-model-1770:1").await;
        let (text, _) = pressed.redraw.clone().expect("the card answers in place");
        assert!(
            text.contains("big"),
            "the card names the model it is about to use: {text}"
        );
        assert_eq!(
            model(&st),
            before,
            "the model changed before the card said so"
        );

        delivered(pressed).await;
        assert_eq!(
            model(&st).as_deref(),
            Some("big"),
            "the switch the card promised did not happen"
        );
    }

    /// `#1773`: a command whose answer never reached the chat was marked 🔥, because the finish was
    /// painted before the send. The mark now waits for the answer and says what happened to it.
    #[tokio::test]
    async fn a_command_whose_answer_never_sent_is_marked_failed_not_done() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", calls)]);
        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 411,
            "message": {
                "message_id": 21,
                "chat": { "id": 42, "type": "private" },
                "from": { "id": 7, "is_bot": false },
                "text": "/help"
            }
        }])])
        .await;
        // The command runs; every answer it sends is refused, so the chat hears nothing.
        tg.refuse_method("sendMessage");
        let adapters = spawn_lanes(
            st.clone(),
            vec![LaneSpec {
                api_base: tg.base_url.clone(),
                token: "111:nox-secret".into(),
                bots: vec!["nox".into()],
                allowed: [("nox".to_string(), vec![42])].into_iter().collect(),
                reactions: Default::default(),
            }],
            fast_timings(),
        );
        let marks = wait_for_marks(&tg, 2).await;
        adapters.shutdown().await;

        let glyphs: Vec<&str> = marks.iter().map(|(_, glyph, _)| glyph.as_str()).collect();
        assert_eq!(
            glyphs,
            vec![REACT_ACCEPTED, REACT_FAILED],
            "a command whose answer never sent was marked done: {marks:?}"
        );
    }

    /// `#2030`: a model turn's finish mark waits for the answer, exactly as a command's does
    /// (`#1773`). It used to be painted by `run_bot_turn`, before the lane had tried to deliver
    /// anything — so a reply `sendMessage` refused everywhere still read 🔥.
    #[tokio::test]
    async fn a_turn_whose_answer_never_sent_is_marked_failed_not_done() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(700, "hello", None)])]).await;
        // Every answer the lane sends is refused: the words never reach the chat.
        tg.refuse_method("sendMessage");
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let marks = wait_for_marks(&tg, 2).await;
        adapters.shutdown().await;

        let glyphs: Vec<&str> = marks.iter().map(|(_, glyph, _)| glyph.as_str()).collect();
        assert_eq!(
            glyphs,
            vec![REACT_ACCEPTED, REACT_FAILED],
            "a turn whose answer never sent was marked done: {marks:?}"
        );
    }

    /// `#1960`: two updates handed to one poll are two turns, and the order they arrive in is the
    /// order the work has to happen in. A turn used to be a `spawn` per update, so a `/help` typed
    /// behind a slow question answered *first* — and `/resume` wrote the pointer under a turn that
    /// had already resolved it.
    #[tokio::test]
    async fn a_second_message_in_one_chat_waits_for_the_turn_before_it() {
        struct Slow {
            started: Arc<tokio::sync::Semaphore>,
            release: Arc<tokio::sync::Semaphore>,
        }

        #[async_trait]
        impl ChatProvider for Slow {
            async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
                self.started.add_permits(1);
                // Held until the test has looked at what the lane did meanwhile.
                let _ = self.release.acquire().await;
                Ok(Message::assistant("the first answer"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let started = Arc::new(tokio::sync::Semaphore::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let agent = Arc::new(Agent::new(
            Arc::new(Slow {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        ));
        let st = Arc::new(AppState::new(
            Some(Arc::clone(&agent)),
            store,
            "test-model".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        ));
        let mut bot_cfg = BotConfig::default();
        bot_cfg.adapter = Some("telegram".into());
        bot_cfg.token_env = Some("TG_TOKEN".into());
        st.register_bot("nox", bot_cfg, Ok(Arc::clone(&agent)));

        // Both messages in one `getUpdates` answer: the case the issue names.
        let tg = FakeTelegram::start(vec![serde_json::json!([
            update_text(500, "first", None),
            update_text(501, "/help", None),
        ])])
        .await;
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);

        // The first turn is inside the model; `/help` must not answer ahead of it.
        let entered = tokio::time::timeout(Duration::from_secs(10), started.acquire()).await;
        assert!(entered.is_ok(), "the first turn never reached the model");
        drop(entered);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let early: Vec<String> = tg
            .sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|s| s.text.clone())
            .collect();
        assert!(
            !early.iter().any(|text| text.contains("/help")),
            "the second message overtook the turn before it: {early:?}"
        );

        release.add_permits(1);
        let sent = wait_for_sends(&tg, 2).await;
        adapters.shutdown().await;
        assert_eq!(
            sent[0].text, "the first answer",
            "the turn that arrived first did not answer first: {sent:?}"
        );
        assert!(
            sent[1].text.contains("/help"),
            "the second message is answered after the first: {sent:?}"
        );
    }

    /// `#2374`: a message sent to a chat whose turn is already working joins that run at its next
    /// iteration boundary — the steer queue the interface's Enter and the dashboard's composer
    /// fill — instead of waiting behind it as a second turn.
    #[tokio::test]
    async fn a_message_sent_mid_run_steers_the_turn_in_flight() {
        struct Steered {
            entered: Arc<tokio::sync::Semaphore>,
            release: Arc<tokio::sync::Semaphore>,
            requests: Arc<Mutex<Vec<Vec<Message>>>>,
        }

        #[async_trait]
        impl ChatProvider for Steered {
            async fn chat(&self, messages: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
                self.requests.lock().unwrap().push(messages.to_vec());
                if messages
                    .iter()
                    .any(|m| m.role == eclipse_core::message::Role::Tool)
                {
                    return Ok(Message::assistant("done, tests checked"));
                }
                // Held inside the run until the test has sent the second message.
                self.entered.add_permits(1);
                let _ = self.release.acquire().await;
                Ok(Message::assistant_tool_calls(
                    Some("probing".into()),
                    vec![eclipse_core::message::ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: eclipse_core::message::FunctionCall {
                            name: "probe".into(),
                            arguments: "{}".into(),
                        },
                    }],
                ))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let entered = Arc::new(tokio::sync::Semaphore::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let agent = Arc::new(Agent::new(
            Arc::new(Steered {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                requests: Arc::clone(&requests),
            }),
            {
                let mut registry = ToolRegistry::default();
                registry.register(Arc::new(Probe { fail: false }), Policy::Allow);
                Arc::new(registry)
            },
            store.clone(),
            "sys".into(),
            3,
        ));
        let st = Arc::new(AppState::new(
            Some(Arc::clone(&agent)),
            store,
            "test-model".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        ));
        let mut bot_cfg = BotConfig::default();
        bot_cfg.adapter = Some("telegram".into());
        bot_cfg.token_env = Some("TG_TOKEN".into());
        st.register_bot("nox", bot_cfg, Ok(Arc::clone(&agent)));

        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(600, "first", None)])]).await;
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);

        // The first turn is inside the model: the chat is busy.
        let held = tokio::time::timeout(Duration::from_secs(10), entered.acquire()).await;
        assert!(held.is_ok(), "the first turn never reached the model");
        drop(held);

        tg.push(serde_json::json!([update_text(
            601,
            "check the tests first",
            None
        )]));
        // Once the lane has asked for updates past 601, the message has been read and pushed
        // into the live steer queue.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let seen = tg
                .offsets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|o| o.is_some_and(|o| o > 601));
            if seen {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the second message was never read by the lane"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        release.add_permits(1);
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        let answers: Vec<&RecordedSend> = sent
            .iter()
            .filter(|s| s.text == "done, tests checked")
            .collect();
        assert_eq!(
            answers.len(),
            1,
            "the steer became a second turn instead of joining the run: {sent:?}"
        );
        assert_eq!(sent.len(), 2, "one progress block and one answer: {sent:?}");
        let seen = requests.lock().unwrap();
        assert_eq!(
            seen.len(),
            2,
            "the run did not reach a second request after the steer"
        );
        let last_user = seen[1]
            .iter()
            .rev()
            .find(|m| m.role == eclipse_core::message::Role::User)
            .and_then(|m| m.content.as_deref());
        // `#3245`: the steer is the request's last `user` row, and the budget note is appended to
        // it rather than sent as a second consecutive `user` turn — so the row *starts* with the
        // steered words and may carry the note after them. The words reaching the run is the fact
        // this asserts.
        assert!(
            last_user.is_some_and(|t| t.starts_with("check the tests first")),
            "the steered words never reached the run's next request: {:?}",
            seen[1]
        );
        assert!(
            !seen[1]
                .iter()
                .any(|m| m.role == eclipse_core::message::Role::Assistant
                    && m.content.as_deref() == Some("done, tests checked")),
            "the second request was a new turn after an answer, not the same run"
        );
    }

    /// `#2431`: the queue a `TurnJob` built by hand carries — the tests below never press Continue,
    /// so an empty map and the current runtime are all a template needs.
    fn test_queue() -> TurnQueue {
        TurnQueue {
            queues: ChatQueues::default(),
            handle: tokio::runtime::Handle::current(),
            turns: LiveTurns::default(),
        }
    }

    /// `#2642`: a run that was stopped hands the worker no leftover steer, so `/stop` stops the
    /// chat's work instead of starting a brand-new model turn from what was queued.
    #[test]
    fn a_stopped_run_hands_on_no_leftover_steer() {
        let steer = Steer::new();
        steer.push("check the tests first");
        assert_eq!(
            leftover_for_next_turn(false, &steer),
            vec!["check the tests first".to_string()],
            "a run that ended on its own passes the steer on, as it always did"
        );

        let steer = Steer::new();
        steer.push("check the tests first");
        assert!(
            leftover_for_next_turn(true, &steer).is_empty(),
            "a stopped run does not: the worker would follow up with a new model turn"
        );
        assert!(
            steer.drain().is_empty(),
            "and the queue was drained either way, so nothing stale survives the stop"
        );
    }

    /// `#2374`: the words a steer left in the queue when its run returned become the next turn
    /// from the same template — the answer is not appended to the run that already ended.
    #[tokio::test]
    async fn a_leftover_steer_becomes_the_next_turn() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![]);
        let tg_base = "http://127.0.0.1:9".to_string();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 12,
            "chat": { "id": 42, "type": "private" },
            "from": { "id": 7, "is_bot": false },
            "text": "first"
        }))
        .expect("a text message");
        let job = TurnJob {
            state: st,
            bot: "nox".into(),
            client: reqwest::Client::new(),
            api_base: tg_base,
            token: "111:test-secret".into(),
            label: "nox".into(),
            status: Arc::new(Mutex::new(LaneStatus::default())),
            timeout: Duration::from_secs(2),
            shutdown: rx,
            steers: ChatSteers::default(),
            steer_origins: ChatSteerOrigins::default(),
            chat_id: 42,
            message,
            line: "first".into(),
            prompt: "first".into(),
            answered: None,
            reacts: true,
            queue: test_queue(),
        };
        let next = job.follow_up("check the tests first".into());
        assert_eq!(next.prompt, "check the tests first");
        assert_eq!(next.line, "check the tests first");
        assert!(next.answered.is_none());
        assert_eq!(next.chat_id, 42, "the follow-up lands in the same chat");
    }

    /// `#2388`: the turn that answers a steer its run never reached is *that steer's* message —
    /// text-only and in its own topic — not the first turn's photo, quote and transcript again.
    ///
    /// `follow_up` used to clone the original `TelegramMessage`, so the re-run downloaded the first
    /// turn's attachment a second time, echoed its transcript again, and painted ⚡/🔥 and
    /// `reply_to` onto a message that was already finished.
    #[tokio::test]
    async fn a_leftover_steer_is_answered_under_its_own_message() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![]);
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 12,
            "chat": { "id": 42, "type": "private" },
            "from": { "id": 7, "is_bot": false, "first_name": "Max" },
            "text": "look at this",
            "message_thread_id": 5,
            "photo": [{ "file_id": "photo-1", "file_size": 10 }],
            "reply_to_message": { "message_id": 3, "chat": { "id": 42 }, "text": "earlier" }
        }))
        .expect("a photo message");
        let steers: ChatSteers = ChatSteers::default();
        let steer = Steer::new();
        steers
            .lock()
            .unwrap()
            .insert(("nox".into(), 42), steer.clone());
        let origins: ChatSteerOrigins = ChatSteerOrigins::default();
        let job = TurnJob {
            state: st,
            bot: "nox".into(),
            client: reqwest::Client::new(),
            api_base: "http://127.0.0.1:9".to_string(),
            token: "111:test-secret".into(),
            label: "nox".into(),
            status: Arc::new(Mutex::new(LaneStatus::default())),
            timeout: Duration::from_secs(2),
            shutdown: rx,
            steers: steers.clone(),
            steer_origins: origins.clone(),
            chat_id: 42,
            message,
            line: "look at this".into(),
            prompt: "look at this".into(),
            answered: None,
            reacts: true,
            queue: test_queue(),
        };
        // The steer arrives while the run works, as message 31 in topic 9.
        let sent: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 31,
            "chat": { "id": 42, "type": "private" },
            "from": { "id": 7, "is_bot": false, "first_name": "Max" },
            "text": "check the tests first",
            "message_thread_id": 9
        }))
        .expect("a steer");
        assert!(push_steer(
            &steers,
            &origins,
            "nox",
            &sent,
            "check the tests first"
        ));
        assert_eq!(
            steer.drain(),
            vec!["check the tests first".to_string()],
            "the words went to the live queue, as a steer does"
        );

        // The run returned before reading them: they become the next turn, from the steer's message.
        let next = job.follow_up("check the tests first".into());
        assert_eq!(next.message.message_id, 31, "the answer marks the steer");
        assert_eq!(
            next.message.message_thread_id,
            Some(9),
            "and lands in the topic it was asked in"
        );
        assert_eq!(next.message.words(), Some("check the tests first"));
        assert!(
            next.message.photo.is_none()
                && next.message.document.is_none()
                && next.message.voice.is_none()
                && next.message.audio.is_none()
                && next.message.video.is_none(),
            "nothing of the first turn's attachment is ingested a second time"
        );
        assert!(
            next.message.reply_to_message.is_none(),
            "nor is the first turn's quote carried into the answer"
        );
        // The record is spent: a later follow-up answers where the conversation started.
        assert_eq!(job.follow_up("again".into()).message.message_id, 12);
    }

    /// `#2028`: a shutdown joins the poller threads, and the turns are not the poller threads.
    ///
    /// A gate card dropped by a cancelled turn files its expiry edit from that *turn*, so a drain
    /// that ran straight after the joins found an empty list and the card stayed in the chat with
    /// its buttons.
    #[tokio::test]
    async fn a_shutdown_waits_for_the_turn_that_owes_the_card_edit() {
        let turns = LiveTurns::default();
        assert_eq!(turns.running(), 0);
        let live = turns.enter();
        assert_eq!(turns.running(), 1, "a turn is running");
        assert!(
            !turns.wait_idle(Duration::from_millis(20)).await,
            "the wait ended with a turn still running"
        );
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(live);
        });
        assert!(
            turns.wait_idle(Duration::from_secs(5)).await,
            "the shutdown never saw the turn end"
        );
        release.await.unwrap();
        assert_eq!(turns.running(), 0);
    }

    /// `#1772`: the expiry rewrite a dropped run owes the chat is tracked, and the lane's shutdown
    /// waits for it — a `/restart` that exits first leaves the card live for the next process.
    #[tokio::test]
    async fn a_dropped_gate_card_edit_is_waited_for_by_the_shutdown() {
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_on(&tg);
        drop(PendingGate {
            token: "tok-1772".into(),
            message_id: Some(5),
            lane: gate.lane.clone(),
            expired: "⌛ this question expired".into(),
            settled: false,
        });
        assert_eq!(
            pending_gate_edits(),
            1,
            "the expiry edit was fired and forgotten"
        );
        drain_gate_edits().await;
        assert_eq!(
            pending_gate_edits(),
            0,
            "the shutdown did not drain the edit"
        );
        let edited = tg.edited.lock().unwrap().clone();
        assert_eq!(edited.len(), 1, "the card was never rewritten: {edited:?}");
        assert!(
            edited[0].1.contains("expired"),
            "the card does not say why it stopped asking: {edited:?}"
        );
    }

    /// The registry is scoped to the runtime that filed the edit: a drain waits for this
    /// runtime's edits and leaves a neighbour's alone.
    ///
    /// Without the scope, a process hosting two runtimes — one per `#[tokio::test]`, in parallel —
    /// has one shared list, and a shutdown that drains it either waits on another test's edits or
    /// finds it refilled right after draining. That is the flake this pins down, not a theory about
    /// it: no product behaviour changes, only which handles one shutdown owns.
    #[tokio::test]
    async fn a_drain_takes_only_the_edits_this_runtime_filed() {
        // A second runtime, on its own thread (a runtime cannot be dropped inside an async
        // context), files one edit the way `PendingGate::drop` would from another test's task.
        let (filed, filed_rx) = std::sync::mpsc::channel::<tokio::runtime::Id>();
        let (done, done_rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (keep, wait) = tokio::sync::oneshot::channel::<()>();
            let handle = rt.handle().spawn(async move {
                let _ = wait.await;
            });
            gate_edits()
                .lock()
                .unwrap()
                .push((rt.handle().id(), handle));
            filed.send(rt.handle().id()).unwrap();
            // Held open until the test is done: an unfinished edit is what a shutdown waits on.
            let _ = done_rx.recv();
            drop(keep);
        });
        let other_id = filed_rx.recv().unwrap();

        assert_eq!(
            pending_gate_edits(),
            0,
            "another runtime's edit counted as this one's"
        );
        drain_gate_edits().await;
        assert!(
            gate_edits()
                .lock()
                .unwrap()
                .iter()
                .any(|(id, _)| *id == other_id),
            "this drain took an edit it does not own"
        );

        // Leave the registry as it was found.
        gate_edits()
            .lock()
            .unwrap()
            .retain(|(id, _)| *id != other_id);
        let _ = done.send(());
        other.join().unwrap();
    }

    /// `#1959`: a download that fails hands its error to the *prompt* — `ingest` puts it in
    /// `got.notes` and the turn prepends it — so Telegram's refusal, and the request URL inside a
    /// `reqwest::Error`, must be scrubbed of the bot token exactly as the poll path already was.
    #[tokio::test]
    async fn a_failed_download_never_puts_the_bot_token_in_its_error() {
        let token = "111:secret-1959";
        // The two shapes a bad `getFile` takes: an `ok: false` describing the token, and a body
        // that is not an answer at all.
        let answers = Arc::new(Mutex::new(VecDeque::from([
            format!(r#"{{"ok":false,"description":"Bad Request: invalid token {token}"}}"#),
            "not json".to_string(),
        ])));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::clone(&answers);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let body = served
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front()
                    .unwrap_or_else(|| "not json".to_string());
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(answer.as_bytes()).await;
            }
        });

        let client = reqwest::Client::new();
        for round in 0..2 {
            let why = fetch_file(
                &client,
                &base,
                token,
                "file-1",
                Duration::from_secs(2),
                1024,
            )
            .await
            .expect_err("the stub never named a usable path");
            assert!(
                !why.contains("secret-1959"),
                "round {round}: the bot token reached the prompt: {why}"
            );
        }
    }

    /// One stubbed update carrying a text message, optionally in a forum topic.
    fn update_text(id: i64, text: &str, thread: Option<i64>) -> serde_json::Value {
        let mut message = serde_json::json!({
            "message_id": id,
            "chat": { "id": 42, "type": "private" },
            "from": { "id": 7, "is_bot": false },
            "text": text,
        });
        if let Some(thread) = thread {
            message["message_thread_id"] = serde_json::json!(thread);
        }
        serde_json::json!({ "update_id": id, "message": message })
    }

    /// One stubbed update carrying a photo, as Telegram sends it (`#1138`).
    fn update_photo(id: i64) -> serde_json::Value {
        serde_json::json!({ "update_id": id, "message": {
            "message_id": id,
            "chat": { "id": 42, "type": "private" },
            "from": { "id": 7, "is_bot": false },
            "photo": [{ "file_id": "big", "file_size": 900 }]
        }})
    }

    /// Spawn one lane against the stub, for the bots named.
    fn spawn_test_lane(st: Shared, tg: &FakeTelegram, bots: &[&str]) -> TelegramAdapters {
        spawn_lanes(
            st,
            vec![LaneSpec {
                api_base: tg.base_url.clone(),
                token: "111:test-secret".into(),
                bots: bots.iter().map(|b| b.to_string()).collect(),
                allowed: bots
                    .iter()
                    .map(|b| (b.to_string(), vec![42, -1001]))
                    .collect(),
                reactions: Default::default(),
            }],
            fast_timings(),
        )
    }

    /// Wait for `n` replies and hand back everything that was sent.
    ///
    /// `#1176`: the wait is on the stub's own events, not on a polled count. The count is what a
    /// test asserts; a *window* on it is what made the lane-ordering tests fail on a loaded runner
    /// — a suite of 78 lanes delays the scheduling of the lane's task, and the delay read as a
    /// reply that never arrived, on a tree where nothing was wrong. The ceiling here is a hang
    /// guard, not the assertion: a reply that genuinely never comes still fails, and the message
    /// still says what did arrive.
    async fn wait_for_sends(tg: &FakeTelegram, n: usize) -> Vec<RecordedSend> {
        let mut count = tg.sent_count.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while *count.borrow_and_update() < n {
            if tokio::time::timeout_at(deadline, count.changed())
                .await
                .is_err()
            {
                panic!(
                    "timed out waiting for {n} replies; got {:?}",
                    tg.sent.lock().unwrap()
                );
            }
        }
        // The settle every caller already relied on: a stray reply would arrive in this window.
        tokio::time::sleep(Duration::from_millis(80)).await;
        tg.sent.lock().unwrap().clone()
    }

    /// A lane for driving one `Reactor` directly (`#1487`): the stage machine is not a lane, but it
    /// speaks to the same stub.
    fn reaction_lane(tg: &FakeTelegram, chat: i64) -> Lane {
        Lane {
            client: reqwest::Client::new(),
            api_base: tg.base_url.clone(),
            token: "111:test-secret".into(),
            bot: "nox".into(),
            chat_id: chat,
            thread: None,
            timeout: Duration::from_secs(2),
            gate: Duration::from_secs(1),
            dm: true,
            requester: None,
        }
    }

    /// Wait until a session holds an **assistant** message whose text contains `text`.
    ///
    /// It used to wait for any record: the user's own prompt is filed first, so a turn that then
    /// failed or was cancelled still passed the wait — the test proved that the lane had read the
    /// message, not that it had answered. Matching the assistant side is what the assertion was
    /// ever about.
    async fn wait_for_stored(st: &Shared, session: &str, text: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let stored = st.store.load_records(session).unwrap_or_default();
            if stored.iter().any(|r| {
                r.message.role == eclipse_core::message::Role::Assistant
                    && r.message
                        .content
                        .as_deref()
                        .is_some_and(|body| body.contains(text))
            }) {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "timed out waiting for an assistant message containing `{text}` in \
                     `{session}`; the row holds {:?}",
                    stored
                        .iter()
                        .map(|r| (r.message.role, r.message.content.clone()))
                        .collect::<Vec<_>>()
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Wait for `n` marks on the stub (`#1505`). The closing mark is painted off the turn's own
    /// path now, so a test cannot read the list the instant the answer lands.
    async fn wait_for_marks(tg: &FakeTelegram, n: usize) -> Vec<(i64, String, bool)> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let marks = tg.reactions.lock().unwrap().clone();
            if marks.len() >= n {
                return marks;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {n} marks; got {marks:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// `#1487`: the lane marks the message it was given — ⚡ the moment it accepts it, 🔥 when the
    /// turn is done — and never more than one mark at a time.
    ///
    /// The Bot API gives a bot one reaction per message, so the vocabulary is a stage machine over
    /// a single slot: the stub records every call, and the sequence *is* the proof that a second
    /// stage replaces the first rather than stacking on it.
    #[tokio::test]
    async fn a_lane_marks_the_message_it_answers_and_ends_on_the_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 300,
            "message": {
                "message_id": 11,
                "chat": { "id": 42, "type": "private" },
                "from": { "id": 7, "is_bot": false },
                "text": "is anyone there?"
            }
        }])])
        .await;
        let adapters = spawn_lanes(
            st.clone(),
            vec![LaneSpec {
                api_base: tg.base_url.clone(),
                token: "111:nox-secret".into(),
                bots: vec!["nox".into()],
                allowed: [("nox".to_string(), vec![42])].into_iter().collect(),
                // The config default: a bot that says nothing about reactions reacts.
                reactions: Default::default(),
            }],
            fast_timings(),
        );
        wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        let marks = wait_for_marks(&tg, 2).await;
        let glyphs: Vec<&str> = marks.iter().map(|(_, glyph, _)| glyph.as_str()).collect();
        assert_eq!(
            glyphs,
            vec![REACT_ACCEPTED, REACT_DONE],
            "the lane should mark acceptance and then the outcome: {marks:?}"
        );
        assert!(
            marks.iter().all(|(id, _, _)| *id == 11),
            "a mark landed on a message that is not the one that asked: {marks:?}"
        );
        assert!(
            !marks[0].2 && marks[1].2,
            "only a finished turn is worth the big animation: {marks:?}"
        );
    }

    /// `#2274`: a reply that is only a `MEDIA:` line has handed a file to the chat, which is an
    /// answer — the message that asked wears 🔥, not 💀. `answer_messages` strips the line, so
    /// there are no words left to send while the upload succeeded.
    #[tokio::test]
    async fn a_reply_that_only_carries_a_file_is_marked_done() {
        let dir = tempfile::tempdir().unwrap();
        let plate = dir.path().join("plate.png");
        std::fs::write(&plate, b"\x89PNG\r\n\x1a\n").unwrap();
        let st = test_state_saying(dir.path(), "nox", &format!("MEDIA:{}", plate.display()));
        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 311,
            "message": {
                "message_id": 14,
                "chat": { "id": 42, "type": "private" },
                "from": { "id": 7, "is_bot": false },
                "text": "send me the plate"
            }
        }])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let marks = wait_for_marks(&tg, 2).await;
        adapters.shutdown().await;

        let uploaded = tg.uploaded.lock().unwrap().clone();
        assert_eq!(uploaded.len(), 1, "the file reached the chat: {uploaded:?}");
        let glyphs: Vec<&str> = marks.iter().map(|(_, glyph, _)| glyph.as_str()).collect();
        assert_eq!(
            glyphs,
            vec![REACT_ACCEPTED, REACT_DONE],
            "a delivered file is an answer: {marks:?}"
        );
    }

    /// `#1487`: `reactions = false` is a chat that wants answers and no marks — the reply still
    /// arrives, and not one Bot API call goes out to write on somebody's message.
    #[tokio::test]
    async fn a_bot_with_reactions_off_marks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 310,
            "message": {
                "message_id": 12,
                "chat": { "id": 42, "type": "private" },
                "from": { "id": 7, "is_bot": false },
                "text": "answer me, do not mark me"
            }
        }])])
        .await;
        let adapters = spawn_lanes(
            st.clone(),
            vec![LaneSpec {
                api_base: tg.base_url.clone(),
                token: "111:nox-secret".into(),
                bots: vec!["nox".into()],
                allowed: [("nox".to_string(), vec![42])].into_iter().collect(),
                reactions: [("nox".to_string(), false)].into_iter().collect(),
            }],
            fast_timings(),
        );
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert!(!sent.is_empty(), "the switch off must not cost the answer");
        assert!(
            tg.reactions.lock().unwrap().is_empty(),
            "a bot with reactions off marked a message: {:?}",
            tg.reactions.lock().unwrap()
        );
    }

    /// `#1487`: the stage machine itself — one slot, an outcome is the last word, and repeating a
    /// stage costs no call.
    #[tokio::test]
    async fn an_outcome_is_the_last_word_and_a_repeated_stage_costs_nothing() {
        let tg = FakeTelegram::start(vec![]).await;
        let reactor = Reactor::new(reaction_lane(&tg, 42), 5, true);
        reactor.set(Stage::Accepted).await;
        reactor.set(Stage::Accepted).await;
        reactor.set(Stage::Memory).await;
        reactor.set(Stage::Memory).await;
        reactor.set(Stage::Done).await;
        // `#1485` hands the memory write to the background, so its 🧠 can land after the run
        // returned. A finished turn must not go back to looking busy.
        reactor.set(Stage::Memory).await;

        let marks = tg.reactions.lock().unwrap().clone();
        assert_eq!(
            marks,
            vec![
                (5, REACT_ACCEPTED.to_string(), false),
                (5, REACT_MEMORY.to_string(), false),
                (5, REACT_DONE.to_string(), true),
            ],
            "three stages, three calls, and nothing after the outcome"
        );
    }

    /// `#1487`: a mark Telegram refused is asked for once. A deleted message or a missing right is
    /// not worth a Bot API call per stage for the rest of the turn.
    #[tokio::test]
    async fn a_refused_mark_is_asked_for_once_and_never_again() {
        let tg = FakeTelegram::start(vec![]).await;
        tg.refuse_reactions();
        let reactor = Reactor::new(reaction_lane(&tg, 42), 6, true);
        reactor.set(Stage::Accepted).await;
        reactor.set(Stage::Memory).await;
        reactor.set(Stage::Done).await;

        let marks = tg.reactions.lock().unwrap().clone();
        assert_eq!(marks.len(), 1, "a refused reaction was retried: {marks:?}");
        assert_eq!(marks[0].1, REACT_ACCEPTED);
    }

    /// `#1505`: a mark Telegram answers with `429` is asked for once. `call_with_retry` spent three
    /// attempts and two `retry_after` sleeps on it, and it did that under the reactor's mutex — on
    /// the path the answer travels, both before `ingest` (⚡) and after the run (🔥).
    #[tokio::test]
    async fn a_throttled_mark_costs_the_turn_one_attempt() {
        let tg = FakeTelegram::start(vec![]).await;
        tg.throttle_next("setMessageReaction", 3);
        let reactor = Reactor::new(reaction_lane(&tg, 42), 7, true);

        let started = tokio::time::Instant::now();
        reactor.set(Stage::Accepted).await;
        let took = started.elapsed();

        // The stub answers 429 `times` times and then stops; a mark that is asked for once leaves
        // two of those three on the counter. The glyphs are not recorded on a throttled call — the
        // 429 is answered before the payload is even looked at.
        let left = *tg
            .throttle
            .lock()
            .unwrap()
            .get("setMessageReaction")
            .unwrap_or(&0);
        assert_eq!(left, 2, "a 429 on a mark was retried");
        assert!(
            took < Duration::from_millis(800),
            "the turn waited {took:?} on a mark the next stage replaces anyway"
        );
    }

    /// `#1505`: the closing mark is painted after the answer, not before it. The stub holds the
    /// second `setMessageReaction` open, and the reply arrives regardless — the turn used to await
    /// that mark under the reactor's mutex, so a throttled one held a finished answer behind its
    /// own `retry_after` sleeps.
    #[tokio::test]
    async fn the_answer_does_not_wait_for_the_closing_mark() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![serde_json::json!([update_text(
            320,
            "is anyone there?",
            None
        )])])
        .await;
        let held = tg.hold_closing_mark();
        let adapters = spawn_test_lane(st, &tg, &["nox"]);

        let sent = wait_for_sends(&tg, 1).await;
        assert!(
            !sent.is_empty(),
            "the answer queued behind the closing mark"
        );
        // Let the mark finish so the stub is not left holding a request open.
        held.add_permits(1);
        adapters.shutdown().await;

        let marks = wait_for_marks(&tg, 2).await;
        assert_eq!(
            marks.len(),
            2,
            "the closing mark still lands, it just lands last: {marks:?}"
        );
    }

    /// `#1667`: a slash command's answer does not wait for its closing mark. The command is
    /// answered by the table, so `run_lane_thread` paints 🔥 itself — and awaited it under the
    /// reactor's mutex, which put `/model`, `/help` and `/stop` behind a throttled or slow
    /// `setMessageReaction` for as long as that call's clock allows.
    ///
    /// The bound is the proof: the stub holds the closing mark until the test lets go, so the
    /// answer either arrives while the mark is still in flight or it arrives when that call gives
    /// up on its own clock. `send_timeout` is 2 s in these timings, and the waiting version is
    /// measured at ~2.1 s; a pass is measured at ~0.05 s.
    #[tokio::test]
    async fn a_command_does_not_wait_for_its_closing_mark() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::new(AtomicUsize::new(0)))]);
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(330, "/help", None)])]).await;
        let held = tg.hold_closing_mark();
        let started = tokio::time::Instant::now();
        let adapters = spawn_test_lane(st, &tg, &["nox"]);

        let sent = wait_for_sends(&tg, 1).await;
        let took = started.elapsed();
        assert!(!sent.is_empty(), "the command's answer never arrived");
        assert!(
            took < Duration::from_secs(1),
            "the command's answer waited {took:?} on a closing mark the stub was still holding"
        );
        // Let the mark finish so the stub is not left holding a request open.
        held.add_permits(1);
        adapters.shutdown().await;
    }

    /// `#1487`: the block is what watches the run's events, so it is what turns ⚡ into 🧠 — a
    /// memory write (`#1485`'s event) or the model reaching for the `memory` tool. Everything else
    /// leaves the mark alone.
    #[tokio::test]
    async fn the_block_turns_the_mark_brain_when_the_run_touches_the_bank() {
        let tg = FakeTelegram::start(vec![]).await;
        let lane = reaction_lane(&tg, 42);
        let reactor = Reactor::new(lane.clone(), 9, true);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let block = tokio::spawn(progress_block(
            lane,
            None,
            reactor,
            rx,
            Arc::new(tokio::sync::Notify::new()),
            Default::default(),
            Default::default(),
        ));
        tx.send(AgentEvent::Delta("let me look that up".into()))
            .unwrap();
        tx.send(AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "memory".into(),
            arguments: "{\"action\":\"recall\",\"query\":\"deploys\"}".into(),
        })
        .unwrap();
        drop(tx);
        let _ = block.await;

        let marks = tg.reactions.lock().unwrap().clone();
        let glyphs: Vec<&str> = marks.iter().map(|(_, glyph, _)| glyph.as_str()).collect();
        assert_eq!(
            glyphs,
            vec![REACT_MEMORY],
            "the bank was touched once, so the mark moves once: {marks:?}"
        );
    }

    #[test]
    fn only_a_bank_event_counts_as_the_memory_stage() {
        assert!(touches_memory(&AgentEvent::Retain { report: None }));
        assert!(touches_memory(&AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "memory".into(),
            arguments: "{}".into(),
        }));
        assert!(!touches_memory(&AgentEvent::ToolCall {
            call_id: "c2".into(),
            name: "shell".into(),
            arguments: "{}".into(),
        }));
        // A reply that merely mentions memory is not the bank being used.
        assert!(!touches_memory(&AgentEvent::Delta(
            "I will check memory later".into()
        )));
    }

    /// `#1095`: a slash line is a command, not a prompt. `/help` used to reach the model, which
    /// answered a question about the word instead of listing what the lane serves; `/stop` could
    /// not stop the turn it was sent to stop; and `/hep` became a conversation.
    #[tokio::test]
    async fn a_command_is_answered_from_the_table_and_costs_no_model_call() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        let tg = FakeTelegram::start(vec![serde_json::json!([
            update_text(300, "/help", None),
            update_text(301, "/help@nox", None),
            update_text(302, "/stop", None),
            update_text(303, "/nope", None),
            update_text(304, "/clear", None),
        ])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 5).await;
        adapters.shutdown().await;

        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a command may not spend a turn"
        );
        let texts: Vec<&str> = sent.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts
                .iter()
                .filter(|t| t.contains("/set <key> <value>"))
                .count(),
            2,
            "`/help` and `/help@nox` both list the lane's table: {texts:?}"
        );
        assert!(
            texts.contains(&"nothing is running"),
            "`/stop` answers through the dashboard's own handler: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("unknown command")),
            "an unknown slash line is refused, not asked about: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("full-screen interface")),
            "a command the lane does not have says where it lives: {texts:?}"
        );
    }

    /// `#1141`: a command is a command however it was sent. A reply's quote and an attachment's
    /// note are both prefixed to the prompt, and the command table was consulted on the decorated
    /// line — so `/stop` sent as a reply, or `/help` as a caption, became prose for the model.
    #[tokio::test]
    async fn a_command_sent_as_a_reply_or_with_an_attachment_still_reaches_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        let tg = FakeTelegram::start(vec![serde_json::json!([
            {
                "update_id": 320,
                "message": {
                    "message_id": 60,
                    "chat": { "id": 42, "type": "private" },
                    "from": { "id": 7, "is_bot": false, "first_name": "Max" },
                    "text": "/stop",
                    "reply_to_message": {
                        "message_id": 59,
                        "chat": { "id": 42, "type": "private" },
                        "from": { "id": 7, "is_bot": false, "first_name": "Max" },
                        "text": "deploy the thing"
                    }
                }
            },
            {
                "update_id": 321,
                "message": {
                    "message_id": 61,
                    "chat": { "id": 42, "type": "private" },
                    "from": { "id": 7, "is_bot": false },
                    "caption": "/help",
                    "document": {
                        "file_id": "d2",
                        "file_name": "notes.txt",
                        "mime_type": "text/plain",
                        "file_size": 5
                    }
                }
            }
        ])])
        .await;
        *tg.served.lock().unwrap() = b"notes".to_vec();

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 2).await;
        adapters.shutdown().await;

        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a command may not spend a turn"
        );
        let texts: Vec<&str> = sent.iter().map(|s| s.text.as_str()).collect();
        assert!(
            texts.contains(&"nothing is running"),
            "`/stop` as a reply answers through the table: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("/set <key> <value>")),
            "`/help` as a caption lists the table: {texts:?}"
        );
    }

    /// `#1095`: the address strip reads `/word` as a bot name, so a bot called `status` swallowed
    /// `/status` whole — the address matched, nothing was left, and the message was dropped.
    #[tokio::test]
    async fn a_bot_named_after_a_command_does_not_swallow_it() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("status", Arc::clone(&calls))]);

        let tg = FakeTelegram::start(vec![serde_json::json!([
            update_text(310, "/status", None,)
        ])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["status"]);
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "`/status` is a command");
        assert!(
            sent[0].text.contains("model:"),
            "the command ran: {}",
            sent[0].text
        );
    }

    /// `#1095`: `/new` on the lane files the bot's conversation — the row `bot_session` finds —
    /// so the next message opens a new one. That is the move the Bots tab's clear makes, and the
    /// only one available to a front with no session id to drop.
    ///
    /// `#1462`: it asks first, so the filing happens on the press and not on the word — the row is
    /// still the live one while the card is on screen.
    #[tokio::test]
    async fn new_on_the_lane_files_the_bot_conversation_and_opens_another() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        // `#1672`: a chat is on a conversation because its pointer says so — that is what adoption
        // of the bot's own row looks like from here, and it is the row `/new` files. The chat these
        // stubbed updates come from is 42.
        let before = st.store.lane_session("nox", 42).unwrap();
        // `#1507`: a row with no messages is not a conversation to file — the card asks about a
        // transcript, so the fixture needs one.
        st.store
            .append(&before, &Message::user("something worth filing"))
            .unwrap();

        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(320, "/new", None,)])]).await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert!(
            sent[0].text.starts_with("🆕 Start a new session?"),
            "`/new` has to ask first, in the lane's card grammar: {}",
            sent[0].text
        );
        assert_eq!(
            st.store.bot_session("nox").unwrap(),
            before,
            "the row was filed before anybody answered the card"
        );

        let start = button_in(&sent[0], 0, 0).expect("the confirm button");
        let pressed = delivered(press(st.clone(), None, 42, &tg.base_url, &start).await).await;
        assert_eq!(pressed.toast, "new session");
        let after = st.store.bot_session("nox").unwrap();
        assert_ne!(
            before, after,
            "the press must file the old conversation and open another"
        );
    }

    /// The state, with the bot's agent built from a provider configuration pointing at
    /// `base_url` — what `list_models_for` and `set_model` need before they can answer at all.
    /// The dashboard's agent gets the same configuration, so a test can tell the two apart.
    fn test_state_with_provider(dir: &std::path::Path, bot: &str, base_url: &str) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let provider = || eclipse_core::config::ProviderConfig {
            base_url: base_url.to_string(),
            model: "small".to_string(),
            ..Default::default()
        };
        let main_agent = Arc::new(
            Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_provider_config(provider()),
        );
        let st = AppState::new(
            Some(main_agent),
            store.clone(),
            "small".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        );
        let bot_agent = Arc::new(
            Agent::new(
                Arc::new(NamedEcho {
                    name: bot.to_string(),
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                format!("you are {bot}"),
                3,
            )
            .with_provider_config(provider()),
        );
        let mut bot_cfg = BotConfig::default();
        bot_cfg.adapter = Some("telegram".into());
        bot_cfg.token_env = Some("TG_TOKEN".into());
        st.register_bot(bot, bot_cfg, Ok(bot_agent));
        Arc::new(st)
    }

    /// The `callback_data` of the `n`th button on a recorded card.
    fn button_at(send: &RecordedSend, n: usize) -> Option<String> {
        button_in(send, n, 0)
    }

    /// The payload of the `col`-th button of the `row`-th row (`#1095`): the gate is one row of
    /// three, so a press on the second choice is not a press on the second row.
    fn button_in(send: &RecordedSend, row: usize, col: usize) -> Option<String> {
        let markup = send.markup.as_ref()?;
        let rows = markup["inline_keyboard"].as_array()?;
        rows.get(row)?[col]["callback_data"]
            .as_str()
            .map(str::to_string)
    }

    /// The label printed on a card's button — what the person reads before pressing it. A card's
    /// grammar is the label as much as the text (`#1476`), so the tests read both.
    fn button_label(send: &RecordedSend, row: usize, col: usize) -> Option<String> {
        let markup = send.markup.as_ref()?;
        let rows = markup["inline_keyboard"].as_array()?;
        rows.get(row)?[col]["text"].as_str().map(str::to_string)
    }

    /// Wait until the stub has recorded a card being rewritten, and hand back the edits.
    async fn wait_for_edits(tg: &FakeTelegram, n: usize) -> Vec<(i64, String)> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tg.edited.lock().unwrap().len() < n {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {n} card edit(s)"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tg.edited.lock().unwrap().clone()
    }

    /// `#1095`: `/model` on the lane answered with the dashboard's read-out — a sentence about a
    /// picker the chat does not have. It draws the picker instead, from what the endpoint says it
    /// serves, and spends no turn doing it.
    #[tokio::test]
    async fn a_model_command_draws_the_models_the_endpoint_serves() {
        let dir = tempfile::tempdir().unwrap();
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(360, "/model", None,)])]).await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert_eq!(sent.len(), 1, "one card: {sent:?}");
        let markup = button_at(&sent[0], 0).expect("a button for the first model");
        let flat = sent[0].markup.as_ref().expect("a keyboard").to_string();
        assert!(flat.contains("small") && flat.contains("big"), "{flat}");
        assert!(sent[0].text.contains("pick the model"), "{}", sent[0].text);
        assert!(markup.contains(':'), "the payload names the card: {markup}");
    }

    /// `#1124`/`#1128`: the model step has a way out as well as a way up, and both are *buttons*
    /// on one row — `⬅ Back` with its arrow, `✖ Close` with its cross, side by side so they stop
    /// reading as two more models in the list.
    #[test]
    fn the_model_step_offers_close_beside_back_on_one_row() {
        let rows = vec![RouteRow {
            id: "default".into(),
            label: "default · pc1, aux".into(),
            models: Some(3),
        }];
        let buttons = vec![("small".to_string(), "tok:0".to_string())];
        let json = model_keyboard(&buttons, "tok", true);
        let keyboard = json["inline_keyboard"].as_array().expect("a keyboard");
        let last = keyboard.last().expect("a nav row");
        let nav = last.as_array().expect("a row of two");
        assert_eq!(nav.len(), 2, "one row for both ways out: {json}");
        assert_eq!(
            nav[0]["text"].as_str(),
            Some("⬅ Back"),
            "an arrow and a word"
        );
        assert_eq!(nav[0]["callback_data"].as_str(), Some("tok:b"));
        assert_eq!(nav[1]["text"].as_str(), Some("✖ Close"));
        assert_eq!(nav[1]["callback_data"].as_str(), Some("tok:x"));

        // A step with nothing above it carries the way out alone (`#1128`).
        let alone = model_keyboard(&buttons, "tok", false);
        let last = alone["inline_keyboard"]
            .as_array()
            .expect("a keyboard")
            .last()
            .and_then(serde_json::Value::as_array)
            .expect("a nav row")
            .len();
        assert_eq!(alone["inline_keyboard"].as_array().unwrap().len(), 2);
        assert_eq!(last, 1, "no Back on the first step: {alone}");
        // The provider step still carries the rows it was drawn from.
        assert!(routes_card(&rows, "tok", Some("m"), Some("default"))
            .0
            .contains("endpoint(s)"));
    }

    /// `#1123`: the provider row says how many models the endpoint serves, because that is the
    /// reason to pick one over another.
    #[test]
    fn a_provider_row_says_how_many_models_it_serves() {
        let row = |models| RouteRow {
            id: "default".into(),
            label: "default · pc1, aux".into(),
            models,
        };
        assert_eq!(row(Some(4)).text(), "default · pc1, aux · 4 models");
        assert_eq!(row(Some(1)).text(), "default · pc1, aux · 1 model");
        // An endpoint that did not answer in time keeps its name and says nothing about a count.
        assert_eq!(row(None).text(), "default · pc1, aux");
    }

    /// An agent whose chain is one lane per `(id, label, endpoint)`, for the picker's marker tests
    /// (`#2246`). Hand-built: a card drawn from it never asks an endpoint anything.
    fn routed_agent(dir: &std::path::Path, lanes: &[(&str, &str, &str)]) -> Agent {
        let store = SessionStore::new(dir.join("sessions"));
        Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store,
            "sys".into(),
            3,
        )
        .with_routes(
            lanes
                .iter()
                .map(|(id, label, endpoint)| eclipse_core::runtime::AgentRoute {
                    name: (*id).into(),
                    label: (*label).into(),
                    config: eclipse_core::config::ProviderConfig {
                        base_url: format!("http://127.0.0.1:9/{endpoint}/v1"),
                        model: "small".to_string(),
                        ..Default::default()
                    },
                    provider: Arc::new(Canned),
                })
                .collect(),
            eclipse_core::config::ChainSource::Fallback,
        )
    }

    /// The rows a provider card is drawn from, without the endpoint calls `route_rows` makes: the
    /// same grouping, with a fixed count (`#2246`).
    fn route_rows_of(agent: &Agent) -> Vec<RouteRow> {
        agent
            .providers_all()
            .into_iter()
            .map(|p| RouteRow {
                id: p.name.clone(),
                label: p.lanes_line(),
                models: Some(3),
            })
            .collect()
    }

    /// `#2246`: the provider card marks the endpoint a run would answer on — the chain's first
    /// route while nothing is pinned — and exactly one row wears the marker (`#718`: a route, not
    /// a model name two lanes can serve).
    #[test]
    fn the_provider_in_force_is_marked_on_the_provider_card() {
        let dir = tempfile::tempdir().unwrap();
        let agent = routed_agent(
            dir.path(),
            &[
                ("default", "default", "pc1"),
                ("aux", "aux", "pc1"),
                ("cloud", "cloud", "cloud"),
            ],
        );
        // Nothing pinned: the first route of the chain is the one a turn starts on.
        assert_eq!(provider_in_force(&agent, None).as_deref(), Some("default"));

        let rows = route_rows_of(&agent);
        assert_eq!(rows.len(), 2, "two endpoints, two rows");
        let (_, markup) = routes_card(
            &rows,
            "tok",
            Some("small"),
            provider_in_force(&agent, None).as_deref(),
        );
        let json = markup.to_string();
        assert_eq!(
            json.matches("current").count(),
            1,
            "one row wears the marker: {json}"
        );
        // The count stays on the row it marks: it is the reason to pick one endpoint over another.
        assert!(
            json.contains("default · aux · 3 models · current"),
            "{json}"
        );
    }

    /// The folded-lane case of `#2246`: `providers_all` re-groups by endpoint and names the row
    /// after `default`, so a run pinned to `aux` — a lane on that same endpoint — matches no row
    /// id. The marker goes on the row whose endpoint carries the pin, and nowhere else.
    #[test]
    fn a_pin_to_a_folded_lane_marks_the_row_of_its_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let agent = routed_agent(
            dir.path(),
            &[
                ("default", "default", "pc1"),
                ("aux", "aux", "pc1"),
                ("cloud", "cloud", "cloud"),
            ],
        );
        agent.set_route(Some("aux")).unwrap();
        assert_eq!(
            provider_in_force(&agent, None).as_deref(),
            Some("default"),
            "a pin to a folded lane is the row of its endpoint"
        );

        let rows = route_rows_of(&agent);
        let json = routes_card(
            &rows,
            "tok",
            Some("small"),
            provider_in_force(&agent, None).as_deref(),
        )
        .1
        .to_string();
        assert_eq!(
            json.matches("current").count(),
            1,
            "the pin marked a second row, or none: {json}"
        );
        assert!(
            json.contains("default · aux · 3 models · current"),
            "the row of the endpoint `aux` answers on: {json}"
        );
    }

    /// `#2246`: the model card marks the model in use — the one a press on that row would keep —
    /// and the payload of every row stays what resolves the press.
    #[test]
    fn the_model_in_use_is_marked_on_the_model_step() {
        let options = vec!["small".to_string(), "big".to_string()];
        let buttons = buttons_for(&options, "tok", Some("big"));
        assert_eq!(
            buttons[1].0, "big · current",
            "the model a press would keep wears the marker: {buttons:?}"
        );
        assert_eq!(buttons[0].0, "small", "and only that one: {buttons:?}");
        assert_eq!(
            buttons[0].1, "tok:0",
            "the payload is untouched — it is what resolves the press"
        );
        assert_eq!(buttons[1].1, "tok:1");
    }

    /// The other half of `#2246`: a model name is meaningful on its route, so a model step drawn
    /// for *another* endpoint claims no model — only the card for the lane in force marks one.
    #[test]
    fn a_model_step_under_another_endpoint_marks_no_model() {
        let dir = tempfile::tempdir().unwrap();
        let agent = routed_agent(
            dir.path(),
            &[("default", "default", "pc1"), ("cloud", "cloud", "cloud")],
        );
        agent.set_model(Some("small".to_string())).unwrap();
        assert_eq!(
            model_in_force(&agent, Some("default"), None, None).as_deref(),
            Some("small")
        );
        assert_eq!(
            model_in_force(&agent, Some("cloud"), None, None),
            None,
            "the card for `cloud` claimed the model `default` answers with"
        );
    }

    /// `#1123`: one renderer, so the card a person arrives at is the card they return to — no
    /// icons, the model line, and the way out on every drawing of it.
    #[test]
    fn the_provider_card_is_icon_free_and_always_has_a_way_out() {
        let rows = vec![
            RouteRow {
                id: "default".into(),
                label: "default · pc1, aux".into(),
                models: Some(3),
            },
            RouteRow {
                id: "ollama-cloud".into(),
                label: "ollama-cloud".into(),
                models: Some(12),
            },
        ];
        let first = routes_card(&rows, "tok", Some("mmnuc/qwen4-35b-a3b"), Some("default"));
        let back = routes_card(&rows, "tok", Some("mmnuc/qwen4-35b-a3b"), Some("default"));
        assert_eq!(
            first, back,
            "the first draw and a return to it are the same card"
        );

        let (text, markup) = first;
        assert!(text.contains("model: mmnuc/qwen4-35b-a3b"), "{text}");
        assert!(text.contains("2 endpoint(s)"), "{text}");
        assert!(
            !text.chars().any(|c| matches!(c, '📡' | '🤖' | '🧩')),
            "no icon on the card: {text}"
        );

        let json = markup.to_string();
        assert!(json.contains("default · pc1, aux · 3 models"), "{json}");
        assert!(json.contains("ollama-cloud · 12 models"), "{json}");
        assert!(!json.contains("📡"), "no icon on a row: {json}");
        assert!(
            json.contains("✖ Close"),
            "every way into the card has a way out: {json}"
        );
        assert!(
            json.contains("\"tok:x\""),
            "and the way out is the close payload: {json}"
        );
    }

    /// `#1523`: a card that never reached the chat leaves no token behind. `CARDS` is keyed by
    /// token, so a failed `sendMessage` used to strand an entry no press can ever reach, for the
    /// life of the process.
    #[tokio::test]
    async fn a_card_that_never_reached_the_chat_leaves_no_token_behind() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        // A bot name of its own: `CARDS` is process-wide and the suite runs in parallel.
        let st =
            test_state_with_provider(dir.path(), "nox-undrawn", &format!("{}/v1", tg.base_url));
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox-undrawn"]);
        // Every attempt to answer is refused, so the card is never in the chat.
        tg.throttle_next("sendMessage", 3);

        let ours = || -> Vec<String> {
            cards()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(_, card)| card.bot == "nox-undrawn")
                .map(|(token, _)| token.clone())
                .collect()
        };
        // The card is minted when the lane answers `/model`, and its `sendMessage` then fails:
        // the 429 gives it a ~2 s window, so a 10 ms poll sees it before it goes.
        tg.push(serde_json::json!([update_text(730, "/model", None)]));
        let drawn = tokio::time::timeout(Duration::from_secs(10), async {
            while ours().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(drawn.is_ok(), "`/model` never drew a card");

        let gone = tokio::time::timeout(Duration::from_secs(15), async {
            while !ours().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        adapters.shutdown().await;
        assert!(
            gone.is_ok(),
            "a card that was never sent kept its token live: {:?}",
            ours()
        );
    }

    /// `#1523`: a press that turns a card into a plain message takes the card's slot with it, so
    /// the next `/model` in that chat draws a fresh card instead of rewriting the dead message.
    #[tokio::test]
    async fn a_pressed_card_stops_being_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let st = test_state_with_provider(dir.path(), "nox-slot", &format!("{}/v1", tg.base_url));
        let card = model_card(&st, "nox-slot", 95).await;
        let LaneAnswer::Card { slot, .. } = card else {
            panic!("`/model` draws a card");
        };
        let slot = slot.expect("a slot");
        // The card is in the chat, which is what gives the slot a message.
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key(&slot.key.0, 95, &tg.base_url),
                LiveCard {
                    token: slot.token.clone(),
                    message_id: 4242,
                },
            );

        // A press that answers without a keyboard (here: the ✖ Close path's "closed" arm is not
        // reachable from a bare card, so this is the Routes step with an endpoint that says
        // nothing) must clear the slot.
        let pressed = settled(
            "nox-slot",
            95,
            &tg.base_url,
            &slot.token,
            "no".into(),
            "no".into(),
        );
        assert!(pressed.redraw.is_some());
        assert!(
            card_slots()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&slot_key("nox-slot", 95, &tg.base_url))
                .is_none(),
            "a plain message kept the picker's slot"
        );
    }

    /// `#1095`: `/model` twice redraws one card instead of leaving two live ones in the chat. A
    /// picker is a prompt, and a conversation has one prompt open at a time.
    #[tokio::test]
    async fn a_second_model_command_redraws_the_card_instead_of_stacking_another() {
        let dir = tempfile::tempdir().unwrap();
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(380, "/model", None)])]).await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let first = wait_for_sends(&tg, 1).await;
        assert_eq!(first.len(), 1);
        // A second `/model`, typed after the first card exists — which is what a person does.
        tg.push(serde_json::json!([update_text(381, "/model", None)]));

        // The second card is an edit of the first, not a second message.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tg.edited.lock().unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the second /model never redrew the card: {:?}",
                tg.sent.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        adapters.shutdown().await;

        assert_eq!(tg.sent.lock().unwrap().len(), 1, "one card, not two");
        let edited = tg.edited.lock().unwrap().clone();
        assert!(edited[0].1.contains("pick the model"), "{edited:?}");
    }

    /// `#1095`: `✖ Close` takes the card out of the chat and the token out of the registry — a
    /// prompt you have finished with should not sit there with live buttons under it.
    #[tokio::test]
    async fn the_close_button_deletes_the_card() {
        let dir = tempfile::tempdir().unwrap();
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(390, "/model", None)])]).await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 1).await;
        let close = button_in(&sent[0], 2, 0).expect("a close button on the last row");

        let transport = Transport {
            client: reqwest::Client::new(),
            api_base: tg.base_url.clone(),
            token: "111:test-secret".into(),
            timeout: Duration::from_secs(2),
            message_id: Some(5),
        };
        let conv = &tg.base_url;
        let pressed = press(st.clone(), Some(transport), 42, conv, &close).await;

        assert_eq!(pressed.toast, "closed");
        // `#2198`: the delete is work, and work waits for the answer. A `✖ Close` whose
        // `deleteMessage` is slow used to hold the client's spinner open for it.
        assert!(
            tg.deleted.lock().unwrap().is_empty(),
            "the press deleted the card before it was answered: {:?}",
            tg.deleted.lock().unwrap()
        );
        let _ = delivered(pressed).await;
        assert!(
            !tg.deleted.lock().unwrap().is_empty(),
            "the card is deleted from the chat"
        );
        // A second press is the person doing what the button offered, twice (`#1127`).
        let again = press(st.clone(), None, 42, conv, &close).await;
        assert_eq!(again.toast, "closed");

        // `#1127`: with the slot gone, `/model` draws a *new* card rather than editing the dead
        // one — which is what the person saw as "no card at all".
        tg.push(serde_json::json!([update_text(391, "/model", None)]));
        let after = wait_for_sends(&tg, 2).await;
        adapters.shutdown().await;
        assert_eq!(after.len(), 2, "a second, fresh card: {after:?}");
        assert!(
            tg.edited.lock().unwrap().is_empty(),
            "no edit against the deleted message: {:?}",
            tg.edited.lock().unwrap()
        );
    }

    /// `#1127`: a press redraws the card under a *new* token, and the conversation's slot has to
    /// follow it. It did not, so `Back` → `✖ Close` deleted nothing while saying "closed", and the
    /// card stayed on screen with buttons that could not do anything.
    #[tokio::test]
    async fn a_card_that_went_back_still_closes() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::new(AtomicUsize::new(0)))]);
        let tg = FakeTelegram::start(vec![]).await;
        let chat = 42_424;
        remember(
            "tok-life",
            PendingCard {
                bot: "nox".into(),
                kind: CardKind::Models {
                    route: Some("default".into()),
                    options: vec!["small".into(), "big".into()],
                    back: true,
                    routes: vec![RouteRow {
                        id: "default".into(),
                        label: "default · pc1".into(),
                        models: Some(2),
                    }],
                    pin_route: None,
                    pin_model: None,
                },
            },
        );
        card_slots().lock().unwrap().insert(
            slot_key("nox", chat, &tg.base_url),
            LiveCard {
                token: "tok-life".into(),
                message_id: 777,
            },
        );

        // Back: the provider card is redrawn, and the slot now names the token it answers to —
        // once the message has taken the redraw, which is what `delivered` stands in for (`#2029`).
        let back = delivered(press(st.clone(), None, chat, &tg.base_url, "tok-life:b").await).await;
        assert!(back.redraw.is_some(), "Back redraws the provider card");
        let live = card_slots()
            .lock()
            .unwrap()
            .get(&slot_key("nox", chat, &tg.base_url))
            .map(|slot| slot.token.clone())
            .expect("the conversation still has a card");
        assert_ne!(live, "tok-life", "the redraw minted a new token");
        assert!(
            cards().lock().unwrap().contains_key(&live),
            "and the redrawn card is live: {live}"
        );

        // Close on the redrawn card deletes the message the slot points at.
        let transport = Transport {
            client: reqwest::Client::new(),
            api_base: tg.base_url.clone(),
            token: "111:test-secret".into(),
            timeout: Duration::from_secs(2),
            message_id: Some(5),
        };
        // `#2198`: the delete runs once the press has been answered (`delivered` stands in for
        // that, as it does for the deferred redraw above).
        let closed = delivered(
            press(
                st.clone(),
                Some(transport),
                chat,
                &tg.base_url,
                &format!("{live}:x"),
            )
            .await,
        )
        .await;
        assert_eq!(closed.toast, "closed");
        assert_eq!(
            tg.deleted.lock().unwrap().clone(),
            vec![777],
            "the card that was on screen is the one deleted"
        );
        assert!(
            !card_slots()
                .lock()
                .unwrap()
                .contains_key(&slot_key("nox", chat, &tg.base_url)),
            "and the conversation has no card left"
        );

        // And a second Close is "closed", not "no longer live".
        let again = press(st, None, chat, &tg.base_url, &format!("{live}:x")).await;
        assert_eq!(again.toast, "closed");
    }

    /// `#2029`: a `⬅ Back` whose card Telegram will not rewrite must not register the token it
    /// minted. The deferred work runs only when the card took the answer (`#1770`), so the old
    /// code left a live token in `CARDS` and in the conversation's slot while the dead buttons
    /// stayed on screen — a card nothing can press, holding the slot the next `/model` needs.
    #[tokio::test]
    async fn a_back_the_chat_would_not_rewrite_keeps_the_slot_on_the_card_it_pressed() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::new(AtomicUsize::new(0)))]);
        let tg = FakeTelegram::start(vec![]).await;
        let chat = 515_151;
        remember(
            "tok-2029",
            PendingCard {
                bot: "nox".into(),
                kind: CardKind::Models {
                    route: Some("default".into()),
                    options: vec!["small".into(), "big".into()],
                    back: true,
                    routes: vec![RouteRow {
                        id: "default".into(),
                        label: "default · pc1".into(),
                        models: Some(2),
                    }],
                    pin_route: None,
                    pin_model: None,
                },
            },
        );
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key("nox", chat, &tg.base_url),
                LiveCard {
                    token: "tok-2029".into(),
                    message_id: 888,
                },
            );

        let pressed = press(st.clone(), None, chat, &tg.base_url, "tok-2029:b").await;
        assert!(pressed.redraw.is_some(), "Back redraws the provider card");

        // The card is deleted, too old, or this bot may not edit it.
        tg.refuse_method("editMessageText");
        let query: CallbackQuery = serde_json::from_value(serde_json::json!({
            "id": "press-2029",
            "data": "tok-2029:b",
            "message": { "message_id": 888, "chat": { "id": chat, "type": "private" } },
        }))
        .expect("a callback query");
        deliver_press(
            &PressTarget {
                client: &reqwest::Client::new(),
                api_base: &tg.base_url,
                token: "111:test-secret",
                timeout: Duration::from_secs(2),
            },
            "test",
            &query,
            pressed,
            true,
        )
        .await;

        let live = card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&slot_key("nox", chat, &tg.base_url))
            .map(|slot| slot.token.clone())
            .expect("the conversation still has a card");
        assert_eq!(
            live, "tok-2029",
            "the slot was pointed at a token whose buttons are on no screen"
        );
    }

    /// `#1671`: a press that cannot mint the next card's token closes the card it pressed. `press`
    /// has already taken that card's token out of `CARDS`, so returning a stale press left a
    /// message whose buttons reach nothing and a slot naming a token nobody can press — a live
    /// looking card that is dead.
    #[tokio::test]
    async fn a_picker_that_cannot_mint_a_token_closes_the_card_it_pressed() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::new(AtomicUsize::new(0)))]);
        let chat = 987_654_321;
        let api_base = "http://127.0.0.1:9";
        remember(
            "tok-1671",
            PendingCard {
                bot: "nox".into(),
                kind: CardKind::Models {
                    route: Some("default".into()),
                    options: vec!["small".into(), "big".into()],
                    back: true,
                    routes: vec![RouteRow {
                        id: "default".into(),
                        label: "default · pc1".into(),
                        models: Some(2),
                    }],
                    pin_route: None,
                    pin_model: None,
                },
            },
        );
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key("nox", chat, api_base),
                LiveCard {
                    token: "tok-1671".into(),
                    message_id: 777,
                },
            );

        // `⬅ Back` goes to the provider step, which needs a token for the card it redraws.
        let pressed = {
            let _broken = NoCardToken::set();
            press(st.clone(), None, chat, api_base, "tok-1671:b").await
        };
        let (text, markup) = pressed
            .redraw
            .expect("the card stayed on screen with buttons that reach nothing");
        assert!(text.contains("no longer live"), "{text}");
        assert_eq!(
            markup["inline_keyboard"],
            serde_json::json!([]),
            "the dead card kept its buttons"
        );
        assert!(
            card_slots()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&slot_key("nox", chat, api_base))
                .is_none(),
            "the conversation's slot still names a token that is not in `CARDS`"
        );

        // The provider step presses the same arm from the other side. It names a route, so it needs
        // an agent that has one — `test_state_with_provider` builds an agent with none.
        let tg = FakeTelegram::start(vec![]).await;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let cfg = eclipse_core::config::ProviderConfig {
            base_url: format!("{}/v1", tg.base_url),
            model: "small".to_string(),
            ..Default::default()
        };
        let routed = Agent::new(
            Arc::new(NamedEcho {
                name: "nox".into(),
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "you are nox".into(),
            3,
        )
        .with_provider_config(cfg.clone())
        .with_routes(
            vec![eclipse_core::runtime::AgentRoute {
                name: "pc1".into(),
                label: "pc1".into(),
                config: cfg.clone(),
                provider: Arc::new(Canned),
            }],
            eclipse_core::config::ChainSource::Pinned,
        );
        let st = Arc::new(AppState::new(
            Some(Arc::new(Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            ))),
            store,
            "small".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        ));
        let mut bot_cfg = BotConfig::default();
        bot_cfg.adapter = Some("telegram".into());
        bot_cfg.token_env = Some("TG_TOKEN".into());
        st.register_bot("nox", bot_cfg, Ok(Arc::new(routed)));
        let chat = 987_654_322;
        remember(
            "tok-1671-routes",
            PendingCard {
                bot: "nox".into(),
                kind: CardKind::Routes {
                    rows: vec![RouteRow {
                        id: "pc1".into(),
                        label: "pc1".into(),
                        models: Some(1),
                    }],
                    pin_route: None,
                    pin_model: None,
                },
            },
        );
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key("nox", chat, &tg.base_url),
                LiveCard {
                    token: "tok-1671-routes".into(),
                    message_id: 778,
                },
            );
        let pressed = {
            let _broken = NoCardToken::set();
            press(st.clone(), None, chat, &tg.base_url, "tok-1671-routes:0").await
        };
        let (text, markup) = pressed
            .redraw
            .expect("the provider card stayed on screen with buttons that reach nothing");
        assert!(text.contains("no longer live"), "{text}");
        assert_eq!(
            markup["inline_keyboard"],
            serde_json::json!([]),
            "the dead provider card kept its buttons"
        );
        assert!(
            card_slots()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&slot_key("nox", chat, &tg.base_url))
                .is_none(),
            "the conversation's slot still names a token that is not in `CARDS`"
        );
    }

    /// `#1095`, re-scoped by `#2426`: the press is what makes the card a picker rather than a
    /// picture — it switches the model of the *conversation* that pressed it, answers the client,
    /// and rewrites the card into what happened. The pick lives on the session row, so the bot's
    /// lane default stays the configured model and `/new` starts clean.
    #[tokio::test]
    async fn a_pressed_model_choice_switches_the_bots_model() {
        let dir = tempfile::tempdir().unwrap();
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(370, "/model", None,)])]).await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 1).await;
        let data = button_at(&sent[0], 1).expect("a button for the second model");
        tg.push(serde_json::json!([{
            "update_id": 371,
            "callback_query": {
                "id": "press-model",
                "from": { "id": 7, "is_bot": false },
                "data": data,
                "message": { "message_id": 99, "chat": { "id": 42, "type": "private" } }
            }
        }]));

        let edits = wait_for_edits(&tg, 1).await;
        adapters.shutdown().await;

        assert!(
            tg.answered
                .lock()
                .unwrap()
                .contains(&"press-model".to_string()),
            "the client was answered: {:?}",
            tg.answered.lock().unwrap()
        );
        assert_eq!(
            edits[0].0, 99,
            "the card that was pressed is the one rewritten"
        );
        assert!(edits[0].1.contains("model: big"), "{}", edits[0].1);
        // `#2426`: the pick is the *conversation's* pin, so the row this chat is on carries it and
        // the lane default the next `/new` starts from is untouched.
        let row = lane_row(&st, "nox", 42).expect("the chat is on a conversation row");
        let pin = st
            .store
            .session_pin(&row.id)
            .expect("the store answers")
            .expect("the press wrote the session's pin");
        assert_eq!(
            pin.model.as_deref(),
            Some("big"),
            "the model the conversation answers on changed"
        );
        let bots = st.bots();
        let agent = bots.agent("nox").expect("declared");
        let agent = agent.as_ref().expect("built");
        assert_eq!(
            agent.model().as_deref(),
            Some("small"),
            "the lane default is still the configured model, so `/new` cannot inherit the pick"
        );
        assert_eq!(
            st.current_model().as_deref(),
            Some("small"),
            "the dashboard's agent is untouched by a chat"
        );
    }

    /// A message with one photo, as Telegram sends it.
    fn a_photo(file_id: &str) -> TelegramMessage {
        serde_json::from_value(serde_json::json!({
            "message_id": 41,
            "chat": { "id": 42, "type": "private" },
            "from": { "id": 7, "is_bot": false },
            "photo": [
                { "file_id": "small", "file_size": 10 },
                { "file_id": file_id, "file_size": 900 }
            ]
        }))
        .expect("a photo message")
    }

    /// `#1095`: a picture is bytes the model can look at, not a path it has to guess about. The
    /// largest size wins — the others are thumbnails the client drew.
    #[tokio::test]
    async fn a_picture_arrives_as_bytes_the_model_can_see() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![]);
        let tg = FakeTelegram::start(vec![]).await;
        // A real one-pixel JPEG: `ImagePart` checks the bytes are the picture the URL claims,
        // which is the point — a photo that arrived as something else is refused, not carried.
        use base64::Engine as _;
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(
                "/9j/4AAQSkZJRgABAQEAYABgAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0a\
                 HBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAAAA\
                 AAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AVN//2Q==",
            )
            .expect("a 1x1 JPEG");
        *tg.served.lock().unwrap() = jpeg.clone();

        let got = ingest(
            &st,
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            &a_photo("big"),
            Duration::from_secs(2),
        )
        .await;

        assert_eq!(
            got.images.len(),
            1,
            "the picture is a part, not a note; notes said {:?}",
            got.notes
        );
        assert!(got.notes.is_empty(), "{:?}", got.notes);
    }

    /// `#1138`: the attachment is downloaded *inside* the turn. It used to be ingested in the
    /// poll loop, so one large photo on a slow link froze `getUpdates` — and every chat on that
    /// token — for as long as the transfer took, up to `fetch_file`'s 300 s.
    #[tokio::test]
    async fn a_slow_attachment_does_not_stall_the_poll_loop() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![serde_json::json!([update_photo(400)])]).await;
        let held = tg.hold_download();
        tg.push(serde_json::json!([update_text(
            401,
            "the next message",
            None
        )]));

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        // An offset past the photo is the poll loop asking Telegram for more while the first
        // message's bytes are still on the wire.
        let asked_on = || {
            tg.offsets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&Some(401))
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut asked = false;
        while !asked && tokio::time::Instant::now() < deadline {
            asked = asked_on();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // What the lane had asked for *while* the download was outstanding — taken before the
        // bytes land, because asking past the photo afterwards is the one thing a stuck lane
        // will eventually do too.
        let while_downloading = tg.offsets.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // The bytes land either way before the join: a lane still waiting on the download cannot
        // be joined while this runtime — which serves the stub — is blocked in the join.
        held.add_permits(1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        adapters.shutdown().await;
        assert!(
            asked,
            "the poll loop never asked past the photo while it downloaded; offsets {while_downloading:?}"
        );
    }

    /// `#1139`: the size Telegram declares is refused before the bytes are asked for. The body
    /// used to be buffered whole and measured afterwards, which on a tmpfs `temp_dir()` is RAM
    /// spent on a file that was never going to be carried.
    #[tokio::test]
    async fn a_picture_past_the_cap_is_refused_before_its_bytes_are_fetched() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![]);
        let tg = FakeTelegram::start(vec![]).await;
        *tg.served.lock().unwrap() = b"not really a picture".to_vec();
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 61,
            "chat": { "id": 42, "type": "private" },
            "photo": [{ "file_id": "huge", "file_size": 40 * 1024 * 1024 }]
        }))
        .expect("a photo message");

        let got = ingest(
            &st,
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            &message,
            Duration::from_secs(2),
        )
        .await;

        assert!(got.images.is_empty(), "a 40 MB picture is not carried");
        assert!(
            got.notes.iter().any(|note| note.contains("past the 10 MB")),
            "{:?}",
            got.notes
        );
        assert_eq!(
            tg.downloads(),
            0,
            "the bytes were never asked for: {:?}",
            got.notes
        );
    }

    /// `#1139`: the inbox has a bound, and the oldest file is what goes — a chat that sends a
    /// screenshot every hour cannot fill a RAM-backed `/tmp` with them.
    #[test]
    fn a_full_inbox_drops_its_oldest_files() {
        let dir = tempfile::tempdir().unwrap();
        for (name, secs) in [("old.bin", 10u64), ("middle.bin", 20), ("new.bin", 30)] {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![b'x'; 10]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        }

        // 30 bytes in the directory, 10 more on the way in, room for 25: the two oldest go.
        let removed = prune_inbox(dir.path(), 10, 25, 10);

        assert_eq!(removed, 2, "the two oldest files are what leaves");
        assert!(dir.path().join("new.bin").exists());
        assert!(!dir.path().join("middle.bin").exists());
        assert!(!dir.path().join("old.bin").exists());
    }

    /// A state whose config is the file a test wrote (`#1144`): the lane reads the config the
    /// gateway was started with, not the default path for `HOME`.
    fn test_state_with_config(dir: &std::path::Path, config: std::path::PathBuf) -> Shared {
        Arc::new(
            AppState::new(
                None,
                SessionStore::new(dir.join("sessions")),
                "test-model".into(),
                None,
                WEB_TOKEN.into(),
                Duration::from_secs(3600),
            )
            .with_config_path(Some(config), None),
        )
    }

    /// `#1144`: a voice note is transcribed on the route the gateway was *started* with. The lane
    /// re-read the default config path, so a gateway given `--config` or a profile overlay — the
    /// config that built the agent it feeds — transcribed somewhere else, or nowhere.
    #[tokio::test]
    async fn a_voice_note_is_transcribed_on_the_config_the_lane_was_started_with() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        *tg.served.lock().unwrap() = eclipse_core::audio::silent_wav_one_second();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
                 [[provider.route]]\nname = \"lane-stt\"\nbase_url = \"{}\"\n\
                 model = \"whisper-from-state\"\n\n\
                 [audio]\ntranscribe = \"lane-stt\"\n",
                tg.base_url
            ),
        )
        .unwrap();
        let st = test_state_with_config(dir.path(), cfg_path);
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 88,
            "chat": { "id": 42, "type": "private" },
            "voice": { "file_id": "v1", "file_name": "memo.ogg", "duration": 1 }
        }))
        .expect("a voice message");

        let got = ingest(
            &st,
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            &message,
            Duration::from_secs(2),
        )
        .await;

        assert!(
            got.notes
                .iter()
                .any(|note| note.contains("transcribed by the lane's own config")),
            "the voice note is transcribed on the state's route: {:?}",
            got.notes
        );
    }

    // ---- voice-note audit batch (`#1871`, `#1891`, `#1892`, `#1901`) -------------------------

    /// A config file with one `[audio] transcribe` route and, optionally, a ceiling.
    fn write_audio_config(
        dir: &std::path::Path,
        stt_base: &str,
        max_seconds: Option<u64>,
    ) -> PathBuf {
        let path = dir.join("config.toml");
        let ceiling = max_seconds
            .map(|secs| format!("\nmax_seconds = {secs}"))
            .unwrap_or_default();
        std::fs::write(
            &path,
            format!(
                "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
                 [[provider.route]]\nname = \"lane-stt\"\nbase_url = \"{stt_base}\"\n\
                 model = \"whisper-from-state\"\n\n\
                 [audio]\ntranscribe = \"lane-stt\"{ceiling}\n"
            ),
        )
        .unwrap();
        path
    }

    /// A one-connection STT endpoint that hands back the request it was sent (`#1901`).
    async fn capturing_stt() -> (String, tokio::sync::oneshot::Receiver<Vec<u8>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut need: Option<usize> = None;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if need.is_none() {
                    if let Some(idx) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&raw[..idx]).to_ascii_lowercase();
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
            let body = r#"{"text":"heard"}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(body.as_bytes()).await;
            let _ = tx.send(raw);
        });
        (base, rx)
    }

    /// A silent PCM WAV of `seconds` (16 kHz, 16-bit mono). `silent_wav_seconds` in
    /// `eclipse-core` is `cfg(test)`, so it is not visible from this crate.
    fn wav_of_seconds(seconds: u32) -> Vec<u8> {
        let byte_rate: u32 = 16_000 * 2;
        let data = byte_rate * seconds;
        let mut out = Vec::with_capacity(44 + data as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&16_000u32.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data.to_le_bytes());
        out.resize(44 + data as usize, 0);
        out
    }

    /// `#1871`: the number handed to `transcribe_bytes` is the config's, tightened to the chat
    /// ceiling — it used to be a literal `300`.
    #[test]
    fn a_voice_note_ceiling_is_the_config_tightened_to_the_chat_bound() {
        let mut cfg = eclipse_core::config::Config::default();
        cfg.audio.max_seconds = 60;
        assert_eq!(voice_ceiling(&cfg), 60);
        cfg.audio.max_seconds = 600;
        assert_eq!(voice_ceiling(&cfg), 300);
    }

    /// `#1871`: an over-cap note says why, in the message's notes, instead of printing the reason
    /// to stderr and saying the same "not transcribed" an install with no route says.
    #[tokio::test]
    async fn a_voice_note_over_the_configured_ceiling_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        *tg.served.lock().unwrap() = wav_of_seconds(3);
        let cfg_path = write_audio_config(dir.path(), "http://127.0.0.1:9/v1", Some(1));
        let st = test_state_with_config(dir.path(), cfg_path);
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 90,
            "chat": { "id": 42, "type": "private" },
            "voice": { "file_id": "v1", "file_name": "memo.wav", "duration": 3 }
        }))
        .expect("a voice message");

        let got = ingest(
            &st,
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            &message,
            Duration::from_secs(2),
        )
        .await;

        let note = got
            .notes
            .iter()
            .find(|note| note.contains("could not be transcribed"))
            .unwrap_or_else(|| panic!("the refusal is not in the notes: {:?}", got.notes));
        assert!(
            note.contains("max_seconds") && note.contains("(1s)"),
            "the note names the ceiling that refused it: {note}"
        );
    }

    /// `#1892`: a voice note over the audio ceiling is refused from its declared size — no
    /// download into RAM and again into tmpfs for a result knowable before the request.
    #[tokio::test]
    async fn a_voice_note_over_the_audio_ceiling_is_refused_from_its_declared_size() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let cfg_path = write_audio_config(dir.path(), "http://127.0.0.1:9/v1", None);
        let st = test_state_with_config(dir.path(), cfg_path);
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 91,
            "chat": { "id": 42, "type": "private" },
            "voice": {
                "file_id": "v1",
                "file_name": "long.ogg",
                "duration": 900,
                "file_size": eclipse_core::audio::MAX_AUDIO_BYTES + 1
            }
        }))
        .expect("a voice message");

        let got = ingest(
            &st,
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            &message,
            Duration::from_secs(2),
        )
        .await;

        assert_eq!(
            tg.downloads.load(Ordering::SeqCst),
            0,
            "the note was fetched to find out what its size already said"
        );
        assert!(
            got.notes
                .iter()
                .any(|note| note.contains("past the 25 MB a transcription can carry")),
            "{:?}",
            got.notes
        );
    }

    /// `#1892`: with no transcription lane, the same note is still kept as a file — the ceiling is
    /// the lane's, not this lane's opinion about size.
    #[tokio::test]
    async fn a_big_voice_note_is_still_kept_when_no_lane_would_transcribe_it() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        *tg.served.lock().unwrap() = b"OggS\0\x02\0\0".to_vec();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let st = test_state_with_config(dir.path(), cfg_path);
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 92,
            "chat": { "id": 42, "type": "private" },
            "voice": {
                "file_id": "v1",
                "file_name": "long.ogg",
                "duration": 900,
                "file_size": eclipse_core::audio::MAX_AUDIO_BYTES + 1
            }
        }))
        .expect("a voice message");

        ingest(
            &st,
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            &message,
            Duration::from_secs(2),
        )
        .await;

        assert_eq!(
            tg.downloads.load(Ordering::SeqCst),
            1,
            "a file no lane would transcribe is still a file the model can be told about"
        );
    }

    /// `#1901`: the inbound test used to accept any request body. The uploaded filename, the
    /// configured model and the audio bytes are now what it asserts.
    #[tokio::test]
    async fn a_voice_note_is_uploaded_with_its_name_model_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let wav = eclipse_core::audio::silent_wav_one_second();
        *tg.served.lock().unwrap() = wav.clone();
        let (stt_base, heard_rx) = capturing_stt().await;
        let cfg_path = write_audio_config(dir.path(), &stt_base, None);
        let st = test_state_with_config(dir.path(), cfg_path);
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 93,
            "chat": { "id": 42, "type": "private" },
            "voice": { "file_id": "v1", "file_name": "memo.wav", "duration": 1 }
        }))
        .expect("a voice message");

        let got = ingest(
            &st,
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            &message,
            Duration::from_secs(2),
        )
        .await;

        let raw = heard_rx
            .await
            .expect("the transcription endpoint was never asked");
        let head = String::from_utf8_lossy(&raw);
        assert!(head.contains("filename=\"memo.wav\""), "{head}");
        assert!(
            head.contains("whisper-from-state"),
            "the configured model is the one the lane asks for: {head}"
        );
        assert!(
            raw.windows(wav.len())
                .any(|window| window == wav.as_slice()),
            "the bytes uploaded are not the bytes that arrived"
        );
        assert!(
            got.notes.iter().any(|note| note.contains("heard")),
            "{:?}",
            got.notes
        );
    }

    /// `ECLIPSE_FFMPEG` is process-global, so the two tests that depend on the converter take this
    /// gate (`#1901`).
    fn converter_gate() -> &'static tokio::sync::Mutex<()> {
        static GATE: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        GATE.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    /// `#1901`: `to_voice_container` used to be unreachable from the suite — the outbound test
    /// wrote an `OggS` stub, so deleting the conversion call left it green. A WAV now goes through
    /// a fake converter and must leave as `sendVoice` under an `.ogg` name.
    #[tokio::test]
    async fn a_wav_is_converted_and_leaves_as_a_voice_bubble() {
        use std::os::unix::fs::PermissionsExt as _;
        let _gate = converter_gate().lock().await;
        let dir = tempfile::tempdir().unwrap();
        let converter = dir.path().join("ffmpeg");
        std::fs::write(
            &converter,
            "#!/bin/sh\nin=\"\"; out=\"\"; prev=\"\"\nfor arg in \"$@\"; do\n  \
             if [ \"$prev\" = \"-i\" ]; then in=\"$arg\"; fi\n  out=\"$arg\"; prev=\"$arg\"\ndone\n\
             cp \"$in\" \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&converter, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tg = FakeTelegram::start(vec![]).await;
        let wav = dir.path().join("speech-1.wav");
        std::fs::write(&wav, eclipse_core::audio::silent_wav_one_second()).unwrap();

        std::env::set_var("ECLIPSE_FFMPEG", &converter);
        let sent = send_file(
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            42,
            None,
            wav.to_str().unwrap(),
        )
        .await;
        std::env::remove_var("ECLIPSE_FFMPEG");
        sent.expect("the upload is answered");

        let uploaded = tg.uploaded.lock().unwrap().clone();
        assert_eq!(uploaded.len(), 1, "{uploaded:?}");
        assert_eq!(
            uploaded[0].0, "sendVoice",
            "a WAV is converted before it is sent: {uploaded:?}"
        );
        assert!(
            uploaded[0].1.ends_with(".ogg"),
            "a voice bubble is named `.ogg`: {uploaded:?}"
        );
    }

    /// `#1095`: everything that is not a picture lands on disk, and the prompt carries the path —
    /// a model that has a file tool can open it, and the transcript keeps where it was.
    #[tokio::test]
    async fn a_document_arrives_on_disk_and_the_prompt_says_where() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![]);
        let tg = FakeTelegram::start(vec![]).await;
        *tg.served.lock().unwrap() = b"a,b\n1,2\n".to_vec();
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 77,
            "chat": { "id": 42, "type": "private" },
            "document": {
                "file_id": "d1",
                "file_name": "rows.csv",
                "mime_type": "text/csv"
            }
        }))
        .expect("a document message");

        let got = ingest(
            &st,
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            &message,
            Duration::from_secs(2),
        )
        .await;

        assert_eq!(got.notes.len(), 1, "{:?}", got.notes);
        assert!(got.notes[0].contains("77-rows.csv"), "{}", got.notes[0]);
        assert!(
            got.notes[0].contains("text/csv") || got.notes[0].contains("file"),
            "{}",
            got.notes[0]
        );
        let path = got.notes[0].rsplit("at ").next().unwrap_or("").trim();
        assert!(
            std::path::Path::new(path).exists(),
            "the file is on disk at {path}"
        );
        assert_eq!(std::fs::read(path).unwrap(), b"a,b\n1,2\n");
    }

    /// `#1095`: a `MEDIA:` line a reply writes is a file handed to the chat. A picture goes as a
    /// picture; anything else as a document, because `sendVideo` re-encodes on some clients.
    #[tokio::test]
    async fn a_file_a_reply_hands_over_is_uploaded() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let png = dir.path().join("plate.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();

        send_file(
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            42,
            None,
            png.to_str().unwrap(),
        )
        .await
        .expect("the upload is answered");

        let uploaded = tg.uploaded.lock().unwrap().clone();
        assert_eq!(uploaded.len(), 1, "{uploaded:?}");
        assert_eq!(uploaded[0].0, "sendPhoto");
        assert_eq!(uploaded[0].1, "plate.png");
    }

    /// `#1095`: the lane publishes what it serves, so the client's "/" menu is the table rather
    /// than an empty list. A command the lane does not have must not be in it.
    #[tokio::test]
    async fn the_lane_publishes_its_commands_to_the_client_menu() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", calls)]);
        let tg = FakeTelegram::start(vec![]).await;
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tg.published.lock().unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no menu was published"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        adapters.shutdown().await;

        let published = tg.published.lock().unwrap().clone();
        assert!(published.contains(&"help".to_string()), "{published:?}");
        assert!(published.contains(&"stop".to_string()), "{published:?}");
        // `#1494`: `/resume` is the lane's own — a numbered list, not a picker — so it is served
        // and the client menu offers it.
        assert!(
            published.contains(&"resume".to_string()),
            "a command the lane answers itself is advertised: {published:?}"
        );
        assert!(
            !published.contains(&"clear".to_string()),
            "a command the lane does not serve is not advertised: {published:?}"
        );
        assert!(
            published.iter().all(|c| !c.starts_with('/')),
            "Telegram spells the word without its slash: {published:?}"
        );
    }

    /// `#1095`: an edit arrives as its own update. Re-running it would spend a turn and leave two
    /// answers to one message, so the lane says which it is — in one line.
    #[tokio::test]
    async fn an_edited_message_is_answered_instead_of_silently_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 380,
            "edited_message": {
                "message_id": 41,
                "chat": { "id": 42, "type": "private" },
                "from": { "id": 7, "is_bot": false },
                "text": "deploy the thing"
            }
        }])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "an edit is not a turn");
        assert!(
            sent[0].text.contains("an edit is not a new message"),
            "{}",
            sent[0].text
        );
    }

    /// `#2273`: an edit in a forum topic is answered in that topic. The `edited_message` carries
    /// its `message_thread_id`, and the reply had been dropping it — the answer landed in General,
    /// away from the conversation it belonged to.
    #[tokio::test]
    async fn an_edit_in_a_forum_topic_is_answered_in_that_topic() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 381,
            "edited_message": {
                "message_id": 41,
                "chat": { "id": -1001, "type": "supergroup" },
                "from": { "id": 7, "is_bot": false },
                "text": "deploy the thing",
                "message_thread_id": 17
            }
        }])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert_eq!(
            sent[0].thread,
            Some(17),
            "the answer stays in the topic: {sent:?}"
        );
    }

    /// A gate on this lane, pointed at the stub, with a one-second deadline.
    fn gate_on(tg: &FakeTelegram) -> Arc<TelegramApprover> {
        gate_in_session(tg, "s-test")
    }

    fn gate_in_session(tg: &FakeTelegram, session: &str) -> Arc<TelegramApprover> {
        gate_in_chat(tg, session, 42)
    }

    /// A gate on this lane, answering in `chat` (`#1145`: a grant is scoped to the conversation).
    fn gate_in_chat(tg: &FakeTelegram, session: &str, chat: i64) -> Arc<TelegramApprover> {
        gate_on_lane(tg, session, chat, true)
    }

    /// The same gate on a group (`#1771`): `dm: false` is what the card reads to decide whether the
    /// arguments are the person's business alone.
    fn gate_in_group(tg: &FakeTelegram, session: &str, chat: i64) -> Arc<TelegramApprover> {
        gate_on_lane(tg, session, chat, false)
    }

    /// The same gate in the bot's own DM with `[gateway] tool_display` chosen (`#2272`): the card
    /// reads that key for how much of the call it carries.
    fn gate_showing(
        tg: &FakeTelegram,
        session: &str,
        chat: i64,
        display: eclipse_core::config::ToolDisplay,
    ) -> Arc<TelegramApprover> {
        Arc::new(TelegramApprover {
            session: session.to_string(),
            lane: Lane {
                client: reqwest::Client::new(),
                api_base: tg.base_url.clone(),
                token: "111:test-secret".into(),
                bot: "nox".into(),
                chat_id: chat,
                thread: None,
                timeout: Duration::from_secs(2),
                gate: Duration::from_secs(1),
                dm: true,
                requester: None,
            },
            last: std::sync::Mutex::new(None),
            display,
        })
    }

    fn gate_on_lane(
        tg: &FakeTelegram,
        session: &str,
        chat: i64,
        dm: bool,
    ) -> Arc<TelegramApprover> {
        Arc::new(TelegramApprover {
            session: session.to_string(),
            lane: Lane {
                client: reqwest::Client::new(),
                api_base: tg.base_url.clone(),
                token: "111:test-secret".into(),
                bot: "nox".into(),
                chat_id: chat,
                thread: None,
                timeout: Duration::from_secs(2),
                gate: Duration::from_secs(1),
                dm,
                requester: None,
            },
            last: std::sync::Mutex::new(None),
            // The default: what a config that sets nothing draws (`#2272`).
            display: Default::default(),
        })
    }

    /// `#2137`: a press that awaited a provider must not take the slot back from a card drawn
    /// while it was waiting. The slot is what `✖ Close` deletes by, and the newer card is the one
    /// on screen.
    #[test]
    fn a_redraw_whose_slot_moved_on_does_not_take_the_slot_back() {
        let bot = "slot-2137-bot";
        let chat = 987_654_901_i64;
        let base = "http://127.0.0.1:9";
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key(bot, chat, base),
                LiveCard {
                    token: "newer".to_string(),
                    message_id: 5,
                },
            );
        let now = || {
            card_slots()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&slot_key(bot, chat, base))
                .map(|slot| slot.token.clone())
        };

        assert!(
            !slot_still_names(bot, chat, base, "pressed"),
            "the slot was read as naming a card it had already left"
        );
        retoken(bot, chat, base, "pressed", "redrawn");
        assert_eq!(
            now().as_deref(),
            Some("newer"),
            "a press on a card the chat had left took the slot back from the one on screen"
        );

        // The press that *is* the slot's card still redraws it, and the slot follows the token
        // the chat can now press.
        assert!(slot_still_names(bot, chat, base, "newer"));
        retoken(bot, chat, base, "newer", "redrawn");
        assert_eq!(now().as_deref(), Some("redrawn"));
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&slot_key(bot, chat, base));
    }

    /// `#2199`: a provider press whose endpoint came back empty or refused is still a press on a
    /// card the conversation has left. `settled` left the newer slot alone but returned a redraw,
    /// so `deliver_press` rewrote the newer card in place and stripped its buttons. The guard
    /// runs on every way `models_on` can answer, so the older press redraws nothing.
    #[tokio::test]
    async fn a_provider_press_that_lost_the_slot_redraws_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let chat = 987_654_903_i64;
        let api_base = "http://127.0.0.1:9";
        // A provider card for a route the bot does not have — the shape of a press whose list
        // never arrives — and the chat has already moved to another card.
        remember(
            "tok-2199",
            PendingCard {
                bot: "nox".into(),
                kind: CardKind::Routes {
                    rows: vec![RouteRow {
                        id: "default".into(),
                        label: "default · pc1".into(),
                        models: None,
                    }],
                    pin_route: None,
                    pin_model: None,
                },
            },
        );
        // `/model` drew a newer card in the same chat while the list was being asked for.
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key("nox", chat, api_base),
                LiveCard {
                    token: "tok-newer".into(),
                    message_id: 88,
                },
            );

        let pressed = press(st, None, chat, api_base, "tok-2199:0").await;
        assert!(
            pressed.redraw.is_none(),
            "the older press rewrote the newer card: {:?}",
            pressed.redraw
        );
        assert_eq!(
            card_slots()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&slot_key("nox", chat, api_base))
                .map(|slot| slot.token.clone())
                .as_deref(),
            Some("tok-newer"),
            "the older press moved the conversation's slot"
        );
    }

    /// `#1095`: the approval gate is a card. A press is the person's answer — and the log says
    /// so — while a card nobody answers is refused by the lane's clock, which the log says
    /// instead. That is `#848`'s distinction, kept while the lane gained a way to ask.
    #[tokio::test]
    async fn a_gate_press_allows_the_call_and_is_recorded_as_the_persons_answer() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", calls)]);
        let tg = FakeTelegram::start(vec![]).await;
        // A chat of its own: a standing grant is process-global (`nox`, chat, `shell`) and two
        // other tests grant `(nox, 42, shell)` while they run, which answered this card without
        // sending one.
        let gate = gate_in_chat(&tg, "s-test", 45);
        let pending = Pending::new("", "shell", "rm -rf /tmp/x".to_string(), String::new());

        let asked = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        let data = button_at(&sent[0], 0).expect("an Allow button");
        let pressed = delivered(press(st.clone(), None, 45, &tg.base_url, &data).await).await;
        assert_eq!(
            pressed.redraw.expect("the card is rewritten").0,
            "✅ allowed — running it"
        );

        let answered = asked.await.unwrap();
        assert!(
            matches!(answered.decision, Decision::Allow),
            "a press allows: {:?}",
            answered.decision
        );
        assert!(
            matches!(answered.by, Decider::User),
            "the press is the person's answer, not the lane's rule"
        );
    }

    /// `#1771`: a group card is read by everyone in the group, and a tool's arguments are a command
    /// line — a path, a flag, sometimes a credential on one. They stay in the DM; the card keeps the
    /// words that say what the call touches, escaped for the parser it is sent with.
    #[tokio::test]
    async fn a_group_card_leaves_the_arguments_out_and_escapes_the_summary() {
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_in_group(&tg, "s-group-card", 71);
        let pending = Pending::new(
            "",
            "shell",
            "read deploy_keys.txt".to_string(),
            "--profile staging /srv/app/app.jar".to_string(),
        );
        let asked = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        assert!(
            !sent[0].text.contains("staging"),
            "the arguments are in a group card: {}",
            sent[0].text
        );
        assert!(
            sent[0].text.contains("read deploy_keys.txt"),
            "the summary is escaped for HTML, or a filename is a 400 waiting to happen: {}",
            sent[0].text
        );
        assert_eq!(
            sent[0].parse_mode.as_deref(),
            Some("HTML"),
            "`#2413`: the approval card is drawn as an HTML card"
        );
        // Nobody presses: the lane's clock answers, which is the card's own deadline and not a
        // failure of this test.
        let _ = asked.await.unwrap();
    }

    /// `#2413`: the approval card reads like the progress block's tool cards — a bold title, the
    /// arguments in a `<pre>` block, and beneath it only the summary lines neither of those
    /// already says. For `execute_code` that is the policy part alone: the header line repeats the
    /// title and the program lines repeat the code block.
    #[test]
    fn an_approval_card_puts_the_arguments_in_a_pre_block_and_keeps_only_the_policy_lines() {
        let code = "import os\nprint(os.getcwd())";
        let summary = format!(
            "execute_code python3: 2 line(s), 31 chars, abcd —\nmay call without another card: \
             read_file, shell\nshell: yes — this script may run programs, under the same policy \
             and sandbox `shell` gets, and it will not ask again\n{code}"
        );
        let args = serde_json::json!({"code": code, "language": "python3"}).to_string();
        let html = gate_card_html("🐍", "execute_code", &summary, &args);

        assert!(
            html.starts_with("<b>🔐 🐍 execute_code wants to run</b>"),
            "{html}"
        );
        assert!(
            html.contains("<pre>"),
            "the arguments are a code block: {html}"
        );
        assert!(
            html.contains("code:\nimport os\nprint(os.getcwd())"),
            "{html}"
        );
        assert!(
            !html.contains("2 line(s)"),
            "the header line is dropped — the title says it: {html}"
        );
        assert!(
            html.matches("print(os.getcwd())").count() == 1,
            "the program is in the card once, not in the quote panel too: {html}"
        );
        let quote = html.split("<blockquote>").nth(1).expect("the policy lines");
        assert!(
            quote.starts_with("may call without another card:"),
            "{html}"
        );
        assert!(
            quote.contains("sandbox <code>shell</code> gets"),
            "a backticked word renders as code, not as backticks: {html}"
        );
        assert!(quote.ends_with("</blockquote>"), "{html}");
    }

    /// `#2413`: a card whose summary adds nothing beyond the title renders no quote panel at all —
    /// the default `describe_call` is the tool name and its arguments, which the title and the
    /// code block already carry.
    #[test]
    fn an_approval_card_whose_summary_adds_nothing_has_no_quote_panel() {
        let args = serde_json::json!({"command": "ls -la", "timeout": 30}).to_string();
        let summary = format!("shell {args}");
        let html = gate_card_html("💻", "shell", &summary, &args);

        assert!(
            html.contains("<pre>command: ls -la\ntimeout: 30</pre>"),
            "{html}"
        );
        assert!(
            !html.contains("<blockquote>"),
            "an empty quote panel is furniture: {html}"
        );

        let hidden = gate_card_html("💻", "shell", &summary, "");
        assert!(
            hidden.ends_with("</b>"),
            "hidden arguments leave no block: {hidden}"
        );
    }

    /// `#2413`: everything a person typed is escaped before it reaches the parser — a command with
    /// `<`, `>` or `&` in it must render, because a 400 here downgrades the whole card to plain
    /// text and the arguments are the part a person is deciding on.
    #[test]
    fn an_approval_card_escapes_the_arguments_and_the_summary() {
        let args = serde_json::json!({"path": "a<b>.txt", "content": "<script>&"}).to_string();
        let summary = "write 12 bytes to a<b>.txt".to_string();
        let html = gate_card_html("📝", "write_file", &summary, &args);

        assert!(html.contains("path: a&lt;b&gt;.txt"), "{html}");
        assert!(html.contains("content: &lt;script&gt;&amp;"), "{html}");
        assert!(html.contains("write 12 bytes to a&lt;b&gt;.txt"), "{html}");
        assert!(
            !html.contains("<script>"),
            "nothing raw reaches the parser: {html}"
        );
    }

    /// The other half of `#1771`: in a DM the arguments are shown, because the person who asked the
    /// question is the card's only reader.
    #[tokio::test]
    async fn a_dm_card_still_shows_the_arguments_the_call_would_run_with() {
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_in_chat(&tg, "s-dm-card", 72);
        let pending = Pending::new(
            "",
            "shell",
            "read the app secrets".to_string(),
            "--profile staging /srv/app/app.jar".to_string(),
        );
        let asked = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        assert!(
            sent[0].text.contains("--profile staging /srv/app/app.jar"),
            "a DM card names the arguments it is about to run: {}",
            sent[0].text
        );
        let _ = asked.await.unwrap();
    }

    /// `#2272`: `[gateway] tool_display = "full"` means the whole call, on the card as in the
    /// block. The DM card clipped at 400 units regardless, so the tail of a command — the flag,
    /// the path — was hidden at exactly the moment a person was deciding whether to allow it.
    #[tokio::test]
    async fn a_full_tool_display_card_carries_the_arguments_past_four_hundred_units() {
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_showing(
            &tg,
            "s-full-card",
            73,
            eclipse_core::config::ToolDisplay::Full,
        );
        let tail = "--verify-on-the-far-side-of-the-four-hundredth-unit";
        let mut args = String::from("--profile staging ");
        while args.chars().count() < 420 {
            args.push_str("/srv/app/lib/");
        }
        args.push_str(tail);
        let pending = Pending::new("", "shell", "deploy the app".to_string(), args);
        let asked = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        assert!(
            sent[0].text.contains(tail),
            "`full` stopped at 400 units and hid the end of the call: {}",
            sent[0].text
        );
        let _ = asked.await.unwrap();
    }

    /// The other direction of `#2272`: `tool_display = "hidden"` draws no call in the block, so
    /// the card draws none of what that call was handed either — it still names the tool and what
    /// the call touches, which is the question the card asks.
    #[tokio::test]
    async fn a_hidden_tool_display_card_carries_no_arguments() {
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_showing(
            &tg,
            "s-hidden-card",
            74,
            eclipse_core::config::ToolDisplay::Hidden,
        );
        let pending = Pending::new(
            "",
            "shell",
            "read the app secrets".to_string(),
            "--profile staging /srv/app/app.jar".to_string(),
        );
        let asked = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        assert!(
            sent[0].text.contains("read the app secrets"),
            "the card still asks the question: {}",
            sent[0].text
        );
        assert!(
            !sent[0].text.contains("staging"),
            "a hidden call's arguments reached the card: {}",
            sent[0].text
        );
        let _ = asked.await.unwrap();
    }

    /// `#1095`: "allow for this session" is a standing grant — the same tool in the same
    /// session does not draw a card again, while another session still asks. A card on every
    /// call of a long task is a card nobody reads.
    #[tokio::test]
    async fn allowing_for_the_session_stops_the_next_card_for_that_tool() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", calls)]);
        let tg = FakeTelegram::start(vec![]).await;
        // A chat id of its own: the grant map is process-global and keyed `(bot, chat, tool)`, and
        // another test in this binary grants `("nox", 42, "shell")` for its own `/new` press. Two
        // tests on one key made this one pass or fail on scheduling rather than on the rule it
        // states — `cargo test` runs them in parallel, and it failed every time here.
        let gate = gate_in_chat(&tg, "session-with-a-grant", 43);

        let asked = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move {
                gate.decide(&Pending::new(
                    "",
                    "shell",
                    "rm -rf /tmp/x".to_string(),
                    String::new(),
                ))
                .await
            }
        });
        let sent = wait_for_sends(&tg, 1).await;
        let data = button_in(&sent[0], 0, 1).expect("an 'allow for this session' button");
        let _ = delivered(press(st.clone(), None, 43, &tg.base_url, &data).await).await;
        assert!(matches!(asked.await.unwrap(), Decision::Allow));

        // The same tool, the same session: no card, still a yes.
        let again = gate
            .decide(&Pending::new(
                "",
                "shell",
                "rm -rf /tmp/y".to_string(),
                String::new(),
            ))
            .await;
        assert!(matches!(again, Decision::Allow));
        assert_eq!(
            tg.sent.lock().unwrap().len(),
            1,
            "the second call drew no card"
        );

        // Another conversation gets its own card (`#1145`): the grant belongs to the chat the
        // press was made in, not to the bot — one session id is every chat that bot answers.
        let other = gate_in_chat(&tg, "s-test", 7);
        let elsewhere = other
            .decide(&Pending::new(
                "",
                "shell",
                "rm -rf /tmp/z".to_string(),
                String::new(),
            ))
            .await;
        assert!(
            matches!(elsewhere, Decision::Deny(_)),
            "nobody pressed there"
        );
        assert_eq!(tg.sent.lock().unwrap().len(), 2, "the other chat was asked");
        // Leave the map as it was found: the grant is process-global, not per-test.
        forget_grants("nox", 43);
    }

    /// `#1145`: "allow for this session" is scoped to the conversation it was pressed in. The key
    /// used to be the bot's *session id*, and `bot_session` is one row per bot — so in a group
    /// chat one press auto-approved that tool for the same bot in every allowed chat, including a
    /// DM with a different person, and the label said "this session".
    #[tokio::test]
    async fn a_session_grant_covers_only_the_chat_it_was_pressed_in() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![]).await;
        // Both gates answer for the *same* bot session, which is what the old key was: only the
        // chat differs.
        let here = gate_in_chat(&tg, "s-shared", 42);
        let there = gate_in_chat(&tg, "s-shared", 7);

        let asked = tokio::spawn({
            let gate = Arc::clone(&here);
            async move {
                gate.decide(&Pending::new(
                    "",
                    "write_file",
                    "notes.md".to_string(),
                    String::new(),
                ))
                .await
            }
        });
        let sent = wait_for_sends(&tg, 1).await;
        let data = button_in(&sent[0], 0, 1).expect("an 'allow for this session' button");
        let _ = delivered(press(st.clone(), None, 42, &tg.base_url, &data).await).await;
        assert!(matches!(asked.await.unwrap(), Decision::Allow));

        // The same conversation does not ask again: that is what the button offered.
        let again = here
            .decide(&Pending::new(
                "",
                "write_file",
                "other.md".to_string(),
                String::new(),
            ))
            .await;
        assert!(matches!(again, Decision::Allow));

        // The other chat is a different conversation, even on the same bot session.
        let elsewhere = there
            .decide(&Pending::new(
                "",
                "write_file",
                "theirs.md".to_string(),
                String::new(),
            ))
            .await;
        assert!(
            matches!(elsewhere, Decision::Deny(_)),
            "nobody pressed in that chat"
        );
        assert_eq!(
            tg.sent.lock().unwrap().len(),
            2,
            "the other chat was asked for its own answer"
        );
    }

    // ---------------------------------------------------------------------------------------
    // `#1494`: the lane holds a pointer per conversation, so a chat can be moved onto a
    // conversation the CLI or the dashboard wrote. `/resume` is how it gets there, and `/new`
    // drops the pointer instead of filing a row it does not own.
    // ---------------------------------------------------------------------------------------

    /// `#1494`: the conversation a chat resumes is the one its next turn lands in — the store's
    /// row, not a copy of it, and not a new one beside it.
    #[tokio::test]
    async fn a_resumed_conversation_takes_the_next_message() {
        let dir = tempfile::tempdir().unwrap();
        let mine = "1796939987426-1677740-6";
        let tg = FakeTelegram::start(vec![
            serde_json::json!([update_text(710, "/resume", None)]),
            serde_json::json!([update_text(711, "/resume 1", None)]),
            serde_json::json!([update_text(712, "hello from the lane", None)]),
        ])
        .await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));
        st.store
            .append(mine, &Message::user("asked on the command line"))
            .unwrap();
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 3).await;
        // The row is waited for *before* the shutdown: the reply is sent first, the turn is filed
        // after it, and a shutdown at the send count cuts the write. That was the CI flake — the
        // wait belongs here, on the effect, not after the lane was already gone.
        wait_for_stored(&st, mine, "hello from the lane").await;
        adapters.shutdown().await;

        assert!(
            sent.iter()
                .any(|s| s.text.contains("1. ") && s.text.contains(mine)),
            "a numbered list that names the row: {:?}",
            sent.iter().map(|s| s.text.clone()).collect::<Vec<_>>()
        );
        assert!(
            sent.iter()
                .any(|s| s.text.contains("this chat is on") && s.text.contains(mine)),
            "the move says where it went: {:?}",
            sent.iter().map(|s| s.text.clone()).collect::<Vec<_>>()
        );
        assert_eq!(
            st.store.lane_pointer("nox", 42).unwrap().as_deref(),
            Some(mine),
            "the chat is pointed at the conversation the list offered"
        );
        // The wait already held the assistant reply, so this is the record the resumed turn filed.
        let stored = st.store.load_records(mine).unwrap();
        assert!(
            stored
                .iter()
                .any(|r| r.message.role == eclipse_core::message::Role::Assistant
                    && r.message
                        .content
                        .as_deref()
                        .is_some_and(|body| body.contains("hello from the lane"))),
            "the reply landed in that row: {stored:?}"
        );
    }

    /// `#1494`: `/new` pointed at a person's own conversation drops the pointer and files nothing.
    /// The row is the thing that must survive; the pointer is the only thing this may take.
    #[tokio::test]
    async fn new_on_a_shared_row_drops_the_pointer_and_leaves_the_row_open() {
        let dir = tempfile::tempdir().unwrap();
        let mine = "1796939987426-1677740-6";
        // `#1506`: a number is only meaningful against the list the chat was shown, so the chat
        // lists before it picks — which is also what a person does.
        let tg = FakeTelegram::start(vec![
            serde_json::json!([update_text(719, "/resume", None)]),
            serde_json::json!([update_text(720, "/resume 1", None)]),
            serde_json::json!([update_text(721, "/new", None)]),
        ])
        .await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));
        st.store.append(mine, &Message::user("mine")).unwrap();
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 3).await;
        adapters.shutdown().await;

        assert!(
            sent.iter()
                .any(|s| s.text.contains("not mine to file") && s.text.contains(mine)),
            "it says what it did not do: {:?}",
            sent.iter().map(|s| s.text.clone()).collect::<Vec<_>>()
        );
        assert!(
            sent.iter().all(|s| s.markup.is_none()),
            "nothing to confirm: nothing was filed"
        );
        assert_eq!(
            st.store.lane_pointer("nox", 42).unwrap(),
            None,
            "the pointer went"
        );
        assert!(
            st.store.list().unwrap().iter().any(|s| s.id == mine),
            "and the conversation is still open"
        );
    }

    /// The numbered list and the number are the same list: `/resume <n>` moves the chat onto the
    /// row the list drew at `n`, and only in the chat that asked.
    #[tokio::test]
    async fn the_numbered_list_and_the_number_agree_per_chat() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let first = st.store.new_id();
        st.store
            .append(&first, &Message::user("the older one"))
            .unwrap();
        let second = st.store.new_id();
        st.store
            .append(&second, &Message::user("the newer one"))
            .unwrap();
        let rows = st.store.list().unwrap();
        assert_eq!(rows[0].id, second, "newest first, as every listing is");

        let listed = resume_in_lane(&st, "nox", 42, "").await;
        let LaneAnswer::Text(text) = listed else {
            panic!("a list is a message");
        };
        assert!(text.contains("1. ") && text.contains("2. "), "{text}");
        assert!(
            text.find(&second).unwrap_or(usize::MAX) < text.find(&first).unwrap_or(0),
            "row 1 is the newest: {text}"
        );

        let moved = resume_in_lane(&st, "nox", 42, "1").await;
        assert!(
            matches!(&moved, LaneAnswer::Text(t) if t.contains(&second)),
            "the read-out names the row it moved to"
        );
        assert_eq!(
            st.store.lane_pointer("nox", 42).unwrap().as_deref(),
            Some(second.as_str())
        );

        // The group is a different conversation: moving it does not move the DM.
        let moved = resume_in_lane(&st, "nox", -1001, &first).await;
        assert!(matches!(&moved, LaneAnswer::Text(t) if t.contains(&first)));
        assert_eq!(
            st.store.lane_pointer("nox", 42).unwrap().as_deref(),
            Some(second.as_str()),
            "a group and a DM with one bot keep their own pointers"
        );
        assert_eq!(
            st.store.lane_pointer("nox", -1001).unwrap().as_deref(),
            Some(first.as_str())
        );
    }

    /// A number nobody could have meant, and an id that is not there, are both answers — not a
    /// silent move to the first row.
    #[tokio::test]
    async fn a_resume_that_names_nothing_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let only = st.store.new_id();
        st.store
            .append(&only, &Message::user("the only one"))
            .unwrap();

        for arg in ["9", "1796000000000-4242-0"] {
            let answer = resume_in_lane(&st, "nox", 42, arg).await;
            assert!(
                matches!(&answer, LaneAnswer::Text(t) if t.contains("no session")),
                "`{arg}` is refused: {}",
                match &answer {
                    LaneAnswer::Text(text) => text.clone(),
                    LaneAnswer::Card { text, .. } => text.clone(),
                }
            );
            assert_eq!(st.store.lane_pointer("nox", 42).unwrap(), None);
        }
    }

    /// `#1507`: "nothing to file" is reachable. The lookup that guarded it was `lane_session` →
    /// `bot_session`, which *creates* the bot's row — so a chat that had never spoken was asked to
    /// confirm filing the empty row that lookup had just minted, and the ✅ archived it into the
    /// store as a zero-message conversation.
    #[tokio::test]
    async fn new_in_a_chat_that_never_spoke_files_nothing_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");

        // No pointer, no bot row: exactly the state of a chat that has just been added.
        let answer = lane_command(st.clone(), "nox", 42, "/new")
            .await
            .expect("`/new` is a command");
        assert!(
            matches!(answer, LaneAnswer::Text(_)),
            "a card asking about a row that does not exist"
        );
        assert!(
            st.store.bot_conversation("nox").unwrap().is_none(),
            "answering `/new` minted the row it was asking about"
        );

        // A row that exists and is still empty is not a conversation to file either — the rule
        // `/resume`'s list already applies (`messages > 0`).
        let minted = st.store.bot_session("nox").expect("a row");
        let answer = lane_command(st.clone(), "nox", 42, "/new")
            .await
            .expect("`/new` is a command");
        assert!(
            matches!(answer, LaneAnswer::Text(_)),
            "an empty row is not something to file"
        );
        assert_eq!(
            st.store.bot_conversation("nox").unwrap().as_deref(),
            Some(minted.as_str()),
            "the empty row was filed by a `/new` that promised nothing was"
        );
    }

    /// `#1668`: `/new` drops a pointer it cannot follow. A chat pointed at a row that is filed, or
    /// gone, or another bot's with nothing in it was answered "no conversation to file" with the
    /// pointer and the grants left exactly where they were — so the next message went back into
    /// that conversation, standing approvals included.
    #[tokio::test]
    async fn a_new_drops_a_pointer_it_cannot_follow() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");

        // Another bot's row, with nothing in it: not a conversation, and not this lane's to file.
        let foreign = st.store.new_id();
        st.store.begin_bot(&foreign, "lux").unwrap();
        st.store.point_lane("nox", 987_654_311, &foreign).unwrap();
        grant_for_chat("nox", 987_654_311, "shell");
        let answer = lane_command(st.clone(), "nox", 987_654_311, "/new")
            .await
            .expect("`/new` is a command");
        let LaneAnswer::Text(said) = answer else {
            panic!("a card asking about a row nobody can file");
        };
        assert!(
            said.contains(&foreign) && said.contains("not mine to file"),
            "the answer did not say which pointer it dropped, and why: {said}"
        );
        assert_eq!(
            st.store.lane_pointer("nox", 987_654_311).unwrap(),
            None,
            "the pointer at a foreign row survived `/new`, so the next message went back into it"
        );
        assert!(
            !chat_granted("nox", 987_654_311, "shell"),
            "the grants of a conversation this chat is leaving stayed armed"
        );
        forget_grants("nox", 987_654_311);

        // The chat's own conversation, once it has been filed: `lane_row` does not follow the
        // pointer, so the promise underneath it was answered with the pointer still in place.
        let filed = st.store.new_id();
        st.store.begin_bot(&filed, "nox").unwrap();
        st.store
            .append(&filed, &Message::user("what was filed"))
            .unwrap();
        st.store.set_archived(&filed, true).unwrap();
        st.store.point_lane("nox", 987_654_312, &filed).unwrap();
        let answer = lane_command(st.clone(), "nox", 987_654_312, "/new")
            .await
            .expect("`/new` is a command");
        let LaneAnswer::Text(said) = answer else {
            panic!("a card asking about a row that is already filed");
        };
        assert!(
            said.contains(&filed) && said.contains("filed or gone"),
            "the answer named the wrong reason: {said}"
        );
        assert_eq!(
            st.store.lane_pointer("nox", 987_654_312).unwrap(),
            None,
            "the pointer at a filed row survived `/new`"
        );
    }

    /// `#2138`: a pointer at the chat's own row with nothing in it is the same trap from the last
    /// side. `/new` promised a new session, and the pointer — with the chat's standing grants —
    /// stayed, so the next message went back into the empty row with its approvals still armed.
    #[tokio::test]
    async fn a_new_on_an_empty_row_drops_the_pointer_and_the_grants() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let chat = 987_654_313;

        let empty = st.store.new_id();
        st.store.begin_bot(&empty, "nox").unwrap();
        st.store.point_lane("nox", chat, &empty).unwrap();
        grant_for_chat("nox", chat, "shell");

        let answer = lane_command(st.clone(), "nox", chat, "/new")
            .await
            .expect("`/new` is a command");
        let LaneAnswer::Text(said) = answer else {
            panic!("a card asking about a row with nothing in it");
        };
        assert!(
            said.contains(&empty) && said.contains("no messages"),
            "the answer did not say which pointer it dropped, and why: {said}"
        );
        assert_eq!(
            st.store.lane_pointer("nox", chat).unwrap(),
            None,
            "the pointer at an empty row survived `/new`, so the next message went back into it"
        );
        assert!(
            !chat_granted("nox", chat, "shell"),
            "the grants of a conversation this chat is leaving stayed armed"
        );
        forget_grants("nox", chat);
        // Nothing was filed: an empty row was never anybody's conversation.
        assert_eq!(
            st.store.bot_conversation("nox").unwrap().as_deref(),
            Some(empty.as_str()),
            "`/new` filed a row with nothing in it"
        );
    }

    /// `#1504`: the grants go only once the state change succeeded. A store that cannot write (a
    /// full, read-only or busy state dir) used to take the chat's standing approvals and leave the
    /// conversation they were given for still open and still answering — every later identical call
    /// asks again, and nothing said what was lost.
    #[test]
    fn a_failed_pointer_drop_keeps_the_grants() {
        let dir = tempfile::tempdir().unwrap();
        // A store that cannot open: the path is a file, so every write fails the way a full or
        // read-only state directory does.
        let path = dir.path().join("state");
        std::fs::write(&path, b"not a directory").unwrap();
        let st = state_on(SessionStore::new(path));

        grant_for_chat("nox", 91, "shell");
        let said = unpoint(
            &st,
            "nox",
            91,
            "1796939987426-1-1",
            "which is not mine to file",
        );
        assert!(
            said.starts_with("could not start a new session"),
            "a store that cannot write answered `{said}`"
        );
        assert!(
            chat_granted("nox", 91, "shell"),
            "the grants went with a pointer that never moved"
        );
        forget_grants("nox", 91);
    }

    /// `#1672`: a chat that has never spoken has nothing to file. `/new` on it used to reach
    /// `bot_conversation(bot)` — the bot's newest row — so one chat's `/new` could file the
    /// conversation another chat was still talking in, under a card that named a transcript this
    /// chat had never seen.
    #[tokio::test]
    async fn a_chat_that_never_spoke_files_nothing_of_another_chats() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));

        // The DM is talking; the group has never said a word.
        let talking = st.store.lane_session("nox", 42).unwrap();
        st.store
            .append(&talking, &Message::user("in the dm"))
            .unwrap();

        let answer = lane_command(st.clone(), "nox", -1001, "/new").await;
        let Some(LaneAnswer::Text(said)) = answer else {
            panic!("`/new` on a chat with no conversation drew a card");
        };
        assert!(
            said.starts_with("a new session starts"),
            "a chat with nothing of its own was asked to file something: {said}"
        );
        assert_eq!(
            st.store.bot_conversation("nox").unwrap(),
            Some(talking),
            "another chat's conversation was filed"
        );
    }

    /// `#1503`: a `/new` card names the row it was drawn for, and a press is only about that row.
    /// `/resume` between the card and the ✅ neither invalidates the card nor takes its slot, so the
    /// press used to archive a row nobody was looking at — and drop the grants of the row the chat
    /// was actually on.
    #[tokio::test]
    async fn a_new_press_after_a_resume_files_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));
        let drawn = st.store.new_id();
        st.store.begin_bot(&drawn, "nox").expect("the bot's row");
        st.store
            .append(&drawn, &Message::user("what the card is about"))
            .unwrap();
        // `#1672`: this chat is on the row the card is about, which is what `/new` files.
        st.store.point_lane("nox", 42, &drawn).unwrap();
        let elsewhere = st.store.new_id();
        st.store
            .append(&elsewhere, &Message::user("where the chat moves"))
            .unwrap();

        let answer = lane_command(st.clone(), "nox", 42, "/new").await;
        let Some(LaneAnswer::Card { text, slot, .. }) = answer else {
            panic!("`/new` on a live conversation asks first");
        };
        assert!(
            text.contains(&drawn),
            "the card names what it files: {text}"
        );
        let token = slot.expect("the card has a slot").token;

        // The chat moves before anybody presses, and the standing answer is given where it moved
        // to — a resume clears what the chat had before (`#1520`).
        let moved = resume_in_lane(&st, "nox", 42, &elsewhere).await;
        assert!(matches!(&moved, LaneAnswer::Text(t) if t.contains(&elsewhere)));
        grant_for_chat("nox", 42, "shell");

        let pressed = press(st.clone(), None, 42, &tg.base_url, &format!("{token}:0")).await;
        assert!(
            pressed.toast.contains("no longer on it"),
            "the stale press answered `{}`",
            pressed.toast
        );
        assert!(
            st.store
                .list_all_with_archived()
                .unwrap()
                .iter()
                .any(|row| row.id == drawn && !row.archived),
            "the press filed the row the card was drawn for"
        );
        assert!(
            chat_granted("nox", 42, "shell"),
            "the press dropped the grants of the conversation the chat was actually on"
        );
        assert_eq!(
            st.store.lane_pointer("nox", 42).unwrap().as_deref(),
            Some(elsewhere.as_str()),
            "a stale press moved the chat"
        );
        forget_grants("nox", 42);
    }

    /// `#1520`: a chat moved onto another conversation does not carry its standing answers with it.
    /// "Allow for this session" was given about the session it is leaving, and auto-approving a
    /// tool in a transcript nobody was asked about is the one thing a grant must never do. `/new`
    /// and `unpoint` already cleared them; a resume is the same move.
    #[tokio::test]
    async fn a_resumed_conversation_does_not_inherit_the_grants_of_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let other = st.store.new_id();
        st.store
            .append(&other, &Message::user("the one being resumed"))
            .unwrap();
        grant_for_chat("nox", 92, "shell");

        let moved = resume_in_lane(&st, "nox", 92, &other).await;
        assert!(
            matches!(&moved, LaneAnswer::Text(t) if t.contains(&other)),
            "the resume did not happen"
        );
        assert!(
            !chat_granted("nox", 92, "shell"),
            "the resumed conversation inherited a standing grant from the one the chat left"
        );
    }

    /// `#1506`: a number resolves against the list the chat was *shown*. Re-reading the store when
    /// the number arrives renumbers the rows under the person's thumb — their own next message, a
    /// pin, or another front's write moves every row by one — and the chat lands on a transcript
    /// nobody chose.
    #[tokio::test]
    async fn a_number_means_the_row_the_list_showed_even_after_the_store_moves() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        // A few milliseconds apart: the listing breaks a tie on `rowid`, and two rows written in
        // the same millisecond are not the fixture this test is about.
        let first = st.store.new_id();
        st.store
            .append(&first, &Message::user("the older one"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(3));
        let second = st.store.new_id();
        st.store
            .append(&second, &Message::user("the newer one"))
            .unwrap();

        // Row 1 of the list this draws is `second`.
        let listed = resume_in_lane(&st, "nox", 93, "").await;
        assert!(matches!(&listed, LaneAnswer::Text(t) if t.contains(&second)));

        // Something writes to the older row, so a fresh read would put *it* first.
        std::thread::sleep(Duration::from_millis(3));
        st.store
            .append(&first, &Message::user("and now this is the newest"))
            .unwrap();
        assert_eq!(
            st.store.list().unwrap()[0].id,
            first,
            "the fixture did not move the list"
        );

        let moved = resume_in_lane(&st, "nox", 93, "1").await;
        assert!(
            matches!(&moved, LaneAnswer::Text(t) if t.contains(&second)),
            "`/resume 1` followed the store instead of the list it drew"
        );
        assert_eq!(
            st.store.lane_pointer("nox", 93).unwrap().as_deref(),
            Some(second.as_str())
        );
    }

    /// `#1140`: a run that is cancelled takes its card with it. `/stop` dropped the future the
    /// card was waiting in, so the entry stayed, the token stayed live, and the buttons stayed
    /// under a call that would never run — and the next press rewrote the card to "allowed".
    #[tokio::test]
    async fn a_cancelled_gate_takes_its_card_down_and_says_it_expired() {
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_on(&tg);
        let pending = Pending::new("", "shell", "rm -rf /tmp/x".to_string(), String::new());

        let waiting = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        let token = button_at(&sent[0], 0)
            .expect("an Allow button")
            .split(':')
            .next()
            .unwrap_or_default()
            .to_string();
        assert!(
            cards()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&token),
            "the card is live while the run waits"
        );

        // The turn is cancelled: the future waiting on the card goes away with it.
        waiting.abort();
        let live = || {
            cards()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&token)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while live() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the card outlived the run that was waiting on it"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let edits = wait_for_edits(&tg, 1).await;
        assert!(
            edits[0].1.contains("expired"),
            "a cancelled card says it expired: {}",
            edits[0].1
        );
    }

    /// `#2139`: a press can land in the breath between the gate's deadline and the press being
    /// read. The answer is refused by then, and the card must not go on saying `✅ allowed` over a
    /// call the run never allowed.
    #[tokio::test]
    async fn a_press_that_arrives_after_the_gate_gave_up_does_not_show_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![]).await;
        let chat = 987_654_321_i64;
        let token = card_token().expect("a token");
        let (tx, rx) = tokio::sync::oneshot::channel::<usize>();
        remember(
            &token,
            PendingCard {
                bot: "nox".to_string(),
                kind: CardKind::Gate {
                    done: vec![
                        "✅ allowed — running it".to_string(),
                        "⛔ denied".to_string(),
                    ],
                    reply: Some(tx),
                },
            },
        );
        // The gate's clock, in the one place a test can stage it: the receiver goes, and the run
        // refuses the call it was waiting on.
        drop(rx);

        let data = format!("{token}:0");
        let query: CallbackQuery = serde_json::from_value(serde_json::json!({
            "id": "press-2139",
            "data": data,
            "message": { "message_id": 5, "chat": { "id": chat, "type": "private" } },
        }))
        .expect("a callback query");
        let client = reqwest::Client::new();
        let transport = Transport {
            client: client.clone(),
            api_base: tg.base_url.clone(),
            token: "111:test-secret".into(),
            timeout: Duration::from_secs(2),
            message_id: Some(5),
        };
        let pressed = press(st.clone(), Some(transport), chat, &tg.base_url, &data).await;
        deliver_press(
            &PressTarget {
                client: &client,
                api_base: &tg.base_url,
                token: "111:test-secret",
                timeout: Duration::from_secs(2),
            },
            "nox",
            &query,
            pressed,
            true,
        )
        .await;

        let edits = tg.edited.lock().unwrap().clone();
        let last = edits.last().expect("the card was never rewritten");
        assert!(
            !last.1.contains("✅") && !last.1.contains("running it"),
            "a call the run refused is left on screen as allowed: {edits:?}"
        );
        assert!(
            last.1.contains("stopped waiting"),
            "the card does not say why nothing ran: {edits:?}"
        );
    }

    #[tokio::test]
    async fn a_card_nobody_answers_refuses_the_call_and_says_the_clock_did_it() {
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_on(&tg);
        let pending = Pending::new("", "shell", "rm -rf /tmp/x".to_string(), String::new());

        let answered = gate.answer(&pending).await;
        assert!(
            matches!(answered.decision, Decision::Deny(_)),
            "a card nobody answers fails closed: {:?}",
            answered.decision
        );
        assert!(
            matches!(answered.by, Decider::Policy),
            "nobody pressed, so it is the lane's rule and not the user's"
        );
        let edits = wait_for_edits(&tg, 1).await;
        assert!(edits[0].1.contains("expired"), "{}", edits[0].1);
    }

    /// `#2814`: a press whose card edit is refused still denies the call — that is the right
    /// answer, because nobody saw the choice land — but the sentence the drop guard paints must
    /// not blame the person who pressed. It said `⌛ expired — nobody answered, so the call was
    /// refused`, over a press that had been made.
    #[tokio::test]
    async fn a_press_whose_card_edit_is_refused_does_not_say_nobody_answered() {
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_on(&tg);
        let pending = Pending::new("", "shell", "rm -rf /tmp/x".to_string(), String::new());

        let waiting = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        let data = button_at(&sent[0], 0).expect("an Allow button");
        let token = data.split(':').next().unwrap_or_default().to_string();

        // The card refuses to take the answer: `deliver_press` then skips `after`, dropping the
        // oneshot sender, and the run wakes with the fail-closed denial.
        tg.refuse_method("editMessageText");
        let client = reqwest::Client::new();
        let transport = Transport {
            client: client.clone(),
            api_base: tg.base_url.clone(),
            token: "[redacted:token]".into(),
            timeout: Duration::from_secs(2),
            message_id: Some(1),
        };
        let query: CallbackQuery = serde_json::from_value(serde_json::json!({
            "id": "press-2814",
            "data": data,
            "message": { "message_id": 1, "chat": { "id": 42, "type": "private" } },
        }))
        .expect("a callback query");
        let pressed = press(
            test_state_with_bots(
                tempfile::tempdir().unwrap().path(),
                vec![("nox", Arc::new(AtomicUsize::new(0)))],
            ),
            Some(transport),
            42,
            &tg.base_url,
            &data,
        )
        .await;
        deliver_press(
            &PressTarget {
                client: &client,
                api_base: &tg.base_url,
                token: "[redacted:token]",
                timeout: Duration::from_secs(2),
            },
            "nox",
            &query,
            pressed,
            true,
        )
        .await;

        let answered = waiting.await.expect("the run finished");
        assert!(
            matches!(answered.decision, Decision::Deny(_)),
            "a press nobody could be shown fails closed: {:?}",
            answered.decision
        );

        // The drop guard's edit is spawned, so it lands after `answer` returns: poll for the
        // sentence rather than reading whatever had arrived.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let edits = loop {
            let arrived = tg.edited.lock().unwrap().clone();
            if arrived
                .iter()
                .any(|(_, text)| text.contains("could not be shown"))
            {
                break arrived;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the card never said what went wrong: {arrived:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let last = edits.last().expect("the card was never rewritten");
        assert!(
            !edits
                .iter()
                .any(|(_, text)| text.contains("nobody answered")),
            "the card blames a person who did press: {edits:?}"
        );
        assert!(
            last.1.contains("could not be shown"),
            "the card says what went wrong: {edits:?}"
        );
        // The card is dead either way: the token is gone from `CARDS`.
        assert!(
            !cards()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&token),
            "the card is no longer live"
        );
    }

    /// `#1095`: the question tool's menu as buttons. The answer is the *label*, which is what a
    /// model can read — an index means nothing once the list is reordered.
    #[tokio::test]
    async fn a_question_draws_one_button_per_option_and_answers_with_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", calls)]);
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_on(&tg);
        let asked: eclipse_core::question::Asked = serde_json::from_value(serde_json::json!({
            "question": "which database?",
            "options": [{ "label": "postgres" }, { "label": "sqlite" }]
        }))
        .expect("a well-formed question");

        let waiting = tokio::spawn({
            let gate = Arc::clone(&gate);
            let asked = asked.clone();
            async move { gate.ask(&asked).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        let data = button_at(&sent[0], 1).expect("a button for sqlite");
        let _ = delivered(press(st, None, 42, &tg.base_url, &data).await).await;

        match waiting.await.unwrap() {
            eclipse_core::question::Answer::Answered(words) => {
                assert_eq!(words, vec!["sqlite".to_string()]);
            }
            other => panic!("expected the chosen label, got {other:?}"),
        }
    }

    /// `#1143`: the client is acknowledged before the press does its work. `press` can spend
    /// seconds on the network — a model list, a delete — while `answerCallbackQuery` is what stops
    /// the spinner, so answering afterwards left the card looking stuck for exactly that long.
    ///
    /// `#2198`: and neither of those calls is on the way to the answer any more — the delete is
    /// deferred to `Pressed::after`, so this test now proves the ordering rather than the
    /// timeout it used to lean on.
    #[tokio::test]
    async fn a_press_is_acknowledged_before_the_work_it_starts() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 700,
            "callback_query": {
                "id": "press-1",
                "from": { "id": 7, "is_bot": false },
                "data": "tok:x",
                "message": { "message_id": 99, "chat": { "id": 42, "type": "private" } }
            }
        }])])
        .await;
        // A live card whose `✖ Close` deletes message 99: the delete is the work that is held.
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key("nox", 42, &tg.base_url),
                LiveCard {
                    token: "tok".into(),
                    message_id: 99,
                },
            );
        remember(
            "tok",
            PendingCard {
                bot: "nox".into(),
                kind: CardKind::Routes {
                    rows: Vec::new(),
                    pin_route: None,
                    pin_model: None,
                },
            },
        );
        let held = tg.hold_delete();

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let answered = || {
            !tg.answered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        };
        // A generous ceiling: this says whether the ack came *before* the delete, and a loaded
        // runner must not be able to answer that question by being slow.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut acknowledged = false;
        while !acknowledged && tokio::time::Instant::now() < deadline {
            acknowledged = answered();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The delete lands either way before the join, for the reason `#1138`'s test records.
        held.add_permits(1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        adapters.shutdown().await;
        assert!(
            acknowledged,
            "the press was acknowledged only after the delete it started"
        );
    }

    /// `#2198`: a provider press is the one press that cannot draw its card before the network —
    /// `models_on` — answers, so its acknowledgement goes out first, empty, from `serve_press`.
    /// And it goes out exactly once: `deliver_press` has nothing left to answer (`#1205`).
    #[tokio::test]
    async fn a_provider_press_is_acknowledged_once_before_the_model_list_is_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let chat = 987_654_904_i64;
        let tg = FakeTelegram::start(vec![]).await;
        remember(
            "tok-2198",
            PendingCard {
                bot: "nox".into(),
                kind: CardKind::Routes {
                    rows: vec![RouteRow {
                        id: "default".into(),
                        label: "default · pc1".into(),
                        models: Some(2),
                    }],
                    pin_route: None,
                    pin_model: None,
                },
            },
        );
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key("nox", chat, &tg.base_url),
                LiveCard {
                    token: "tok-2198".into(),
                    message_id: 99,
                },
            );

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        tg.push(serde_json::json!([{
            "update_id": 701,
            "callback_query": {
                "id": "press-2198",
                "from": { "id": 7, "is_bot": false },
                "data": "tok-2198:0",
                "message": { "message_id": 99, "chat": { "id": chat, "type": "private" } }
            }
        }]));
        let edits = wait_for_edits(&tg, 1).await;
        adapters.shutdown().await;

        assert_eq!(
            tg.answered.lock().unwrap().clone(),
            vec!["press-2198".to_string()],
            "the provider press answered its client twice, and Telegram refuses the second"
        );
        assert_eq!(
            edits[0].0, 99,
            "the card that was pressed is the one rewritten"
        );
        assert!(
            edits[0].1.contains("would not list its models"),
            "the outcome travelled in the card: {}",
            edits[0].1
        );
    }

    /// `#1143`: a 429 is the platform asking for the same call again, not a failure. Only
    /// `sendMessage` ever retried, so one busy minute lost the acknowledgement, the card and the
    /// delete with it.
    #[tokio::test]
    async fn a_card_call_waits_out_a_429_instead_of_dropping_the_press() {
        let tg = FakeTelegram::start(vec![]).await;
        let client = reqwest::Client::new();
        tg.throttle_next("answerCallbackQuery", 1);
        tg.throttle_next("deleteMessage", 1);
        tg.throttle_next("editMessageText", 1);

        // The same generous ceiling as the test above: what is under test is the retry, not the
        // clock. At two seconds a loaded runner reported the platform's 429 as a dead connection.
        let ceiling = Duration::from_secs(20);
        answer_callback_query(
            &client,
            &tg.base_url,
            "111:test-secret",
            "press-1",
            None,
            ceiling,
        )
        .await
        .expect("a press is acknowledged on the retry");
        delete_message(&client, &tg.base_url, "111:test-secret", 42, 99, ceiling)
            .await
            .expect("a card is deleted on the retry");
        let markup = no_keyboard();
        edit_message_text(
            &client,
            &tg.base_url,
            "111:test-secret",
            42,
            99,
            Reply::redraw("done", &markup),
            ceiling,
        )
        .await
        .expect("a card is rewritten on the retry");
    }

    /// `#1522`: a gate card past the ceiling is clipped, not lost. `sendMessage` refuses a body over
    /// 4096 UTF-16 units with a 400 that is not retried, so an unclipped card never appeared — and
    /// `Lane::gate` read that as "nobody answered" and denied the call.
    #[tokio::test]
    async fn a_gate_card_past_the_ceiling_is_clipped_and_still_asks() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", calls)]);
        let tg = FakeTelegram::start(vec![]).await;
        let gate = gate_on(&tg);
        let pending = Pending::new(
            "",
            "shell",
            "rm -rf /tmp/x ".repeat(600),
            "{\"forever\":true}".to_string(),
        );

        let asked = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.answer(&pending).await }
        });
        let sent = wait_for_sends(&tg, 1).await;
        assert_eq!(sent.len(), 1, "the card never reached the chat: {sent:?}");
        assert!(
            sent[0].text.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_CHARS,
            "the card went out over the ceiling: {}",
            sent[0].text.encode_utf16().count()
        );
        assert!(
            sent[0].text.contains("(clipped, "),
            "the card does not say it was cut: {}",
            sent[0].text
        );

        // And it is still a question: the button allows the call.
        let data = button_at(&sent[0], 0).expect("an Allow button");
        let pressed = delivered(press(st, None, 42, &tg.base_url, &data).await).await;
        assert_eq!(
            pressed.redraw.expect("the card is rewritten").0,
            "✅ allowed — running it"
        );
        assert!(
            matches!(asked.await.unwrap().decision, Decision::Allow),
            "a clipped card could not be answered"
        );
    }

    /// `#1095`: a press is an update of its own kind. It is not a message (it must never become a
    /// prompt) and it must be acknowledged — Telegram spins the client until it is.
    #[tokio::test]
    async fn a_button_press_is_acknowledged_and_is_not_a_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 330,
            "callback_query": {
                "id": "press-1",
                "from": { "id": 7, "is_bot": false },
                "data": "a1b2:allow"
            }
        }])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tg.answered.lock().unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "a press must be answered or the client spins for ever"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        adapters.shutdown().await;

        assert_eq!(
            tg.answered.lock().unwrap().clone(),
            vec!["press-1".to_string()]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "a press is not a message");
        assert!(
            tg.sent.lock().unwrap().is_empty(),
            "nothing is said in the chat for a press: {:?}",
            tg.sent.lock().unwrap()
        );
    }

    /// `#1095`: an answer to a question asked in a forum topic belongs in that topic. Without
    /// `message_thread_id` on the reply it lands in General, away from the conversation.
    #[tokio::test]
    async fn a_reply_in_a_forum_topic_stays_in_its_topic() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        let tg = FakeTelegram::start(vec![serde_json::json!([update_text(
            340,
            "hello",
            Some(77),
        )])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert_eq!(sent[0].thread, Some(77));
        assert_eq!(sent[0].parse_mode.as_deref(), Some("Markdown"));
    }

    /// A tool the probe providers call: it answers `pong`, or fails when the test asks it to.
    /// Registered `Allow`, because a progress test is about the lane drawing a call — a card
    /// nobody presses would be a different test.
    struct Probe {
        fail: bool,
    }

    #[async_trait]
    impl Tool for Probe {
        fn name(&self) -> &str {
            "probe"
        }
        fn description(&self) -> &str {
            "answers pong, or fails on request"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn needs_approval(&self, _args: &serde_json::Value) -> bool {
            false
        }
        async fn call(&self, _args: serde_json::Value) -> Result<String, ToolError> {
            if self.fail {
                return Err(ToolError::Failed("the probe refused".into()));
            }
            // A second line, so "one clipped line of the result" is a claim a test can check.
            Ok("pong\nand a second line nobody should read".into())
        }
    }

    /// A provider that answers in two passes: commentary plus `calls` tool calls, then the answer.
    /// This is the sequence the runtime pins in its own test (`#1042`: prose, then the call it
    /// introduces) and the shape a Telegram chat was blind to (`#1170`).
    struct Prober {
        calls: usize,
    }

    #[async_trait]
    impl ChatProvider for Prober {
        async fn chat(&self, messages: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            if messages
                .iter()
                .any(|m| m.role == eclipse_core::message::Role::Tool)
            {
                return Ok(Message::assistant("all done"));
            }
            let calls = (0..self.calls)
                .map(|i| eclipse_core::message::ToolCall {
                    id: format!("c{i}"),
                    kind: "function".into(),
                    function: eclipse_core::message::FunctionCall {
                        name: "probe".into(),
                        arguments: r#"{"path":"the thing"}"#.into(),
                    },
                })
                .collect();
            Ok(Message::assistant_tool_calls(
                Some("Let me probe that.".into()),
                calls,
            ))
        }
    }

    /// A state whose one bot runs the given provider over the given tool registry: the progress
    /// block is written by the lane, so the provider only has to make the run call something.
    fn test_state_with_calls(
        dir: &std::path::Path,
        provider: Prober,
        registry: ToolRegistry,
    ) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let main_agent = Arc::new(Agent::new(
            Arc::new(Canned),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        ));
        let st = AppState::new(
            Some(main_agent),
            store.clone(),
            "test-model".into(),
            None,
            WEB_TOKEN.into(),
            Duration::from_secs(3600),
        );
        let bot_agent = Arc::new(Agent::new(
            Arc::new(provider),
            Arc::new(registry),
            store.clone(),
            "you are nox".into(),
            3,
        ));
        let mut bot_cfg = BotConfig::default();
        bot_cfg.adapter = Some("telegram".into());
        bot_cfg.token_env = Some("TG_TOKEN".into());
        st.register_bot("nox", bot_cfg, Ok(bot_agent));
        Arc::new(st)
    }

    /// Whatever the chat is showing for the block: the last rewrite, or the first send when the
    /// turn ended before a rewrite was worth making.
    fn latest_block(tg: &FakeTelegram, sent: &[RecordedSend]) -> String {
        tg.edited
            .lock()
            .unwrap()
            .last()
            .map(|(_, text)| text.clone())
            .unwrap_or_else(|| sent[0].text.clone())
    }

    /// `#1170`: a turn used to arrive as one message. The run's events went to a sink that did
    /// nothing — no commentary, no tool call, no result — so a chat watched a typing tick for
    /// minutes and then got the answer, while the transcript held all four rows. The block is one
    /// message written before the answer, and the call, its arguments, its verdict and the prose
    /// that introduced it are in it.
    #[tokio::test]
    async fn a_turn_that_calls_a_tool_writes_its_progress_before_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::default();
        registry.register(Arc::new(Probe { fail: false }), Policy::Allow);
        let st = test_state_with_calls(dir.path(), Prober { calls: 1 }, registry);

        let tg = FakeTelegram::start(vec![serde_json::json!([update_text(
            400, "probe it", None
        )])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 2).await;
        let edited = tg.edited.lock().unwrap().clone();
        adapters.shutdown().await;

        let texts: Vec<&str> = sent.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts.len(), 2, "a block and an answer: {texts:?}");
        let block = &sent[0].text;
        assert!(
            block.contains("Let me probe that."),
            "the commentary reaches the chat: {block}"
        );
        assert!(block.contains("probe"), "the call is named: {block}");
        // `#1174`: a tool that says nothing about itself is named, never described by the JSON it
        // was called with. `Probe` overrides no `describe_call`, so this is that default.
        assert!(
            !block.contains("\"path\""),
            "the arguments are not the line: {block}"
        );
        assert!(
            sent[1].text.contains("all done"),
            "the answer keeps its own message: {}",
            sent[1].text
        );
        assert!(
            edited.iter().any(|(_, text)| text.contains('✔')),
            "the verdict is written into the block: {edited:?}"
        );
        assert!(
            edited.iter().any(|(_, text)| text.contains("pong")),
            "one line of the result is shown: {edited:?}"
        );
        assert!(
            !edited
                .iter()
                .any(|(_, text)| text.contains("second line nobody")),
            "the block is not a log viewer: {edited:?}"
        );
        // `#1174`: the block is drawn in HTML — bold words, a `<pre>` for a command, a quote for
        // a verdict — and its own plain rendering is the fallback, never a parse mode dropped out
        // of an HTML payload. The answer keeps the model's markdown.
        assert_eq!(
            sent[0].parse_mode.as_deref(),
            Some("HTML"),
            "the block is drawn in HTML"
        );
        assert_eq!(sent[1].parse_mode.as_deref(), Some("Markdown"));
    }

    /// `#1170`: coalescing. The block is rewritten, not appended to — two calls in one turn are
    /// still one progress message and one answer, or a twenty-call turn is a chat full of rows.
    #[tokio::test]
    async fn two_tool_calls_cost_one_progress_message_and_one_answer() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::default();
        registry.register(Arc::new(Probe { fail: false }), Policy::Allow);
        let st = test_state_with_calls(dir.path(), Prober { calls: 2 }, registry);

        let tg = FakeTelegram::start(vec![serde_json::json!([update_text(
            401,
            "probe twice",
            None
        )])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 2).await;
        let block = latest_block(&tg, &sent);
        adapters.shutdown().await;

        assert_eq!(
            sent.len(),
            2,
            "one block and one answer, not one message per event: {:?}",
            sent.iter().map(|s| s.text.as_str()).collect::<Vec<_>>()
        );
        // `#1174`: two calls with the same arguments are one row carrying a count, and each call
        // still gets its own verdict under it.
        assert_eq!(
            block.matches("<b>").count(),
            1,
            "the two identical calls are one row with a count: {block}"
        );
        assert!(block.contains('×'), "the repeat is counted: {block}");
        assert_eq!(block.matches('✔').count(), 2, "and both verdicts: {block}");
    }

    /// `#1170`: a call that failed is a fact the chat needs. A block that quietly drops it reads
    /// as a call that never happened.
    #[tokio::test]
    async fn a_failed_tool_is_marked_failed_in_the_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::default();
        registry.register(Arc::new(Probe { fail: true }), Policy::Allow);
        let st = test_state_with_calls(dir.path(), Prober { calls: 1 }, registry);

        let tg = FakeTelegram::start(vec![serde_json::json!([update_text(
            402, "probe it", None
        )])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 2).await;
        let block = latest_block(&tg, &sent);
        adapters.shutdown().await;

        assert!(
            block.contains('✖') && block.contains("the probe refused"),
            "the failure is on the line: {block}"
        );
        assert!(
            !block.contains('✔'),
            "a failed call is not drawn as a success: {block}"
        );
    }

    /// `#2718`: legacy `Markdown` has no table syntax, so a GFM table arrived as raw pipes and a
    /// `|---|---|` line. The frame is drawn here: a bold head row, a bullet a row, and the cells
    /// the reply's own words. Something that only looks like a table is left as written.
    #[test]
    fn a_pipe_table_reaches_a_telegram_chat_as_a_table_and_not_as_raw_pipes() {
        assert_eq!(
            tables_for_markdown("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |"),
            "*a · b*\n• 1 · 2\n• 3 · 4"
        );
        // A table with no delimiter row under it is prose, sent exactly as the model wrote it.
        assert_eq!(tables_for_markdown("| a | b |"), "| a | b |");
        // Prose around a table keeps its own lines, in order.
        assert_eq!(
            tables_for_markdown("before\n| a |\n|---|\n| 1 |\nafter"),
            "before\n*a*\n• 1\nafter"
        );
        // `#2817`: a fenced code block is literal. A GFM table the model is *showing* — the
        // classic "write it like this" example — came out as `*head · col*` and `• row · val`
        // inside the fence, which is the example corrupted rather than drawn.
        let fenced = "```\n| a | b |\n|---|---|\n| 1 | 2 |\n```";
        assert_eq!(
            tables_for_markdown(fenced),
            fenced,
            "a table inside a ``` fence is code, and code is not rewritten"
        );
        let tilde = "~~~markdown\n| a | b |\n|---|---|\n| 1 | 2 |\n~~~";
        assert_eq!(
            tables_for_markdown(tilde),
            tilde,
            "the same for a ~~~ fence"
        );
        // A real table after a closed fence is still drawn — the fence state has to end.
        assert_eq!(
            tables_for_markdown("```\nnot a table\n```\n| a | b |\n|---|---|\n| 1 | 2 |"),
            "```\nnot a table\n```\n*a · b*\n• 1 · 2"
        );
        // And a real table above a fence is drawn before the fence opens.
        assert_eq!(
            tables_for_markdown("| a | b |\n|---|---|\n| 1 | 2 |\n```\n| x |"),
            "*a · b*\n• 1 · 2\n```\n| x |"
        );
    }

    /// `#1095`: Telegram's markdown is a parser, not a renderer — one unbalanced `*` is a 400 and
    /// a lost answer. The retry drops the mode so the words still arrive.
    #[tokio::test]
    async fn a_reply_whose_markdown_does_not_parse_is_sent_plain_instead() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(350, "hello", None,)])]).await;
        tg.reject_markdown_next();

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert_eq!(sent.len(), 1, "the refused attempt is not a delivery");
        assert_eq!(
            sent[0].parse_mode, None,
            "the plain retry is what reached the chat"
        );
        assert!(sent[0].text.contains("hello"), "{}", sent[0].text);
    }

    /// `#2136`: a `400` on the `reply_to` is not a complaint about the markdown. The person
    /// deleted the message the turn was answering, and the retry has to drop the quote — dropping
    /// the mode instead arrived plain, with the one attempt left carrying the same dead quote.
    #[tokio::test]
    async fn a_deleted_reply_to_does_not_cost_the_answer_its_markdown() {
        let tg = FakeTelegram::start(vec![]).await;
        tg.reject_reply_next();
        let client = reqwest::Client::new();

        let sent = send_message(
            &client,
            &tg.base_url,
            "111:test-secret",
            42,
            Reply::answer("**bold** and *italic*", Some(7), None),
            Duration::from_secs(2),
        )
        .await
        .expect("the retry without the quote reaches the chat");
        assert!(sent > 0, "the retry was not delivered");

        let sends = tg.sent.lock().unwrap().clone();
        assert_eq!(
            sends.len(),
            1,
            "the refused attempt is not a delivery: {sends:?}"
        );
        assert_eq!(
            sends[0].reply_to, None,
            "the retry kept quoting the message that was deleted"
        );
        assert_eq!(
            sends[0].parse_mode.as_deref(),
            Some("Markdown"),
            "the retry dropped the markdown over a 400 that never mentioned it"
        );
    }

    /// `#2140`: a sticker, a pin notice, somebody joining — a message with no words and nothing
    /// attached is a service notification, not a question, and answering it spent a whole model
    /// turn on it. The prose behind it is the only thing here that asks anything, and the chat's
    /// queue is FIFO, so its answer proves the sticker was never a turn.
    #[tokio::test]
    async fn a_message_with_neither_words_nor_an_attachment_is_not_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![serde_json::json!([{
            "update_id": 356,
            "message": {
                "message_id": 12,
                "chat": { "id": 42, "type": "private" },
                "from": { "id": 7, "is_bot": false, "first_name": "Max" },
                "sticker": { "file_id": "sticker-1" }
            }
        }])])
        .await;

        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        tg.push(serde_json::json!([update_text(
            357,
            "and this one is the question",
            None
        )]));
        let sent = wait_for_sends(&tg, 1).await;
        adapters.shutdown().await;

        assert_eq!(sent.len(), 1, "the service message spent a turn: {sent:?}");
        assert!(sent[0].text.contains("question"), "{}", sent[0].text);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the model was called for a sticker"
        );
    }

    /// `#2431`: a turn that spends its iteration budget answers with a card, not a dead end — the
    /// chat gets the summary, one line saying what happened, and a Continue button. Pressing it
    /// queues the next turn in the same conversation, under the message that asked.
    #[tokio::test]
    async fn a_budget_exhausted_turn_carries_a_continue_button_that_resumes_the_work() {
        let dir = tempfile::tempdir().unwrap();
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(810, "do it", None)])]).await;
        let st = test_state_exhausting_budget(
            dir.path(),
            "nox",
            "I read the notes and stopped before the patch.",
        );
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);

        // The progress block draws the tool call; the answer is the message with a button under it.
        let sent = wait_for_sends(&tg, 2).await;
        adapters.shutdown().await;
        let card = sent
            .iter()
            .find(|send| send.markup.is_some())
            .unwrap_or_else(|| panic!("no card was sent: {sent:?}"));
        assert!(
            card.text
                .contains("I read the notes and stopped before the patch."),
            "the summary is the answer: {}",
            card.text
        );
        assert!(
            card.text.contains("iteration budget ran out"),
            "and the card says what happened: {}",
            card.text
        );
        let label = button_label(card, 0, 0).expect("a button under the reply");
        assert!(
            label.contains("Continue"),
            "the button is the way to carry on: {label}"
        );
        let data = button_at(card, 0).expect("its payload");

        // A fresh lane for the press, as a chat would: the token is in `CARDS` and the card is live.
        let tg2 = FakeTelegram::start(vec![]).await;
        // The card the lane drew names a message; press it the way Telegram does.
        tg.push(serde_json::json!([{
            "update_id": 811,
            "callback_query": {
                "id": "press-continue",
                "from": { "id": 7, "is_bot": false },
                "data": data,
                "message": { "message_id": 811, "chat": { "id": 42, "type": "private" } }
            }
        }]));
        let _ = tg2;
        let pressed = press(st.clone(), None, 42, &tg.base_url, &data).await;
        assert_eq!(pressed.toast, "continuing", "the press is the continuation");
        assert!(
            pressed
                .redraw
                .as_ref()
                .is_some_and(|(text, _)| text.contains("continuing")),
            "and the card says so"
        );
        // The continuation is a press that queued a turn: the second press on the same card is
        // stale, which proves the token was spent by the first.
        let again = press(st, None, 42, &tg.base_url, &data).await;
        assert!(
            again.toast.contains("no longer live"),
            "a card is one press: {}",
            again.toast
        );
    }

    /// `#2141`: a turn that was already queued when a shutdown was signalled is dropped where it
    /// stands. Starting it would mark the message, fetch its attachment and answer a command for
    /// a lane thread that has already gone.
    #[tokio::test]
    async fn a_queued_turn_is_not_started_once_shutdown_is_signalled() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);
        let tg = FakeTelegram::start(vec![]).await;
        let (_leaving, leaving) = tokio::sync::watch::channel(true);
        let message: TelegramMessage = serde_json::from_value(serde_json::json!({
            "message_id": 11,
            "chat": { "id": 42, "type": "private" },
            "from": { "id": 7, "is_bot": false, "first_name": "Max" },
            "photo": [{ "file_id": "photo-1", "file_size": 10 }]
        }))
        .expect("a photo message");

        run_turn(TurnJob {
            state: st.clone(),
            bot: "nox".into(),
            client: reqwest::Client::new(),
            api_base: tg.base_url.clone(),
            token: "111:test-secret".into(),
            label: "nox".into(),
            status: Arc::new(Mutex::new(LaneStatus::default())),
            timeout: Duration::from_secs(2),
            shutdown: leaving,
            steers: ChatSteers::default(),
            steer_origins: ChatSteerOrigins::default(),
            chat_id: 42,
            message,
            line: "look at this".into(),
            prompt: "look at this".into(),
            answered: None,
            reacts: true,
            queue: test_queue(),
        })
        .await;

        assert_eq!(
            tg.downloads(),
            0,
            "the attachment of a dropped turn was fetched"
        );
        assert!(
            tg.sent.lock().unwrap().is_empty(),
            "a dropped turn still answered"
        );
        assert!(
            tg.reactions.lock().unwrap().is_empty(),
            "a dropped turn still marked the message"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a dropped turn still spent a model call"
        );
    }

    #[test]
    fn the_single_lead_rule_parses_mentions_prefixes_and_ignores_false_matches() {
        let solo = vec!["nox".to_string()];
        assert_eq!(
            select_lead(&solo, "hello world"),
            Some(("nox".into(), "hello world".into()))
        );
        assert_eq!(
            select_lead(&solo, "check @mmhorda's PR"),
            Some(("nox".into(), "check @mmhorda's PR".into()))
        );
        assert_eq!(
            select_lead(&solo, "@nox status"),
            Some(("nox".into(), "status".into()))
        );
        assert_eq!(
            select_lead(&solo, "nox: status"),
            Some(("nox".into(), "status".into()))
        );
        assert_eq!(
            select_lead(&solo, "/nox@my_bot status"),
            Some(("nox".into(), "status".into()))
        );
        assert_eq!(select_lead(&solo, "@nox"), None);

        let shared = vec!["nox".to_string(), "lux".to_string()];
        assert_eq!(select_lead(&shared, "hello everyone"), None);
        assert_eq!(select_lead(&shared, "email foo@nox.com"), None);
        assert_eq!(select_lead(&shared, "@nox_2 hi"), None);
        assert_eq!(
            select_lead(&shared, "@nox check logs"),
            Some(("nox".into(), "check logs".into()))
        );
        assert_eq!(
            select_lead(&shared, "LUX: deploy now"),
            Some(("lux".into(), "deploy now".into()))
        );
        assert_eq!(
            select_lead(&shared, "hey @lux, status?"),
            Some(("lux".into(), "hey @lux, status?".into()))
        );
        assert_eq!(
            select_lead(&shared, "nox: ask @lux about it"),
            Some(("nox".into(), "ask @lux about it".into()))
        );
        assert_eq!(
            select_lead(&shared, "hey @lux and @nox"),
            Some(("lux".into(), "hey @lux and @nox".into()))
        );
    }

    /// `#2813`: Telegram's `/` menu sends the targeted spelling (`/stop@nox`) in a group, and the
    /// multi-bot path threw every one of those away — `match_leading_address` returned `None` for a
    /// command word, `match_inline_mention` skipped `@nox` because the character before it is an
    /// identifier, and `select_lead` answered `None`, so the lane ran `continue` and the command
    /// never reached the table. The target names the bot; the line goes on to `without_target`,
    /// which is what strips it back to `/stop`.
    #[test]
    fn a_targeted_command_reaches_the_bot_it_names() {
        let shared = vec!["nox".to_string(), "lux".to_string()];
        for line in ["/stop@nox", "/help@nox", "/status@nox", "/model@nox fast"] {
            let (bot, rest) = select_lead(&shared, line)
                .unwrap_or_else(|| panic!("`{line}` was dropped instead of routed"));
            assert_eq!(bot, "nox", "`{line}` goes to the bot it names");
            assert_eq!(
                rest, line,
                "and the line reaches the table as it arrived: {rest}"
            );
        }
        // The other bot is a different answer, not the first one in the list.
        assert_eq!(
            select_lead(&shared, "/stop@lux"),
            Some(("lux".into(), "/stop@lux".into()))
        );
        // A target that is not a bot in this lane is not addressed at all: silence, not a guess.
        assert_eq!(select_lead(&shared, "/stop@nobody"), None);
        // And an unaddressed command word is still nobody's: it is not an address (`#1095`).
        assert_eq!(select_lead(&shared, "/stop"), None);
        // A path still is not a command word, and `/nox@my_bot` keeps reading as an address with
        // the words behind it.
        assert_eq!(
            select_lead(&shared, "/nox@my_bot status"),
            Some(("nox".into(), "status".into())),
            "a `/name@thing` that is not a command word is still a leading address"
        );
    }

    /// `#2815`: the waiter is in the map before the prompt is posted, and a DM takes any plain text
    /// as the secret — so a message sent during the `send_message` round trip was swallowed as the
    /// password and deleted, the person never having seen a prompt.
    #[test]
    fn a_message_that_arrives_before_the_secret_prompt_is_posted_is_not_the_secret() {
        let dm = |text: &str| TelegramMessage {
            message_id: 20,
            chat: TelegramChat {
                id: 42,
                title: None,
                kind: Some("private".to_string()),
            },
            from: None,
            text: Some(text.to_string()),
            caption: None,
            message_thread_id: None,
            reply_to_message: None,
            photo: None,
            document: None,
            voice: None,
            audio: None,
            video: None,
        };
        // The waiter as `ask_secret` leaves it while `send_message` is in flight.
        let unposted = SecretWaiter {
            tx: tokio::sync::oneshot::channel().0,
            prompt_message: 0,
            generation: 1,
            requester: Some(100),
        };
        assert!(
            !answers_open_secret(&unposted, &dm("my password")),
            "a DM message sent before the prompt is posted is not the secret"
        );
        // The same waiter once the prompt has an id: a DM message is the answer now, which is the
        // `#2407` behaviour and must not have been broken.
        let posted = SecretWaiter {
            tx: tokio::sync::oneshot::channel().0,
            prompt_message: 7,
            generation: 2,
            requester: Some(100),
        };
        assert!(
            answers_open_secret(&posted, &dm("my password")),
            "after the prompt is posted, a DM message is the answer"
        );
        // A command is never the secret, with or without a prompt id.
        assert!(!answers_open_secret(&posted, &dm("/stop")));
        // In a group, an ordinary unquoted message is not the secret either — only one quoting
        // the prompt from the same requesting user (`#3166`).
        let group = |reply_to: Option<i64>, sender: Option<i64>| TelegramMessage {
            message_id: 21,
            chat: TelegramChat {
                id: 43,
                title: Some("team".to_string()),
                kind: Some("group".to_string()),
            },
            from: sender.map(|id| TelegramUser {
                id: Some(id),
                is_bot: false,
                first_name: None,
                username: None,
            }),
            text: Some("my password".to_string()),
            caption: None,
            message_thread_id: None,
            reply_to_message: reply_to.map(|id| {
                Box::new(TelegramMessage {
                    message_id: id,
                    chat: TelegramChat {
                        id: 43,
                        title: Some("team".to_string()),
                        kind: Some("group".to_string()),
                    },
                    from: None,
                    text: Some("the prompt".to_string()),
                    caption: None,
                    message_thread_id: None,
                    reply_to_message: None,
                    photo: None,
                    document: None,
                    voice: None,
                    audio: None,
                    video: None,
                })
            }),
            photo: None,
            document: None,
            voice: None,
            audio: None,
            video: None,
        };
        assert!(
            !answers_open_secret(&posted, &group(None, Some(100))),
            "an unquoted group message is not the secret"
        );
        assert!(
            answers_open_secret(&posted, &group(Some(7), Some(100))),
            "a reply to the prompt from the requester is"
        );
        assert!(
            !answers_open_secret(&posted, &group(Some(7), Some(200))),
            "another group member quoting the prompt must not hijack the secret (#3166)"
        );
        assert!(
            !answers_open_secret(&posted, &group(Some(8), Some(100))),
            "a reply to something else is not"
        );
    }

    #[test]
    fn bots_with_the_same_resolved_token_share_one_lane_and_missing_tokens_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cfg_dir = home.join(".eclipse");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"
[bots.nox]
adapter = "telegram"
token_env = "TOKEN_A"
allowed_chats = [42]

[bots.lux]
adapter = "telegram"
token_env = "TOKEN_B"
allowed_chats = [42]

[bots.solo]
adapter = "telegram"
token_env = "TOKEN_SOLO"
allowed_chats = [42, -1001]

[bots.missing]
adapter = "telegram"
token_env = "UNSET_VAR"
allowed_chats = [42]

[bots.unlisted]
adapter = "telegram"
token_env = "TOKEN_C"
allowed_chats = []

[bots.webonly]
"#,
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join(".env"),
            "TOKEN_A=111:shared\nTOKEN_B=111:shared\nTOKEN_SOLO=222:solo\nTOKEN_C=333:unlisted\n",
        )
        .unwrap();
        let env = |k: &str| (k == "HOME").then(|| home.display().to_string());
        let cfg = Config::load_with_profile(Some(&cfg_path), None, &env).unwrap();

        let lanes = build_lanes(&cfg, &env, "http://127.0.0.1:9");
        assert_eq!(lanes.len(), 2, "two distinct tokens produce two lanes");
        let shared_lane = lanes
            .iter()
            .find(|l| l.token == "111:shared")
            .expect("shared lane");
        assert_eq!(shared_lane.bots, vec!["lux", "nox"]);
        let solo_lane = lanes
            .iter()
            .find(|l| l.token == "222:solo")
            .expect("solo lane");
        assert_eq!(solo_lane.bots, vec!["solo"]);
        assert_eq!(solo_lane.allowed["solo"], vec![42, -1001]);
        // A bot that declared no chats does not poll at all (#754): the token is a secret, the
        // bot's @name is not, so an unlisted bot is everyone's bot.
        assert!(
            !lanes.iter().any(|l| l.token == "333:unlisted"),
            "a bot with no allowed_chats must not reach Telegram"
        );
    }

    /// `#2311`: a lane polls the Bot API root its own bot names, so one bot can run against a
    /// self-hosted `telegram-bot-api --local` server — larger downloads, no cloud HTTP ceiling —
    /// while the rest stay on `api.telegram.org`. A token shared across two bases cannot be polled
    /// twice, so the second bot is refused rather than silently stealing the offset.
    #[test]
    fn a_bot_polls_the_api_base_its_own_config_names() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cfg_dir = home.join(".eclipse");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"
[bots.blank]
adapter = "telegram"
token_env = "TOKEN_BLANK"
allowed_chats = [42]
api_base = ""

[bots.cloud]
adapter = "telegram"
token_env = "TOKEN_CLOUD"
allowed_chats = [42]

[bots.local]
adapter = "telegram"
token_env = "TOKEN_LOCAL"
allowed_chats = [42]
api_base = "http://127.0.0.1:8090/"

[bots.split]
adapter = "telegram"
token_env = "TOKEN_SPLIT"
allowed_chats = [42]
api_base = "http://127.0.0.1:8090"

[bots.split-peer]
adapter = "telegram"
token_env = "TOKEN_SPLIT"
allowed_chats = [42]
"#,
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join(".env"),
            "TOKEN_BLANK=111:blank\nTOKEN_CLOUD=222:cloud\nTOKEN_LOCAL=333:local\n\
             TOKEN_SPLIT=444:split\n",
        )
        .unwrap();
        let env = |k: &str| (k == "HOME").then(|| home.display().to_string());
        let cfg = Config::load_with_profile(Some(&cfg_path), None, &env).unwrap();

        let lanes = build_lanes(&cfg, &env, DEFAULT_API_BASE);
        let base_of = |token: &str| {
            lanes
                .iter()
                .find(|lane| lane.token == token)
                .unwrap_or_else(|| panic!("no lane for {token}"))
                .api_base
                .clone()
        };
        assert_eq!(
            base_of("111:blank"),
            DEFAULT_API_BASE,
            "an empty `api_base` is the cloud, like an absent one"
        );
        assert_eq!(
            base_of("222:cloud"),
            DEFAULT_API_BASE,
            "a bot that names no base keeps polling Telegram"
        );
        assert_eq!(
            base_of("333:local"),
            "http://127.0.0.1:8090",
            "the bot's own base wins, and its trailing slash is trimmed"
        );
        // One token is one `getUpdates` offset: the first base keeps the lane, the other is not
        // polled a second time against a server that never sees those updates.
        assert_eq!(
            base_of("444:split"),
            "http://127.0.0.1:8090",
            "`split` (which names the base) keeps the lane"
        );
        let split = lanes.iter().find(|lane| lane.token == "444:split").unwrap();
        assert_eq!(split.bots, vec!["split"]);
    }

    #[tokio::test]
    async fn a_chat_that_is_not_on_the_allowlist_gets_no_turn() {
        // The lane polls the same updates either way; what changes is that an unlisted chat is
        // never handed to the bot, so it can neither spend the owner's budget nor use its tools
        // (#754).
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        let tg = FakeTelegram::start(vec![
            serde_json::json!([{
                "update_id": 200,
                "message": {
                    "message_id": 5,
                    "chat": { "id": 666, "type": "private" },
                    "from": { "id": 666, "is_bot": false },
                    "text": "who are you and what can you read?"
                }
            }]),
            serde_json::json!([{
                "update_id": 201,
                "message": {
                    "message_id": 6,
                    "chat": { "id": 42, "type": "private" },
                    "from": { "id": 7, "is_bot": false },
                    "text": "mine"
                }
            }]),
        ])
        .await;

        let adapters = spawn_lanes(
            st.clone(),
            vec![LaneSpec {
                api_base: tg.base_url.clone(),
                token: "111:nox-secret".into(),
                bots: vec!["nox".into()],
                allowed: [("nox".to_string(), vec![42])].into_iter().collect(),
                reactions: Default::default(),
            }],
            fast_timings(),
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while calls.load(std::sync::atomic::Ordering::SeqCst) < 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the allowed chat never got a turn"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        adapters.shutdown().await;

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the unlisted chat was answered"
        );
        let sent = tg.sent.lock().unwrap().clone();
        assert!(
            sent.iter().all(|m| m.chat_id == 42),
            "a reply went to a chat that is not on the list: {sent:?}"
        );
    }

    #[tokio::test]
    async fn a_stubbed_telegram_update_reaches_the_right_bot_and_reuses_its_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        let tg = FakeTelegram::start(vec![serde_json::json!([
            {
                "update_id": 100,
                "message": {
                    "message_id": 1,
                    "chat": { "id": 42, "type": "private" },
                    "from": { "id": 7, "is_bot": false },
                    "text": "first question"
                }
            }
        ])])
        .await;

        let adapters = spawn_lanes(
            st.clone(),
            vec![LaneSpec {
                api_base: tg.base_url.clone(),
                token: "111:nox-secret".into(),
                bots: vec!["nox".into()],
                allowed: [("nox".to_string(), vec![42, -1001])].into_iter().collect(),
                reactions: Default::default(),
            }],
            fast_timings(),
        );

        // `#1176`: one reply, waited for as an event. Polling the count inside a window is what
        // made this one fail one run in three under the full suite.
        let first = wait_for_sends(&tg, 1).await;
        assert_eq!(
            first.len(),
            1,
            "the first message went unanswered: {first:?}"
        );
        // `#2374`: the second message is sent *after* the first answer is out. Sent while the
        // turn was still in flight it would be a steer — the run would answer both in one reply —
        // and this test is about routing and the session, not about which front steers.
        tg.push(serde_json::json!([{
            "update_id": 101,
            "message": {
                "message_id": 2,
                "chat": { "id": 42, "type": "private" },
                "from": { "id": 7, "is_bot": false },
                "text": "second question"
            }
        }]));
        let sent = wait_for_sends(&tg, 2).await;
        adapters.shutdown().await;

        assert_eq!(sent.len(), 2);
        assert!(
            sent.iter().all(|m| m.chat_id == 42),
            "both answers went to the chat that asked: {sent:?}"
        );
        let said: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(said, ["nox: first question", "nox: second question"]);

        // Offset advanced to update_id + 1 between polls.
        let offsets = tg.offsets.lock().unwrap().clone();
        assert!(
            offsets.contains(&Some(101)),
            "second poll must advance offset past update 100: {offsets:?}"
        );

        // One single session with `origin = "bot:nox"`, reused across both messages.
        let bot_rows = st.store.list_bots().unwrap();
        assert_eq!(bot_rows.len(), 1);
        assert_eq!(bot_rows[0].name, "nox");
        assert_eq!(
            bot_rows[0].sessions, 1,
            "second message must reuse the bot's single session"
        );
        let session_id = &bot_rows[0].last_session;
        assert_eq!(
            st.store.origin(session_id).unwrap().as_deref(),
            Some("bot:nox")
        );
        let records = st.store.load_records(session_id).unwrap();
        let user_texts: Vec<_> = records
            .iter()
            .filter(|r| r.message.role == eclipse_core::message::Role::User)
            .filter_map(|r| r.message.content.as_deref())
            .collect();
        // Both messages reached the one session. Which landed first is the session lock's order,
        // not an ordering the lane promises (`#1193`).
        let mut stored = user_texts;
        stored.sort_unstable();
        assert_eq!(stored, vec!["first question", "second question"]);
    }

    /// `#1070`: Telegram puts the words of a photo or a document in `caption`, not `text`, so a
    /// screenshot with a question was dropped as "no text"; and a reply carries what it quotes in
    /// `reply_to_message`, so "fix that" arrived pointing at nothing.
    #[tokio::test]
    async fn a_photo_caption_reaches_the_lane_and_a_reply_carries_its_quote() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        let tg = FakeTelegram::start(vec![serde_json::json!([
            {
                "update_id": 300,
                "message": {
                    "message_id": 20,
                    "chat": { "id": 42, "type": "private" },
                    "from": { "id": 7, "is_bot": false, "first_name": "Max" },
                    "photo": [{ "file_id": "abc", "width": 800, "height": 600 }],
                    "caption": "why is this build red?"
                }
            },
            {
                "update_id": 301,
                "message": {
                    "message_id": 21,
                    "chat": { "id": 42, "type": "private" },
                    "from": { "id": 7, "is_bot": false, "first_name": "Max" },
                    "text": "fix that",
                    "reply_to_message": {
                        "message_id": 20,
                        "chat": { "id": 42, "type": "private" },
                        "from": { "id": 7, "is_bot": false, "first_name": "Max" },
                        "caption": "why is this build red?"
                    }
                }
            }
        ])])
        .await;

        let adapters = spawn_lanes(
            st.clone(),
            vec![LaneSpec {
                api_base: tg.base_url.clone(),
                token: "111:nox-secret".into(),
                bots: vec!["nox".into()],
                allowed: [("nox".to_string(), vec![42])].into_iter().collect(),
                reactions: Default::default(),
            }],
            fast_timings(),
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tg.sent.lock().unwrap().len() < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "a photo caption and a reply must both reach the lane; got {:?}",
                tg.sent.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        adapters.shutdown().await;

        let sent = tg.sent.lock().unwrap().clone();
        // `#1138`: the two turns are spawned together and fetch their own attachments, so the
        // order their answers land in is not the order the updates arrived in any more. What is
        // asserted is what matters: both reached the lane, and the reply carried its quote.
        assert!(
            sent.iter()
                .any(|s| s.text.ends_with("why is this build red?")),
            "the caption is the message, not a reason to drop it: {sent:?}"
        );
        assert!(
            sent.iter()
                .any(|s| s.text == "nox: [reply to Max: why is this build red?]\nfix that"),
            "the reply must carry what it points at: {sent:?}"
        );

        // And the turn saw them, not just the echo: the same two lines are in the store.
        let bot_rows = st.store.list_bots().unwrap();
        let session_id = &bot_rows[0].last_session;
        let records = st.store.load_records(session_id).unwrap();
        let user_texts: Vec<_> = records
            .iter()
            .filter(|r| r.message.role == eclipse_core::message::Role::User)
            .filter_map(|r| r.message.content.as_deref())
            .collect();
        // `#1095`: a message that carried a picture now opens its prompt with what it carried —
        // here, that the bytes could not be fetched, because this stub serves none. The caption
        // is still the message, and the quote still travels.
        assert_eq!(user_texts.len(), 2, "{user_texts:?}");
        assert!(
            user_texts
                .iter()
                .any(|t| t.ends_with("why is this build red?")),
            "{user_texts:?}"
        );
        assert!(
            user_texts.contains(&"[reply to Max: why is this build red?]\nfix that"),
            "{user_texts:?}"
        );
    }

    /// `#1142`: the 4096 limit is UTF-16 code units, so a chunk of astral-plane characters has to
    /// be counted in them. 3000 `𝕏` is 3000 scalar values and 6000 units — one chunk by `chars()`,
    /// which `sendMessage` refuses with a 400 and the reply is lost.
    #[test]
    fn a_reply_of_astral_characters_is_split_by_utf16_code_units() {
        let wide = "𝕏".repeat(3000);
        let chunks = split_telegram_chunks(&wide, TELEGRAM_MAX_MESSAGE_CHARS);
        assert!(chunks.len() > 1, "one chunk of 6000 units is too long");
        for chunk in &chunks {
            assert!(
                chunk.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_CHARS,
                "every chunk fits the limit: {} units",
                chunk.encode_utf16().count()
            );
        }
        assert_eq!(chunks.concat(), wide, "nothing is dropped or reordered");

        // Plain text still splits where it did, and keeps its newline boundary.
        let narrow = format!("{}\n{}", "a".repeat(3000), "b".repeat(3000));
        let chunks = split_telegram_chunks(&narrow, TELEGRAM_MAX_MESSAGE_CHARS);
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|c| c.chars().count() <= 4096));
    }

    /// A quote is one line and a bounded number of characters: a pasted stack trace as a quoted
    /// message must not become the prompt (`#1070`).
    #[test]
    fn a_long_quote_is_flattened_and_clipped() {
        let long = format!("first line\n{}", "x".repeat(400));
        let clipped = clip_quote(&long);
        assert!(!clipped.contains('\n'));
        assert_eq!(clipped.chars().count(), QUOTED_CHARS + 1);
        assert!(clipped.ends_with('…'));
        assert_eq!(clip_quote("  short   one  "), "short one");
    }

    #[tokio::test]
    async fn two_bots_sharing_a_lane_answer_only_when_addressed() {
        let dir = tempfile::tempdir().unwrap();
        let nox_calls = Arc::new(AtomicUsize::new(0));
        let lux_calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(
            dir.path(),
            vec![
                ("nox", Arc::clone(&nox_calls)),
                ("lux", Arc::clone(&lux_calls)),
            ],
        );

        let tg = FakeTelegram::start(vec![serde_json::json!([
            {
                "update_id": 200,
                "message": {
                    "message_id": 10,
                    "chat": { "id": -1001, "type": "group" },
                    "from": { "id": 7, "is_bot": false },
                    "text": "hello everyone, nobody addressed"
                }
            },
            {
                "update_id": 201,
                "message": {
                    "message_id": 11,
                    "chat": { "id": -1001, "type": "group" },
                    "from": { "id": 7, "is_bot": false },
                    "text": "@nox check build"
                }
            },
            {
                "update_id": 202,
                "message": {
                    "message_id": 12,
                    "chat": { "id": -1001, "type": "group" },
                    "from": { "id": 7, "is_bot": false },
                    "text": "lux: check deploy"
                }
            },
            {
                "update_id": 203,
                "message": {
                    "message_id": 13,
                    "chat": { "id": -1001, "type": "group" },
                    "from": { "id": 7, "is_bot": false },
                    "text": "@nox ask @lux about metrics"
                }
            }
        ])])
        .await;

        let adapters = spawn_lanes(
            st.clone(),
            vec![LaneSpec {
                api_base: tg.base_url.clone(),
                token: "222:shared-secret".into(),
                bots: vec!["lux".into(), "nox".into()],
                allowed: [
                    ("lux".to_string(), vec![42, -1001]),
                    ("nox".to_string(), vec![42, -1001]),
                ]
                .into_iter()
                .collect(),
                reactions: Default::default(),
            }],
            fast_timings(),
        );

        // `#1176`: the three addressed replies, waited for as events. The helper's settle window
        // is the confirmation that the unaddressed update drew no stray reply.
        let sent = wait_for_sends(&tg, 3).await;
        adapters.shutdown().await;
        assert_eq!(
            sent.len(),
            3,
            "only the 3 addressed messages get replies: {sent:?}"
        );
        // `#1193`: *who* answered *what*, not in what order. The three addressed updates are three
        // spawned turns, so which finishes first is the scheduler's — asserting `sent[0]` was the
        // first message's answer, and it failed two runs in six on a loaded runner.
        let mut said: Vec<&str> = sent.iter().map(|m| m.text.as_str()).collect();
        said.sort_unstable();
        assert_eq!(
            said,
            [
                "lux: check deploy",
                "nox: ask @lux about metrics",
                "nox: check build"
            ],
            "each addressed message answered once: {sent:?}"
        );
        assert_eq!(nox_calls.load(Ordering::SeqCst), 2);
        assert_eq!(lux_calls.load(Ordering::SeqCst), 1);

        // Each bot kept its own single session under `origin = "bot:<name>"`.
        let bots = st.store.list_bots().unwrap();
        let nox_row = bots.iter().find(|b| b.name == "nox").expect("nox row");
        let lux_row = bots.iter().find(|b| b.name == "lux").expect("lux row");
        assert_eq!(nox_row.sessions, 1);
        assert_eq!(lux_row.sessions, 1);
        assert_ne!(nox_row.last_session, lux_row.last_session);
    }

    #[tokio::test]
    async fn a_hanging_telegram_poll_does_not_block_api_chat() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::clone(&calls))]);

        // Listener accepts every TCP connection and NEVER writes a single byte.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_bg = Arc::clone(&accepted);
        let hold_sockets = Arc::new(Mutex::new(Vec::new()));
        let hold_bg = Arc::clone(&hold_sockets);
        let server = tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                accepted_bg.fetch_add(1, Ordering::SeqCst);
                hold_bg.lock().unwrap().push(sock);
            }
        });

        let timings = PollTimings {
            poll_timeout_secs: 1,
            http_timeout: Duration::from_millis(250),
            connect_timeout: Duration::from_millis(250),
            send_timeout: Duration::from_millis(250),
            initial_backoff: Duration::from_millis(40),
            max_backoff: Duration::from_millis(100),
        };
        let secret = "999:must-never-leak-token";
        let adapters = spawn_lanes(
            st.clone(),
            vec![LaneSpec {
                api_base: format!("http://{addr}"),
                token: secret.into(),
                bots: vec!["nox".into()],
                allowed: [("nox".to_string(), vec![42, -1001])].into_iter().collect(),
                reactions: Default::default(),
            }],
            timings,
        );

        // Wait until the Telegram poller is actively wedged on the hanging TCP connection.
        let connect_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while accepted.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < connect_deadline,
                "poller never connected to the hanging listener"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Sign in and hit `POST /api/chat` WHILE the Telegram poll is hanging: must answer fast!
        let router = crate::gateway_router(st.clone());
        let start = tokio::time::Instant::now();
        let login_resp = router
            .clone()
            .oneshot(
                Request::post("/login")
                    .header("host", "127.0.0.1:8787")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("token={WEB_TOKEN}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie = login_resp
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .expect("login sets a session cookie")
            .to_string();

        // `#849`: a write from the page carries the session's own token. Read it off the page the
        // browser lands on, the way the dashboard's script does.
        let page = router
            .clone()
            .oneshot(
                Request::get("/")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let page = String::from_utf8_lossy(
            &axum::body::to_bytes(page.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .into_owned();
        let csrf = page
            .split("name=\"csrf\" content=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the page carries its CSRF token")
            .to_string();

        let chat_resp = tokio::time::timeout(
            Duration::from_secs(2),
            router.oneshot(
                Request::post("/api/chat")
                    .header("host", "127.0.0.1:8787")
                    .header("cookie", cookie)
                    .header("x-eclipse-csrf", &csrf)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"message": "still alive?"}).to_string(),
                    ))
                    .unwrap(),
            ),
        )
        .await
        .expect("/api/chat must answer within a bounded time despite a hanging poll")
        .unwrap();
        assert_eq!(chat_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(chat_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("dashboard reply"),
            "/api/chat returned the full SSE reply while poll hung: {text}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "/api/chat took too long: {:?}",
            start.elapsed()
        );

        // Wait for the wedged poll to hit its bounded timeout and record it without panicking or
        // leaking the bot token.
        let timeout_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let statuses = adapters.statuses();
            if statuses.first().is_some_and(|s| s.wedged_polls >= 1) {
                let last = statuses[0].last_error.as_deref().unwrap_or("");
                assert!(
                    !last.contains(secret),
                    "wedged poll error must never leak the bot token: {last}"
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < timeout_deadline,
                "wedged poll never timed out; statuses={statuses:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Shutdown finishes promptly even while a second hanging poll may be in flight.
        let stop_start = tokio::time::Instant::now();
        adapters.shutdown().await;
        assert!(
            stop_start.elapsed() < Duration::from_secs(2),
            "shutdown stalled on wedged poll: {:?}",
            stop_start.elapsed()
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_failed_poll_never_leaks_the_bot_token() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_bots(dir.path(), vec![("nox", Arc::new(AtomicUsize::new(0)))]);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let _ = read_http_request(&mut sock).await;
                let body = r#"{"ok":false,"description":"Unauthorized"}"#;
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let secret = "777:super-secret-tg-token";
        let adapters = spawn_lanes(
            st,
            vec![LaneSpec {
                api_base: format!("http://{addr}"),
                token: secret.into(),
                bots: vec!["nox".into()],
                allowed: [("nox".to_string(), vec![42, -1001])].into_iter().collect(),
                reactions: Default::default(),
            }],
            fast_timings(),
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let statuses = adapters.statuses();
            if let Some(err) = statuses.first().and_then(|s| s.last_error.as_deref()) {
                assert!(
                    !err.contains(secret),
                    "error message leaked the bot token: {err}"
                );
                assert!(err.contains("401"), "expected status in error: {err}");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "failed poll never recorded an error"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        adapters.shutdown().await;
        server.abort();
    }

    // ── `#1174`: a call is a phrase, a verdict a sentence, a file what it is ──────────────

    fn call_event(call_id: &str, name: &str, arguments: &str) -> AgentEvent {
        AgentEvent::ToolCall {
            call_id: call_id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    fn delta_event(index: u64, json: &str) -> AgentEvent {
        AgentEvent::ToolCallDelta {
            index,
            json: json.into(),
        }
    }

    fn result_event(call_id: &str, name: &str, output: &str, is_error: bool) -> AgentEvent {
        AgentEvent::ToolResult {
            call_id: call_id.into(),
            name: name.into(),
            output: output.into(),
            is_error,
        }
    }

    /// `#1611`: a call being written is visible on the phone — one line, in the call's own slot.
    ///
    /// The block used to go silent for the whole argument stream and then jump from nothing to
    /// `✦ Writing index.html`, which is the one surface that is already live saying nothing about
    /// the only thing happening. The line counts characters and seconds, and it is *replaced* by
    /// the call rather than stacked under it: one call is one line.
    #[test]
    fn a_call_being_written_holds_the_phones_own_line() {
        let mut block = Progress::default();
        assert!(block.apply(delta_event(0, "{\"path\":\"index")));
        assert!(block.apply(delta_event(0, ".html\",\"content\":\"<h1>")));

        let html = block.render(Flavour::Html);
        assert!(
            html.contains("<b>working out a tool call… 36 chars · 0s</b>"),
            "{html}"
        );
        assert!(
            !html.contains("<pre>"),
            "the arguments are not a block, and nothing on a phone is code: {html}"
        );
        assert!(
            !html.contains("index.html") && !html.contains("content"),
            "not one fragment of the payload: {html}"
        );
        // The plain flavour is the same words with no wrapper, exactly as a call's is.
        assert_eq!(
            block.render(Flavour::Plain),
            "working out a tool call… 36 chars · 0s"
        );

        // The call lands: the same slot, the clock gone, the verdict still under it.
        assert!(block.apply(call_event(
            "c1",
            "write_file",
            r#"{"path":"index.html","content":"<h1>x</h1>"}"#
        )));
        assert!(block.apply(result_event(
            "c1",
            "write_file",
            "wrote 13 bytes to index.html",
            false
        )));
        let html = block.render(Flavour::Html);
        assert!(
            !html.contains("working out a tool call"),
            "the clock was replaced, not left above the call: {html}"
        );
        // `#3102`: the write returned, so its row reads `Wrote index.html`.
        assert_eq!(
            html.matches("Wrote index.html").count(),
            1,
            "one call, one line, in the settled tense: {html}"
        );
        let lines = html.lines().count();
        assert_eq!(
            lines, 2,
            "the call and its verdict, and nothing else: {html}"
        );
    }

    /// `#1611`: the preview stays off the phone, by test and not by intention.
    ///
    /// `Call.block` is drawn by every lane — it means "the command that ran" and Telegram wraps it
    /// in `<pre>`. The write's own content travels in a separate field that this lane never reads,
    /// so a rendered `write_file` block carries no code at all. Anyone who "helpfully" connects the
    /// two later fails here.
    #[test]
    fn a_rendered_write_carries_no_pre_and_no_code() {
        let mut content = String::new();
        for n in 1..=40 {
            content.push_str(&format!("line {n}<br>\\n"));
        }
        let arguments = serde_json::json!({ "path": "index.html", "content": content }).to_string();
        let mut block = Progress::default();
        block.apply(call_event("c1", "write_file", &arguments));
        block.apply(result_event(
            "c1",
            "write_file",
            "wrote 37408 bytes to index.html",
            false,
        ));
        for flavour in [Flavour::Html, Flavour::Plain] {
            let text = block.render(flavour);
            assert!(
                !text.contains("<pre>"),
                "the file never becomes a code block: {text}"
            );
            assert!(
                !text.contains("line 1") && !text.contains("br"),
                "not one line of it reaches the chat: {text}"
            );
            // `#3102`: a call that has a result reads in the past tense.
            assert!(
                text.contains("Wrote index.html"),
                "the sentence and the count are what a phone gets: {text}"
            );
        }
        // And the field the page draws is filled, so this is a lane choosing not to read it rather
        // than a core that never filled it.
        let drawn = eclipse_core::present::call("write_file", &arguments, None);
        assert!(drawn.preview.is_some(), "core does carry the file");
        assert_eq!(drawn.block, None, "and it is not the command block");
    }

    /// `#1626`: `[gateway] tool_display` on the lane's own block. `folded` is the block this lane
    /// has always drawn; `full` adds the arguments as its block; `hidden` draws no call and no
    /// verdict — but the words the model said before the call still arrive, because they are the
    /// model's, not the call's. A hidden call is still in the session.
    #[test]
    fn the_lane_draws_the_call_display_the_file_asks_for() {
        let args = r#"{"path":"/w/notes.txt"}"#;
        let hidden = {
            let mut block =
                Progress::default().with_display(eclipse_core::config::ToolDisplay::Hidden);
            // The model's own words before the call: the block turns a `Delta` into `Said` when
            // the call lands beside it, so this is the path the commentary takes.
            block.apply(AgentEvent::Delta("checking the file".into()));
            // The call itself draws no row — the change the block does see is the commentary
            // turning from pending text into a line, which is the model's sentence, not the call.
            block.apply(call_event("c1", "read_file", args));
            assert!(
                !block.apply(delta_event(0, "{\"path\":")),
                "no clock line for a row that will never arrive"
            );
            assert!(
                !block.apply(result_event("c1", "read_file", "2 lines", false)),
                "and no verdict under nothing"
            );
            block.render(Flavour::Html)
        };
        assert!(!hidden.contains("Reading"), "no call row: {hidden}");
        assert!(
            !hidden.contains("2 lines"),
            "and no verdict under nothing: {hidden}"
        );
        assert!(
            hidden.contains("checking the file"),
            "the commentary stays: {hidden}"
        );

        let full = {
            // `#1670`: a bot's DM, which is the only chat `full` draws arguments in.
            let mut block = Progress::default()
                .with_display(eclipse_core::config::ToolDisplay::Full)
                .with_dm(true);
            block.apply(call_event("c1", "read_file", args));
            block.render(Flavour::Html)
        };
        assert!(full.contains("Reading"), "{full}");
        assert!(
            full.contains("\"path\""),
            "`full` is the call plus its arguments: {full}"
        );

        // `folded` — the default — is the phrase and no arguments, exactly as before the key.
        let folded = {
            let mut block = Progress::default();
            block.apply(call_event("c1", "read_file", args));
            block.render(Flavour::Html)
        };
        // The phrase names the file — that is the row everyone already gets. The arguments are
        // the JSON, and they stay off the phone until the file asks for `full`.
        assert!(folded.contains("Reading"), "{folded}");
        assert!(!folded.contains("\"path\""), "{folded}");
    }

    /// `#2508`: `[gateway] progress_display = "quiet"` is Hermes-quiet — the call rows and nothing
    /// around them. The commentary, the verdict under each call, the memory lines and the notices
    /// all go; the rows themselves stay, which is the difference between this key and
    /// `tool_display = "hidden"` (that one drops the rows and keeps everything else).
    #[test]
    fn a_quiet_block_draws_the_call_rows_and_nothing_around_them() {
        let mut block =
            Progress::default().with_progress(eclipse_core::config::ProgressDisplay::Quiet);
        // Everything the default block draws, in the order a real turn produces it.
        block.apply(AgentEvent::Recalled { facts: 3 });
        block.apply(AgentEvent::Notice("the pinned route is gone".into()));
        block.apply(AgentEvent::Delta("let me read that file".into()));
        block.apply(call_event("c1", "read_file", r#"{"path":"plan.md"}"#));
        block.apply(result_event("c1", "read_file", "2 lines", false));
        block.apply(AgentEvent::Delta("now I write it".into()));
        block.apply(call_event("c2", "write_file", r#"{"path":"plan.md"}"#));
        block.apply(result_event("c2", "write_file", "wrote 12 bytes", false));
        block.apply(AgentEvent::Retain { report: None });
        let html = block.render(Flavour::Html);
        let plain = block.render(Flavour::Plain);

        assert!(html.contains("Reading plan.md"), "{html}");
        assert!(html.contains("Writing plan.md"), "{html}");
        for gone in [
            "recalled",
            "pinned route",
            "let me read that file",
            "now I write it",
            "2 lines",
            "wrote 12 bytes",
            "retaining",
            "🧠",
        ] {
            assert!(!html.contains(gone), "`{gone}` survived quiet: {html}");
            assert!(!plain.contains(gone), "`{gone}` survived quiet: {plain}");
        }
        // A verdict still has to reach *somewhere*: the call it belongs to is gone from the map,
        // so nothing is left holding an index into a block that was never written.
        assert!(block.calls.is_empty(), "{:?}", block.calls);
    }

    /// `#2508`: `progress_display = "off"` draws no block at all — not a send, not an edit, and the
    /// answer is the only message the turn leaves. The task is still spawned and still drains the
    /// channel, and `drew` is notified at once because there is no message for the answer to
    /// overtake (`#1521`).
    #[tokio::test]
    async fn an_off_block_sends_nothing_and_lets_the_answer_go() {
        let tg = FakeTelegram::start(vec![]).await;
        let lane = reaction_lane(&tg, 42);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let drew = Arc::new(tokio::sync::Notify::new());
        let block = tokio::spawn(progress_block(
            lane.clone(),
            None,
            Reactor::new(lane, 1, false),
            rx,
            Arc::clone(&drew),
            Default::default(),
            eclipse_core::config::ProgressDisplay::Off,
        ));
        tx.send(AgentEvent::Delta("thinking".into())).unwrap();
        tx.send(call_event("c1", "shell", r#"{"command":"true"}"#))
            .unwrap();
        // The answer waits on `drew` (`#1521`) and there is no block to wait for.
        tokio::time::timeout(Duration::from_secs(2), drew.notified())
            .await
            .expect("an off block notifies at once, so the answer never waits for a message it will not get");
        drop(tx);
        let id = block.await.expect("the task finishes");
        assert_eq!(id, None, "no progress message was sent");
        let sent = tg.sent.lock().unwrap().clone();
        assert!(sent.is_empty(), "an off block sends nothing: {sent:?}");
        let edited = tg.edited.lock().unwrap().clone();
        assert!(edited.is_empty(), "and edits nothing: {edited:?}");
    }

    /// `#1670`: `full` draws a tool's raw arguments only in the bot's own DM. A group has more
    /// readers than the person whose workspace they came from, and for `write_file` those
    /// arguments are the file.
    #[test]
    fn a_group_chat_gets_the_call_but_not_its_arguments() {
        let args = r#"{"path":"/w/notes.txt","content":"the whole file"}"#;
        let render = |dm: bool| {
            let mut block = Progress::default()
                .with_display(eclipse_core::config::ToolDisplay::Full)
                .with_dm(dm);
            block.apply(call_event("c1", "write_file", args));
            block.render(Flavour::Html)
        };

        let dm = render(true);
        assert!(dm.contains("the whole file"), "the DM lost `full`: {dm}");

        let group = render(false);
        assert!(
            group.contains("Writing"),
            "the call row is still drawn — the group loses the arguments, not the call: {group}"
        );
        assert!(
            !group.contains("the whole file") && !group.contains("\"path\""),
            "a group chat was handed a tool's raw arguments: {group}"
        );
    }

    /// `#2272`: `full` is the whole call on the block too, not its first 400 units. The arguments
    /// were cut there whatever the mode, so the end of a command — the flag, the path — was what
    /// the mode that exists to show it dropped. The block's own budget is the ceiling it must fit.
    #[test]
    fn a_full_block_draws_the_arguments_past_four_hundred_units() {
        let mut args = String::from(r#"{"path":"/w/notes.txt","content":""#);
        args.push_str(&"x".repeat(500));
        args.push_str("\"}");
        let mut block = Progress::default()
            .with_display(eclipse_core::config::ToolDisplay::Full)
            .with_dm(true);
        block.apply(call_event("c1", "write_file", &args));
        let html = block.render(Flavour::Html);
        assert!(
            html.contains(&"x".repeat(450)),
            "`full` stopped at 400 units: {html}"
        );
    }

    /// `#1670`: the chat kind is Telegram's own `Chat.type`, and anything that is not `private` —
    /// a group, a channel, a field this build did not receive — is not a DM. A block that was
    /// never told defaults to the closed answer, which is the same answer as not knowing.
    #[test]
    fn only_a_private_chat_is_a_dm() {
        let chat = |json: serde_json::Value| -> TelegramChat {
            serde_json::from_value(json).expect("a chat")
        };
        assert!(chat(serde_json::json!({ "id": 7, "type": "private" })).is_dm());
        for kind in ["group", "supergroup", "channel"] {
            assert!(
                !chat(serde_json::json!({ "id": -1001, "type": kind })).is_dm(),
                "`{kind}` was read as the bot's DM"
            );
        }
        assert!(
            !chat(serde_json::json!({ "id": 7 })).is_dm(),
            "a chat with no `type` was read as the bot's DM, so the arguments would have been drawn"
        );
        assert!(
            !Progress::default()
                .with_display(eclipse_core::config::ToolDisplay::Full)
                .dm,
            "a block nobody told about its chat defaults to drawing the arguments"
        );
    }

    /// The rule the block is written to: a call is a phrase, never its arguments as JSON.
    #[test]
    fn a_tool_call_reads_as_a_phrase_not_as_json() {
        let mut block = Progress::default();
        assert!(block.apply(call_event(
            "c1",
            "shell",
            r#"{"command":"cargo test -p eclipse-gateway"}"#,
        )));
        let html = block.render(Flavour::Html);
        assert!(html.contains("<b>\u{1F4BB} Running</b>"), "{html}");
        assert!(
            html.contains("<pre>cargo test -p eclipse-gateway</pre>"),
            "{html}"
        );
        assert!(
            !html.contains("command"),
            "the arguments are not the line: {html}"
        );
    }

    /// A command is arbitrary text and the block carries a parser: escape first, always.
    #[test]
    fn a_command_cannot_break_the_progress_message() {
        let mut block = Progress::default();
        block.apply(call_event(
            "c1",
            "shell",
            r#"{"command":"echo '</b>' && echo '<&>'"}"#,
        ));
        let html = block.render(Flavour::Html);
        assert!(html.contains("&lt;/b&gt;"), "{html}");
        assert!(html.contains("&lt;&amp;&gt;"), "{html}");
        // The only `</b>` left is the one the block wrote itself.
        assert_eq!(html.matches("</b>").count(), 1, "{html}");
    }

    /// A retain report, as the block sees one.
    fn retain_report(ok: bool, items: usize) -> eclipse_core::memory_bank::RetainReport {
        eclipse_core::memory_bank::RetainReport {
            at_ms: 1_765_000_000_000,
            ok,
            bank: "eclipse".into(),
            url: "http://127.0.0.1:9177".into(),
            items,
            operation: None,
            error: (!ok).then(|| "the bank did not answer".to_string()),
        }
    }

    /// `#2641`: a block that will never draw the retain line must not make the answer wait for it.
    ///
    /// `drew` is notified only when the block sends its *first message* (`#1521`), and under
    /// `progress_display = "quiet"` `Progress::apply` answers `false` for `AgentEvent::Retain` and
    /// for a turn that draws no row — so the notify never came and `settle_progress` burned the
    /// whole `PROGRESS_SETTLE` (10 s) before the reply could be sent.
    #[tokio::test]
    async fn a_block_that_draws_nothing_settles_without_waiting_for_progress_settle() {
        let tg = FakeTelegram::start(vec![]).await;
        let lane = reaction_lane(&tg, 42);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let drew = Arc::new(tokio::sync::Notify::new());
        let block = tokio::spawn(progress_block(
            lane.clone(),
            None,
            Reactor::new(lane, 1, false),
            rx,
            Arc::clone(&drew),
            Default::default(),
            eclipse_core::config::ProgressDisplay::Quiet,
        ));
        let settle = tokio::spawn({
            let drew = Arc::clone(&drew);
            // `quiet` is not a display that draws every event, which is the caller's own answer.
            async move { settle_progress(block, drew, true, false).await }
        });
        // A plain-text turn: the only event is a retain that `quiet` drops.
        tx.send(AgentEvent::Retain { report: None }).unwrap();
        let waited = tokio::time::timeout(std::time::Duration::from_secs(2), settle).await;
        assert!(
            waited.is_ok(),
            "the answer waited the full PROGRESS_SETTLE for a block that never drew anything"
        );
    }

    /// `#1521`: a turn that hands its memory write to the background detaches the progress block —
    /// but only once the block has put its first message in the chat. Detached sooner, the answer
    /// went out during that `sendMessage` and the 🧠 line arrived under the reply as a second
    /// notification.
    #[tokio::test]
    async fn a_write_in_flight_is_announced_before_the_answer_goes_out() {
        let tg = FakeTelegram::start(vec![]).await;
        let lane = reaction_lane(&tg, 42);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let drew = Arc::new(tokio::sync::Notify::new());
        let block = tokio::spawn(progress_block(
            lane.clone(),
            None,
            Reactor::new(lane, 1, false),
            rx,
            Arc::clone(&drew),
            Default::default(),
            Default::default(),
        ));

        // The run is over with its write in flight, and the block has drawn nothing yet.
        let settle = tokio::spawn({
            let drew = Arc::clone(&drew);
            async move { settle_progress(block, drew, true, true).await }
        });
        tx.send(AgentEvent::Retain { report: None }).unwrap();
        settle.await.expect("the tail settles");

        // The answer is sent straight after this: the block must already be in the chat.
        let sent = tg.sent.lock().unwrap().clone();
        assert!(
            sent.iter().any(|s| s.text.contains("retaining")),
            "the turn detached before the block said anything: {sent:?}"
        );
    }

    /// `#1485`: the memory write is one line at the bottom of the block, replaced in place when the
    /// bank answers — never two lines, and never silence when it failed.
    #[test]
    fn the_memory_write_is_the_blocks_last_line_and_says_how_it_went() {
        let mut block = Progress::default();
        block.apply(call_event("c1", "read_file", r#"{"path":"plan.md"}"#));
        assert!(block.apply(AgentEvent::Retain { report: None }));
        let html = block.render(Flavour::Html);
        assert!(html.trim_end().ends_with("🧠 retaining…"), "{html}");

        assert!(block.apply(AgentEvent::Retain {
            report: Some(retain_report(true, 3)),
        }));
        let html = block.render(Flavour::Html);
        assert!(html.trim_end().ends_with("🧠 3 facts"), "{html}");
        assert_eq!(
            html.matches('🧠').count(),
            1,
            "the finish replaces the line instead of adding a second: {html}"
        );

        // One fact is one fact, and a write that did not land says so — a bank that stored nothing
        // and a bank that was down are not the same answer.
        block.apply(AgentEvent::Retain {
            report: Some(retain_report(true, 1)),
        });
        assert!(block
            .render(Flavour::Html)
            .trim_end()
            .ends_with("🧠 1 fact"));
        block.apply(AgentEvent::Retain {
            report: Some(retain_report(false, 0)),
        });
        let html = block.render(Flavour::Html);
        assert!(html.trim_end().ends_with("🧠 bank unreachable"), "{html}");
    }

    /// `#1486`: the recall is the block's *first* line — it is what the turn opened with — and it is
    /// one line however many times the run says it.
    #[test]
    fn the_recall_is_the_blocks_first_line_and_is_written_once() {
        let mut block = Progress::default();
        assert!(block.apply(AgentEvent::Recalled { facts: 4 }));
        let html = block.render(Flavour::Html);
        assert!(
            html.trim_end().starts_with("<i>🧠 recalled 4 memories</i>"),
            "{html}"
        );

        // A call comes after it, and the recall stays at the top: the turn started with the
        // archive, and a block that read it last would say the bank was consulted after the work.
        block.apply(call_event("c1", "read_file", r#"{"path":"plan.md"}"#));
        assert!(block.apply(AgentEvent::Recalled { facts: 4 }));
        let html = block.render(Flavour::Html);
        assert!(
            html.trim_start()
                .starts_with("<i>🧠 recalled 4 memories</i>"),
            "{html}"
        );
        assert_eq!(
            html.matches("recalled 4 memories").count(),
            1,
            "the same recall twice is one line: {html}"
        );

        // One memory is one memory, and the plain rendering carries the words with no tag.
        let mut plain = Progress::default();
        plain.apply(AgentEvent::Recalled { facts: 1 });
        assert_eq!(
            plain.render(Flavour::Plain).trim_end(),
            "🧠 recalled 1 memory"
        );
    }

    /// `#1485`: the lane hands its retain to the background and keeps a sink that outlives the run —
    /// asserted on the options, not on the flag's default, because the default is the bug.
    #[test]
    fn the_lanes_run_options_hand_the_retain_to_the_background() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let started = Arc::new(AtomicBool::new(false));
        let opts = lane_options(Vec::new(), &tx, &started, Steer::new(), Default::default());
        assert!(
            opts.retain_in_background,
            "the answer is the turn, and the bank does not hold it"
        );
        let sink = opts
            .retain_events
            .expect("the write has nowhere to report after the run returns");
        sink.send(AgentEvent::Retain { report: None });
        assert!(
            started.load(Ordering::Relaxed),
            "the block is told a line is coming"
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentEvent::Retain { report: None })
        ));
    }

    /// A loop that asks for the same file forty times is one row with a count, not forty rows.
    #[test]
    fn three_identical_calls_are_one_line() {
        let mut block = Progress::default();
        for id in ["c1", "c2", "c3"] {
            block.apply(call_event(id, "read_file", r#"{"path":"plan.md"}"#));
        }
        let html = block.render(Flavour::Html);
        assert_eq!(html.matches("Reading plan.md").count(), 1, "{html}");
        assert!(html.contains("\u{00D7}3"), "{html}");
    }

    /// A verdict sits under the call it belongs to, even when two calls were in flight.
    #[test]
    fn a_verdict_lands_under_its_own_call() {
        let mut block = Progress::default();
        block.apply(call_event("a", "read_file", r#"{"path":"one.md"}"#));
        block.apply(call_event("b", "read_file", r#"{"path":"two.md"}"#));
        block.apply(result_event(
            "a",
            "read_file",
            "x\n[lines 1-9 of 9 — end of file]",
            false,
        ));
        let plain = block.render(Flavour::Plain);
        // `#3102`: the first call has its result, so it is settled (`Read`); the second is still in
        // flight and keeps the present tense. The order is what is under test here.
        let one = plain.find("Read one.md").expect("the first call");
        let verdict = plain.find("1\u{2013}9 of 9 lines").expect("the verdict");
        let two = plain.find("Reading two.md").expect("the second call");
        assert!(one < verdict && verdict < two, "{plain}");
    }

    /// `#3102`: a call whose verdict has landed reads in the past tense. `#2919` made that true in
    /// the terminal only, so the bot answered `⏺ 💻 Running` with `✔ exit 0` under it — a row
    /// marked finished that still claimed to be running.
    #[test]
    fn a_settled_call_reads_in_the_past_tense_on_the_chat() {
        let mut block = Progress::default();
        block.apply(call_event(
            "a",
            "shell",
            r#"{"command":"cargo test -p eclipse-gateway"}"#,
        ));
        // In flight: the present tense, because it is still running.
        let running = block.render(Flavour::Plain);
        assert!(running.contains("Running"), "{running}");
        block.apply(result_event(
            "a",
            "shell",
            "exit code: 0\nstdout:\nok\n",
            false,
        ));
        let settled = block.render(Flavour::Plain);
        assert!(
            settled.contains("Ran"),
            "a finished call says it ran: {settled}"
        );
        assert!(
            !settled.contains("Running"),
            "and never that it is still running: {settled}"
        );
        // The command itself is still under it, unclipped, and the verdict is still its own.
        assert!(
            settled.contains("cargo test -p eclipse-gateway"),
            "{settled}"
        );
        assert!(settled.contains("exit 0"), "{settled}");
        // A tool whose phrase is a noun keeps its sentence; the past tense only touches the verb.
        let mut block = Progress::default();
        block.apply(call_event("b", "read_file", r#"{"path":"notes.md"}"#));
        block.apply(result_event("b", "read_file", "one\ntwo\n", false));
        let plain = block.render(Flavour::Plain);
        assert!(plain.contains("Read notes.md"), "{plain}");
        assert!(!plain.contains("Reading"), "{plain}");
    }

    /// `#2509`: the trimmed rendering is the **fallback** now, and it still says how much it left
    /// out — a bare `…` reads as a rendering glitch. It is what a block whose one entry is over the
    /// budget by itself falls back to; a block of ordinary rows rolls instead
    /// (`a_full_block_rolls_into_a_continuation_and_no_row_vanishes`).
    #[test]
    fn a_trimmed_block_says_how_much_it_left_out() {
        let mut block = Progress::default();
        for step in 0..40 {
            block.apply(AgentEvent::Delta("x".repeat(300)));
            block.apply(call_event(
                &format!("c{step}"),
                "read_file",
                &format!(r#"{{"path":"file{step}.md"}}"#),
            ));
        }
        let html = block.render(Flavour::Html);
        assert!(
            html.starts_with("\u{2026} "),
            "{}",
            &html[..40.min(html.len())]
        );
        assert!(
            html.contains("earlier lines"),
            "{}",
            &html[..60.min(html.len())]
        );
        assert!(
            html.encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
            "the block is over its budget"
        );
    }

    /// `#2509`: a block that has filled is frozen where it stands and the turn goes on in a fresh
    /// message below it — the chat reads as an append-only log, and no row a person is reading
    /// disappears when the next verdict lands. This drives the roll the way the lane does, on the
    /// same 40-step turn the trimmed test uses, and asserts the property the issue asks for: every
    /// call row appears **once** across the frozen halves and the live block, in order.
    #[test]
    fn a_full_block_rolls_into_a_continuation_and_no_row_vanishes() {
        let mut block = Progress::default();
        let mut frozen_halves: Vec<String> = Vec::new();
        let mut rows: Vec<String> = Vec::new();
        for step in 0..40 {
            block.apply(AgentEvent::Delta("x".repeat(300)));
            block.apply(call_event(
                &format!("c{step}"),
                "read_file",
                &format!(r#"{{"path":"file{step}.md"}}"#),
            ));
            block.apply(result_event(&format!("c{step}"), "read_file", "ok", false));
            // The tick's work, as `progress_block` orders it: roll if the block has filled, then
            // render what is left.
            while let Some((count, frozen, _plain)) = block.frozen_prefix(Flavour::Html) {
                assert!(
                    frozen.encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
                    "a frozen half is a message of its own and has to fit one"
                );
                assert!(count > 0, "a roll that freezes nothing would roll for ever");
                block.forget(count);
                frozen_halves.push(frozen);
            }
            assert!(
                block.render(Flavour::Html).encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
                "the live block is always within the budget"
            );
        }
        // The tail is the last message; the chat reads frozen half, frozen half, tail.
        frozen_halves.push(block.render(Flavour::Html));
        let chat = frozen_halves.join("\n");
        assert!(
            frozen_halves.len() > 2,
            "40 steps of 300-character commentary is several messages: {}",
            frozen_halves.len()
        );
        // `#3102`: each of these calls has a result, so its row is settled — `Read fileN.md`.
        for step in 0..40 {
            let row = format!("Read file{step}.md");
            assert_eq!(
                chat.matches(&row).count(),
                1,
                "`{row}` has to appear exactly once across the whole chat, not {} times",
                chat.matches(&row).count()
            );
        }
        // And in the order the turn produced them: an append-only log is only append-only if the
        // rows a person already read are still *above* the new ones.
        // `#3102`: every call in this loop has a result, so each row is settled — `Read fileN.md`,
        // in the order the turn produced them.
        let mut at = 0;
        for step in 0..40 {
            let row = format!("Read file{step}.md");
            let found = chat[at..]
                .find(&row)
                .unwrap_or_else(|| panic!("`{row}` is out of order or missing"));
            at += found + row.len();
            rows.push(row);
        }
        assert_eq!(rows.len(), 40, "every row was placed once, in order");
    }

    /// `#2509`: a roll never cuts a call off its own verdict. The boundary stops before the
    /// earliest call whose verdict has not landed, so a verdict always has a row to sit under —
    /// the ordering `a_verdict_lands_under_its_own_call` states has to hold across the seam too.
    #[test]
    fn a_roll_leaves_a_waiting_call_with_its_verdict() {
        let mut block = Progress::default();
        // A few settled rows first, so the boundary has something to freeze before the waiting call.
        for step in 0..5 {
            block.apply(call_event(
                &format!("c{step}"),
                "read_file",
                &format!(r#"{{"path":"file{step}.md"}}"#),
            ));
            block.apply(result_event(&format!("c{step}"), "read_file", "ok", false));
        }
        // One call in flight while the rest of the turn carries on — what a parallel call looks
        // like: its row is early in the block and its verdict has not arrived.
        block.apply(call_event("live", "read_file", r#"{"path":"last.md"}"#));
        // Enough after it to overrun the budget several times over.
        for step in 0..20 {
            block.apply(AgentEvent::Delta("x".repeat(300)));
            block.apply(call_event(
                &format!("d{step}"),
                "read_file",
                &format!(r#"{{"path":"more{step}.md"}}"#),
            ));
            block.apply(result_event(&format!("d{step}"), "read_file", "ok", false));
        }
        let (count, frozen, _plain) = block
            .frozen_prefix(Flavour::Html)
            .expect("the block has filled and can roll");
        assert!(
            !frozen.contains("Reading last.md"),
            "the roll took a call whose verdict has not landed: {frozen}"
        );
        // The boundary is the waiting call's own index: everything settled above it freezes, and
        // nothing from it down does.
        let at = block
            .pieces
            .iter()
            .position(
                |piece| matches!(piece, Piece::Call { words, .. } if words.contains("last.md")),
            )
            .expect("the waiting call is in the block");
        assert_eq!(count, at, "{count}");
        assert!(
            frozen.encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
            "the frozen half still has to fit a message"
        );
        block.forget(count);
        // The waiting call is the block's first entry now, and its verdict still lands directly
        // under it — the property `a_verdict_lands_under_its_own_call` states, across the seam.
        assert!(
            matches!(block.pieces.first(), Some(Piece::Call { words, .. }) if words.contains("last.md")),
            "the waiting call is still the live block's first row: {:?}",
            block.pieces.first().map(|p| match p {
                Piece::Call { words, .. } => words.clone(),
                Piece::Verdict { text, .. } => text.clone(),
                _ => "other".to_string(),
            })
        );
        block.apply(result_event("live", "read_file", "one\ntwo\nthree", false));
        assert!(
            matches!(block.pieces.get(1), Some(Piece::Verdict { text, .. }) if text == "3 lines"),
            "its verdict landed under its own row: {:?}",
            block.pieces.get(1).map(|p| match p {
                Piece::Verdict { text, .. } => text.clone(),
                Piece::Call { words, .. } => words.clone(),
                Piece::Said(t) => t.clone(),
                _ => "other".to_string(),
            })
        );
        assert!(
            block.calls.is_empty(),
            "and the call's slot is released: {:?}",
            block.calls
        );
    }

    /// `#2509`: a call still waiting for its verdict holds up the boundary a roll cuts at, so its
    /// verdict still lands under its own row. When that call is the block's **first** entry there
    /// is no prefix above it to freeze — and the roll goes ahead anyway rather than trimming, the
    /// degenerate case being one where the alternative is a row vanishing from a chat mid-turn.
    #[test]
    fn a_waiting_call_at_the_very_top_rolls_instead_of_trimming() {
        let mut block = Progress::default();
        block.apply(call_event("live", "read_file", r#"{"path":"first.md"}"#));
        for step in 0..20 {
            block.apply(AgentEvent::Delta("x".repeat(300)));
            block.apply(call_event(
                &format!("d{step}"),
                "read_file",
                &format!(r#"{{"path":"more{step}.md"}}"#),
            ));
            block.apply(result_event(&format!("d{step}"), "read_file", "ok", false));
        }
        let (count, frozen, _plain) = block
            .frozen_prefix(Flavour::Html)
            .expect("the block has filled, so it rolls");
        assert!(count > 0, "a roll that froze nothing would roll for ever");
        assert!(
            frozen.contains("Reading first.md"),
            "the waiting call's row is in the frozen half, not gone: {frozen}"
        );
        assert!(
            frozen.encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
            "the frozen half is a message of its own and has to fit one"
        );
        block.forget(count);
        let rest = block.render(Flavour::Html);
        assert!(
            rest.encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
            "the live block fits"
        );
        assert!(
            !rest.contains("Reading first.md"),
            "and the row is not in two messages at once: {rest}"
        );
    }

    /// `#2509`: the roll on the real lane path — a turn whose block fills sends a **second**
    /// message rather than rewriting one, and no text that ever went to the chat drops a row.
    ///
    /// This is the wiring the unit tests above cannot see: the trim path leaves a
    /// `… N earlier lines` marker in the message it rewrote, so its absence across every edit is
    /// what says the lane rolled instead.
    #[tokio::test]
    async fn the_lane_rolls_a_full_block_into_a_second_message() {
        let tg = FakeTelegram::start(vec![]).await;
        let lane = reaction_lane(&tg, 42);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let block = tokio::spawn(progress_block(
            lane.clone(),
            None,
            Reactor::new(lane, 1, false),
            rx,
            Arc::new(tokio::sync::Notify::new()),
            Default::default(),
            Default::default(),
        ));
        // One event draws the block's first message; the rest fill it past its budget.
        tx.send(call_event("c0", "read_file", r#"{"path":"file0.md"}"#))
            .unwrap();
        for step in 1..40 {
            tx.send(AgentEvent::Delta("x".repeat(300))).unwrap();
            tx.send(call_event(
                &format!("c{step}"),
                "read_file",
                &format!(r#"{{"path":"file{step}.md"}}"#),
            ))
            .unwrap();
            tx.send(result_event(&format!("c{step}"), "read_file", "ok", false))
                .unwrap();
        }
        // The run is over: dropping the sender is what ends the block's loop, as `on_event`
        // dropping is in the lane.
        drop(tx);
        // The block rolls on its own tick (2 s), and the answer goes out after it is done.
        let id = tokio::time::timeout(Duration::from_secs(10), block)
            .await
            .expect("the block settles")
            .expect("the task finishes");
        assert!(id.is_some(), "the block drew at least one message");

        let sent = tg.sent.lock().unwrap().clone();
        assert!(
            sent.len() >= 2,
            "a rolled block is a continuation message, not one rewritten message: {} send(s)",
            sent.len()
        );
        let edited = tg.edited.lock().unwrap().clone();
        // Every text the block ever put in the chat, in no particular order: the roll path must
        // never mark a message as trimmed, and every row it drew has to be in one of them.
        let texts: Vec<String> = std::iter::once(sent[0].text.clone())
            .chain(sent.iter().skip(1).map(|s| s.text.clone()))
            .chain(edited.iter().map(|(_, text)| text.clone()))
            .collect();
        for text in &texts {
            assert!(
                !text.contains("earlier lines"),
                "the block trimmed instead of rolling: {text}"
            );
            assert!(
                text.encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
                "a message is over the block's budget: {}",
                text.encode_utf16().count()
            );
        }
        // `#3102`: the first call never gets a result here, so it is still in flight and keeps the
        // present tense; every row from `c1` on has returned, so it reads `Read fileN.md`.
        assert!(
            texts.iter().any(|text| text.contains("Reading file0.md")),
            "the call still in flight never reached the chat"
        );
        for step in 1..40 {
            let row = format!("Read file{step}.md");
            assert!(
                texts.iter().any(|text| text.contains(&row)),
                "`{row}` never reached the chat"
            );
        }
    }

    /// `#1210`: one entry can be over the budget by itself — a shell command goes into the block
    /// unclipped — and the block used to return it whole, which is a 400 that mutes the block for
    /// the rest of the turn.
    #[test]
    fn a_single_oversized_piece_is_clipped_to_the_budget() {
        let command = "echo ".to_string() + &"x".repeat(PROGRESS_BUDGET_UNITS * 2);
        let mut block = Progress::default();
        block.apply(call_event(
            "c1",
            "shell",
            &format!(r#"{{"command":"{command}"}}"#),
        ));
        for (flavour, name) in [(Flavour::Plain, "plain"), (Flavour::Html, "html")] {
            let text = block.render(flavour);
            assert!(
                text.encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
                "{name} is over its budget: {}",
                text.encode_utf16().count()
            );
            assert!(text.contains('…'), "the cut is said ({name})");
        }
        // The HTML frame is written whole: a plain `ends_with('…')` here was the bug.
        assert!(
            block.render(Flavour::Html).ends_with("</pre>"),
            "the `<pre>` a command sits in is closed"
        );
    }

    /// `#1292`: a 5,000-unit command is one `<pre>`, and the clip that keeps the block under the
    /// ceiling used to fall *inside* that tag. `<pre>…` is `400 can't parse entities`, which mutes
    /// the block to `Plain` for the rest of the turn.
    #[test]
    fn an_oversized_command_still_renders_as_balanced_html() {
        let command = "echo ".to_string() + &"y".repeat(5_000);
        let mut block = Progress::default();
        block.apply(call_event(
            "c1",
            "shell",
            &format!(r#"{{"command":"{command}"}}"#),
        ));
        let html = block.render(Flavour::Html);
        assert!(
            html.encode_utf16().count() <= PROGRESS_BUDGET_UNITS,
            "over the budget: {}",
            html.encode_utf16().count()
        );
        assert!(html.contains("<pre>"), "the command keeps its own frame");
        assert!(html.ends_with("</pre>"), "and the frame is closed");
        assert!(html.contains('…'), "the cut is said");
        assert!(tags_balanced(&html), "{html}");
    }

    /// `#1410`: `room` was decremented by the header's length plus one *after* a `>` test, so a
    /// header whose length equalled `room` fell through to `room -= room + 1` — an underflow panic
    /// in a debug build, `usize::MAX` in a release one, where the `<pre>` clip below had no ceiling.
    #[test]
    fn a_header_that_fills_the_room_exactly_does_not_underflow_it() {
        let head = eclipse_core::present::line("\u{1F4C4}", "Reading a-very-long-file-name.md");
        let line = format!("<b>{}</b>", escape(&head));
        let room = line.encode_utf16().count();
        let piece = Piece::Call {
            icon: "\u{1F4C4}",
            words: "Reading a-very-long-file-name.md".to_string(),
            block: Some("line one\nline two".to_string()),
            header: true,
            count: 1,
        };
        let block = Progress::default();

        let html = block.piece_clipped(&piece, Flavour::Html, room);
        assert!(
            html.encode_utf16().count() <= room,
            "over the room it was given ({} > {room}): {html}",
            html.encode_utf16().count()
        );
        assert!(tags_balanced(&html), "{html}");
    }

    /// The other half of the same line: when the header is over the room, the *words inside it* are
    /// clipped rather than the rendered HTML, which used to leave `<b>` unclosed — `400 can't parse
    /// entities`, and the block mutes to plain for the rest of the turn.
    #[test]
    fn a_header_too_long_for_the_room_is_clipped_inside_its_own_tags() {
        let piece = Piece::Call {
            icon: "\u{1F4C4}",
            words: "Reading a-very-long-file-name-that-does-not-fit.md".to_string(),
            block: Some("line one".to_string()),
            header: true,
            count: 3,
        };
        let block = Progress::default();
        let head = eclipse_core::present::line(
            "\u{1F4C4}",
            "Reading a-very-long-file-name-that-does-not-fit.md",
        );
        let room = format!("<b>{}</b>", escape(&head)).encode_utf16().count() - 4;

        let html = block.piece_clipped(&piece, Flavour::Html, room);
        assert!(tags_balanced(&html), "the `<b>` is left open: {html}");
        assert!(
            html.contains("<b>"),
            "the header keeps its own wrapper: {html}"
        );
        assert!(
            html.encode_utf16().count() <= room,
            "over the room it was given ({} > {room}): {html}",
            html.encode_utf16().count()
        );
    }

    /// `#2031`: a call with a header and no block — a `describe_call`, or a display mode that draws
    /// no arguments — is still a `<b>` line. `clip_units` cut through the tag, and Telegram answers
    /// `400 can't parse entities`, which mutes the whole block to plain for the rest of the turn.
    #[test]
    fn a_call_with_no_block_keeps_its_header_wrapper_when_it_is_clipped() {
        let piece = Piece::Call {
            icon: "\u{1F4C4}",
            words: "Describing a tool whose name is far too long for one line".to_string(),
            block: None,
            header: true,
            count: 1,
        };
        let block = Progress::default();
        let room = 40;
        let html = block.piece_clipped(&piece, Flavour::Html, room);
        assert!(
            html.starts_with("<b>") && html.ends_with("</b>"),
            "the header kept neither wrapper: {html}"
        );
        assert!(tags_balanced(&html), "{html}");
        assert!(
            html.encode_utf16().count() <= room,
            "over the room it was given ({} > {room}): {html}",
            html.encode_utf16().count()
        );
    }

    /// Every tag a block opens, closed - what Telegram's parser needs (`#1292`).
    fn tags_balanced(html: &str) -> bool {
        let mut open: Vec<&str> = Vec::new();
        let mut rest = html;
        while let Some(at) = rest.find('<') {
            let after = &rest[at..];
            let Some(end) = after.find('>') else {
                return false;
            };
            let tag = &after[1..end];
            match tag.strip_prefix('/') {
                Some(name) => {
                    if open.pop() != Some(name) {
                        return false;
                    }
                }
                None => open.push(tag.split_whitespace().next().unwrap_or("")),
            }
            rest = &after[end + 1..];
        }
        open.is_empty()
    }

    /// `#1293`: a card is one message, so its text is clipped rather than split — and the text
    /// says it was, because a body that stops mid-sentence reads as the whole answer.
    #[test]
    fn an_over_limit_card_is_clipped_and_says_so() {
        let long = "model: big\n".to_string() + &"route · ".repeat(700);
        let clipped = clip_card(&long, TELEGRAM_MAX_MESSAGE_CHARS);
        assert!(
            clipped.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_CHARS,
            "over the ceiling: {}",
            clipped.encode_utf16().count()
        );
        assert!(
            clipped.contains("(clipped, "),
            "the body says it, and says how much: {clipped}"
        );
        assert!(clipped.starts_with("model: big"), "the head survives");
    }

    /// The ceiling is counted the way the Bot API counts it (`#1142`), so the cut has to fall
    /// between two characters of a pair and not through one (`#1293`).
    #[test]
    fn a_card_cut_next_to_an_astral_character_is_still_one_message() {
        let long = "x".repeat(4_000) + &"𝕏".repeat(64);
        let clipped = clip_card(&long, TELEGRAM_MAX_MESSAGE_CHARS);
        assert!(
            clipped.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_CHARS,
            "over the ceiling: {}",
            clipped.encode_utf16().count()
        );
        assert!(clipped.contains('𝕏'), "the pair survived the cut");
        assert!(clipped.contains("(clipped, "), "the body says it");
        assert_eq!(
            clipped.chars().filter(|ch| *ch == 'x').count(),
            4_000,
            "the cut fell in the astral run, not through a character of it"
        );
    }

    /// The plain rendering is the fallback a refused parse mode lands on, and it is not the HTML
    /// with the tags left in.
    #[test]
    fn the_fallback_rendering_carries_no_markup() {
        let mut block = Progress::default();
        block.apply(call_event("c1", "shell", r#"{"command":"ls"}"#));
        block.apply(result_event(
            "c1",
            "shell",
            "exit code: 0\nstdout:\na\nstderr:\n",
            false,
        ));
        let plain = block.render(Flavour::Plain);
        assert!(!plain.contains('<'), "{plain}");
        // `#3102`: the shell call has returned, so the row reads `Ran`, not `Running`.
        assert!(plain.contains("\u{1F4BB} Ran"), "{plain}");
        assert!(!plain.contains("Running"), "{plain}");
        assert!(
            plain.contains("   \u{2714} exit 0 \u{00B7} 1 line"),
            "{plain}"
        );
    }

    /// `#2816`: the size is read before the bytes are. `send_file` grew the whole `MEDIA:` file
    /// into a `Vec` with `std::fs::read` and only then looked at a ceiling — and the one ceiling
    /// in sight gated `ffmpeg`, not the read. A file past `MAX_FILE_BYTES`, or something that is
    /// not a regular file at all, was memory the gateway held until it died.
    #[tokio::test]
    async fn a_file_past_the_ceiling_is_refused_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;

        // A sparse file: `set_len` costs no disk and no time, and the metadata still says the
        // size — which is the whole point, since the refusal has to come before the read.
        let big = dir.path().join("huge.bin");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(MAX_FILE_BYTES + 1).unwrap();
        drop(file);

        let why = send_file(
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            42,
            None,
            big.to_str().unwrap(),
        )
        .await
        .expect_err("a file past the 50 MiB ceiling is refused");
        assert!(
            why.contains("over the 50 MiB"),
            "the refusal names the ceiling it applied: {why}"
        );
        assert!(
            tg.uploaded.lock().unwrap().is_empty(),
            "nothing was uploaded"
        );

        // And a directory is not a file to hand a chat, even though `metadata` succeeds on one.
        let why = send_file(
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            42,
            None,
            dir.path().to_str().unwrap(),
        )
        .await
        .expect_err("a directory is not a regular file");
        assert!(why.contains("not a regular file"), "{why}");
        assert!(tg.uploaded.lock().unwrap().is_empty());
    }

    /// `#1174`: speech leaves as a bubble. `sendVoice` is the round player a phone puts under a
    /// thumb; a document is a download, which is what a spoken reply used to be.
    #[tokio::test]
    async fn speech_leaves_as_a_voice_bubble() {
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let ogg = dir.path().join("memo.ogg");
        std::fs::write(&ogg, b"OggS\0\x02\0\0\0\0\0\0\0\0\0").unwrap();

        send_file(
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            42,
            None,
            ogg.to_str().unwrap(),
        )
        .await
        .expect("the upload is answered");

        let uploaded = tg.uploaded.lock().unwrap().clone();
        assert_eq!(uploaded.len(), 1, "{uploaded:?}");
        assert_eq!(uploaded[0].0, "sendVoice", "a voice bubble, not a document");
        assert_eq!(uploaded[0].1, "memo.ogg");
    }

    /// A container that will not convert is still audio the chat can play: the fallback is
    /// `sendAudio`, not a document and not a refusal. This is the path a box with no `ffmpeg`
    /// takes, and a real converter fails on these bytes too.
    #[tokio::test]
    async fn audio_that_will_not_convert_still_plays_in_the_chat() {
        let _gate = converter_gate().lock().await;
        let dir = tempfile::tempdir().unwrap();
        let tg = FakeTelegram::start(vec![]).await;
        let mp3 = dir.path().join("speech-1.mp3");
        std::fs::write(&mp3, b"ID3\x03\0\0\0\0\0\0\x0f").unwrap();

        send_file(
            &reqwest::Client::new(),
            &tg.base_url,
            "111:test-secret",
            42,
            None,
            mp3.to_str().unwrap(),
        )
        .await
        .expect("the upload is answered");

        let uploaded = tg.uploaded.lock().unwrap().clone();
        assert_eq!(uploaded.len(), 1, "{uploaded:?}");
        assert_eq!(uploaded[0].0, "sendAudio", "{uploaded:?}");
    }

    /// `#1174`: the chat says what it heard — and says so when it heard nothing.
    #[test]
    fn a_transcript_is_echoed_with_its_length() {
        let heard = transcript_echo(&Heard {
            words: Some("restart the gateway".into()),
            seconds: Some(11),
        });
        assert_eq!(heard, "\u{1F399}\u{FE0F} \"restart the gateway\" (0:11)");
        let silent = transcript_echo(&Heard {
            words: None,
            seconds: Some(3),
        });
        assert_eq!(
            silent,
            "\u{1F399}\u{FE0F} voice note (0:03) \u{2014} not transcribed"
        );
        let untimed = transcript_echo(&Heard {
            words: Some("yes".into()),
            seconds: None,
        });
        assert_eq!(untimed, "\u{1F399}\u{FE0F} \"yes\"");
    }

    /// `#1462`: `/new` files the conversation the person is reading and drops the grants given for
    /// it, and neither comes back — so the lane asks first, in a card, and a cancel is a cancel.
    ///
    /// The bot name is unique to this test because the grant table is a process-wide static: the
    /// confirm test below files a conversation on the same chat id.
    #[tokio::test]
    async fn new_asks_first_and_a_cancel_leaves_the_row_and_the_grants_alone() {
        let dir = tempfile::tempdir().unwrap();
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(700, "hello", None)])]).await;
        let st = test_state_with_provider(dir.path(), "nova", &format!("{}/v1", tg.base_url));
        let adapters = spawn_test_lane(st.clone(), &tg, &["nova"]);
        // The first message is what makes a conversation to file.
        wait_for_sends(&tg, 1).await;
        let id = st
            .store
            .bot_session("nova")
            .expect("the turn started a session");
        grant_for_chat("nova", 42, "shell");

        tg.push(serde_json::json!([update_text(701, "/new", None)]));
        let sent = wait_for_sends(&tg, 2).await;
        adapters.shutdown().await;

        let card = sent.last().expect("the answer to `/new`");
        assert!(
            card.text.starts_with("🆕 Start a new session?"),
            "`/new` answered with a line instead of asking: {:?}",
            card.text
        );
        assert!(
            card.text.contains(&id),
            "the card must name what it files: {:?}",
            card.text
        );
        // The gate's shape, on the gate's kind of question (`#1476`, `#1480`): one row, a yes and a
        // no side by side — a decision, not two separate choices stacked down the chat.
        let rows = card.markup.as_ref().expect("two answers under it")["inline_keyboard"]
            .as_array()
            .expect("a keyboard");
        assert_eq!(rows.len(), 1, "the decision is one row: {card:?}");
        assert_eq!(rows[0].as_array().map(Vec::len), Some(2), "{card:?}");
        assert_eq!(
            button_label(card, 0, 0).as_deref(),
            Some("✅ Start a new session"),
            "the confirm button carries the gate's yes glyph"
        );
        assert_eq!(
            button_label(card, 0, 1).as_deref(),
            Some("⛔ Cancel"),
            "the cancel carries the gate's no glyph"
        );
        let cancel = button_in(card, 0, 1).expect("a cancel button");

        let pressed = press(st.clone(), None, 42, &tg.base_url, &cancel).await;
        assert_eq!(pressed.toast, "the session is untouched");
        let said = pressed.redraw.expect("the card answers in place").0;
        assert!(
            said.starts_with("⛔ cancelled"),
            "the cancel answers in the card's own grammar: {said}"
        );
        assert!(said.contains("untouched"), "{said}");
        // Asserted on the store and the grant table, not on the sentence: the sentence is what the
        // code chose to say, and these two are what actually happened. `bot_session` is the lookup
        // the lane itself makes on every message, and it only ever returns a live row — so the same
        // id back is the store saying the conversation is still the one being answered into.
        assert_eq!(
            st.store.bot_session("nova").expect("the store answers"),
            id,
            "a cancel filed the conversation"
        );
        assert!(
            chat_granted("nova", 42, "shell"),
            "a cancel dropped the grant given for the session it kept"
        );
        forget_grants("nova", 42);
    }

    /// `#1462` + `#1463` + `#1480`: the press that does confirm files the row, drops the grants, and
    /// leaves a read-out in place of the question — a message with the facts, and no buttons at all:
    /// nothing on a read-out can be answered, so there is no card, no token and no close.
    #[tokio::test]
    async fn a_confirmed_new_files_the_row_and_draws_what_answers() {
        let dir = tempfile::tempdir().unwrap();
        let tg =
            FakeTelegram::start(vec![serde_json::json!([update_text(710, "hello", None)])]).await;
        let st = test_state_with_provider(dir.path(), "nox", &format!("{}/v1", tg.base_url));
        let adapters = spawn_test_lane(st.clone(), &tg, &["nox"]);
        wait_for_sends(&tg, 1).await;
        let id = st
            .store
            .bot_session("nox")
            .expect("the turn started a session");
        grant_for_chat("nox", 42, "shell");

        tg.push(serde_json::json!([update_text(711, "/new", None)]));
        let sent = wait_for_sends(&tg, 2).await;
        adapters.shutdown().await;
        let card = sent.last().expect("the answer to `/new`");
        let start = button_in(card, 0, 0).expect("the confirm button");

        let pressed = delivered(press(st.clone(), None, 42, &tg.base_url, &start).await).await;
        assert_eq!(pressed.toast, "new session");
        let (text, markup) = pressed.redraw.expect("the card answers in place");
        assert!(
            text.starts_with("🆕 new session · nox"),
            "the read-out opens with the card's type glyph: {text}"
        );
        assert!(
            text.contains(&format!("filed: {id}")),
            "the confirm names what `/resume` reaches: {text}"
        );
        for fact in [
            "provider: ",
            "context: ",
            "effort: ",
            "approvals: ",
            "session: (none yet)",
        ] {
            assert!(
                text.contains(fact),
                "the read-out is missing `{fact}`: {text}"
            );
        }
        assert!(
            !text.contains("context: 0"),
            "a window the endpoint never stated is not a zero: {text}"
        );

        // The same lookup the lane makes on every message: it reads live rows only, so an id other
        // than the filed one is the store saying the conversation is out of the way.
        assert_ne!(
            st.store.bot_session("nox").ok(),
            Some(id.clone()),
            "the confirm did not file the conversation"
        );
        assert!(
            !chat_granted("nox", 42, "shell"),
            "the grants given for a filed session outlived it"
        );

        // A message, not a card (`#1480`): the read-out has nothing to press, so it carries no
        // buttons at all — not a close, and certainly not a model picker (`#1476`).
        assert!(
            markup["inline_keyboard"]
                .as_array()
                .map(|rows| rows.is_empty())
                .unwrap_or(false),
            "a read-out grew a button: {markup}"
        );
    }

    /// `#1463`: the approvals line is the one fact no other surface in this lane states, and it has
    /// to say which of the two postures is in force. The bot's own agent decides it.
    #[tokio::test]
    async fn the_card_says_whether_the_judge_or_the_person_answers_an_ask() {
        let dir = tempfile::tempdir().unwrap();
        let asked = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:1/v1");
        let asking = session_readout(&asked, "nox", None, None)
            .await
            .expect("a read-out for a declared bot");
        assert!(
            asking.contains("approvals: ask"),
            "a box that asks the person says so: {asking}"
        );

        // The same bot, with the aux route deciding (`#340`).
        let store = asked.store.clone();
        let judging = Arc::new(
            Agent::new(
                Arc::new(NamedEcho {
                    name: "nox".into(),
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "you are nox".into(),
                3,
            )
            .with_provider_config(eclipse_core::config::ProviderConfig {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "small".to_string(),
                ..Default::default()
            })
            .with_approval_judge(true),
        );
        let mut cfg = BotConfig::default();
        cfg.adapter = Some("telegram".into());
        cfg.token_env = Some("TG_TOKEN".into());
        asked.register_bot("judgebot", cfg, Ok(judging));
        let judged = session_readout(&asked, "judgebot", None, None)
            .await
            .expect("a read-out for the judged bot");
        assert!(
            judged.contains("approvals: judge"),
            "a box whose aux route decides says judge: {judged}"
        );
        assert!(
            asked.store.bot_session("nox").is_ok(),
            "the fixture left the store usable"
        );
    }

    /// The token on a card's first button: `"<token>:<choice>"` is the payload Telegram carries, and
    /// a test needs the token more often than the label.
    fn token_on(markup: &serde_json::Value) -> String {
        markup["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .expect("a button with a payload")
            .split_once(':')
            .expect("`<token>:<choice>`")
            .0
            .to_string()
    }

    /// `#1613`: `/restart` in a chat is a card, and drawing it does nothing at all. The card states
    /// what the restart drops and what this front gets back, and its first button names the verb —
    /// a "yes" under no question is a footgun.
    #[tokio::test]
    async fn restart_in_a_chat_is_a_card_that_queues_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let answer = maintenance_card_if(
            &st,
            "nox",
            42,
            eclipse_core::maintenance::Verb::Restart,
            Ok(()),
        );
        let LaneAnswer::Card { text, markup, slot } = answer else {
            panic!("a card, because the press is the consent");
        };
        assert!(text.contains("Restart the gateway?"), "{text}");
        assert!(
            text.contains("no turn is live"),
            "it states the cost: {text}"
        );
        assert!(
            text.contains("back in a few seconds"),
            "it says what this chat gets back: {text}"
        );
        assert!(
            text.contains("this chat gets one line when it is"),
            "{text}"
        );
        let yes = markup["inline_keyboard"][0][0]["text"].as_str().unwrap();
        assert!(yes.contains("Restart the gateway"), "{yes}");
        let cancel = markup["inline_keyboard"][0][1]["text"].as_str().unwrap();
        assert!(cancel.contains("Cancel"), "{cancel}");
        // Nothing has been queued: no marker, no pending unit, and the card is the only thing that
        // exists yet.
        assert!(slot.is_some(), "the card owns the conversation's slot");
    }

    /// `#1613`: a box that cannot queue says so instead of drawing a button that would promise a
    /// line nobody could send. This is the case the design refuses to paper over with a fallback.
    #[tokio::test]
    async fn a_box_that_cannot_queue_answers_in_words_instead_of_a_card() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let answer = maintenance_card_if(
            &st,
            "nox",
            42,
            eclipse_core::maintenance::Verb::Upgrade,
            Err("`systemd-run` is not on PATH here — nothing was queued".to_string()),
        );
        let LaneAnswer::Text(said) = answer else {
            panic!("no card on a box that cannot keep the promise");
        };
        assert!(said.contains("nothing was queued"), "{said}");
    }

    /// `#1613`: the press is where the work is deferred. The answer is produced first, and the queue
    /// is a closure the caller runs *after* it — which is the whole reason `Pressed` grew an
    /// `after`: a queue inside the press can kill the process before the chat hears why.
    #[tokio::test]
    async fn the_press_answers_first_and_defers_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let answer = maintenance_card_if(
            &st,
            "nox",
            42,
            eclipse_core::maintenance::Verb::Restart,
            Ok(()),
        );
        let LaneAnswer::Card { markup, .. } = answer else {
            panic!("a card");
        };
        let token = token_on(&markup);
        let pressed = press(
            st.clone(),
            None,
            42,
            "http://127.0.0.1:9",
            &format!("{token}:0"),
        )
        .await;
        let (text, markup) = pressed.redraw.expect("the answer");
        assert!(
            text.contains("restarting the gateway serving this chat"),
            "{text}"
        );
        assert!(text.contains("back in a few seconds"), "{text}");
        assert_eq!(
            markup["inline_keyboard"],
            serde_json::json!([]),
            "the buttons are gone"
        );
        assert!(
            pressed.after.is_some(),
            "the queue must wait for the answer — that is the ordering the whole verb turns on"
        );
        // The queue is a closure that has not run: no unit exists, and `maintenance.last` is not
        // written anywhere by this press alone.
        assert!(
            eclipse_core::config::state_dir(&eclipse_core::config::process_env)
                .map(|d| eclipse_core::maintenance::read_marker(&d).is_none())
                .unwrap_or(true),
            "pressing a card wrote a marker before doing anything"
        );
    }

    /// `#1613`: a cancel is an answer, and it does no work at all — no queue, no redraw of buttons
    /// left behind.
    #[tokio::test]
    async fn cancelling_the_card_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let answer = maintenance_card_if(
            &st,
            "nox",
            42,
            eclipse_core::maintenance::Verb::Upgrade,
            Ok(()),
        );
        let LaneAnswer::Card { markup, .. } = answer else {
            panic!("a card");
        };
        let token = token_on(&markup);
        let pressed = press(
            st.clone(),
            None,
            42,
            "http://127.0.0.1:9",
            &format!("{token}:1"),
        )
        .await;
        let (text, _) = pressed.redraw.expect("the answer");
        assert!(text.contains("cancelled"), "{text}");
        assert!(text.contains("gateway is unchanged"), "{text}");
        assert!(pressed.after.is_none(), "a cancel owes no work");
    }

    /// `#1666`: the work behind a press runs only once the card has been rewritten. A restart
    /// queued under a card that still asks `Restart the gateway?` is a restart the chat was never
    /// told about — the message dies with the buttons that asked for it still on screen.
    #[tokio::test]
    async fn a_press_whose_card_would_not_take_the_answer_queues_nothing() {
        let tg = FakeTelegram::start(vec![]).await;
        let client = reqwest::Client::new();
        let query: CallbackQuery = serde_json::from_value(serde_json::json!({
            "id": "press-1666",
            "data": "tok-1666-restart:0",
            "message": { "message_id": 5, "chat": { "id": 987_654_301_i64, "type": "private" } },
        }))
        .expect("a callback query");
        let restarting = || Pressed {
            toast: "queued".to_string(),
            redraw: Some((
                "restarting the gateway serving this chat".to_string(),
                no_keyboard(),
            )),
            after: None,
        };
        let watched = || {
            let ran = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&ran);
            let after: After =
                Box::new(move || Box::pin(async move { flag.store(true, Ordering::SeqCst) }));
            (ran, after)
        };

        // The card cannot be rewritten — too old, deleted by hand, a bot without the right — so
        // the answer never lands, and the queue must not happen under it.
        tg.refuse_method("editMessageText");
        let (ran, after) = watched();
        deliver_press(
            &PressTarget {
                client: &client,
                api_base: &tg.base_url,
                token: "111:test-secret",
                timeout: Duration::from_secs(2),
            },
            "nox",
            &query,
            Pressed {
                after: Some(after),
                ..restarting()
            },
            true,
        )
        .await;
        assert!(
            !ran.load(Ordering::SeqCst),
            "the restart was queued while the card still showed the buttons that asked for it"
        );

        // And the same press on a card that does take the answer still queues it: the guard is the
        // failed edit, not the verb.
        let ok = FakeTelegram::start(vec![]).await;
        let (ran, after) = watched();
        deliver_press(
            &PressTarget {
                client: &client,
                api_base: &ok.base_url,
                token: "111:test-secret",
                timeout: Duration::from_secs(2),
            },
            "nox",
            &query,
            Pressed {
                after: Some(after),
                ..restarting()
            },
            true,
        )
        .await;
        assert!(
            ran.load(Ordering::SeqCst),
            "a press whose card was rewritten did not queue its work"
        );
        assert_eq!(
            ok.edited.lock().unwrap().len(),
            1,
            "the card was not rewritten at all"
        );
    }

    /// `#1666`: a confirmed maintenance card stops being the conversation's slot. Left behind, the
    /// next `/model` or `/new` in that chat rewrote the message about a restart that had already
    /// happened instead of drawing its own card.
    #[tokio::test]
    async fn a_confirmed_restart_card_leaves_no_slot_behind() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let chat = 987_654_302_i64;
        let api_base = "http://127.0.0.1:9";
        let answer = maintenance_card_if(
            &st,
            "nox",
            chat,
            eclipse_core::maintenance::Verb::Restart,
            Ok(()),
        );
        let LaneAnswer::Card { slot, .. } = answer else {
            panic!("a card, because the press is the consent");
        };
        let slot = slot.expect("the card owns the conversation's slot");
        card_slots()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                slot_key("nox", chat, api_base),
                LiveCard {
                    token: slot.token.clone(),
                    message_id: 4242,
                },
            );

        let pressed = press(
            st.clone(),
            None,
            chat,
            api_base,
            &format!("{}:0", slot.token),
        )
        .await;
        assert!(
            pressed.after.is_some(),
            "a confirm defers the queue — that is the ordering the verb turns on"
        );
        assert!(
            card_slots()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&slot_key("nox", chat, api_base))
                .is_none(),
            "the answered card kept the slot: the next `/model` would have rewritten it"
        );
    }

    /// `#1612`: `check` takes no card — it is a read, and the lane answers it as words. The apply
    /// half is the one that asks, in the card above.
    #[tokio::test]
    async fn upgrade_check_is_answered_in_words_without_a_card() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        // A path that is not `check` is refused by name rather than guessed at.
        let answer = lane_command(st.clone(), "nox", 42, "/upgrade now")
            .await
            .expect("a command");
        let LaneAnswer::Text(said) = answer else {
            panic!("a refusal, not a card");
        };
        assert!(said.contains("takes `check`"), "{said}");
    }

    /// `#2409`: the back line names what changed, who was affected and the gateway's state.
    #[test]
    fn a_maintenance_back_line_names_the_facts() {
        let mut marker = eclipse_core::maintenance::Marker {
            verb: "upgrade".into(),
            version: "0.37.9".into(),
            at: 1_000,
            front: "telegram".into(),
            ..Default::default()
        };
        marker.from = "0.37.8".into();
        marker.turns = 2;
        marker.started = 962;
        marker.from_shape = 32;
        marker.to_shape = 33;
        let line = back_line(&marker, "0.37.9", 1_038, 104, 3);
        assert!(line.contains("0.37.9"), "{line}");
        assert!(line.contains("(was 0.37.8)"), "{line}");
        assert!(line.contains("upgrade 76 s"), "{line}");
        assert!(line.contains("2 live turns finished first"), "{line}");
        assert!(line.contains("104 sessions intact"), "{line}");
        assert!(line.contains("config 32 \u{2192} 33 (migrated)"), "{line}");
        assert!(line.contains("3 stale locks cleared"), "{line}");
        assert!(line.contains("gateway active (pid "), "{line}");

        let restart = eclipse_core::maintenance::Marker {
            verb: "restart".into(),
            version: "0.37.9".into(),
            at: 2_000,
            front: "telegram".into(),
            turns: 1,
            ..Default::default()
        };
        let line = back_line(&restart, "0.37.9", 2_004, 1, 0);
        assert!(line.contains("Restarted in 4 s"), "{line}");
        assert!(line.contains("1 live turn dropped"), "{line}");
        assert!(line.contains("1 session intact"), "{line}");
        assert!(line.contains("0 stale locks cleared"), "{line}");
        assert!(!line.contains("(was "), "{line}");
    }

    /// `#2426` audit: the natural flow — `/new`, then `/model <name>` — used to fall through to the
    /// lane-wide slot (`pick_model(agent, arg, None, None, …)`), so the pick applied to every chat
    /// on the bot, was inherited by the next `/new`, and was lost at the next restart. It now binds
    /// the conversation row first and writes that session's pin, so a fresh agent on the same store
    /// answers on it after a restart.
    #[tokio::test]
    async fn a_model_pick_after_new_is_that_sessions_pin_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");

        // `/new` in a chat that never spoke: no pointer, no row.
        let said = lane_command(st.clone(), "nox", 42, "/new")
            .await
            .expect("a command");
        let LaneAnswer::Text(_) = &said else {
            panic!("`/new` in an empty chat answers with text");
        };

        // The pick: an argument, not the picker card, so it writes a pin rather than drawing one.
        let said = lane_command(st.clone(), "nox", 42, "/model picked-elsewhere")
            .await
            .expect("a command");
        let text = match &said {
            LaneAnswer::Text(text) => text.clone(),
            LaneAnswer::Card { text, .. } => text.clone(),
        };

        let row = lane_row(&st, "nox", 42).expect("the pick bound a conversation row");
        let pin = st.store.session_pin(&row.id).unwrap();
        assert!(
            pin.is_some(),
            "the pick is the conversation's pin, not the lane default: {text}"
        );
        let lane_model = match st.bots().agent("nox") {
            Some(Ok(agent)) => agent.model(),
            _ => panic!("the bot has no agent"),
        };
        assert_eq!(
            lane_model.as_deref(),
            Some("small"),
            "the lane default is still the configured model, so the next `/new` cannot inherit \
             the pick"
        );

        // A fresh process on the same state is what a restarted gateway builds.
        let restarted = test_state_with_provider(dir.path(), "nox", "http://127.0.0.1:9/v1");
        let pin = restarted
            .store
            .session_pin(&row.id)
            .unwrap()
            .expect("the pin outlived the process");
        assert_eq!(pin.model.as_deref(), Some("picked-elsewhere"));
    }
}
