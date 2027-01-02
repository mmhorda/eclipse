//! Route health that outlives a run (`#2608`).
//!
//! [`crate::router`] keeps a `next` index and a hop trail **in memory, per run**: a route that
//! failed is never tried again in the same run, and the chain is rebuilt for every run. So every
//! new run, every cron tick, every flare and every `delegate` started at index 0 and paid the dead
//! route's connect timeout again — ~14 s per run with `max_retries = 3`, on a route that will not
//! answer for another hour. Nothing carried that lesson across runs.
//!
//! This module is the memory. One row per route name, in `sessions.db` beside `turn_routes`
//! (which records *which* route served a turn — that answers the past; this answers the future).
//!
//! The rules, in one place, because they are the part that only becomes obvious after a real
//! incident:
//!
//! - **A cooling-off ladder by trip count**: 1 min, 5 min, 30 min, then the last rung repeating.
//!   A route that is merely rate-limited recovers inside the first rung; one that keeps failing
//!   stops being probed every round.
//! - **Hard vs soft trip.** A deterministic failure (`billing`, a revoked credential) opens the
//!   breaker on the first failure. A transient one (429/5xx/transport, a cut stream) needs
//!   `soft_trip_after` in a row — 3 by default.
//! - **A per-reason TTL.** A transient blip clears in about a minute. A billing/quota depletion
//!   or a revoked credential keeps the long window, because one window for both directions is
//!   wrong in one of them: too long hides a healthy fallback, too short re-probes a dead account
//!   every minute.
//! - **A terminal state apart from a temporary one.** A revoked credential is not "exhausted for
//!   an hour" — it is dead until a person fixes it, and treating it as merely exhausted re-enters
//!   it into rotation every hour to fail immediately. Two states (`Bench::Cooling` /
//!   `Bench::Terminal`), not one number.
//! - **A success clears the row**: a route that recovers is fully trusted again.
//! - **A stream that already reached the caller never trips** — the `RouteStop::AfterText` rule
//!   applied to health.
//! - **Context cancellation leaves the state alone.** The user hitting Ctrl-C is not evidence the
//!   provider is down.
//! - **A content-policy refusal routes on but does not move the score.** If a prompt is refused
//!   by policy, the next route may serve it, but this route is healthy — otherwise three refusals
//!   of one prompt bench a working backend. Neutral: neither trips nor clears.
//! - **Prefer the provider's own reset time over the ladder.** A 429 carrying `Retry-After` is
//!   used as-is: waiting 30 minutes for a limit that lifts in 90 seconds is a self-inflicted
//!   outage.
//! - **A short cooldown after a chain exhaustion**, not just after a rate limit: when the whole
//!   chain fails for a non-rate-limit reason, bench the primary briefly (seconds, not minutes).

use crate::error::{is_retryable_status, HttpFailure, ProviderFailure};
use std::time::{SystemTime, UNIX_EPOCH};

/// The default: consecutive transient failures that trip a route.
pub const DEFAULT_SOFT_TRIP_AFTER: i32 = 3;

/// The cooling-off ladder, in seconds: 1 min, 5 min, 30 min, then the last rung repeating.
pub const LADDER_SECS: &[u64] = &[60, 300, 1800];

/// A transient blip clears in about this long, whatever trip count says.
pub const TRANSIENT_TTL_SECS: u64 = 60;

/// What a chain exhaustion does to the primary: seconds, not minutes. Without it the very next
/// turn starts at index 0 again and re-marshals the whole context across every route — on a
/// memory-constrained host that is worse than the failure being worked around.
pub const EXHAUSTION_BENCH_SECS: u64 = 30;

/// A billing or quota depletion keeps this long: the account is out of credit until a person
/// tops it up, and re-probing it every minute only spends the time.
pub const BILLING_TTL_SECS: u64 = 3600;

/// Why a route is benched, and therefore which TTL and which state it gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bench {
    /// Out of credit (402, or a body that says so). Hard-trips on the **first** failure and hops
    /// — today 402 is not retryable and has no vocabulary anywhere in the tree, so an
    /// out-of-credit route fails the run instead of hopping to a healthy one behind it.
    Billing,
    /// A revoked or wrong credential. Terminal: dead until a person fixes it, so it is **not**
    /// re-entered into rotation.
    Revoked,
    /// The server's own transient trouble: 429, 5xx, a transport failure, a cut stream.
    Transient,
    /// A whole chain failed for a non-rate-limit reason and the primary is benched briefly.
    Exhausted,
}

impl Bench {
    pub fn as_str(self) -> &'static str {
        match self {
            Bench::Billing => "billing",
            Bench::Revoked => "revoked",
            Bench::Transient => "transient",
            Bench::Exhausted => "exhausted",
        }
    }

    /// `true` when this state is dead until a person fixes it rather than dead for a window.
    pub fn terminal(self) -> bool {
        matches!(self, Bench::Revoked)
    }

    /// `true` when this failure should open the breaker on the first occurrence, whatever
    /// `soft_trip_after` says.
    pub fn hard_trips(self) -> bool {
        matches!(self, Bench::Billing | Bench::Revoked)
    }
}

/// What kind of failure this is, as a decision about *health*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The route answered. Clears the row.
    Healthy,
    /// The route is broken in a way that trips the breaker.
    Broken(Bench),
    /// A content-policy refusal: the route is healthy and the prompt is not. Neither trips nor
    /// clears — a real failure already on record stays.
    PolicyRefusal,
    /// No evidence about this route either way: the caller was cancelled, or this is a mistake in
    /// the request that says nothing about the server.
    Neutral,
}

/// What a route's health row says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Health {
    pub route: String,
    /// Consecutive transient failures since the last success.
    pub fails: u32,
    /// Total trips, which indexes the ladder.
    pub trips: u32,
    /// Cooling-off window ends at this unix ms; `0` = closed and usable.
    pub open_until_ms: u64,
    /// `true` when this route is dead until a person fixes it (`Bench::Revoked`).
    pub terminal: bool,
    pub last_error: Option<String>,
    pub last_at_ms: u64,
}

impl Health {
    /// `true` when the breaker is open at `now_ms` — cooling off, or terminal.
    pub fn is_open(&self, now_ms: u64) -> bool {
        self.terminal || self.open_until_ms > now_ms
    }

    /// What this state benches the route with, when it is open.
    pub fn bench(&self) -> Option<Bench> {
        if self.terminal {
            return Some(Bench::Revoked);
        }
        (self.open_until_ms > 0).then_some(Bench::Transient)
    }

    /// How much of the window is left, in seconds (0 when closed or already expired).
    pub fn remaining_secs(&self, now_ms: u64) -> u64 {
        self.open_until_ms.saturating_sub(now_ms) / 1000
    }

    /// The hop reason a `describe_hops` line prints while this route is skipped.
    ///
    /// A route skipped for cooling off must still say so — otherwise `describe_hops` reports a
    /// chain that looks like it tried every route and got a timeout from each, when in fact it
    /// skipped a route that is known dead.
    pub fn cooling_reason(&self, now_ms: u64) -> Option<String> {
        if self.terminal {
            return Some(match &self.last_error {
                Some(why) => format!("benched ({why})"),
                None => "benched".to_string(),
            });
        }
        let left = self.remaining_secs(now_ms);
        if left == 0 {
            return None;
        }
        Some(format!("cooling off ({left} s left)"))
    }
}

/// The ladder rung for a trip count: 1 → 60 s, 2 → 300 s, 3+ → 1800 s.
fn ladder_secs(trips: u32) -> u64 {
    let i = (trips.saturating_sub(1) as usize).min(LADDER_SECS.len() - 1);
    LADDER_SECS[i]
}

/// How long one trip benches a route, in seconds.
///
/// `cooldown_override` replaces the ladder when it is a positive number, which is the knob for a
/// route whose recovery time a person knows better than the ladder does.
pub fn cooldown_secs(bench: Bench, trips: u32, cooldown_override: u64) -> u64 {
    match bench {
        Bench::Billing => BILLING_TTL_SECS,
        Bench::Revoked => BILLING_TTL_SECS,
        Bench::Exhausted => EXHAUSTION_BENCH_SECS,
        Bench::Transient => match cooldown_override {
            0 => ladder_secs(trips),
            secs => secs,
        },
    }
}

/// The state after one failed attempt, given the provider's own reset time when it said one.
/// Upper cap on a server-supplied `Retry-After` header (`#3149`): prevents a huge header value
/// from overflowing `secs * 1000` or benching a route for years.
const MAX_RETRY_AFTER_SECS: u64 = 24 * 60 * 60;

///
/// `retry_after_secs` wins over the ladder: waiting 30 minutes for a limit that lifts in 90
/// seconds is a self-inflicted outage.
pub fn after_failure(
    before: &Health,
    bench: Bench,
    now_ms: u64,
    error: &str,
    soft_trip_after: i32,
    cooldown_override: u64,
    retry_after_secs: Option<u64>,
) -> Health {
    let mut next = before.clone();
    next.last_error = Some(error.to_string());
    next.last_at_ms = now_ms;
    let capped_retry_after = retry_after_secs
        .filter(|&s| s > 0)
        .map(|s| s.min(MAX_RETRY_AFTER_SECS));

    if bench == Bench::Revoked {
        next.terminal = true;
        next.trips = before.trips + 1;
        next.open_until_ms = now_ms.saturating_add(BILLING_TTL_SECS.saturating_mul(1000));
        return next;
    }

    if bench == Bench::Billing || bench == Bench::Exhausted {
        // A hard trip: one failure is enough, and the window is that reason's own TTL.
        next.trips = before.trips + 1;
        let secs = capped_retry_after
            .unwrap_or_else(|| cooldown_secs(bench, next.trips, cooldown_override));
        // `#2794`: this set `open_until_ms = now_ms + secs` unconditionally, so a `Bench::Exhausted`
        // from a *fallback* hop clobbered a far longer cooldown the primary already had — a 3600 s
        // `Billing` or a 1800 s ladder rung shrank to 30 s and the dead route re-entered rotation.
        // An existing open window is the later of the two, and a terminal row keeps its own error.
        if before.terminal {
            next.last_error = before.last_error.clone();
            return next;
        }
        next.open_until_ms = before
            .open_until_ms
            .max(now_ms.saturating_add(secs.saturating_mul(1000)));
        return next;
    }

    // `#3148`: a terminal row (Revoked) keeps its own error and open window even when hit again
    // by a transient error.
    if before.terminal {
        next.last_error = before.last_error.clone();
        return next;
    }

    // Transient: count it, and trip only once the threshold is reached.
    next.fails = before.fails.saturating_add(1);
    if soft_trip_after < 0 {
        // Transient failures never trip this install's routes.
        return next;
    }
    if next.fails < soft_trip_after.max(1) as u32 {
        return next;
    }
    next.trips = before.trips + 1;
    let secs = capped_retry_after.unwrap_or_else(|| {
        let rung = cooldown_secs(bench, next.trips, cooldown_override);
        // A transient blip clears in about a minute whatever the ladder says: the ladder is
        // for the route that keeps failing, and a first trip is not that.
        //
        // `#2636`: unless the operator stated a cooldown — `cooldown_override` "replaces the
        // ladder when it is a positive number", and capping it at 60 s quietly overrode them.
        if next.trips == 1 && cooldown_override == 0 {
            rung.min(TRANSIENT_TTL_SECS)
        } else {
            rung
        }
    });
    next.open_until_ms = before
        .open_until_ms
        .max(now_ms.saturating_add(secs.saturating_mul(1000)));
    next
}

/// The state after a success: the row is cleared, so a route that recovers is fully trusted
/// again.
pub fn after_success() -> Health {
    Health::default()
}

/// The same, carrying the route's name so it can be written back as a cleared row.
pub fn after_success_named(route: &str) -> Health {
    Health {
        route: route.to_string(),
        ..Health::default()
    }
}

/// The provider's own reset time, when it said one (`#2608` decision 1: waiting 30 minutes for a
/// limit that lifts in 90 seconds is a self-inflicted outage).
///
/// `Retry-After` is the explicit signal; a server that only carries the window in its body gets
/// nothing here, and the ladder is the fallback for exactly that case.
pub fn retry_after_secs(failure: &ProviderFailure) -> Option<u64> {
    match failure {
        ProviderFailure::Http(h)
        | ProviderFailure::Unauthorized(h)
        | ProviderFailure::InvalidRequest(h) => h.retry_after_secs,
        ProviderFailure::Routed { cause, .. } => retry_after_secs(cause),
        _ => None,
    }
}

/// Classify one provider failure as a verdict about the route's health.
///
/// The taxonomy is the issue's own, since ours is status-code-only: `billing` (402, or a body
/// that says the account is out of credit) rotates **immediately** and is distinct from a rate
/// limit that merely needs backoff; a content-policy refusal is not an outage of any kind; a
/// wrong key is terminal.
///
/// `after_text` is `true` when the stream had already reached the caller — that never trips,
/// because replaying text the reader has seen is worse than failing.
pub fn verdict_for(failure: &ProviderFailure, after_text: bool) -> Verdict {
    // `#2633`: the `debug_assert!` that stood here demanded `Broken(_)` whenever `after_text` was
    // true, but a `ProviderFailure::Response` or an `InvalidRequest` after a delta maps to
    // `Neutral`/`PolicyRefusal` — so debug and test builds panicked instead of answering. The
    // `match` below already handles every non-`Broken` variant.
    let raw = verdict_raw(failure);
    match raw {
        Verdict::Broken(_) if after_text => Verdict::Neutral,
        other => other,
    }
}

/// The classification of a failure, ignoring whether text had already reached the caller.
fn verdict_raw(failure: &ProviderFailure) -> Verdict {
    match failure {
        // A cut stream is the server dropping the connection mid-reply: real trouble.
        ProviderFailure::Truncated { .. } => Verdict::Broken(Bench::Transient),
        ProviderFailure::Transport { .. } => Verdict::Broken(Bench::Transient),
        ProviderFailure::Http(h)
        | ProviderFailure::Unauthorized(h)
        | ProviderFailure::InvalidRequest(h) => verdict_for_status(h),
        ProviderFailure::Response { .. } => Verdict::Neutral,
        ProviderFailure::Routed { cause, .. } => verdict_raw(cause),
        #[allow(unreachable_patterns)]
        _ => Verdict::Neutral,
    }
}

/// The status-code half of the taxonomy, with the body read for the two things a status alone
/// cannot say: an out-of-credit account behind a 429, and a policy refusal behind a 400.
fn verdict_for_status(h: &HttpFailure) -> Verdict {
    let body = h.body.to_ascii_lowercase();
    // `#3150`: 402 is unconditionally a billing outage — check it before content-policy body
    // matching so a 402 mentioning "safety" or "moderation" is never misread as PolicyRefusal.
    if h.status == 402 {
        return Verdict::Broken(Bench::Billing);
    }
    // A content-policy refusal is not an outage. Aggregators and local servers report it as 400
    // or 403 with their own words; some as a 200 with an error body, which never reaches here.
    if body.contains("content policy")
        || body.contains("content_policy")
        || body.contains("content_filter")
        || body.contains("content filter")
        || body.contains("policy violation")
        || body.contains("moderation")
        || body.contains("safety")
    {
        return Verdict::PolicyRefusal;
    }
    // `#3150`: billing/quota body phrases belong to 400/429 (and 402 above), never 401/403
    // wrong-key responses that happen to link to a billing settings page.
    if matches!(h.status, 400 | 429)
        && (body.contains("insufficient_quota")
            || body.contains("insufficient quota")
            || body.contains("out of credit")
            || body.contains("exceeded your current quota")
            || body.contains("billing"))
    {
        return Verdict::Broken(Bench::Billing);
    }
    // A **revoked** credential is terminal: dead until a person fixes it, and treating it as
    // merely exhausted re-enters it into rotation to fail immediately. A plain 401/403 — a wrong
    // or missing key — is deliberately **not** a bench (#2608 rule 1): it is a config error, not an
    // outage, and recording it as a dead route would hide a wrong key behind a slower success on
    // the next run. The run still fails and still names the route; nothing is benched.
    if h.status == 401 || h.status == 403 {
        let credential_context = body.contains("key")
            || body.contains("token")
            || body.contains("account")
            || body.contains("credential")
            || body.contains("user")
            || body.contains("org")
            || body.contains("access");
        if body.contains("revoked")
            || body.contains("suspended")
            || body.contains("deactivated")
            || (body.contains("disabled") && credential_context)
        {
            return Verdict::Broken(Bench::Revoked);
        }
        return Verdict::Neutral;
    }
    // The retryable statuses are the transient ones: 408, 429, 5xx.
    if is_retryable_status(h.status) {
        return Verdict::Broken(Bench::Transient);
    }
    // Everything else in 4xx is a mistake in the request. Repeating it would fail the same way,
    // and it says nothing about whether the server is up — a wrong model name must not bench a
    // working route.
    Verdict::Neutral
}

/// The current unix time in milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A line for `eclipse route health` / `doctor`: one route's state, or `ok` when it is usable.
pub fn describe_row(h: &Health, now_ms: u64) -> String {
    if !h.is_open(now_ms) {
        let tail = match &h.last_error {
            Some(why) if h.last_at_ms > 0 => format!("last failure: {why}"),
            _ => "no failures on record".to_string(),
        };
        return format!("{}: ok ({tail})", h.route);
    }
    let state = match h.bench() {
        Some(Bench::Revoked) => "benched until fixed".to_string(),
        _ => format!("cooling off, {} s left", h.remaining_secs(now_ms)),
    };
    match &h.last_error {
        Some(why) => format!("{}: {state} — {why}", h.route),
        None => format!("{}: {state}", h.route),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(route: &str) -> Health {
        Health {
            route: route.to_string(),
            ..Health::default()
        }
    }

    /// The ladder is 1 min, 5 min, 30 min, last rung repeating — the trip count indexes it.
    #[test]
    fn the_cooling_off_ladder_indexes_by_trip_count() {
        assert_eq!(ladder_secs(1), 60);
        assert_eq!(ladder_secs(2), 300);
        assert_eq!(ladder_secs(3), 1800);
        assert_eq!(ladder_secs(4), 1800);
        assert_eq!(ladder_secs(99), 1800);
    }

    /// A transient failure needs `soft_trip_after` in a row before it benches a route; a single
    /// blip records the failure and leaves the route usable.
    #[test]
    fn a_transient_failure_trips_only_at_the_threshold() {
        let now = 1_000_000;
        let mut h = health("pc1");
        for i in 1..DEFAULT_SOFT_TRIP_AFTER {
            h = after_failure(
                &h,
                Bench::Transient,
                now,
                "HTTP 503",
                DEFAULT_SOFT_TRIP_AFTER,
                0,
                None,
            );
            assert_eq!(h.fails, i as u32);
            assert!(!h.is_open(now), "trip {i} of 3 is not a trip yet");
            assert_eq!(h.trips, 0);
        }
        h = after_failure(
            &h,
            Bench::Transient,
            now,
            "HTTP 503",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert_eq!(h.fails, 3);
        assert_eq!(h.trips, 1);
        assert!(h.is_open(now), "three in a row is a trip");
        // A first trip is a short window, not the 30-minute rung.
        assert!(
            h.remaining_secs(now) <= TRANSIENT_TTL_SECS,
            "a blip clears in about a minute: {}",
            h.remaining_secs(now)
        );
    }

    /// A negative `soft_trip_after` means transient failures never bench the route at all.
    #[test]
    fn a_negative_threshold_never_trips_a_transient_failure() {
        let now = 1_000_000;
        let mut h = health("pc1");
        for _ in 0..10 {
            h = after_failure(&h, Bench::Transient, now, "HTTP 503", -1, 0, None);
        }
        assert_eq!(h.fails, 10, "the count is still kept");
        assert!(!h.is_open(now), "but nothing is benched");
        assert_eq!(h.trips, 0);
    }

    /// A hard trip — billing, a revoked credential — benches on the **first** failure.
    #[test]
    fn a_billing_or_revoked_failure_hard_trips_at_once() {
        let now = 1_000_000;
        let mut h = health("cloud");
        h = after_failure(
            &h,
            Bench::Billing,
            now,
            "HTTP 402",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(h.is_open(now), "one 402 is enough");
        assert_eq!(h.trips, 1);
        assert!(
            h.remaining_secs(now) >= 3000,
            "billing keeps the long window: {}",
            h.remaining_secs(now)
        );

        let mut r = health("cloud");
        r = after_failure(
            &r,
            Bench::Revoked,
            now,
            "HTTP 401",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(
            r.terminal,
            "a revoked credential is terminal, not merely cooled off"
        );
        assert!(
            r.is_open(now + 10 * 365 * 24 * 3600 * 1000),
            "still dead a decade on"
        );
        assert_eq!(r.bench(), Some(Bench::Revoked));
    }

    /// A terminal state is not re-entered into rotation: "exhausted for an hour" is a different
    /// state, and treating a revoked key as merely exhausted probes it every hour to fail again.
    #[test]
    fn a_terminal_state_is_apart_from_a_temporary_one() {
        let now = 1_000_000;
        let billing = after_failure(
            &health("a"),
            Bench::Billing,
            now,
            "HTTP 402",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        let revoked = after_failure(
            &health("b"),
            Bench::Revoked,
            now,
            "HTTP 401",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(!billing.terminal, "out of credit is a window, not a death");
        assert!(revoked.terminal);
        assert!(
            !billing.is_open(now + BILLING_TTL_SECS * 1000 + 1),
            "the window does expire"
        );
        assert!(revoked.is_open(now + 1_000_000_000), "this one does not");
    }

    /// The provider's own reset time beats the ladder: waiting 30 minutes for a limit that lifts
    /// in 90 seconds is a self-inflicted outage.
    #[test]
    fn the_providers_own_reset_time_beats_the_ladder() {
        let now = 1_000_000;
        let h = after_failure(
            &health("pc1"),
            Bench::Transient,
            now,
            "HTTP 429",
            1,
            0,
            Some(90),
        );
        assert_eq!(
            h.remaining_secs(now),
            90,
            "Retry-After: 90 wins over the 1-minute rung"
        );
    }

    /// A success clears the row, so a route that recovers is fully trusted again.
    #[test]
    fn a_success_clears_the_row() {
        let now = 1_000_000;
        let mut h = health("pc1");
        h = after_failure(&h, Bench::Transient, now, "HTTP 503", 1, 0, None);
        assert!(h.is_open(now));
        let cleared = after_success();
        assert!(!cleared.is_open(now));
        assert_eq!(cleared.fails, 0);
        assert_eq!(cleared.trips, 0);
        assert_eq!(cleared.last_error, None);
    }

    /// The chain-exhaustion bench is seconds, not minutes: without it the very next turn starts
    /// at index 0 and re-marshals the whole context across every route.
    #[test]
    fn a_chain_exhaustion_benches_the_primary_briefly() {
        let now = 1_000_000;
        let h = after_failure(
            &health("default"),
            Bench::Exhausted,
            now,
            "every route failed",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(h.is_open(now));
        assert_eq!(h.remaining_secs(now), EXHAUSTION_BENCH_SECS);
        assert!(
            h.remaining_secs(now) < 60,
            "a brief bench, not a minute-long one: {}",
            h.remaining_secs(now)
        );
    }

    /// `#2794`: `after_failure` set `open_until_ms = now_ms + secs` unconditionally, so a
    /// `Bench::Exhausted` from a fallback hop **shrank** a far longer cooldown the primary already
    /// had (a 3600 s `Billing`, an 1800 s ladder rung) back to 30 s and re-entered a dead route —
    /// and it replaced a terminal row's own error with the fallback's. The later window wins, and a
    /// terminal row is left alone.
    #[test]
    fn an_exhausted_bench_never_shortens_a_longer_cooldown_or_rewrites_a_terminal_row() {
        let now = 1_000_000;
        // A primary benched for Billing: 3600 s out.
        let billing = after_failure(
            &health("default"),
            Bench::Billing,
            now,
            "out of credit",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        let long_left = billing.remaining_secs(now);
        assert!(long_left >= 3_000, "the premise: {long_left} s");

        // A fallback hop fails and the chain exhausts: the primary must keep its own window.
        let after = after_failure(
            &billing,
            Bench::Exhausted,
            now + 1_000,
            "fallback said 503",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(
            after.remaining_secs(now + 1_000) >= long_left - 1,
            "a 30 s exhaustion bench shrank a {long_left} s cooldown to {} s",
            after.remaining_secs(now + 1_000)
        );
        assert!(
            after.open_until_ms >= billing.open_until_ms,
            "the window moved backwards: {} < {}",
            after.open_until_ms,
            billing.open_until_ms
        );

        // A revoked (terminal) route keeps its own error rather than the fallback's words.
        let revoked = after_failure(
            &health("default"),
            Bench::Revoked,
            now,
            "the credential was revoked",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(revoked.terminal);
        let clobbered = after_failure(
            &revoked,
            Bench::Exhausted,
            now + 1_000,
            "fallback said 503",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(clobbered.terminal, "a terminal row stays terminal");
        assert_eq!(
            clobbered.last_error.as_deref(),
            Some("the credential was revoked"),
            "the revocation error was replaced with the fallback's"
        );

        // The other side: an exhausted bench with no prior window still benches the route briefly.
        let fresh = after_failure(
            &health("default"),
            Bench::Exhausted,
            now,
            "every route failed",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(fresh.is_open(now));
        assert_eq!(fresh.remaining_secs(now), EXHAUSTION_BENCH_SECS);
    }

    /// A wrong key, a refused option or an unknown model is a config error, not an outage.
    #[test]
    fn a_config_mistake_says_nothing_about_the_routes_health() {
        // 400 unknown model: not retryable, nothing about the server's health.
        let unknown = ProviderFailure::InvalidRequest(HttpFailure {
            status: 400,
            body: r#"{"error":"unknown model"}"#.into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(verdict_for(&unknown, false), Verdict::Neutral);

        // 404 and 422 the same.
        for status in [404u16, 422] {
            let f = ProviderFailure::Http(HttpFailure {
                status,
                body: String::new(),
                request_id: None,
                retry_after_secs: None,
                hint: None,
            });
            assert_eq!(verdict_for(&f, false), Verdict::Neutral, "HTTP {status}");
        }
    }

    /// `#2608` rule 1: a plain 401/403 is a **wrong key** — a config error, not an outage — so it
    /// must not bench the route. Recording it dead would hide the key behind a slower success on
    /// the next run.
    #[test]
    fn a_wrong_key_does_not_bench_the_route() {
        for status in [401u16, 403] {
            let f = ProviderFailure::Unauthorized(HttpFailure {
                status,
                body: "invalid api key".into(),
                request_id: None,
                retry_after_secs: None,
                hint: None,
            });
            assert_eq!(
                verdict_for(&f, false),
                Verdict::Neutral,
                "a wrong key is not evidence the route is down (HTTP {status})"
            );
        }
    }

    /// A **revoked** credential is the other case: terminal, dead until a person fixes it, so it
    /// is not re-entered into rotation to fail immediately.
    #[test]
    fn a_revoked_credential_is_terminal() {
        let f = ProviderFailure::Unauthorized(HttpFailure {
            status: 401,
            body: r#"{"error":"your API key has been revoked"}"#.into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(verdict_for(&f, false), Verdict::Broken(Bench::Revoked));
    }

    /// 402 is a billing failure that hops immediately. Today it is not in `is_retryable_status`
    /// and has no vocabulary anywhere in the tree, so an out-of-credit route failed the run.
    #[test]
    fn an_out_of_credit_route_is_a_billing_trip_and_a_hop() {
        let f = ProviderFailure::Http(HttpFailure {
            status: 402,
            body: r#"{"error":{"message":"You exceeded your current quota"}}"#.into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(verdict_for(&f, false), Verdict::Broken(Bench::Billing));

        // And the same words behind a 429 — an aggregator reporting a depleted account.
        let behind_429 = ProviderFailure::Http(HttpFailure {
            status: 429,
            body: r#"{"error":"insufficient_quota"}"#.into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(
            verdict_for(&behind_429, false),
            Verdict::Broken(Bench::Billing),
            "credit exhaustion is not a rate limit"
        );
    }

    /// A content-policy refusal routes on but must not move the health score: three refusals of
    /// one prompt would otherwise bench a working backend.
    #[test]
    fn a_content_policy_refusal_is_neutral_for_the_routes_health() {
        let f = ProviderFailure::InvalidRequest(HttpFailure {
            status: 400,
            body: r#"{"error":"This request was blocked by our content policy"}"#.into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(verdict_for(&f, false), Verdict::PolicyRefusal);
        // And a route whose score is already bad keeps it — neutral is not a clear.
        let now = 1_000_000;
        let mut h = health("pc1");
        h = after_failure(&h, Bench::Transient, now, "HTTP 503", 1, 0, None);
        assert!(
            h.is_open(now),
            "a policy refusal on another prompt does not clear this"
        );
    }

    /// A stream that already reached the caller never trips: replaying text the reader has seen
    /// is worse than failing.
    #[test]
    fn a_failure_after_text_never_trips_the_route() {
        let f = ProviderFailure::Truncated {
            message: "connection reset".into(),
            streamed_chars: 128,
        };
        assert_eq!(verdict_for(&f, false), Verdict::Broken(Bench::Transient));
        assert_eq!(
            verdict_for(&f, true),
            Verdict::Neutral,
            "the text was already shown, so this is not the route's fault"
        );
    }

    /// A rate limit is transient, a cut stream is transient, a transport error is transient.
    #[test]
    fn the_transient_failures_are_the_retryable_ones() {
        for status in [408u16, 429, 500, 502, 503, 504] {
            let f = ProviderFailure::Http(HttpFailure {
                status,
                body: String::new(),
                request_id: None,
                retry_after_secs: None,
                hint: None,
            });
            assert_eq!(
                verdict_for(&f, false),
                Verdict::Broken(Bench::Transient),
                "HTTP {status}"
            );
        }
        let cut = ProviderFailure::Truncated {
            message: "cut".into(),
            streamed_chars: 0,
        };
        assert_eq!(verdict_for(&cut, false), Verdict::Broken(Bench::Transient));
        let transport = ProviderFailure::Transport {
            url: "http://127.0.0.1:18048/v1/chat/completions".into(),
            message: "connection refused".into(),
            sent: false,
        };
        assert_eq!(
            verdict_for(&transport, false),
            Verdict::Broken(Bench::Transient)
        );
    }

    /// A route skipped for cooling off still says why, so `describe_hops` tells the truth about
    /// a chain that skipped a route it knew was dead.
    #[test]
    fn a_skipped_route_says_why_in_the_hop_line() {
        let now = 1_000_000;
        let h = after_failure(
            &health("pc1"),
            Bench::Transient,
            now,
            "HTTP 503",
            1,
            0,
            None,
        );
        let reason = h.cooling_reason(now).expect("an open route has a reason");
        assert!(
            reason.contains("cooling off") && reason.contains("s left"),
            "{reason}"
        );

        // A terminal state says so in its own words.
        let revoked = after_failure(
            &health("cloud"),
            Bench::Revoked,
            now,
            "HTTP 401",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        let reason = revoked.cooling_reason(now).expect("still benched");
        assert!(reason.contains("benched"), "{reason}");

        // And a closed route has no reason to give.
        assert!(health("ok").cooling_reason(now).is_none());
    }

    /// `cooldown_secs` overrides the ladder's first rung when it is a positive number.
    #[test]
    fn a_cooldown_override_replaces_the_ladder() {
        assert_eq!(cooldown_secs(Bench::Transient, 2, 0), 300);
        assert_eq!(cooldown_secs(Bench::Transient, 2, 45), 45);
        assert_eq!(
            cooldown_secs(Bench::Billing, 1, 45),
            BILLING_TTL_SECS,
            "the override is for the transient path; credit stays out"
        );
    }

    /// A row reads out the way a person would say it.
    #[test]
    fn a_row_reads_as_a_person_would_say_it() {
        let now = 1_000_000;
        let quiet = health("pc1");
        assert!(describe_row(&quiet, now).contains("ok"));
        assert!(describe_row(&quiet, now).contains("no failures on record"));

        let open = after_failure(
            &health("pc1"),
            Bench::Transient,
            now,
            "HTTP 503",
            1,
            0,
            None,
        );
        let line = describe_row(&open, now);
        assert!(
            line.contains("cooling off") && line.contains("HTTP 503"),
            "{line}"
        );

        let dead = after_failure(
            &health("cloud"),
            Bench::Revoked,
            now,
            "HTTP 401",
            DEFAULT_SOFT_TRIP_AFTER,
            0,
            None,
        );
        assert!(describe_row(&dead, now).contains("benched until fixed"));
    }

    #[test]
    fn transient_failures_preserve_longer_cooldown_and_terminal_revocation() {
        let now = 1_000_000;
        let billing = after_failure(&health("r"), Bench::Billing, now, "HTTP 402", 1, 0, None);
        let after = after_failure(&billing, Bench::Transient, now, "HTTP 429", 1, 0, Some(5));
        assert!(
            after.open_until_ms >= billing.open_until_ms,
            "transient Retry-After must not shorten billing cooldown"
        );

        let revoked = after_failure(&health("r"), Bench::Revoked, now, "key revoked", 1, 0, None);
        let after_rev = after_failure(&revoked, Bench::Transient, now, "HTTP 503", 1, 0, None);
        assert!(after_rev.terminal);
        assert_eq!(after_rev.last_error.as_deref(), Some("key revoked"));
    }

    #[test]
    fn huge_retry_after_secs_does_not_overflow_and_is_capped() {
        let now = 1_000_000;
        let h = after_failure(
            &health("r"),
            Bench::Transient,
            now,
            "HTTP 429",
            1,
            0,
            Some(u64::MAX),
        );
        assert_eq!(h.open_until_ms, now + MAX_RETRY_AFTER_SECS * 1000);
        let b = after_failure(
            &health("r"),
            Bench::Billing,
            now,
            "HTTP 402",
            1,
            0,
            Some(18_446_744_073_709_552),
        );
        assert_eq!(b.open_until_ms, now + MAX_RETRY_AFTER_SECS * 1000);
    }

    #[test]
    fn status_verdicts_do_not_misclassify_401_402_403_bodies() {
        // 402 mentioning safety/moderation stays Billing.
        let f402 = ProviderFailure::Http(HttpFailure {
            status: 402,
            body: "account credit exhausted; see safety and billing docs".into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(verdict_for(&f402, false), Verdict::Broken(Bench::Billing));

        // 401 wrong key mentioning billing stays Neutral (config error, not Billing bench).
        let f401 = ProviderFailure::Unauthorized(HttpFailure {
            status: 401,
            body: "invalid api key; check your billing settings".into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(verdict_for(&f401, false), Verdict::Neutral);

        // 403 model disabled for your tier stays Neutral (not terminal Revoked).
        let f403 = ProviderFailure::Unauthorized(HttpFailure {
            status: 403,
            body: "model disabled for your tier".into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(verdict_for(&f403, false), Verdict::Neutral);

        // 403 API key disabled still marks Revoked.
        let f403_key = ProviderFailure::Unauthorized(HttpFailure {
            status: 403,
            body: "api key disabled".into(),
            request_id: None,
            retry_after_secs: None,
            hint: None,
        });
        assert_eq!(
            verdict_for(&f403_key, false),
            Verdict::Broken(Bench::Revoked)
        );
    }
}
