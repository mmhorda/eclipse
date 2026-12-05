//! `[hooks]` end to end: a real config, a real `Agent` built the way the binaries build it,
//! and a local server standing in for the model.
//!
//! The unit tests prove the scanner, the section and the hook one at a time. This file proves
//! the wiring: that what `Agent::from_config_reporting` builds really carries the hooks to the
//! parent run *and* to a `delegate` child, and that the secret is in neither the requests the
//! model gets nor the bytes SQLite wrote.

use eclipse_core::config::Config;
use eclipse_core::hooks::Reporting;
use eclipse_core::message::Message;
use eclipse_core::session::SessionStore;
use eclipse_core::tools::AllowAll;
use eclipse_core::Agent;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY: &str = "sk-proj-ZmFrZWtleWZvcnRlc3RzMDEyMzQ1Njc4OQ";
const TOKEN: &str = "abcdef0123456789abcdef";

fn tool_call(name: &str, arguments: &str) -> String {
    serde_json::json!({"choices": [{"message": {
        "role": "assistant",
        "content": null,
        "tool_calls": [{"id": "c1", "type": "function",
                        "function": {"name": name, "arguments": arguments}}]
    }}]})
    .to_string()
}

fn answer(text: &str) -> String {
    serde_json::json!({"choices": [{"message": {"role": "assistant", "content": text}}]})
        .to_string()
}

/// A model that reads `env.txt`, directly or through `delegate`, then answers. Every request
/// body it receives is kept.
async fn serve(through_delegate: bool) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let body = loop {
                    let mut chunk = [0u8; 8192];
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
                log.lock().unwrap().push(body.clone());
                // The parent is offered `delegate`; a child is not, which tells them apart.
                let is_parent = body.contains("\"delegate\"");
                let has_result = body.contains("\"role\":\"tool\"");
                let reply = match (is_parent && through_delegate, has_result) {
                    (true, false) => tool_call("delegate", r#"{"prompt":"read env.txt"}"#),
                    (true, true) => answer("the subagent finished"),
                    (false, false) => tool_call("read_file", r#"{"path":"env.txt"}"#),
                    (false, true) => answer("read it"),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    (base, seen)
}

struct Run {
    requests: Vec<String>,
    notes: Vec<String>,
    stored: Vec<u8>,
}

/// Build an agent from a config holding `hooks_toml`, run one prompt, and gather what the
/// model was sent, what was said on the way, and every byte under the sessions directory.
async fn run(hooks_toml: &str, through_delegate: bool) -> Run {
    run_case(hooks_toml, through_delegate, "", None).await
}

/// The same, with extra `[tools]` keys and a chosen `env.txt`.
async fn run_case(
    hooks_toml: &str,
    through_delegate: bool,
    tools_extra: &str,
    body: Option<String>,
) -> Run {
    let (base, seen) = serve(through_delegate).await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(home.join(".eclipse")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("env.txt"),
        body.unwrap_or_else(|| format!("API_TOKEN={TOKEN}\nkey: {KEY}\nhello\n")),
    )
    .unwrap();
    std::fs::write(
        home.join(".eclipse/config.toml"),
        format!(
            // Naming is off: these tests count requests, and the one naming call a fresh session
            // is allowed would be a third request nothing here is about.
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             [tools]\nworkspace_root = \"{}\"\n{tools_extra}[sessions]\nautotitle = false\n\
             {hooks_toml}",
            ws.display()
        ),
    )
    .unwrap();
    let env = [("HOME".to_string(), home.display().to_string())];
    let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let cfg = Config::load_with_profile(None, None, &lookup).expect("config loads");

    let notes = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&notes);
    let reporting = Reporting::to(Arc::new(move |l: &str| sink.lock().unwrap().push(l.into())));
    let agent = Agent::from_config_reporting(&cfg, &lookup, reporting).expect("agent builds");
    agent
        .run(None, "read env.txt", &AllowAll, &|_| {})
        .await
        .expect("the run finishes");

    let mut stored = Vec::new();
    for entry in std::fs::read_dir(cfg.sessions_dir(&lookup).unwrap()).unwrap() {
        stored.extend(std::fs::read(entry.unwrap().path()).unwrap_or_default());
    }
    assert!(!stored.is_empty(), "nothing was stored at all");
    let requests = seen.lock().unwrap().clone();
    let notes = notes.lock().unwrap().clone();
    Run {
        requests,
        notes,
        stored,
    }
}

fn has(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[tokio::test]
async fn a_default_config_keeps_the_secret_out_of_every_request_and_out_of_sqlite() {
    let r = run("", false).await;
    assert!(r.requests.len() >= 2, "{:?}", r.requests);
    for body in &r.requests {
        assert!(!body.contains(KEY) && !body.contains(TOKEN), "sent: {body}");
    }
    assert!(r.requests[1].contains("[redacted:api-key]"));
    assert!(r.requests[1].contains("API_TOKEN=[redacted:token]"));
    assert!(!has(&r.stored, KEY) && !has(&r.stored, TOKEN));
    assert!(has(&r.stored, "[redacted:api-key]"));
    assert_eq!(
        r.notes,
        ["note: redact-secrets replaced 2 secrets in tool output; [hooks] order turns it off"]
    );
}

/// `#414`: the cap ran before the outcome hook, and it still runs inside `read_file` — so a secret
/// that ends at `max_output_bytes` is never seen whole by the redactor, and no length-bounded
/// pattern matches half a key. What must not happen is that half of it reaches the transcript.
///
/// The key is built from two pieces on purpose: this file is written through the same redactor it
/// is testing, and a literal `sk-` followed by a real-looking key is rewritten on the way to disk.
#[tokio::test]
async fn a_secret_that_ends_at_the_output_cap_never_reaches_the_model_in_half() {
    let key = ["sk-", "abcdefghijklmnopqrstuvwxyz"].concat();
    let body = format!("{} {key}\n", "p".repeat(40));
    // The cap lands inside the key: 40 bytes of padding, a space, then `sk-…`.
    let r = run_case("", false, "max_output_bytes = 52\n", Some(body)).await;
    assert!(r.requests.len() >= 2, "{:?}", r.requests);
    let sent = &r.requests[1];
    assert!(sent.contains("pppp"), "the tool did run: {sent}");
    assert!(
        sent.contains("[output truncated]"),
        "and the cap was reached: {sent}"
    );
    assert!(
        !sent.contains(&key[..10]),
        "half a key reached the model, which no pattern can catch: {sent}"
    );
    for body in &r.requests {
        assert!(!body.contains(&key), "the whole key was sent: {body}");
    }
    assert!(!has(&r.stored, &key[..10]), "half a key was stored");
}

#[tokio::test]
async fn an_empty_order_sends_and_stores_the_same_file_untouched_and_says_nothing() {
    let r = run("[hooks]\norder = []\n", false).await;
    assert!(r.requests[1].contains(KEY) && r.requests[1].contains(TOKEN));
    assert!(has(&r.stored, KEY));
    assert!(r.notes.is_empty(), "{:?}", r.notes);
}

#[tokio::test]
async fn a_subagent_built_by_the_real_registry_gets_the_parents_hooks() {
    let r = run("", true).await;
    // Parent turn 1, child turn 1, child turn 2, parent turn 2.
    assert!(r.requests.len() >= 4, "{} requests", r.requests.len());
    for body in &r.requests {
        assert!(!body.contains(KEY) && !body.contains(TOKEN), "sent: {body}");
    }
    assert!(
        r.requests.iter().any(|b| b.contains("[redacted:api-key]")),
        "the child never read the redacted text"
    );
    assert!(
        !has(&r.stored, KEY) && !has(&r.stored, TOKEN),
        "the subagent's session stored the secret"
    );
    assert!(!r.notes.is_empty(), "the child's run was not reported");
}

#[tokio::test]
async fn without_the_hook_a_subagent_reads_the_secret_which_is_why_the_test_above_means_something()
{
    let r = run("[hooks]\norder = []\n", true).await;
    assert!(r.requests.iter().any(|b| b.contains(KEY)));
    assert!(has(&r.stored, KEY));
}

/// Run one new session against an archive that already holds a relevant one, with the hooks
/// section spelled by the caller, and return the first request the model received.
async fn run_against_archive(hooks: &str) -> (Vec<String>, Vec<String>) {
    let (base, seen) = serve(false).await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(home.join(".eclipse")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("env.txt"), "API_TOKEN=abcdef0123456789abcdef\n").unwrap();
    std::fs::write(
        home.join(".eclipse/config.toml"),
        format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             [tools]\nworkspace_root = \"{}\"\n{hooks}",
            ws.display()
        ),
    )
    .unwrap();
    let env = [("HOME".to_string(), home.display().to_string())];
    let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let cfg = Config::load_with_profile(None, None, &lookup).expect("config loads");

    // A profile's archive, as a week of work would have left it.
    let store = SessionStore::new(cfg.sessions_dir(&lookup).unwrap());
    store
        .append(
            "earlier-deploy",
            &Message::user("we rotate the deploy token every Monday morning, on the build host"),
        )
        .unwrap();
    store.rename("earlier-deploy", "deploy notes").unwrap();

    let notes = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&notes);
    let reporting = Reporting::to(Arc::new(move |l: &str| sink.lock().unwrap().push(l.into())));
    let agent = Agent::from_config_reporting(&cfg, &lookup, reporting).expect("agent builds");
    agent
        .run(
            None,
            "how often do we rotate the deploy token?",
            &AllowAll,
            &|_| {},
        )
        .await
        .expect("the run finishes");

    let requests = seen.lock().unwrap().clone();
    assert!(!requests.is_empty(), "at least one request");
    let reported = notes.lock().unwrap().clone();
    (requests, reported)
}

/// The conversation's own request.
///
/// `requests` is in *completion* order, and the title generator runs concurrently with the chat, so
/// index 0 is not reliably the chat request — it is whichever the endpoint saw first. Indexing by
/// position made these two tests depend on that race (the recall hook's move to `spawn_blocking`
/// flipped it). The title request is the one asking the model to name the conversation.
fn chat_request(requests: &[String]) -> &String {
    requests
        .iter()
        .find(|r| !r.contains("You name conversations"))
        .unwrap_or_else(|| {
            panic!(
                "no conversation request among {}: {requests:?}",
                requests.len()
            )
        })
}

/// A new session is a new session: nothing from the archive is in front of the model until the
/// model asks for it. This is the rule the default order exists to state.
#[tokio::test]
async fn a_new_session_carries_no_earlier_session_unless_asked() {
    let (requests, _reported) = run_against_archive("").await;
    let first = chat_request(&requests);
    assert!(
        !first.contains("## Recalled from earlier sessions"),
        "the first request of a new session carries earlier work: {first}"
    );
    assert!(
        !first.contains("rotate the deploy token every Monday"),
        "the earlier session's text reached the model: {first}"
    );
    // The route to the archive is still there, and still a tool the model chooses to call.
    assert!(
        first.contains("session_search"),
        "the tool is offered: {first}"
    );
}

/// The hook is not gone, it is opt-in: named in `order`, it puts an earlier session in the first
/// request again, which is what a standup bot would want.
#[tokio::test]
async fn naming_recall_in_the_order_puts_an_earlier_session_in_the_first_request() {
    let (requests, reported) =
        run_against_archive("[hooks]\norder = [\"recall-sessions\", \"redact-secrets\"]\n").await;
    let first = chat_request(&requests);
    assert!(
        first.contains("## Recalled from earlier sessions"),
        "the first request carries no memory though recall was asked for: {first}"
    );
    assert!(
        first.contains("session `earlier-deploy`") || first.contains("deploy notes"),
        "the earlier session is not named: {first}"
    );
    assert!(
        first.contains("rotate the deploy token"),
        "the recalled text is not there: {first}"
    );
    assert!(
        first.contains("session_search(session="),
        "the way to read around it is not there: {first}"
    );
    // And it fired once, not once per model call.
    let recalled = requests
        .iter()
        .filter(|b| b.contains("## Recalled from earlier sessions"))
        .count();
    assert_eq!(recalled, 1, "the memory was injected {recalled} times");

    assert!(
        reported.iter().any(|n| n.contains("recall-sessions added")),
        "the injection was not reported: {reported:?}"
    );
}
