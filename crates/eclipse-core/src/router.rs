//! Model routes: a [`ChatProvider`] that tries a chain of providers in order.
//!
//! It is a provider rather than a feature of the loop so the loop stays untouched: the runtime
//! still holds one `&dyn ChatProvider` per run and asks it for a reply. It lives in its own
//! module because it knows nothing about HTTP; `provider.rs` is about one server, this is about
//! the policy for moving between servers, and each is easier to read without the other.
//!
//! The policy, in one place:
//!
//! - One attempt per route, in chain order. A route that failed is never tried again in the same
//!   run, and a route that answered is kept for the turns after it.
//! - A hop happens only when the failure says the server was the problem and the request was
//!   fine: [`ProviderFailure::is_retryable`] (no answer, 408/429/5xx, a cut stream). A wrong
//!   key, a refused option or a 400 fails the run and names the route, because moving on would
//!   hide a config error behind a slower success.
//! - Each route keeps its own retry budget (`max_retries`, with backoff) before the router moves
//!   on. `max_retries = 0` on a route makes it hop at once.
//! - Streaming: once any text of a turn has reached the caller, a transient failure does not hop.
//!   Replaying the turn on another route would print its beginning twice, so the run fails and
//!   says why. This is the same rule M10 applies to one route's cut stream, applied one level up.
//! - Every hop is recorded with its reason and can be read back with [`Router::hops`].

use crate::error::{Error, ProviderFailure, Result};
use crate::hooks::RequestPatch;
use crate::message::Message;
use crate::provider::ChatProvider;
use crate::stream::DeltaFn;
use crate::tools::ToolSpec;
use crate::usage::TurnUsage;
use async_trait::async_trait;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// One move from a route that failed to the next one, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    pub from: String,
    pub to: String,
    /// A few words: `timeout`, `unreachable`, `HTTP 503`, `stream cut`.
    pub reason: String,
}

impl fmt::Display for Hop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} \u{2192} {}: {}", self.from, self.to, self.reason)
    }
}

/// Render hops as one readout line: `route: local → big (timeout)`, or
/// `route: local → big → cloud (timeout; HTTP 503)` when it hopped twice. Empty when nothing
/// hopped, because silence is the normal case.
pub fn describe_hops(hops: &[Hop]) -> Option<String> {
    let first = hops.first()?;
    let mut chain = first.from.clone();
    for h in hops {
        chain.push_str(" \u{2192} ");
        chain.push_str(&h.to);
    }
    let reasons: Vec<&str> = hops.iter().map(|h| h.reason.as_str()).collect();
    Some(format!("route: {chain} ({})", reasons.join("; ")))
}

/// Why a [`ProviderFailure::Routed`] ended the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteStop {
    /// The failure was not transient (or there was no route left but this one): the run fails
    /// here and names the route.
    Failed,
    /// Every route in the chain failed transiently.
    Exhausted,
    /// The failure was transient but text had already reached the caller, so the turn was not
    /// replayed on the next route.
    AfterText,
}

/// What a readout needs to say about one route: its id, what to call it, and what it serves.
///
/// `name` is the identity a request or a pin uses; `label` is the word a person reads, which is
/// the same string unless `[provider] name` gave the first route another one (`#735`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteInfo {
    pub name: String,
    pub label: String,
    pub model: String,
    pub endpoint: String,
}

impl RouteInfo {
    /// `mmnuc`, or `mmnuc (default)` when the config gave the route a name.
    ///
    /// The label is what a person reads and the id is what a command takes, so a readout that
    /// showed only one of them would send the reader looking for the other (`#735`).
    pub fn label_line(&self) -> String {
        if self.label == self.name {
            self.label.clone()
        } else {
            format!("{} ({})", self.label, self.name)
        }
    }
}

/// One endpoint a person wrote down, and every lane that answers on it.
///
/// A `fallback` hop and a `delegate` lane are routes *on* a server, not servers of their own: two
/// routes with the same `base_url` are one provider, and a step that lists them as two asks which
/// of two identical answers to use (`#718`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    /// The route that names the endpoint, by **id**: `default` when the chain has one on that
    /// address, otherwise the first route declared on it. What a choice sends (`#735`).
    pub name: String,
    /// What that route is called on screen, which is what the row says.
    pub label: String,
    /// The address itself, as the configuration spells it.
    pub endpoint: String,
    /// Every lane on that address, in configured order, by label — this list is read, never sent.
    pub lanes: Vec<String>,
}

impl ProviderInfo {
    /// `mmnuc · aux, pc1` — the label, then the other lanes on the same box. Just the label when
    /// the endpoint carries one route, because there is nothing to add.
    pub fn lanes_line(&self) -> String {
        if self.lanes.len() < 2 {
            return self.label.clone();
        }
        let mut others = self.lanes.clone();
        if let Some(at) = others.iter().position(|lane| *lane == self.label) {
            others.remove(at);
        }
        format!("{} · {}", self.label, others.join(", "))
    }
}

/// Group `routes` by endpoint, first appearance first, so the list is stable under a `fallback`
/// that reorders the chain. The row is named after the route a person would call the server:
/// `[provider]` when it sits on the address, else the first route declared there — and it says
/// that route's *label*, while the id it sends stays on `name` (`#735`).
pub fn providers(routes: &[RouteInfo]) -> Vec<ProviderInfo> {
    fn key(e: &str) -> &str {
        e.trim_end_matches('/')
    }
    // Endpoint, then every lane on it as (id, label): the naming rule looks at ids, the row and
    // its detail line are built from labels.
    let mut groups: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for r in routes {
        match groups
            .iter_mut()
            .find(|(endpoint, _)| key(endpoint) == key(&r.endpoint))
        {
            Some((_, lanes)) => lanes.push((r.name.clone(), r.label.clone())),
            None => groups.push((r.endpoint.clone(), vec![(r.name.clone(), r.label.clone())])),
        }
    }
    groups
        .into_iter()
        .map(|(endpoint, lanes)| {
            let naming = lanes
                .iter()
                .find(|(id, _)| id == crate::config::DEFAULT_ROUTE)
                .or_else(|| lanes.first())
                .cloned()
                .unwrap_or_default();
            ProviderInfo {
                name: naming.0,
                label: naming.1,
                endpoint,
                lanes: lanes.into_iter().map(|(_, label)| label).collect(),
            }
        })
        .collect()
}

/// The jobs the agent does on its own behalf that can be sent to a route of their own.
///
/// Only roles with a consumer are listed. `approver` answers a smart-approval verdict
/// (`[provider] approver`), `title` rewrites a session's name (`[provider] title`), `judgement`
/// is the compaction verdict, a `/goal` turn's and a `/loop --until` check (`[provider] judge`),
/// and `delegate` is the child agent a `delegate` call starts (`[provider] delegate`).
///
/// `#799`: three keys, one per kind of question, because a verdict and a title are both small
/// calls and the route that answers one well is rarely the one that answers the other. Each falls
/// back to `[provider] aux` when its own key is unset — the order the config resolves — and the
/// table takes `aux` as well so a hand-built agent, which has only that one route, still draws
/// every row.
pub const ROLES: &[&str] = &["approver", "title", "judgement", "delegate"];

/// Which route one role uses, and whether the config said so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRoute {
    pub role: &'static str,
    pub route: String,
    /// `false` when the role's own key is unset, or when a pin has overruled it, and the role
    /// uses the route the run is on.
    pub set: bool,
    /// `true` when `--route` / `ECLIPSE_ROUTE` sent this role to the pinned route whatever the
    /// config says: a pin is a statement about where the text may go, so it wins.
    pub pinned: bool,
}

impl RoleRoute {
    /// The `[provider]` key that sets this role's route.
    pub fn key(&self) -> &'static str {
        match self.role {
            "delegate" => "delegate",
            _ => "aux",
        }
    }
}

impl fmt::Display for RoleRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} \u{2192} {}", self.role, self.route)?;
        if self.pinned {
            write!(f, " (pinned)")?;
        } else if !self.set {
            write!(f, " (no {} route set)", self.key())?;
        }
        Ok(())
    }
}

/// Which route each role uses. The one answer to the question: `eclipse config show`, `/status`
/// and the startup panel all print this, so they cannot disagree. `aux` is `[provider] aux` and
/// `delegate` is `[provider] delegate`; `selected` is the first route of the chain, which is
/// where a role with no route of its own goes.
///
/// `pinned` collapses every role onto `selected`: `--route` / `ECLIPSE_ROUTE` says where this
/// run's text may go, and a role route that ignored it would quietly send a summary or a child
/// somewhere the caller ruled out.
pub fn role_table(
    aux: Option<&str>,
    delegate: Option<&str>,
    approver: Option<&str>,
    title: Option<&str>,
    judge: Option<&str>,
    selected: &str,
    pinned: bool,
) -> Vec<RoleRoute> {
    ROLES
        .iter()
        .map(|role| {
            let own = match *role {
                "delegate" => delegate,
                // `#799`: the key of its own, else the housekeeping route, else the run's.
                "approver" => approver.or(aux),
                "title" => title.or(aux),
                _ => judge.or(aux),
            };
            RoleRoute {
                role,
                route: if pinned {
                    selected.to_string()
                } else {
                    own.unwrap_or(selected).to_string()
                },
                set: !pinned && own.is_some(),
                pinned,
            }
        })
        .collect()
}

/// One link of the chain: a name and the provider that talks to it.
pub struct RouterEntry {
    pub name: String,
    pub provider: Arc<dyn ChatProvider>,
}

/// Where a router reads and writes route health across runs (`#2608`).
///
/// A trait rather than a `SessionStore` because the router's tests have no store, and because the
/// one thing the router needs is narrower than the store: read one route's row, write it back.
/// The `SessionStore` implementation lives beside the table it reads (`session.rs`), so no new
/// plumbing reaches the run loop — it already holds a store.
pub trait HealthLog: Send + Sync {
    /// One route's row. A route with no row is usable, which every caller reads as a closed one.
    fn read(&self, route: &str) -> Option<crate::route_health::Health>;
    /// Write the row after an attempt.
    fn write(&self, health: &crate::route_health::Health);

    /// `#2637`: read-modify-write one route's row under a single lock.
    ///
    /// Reading, waiting on a network call and writing back let two concurrent runs (the gateway
    /// agent and a `delegate`/cron probe) lose an update: both saw trips = 1, both wrote trips = 2,
    /// or a late failure overwrote a success that had just cleared the row. `attempts` is the
    /// whole ladder state, so applying the transition here makes it atomic.
    fn fail(
        &self,
        route: &str,
        bench: crate::route_health::Bench,
        now_ms: u64,
        reason: &str,
        policy: HealthPolicy,
        retry_after_secs: Option<u64>,
    ) {
        // `#2637`: the default is the non-atomic pair, for a log that cannot lock (`MemoryHealth`
        // in the tests) — the `SessionStore` overrides this with a transaction.
        let before = self
            .read(route)
            .unwrap_or_else(|| crate::route_health::Health {
                route: route.to_string(),
                ..crate::route_health::Health::default()
            });
        let next = crate::route_health::after_failure(
            &before,
            bench,
            now_ms,
            reason,
            policy.soft_trip_after,
            policy.cooldown_secs,
            retry_after_secs,
        );
        self.write(&next);
    }
}

impl HealthLog for crate::session::SessionStore {
    fn read(&self, route: &str) -> Option<crate::route_health::Health> {
        // A store that cannot answer is a store with nothing to say about health: the breaker
        // degrades to the in-memory behaviour it had before, never to a failure of the turn.
        self.route_health(route).ok()
    }

    fn write(&self, health: &crate::route_health::Health) {
        let _ = self.set_route_health(health);
    }

    /// `#2637`: the read-modify-write runs under the store's own lock, so two runs cannot both
    /// advance a ladder rung or overwrite a success with a stale failure.
    fn fail(
        &self,
        route: &str,
        bench: crate::route_health::Bench,
        now_ms: u64,
        reason: &str,
        policy: HealthPolicy,
        retry_after_secs: Option<u64>,
    ) {
        let _ = self.update_route_health(route, |before| {
            crate::route_health::after_failure(
                before,
                bench,
                now_ms,
                reason,
                policy.soft_trip_after,
                policy.cooldown_secs,
                retry_after_secs,
            )
        });
    }
}

/// How a router decides whether to trust a route's health (`#2608`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthPolicy {
    /// Consecutive transient failures that trip a route. A negative value never trips one.
    pub soft_trip_after: i32,
    /// Replaces the ladder's window when positive; `0` keeps the ladder.
    pub cooldown_secs: u64,
}

impl Default for HealthPolicy {
    fn default() -> Self {
        Self {
            soft_trip_after: crate::route_health::DEFAULT_SOFT_TRIP_AFTER,
            cooldown_secs: 0,
        }
    }
}

struct State {
    /// The route the next turn starts on. Only ever moves forward.
    next: usize,
    hops: Vec<Hop>,
    usage: Option<TurnUsage>,
}

/// A chain of providers behind the [`ChatProvider`] interface. Build one per run: its state is
/// the run's record of which routes have already failed.
pub struct Router {
    entries: Vec<RouterEntry>,
    state: Mutex<State>,
    /// Where route health is read and written so a bench outlives the run (`#2608`). `None` is
    /// the in-memory behaviour: a route that failed is forgotten when the run ends.
    health: Option<Arc<dyn HealthLog>>,
    policy: HealthPolicy,
}

/// The three ways the loop asks for a reply; the router forwards each unchanged.
enum Call<'a> {
    Chat,
    Stream(DeltaFn<'a>),
    Patched(DeltaFn<'a>, &'a RequestPatch),
}

impl Router {
    /// A router over `entries`, tried in order. An empty chain is refused: there would be
    /// nothing to answer, and the caller has a config error to report.
    pub fn new(entries: Vec<RouterEntry>) -> Result<Self> {
        if entries.is_empty() {
            return Err(Error::Config(
                "a router needs at least one route to try".into(),
            ));
        }
        Ok(Self {
            entries,
            state: Mutex::new(State {
                next: 0,
                hops: Vec::new(),
                usage: None,
            }),
            health: None,
            policy: HealthPolicy::default(),
        })
    }

    /// Read and write route health through `log`, so a route that failed is still benched on the
    /// **next** run (`#2608`). Without it the router keeps the in-memory behaviour it had.
    pub fn with_health(mut self, log: Arc<dyn HealthLog>) -> Self {
        self.health = Some(log);
        self
    }

    /// The knobs for the breaker's own policy (`#2608`).
    pub fn with_health_policy(mut self, policy: HealthPolicy) -> Self {
        self.policy = policy;
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The hops made so far in this run, oldest first.
    pub fn hops(&self) -> Vec<Hop> {
        self.state().hops.clone()
    }

    /// `#3000`: the route names this router can start a turn on, in chain order.
    ///
    /// What a policy hook is offered, and what [`select`](Self::select) accepts: a name outside
    /// this list is one this run has no entry for, so a hook naming it would be asking for a
    /// turn that could not be sent.
    pub fn route_names(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.name.clone()).collect()
    }

    /// `#3000`: start the next attempt on `name` — a *policy* hop, not a fallback.
    ///
    /// Deliberately not `dispatch`'s hop path: nothing failed, so no `Hop` is pushed into the
    /// trail, the breaker is not asked, and no rung is consumed or written. A route a hook chose
    /// is not a route that broke. Returns whether the name is an entry this chain has.
    pub fn select(&self, name: &str) -> bool {
        let Some(index) = self.entries.iter().position(|e| e.name == name) else {
            return false;
        };
        self.state().next = index;
        true
    }

    /// `#3000`: where the next attempt would start, as an index, so a one-turn selection can be
    /// put back.
    pub fn next_index(&self) -> usize {
        self.state().next
    }

    /// `#3000`: put [`next_index`](Self::next_index) back where it was. A policy hop governs the
    /// turn it was decided for and does not move the run.
    pub fn restore(&self, index: usize) {
        if index < self.entries.len() {
            self.state().next = index;
        }
    }

    /// The route the next turn will start on: the one that answered last.
    pub fn current(&self) -> &str {
        let idx = self.state().next;
        self.entries.get(idx).map(|e| e.name.as_str()).unwrap_or("")
    }

    /// One attempt down the chain, and what it cost.
    ///
    /// The measured call (`Patched`) brings its usage back with the reply (`#558`); the two
    /// unmeasured ones are read off the answering provider's slot, which is where they always
    /// came from and where nothing else reads them.
    async fn dispatch(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        call: Call<'_>,
    ) -> Result<(Message, Option<TurnUsage>)> {
        let mut idx = self.state().next;
        // `#2608`: a route the breaker has benched is skipped, and the hop says why. But a
        // cooling-off window must never turn a dead route into a hard outage: if **every** route
        // ahead is benched, nothing is skipped and the whole chain is tried in order, so the run
        // still fails with the provider's real reason rather than with a bench it never asked
        // about. So the skip only happens when there is a usable route to skip to.
        //
        // `#2634`: the skip runs at the top of every attempt, not once before the loop. A hop
        // (`idx += 1` at the bottom) landed the loop on a benched mid-chain route with no check at
        // all — a revoked route 1 behind a healthy route 0 terminated the run instead of being
        // skipped to the healthy route 2.
        let skip_benched = |idx: usize| -> usize {
            let Some(log) = &self.health else {
                return idx;
            };
            let now = crate::route_health::now_ms();
            let open_at = |i: usize| {
                self.entries
                    .get(i)
                    .and_then(|e| log.read(&e.name))
                    .and_then(|h| h.cooling_reason(now))
            };
            let usable = (idx..self.entries.len()).any(|i| open_at(i).is_none());
            if !usable {
                return idx;
            }
            let mut at = idx;
            while let Some(reason) = open_at(at) {
                // A route with nowhere to go is always tried: it is the last chance.
                let Some(next) = self.entries.get(at + 1).map(|e| e.name.clone()) else {
                    break;
                };
                {
                    let mut st = self.state();
                    st.hops.push(Hop {
                        from: self.entries[at].name.clone(),
                        to: next,
                        reason,
                    });
                    st.next = at + 1;
                }
                at += 1;
            }
            at
        };
        loop {
            idx = skip_benched(idx);
            let Some(entry) = self.entries.get(idx) else {
                return Err(Error::provider("the route chain ran out of routes"));
            };
            // Counted per turn: a hop is only unsafe once the reader has seen anything —
            // text, reasoning or tool arguments — because re-streaming any of it on the
            // next route would print it twice.
            let shown = AtomicUsize::new(0);
            let result = match &call {
                Call::Chat => entry
                    .provider
                    .chat(messages, tools)
                    .await
                    .map(|reply| (reply, entry.provider.take_usage())),
                Call::Stream(on_delta) => {
                    let counted = |d: crate::stream::Delta| {
                        shown.fetch_add(1, Ordering::Relaxed);
                        on_delta(d);
                    };
                    entry
                        .provider
                        .chat_stream(messages, tools, &counted)
                        .await
                        .map(|reply| (reply, entry.provider.take_usage()))
                }
                Call::Patched(on_delta, patch) => {
                    let counted = |d: crate::stream::Delta| {
                        shown.fetch_add(1, Ordering::Relaxed);
                        on_delta(d);
                    };
                    entry
                        .provider
                        .chat_stream_patched(messages, tools, &counted, patch)
                        .await
                }
            };
            let err = match result {
                Ok((reply, usage)) => {
                    // `#2608`: a route that answered is fully trusted again — a success clears
                    // the row, so a recovered route is not left benched by an old failure.
                    if let Some(log) = &self.health {
                        log.write(&crate::route_health::after_success_named(&entry.name));
                    }
                    let mut st = self.state();
                    st.next = idx;
                    st.usage = usage.clone();
                    return Ok((reply, usage));
                }
                Err(e) => e,
            };
            let Error::Provider(failure) = err else {
                return Err(err);
            };
            let trail = self.state().hops.clone();
            let next_name = self.entries.get(idx + 1).map(|e| e.name.clone());
            let has_next = next_name.is_some();
            // `#2608`: what this failure says about the route's health. `after_text` is the
            // `AfterText` rule applied to health: a stream that already reached the caller never
            // trips, because replaying text the reader has seen is worse than failing.
            let after_text = shown.load(Ordering::Relaxed) > 0;
            let verdict = crate::route_health::verdict_for(&failure, after_text);
            // A billing failure is a *hop*, not a failed run: an out-of-credit route has a healthy
            // one behind it, and `is_retryable` says no to 402 only because repeating the same
            // request would fail the same way. Moving to the next route is the answer here.
            //
            // `#2632`: a content-policy refusal is the same shape. `route_health.rs` states it
            // outright — "A content-policy refusal routes on but does not move the score. If a
            // prompt is refused by policy, the next route may serve it" — and `verdict_for` answers
            // `PolicyRefusal`, which is not retryable, so the run failed on the current route
            // instead of hopping.
            let billing = matches!(
                verdict,
                crate::route_health::Verdict::Broken(crate::route_health::Bench::Billing)
            );
            let policy_refusal = matches!(verdict, crate::route_health::Verdict::PolicyRefusal);
            let hop_anyway = (billing || policy_refusal) && has_next && !after_text;
            let stop = if hop_anyway {
                None
            } else if !failure.is_retryable() {
                Some(RouteStop::Failed)
            } else if !has_next {
                Some(if trail.is_empty() {
                    RouteStop::Failed
                } else {
                    RouteStop::Exhausted
                })
            } else if after_text {
                Some(RouteStop::AfterText)
            } else {
                None
            };
            // Record the health after the decision, so a stream that stopped the turn for
            // `AfterText` is not charged to the route (`verdict_for` already answered Neutral).
            if let Some(log) = &self.health {
                if let crate::route_health::Verdict::Broken(bench) = verdict {
                    // `#2637`: the whole transition runs under the log's own lock, and the clock is
                    // read *now* — the value captured before the request was minutes stale after a
                    // long timeout, which shortened the cooldown it wrote.
                    log.fail(
                        &entry.name,
                        bench,
                        crate::route_health::now_ms(),
                        &failure.short_reason(),
                        self.policy,
                        crate::route_health::retry_after_secs(&failure),
                    );
                }
            }
            // `#2635`: the whole chain failed for a reason that is not a rate limit. The primary
            // is benched briefly (seconds, not minutes) so the next run does not start by paying
            // the same dead route's timeout again — `Bench::Exhausted` was never written anywhere.
            //
            // `#2794`: `stop == Exhausted` is also reached on a 429 from a *fallback* hop, and the
            // doc rule at `route_health.rs:40-41` is that a rate limit is the fallback's problem,
            // not the primary's — so a 429 must not bench the primary at all.
            let rate_limited = failure.status() == Some(429);
            if stop == Some(RouteStop::Exhausted) && !after_text && !rate_limited {
                if let (Some(log), Some(primary)) = (&self.health, self.entries.first()) {
                    log.fail(
                        &primary.name,
                        crate::route_health::Bench::Exhausted,
                        crate::route_health::now_ms(),
                        &failure.short_reason(),
                        self.policy,
                        None,
                    );
                }
            }
            if let Some(stop) = stop {
                return Err(Error::Provider(ProviderFailure::Routed {
                    route: entry.name.clone(),
                    trail,
                    stop,
                    cause: Box::new(failure),
                }));
            }
            let mut st = self.state();
            st.hops.push(Hop {
                from: entry.name.clone(),
                to: next_name.unwrap_or_default(),
                reason: failure.short_reason(),
            });
            idx += 1;
            st.next = idx;
        }
    }
}

#[async_trait]
impl ChatProvider for Router {
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
        self.dispatch(messages, tools, Call::Chat)
            .await
            .map(|(reply, _usage)| reply)
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
    ) -> Result<Message> {
        self.dispatch(messages, tools, Call::Stream(on_delta))
            .await
            .map(|(reply, _usage)| reply)
    }

    async fn chat_stream_patched(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        patch: &RequestPatch,
    ) -> Result<(Message, Option<TurnUsage>)> {
        self.dispatch(messages, tools, Call::Patched(on_delta, patch))
            .await
    }

    fn take_usage(&self) -> Option<TurnUsage> {
        self.state().usage.take()
    }

    /// What the route the next turn starts on declares (`#361`).
    ///
    /// The default says `false`, which would refuse a picture on every chain — the router is the
    /// provider a chained run holds, so this is the only place the answer can come from. The state
    /// lock is taken and released before asking, because a provider's `can_see` is its own.
    fn can_see(&self) -> bool {
        let next = {
            let state = self.state();
            state.next
        };
        self.entries
            .get(next)
            .map(|entry| entry.provider.can_see())
            .unwrap_or(false)
    }

    /// What the next route would ask with, apart from the conversation (`#2334`).
    ///
    /// The router is the provider a chained run holds, so like `can_see` the answer has to come
    /// from the route the turn would start on: a cassette compares the settings of the provider
    /// that would have been asked, and the default `None` here would leave every chained replay
    /// unchecked.
    fn request_settings(&self) -> Option<serde_json::Value> {
        let next = {
            let state = self.state();
            state.next
        };
        self.entries
            .get(next)
            .and_then(|entry| entry.provider.request_settings())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::HttpFailure;
    use std::collections::VecDeque;

    /// A provider that plays back a script, emitting some text first when asked to.
    struct Scripted {
        replies: Mutex<VecDeque<Result<Message>>>,
        text_first: Option<crate::stream::Delta>,
        calls: AtomicUsize,
        patch_seen: Mutex<Option<bool>>,
        usage: Option<TurnUsage>,
    }

    impl Scripted {
        fn new(replies: Vec<Result<Message>>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                text_first: None,
                calls: AtomicUsize::new(0),
                patch_seen: Mutex::new(None),
                usage: None,
            })
        }

        fn streaming_then(text: &'static str, reply: Result<Message>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(vec![reply].into()),
                text_first: Some(crate::stream::Delta::Text(text.into())),
                calls: AtomicUsize::new(0),
                patch_seen: Mutex::new(None),
                usage: None,
            })
        }

        // A provider that emits a non-text delta first (reasoning, tool-call args).
        fn streaming_delta_first(delta: crate::stream::Delta, reply: Result<Message>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(vec![reply].into()),
                text_first: Some(delta),
                calls: AtomicUsize::new(0),
                patch_seen: Mutex::new(None),
                usage: None,
            })
        }

        fn with_usage(replies: Vec<Result<Message>>, usage: TurnUsage) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                text_first: None,
                calls: AtomicUsize::new(0),
                patch_seen: Mutex::new(None),
                usage: Some(usage),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn next(&self) -> Result<Message> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.replies
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .unwrap_or_else(|| Err(Error::provider("script exhausted")))
        }
    }

    #[async_trait]
    impl ChatProvider for Scripted {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            self.next()
        }

        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: DeltaFn<'_>,
        ) -> Result<Message> {
            if let Some(t) = &self.text_first {
                on_delta(t.clone());
            }
            self.next()
        }

        async fn chat_stream_patched(
            &self,
            m: &[Message],
            t: &[ToolSpec],
            on_delta: DeltaFn<'_>,
            patch: &RequestPatch,
        ) -> Result<(Message, Option<TurnUsage>)> {
            *self.patch_seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(!patch.is_empty());
            let reply = self.chat_stream(m, t, on_delta).await?;
            Ok((reply, self.usage.clone()))
        }

        fn take_usage(&self) -> Option<TurnUsage> {
            self.usage.clone()
        }
    }

    fn reply(text: &str) -> Result<Message> {
        Ok(Message::assistant(text))
    }

    fn down() -> Result<Message> {
        Err(Error::Provider(ProviderFailure::Transport {
            url: "http://x/v1".into(),
            message: "the connection could not be established: refused".into(),
            sent: false,
        }))
    }

    fn timeout() -> Result<Message> {
        Err(Error::Provider(ProviderFailure::Transport {
            url: "http://x/v1".into(),
            message: "the request timed out: deadline".into(),
            sent: true,
        }))
    }

    fn http(status: u16) -> HttpFailure {
        HttpFailure {
            status,
            body: "nope".into(),
            ..HttpFailure::default()
        }
    }

    fn status(code: u16) -> Result<Message> {
        Err(Error::Provider(match code {
            401 => ProviderFailure::Unauthorized(http(code)),
            400 => ProviderFailure::InvalidRequest(http(code)),
            _ => ProviderFailure::Http(http(code)),
        }))
    }

    fn router(chain: &[(&str, &Arc<Scripted>)]) -> Router {
        let entries = chain
            .iter()
            .map(|(name, p)| RouterEntry {
                name: (*name).to_string(),
                provider: Arc::clone(*p) as Arc<dyn ChatProvider>,
            })
            .collect();
        Router::new(entries).unwrap()
    }

    fn text(m: &Message) -> &str {
        m.content.as_deref().unwrap_or("")
    }

    fn routed(e: Error) -> (String, Vec<Hop>, RouteStop, ProviderFailure) {
        match e {
            Error::Provider(ProviderFailure::Routed {
                route,
                trail,
                stop,
                cause,
            }) => (route, trail, stop, *cause),
            other => panic!("not a routed failure: {other}"),
        }
    }

    #[tokio::test]
    async fn a_router_with_nothing_to_try_is_refused() {
        assert!(Router::new(Vec::new()).is_err());
    }

    #[tokio::test]
    async fn the_first_route_answers_and_nothing_hops() {
        let a = Scripted::new(vec![reply("from a")]);
        let b = Scripted::new(vec![reply("from b")]);
        let r = router(&[("a", &a), ("b", &b)]);
        let got = r.chat(&[Message::user("hi")], &[]).await.unwrap();
        assert_eq!(text(&got), "from a");
        assert!(r.hops().is_empty());
        assert_eq!(b.calls(), 0);
        assert_eq!(describe_hops(&r.hops()), None);
    }

    #[tokio::test]
    async fn the_chain_is_tried_in_order_and_each_route_at_most_once() {
        let a = Scripted::new(vec![timeout(), reply("a again")]);
        let b = Scripted::new(vec![status(503), reply("b again")]);
        let c = Scripted::new(vec![reply("from c"), reply("c again")]);
        let r = router(&[("a", &a), ("b", &b), ("c", &c)]);
        let got = r.chat(&[Message::user("hi")], &[]).await.unwrap();
        assert_eq!(text(&got), "from c");
        assert_eq!((a.calls(), b.calls(), c.calls()), (1, 1, 1));
        // The next turn starts where the last one ended: a and b are not tried again.
        let again = r.chat(&[Message::user("more")], &[]).await.unwrap();
        assert_eq!(text(&again), "c again");
        assert_eq!((a.calls(), b.calls(), c.calls()), (1, 1, 2));
        assert_eq!(r.current(), "c");
    }

    #[tokio::test]
    async fn a_route_that_failed_is_not_tried_again_when_a_later_one_fails() {
        let a = Scripted::new(vec![down(), reply("never")]);
        let b = Scripted::new(vec![reply("one"), down()]);
        let c = Scripted::new(vec![reply("two")]);
        let r = router(&[("a", &a), ("b", &b), ("c", &c)]);
        assert_eq!(text(&r.chat(&[], &[]).await.unwrap()), "one");
        assert_eq!(text(&r.chat(&[], &[]).await.unwrap()), "two");
        assert_eq!(a.calls(), 1, "a failed in this run and stays failed");
    }

    #[tokio::test]
    async fn every_hop_is_recorded_with_why_it_happened() {
        let a = Scripted::new(vec![timeout()]);
        let b = Scripted::new(vec![status(503)]);
        let c = Scripted::new(vec![reply("ok")]);
        let r = router(&[("local", &a), ("big", &b), ("cloud", &c)]);
        r.chat(&[], &[]).await.unwrap();
        let hops = r.hops();
        assert_eq!(hops.len(), 2);
        assert_eq!(hops[0].to_string(), "local \u{2192} big: timeout");
        assert_eq!(hops[1].to_string(), "big \u{2192} cloud: HTTP 503");
        assert_eq!(
            describe_hops(&hops).as_deref(),
            Some("route: local \u{2192} big \u{2192} cloud (timeout; HTTP 503)")
        );
    }

    #[tokio::test]
    async fn a_refused_connection_hops_and_says_unreachable() {
        let a = Scripted::new(vec![down()]);
        let b = Scripted::new(vec![reply("ok")]);
        let r = router(&[("local", &a), ("big", &b)]);
        r.chat(&[], &[]).await.unwrap();
        assert_eq!(r.hops()[0].reason, "unreachable");
    }

    #[tokio::test]
    async fn a_401_on_the_first_route_does_not_hop_and_names_the_route() {
        let a = Scripted::new(vec![status(401)]);
        let b = Scripted::new(vec![reply("never asked")]);
        let r = router(&[("local", &a), ("big", &b)]);
        let (route, trail, stop, cause) = routed(r.chat(&[], &[]).await.unwrap_err());
        assert_eq!(route, "local");
        assert!(trail.is_empty());
        assert_eq!(stop, RouteStop::Failed);
        assert_eq!(cause.status(), Some(401));
        assert_eq!(b.calls(), 0, "a wrong key is not a transport hiccup");
        assert!(r.hops().is_empty());
    }

    #[tokio::test]
    async fn a_400_fails_the_run_instead_of_hiding_a_config_error() {
        let a = Scripted::new(vec![status(400)]);
        let b = Scripted::new(vec![reply("never asked")]);
        let r = router(&[("local", &a), ("big", &b)]);
        let err = r.chat(&[], &[]).await.unwrap_err();
        assert!(err.to_string().contains("route `local` failed"), "{err}");
        assert_eq!(b.calls(), 0);
    }

    /// `#2582`: a context-overflow refusal is recovered by the loop re-planning the request — not by
    /// the router, which hops only on a failure another route could answer. The same 400 with the
    /// overflow words in its body is still `InvalidRequest`, still not retryable, and still no hop,
    /// so a smaller-window route is never silently swapped for a larger one behind the person's back.
    #[tokio::test]
    async fn a_400_that_says_the_prompt_is_too_long_is_still_not_retryable_and_does_not_hop() {
        let overflow = HttpFailure {
            status: 400,
            body: r#"{"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 8192 tokens."}}"#.into(),
            ..HttpFailure::default()
        };
        let failure = ProviderFailure::InvalidRequest(overflow.clone());
        assert!(!failure.is_retryable());
        assert_eq!(
            failure.kind(),
            crate::error::ProviderFailureKind::InvalidRequest
        );
        assert!(crate::context::is_context_overflow(failure.body().unwrap()));

        let a = Scripted::new(vec![Err(Error::Provider(failure))]);
        let b = Scripted::new(vec![reply("never asked")]);
        let r = router(&[("local", &a), ("big", &b)]);
        let err = r.chat(&[], &[]).await.unwrap_err();
        let (route, trail, stop, cause) = routed(err);
        assert_eq!(route, "local");
        assert!(trail.is_empty(), "no hop was taken");
        assert_eq!(stop, RouteStop::Failed);
        assert_eq!(cause.status(), Some(400));
        assert_eq!(b.calls(), 0, "the next route is never asked");
        assert!(r.hops().is_empty());
    }

    #[tokio::test]
    async fn a_failure_after_a_hop_names_the_route_it_failed_on_and_the_earlier_hop() {
        let a = Scripted::new(vec![timeout()]);
        let b = Scripted::new(vec![status(401)]);
        let r = router(&[("local", &a), ("big", &b)]);
        let err = r.chat(&[], &[]).await.unwrap_err();
        let text = err.to_string();
        assert!(text.contains("route `big` failed"), "{text}");
        assert!(text.contains("local: timeout"), "{text}");
    }

    #[tokio::test]
    async fn an_exhausted_chain_lists_every_route_and_why_each_failed() {
        let a = Scripted::new(vec![timeout()]);
        let b = Scripted::new(vec![status(503)]);
        let r = router(&[("local", &a), ("big", &b)]);
        let err = r.chat(&[], &[]).await.unwrap_err();
        let shown = err.to_string();
        assert!(shown.contains("every route failed"), "{shown}");
        assert!(shown.contains("local: timeout"), "{shown}");
        assert!(shown.contains("big: HTTP 503"), "{shown}");
        let (route, trail, stop, _) = routed(err);
        assert_eq!(
            (route.as_str(), trail.len(), stop),
            ("big", 1, RouteStop::Exhausted)
        );
    }

    #[tokio::test]
    async fn a_single_route_that_fails_is_a_plain_failure_naming_it() {
        let a = Scripted::new(vec![timeout()]);
        let r = router(&[("local", &a)]);
        let (route, _, stop, cause) = routed(r.chat(&[], &[]).await.unwrap_err());
        assert_eq!((route.as_str(), stop), ("local", RouteStop::Failed));
        assert!(cause.is_retryable());
    }

    #[tokio::test]
    async fn a_stream_cut_before_any_text_hops_to_the_next_route() {
        let a = Scripted::new(vec![Err(Error::Provider(ProviderFailure::Truncated {
            message: "eof".into(),
            streamed_chars: 0,
        }))]);
        let b = Scripted::new(vec![reply("whole")]);
        let r = router(&[("a", &a), ("b", &b)]);
        let seen = Mutex::new(String::new());
        let got = r
            .chat_stream(&[], &[], &|d| {
                if let crate::stream::Delta::Text(t) = d {
                    seen.lock().unwrap().push_str(&t);
                }
            })
            .await
            .unwrap();
        assert_eq!(text(&got), "whole");
        assert_eq!(r.hops()[0].reason, "stream cut");
    }

    #[tokio::test]
    async fn a_stream_cut_after_text_is_not_replayed_on_the_next_route() {
        let a = Scripted::streaming_then(
            "half an ans",
            Err(Error::Provider(ProviderFailure::Truncated {
                message: "eof".into(),
                streamed_chars: 11,
            })),
        );
        let b = Scripted::new(vec![reply("the whole answer")]);
        let r = router(&[("a", &a), ("b", &b)]);
        let seen = Mutex::new(String::new());
        let err = r
            .chat_stream(&[], &[], &|d| {
                if let crate::stream::Delta::Text(t) = d {
                    seen.lock().unwrap().push_str(&t);
                }
            })
            .await
            .unwrap_err();
        assert_eq!(b.calls(), 0, "the reader already has the start of a reply");
        assert_eq!(&*seen.lock().unwrap(), "half an ans");
        let shown = err.to_string();
        assert!(shown.contains("already shown"), "{shown}");
        assert!(shown.contains("route `a`"), "{shown}");
        assert!(r.hops().is_empty());
        assert_eq!(routed(err).2, RouteStop::AfterText);
    }

    #[tokio::test]
    async fn a_stream_cut_after_reasoning_is_not_replayed_on_the_next_route() {
        let a = Scripted::streaming_delta_first(
            crate::stream::Delta::Reasoning("thinking hard".into()),
            Err(Error::Provider(ProviderFailure::Truncated {
                message: "eof".into(),
                streamed_chars: 13,
            })),
        );
        let b = Scripted::new(vec![reply("the whole answer")]);
        let r = router(&[("a", &a), ("b", &b)]);
        let err = r.chat_stream(&[], &[], &|_| {}).await.unwrap_err();
        assert_eq!(b.calls(), 0, "reasoning already streamed is not replayed");
        assert_eq!(routed(err).2, RouteStop::AfterText);
    }

    #[tokio::test]
    async fn a_stream_cut_after_tool_args_is_not_replayed_on_the_next_route() {
        let a = Scripted::streaming_delta_first(
            crate::stream::Delta::ToolCallArgs {
                index: 0,
                json: "{\"a\":".into(),
            },
            Err(Error::Provider(ProviderFailure::Truncated {
                message: "eof".into(),
                streamed_chars: 8,
            })),
        );
        let b = Scripted::new(vec![reply("the whole answer")]);
        let r = router(&[("a", &a), ("b", &b)]);
        let err = r.chat_stream(&[], &[], &|_| {}).await.unwrap_err();
        assert_eq!(
            b.calls(),
            0,
            "tool arguments already streamed are not replayed"
        );
        assert_eq!(routed(err).2, RouteStop::AfterText);
    }

    #[tokio::test]
    async fn the_last_route_cut_after_text_is_a_plain_failure_not_a_claim_of_replay() {
        let a = Scripted::new(vec![timeout()]);
        let b = Scripted::streaming_then(
            "partial",
            Err(Error::Provider(ProviderFailure::Truncated {
                message: "eof".into(),
                streamed_chars: 7,
            })),
        );
        let r = router(&[("a", &a), ("b", &b)]);
        let err = r.chat_stream(&[], &[], &|_| {}).await.unwrap_err();
        assert_eq!(routed(err).2, RouteStop::Exhausted);
    }

    #[tokio::test]
    async fn streaming_text_reaches_the_caller_once_when_the_answer_comes_from_a_later_route() {
        let a = Scripted::new(vec![down()]);
        let b = Scripted::streaming_then("hello", reply("hello"));
        let r = router(&[("a", &a), ("b", &b)]);
        let seen = Mutex::new(String::new());
        r.chat_stream(&[], &[], &|d| {
            if let crate::stream::Delta::Text(t) = d {
                seen.lock().unwrap().push_str(&t);
            }
        })
        .await
        .unwrap();
        assert_eq!(&*seen.lock().unwrap(), "hello");
    }

    #[tokio::test]
    async fn the_patch_reaches_the_route_that_answers() {
        let a = Scripted::new(vec![down()]);
        let b = Scripted::new(vec![reply("ok")]);
        let r = router(&[("a", &a), ("b", &b)]);
        let patch = RequestPatch {
            tool_choice: Some(crate::hooks::ToolChoice::None),
            ..RequestPatch::default()
        };
        r.chat_stream_patched(&[], &[], &|_| {}, &patch)
            .await
            .unwrap();
        assert_eq!(*b.patch_seen.lock().unwrap(), Some(true));
    }

    #[tokio::test]
    async fn usage_is_the_answering_routes_not_the_failed_ones() {
        let usage = TurnUsage {
            prompt_tokens: Some(7),
            completion_tokens: Some(3),
            ..TurnUsage::default()
        };
        let a = Scripted::new(vec![down()]);
        let b = Scripted::with_usage(vec![reply("ok")], usage.clone());
        let r = router(&[("a", &a), ("b", &b)]);
        r.chat(&[], &[]).await.unwrap();
        assert_eq!(r.take_usage(), Some(usage));
        assert_eq!(r.take_usage(), None, "taken, not borrowed");
    }

    #[test]
    fn a_routed_failure_answers_a_callers_questions_as_its_cause_does() {
        let f = ProviderFailure::Routed {
            route: "local".into(),
            trail: Vec::new(),
            stop: RouteStop::Failed,
            cause: Box::new(ProviderFailure::Unauthorized(http(401))),
        };
        assert_eq!(f.status(), Some(401));
        assert!(!f.is_retryable());
        assert_eq!(f.short_reason(), "HTTP 401");
        assert_eq!(f.body(), Some("nope"));
    }

    /// An in-memory [`HealthLog`] standing in for `sessions.db`, so a test can prove the breaker
    /// carries a route's state from one run to the next.
    #[derive(Default)]
    struct MemoryHealth {
        rows: Mutex<std::collections::HashMap<String, crate::route_health::Health>>,
    }

    impl MemoryHealth {
        fn get(&self, route: &str) -> Option<crate::route_health::Health> {
            self.rows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(route)
                .cloned()
        }

        /// Put a route in a benched state, as a previous run would have left it.
        fn bench(&self, route: &str, bench: crate::route_health::Bench, why: &str) {
            let now = crate::route_health::now_ms();
            let next = crate::route_health::after_failure(
                &crate::route_health::Health {
                    route: route.to_string(),
                    ..crate::route_health::Health::default()
                },
                bench,
                now,
                why,
                1,
                0,
                None,
            );
            self.rows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(route.to_string(), next);
        }
    }

    impl HealthLog for MemoryHealth {
        fn read(&self, route: &str) -> Option<crate::route_health::Health> {
            self.get(route)
        }
        fn write(&self, health: &crate::route_health::Health) {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if health.fails == 0
                && health.trips == 0
                && health.open_until_ms == 0
                && !health.terminal
                && health.last_error.is_none()
                && health.last_at_ms == 0
            {
                rows.remove(&health.route);
            } else {
                rows.insert(health.route.clone(), health.clone());
            }
        }
    }

    fn router_with(chain: &[(&str, &Arc<Scripted>)], log: Arc<MemoryHealth>) -> Router {
        router(chain).with_health(log)
    }

    /// `#2608`: a route that failed transiently is skipped on the **next** run, and the hop says
    /// why (`cooling off`), not the same 14-second timeout again. This is the whole point of the
    /// issue: `router.rs` kept `next` in memory per run, so every run started at index 0.
    ///
    /// The default threshold is three in a row, so this is three runs that each hop to `b`, and a
    /// fourth that does not ask `a` at all.
    #[tokio::test]
    async fn a_route_that_failed_is_skipped_on_the_next_run() {
        let log = Arc::new(MemoryHealth::default());
        let a = Scripted::new(vec![status(503), status(503), status(503), reply("never")]);
        let b = Scripted::new(vec![reply("b1"), reply("b2"), reply("b3"), reply("b4")]);
        for n in 1..=3 {
            let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
            assert_eq!(text(&r.chat(&[], &[]).await.unwrap()), format!("b{n}"));
            assert_eq!(
                a.calls(),
                n,
                "run {n} still tried a: the threshold is three"
            );
        }
        // The fourth run: a is benched, so it is not asked at all.
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        assert_eq!(text(&r.chat(&[], &[]).await.unwrap()), "b4");
        assert_eq!(a.calls(), 3, "a is benched — this run never asked it");
        let said = describe_hops(&r.hops()).expect("the skip is a hop with a reason");
        assert!(
            said.contains("cooling off"),
            "the hop says why the route was skipped: {said}"
        );
        assert!(said.contains('a'), "and names the route: {said}");
    }

    /// `#2794`: `stop == RouteStop::Exhausted` is reached on a 429 from a *fallback* hop too, and
    /// the rule at `route_health.rs:40-41` is that a rate limit is the fallback's problem — not the
    /// primary's. The router still applied `Bench::Exhausted` to the primary, which then shrank its
    /// far longer cooldown. A 429 from the chain must leave the primary's row alone.
    #[tokio::test]
    async fn a_rate_limited_chain_exhaustion_does_not_bench_the_primary() {
        let log = Arc::new(MemoryHealth::default());
        // The primary is out of credit: a 3600 s window.
        log.bench("a", crate::route_health::Bench::Billing, "HTTP 402");
        let before_row = log.read("a").expect("a has a row");
        let before = before_row.open_until_ms;
        // Both hops answer 429 — the chain exhausts on a rate limit.
        let a = Scripted::new(vec![status(429)]);
        let b = Scripted::new(vec![status(429)]);
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        assert!(r.chat(&[], &[]).await.is_err(), "the run still fails");

        let after = log.read("a").expect("a still has a row");
        assert!(
            after.open_until_ms >= before,
            "a 429 from the chain shortened the primary's billing window: {} < {before}",
            after.open_until_ms
        );
        // The guard's own footprint: the primary's row is not *touched* by a 429 from a fallback —
        // no extra trip, and its own out-of-credit error is not replaced with the fallback's words.
        assert_eq!(
            after.trips, before_row.trips,
            "a 429 from the chain counted a trip against the primary"
        );
        assert_eq!(
            after.last_error, before_row.last_error,
            "the primary's own error was replaced with the fallback's 429"
        );

        // The other side: a chain that exhausts on a 503 still benches the primary — briefly.
        let log2 = Arc::new(MemoryHealth::default());
        let a = Scripted::new(vec![status(503)]);
        let b = Scripted::new(vec![status(503)]);
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log2));
        assert!(r.chat(&[], &[]).await.is_err());
        let row = log2.read("a").expect("a was benched");
        assert!(
            row.is_open(crate::route_health::now_ms()),
            "a 503 exhaustion still benches the primary: {row:?}"
        );
        assert!(
            row.remaining_secs(crate::route_health::now_ms()) < 60,
            "and briefly: {} s",
            row.remaining_secs(crate::route_health::now_ms())
        );
    }

    /// A route already benched from an earlier run is skipped without a call at all when there is
    /// anywhere else to go.
    #[tokio::test]
    async fn a_benched_route_at_the_head_of_the_chain_is_never_called() {
        let log = Arc::new(MemoryHealth::default());
        log.bench("a", crate::route_health::Bench::Billing, "HTTP 402");
        let a = Scripted::new(vec![reply("never")]);
        let b = Scripted::new(vec![reply("from b")]);
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        assert_eq!(text(&r.chat(&[], &[]).await.unwrap()), "from b");
        assert_eq!(a.calls(), 0, "a benched route is not asked at all");
    }

    /// A cooling-off window must never turn a dead route into a **hard outage**: a run with every
    /// route open still tries them all, in chain order, and still fails with the real reason.
    #[tokio::test]
    async fn every_route_open_still_tries_them_and_fails_with_the_real_reason() {
        let log = Arc::new(MemoryHealth::default());
        log.bench("a", crate::route_health::Bench::Transient, "HTTP 503");
        log.bench("b", crate::route_health::Bench::Transient, "HTTP 503");
        log.bench("c", crate::route_health::Bench::Transient, "HTTP 503");
        let a = Scripted::new(vec![status(503)]);
        let b = Scripted::new(vec![status(503)]);
        let c = Scripted::new(vec![status(503)]);
        let r = router_with(&[("a", &a), ("b", &b), ("c", &c)], Arc::clone(&log));
        let err = r.chat(&[], &[]).await.unwrap_err();
        assert_eq!(
            (a.calls(), b.calls(), c.calls()),
            (1, 1, 1),
            "all three were tried"
        );
        let said = err.to_string();
        assert!(
            said.contains("every route failed") && said.contains("503"),
            "the real reason, not a cooling-off line: {said}"
        );
    }

    /// A wrong key (401/403) does **not** bench the route: it is a config error, not an outage,
    /// and recording it as a dead route would hide it behind a slower success next run.
    #[tokio::test]
    async fn a_wrong_key_does_not_bench_the_route() {
        let log = Arc::new(MemoryHealth::default());
        let a = Scripted::new(vec![status(401), reply("fixed now")]);
        let b = Scripted::new(vec![reply("from b")]);
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        assert!(r.chat(&[], &[]).await.is_err(), "a 401 fails the run");
        assert!(
            log.get("a").is_none(),
            "a wrong key leaves no health row: {:?}",
            log.get("a")
        );
        // The next run tries a first, as it always did, and the fixed key answers.
        let r2 = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        assert_eq!(
            text(&r2.chat(&[], &[]).await.unwrap()),
            "fixed now",
            "the route was never benched, so the next run asks it first"
        );
    }

    /// A content-policy refusal hops but leaves the health row untouched: three refusals of one
    /// prompt would otherwise bench a working backend.
    #[tokio::test]
    async fn a_content_policy_refusal_leaves_the_health_row_untouched() {
        let log = Arc::new(MemoryHealth::default());
        let refusal = || {
            Err(Error::Provider(ProviderFailure::InvalidRequest(
                HttpFailure {
                    status: 400,
                    body: r#"{"error":"blocked by our content policy"}"#.into(),
                    ..HttpFailure::default()
                },
            )))
        };
        let a = Scripted::new(vec![refusal(), refusal(), refusal()]);
        let b = Scripted::new(vec![reply("from b")]);
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        let _ = r.chat(&[], &[]).await;
        assert!(
            log.get("a").is_none(),
            "a policy refusal must not leave a health row behind: {:?}",
            log.get("a")
        );
    }

    /// A billing failure (402) hops to the next route and hard-trips the current one — today 402
    /// is not retryable and has no vocabulary anywhere in the tree, so an out-of-credit route
    /// failed the run instead of hopping to a healthy one behind it.
    #[tokio::test]
    async fn an_out_of_credit_route_hops_and_hard_trips() {
        let log = Arc::new(MemoryHealth::default());
        let payment = || {
            Err(Error::Provider(ProviderFailure::Http(HttpFailure {
                status: 402,
                body: r#"{"error":"insufficient_quota"}"#.into(),
                ..HttpFailure::default()
            })))
        };
        let a = Scripted::new(vec![payment()]);
        let b = Scripted::new(vec![reply("from b"), reply("b again")]);
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        assert_eq!(
            text(&r.chat(&[], &[]).await.unwrap()),
            "from b",
            "402 hops rather than failing the run"
        );
        let row = log.get("a").expect("the out-of-credit route is on record");
        assert!(row.is_open(crate::route_health::now_ms()), "and benched");
        // The next run does not pay a's 402 again.
        let r2 = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        assert_eq!(text(&r2.chat(&[], &[]).await.unwrap()), "b again");
        assert_eq!(
            a.calls(),
            1,
            "benched by the billing trip, not called again"
        );
    }

    /// A success clears the row: a route that recovers is fully trusted again.
    #[tokio::test]
    async fn a_success_clears_a_route_that_had_failed() {
        let log = Arc::new(MemoryHealth::default());
        log.bench("a", crate::route_health::Bench::Transient, "HTTP 503");
        // Now a would answer — but the row still says open, and the skip is head-of-chain only
        // when there is somewhere else to go, so give it nowhere else.
        let a = Scripted::new(vec![reply("from a")]);
        let r = router_with(&[("a", &a)], Arc::clone(&log));
        assert_eq!(text(&r.chat(&[], &[]).await.unwrap()), "from a");
        assert!(
            log.get("a").is_none(),
            "a success cleared the row: {:?}",
            log.get("a")
        );
    }

    /// Ctrl-C is not evidence the provider is down: a cancelled run leaves the state alone.
    #[tokio::test]
    async fn a_cancelled_run_leaves_the_health_row_alone() {
        let log = Arc::new(MemoryHealth::default());
        // `Error::Cancelled` is not a `ProviderFailure`, so it never reaches the breaker at all.
        let a = Scripted::new(vec![Err(Error::Cancelled)]);
        let b = Scripted::new(vec![reply("from b")]);
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        assert!(r.chat(&[], &[]).await.is_err());
        assert!(
            log.get("a").is_none(),
            "cancellation says nothing about the route: {:?}",
            log.get("a")
        );
    }

    /// A stream that already reached the caller never trips the route: replaying text the reader
    /// has seen is worse than failing.
    #[tokio::test]
    async fn a_failure_after_text_never_trips_the_route() {
        let log = Arc::new(MemoryHealth::default());
        let a = Scripted::streaming_then(
            "partial",
            Err(Error::Provider(ProviderFailure::Truncated {
                message: "connection reset".into(),
                streamed_chars: 7,
            })),
        );
        let b = Scripted::new(vec![reply("from b")]);
        let r = router_with(&[("a", &a), ("b", &b)], Arc::clone(&log));
        let got = r.chat_stream(&[], &[], &|_| {}).await;
        assert!(got.is_err(), "the turn fails rather than replaying");
        assert!(
            log.get("a").is_none(),
            "the text was already shown, so nothing is charged to the route: {:?}",
            log.get("a")
        );
    }

    /// A transient failure needs the threshold in a row: with `soft_trip_after = 1` one 503 is
    /// enough, which is what `eclipse config set provider.soft_trip_after 1` asks for.
    #[tokio::test]
    async fn the_threshold_is_the_one_the_policy_names() {
        let log = Arc::new(MemoryHealth::default());
        let a = Scripted::new(vec![status(503)]);
        let b = Scripted::new(vec![reply("from b"), reply("b again")]);
        let r = router(&[("a", &a), ("b", &b)])
            .with_health(Arc::clone(&log) as Arc<dyn HealthLog>)
            .with_health_policy(HealthPolicy {
                soft_trip_after: 1,
                cooldown_secs: 0,
            });
        assert_eq!(text(&r.chat(&[], &[]).await.unwrap()), "from b");
        let row = log.get("a").expect("one failure trips at a threshold of 1");
        assert!(row.is_open(crate::route_health::now_ms()));
    }
}
