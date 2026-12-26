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
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The hops made so far in this run, oldest first.
    pub fn hops(&self) -> Vec<Hop> {
        self.state().hops.clone()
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
        loop {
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
            let stop = if !failure.is_retryable() {
                Some(RouteStop::Failed)
            } else if !has_next {
                Some(if trail.is_empty() {
                    RouteStop::Failed
                } else {
                    RouteStop::Exhausted
                })
            } else if shown.load(Ordering::Relaxed) > 0 {
                Some(RouteStop::AfterText)
            } else {
                None
            };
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
}
