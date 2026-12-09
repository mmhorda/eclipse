//! `#1324`: what this process is, and which lanes are attached to it.
//!
//! The dashboard is served by the gateway and used to say nothing about it. Uptime, restarts and
//! whether the Telegram poller was still polling lived in `journalctl` and nowhere else, so a
//! wedged lane and a lane that had answered a second ago drew the same Bots row.
//!
//! Two facts, two sources, and neither is a probe at request time:
//!
//! - **The process** knows when it started and what it serves. `restarts` is read once at startup
//!   from systemd (`NRestarts`), because a process cannot know how many times it has been replaced
//!   and asking systemd on every page load would be one fork per tab.
//! - **A lane** records its own health where it runs — the poller thread is the only place that
//!   knows a long-poll came back — and this is the shape it writes into. `/api/status` reads it.

use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// One Telegram lane, as its own thread last reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneReport {
    /// The lane's name: `telegram`, or one per distinct token when several are declared.
    pub lane: String,
    /// The bots that answer on it, in declaration order.
    pub bots: Vec<String>,
    /// `polling`, `backoff`, `stopped` or `failed` — decided by the lane, not by this page.
    pub state: &'static str,
    /// When the last `getUpdates` came back, in epoch milliseconds. `None` before the first.
    pub last_poll_ms: Option<u64>,
    /// The last thing that went wrong, already sanitised: a bot token lives in the URL.
    pub error: Option<String>,
}

/// Every lane this process started, by name.
///
/// A map rather than a list because a lane writes only its own row: a poller that has just come back
/// must not be able to erase the lane beside it, and `set` on a shared `Vec` would be exactly that.
#[derive(Debug, Default)]
pub struct Lanes(Mutex<std::collections::BTreeMap<String, LaneReport>>);

impl Lanes {
    /// One lane's own word about itself, replacing whatever it said before.
    pub fn upsert(&self, report: LaneReport) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(report.lane.clone(), report);
    }

    pub fn get(&self) -> Vec<LaneReport> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }
}

/// What the process knows about itself: its pid, when it started, and what systemd said about how
/// many starts came before this one.
#[derive(Debug)]
pub struct Life {
    pub pid: u32,
    started: Instant,
    started_ms: u64,
    /// `None` when there is no unit to read (a hand-started gateway): an unknown count, never zero.
    restarts: Mutex<Option<u64>>,
    /// The address this process serves, as it was bound.
    url: Mutex<String>,
}

impl Life {
    pub fn now() -> Self {
        let started_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            pid: std::process::id(),
            started: Instant::now(),
            started_ms,
            restarts: Mutex::new(None),
            url: Mutex::new(String::new()),
        }
    }

    pub fn uptime_secs(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn started_ms(&self) -> u64 {
        self.started_ms
    }

    /// What systemd said at startup, or `None` when there was no unit to ask.
    pub fn set_restarts(&self, count: Option<u64>) {
        *self.restarts.lock().unwrap_or_else(|e| e.into_inner()) = count;
    }

    pub fn restarts(&self) -> Option<u64> {
        *self.restarts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The address the gateway bound, once `startup::prepare` knows it.
    pub fn set_url(&self, url: impl Into<String>) {
        *self.url.lock().unwrap_or_else(|e| e.into_inner()) = url.into();
    }

    pub fn url(&self) -> String {
        self.url.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Default for Life {
    fn default() -> Self {
        Self::now()
    }
}

/// `NRestarts` for this user's gateway unit, or `None`.
///
/// Read **once**, at startup: systemd counts starts, so the number this process sees is the number
/// of times a gateway was started before it — which is exactly "how many restarts have happened".
/// A unit that does not exist, a `systemctl` that is not there, or an unparseable answer all mean
/// `None`, because a restart count of zero and "nobody could tell me" are different answers and
/// only one of them is honest.
pub fn restarts_from_systemd(unit: &str) -> Option<u64> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "show", unit, "-p", "NRestarts", "--value"])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()
}

/// Shared handle the page and the gateway both hold.
pub type Shared = Arc<Life>;
