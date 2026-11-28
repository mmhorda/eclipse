//! Routes end to end: a real config, a real `Agent`, and real local servers.
//!
//! The router's own policy is covered with scripted providers in `router.rs`; this file proves
//! the wiring around it — that a config becomes a chain, that a pin means pinned, and that the
//! hop shows up in what a run returns — over actual sockets.

use eclipse_core::config::Config;
use eclipse_core::error::{Error, ProviderFailure};
use eclipse_core::tools::AllowAll;
use eclipse_core::Agent;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OK_BODY: &str =
    r#"{"choices":[{"message":{"role":"assistant","content":"hello from here"}}]}"#;

/// A server that answers every request with `status` and `body`, counting them.
async fn serve(status: &'static str, body: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                loop {
                    let mut chunk = [0u8; 4096];
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(idx) = text.find("\r\n\r\n") else {
                        if n == 0 {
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
                        break;
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    (base, seen)
}

/// A base URL with nothing listening on it.
fn dead() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    drop(listener);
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
        std::fs::create_dir_all(home.join(".config/eclipse")).unwrap();
        std::fs::write(
            home.join(".config/eclipse/config.toml"),
            format!("{toml}\n[tools]\nworkspace_root = \".\"\n"),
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
