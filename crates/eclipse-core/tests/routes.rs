//! Routes end to end: a real config, a real `Agent`, and real local servers.
//!
//! The router's own policy is covered with scripted providers in `router.rs`; this file proves
//! the wiring around it — that a config becomes a chain, that a pin means pinned, and that the
//! hop shows up in what a run returns — over actual sockets.

use eclipse_core::config::Config;
use eclipse_core::error::{Error, ProviderFailure};
use eclipse_core::tools::{AllowAll, Approver};
use eclipse_core::Agent;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OK_BODY: &str =
    r#"{"choices":[{"message":{"role":"assistant","content":"hello from here"}}]}"#;

/// A server that answers the n-th request with what `respond(n, request body)` returns: a
/// status line and a body.
async fn spawn_with(
    respond: impl Fn(usize, &str) -> (&'static str, String) + Send + Sync + 'static,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let respond = Arc::new(respond);
    let count = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let respond = Arc::clone(&respond);
            let n = count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let request = loop {
                    let mut chunk = [0u8; 4096];
                    let read = s.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(idx) = text.find("\r\n\r\n") else {
                        if read == 0 {
                            return;
                        }
                        continue;
                    };
                    let len = text[..idx]
                        .to_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: ")?.trim().parse().ok())
                        .unwrap_or(0usize);
                    if buf.len() >= idx + 4 + len {
                        break text[idx + 4..].to_string();
                    }
                };
                let (status, body) = respond(n, &request);
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    base
}

/// A server that answers every request with `status` and `body`, handing each request body to
/// `record`.
async fn spawn_server(
    status: &'static str,
    body: &'static str,
    record: impl Fn(String) + Send + Sync + 'static,
) -> String {
    spawn_with(move |_, request| {
        record(request.to_string());
        (status, body.to_string())
    })
    .await
}

/// A server that answers every request with `status` and `body`, counting them.
async fn serve(status: &'static str, body: &'static str) -> (String, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    let base = spawn_server(status, body, move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
    .await;
    (base, seen)
}

/// A server that answers every request with `body` and keeps what it was asked.
async fn serve_recording(body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let base = spawn_server("200 OK", body, move |req| {
        log.lock().unwrap().push(req);
    })
    .await;
    (base, seen)
}

/// A base URL nothing can be listening on.
///
/// Port 1 is privileged, so no unprivileged process — this test run included — can bind it. The
/// obvious version of this function binds `127.0.0.1:0`, reads the port and drops the listener,
/// which leaves the port *free*: every other test in this file also binds `:0`, and cargo runs them
/// in parallel threads of one process, so a neighbour's server can be handed that exact port and
/// the "dead" route starts answering with the neighbour's body. That is #329 — it made
/// `a_pinned_route_fails_instead_of_falling_back` fail with `reply: "hello from here"` on a route
/// that should have refused.
fn dead() -> String {
    let base = "http://127.0.0.1:1/v1".to_string();
    // Say the assumption out loud: on a machine where something does answer on port 1, "the pinned
    // route failed" would be testing the wrong thing.
    assert!(
        std::net::TcpStream::connect_timeout(
            &"127.0.0.1:1".parse().unwrap(),
            std::time::Duration::from_millis(500)
        )
        .is_err(),
        "something answers on 127.0.0.1:1, so `dead()` is not dead on this machine"
    );
    base
}

fn route(name: &str, base: &str) -> String {
    format!(
        "[[provider.route]]\nname = \"{name}\"\nbase_url = \"{base}\"\nmodel = \"{name}-model\"\n\
         stream = false\nmax_retries = 0\n"
    )
}

struct Fixture {
    _dir: tempfile::TempDir,
    cfg: Config,
    env: Vec<(String, String)>,
}

impl Fixture {
    fn new(toml: &str, extra_env: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join(".eclipse")).unwrap();
        std::fs::write(
            home.join(".eclipse/config.toml"),
            // Naming is off because these tests count the requests a route actually received: the
            // one naming call a fresh session is allowed would be a request no route test asked
            // for, and it would land on whichever route the chain puts first.
            format!("{toml}\n[tools]\nworkspace_root = \".\"\n[sessions]\nautotitle = false\n"),
        )
        .unwrap();
        let mut env = vec![("HOME".to_string(), home.display().to_string())];
        env.extend(
            extra_env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string())),
        );
        let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let cfg = Config::load_with_profile(None, None, &lookup).expect("config loads");
        Self {
            _dir: dir,
            cfg,
            env,
        }
    }

    fn lookup(&self, k: &str) -> Option<String> {
        self.env
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    }

    fn pin(&mut self, flag: Option<&str>) {
        let env = self.env.clone();
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        self.cfg.pin_route(flag, &lookup).expect("pin resolves");
    }

    fn agent(&self) -> Agent {
        let lookup = |k: &str| self.lookup(k);
        Agent::from_config_with_env(&self.cfg, &lookup).expect("agent builds")
    }
}

async fn ask(agent: &Agent) -> eclipse_core::Result<eclipse_core::RunResult> {
    agent.run(None, "hi", &AllowAll, &|_| {}).await
}

/// `#718`, the config the issue was written on: one `[provider]`, one `base_url`, and a
/// `fallback` naming a second route on that same address. That is one provider with two lanes —
/// the picker used to call it `2 configured` and offer the same model list twice.
#[tokio::test]
async fn a_fallback_lane_on_the_same_endpoint_is_one_provider() {
    let base = dead();
    let toml = format!(
        "[provider]\nbase_url = \"{base}\"\nmodel = \"main\"\nfallback = [\"default\", \"pc1\"]\n{}",
        route("pc1", &base)
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    assert_eq!(agent.route_infos().len(), 2, "the chain has two hops");
    let listed = agent.providers();
    assert_eq!(
        listed.len(),
        1,
        "one endpoint, however many lanes it carries"
    );
    assert_eq!(
        listed[0].name, "default",
        "the box is the route `default` names"
    );
    assert_eq!(listed[0].lanes, ["default", "pc1"]);
    assert_eq!(listed[0].lanes_line(), "default \u{b7} pc1");
}

/// A named `[provider]` is one endpoint whose row says `mmnuc` while the click still sends
/// `default`: `#735`'s rule, on the same call the picker and `/api/providers` make.
#[tokio::test]
async fn a_provider_row_wears_its_label_and_sends_its_id() {
    let base = dead();
    let toml = format!(
        "[provider]\nname = \"mmnuc\"\nbase_url = \"{base}\"\nmodel = \"main\"\n\
         fallback = [\"default\", \"pc1\"]\n{}",
        route("pc1", &base)
    );
    let fx = Fixture::new(&toml, &[]);
    let listed = fx.agent().providers();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "default", "what a choice sends");
    assert_eq!(listed[0].label, "mmnuc", "what the row says");
    assert_eq!(
        listed[0].lanes,
        ["mmnuc", "pc1"],
        "the detail line is read, not sent"
    );
    assert_eq!(listed[0].lanes_line(), "mmnuc \u{b7} pc1");
}

/// A third route on an endpoint that is already listed adds a lane and no row, and a second
/// address adds exactly one row: the count is endpoints.
#[tokio::test]
async fn a_third_lane_adds_no_row_and_a_second_address_adds_one() {
    let (first, _) = serve("200 OK", OK_BODY).await;
    let (second, _) = serve("200 OK", OK_BODY).await;
    let toml = format!(
        "[provider]\nbase_url = \"{first}\"\nmodel = \"main\"\nfallback = [\"default\", \"aux\", \"pc1\", \"cloud\"]\n{}{}{}",
        route("aux", &first),
        route("pc1", &first),
        route("cloud", &second)
    );
    let fx = Fixture::new(&toml, &[]);
    let listed = fx.agent().providers();
    assert_eq!(listed.len(), 2, "two addresses");
    assert_eq!(listed[0].lanes, ["default", "aux", "pc1"]);
    assert_eq!(listed[1].name, "cloud");
    assert_eq!(listed[1].lanes.len(), 1);
}

#[tokio::test]
async fn the_run_falls_back_to_the_next_route_when_the_first_server_is_down() {
    let (live, hits) = serve("200 OK", OK_BODY).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\n{}{}",
        route("local", &dead()),
        route("big", &live)
    );
    let fx = Fixture::new(&toml, &[]);
    let run = ask(&fx.agent()).await.expect("the second route answers");
    assert_eq!(run.reply, "hello from here");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(run.hops.len(), 1);
    assert_eq!(run.hops[0].to_string(), "local \u{2192} big: unreachable");
    assert_eq!(
        eclipse_core::router::describe_hops(&run.hops).as_deref(),
        Some("route: local \u{2192} big (unreachable)")
    );
}

#[tokio::test]
async fn a_pinned_route_fails_instead_of_falling_back() {
    let (live, hits) = serve("200 OK", OK_BODY).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\n{}{}",
        route("local", &dead()),
        route("big", &live)
    );
    let mut fx = Fixture::new(&toml, &[]);
    fx.pin(Some("local"));
    let err = ask(&fx.agent()).await.expect_err("pinned means pinned");
    let shown = err.to_string();
    assert!(shown.contains("route `local` failed"), "{shown}");
    assert_eq!(hits.load(Ordering::SeqCst), 0, "big was never asked");
}

#[tokio::test]
async fn eclipse_route_pins_a_run_when_the_flag_is_absent_and_the_flag_wins_over_it() {
    let (live, hits) = serve("200 OK", OK_BODY).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\n{}{}",
        route("local", &dead()),
        route("big", &live)
    );
    let mut fx = Fixture::new(&toml, &[("ECLIPSE_ROUTE", "local")]);
    fx.pin(None);
    let err = ask(&fx.agent()).await.expect_err("ECLIPSE_ROUTE pins");
    assert!(err.to_string().contains("route `local` failed"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    fx.pin(Some("big"));
    let run = ask(&fx.agent()).await.expect("the flag beats the variable");
    assert_eq!(run.reply, "hello from here");
    assert!(
        run.hops.is_empty(),
        "a pinned run that answers says nothing"
    );
}

#[tokio::test]
async fn a_401_on_the_first_route_does_not_hop() {
    let (denied, first) = serve("401 Unauthorized", r#"{"error":"bad key"}"#).await;
    let (live, second) = serve("200 OK", OK_BODY).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\n{}{}",
        route("local", &denied),
        route("big", &live)
    );
    let fx = Fixture::new(&toml, &[]);
    let err = ask(&fx.agent())
        .await
        .expect_err("a wrong key fails the run");
    let shown = err.to_string();
    assert!(shown.contains("route `local` failed"), "{shown}");
    assert!(shown.contains("401"), "{shown}");
    assert_eq!(
        (first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)),
        (1, 0)
    );
}

#[tokio::test]
async fn each_route_is_asked_once_and_in_the_order_the_chain_names_them() {
    let (a, a_hits) = serve("503 Service Unavailable", "busy").await;
    let (b, b_hits) = serve("503 Service Unavailable", "busy").await;
    let (c, c_hits) = serve("200 OK", OK_BODY).await;
    let toml = format!(
        "[provider]\nfallback = [\"third\", \"first\", \"second\"]\n{}{}{}",
        route("first", &b),
        route("second", &c),
        route("third", &a)
    );
    let fx = Fixture::new(&toml, &[]);
    let run = ask(&fx.agent()).await.expect("the last route answers");
    let hops: Vec<String> = run.hops.iter().map(|h| h.to_string()).collect();
    assert_eq!(
        hops,
        [
            "third \u{2192} first: HTTP 503",
            "first \u{2192} second: HTTP 503"
        ]
    );
    let hits = (
        a_hits.load(Ordering::SeqCst),
        b_hits.load(Ordering::SeqCst),
        c_hits.load(Ordering::SeqCst),
    );
    assert_eq!(hits, (1, 1, 1));
}

#[tokio::test]
async fn with_no_fallback_and_no_pin_a_run_is_exactly_what_it_was_before_routes() {
    let (live, hits) = serve("200 OK", OK_BODY).await;
    let toml = format!(
        "[provider]\nbase_url = \"{live}\"\nmodel = \"plain\"\nstream = false\nmax_retries = 0\n"
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    assert_eq!(
        agent.chain_source(),
        eclipse_core::config::ChainSource::Default
    );
    let run = ask(&agent).await.expect("answers");
    assert_eq!(run.reply, "hello from here");
    assert!(run.hops.is_empty());
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // And a failure is the provider's own, not a route-wrapped one.
    let toml = format!(
        "[provider]\nbase_url = \"{}\"\nmodel = \"plain\"\nstream = false\nmax_retries = 0\n",
        dead()
    );
    let fx = Fixture::new(&toml, &[]);
    match ask(&fx.agent()).await {
        Err(Error::Provider(ProviderFailure::Transport { .. })) => {}
        other => panic!("expected a plain transport failure, got {other:?}"),
    }
}

#[tokio::test]
async fn an_agent_lists_the_chain_with_the_model_each_route_serves() {
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\n{}{}",
        route("local", "http://127.0.0.1:1/v1"),
        route("big", "http://127.0.0.1:2/v1")
    );
    let fx = Fixture::new(&toml, &[]);
    let infos = fx.agent().route_infos();
    let shown: Vec<String> = infos
        .iter()
        .map(|i| format!("{}={}", i.name, i.model))
        .collect();
    assert_eq!(shown, ["local=local-model", "big=big-model"]);
}

#[tokio::test]
async fn a_model_chosen_at_runtime_applies_to_the_first_route_only() {
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\n{}{}",
        route("local", "http://127.0.0.1:1/v1"),
        route("big", "http://127.0.0.1:2/v1")
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    agent.set_model(Some("other".into())).unwrap();
    let shown: Vec<String> = agent
        .route_infos()
        .iter()
        .map(|i| i.model.clone())
        .collect();
    assert_eq!(shown, ["other", "big-model"]);
}

// ---- auxiliary tasks (M12, slice 2) ----

/// What the auxiliary route answers when it plays the judgement pass: one grounded bullet, no
/// identifier the digest does not contain.
const JUDGE_BODY: &str = r#"{"choices":[{"message":{"role":"assistant","content":"- the earlier turns were settled, so the work went on"}}]}"#;

/// Tuning that makes four long prompts in one session force a trim, with streaming and
/// retries off so a server's answer or silence is the whole story.
const TRIMMING: &str = "context_budget_tokens = 1200\nstream = false\nmax_retries = 0\n";

/// Four long prompts in one session: the third and fourth no longer fit the budget.
async fn four_long_turns(agent: &Agent) -> (String, Vec<eclipse_core::AgentEvent>) {
    // Real prose, not a padding blob: the judgement pass summarises a digest of these turns,
    // and a wall of one letter is (rightly) dropped from it as scaffolding.
    let pad = (0..40)
        .map(|n| format!("detail{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    let events = Mutex::new(Vec::new());
    let mut sid: Option<String> = None;
    for i in 0..4 {
        let run = agent
            .run(
                sid.as_deref(),
                &format!("q{i}: the widget port in the notes is wrong, check the config. {pad}"),
                &AllowAll,
                &|e| events.lock().unwrap().push(e),
            )
            .await
            .expect("the turn completes");
        sid = Some(run.session_id);
    }
    (sid.unwrap(), events.into_inner().unwrap())
}

fn judge_requests(seen: &Arc<Mutex<Vec<String>>>) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|b| b.contains("DIGEST:"))
        .count()
}

#[tokio::test]
async fn the_judgement_pass_goes_to_the_aux_route_while_the_turn_goes_to_the_default() {
    let (main, main_seen) = serve_recording(OK_BODY).await;
    let (cheap, cheap_seen) = serve_recording(JUDGE_BODY).await;
    let toml = format!(
        "[provider]\nbase_url = \"{main}\"\nmodel = \"main-model\"\naux = \"cheap\"\n{TRIMMING}\
         [[provider.route]]\nname = \"cheap\"\nbase_url = \"{cheap}\"\nmodel = \"cheap-model\"\n\
         stream = false\nmax_retries = 0\n"
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    assert_eq!(agent.roles()[2].to_string(), "judgement \u{2192} cheap");
    let (sid, events) = four_long_turns(&agent).await;

    let main_bodies = main_seen.lock().unwrap().clone();
    assert_eq!(
        main_bodies.len(),
        4,
        "the default served every turn, and only the turns"
    );
    assert!(main_bodies.iter().all(|b| b.contains("main-model")));
    assert_eq!(
        judge_requests(&main_seen),
        0,
        "the default was never asked to judge"
    );
    // What the aux route wrote reaches the prompt only if the document had room for it; with a
    // 1 200-token rail it does not, and then neither the readout nor the stored record may claim
    // it does. Both halves of that are asserted here, because the honest failure IS the feature.
    let statuses: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            eclipse_core::AgentEvent::ContextTrimmed { judgement, .. } => Some(judgement.clone()),
            _ => None,
        })
        .collect();
    let body = main_bodies.last().unwrap();
    let stored = fx
        .agent()
        .store()
        .memory(&sid)
        .unwrap()
        .unwrap()
        .handoff
        .unwrap();
    let in_doc = body.contains(eclipse_core::compact::JUDGEMENT_HEADING);
    assert_eq!(
        in_doc,
        stored.judgement.is_some(),
        "the record and the document agree on whether the pass is in it: {body}"
    );
    // The last status belongs to the last document; earlier ranges have their own, and are not
    // compared against a body this test did not keep.
    match statuses.last().expect("every trim is reported") {
        eclipse_core::JudgementStatus::Used { bullets } => assert!(
            in_doc && *bullets >= 1,
            "a used status is only reported over a document that carries the section: {body}"
        ),
        eclipse_core::JudgementStatus::Rejected(why) => {
            assert!(why.contains("no room"), "{why}");
            assert!(!in_doc, "a rejection means the section is absent: {body}");
        }
        other => panic!("unexpected {other:?}"),
    }

    let cheap_bodies = cheap_seen.lock().unwrap().clone();
    assert!(!cheap_bodies.is_empty(), "the aux route was asked");
    assert!(
        cheap_bodies
            .iter()
            .all(|b| b.contains("cheap-model") && b.contains("DIGEST:")),
        "and only to judge"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            eclipse_core::AgentEvent::ContextTrimmed {
                judgement: eclipse_core::JudgementStatus::Used { .. },
                ..
            }
        )),
        "the readout says the judgement pass landed"
    );

    // One request, no tools, no session, never in the transcript.
    for raw in &cheap_bodies {
        let body: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert!(
            body.get("tools").is_none(),
            "an aux request carries no tools: {body}"
        );
    }
    assert_eq!(
        fx.agent().store().list().unwrap().len(),
        1,
        "aux made no session of its own"
    );
    let transcript = agent.store().load(&sid).unwrap();
    assert_eq!(
        transcript.len(),
        8,
        "four turns, two messages each, nothing from aux"
    );
    assert!(transcript.iter().all(|m| {
        let text = m.content.as_deref().unwrap_or_default();
        !text.contains("the earlier turns were settled") && !text.contains("Conversation excerpt")
    }));
}

/// A gate that can ask, and says yes: the shape a person answering a card has, without a terminal.
struct SaysYes;

#[async_trait::async_trait]
impl Approver for SaysYes {
    async fn decide(
        &self,
        _: &eclipse_core::approvals::Pending,
    ) -> eclipse_core::approvals::Decision {
        eclipse_core::approvals::Decision::Allow
    }
}

#[tokio::test]
async fn a_verdict_goes_to_the_approver_route_and_not_to_aux() {
    // `#799`: before the keys existed, pointing `aux` at a bigger model for better verdicts also
    // moved every title and every compaction summary there. Here `aux` is one server and
    // `approver` another, and the verdict has to land on the second.
    // A gated tool that leaves nothing behind: `script` asks for anything but a listing, and a
    // name that does not exist fails harmlessly once the gate lets it through.
    const WRITE: &str = r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"script","arguments":"{\"name\":\"no-such-script\"}"}}]}}]}"#;
    // Answer by what the body is, not by request number: the agent may ask the endpoint what it
    // serves before the first turn, and a counter would hand that answer to the wrong request.
    let main_seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&main_seen);
    let main = spawn_with(move |_, req| {
        log.lock().unwrap().push(req.to_string());
        if req.contains("\"role\":\"tool\"") {
            ("200 OK", OK_BODY.to_string())
        } else {
            ("200 OK", WRITE.to_string())
        }
    })
    .await;
    let (approver, approver_seen) =
        serve_recording(r#"{"choices":[{"message":{"role":"assistant","content":"allow"}}]}"#)
            .await;
    let (aux, aux_seen) = serve_recording(OK_BODY).await;
    let toml = format!(
        "[provider]\nbase_url = \"{main}\"\nmodel = \"main-model\"\naux = \"cheap\"\n\
         approver = \"big\"\n\
         {}{}\
         [cli]\napproval = \"smart\"\n",
        route("cheap", &aux),
        route("big", &approver)
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    assert_eq!(agent.roles()[0].to_string(), "approver \u{2192} big");
    assert_eq!(agent.roles()[2].to_string(), "judgement \u{2192} cheap");

    agent
        .run(Some("s1"), "write one.txt", &SaysYes, &|_| {})
        .await
        .expect("the run finishes");

    let asked = approver_seen.lock().unwrap().clone();
    assert_eq!(
        asked.len(),
        1,
        "one verdict, and it went to `approver`; main saw {:#?}",
        main_seen.lock().unwrap()
    );
    assert!(
        asked[0].contains("You decide whether an autonomous"),
        "the approver route was asked a verdict: {}",
        asked[0]
    );
    assert!(
        aux_seen.lock().unwrap().is_empty(),
        "the housekeeping route was not asked anything"
    );
}

#[tokio::test]
async fn with_no_aux_the_judgement_pass_goes_to_the_route_the_run_is_on() {
    let (local, local_seen) = serve_recording(JUDGE_BODY).await;
    let (big, big_seen) = serve_recording(OK_BODY).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\n\
         [[provider.route]]\nname = \"local\"\nbase_url = \"{local}\"\nmodel = \"local-model\"\n{TRIMMING}\
         [[provider.route]]\nname = \"big\"\nbase_url = \"{big}\"\nmodel = \"big-model\"\n{TRIMMING}"
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    assert_eq!(
        agent.roles()[2].to_string(),
        "judgement \u{2192} local (no aux route set)"
    );
    four_long_turns(&agent).await;
    assert!(judge_requests(&local_seen) >= 1, "the first route judged");
    assert_eq!(big_seen.lock().unwrap().len(), 0, "and nothing hopped");
}

#[tokio::test]
async fn a_pinned_run_sends_aux_to_the_pinned_route_even_when_the_config_names_another() {
    let (local, local_seen) = serve_recording(OK_BODY).await;
    let (big, big_seen) = serve_recording(JUDGE_BODY).await;
    let (cheap, cheap_seen) = serve_recording(JUDGE_BODY).await;
    let routes = format!(
        "[[provider.route]]\nname = \"local\"\nbase_url = \"{local}\"\nmodel = \"local-model\"\n{TRIMMING}\
         [[provider.route]]\nname = \"big\"\nbase_url = \"{big}\"\nmodel = \"big-model\"\n{TRIMMING}\
         [[provider.route]]\nname = \"cheap\"\nbase_url = \"{cheap}\"\nmodel = \"cheap-model\"\n{TRIMMING}"
    );
    let mut fx = Fixture::new(
        &format!("[provider]\nfallback = [\"local\", \"big\"]\n{routes}"),
        &[],
    );
    fx.pin(Some("big"));
    four_long_turns(&fx.agent()).await;
    assert!(judge_requests(&big_seen) >= 1, "the pinned route judged");
    assert_eq!(local_seen.lock().unwrap().len(), 0);

    // `aux = "cheap"`, and the pin still wins: a pin says where this run's text may go, so a
    // summary must not leave for a server the caller ruled out.
    let mut fx = Fixture::new(
        &format!("[provider]\nfallback = [\"local\", \"big\"]\naux = \"cheap\"\n{routes}"),
        &[],
    );
    fx.pin(Some("big"));
    // `big_seen` still holds the first half's requests, so the count has to be taken from here:
    // `>= 1` would pass on those alone even if this half sent nothing anywhere.
    let before = judge_requests(&big_seen);
    four_long_turns(&fx.agent()).await;
    let after = judge_requests(&big_seen);
    assert!(
        after > before,
        "the pinned route judged, not `cheap` ({before} requests before this run, {after} after)"
    );
    assert_eq!(
        cheap_seen.lock().unwrap().len(),
        0,
        "a pinned run must not send the pass to a route the pin ruled out"
    );
}

#[tokio::test]
async fn a_dead_aux_route_costs_the_judgement_pass_and_nothing_else() {
    let (main, main_seen) = serve_recording(OK_BODY).await;
    let toml = format!(
        "[provider]\nbase_url = \"{main}\"\nmodel = \"main-model\"\naux = \"cheap\"\n{TRIMMING}\
         [[provider.route]]\nname = \"cheap\"\nbase_url = \"{}\"\nmodel = \"cheap-model\"\n\
         stream = false\nmax_retries = 0\n",
        dead()
    );
    let fx = Fixture::new(&toml, &[]);
    let (_, events) = four_long_turns(&fx.agent()).await;
    assert_eq!(
        main_seen.lock().unwrap().len(),
        4,
        "every turn still completed"
    );
    assert_eq!(
        judge_requests(&main_seen),
        0,
        "aux has no fallback to the main route"
    );
    assert!(
        main_seen
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("[compiled "),
        "the compiled handoff ships without the pass"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        eclipse_core::AgentEvent::ContextTrimmed {
            judgement: eclipse_core::JudgementStatus::Failed(_),
            ..
        }
    )));
}

// ---- subagents (M12, slice 3) ----

fn delegate_call(args: &str) -> String {
    let args = args.replace('"', "\\\"");
    format!(
        r#"{{"choices":[{{"message":{{"role":"assistant","content":null,"tool_calls":[{{"id":"c1","type":"function","function":{{"name":"delegate","arguments":"{args}"}}}}]}}}}]}}"#
    )
}

const CHILD_BODY: &str = r#"{"choices":[{"message":{"role":"assistant","content":"CHILD-ANSWER"}}],"usage":{"prompt_tokens":11,"completion_tokens":5}}"#;

/// A parent server that asks to delegate on its first request and finishes on its second;
/// it keeps what it was sent.
async fn delegating_parent(args: &str) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let first = delegate_call(args);
    let base = spawn_with(move |n, request| {
        log.lock().unwrap().push(request.to_string());
        if n == 0 {
            ("200 OK", first.clone())
        } else {
            ("200 OK", OK_BODY.to_string())
        }
    })
    .await;
    (base, seen)
}

fn tool_names_in(request: &str) -> Vec<String> {
    let json: serde_json::Value = serde_json::from_str(request).unwrap();
    json["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_delegated_job_runs_on_the_delegate_route_with_no_delegate_tool_of_its_own() {
    let (big, big_seen) = serve_recording(CHILD_BODY).await;
    let (local, local_seen) = delegating_parent(r#"{"prompt":"find the thing"}"#).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\"]\ndelegate = \"big\"\n{}{}",
        route("local", &local),
        route("big", &big)
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    let events = Mutex::new(Vec::new());
    let run = agent
        .run(None, "go", &AllowAll, &|e| events.lock().unwrap().push(e))
        .await
        .unwrap();

    let big_requests = big_seen.lock().unwrap();
    assert_eq!(big_requests.len(), 1, "the child went to the big route");
    assert!(big_requests[0].contains("big-model"));
    assert!(big_requests[0].contains("find the thing"));
    assert!(
        !tool_names_in(&big_requests[0]).contains(&"delegate".to_string()),
        "a child cannot delegate again"
    );
    assert!(
        !tool_names_in(&big_requests[0]).is_empty(),
        "but it has its tools"
    );
    let local_requests = local_seen.lock().unwrap();
    assert!(tool_names_in(&local_requests[0]).contains(&"delegate".to_string()));
    assert!(
        local_requests[1].contains("CHILD-ANSWER") && local_requests[1].contains("11 prompt"),
        "the parent read the answer and the child's own usage"
    );
    assert_eq!(run.children.len(), 1);
    assert_eq!(run.children[0].route, "big");
    assert_eq!(run.children[0].prompt_tokens, Some(11));
}

#[tokio::test]
async fn a_pinned_run_sends_its_child_to_the_pinned_route_whatever_delegate_names() {
    // `delegate = "big"`, pinned to `local`: the pin wins, so the child runs on `local` — the
    // config's role route would otherwise send a subagent's text to a server the pin ruled out.
    let (big, big_seen) = serve_recording(CHILD_BODY).await;
    let (local, local_seen) = delegating_parent(r#"{"prompt":"find the thing"}"#).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\ndelegate = \"big\"\n{}{}",
        route("local", &local),
        route("big", &big)
    );
    let mut fx = Fixture::new(&toml, &[]);
    fx.pin(Some("local"));
    let agent = fx.agent();
    let run = agent.run(None, "go", &AllowAll, &|_| {}).await.unwrap();

    assert_eq!(
        big_seen.lock().unwrap().len(),
        0,
        "the pinned route does the child's work, not `[provider] delegate`"
    );
    assert_eq!(run.children.len(), 1);
    assert_eq!(run.children[0].route, "local");
    let local_requests = local_seen.lock().unwrap();
    assert!(
        local_requests[1].contains("find the thing"),
        "the child's job went to the pinned route"
    );
    let roles: Vec<String> = agent.roles().iter().map(|r| r.to_string()).collect();
    assert!(
        roles
            .iter()
            .any(|r| r.contains("delegate") && r.contains("(pinned)")),
        "the role table says the pin decided it: {roles:?}"
    );
}

#[tokio::test]
async fn a_pinned_call_that_names_another_route_is_refused_rather_than_obeyed() {
    // The pin bounds where the text may go, so a call that asks for `big` gets a reason, not a
    // child on `big`: otherwise the model could route around the pin from inside the loop.
    let (big, big_seen) = serve_recording(CHILD_BODY).await;
    let (local, local_seen) = delegating_parent(r#"{"prompt":"find it","route":"big"}"#).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\", \"big\"]\n{}{}",
        route("local", &local),
        route("big", &big)
    );
    let mut fx = Fixture::new(&toml, &[]);
    fx.pin(Some("local"));
    let agent = fx.agent();
    let run = agent.run(None, "go", &AllowAll, &|_| {}).await.unwrap();

    assert_eq!(
        big_seen.lock().unwrap().len(),
        0,
        "nothing went to the route the pin ruled out"
    );
    assert!(run.children.is_empty(), "no child was started");
    let local_requests = local_seen.lock().unwrap();
    assert!(
        local_requests[1].contains("this run is pinned to `local`"),
        "the model reads why: {}",
        local_requests[1]
    );
}

#[tokio::test]
async fn an_unset_delegate_route_means_the_route_the_run_is_on_and_follows_the_model_override() {
    let (local, local_seen) = delegating_parent(r#"{"prompt":"x"}"#).await;
    let toml = format!(
        "[provider]\nfallback = [\"local\"]\n{}",
        route("local", &local)
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    agent.set_model(Some("swapped".into())).unwrap();
    let roles = agent.roles();
    assert!(
        roles.iter().any(|r| r.to_string().contains("no delegate")),
        "the role table says the role has no route of its own"
    );
    let run = agent.run(None, "go", &AllowAll, &|_| {}).await.unwrap();
    // The parent's own two requests plus the child's one all land on the same server.
    let seen = local_seen.lock().unwrap();
    assert_eq!(run.children.len(), 1);
    assert_eq!(run.children[0].route, "local");
    assert!(
        seen.iter().all(|r| r.contains("swapped")),
        "the child uses the model the user swapped to"
    );
}

#[tokio::test]
async fn an_agent_built_from_a_config_carries_the_delegate_tool() {
    let toml = format!(
        "[provider]\nfallback = [\"local\"]\n{}",
        route("local", &dead())
    );
    let fx = Fixture::new(&toml, &[]);
    assert!(fx.agent().tool_names().contains(&"delegate".to_string()));
}

#[tokio::test]
async fn choosing_a_route_changes_which_endpoint_the_next_run_asks() {
    // Two servers, each with its own model, so "which endpoint" is answerable from the request.
    let (base_a, seen_a) = serve_recording(OK_BODY).await;
    let (base_b, seen_b) = serve_recording(OK_BODY).await;
    let toml = format!(
        "[provider]\nfallback = [\"a\", \"b\"]\n{}{}",
        route("a", &base_a),
        route("b", &base_b)
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();

    assert_eq!(
        agent.model().as_deref(),
        Some("a-model"),
        "the first route to start"
    );

    agent.set_route(Some("b")).expect("b is a route");
    // A model is a name one endpoint serves; the one chosen for the old route goes with it.
    assert_eq!(
        agent.model().as_deref(),
        Some("b-model"),
        "the selected route's own model"
    );
    agent.run(None, "hi", &AllowAll, &|_| {}).await.unwrap();
    assert_eq!(seen_b.lock().unwrap().len(), 1, "asked b");
    assert!(seen_a.lock().unwrap().is_empty(), "did not ask a first");

    // The chosen route leads, and the rest of the chain is still behind it.
    let infos = agent.route_infos();
    assert_eq!(infos[0].name, "b");
    assert_eq!(infos[0].model, "b-model");

    agent.set_route(None).expect("clearing is not an error");
    assert_eq!(
        agent.model().as_deref(),
        Some("a-model"),
        "back to the first route"
    );
}

#[test]
fn a_route_that_is_not_in_the_chain_is_refused_with_the_ones_that_are() {
    let toml = format!(
        "[provider]\nfallback = [\"fast\", \"cheap\"]\n{}{}",
        route("fast", &dead()),
        route("cheap", &dead())
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    let err = agent.set_route(Some("fasr")).unwrap_err().to_string();
    assert!(err.contains("no route `fasr`"), "{err}");
    assert!(
        err.contains("fast, cheap"),
        "names the ones that exist: {err}"
    );
    // Refused means unchanged, not half-applied.
    assert_eq!(
        agent.route_infos().first().map(|r| r.name.as_str()),
        Some("fast")
    );
}

/// `#920`: a route declared beside `fallback` is not a hop in the chain, but it is still a route
/// the picker must offer and `/route` must reach — read from the declared list, not the chain.
#[test]
fn an_off_chain_route_is_listed_and_can_be_pinned() {
    let base = dead();
    // A distinct endpoint from the chain's, so `providers` keeps it its own row rather than a lane.
    let other = "http://192.0.2.1/v1";
    let toml = format!(
        "[provider]\nbase_url = \"{base}\"\nmodel = \"main\"\nfallback = [\"default\"]\n{}",
        route("ovms", other)
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    assert_eq!(agent.route_infos().len(), 1, "the chain is one hop");
    assert_eq!(
        agent.route_infos_all().len(),
        2,
        "the picker sees the declared route too"
    );
    let names: Vec<String> = agent.providers_all().into_iter().map(|p| p.name).collect();
    assert!(
        names.contains(&"ovms".to_string()),
        "the picker offers the off-chain route: {names:?}"
    );
    agent
        .set_route(Some("ovms"))
        .expect("an off-chain route can be pinned");
    assert_eq!(agent.pinned_route().as_deref(), Some("ovms"));
}

/// `#958`: a route a role names is declared, so the picker offers it. `/model` and the dashboard
/// draw every `[[provider.route]]` outside `fallback`; `approver` and `judge` are not exceptions —
/// where a verdict goes is not a statement about where a person may send a turn.
#[test]
fn a_role_named_off_chain_route_is_listed_too() {
    let base = dead();
    // Its own endpoint, so the picker keeps it a row rather than a lane on the chain's server.
    let other = "http://192.0.2.2/v1";
    let toml = format!(
        r#"
[provider]
base_url = "{base}"
model = "main"
fallback = ["default"]
approver = "ovms"
judge = "ovms"
{declared}
"#,
        declared = route("ovms", other)
    );
    let fx = Fixture::new(&toml, &[]);
    let agent = fx.agent();
    let names: Vec<String> = agent.providers_all().into_iter().map(|p| p.name).collect();
    assert!(
        names.contains(&"ovms".to_string()),
        "the picker offers a role-named route: {names:?}"
    );
    agent
        .set_route(Some("ovms"))
        .expect("a role-named route can be pinned");
    assert_eq!(agent.pinned_route().as_deref(), Some("ovms"));
}
