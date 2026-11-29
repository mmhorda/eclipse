//! What cancelling a run actually stops.
//!
//! A run's *state* is already right when the flag is set: it stops at its next checkpoint, and
//! nothing half-written is recorded. This file is about the *work* — the model request that is in
//! flight, and the child agent a `delegate` call started. Both have to stop, or "cancelled" means the
//! transcript says so while the machine keeps going.
//!
//! The provider side can only be proven one way: the client has to hang up. A server that ignores a
//! closed socket and keeps generating is beyond a client's reach, and the honest thing is to know
//! which half is ours.

use eclipse_core::cancel::Cancel;
use eclipse_core::config::Config;
use eclipse_core::tools::AllowAll;
use eclipse_core::Agent;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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
    let (cfg, _env) = config_at(&base);
    let agent = Agent::from_config(&cfg).expect("agent builds");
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
    assert!(
        format!("{run:?}").contains("Cancel") || run.is_err(),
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
