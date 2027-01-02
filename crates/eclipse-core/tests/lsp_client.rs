//! The client against a real process, spawned from `tests/fixtures/fake_lsp.py` (`#1621`).
//!
//! These are not unit tests of a parser: each one starts a child, speaks `Content-Length` framing
//! to it over a pipe, and asserts on what came back. A test that never spawned anything would not
//! have caught the failure this feature is most likely to ship — a client that handshakes and then
//! waits for a diagnostic nobody publishes.
//!
//! Every test that needs an interpreter says so and returns when there is no `python3`: skipped
//! tests print `skipped:` to stdout — but libtest captures that output for a passing test, so a
//! green run with no interpreter in it is only distinguishable with `--nocapture` (`#2672`).
//! CI has `python3`, so the tests really run there.

use eclipse_core::lsp::registry::{project_root, Registry};
use eclipse_core::lsp::{Client, Failure, LspConfig, Routed, ServerSpec, WaitMode};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py")
}

/// `python3` on `PATH`, absolute, or `None` — the same guard `attachments.rs` uses.
fn python() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("python3"))
        .find(|candidate| candidate.is_file())
}

fn skipped(test: &str) {
    // `#2672`: libtest captures a passing test's output, so the `eprintln!` this used to be said
    // nothing and a green run was indistinguishable from one that ran nothing. The notice goes to
    // stdout, read with `--nocapture` — the second variant the issue offers, chosen over a panic
    // because a box with no `python3` genuinely cannot run these and the gate must not go red for
    // that (CI has it, and runs them).
    println!(
        "skipped: {test} — no python3 on PATH, so no fake language server can be started; \
         run with `--nocapture` to see this line"
    );
}

/// A server spec that runs the fake with `mode`, and writes its trace to `trace`.
fn spec(name: &str, mode: &str, trace: &Path, ext: &str) -> ServerSpec {
    ServerSpec {
        name: name.to_string(),
        command: vec![
            python()
                .expect("a caller checked for python3")
                .to_string_lossy()
                .into_owned(),
            fixture().to_string_lossy().into_owned(),
            mode.to_string(),
            trace.to_string_lossy().into_owned(),
        ],
        extensions: vec![ext.to_string()],
        ..ServerSpec::default()
    }
}

/// Wait for one event to appear in the trace.
///
/// `notify` returns as soon as the message is queued; the writer task is what puts it on the pipe,
/// so a test that reads the file immediately is racing the client on purpose-built timing. Poll
/// instead of sleeping a fixed amount: the point of the assertion is the event, not the clock.
async fn wait_for_event(trace: &Path, event: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if trace_events(trace).iter().any(|seen| seen == event) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

fn trace_events(trace: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(trace) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            value
                .get("event")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

#[tokio::test]
async fn a_client_handshakes_and_reads_the_error_a_sync_earns() {
    let Some(_) = python() else {
        skipped("a_client_handshakes_and_reads_the_error_a_sync_earns");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let trace = tmp.path().join("trace.jsonl");
    let root = tmp.path();
    let file = root.join("main.rs");
    std::fs::write(&file, "fn main() {\n    let x = BROKEN;\n}\n").unwrap();

    let client = Client::spawn(&spec("fake", "answer", &trace, ".rs"), root)
        .await
        .expect("the fake server starts and answers initialize");
    assert!(client.is_alive());
    let after = client.seq(&file).await;
    client
        .sync(&file, "fn main() {\n    let x = BROKEN;\n}\n")
        .await;
    let publish = client
        .publish_after(&file, after, Duration::from_secs(5))
        .await
        .expect("the fake server publishes on a sync");
    assert_eq!(publish.items.len(), 1, "{:?}", publish.items);
    assert_eq!(
        publish.items[0].line, 1,
        "the line the edit is on, 0-indexed"
    );
    assert!(publish.items[0].is_error());
    assert!(
        publish.items[0].message.contains("cannot find value"),
        "{:?}",
        publish.items[0]
    );

    client.shutdown().await;
    let events = trace_events(&trace);
    assert!(events.contains(&"initialize".to_string()), "{events:?}");
    assert!(events.contains(&"initialized".to_string()), "{events:?}");
    assert!(events.contains(&"exit".to_string()), "{events:?}");
}

#[tokio::test]
async fn a_server_that_never_publishes_costs_only_the_budget_it_was_given() {
    let Some(_) = python() else {
        skipped("a_server_that_never_publishes_costs_only_the_budget_it_was_given");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let trace = tmp.path().join("trace.jsonl");
    let file = tmp.path().join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    let client = Client::spawn(&spec("fake", "never", &trace, ".rs"), tmp.path())
        .await
        .expect("the handshake works even though the server then goes quiet");
    let started = Instant::now();
    let publish = client
        .publish_after(&file, 0, Duration::from_millis(120))
        .await;
    let spent = started.elapsed();
    assert!(publish.is_none(), "silence is not a verdict");
    assert!(
        spent >= Duration::from_millis(110) && spent < Duration::from_secs(2),
        "the wait was bounded by the budget it was given, not by the server: {spent:?}"
    );
    assert!(client.is_alive(), "a quiet server is not a dead one");

    client.shutdown().await;
}

#[tokio::test]
async fn a_publish_that_misses_the_budget_is_there_for_the_next_check() {
    let Some(_) = python() else {
        skipped("a_publish_that_misses_the_budget_is_there_for_the_next_check");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let trace = tmp.path().join("trace.jsonl");
    let file = tmp.path().join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    // 150 ms is past the 80 ms inline budget on purpose: this is the deferred case.
    let client = Client::spawn(&spec("fake", "slow", &trace, ".rs"), tmp.path())
        .await
        .expect("spawn");
    let after = client.seq(&file).await;
    client.sync(&file, "fn main() { let x = BROKEN; }\n").await;
    let inline = client
        .publish_after(&file, after, Duration::from_millis(80))
        .await;
    assert!(
        inline.is_none(),
        "it answered past the budget, so the write saw nothing"
    );
    let deferred = client
        .publish_after(&file, after, Duration::from_secs(5))
        .await
        .expect("the verdict is still there when the next tool result is assembled");
    assert_eq!(deferred.items.len(), 1);

    client.shutdown().await;
}

#[tokio::test]
async fn a_multi_root_server_attaches_a_second_root_instead_of_spawning_twice() {
    let Some(_) = python() else {
        skipped("a_multi_root_server_attaches_a_second_root_instead_of_spawning_twice");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let trace = tmp.path().join("trace.jsonl");
    // Two sibling worktrees: each has its own `.git`, so each is a root of its own.
    let first = tmp.path().join("wt-one");
    let second = tmp.path().join("wt-two");
    for root in [&first, &second] {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join(".git"), "gitdir: elsewhere").unwrap();
    }

    let registry = Registry::new();
    let cfg = LspConfig {
        enabled: true,
        ..LspConfig::default()
    };
    let spec = spec("fake", "answer:multi", &trace, ".rs");
    let one = registry
        .client_for(&cfg, &spec, &first)
        .await
        .expect("spawn");
    let two = registry
        .client_for(&cfg, &spec, &second)
        .await
        .expect("attach");
    assert!(
        Arc::ptr_eq(&one, &two),
        "the second root must reach the same process"
    );
    assert_eq!(
        registry.clients().await.len(),
        2,
        "two roots are two registry keys"
    );
    assert!(
        registry
            .clients()
            .await
            .iter()
            .all(|(_, client)| Arc::ptr_eq(client, &one)),
        "two roots reached two processes"
    );
    assert_eq!(two.roots().await.len(), 2, "{:?}", two.roots().await);
    assert_eq!(project_root(&second.join("src/x.rs"), &second), second);

    assert!(
        wait_for_event(&trace, "attach").await,
        "the second root was never announced: {:?}",
        trace_events(&trace)
    );
    let events = trace_events(&trace);
    assert_eq!(
        events.iter().filter(|e| *e == "start").count(),
        1,
        "a second process was started: {events:?}"
    );

    registry.shutdown_all().await;
}

#[tokio::test]
async fn a_server_that_cannot_spawn_is_named_once_and_never_retried() {
    let Some(_) = python() else {
        skipped("a_server_that_cannot_spawn_is_named_once_and_never_retried");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let trace = tmp.path().join("trace.jsonl");
    let root = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".git"), "gitdir: elsewhere").unwrap();

    let registry = Registry::new();
    let cfg = LspConfig {
        enabled: true,
        ..LspConfig::default()
    };
    let spec = spec("fake", "broken", &trace, ".rs");
    let first = registry.client_for(&cfg, &spec, &root).await;
    let second = registry.client_for(&cfg, &spec, &root).await;

    match (&first, &second) {
        (Err(Failure::Broken { first: one, .. }), Err(Failure::Broken { first: two, .. })) => {
            assert!(*one, "the attempt that failed is the one that says so");
            assert!(
                !*two,
                "the rest of the session is silence, not a second sentence"
            );
        }
        other => panic!("expected two Broken failures, got {other:?}"),
    }
    assert_eq!(
        trace_events(&trace)
            .iter()
            .filter(|e| *e == "start")
            .count(),
        1,
        "a broken pair was retried"
    );
    let broken = registry.broken();
    assert_eq!(broken.len(), 1);
    assert!(broken[0].1.named, "the sentence was recorded as said");

    // A server that *starts* and never answers `initialize` is broken too, and costs one budget.
    let silent = registry
        .client_for(
            &cfg,
            &spec_named("silent", "silent-init", &trace, ".py"),
            &root,
        )
        .await;
    assert!(
        matches!(silent, Err(Failure::Broken { .. })),
        "a handshake that never answers is not a client: {silent:?}"
    );

    registry.shutdown_all().await;
}

/// Kill the process the trace says was started.
///
/// This is the crash the registry never noticed: the child is gone, and the client's reader sees a
/// closed pipe. `SIGKILL`, not `shutdown`, because the case that matters is the one where nothing
/// got a chance to say goodbye. The fixture records the pid it started as, which is the only handle
/// on the child a test has.
fn kill_the_child(trace: &Path) {
    let pid = std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value.get("event").and_then(serde_json::Value::as_str) == Some("start"))
        .and_then(|value| {
            value
                .pointer("/extra/pid")
                .and_then(serde_json::Value::as_i64)
        })
        .expect("the fixture traces the pid it started as");
    let killed = std::process::Command::new("kill")
        .arg("-9")
        .arg(pid.to_string())
        .status()
        .expect("`kill` is on PATH on every box that runs this gate");
    assert!(killed.success(), "the child would not die: {killed:?}");
}

/// `#1798`: `client_for` handed back the cached `Arc<Client>` without asking whether the server was
/// still running, so after it exited every later edit in that root wrote into a closed channel,
/// waited out its budget and read a silent `None` — the write verdict stopped for the session.
#[tokio::test]
async fn a_dead_server_is_replaced_by_the_next_edit() {
    let Some(_) = python() else {
        skipped("a_dead_server_is_replaced_by_the_next_edit");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let trace = tmp.path().join("trace.jsonl");
    let root = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".git"), "gitdir: elsewhere").unwrap();

    let registry = Registry::new();
    let cfg = LspConfig {
        enabled: true,
        ..LspConfig::default()
    };
    let spec = spec("fake", "answer", &trace, ".rs");

    let dead = registry
        .client_for(&cfg, &spec, &root)
        .await
        .expect("spawn");
    assert!(dead.is_alive());

    kill_the_child(&trace);
    let deadline = Instant::now() + Duration::from_secs(5);
    while dead.is_alive() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !dead.is_alive(),
        "the child was killed but the client still calls itself alive"
    );

    let alive = registry
        .client_for(&cfg, &spec, &root)
        .await
        .expect("the next edit re-spawns");
    assert!(alive.is_alive(), "the replacement is a running server");
    assert!(
        !Arc::ptr_eq(&alive, &dead),
        "the registry handed back the dead client, so the next edit writes into a closed channel"
    );
    assert_eq!(
        registry.clients().await.len(),
        1,
        "the dead key was left beside the replacement"
    );
    assert_eq!(
        trace_events(&trace)
            .iter()
            .filter(|e| *e == "start")
            .count(),
        2,
        "a second process was never started: {:?}",
        trace_events(&trace)
    );

    registry.shutdown_all().await;
}

/// A spec whose command differs from [`spec`] only in its mode and name.
fn spec_named(name: &str, mode: &str, trace: &Path, ext: &str) -> ServerSpec {
    let mut made = spec("placeholder", mode, trace, ext);
    made.name = name.to_string();
    made
}

#[tokio::test]
async fn lsp_off_by_default_spawns_no_process_and_starts_nothing() {
    let Some(_) = python() else {
        skipped("lsp_off_by_default_spawns_no_process_and_starts_nothing");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let trace = tmp.path().join("trace.jsonl");
    let root = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]").unwrap();
    let file = root.join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    // The shipped default, with a server declared that WOULD be spawned if the flag were on.
    let cfg = LspConfig {
        server: vec![spec("fake", "answer", &trace, ".rs")],
        ..LspConfig::default()
    };
    assert!(!cfg.enabled, "the shipped default is off");

    let registry = Registry::new();
    assert!(matches!(
        registry.client_for_edit(&cfg, &file, &root).await,
        Routed::Off
    ));
    assert!(
        !trace.exists(),
        "a disabled config started a process — `enabled = false` must be a complete no-op"
    );
    assert!(registry.clients().await.is_empty());

    // `wait_mode = "off"` with the feature enabled is the same silence.
    let muted = LspConfig {
        enabled: true,
        wait_mode: WaitMode::Off,
        server: vec![spec("fake", "answer", &trace, ".rs")],
        ..LspConfig::default()
    };
    assert!(matches!(
        registry.client_for_edit(&muted, &file, &root).await,
        Routed::Off
    ));
    assert!(!trace.exists(), "`wait_mode = \"off\"` started a process");

    // And a file no server claims is silence, not a failure.
    let md = root.join("README.md");
    std::fs::write(&md, "# hi\n").unwrap();
    let enabled = LspConfig {
        enabled: true,
        server: vec![spec("fake", "answer", &trace, ".rs")],
        ..LspConfig::default()
    };
    assert!(matches!(
        registry.client_for_edit(&enabled, &md, &root).await,
        Routed::Unclaimed { .. }
    ));
    assert!(!trace.exists(), "an unclaimed file started a process");
}

#[tokio::test]
async fn two_checks_of_one_path_never_overlap_and_two_paths_never_wait() {
    let registry = Arc::new(Registry::new());
    let inside = Arc::new(AtomicBool::new(false));
    let overlaps = Arc::new(AtomicUsize::new(0));
    let file = PathBuf::from("/w/one.rs");

    let one = {
        let registry = Arc::clone(&registry);
        let inside = Arc::clone(&inside);
        let overlaps = Arc::clone(&overlaps);
        let file = file.clone();
        tokio::spawn(async move {
            let _guard = registry.lock_path(&file).await;
            if inside.swap(true, Ordering::SeqCst) {
                overlaps.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            inside.store(false, Ordering::SeqCst);
        })
    };
    tokio::time::sleep(Duration::from_millis(5)).await;
    let two = {
        let registry = Arc::clone(&registry);
        let inside = Arc::clone(&inside);
        let overlaps = Arc::clone(&overlaps);
        let file = file.clone();
        tokio::spawn(async move {
            let _guard = registry.lock_path(&file).await;
            if inside.swap(true, Ordering::SeqCst) {
                overlaps.fetch_add(1, Ordering::SeqCst);
            }
            inside.store(false, Ordering::SeqCst);
        })
    };
    one.await.unwrap();
    two.await.unwrap();
    assert_eq!(
        overlaps.load(Ordering::SeqCst),
        0,
        "two checks of one document ran at once, so each satisfied the other's wait"
    );

    // A different path is never behind that guard.
    //
    // `#2674`: this half used to run *after* `one.await` and `two.await` had joined both holders,
    // so nothing held any lock and a registry with one global mutex passed it. A holder of
    // `/w/one.rs` is kept alive across the other two locks now, and the second lock has to be
    // taken while it is still held — bounded, so a registry that serialises everything fails
    // instead of hanging.
    //
    // `#2877`: the holder was given a fixed 20 ms to reach its lock, and a scheduler that delayed
    // the spawned task past it left this half proving nothing at all — both other paths were
    // locked before `/w/one.rs` was, so a registry with one global mutex passed it in silence.
    // The holder hands the test a permit the moment its guard is in hand; the timed block starts
    // on that signal and not on a clock.
    let holding = Arc::new(tokio::sync::Notify::new());
    let held = {
        let registry = Arc::clone(&registry);
        let file = file.clone();
        let holding = Arc::clone(&holding);
        tokio::spawn(async move {
            let _guard = registry.lock_path(&file).await;
            // `notify_one` and not `notify_waiters`: the permit is stored, so a test that has not
            // reached its `notified()` yet still learns the guard is held rather than waiting for
            // a second signal that never comes.
            holding.notify_one();
            tokio::time::sleep(Duration::from_millis(400)).await;
        })
    };
    holding.notified().await;
    let started = Instant::now();
    let took = tokio::time::timeout(Duration::from_millis(100), async {
        let _a = registry.lock_path(Path::new("/w/two.rs")).await;
        let _b = registry.lock_path(Path::new("/w/three.rs")).await;
    })
    .await;
    assert!(
        took.is_ok(),
        "a different path waited behind `/w/one.rs`'s guard: the locks are one, not one per path"
    );
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "and it was taken while the other path's guard was still held"
    );
    held.await.unwrap();
}
