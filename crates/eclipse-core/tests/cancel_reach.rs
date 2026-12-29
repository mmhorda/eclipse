//! What cancelling a run actually stops.
//!
//! A run's *state* is already right when the flag is set: it stops at its next checkpoint, and
//! nothing half-written is recorded. This file is about the *work* the cancel has to reach — the
//! model request that is in flight, and the verify gate, which runs a shell command behind an
//! approval card nobody may be sitting in front of. Both have to stop, or "cancelled" means the
//! transcript says so while the machine keeps going.
//!
//! `#2876`: this header used to claim the file also proved the child agent a `delegate` call
//! started. It does not — the two tests below are the in-flight request and the verify gate. The
//! delegate half is proven where the delegate wiring lives, by
//! `tools_delegate::tests::a_cancelled_parent_stops_the_child_run` in
//! `crates/eclipse-core/src/tools_delegate.rs`: the child is parked inside its own model call when
//! the parent's flag is set, and it stops, reports a failure naming the cancel, and marks its
//! session unfinished. Said here so the next reader does not take this file's word for a fact it
//! does not check.
//!
//! The provider side can only be proven one way: the client has to hang up. A server that ignores a
//! closed socket and keeps generating is beyond a client's reach, and the honest thing is to know
//! which half is ours.

use eclipse_core::approvals::{Decision, Pending};
use eclipse_core::cancel::Cancel;
use eclipse_core::config::{Config, ToolsConfig};
use eclipse_core::message::{FunctionCall, Message, ToolCall};
use eclipse_core::provider::ChatProvider;
use eclipse_core::session::SessionStore;
use eclipse_core::tools::{AllowAll, Approver, ToolRegistry, ToolSpec};
use eclipse_core::Agent;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

/// A model that takes the request and then says nothing at all. It reports when the request arrived
/// and when the client hung up, which is the only evidence a cancelled run leaves behind.
async fn hanging_model() -> (String, Arc<Notify>, Arc<AtomicBool>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let requested = Arc::new(Notify::new());
    let closed = Arc::new(AtomicBool::new(false));
    let (woke, hung_up) = (Arc::clone(&requested), Arc::clone(&closed));
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        // Read the whole request, so the client is past `write` and into `read`.
        let mut buf = Vec::new();
        loop {
            let mut chunk = [0u8; 8192];
            let read = s.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                hung_up.store(true, Ordering::SeqCst);
                return;
            }
            buf.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(idx) = text.find("\r\n\r\n") {
                let len: usize = text[..idx]
                    .to_lowercase()
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if buf.len() >= idx + 4 + len {
                    break;
                }
            }
        }
        woke.notify_one();
        // Now say nothing, and wait for the client to go away. The answer is never written: a run
        // that ends here ended at the cancel, not at a reply.
        let mut chunk = [0u8; 64];
        loop {
            match s.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    hung_up.store(true, Ordering::SeqCst);
                    return;
                }
                Ok(_) => {}
            }
        }
    });
    (base, requested, closed)
}

fn config_at(base: &str) -> (Config, Vec<(String, String)>) {
    let dir = tempfile::tempdir().unwrap();
    // Leaked on purpose: the run keeps using these paths after this function returns, and a test
    // that deletes its own workspace mid-run would be testing something else.
    let home = Box::leak(Box::new(dir)).path().to_path_buf();
    let ws = home.join("ws");
    std::fs::create_dir_all(home.join(".eclipse")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        home.join(".eclipse/config.toml"),
        format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             timeout_secs = 120\n[tools]\nworkspace_root = \"{}\"\n",
            ws.display()
        ),
    )
    .unwrap();
    let env = vec![("HOME".to_string(), home.display().to_string())];
    let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let cfg = Config::load_with_profile(None, None, &lookup).expect("config loads");
    (cfg, env)
}

/// The connection has to close, and it has to close because *we* dropped it: the request is accepted
/// and never answered, so a client that kept waiting would leave the socket open forever.
#[tokio::test]
async fn cancelling_a_run_hangs_up_on_the_request_it_had_in_flight() {
    let (base, requested, closed) = hanging_model().await;
    let (cfg, env) = config_at(&base);
    // `#1958`: the isolated home this test wrote its config into, not the process's. `from_config`
    // reads `HOME`/`ECLIPSE_HOME` from the environment, so the run opened and wrote a session in
    // the host's real store — the fixture's `env` is the only thing that says otherwise.
    let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let agent = Agent::from_config_with_env(&cfg, &lookup).expect("agent builds");
    let agent = Arc::new(agent);

    let cancel = Cancel::new();
    let flag = cancel.clone();
    let canceller = tokio::spawn(async move {
        requested.notified().await;
        flag.cancel();
    });

    let started = std::time::Instant::now();
    let run = {
        let agent = Arc::clone(&agent);
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            // `run_cancellable` borrows the flag, so the future cannot outlive this scope; the
            // timeout is what proves it ended early.
            agent.run_cancellable(None, "say something", &AllowAll, &|_| {}, &cancel),
        )
        .await
        .expect("the run ended at the cancel, not at the 120 s provider timeout")
    };
    canceller.abort();
    // Not "any failure will do": a transport or provider error after the Stop is a different bug,
    // and `run.is_err()` accepted it as proof the cancel was reported (`#2299`). The sibling test
    // below states the same fact the same way.
    assert!(
        matches!(run, Err(eclipse_core::Error::Cancelled)),
        "a cancelled run reports a failure: {run:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the run kept waiting for a model that will never answer"
    );

    // The socket: the server reads again and sees end-of-file. Without that, the model keeps working
    // for as long as it likes, and "cancelled" only describes the transcript.
    for _ in 0..200 {
        if closed.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        closed.load(Ordering::SeqCst),
        "the connection to the model was left open after the cancel"
    );
}

/// A model that writes one file and then answers, which is the shortest way to reach the verify
/// gate: the gate only runs for a turn that ends having written into the workspace.
struct WritesThenAnswers {
    replies: Mutex<Vec<Message>>,
}

#[async_trait::async_trait]
impl ChatProvider for WritesThenAnswers {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> eclipse_core::Result<Message> {
        self.replies
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| eclipse_core::Error::provider("script exhausted"))
    }
}

/// Lets every call through except the verify gate's own card, which it answers by never answering:
/// the shape of a person who walked away from an `ask`.
struct WalksAwayFromTheCard {
    reached: Arc<Notify>,
}

#[async_trait::async_trait]
impl Approver for WalksAwayFromTheCard {
    async fn decide(&self, call: &Pending) -> Decision {
        if call.tool != "shell" {
            return Decision::Allow;
        }
        self.reached.notify_one();
        std::future::pending::<Decision>().await
    }
}

/// `#1422`: the gate runs a shell command the model did not type, and with `tools.shell = ask` that
/// is a card nobody may be sitting in front of. Every other long hold in the loop answers the cancel
/// flag; this one did not, so Stop left the run parked in an approval it could not reach — and the
/// same was true of a slow recipe. The run has to end where the person pointed.
#[tokio::test]
async fn cancelling_a_run_does_not_wait_out_the_verify_gate() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".eclipse")).unwrap();
    // A recipe that was *already* there: a recipe this run wrote would not be run at all, and the
    // gate would have nothing to wait on.
    std::fs::write(
        ws.join(".eclipse/environment.json"),
        r#"{"version":1,"recipe":{"name":"fixture","build":["true"],"test":["true"]}}"#,
    )
    .unwrap();
    let reply = Message {
        role: eclipse_core::message::Role::Assistant,
        content: Some("done".into()),
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "write_file".into(),
                arguments: r#"{"path":"notes.md","content":"x"}"#.into(),
            },
        }],
        ..Message::assistant("")
    };
    let agent = Agent::new(
        Arc::new(WritesThenAnswers {
            replies: Mutex::new(vec![Message::assistant("done"), reply]),
        }),
        Arc::new(ToolRegistry::from_config(
            &ToolsConfig {
                write_file: eclipse_core::config::Policy::Allow,
                ..ToolsConfig::default()
            },
            ws.clone(),
        )),
        SessionStore::new(dir.path().join("sessions")),
        "sys".into(),
        6,
    )
    .with_judgement(false, std::time::Duration::from_secs(5))
    .with_verify_gate(eclipse_core::verify_gate::Gate::Warn, ws.clone());

    let cancel = Cancel::new();
    let flag = cancel.clone();
    let approver = WalksAwayFromTheCard {
        reached: Arc::new(Notify::new()),
    };
    let reached = Arc::clone(&approver.reached);
    let canceller = tokio::spawn(async move {
        reached.notified().await;
        flag.cancel();
    });

    let started = std::time::Instant::now();
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        agent.run_cancellable(None, "write the notes", &approver, &|_| {}, &cancel),
    )
    .await
    .expect("the run ended at the cancel, not inside the gate");
    canceller.abort();
    assert!(
        matches!(ended, Err(eclipse_core::Error::Cancelled)),
        "a cancelled run reports a failure: {ended:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the run waited out a card nobody was going to answer"
    );
}
