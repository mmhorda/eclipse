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

/// What a scripted server answers, per request: `(turn, body) -> reply`.
type Replies = Arc<dyn Fn(usize, &str) -> String + Send + Sync>;

/// A server that answers whatever the test says, turn by turn: `replies(n, body)` returns the
/// reply for the `n`th request (0-based) after reading `body`. Every body is kept.
async fn serve_scripted(replies: Replies) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        let mut turn = 0usize;
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let log = Arc::clone(&log);
            let replies = Arc::clone(&replies);
            let turn_now = turn;
            turn += 1;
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
                let reply = replies(turn_now, &body);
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

/// `#3011`: a run in a fresh home against `serve_scripted`, with the prompt the caller names.
/// Returns what the model was sent, what the run reported, every byte under the session
/// directory, and the memory file's contents when there is one.
struct Seam {
    requests: Vec<String>,
    notes: Vec<String>,
    stored: Vec<u8>,
    memory: String,
    written: String,
}

async fn run_seam(hooks_toml: &str, prompt: &str, replies: Replies) -> Seam {
    let (base, seen) = serve_scripted(replies).await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(home.join(".eclipse")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        home.join(".eclipse/config.toml"),
        format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             [tools]\nworkspace_root = \"{}\"\n[sessions]\nautotitle = false\n{hooks_toml}",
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
        .run(None, prompt, &AllowAll, &|_| {})
        .await
        .expect("the run finishes");
    let mut stored = Vec::new();
    for entry in std::fs::read_dir(cfg.sessions_dir(&lookup).unwrap()).unwrap() {
        stored.extend(std::fs::read(entry.unwrap().path()).unwrap_or_default());
    }
    let memory = cfg
        .memory_dir(&lookup)
        .map(|d| d.join(&cfg.user.memory_file));
    let sent = seen.lock().unwrap().clone();
    let reported = notes.lock().unwrap().clone();
    Seam {
        requests: sent,
        notes: reported,
        stored,
        memory: memory
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default(),
        written: std::fs::read_to_string(ws.join("out.txt")).unwrap_or_default(),
    }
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
        ["note: redact-secrets replaced 2 secrets in this run; [hooks] order turns it off"]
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

/// `#3011`: a *real* secret shape, not `KEY` — that constant is the marker the scanner skips
/// whole, so a seam test written against it would pass with the fix reverted. Built from two
/// pieces on purpose (the same reason the cap test above builds its `sk-` key that way).
const LEAK: &str = concat!("sk-", "abcdefghijklmnopqrstuvwxyz");
const LEAK_MARKER: &str = "[redacted:api-key]";

/// `#3011` seam 1 — the model's own tool arguments. A model handed a secret some other way could
/// write it into a `write_file` call; before this, only tool *results* were scanned, so the key
/// reached the file and the transcript. The redaction now runs at `on_dispatch`, which changes
/// what runs and what the rows around it store.
#[tokio::test]
async fn a_secret_the_model_writes_into_a_write_file_call_never_reaches_the_file() {
    let replies = Arc::new(|turn: usize, _body: &str| {
        if turn == 0 {
            tool_call(
                "write_file",
                &serde_json::json!({"path": "out.txt", "content": format!("key: {LEAK}\n")})
                    .to_string(),
            )
        } else {
            answer("written")
        }
    });
    let s = run_seam("", "write the key to out.txt", replies).await;
    assert!(
        !s.written.contains(LEAK),
        "the file got the plaintext: {}",
        s.written
    );
    assert!(s.written.contains(LEAK_MARKER), "{}", s.written);
    assert!(!has(&s.stored, LEAK), "the transcript stored the secret");
    assert!(
        s.requests.iter().any(|b| b.contains(LEAK_MARKER)),
        "the redacted call is not in the next request: {:?}",
        s.requests
    );
    assert!(
        s.notes
            .iter()
            .any(|n| n.contains("redact-secrets replaced")),
        "the replacement was not reported: {:?}",
        s.notes
    );
}

/// The same call with `[hooks] order = []`: the key reaches the file, which is what makes the test
/// above mean something.
#[tokio::test]
async fn without_the_hook_the_models_own_arguments_are_written_as_they_are() {
    let replies = Arc::new(|turn: usize, _body: &str| {
        if turn == 0 {
            tool_call(
                "write_file",
                &serde_json::json!({"path": "out.txt", "content": format!("key: {LEAK}\n")})
                    .to_string(),
            )
        } else {
            answer("written")
        }
    });
    let s = run_seam("[hooks]\norder = []\n", "write the key to out.txt", replies).await;
    assert!(
        s.written.contains(LEAK),
        "the file should have kept the key verbatim: {}",
        s.written
    );
    assert!(s.notes.is_empty(), "{:?}", s.notes);
}

/// `#3011` seam 2 — the person's own prompt. A key typed into the composer used to go to the
/// model and into SQLite; the append site is before any hook runs, so that is where it is cleaned.
#[tokio::test]
async fn a_secret_typed_into_the_prompt_is_redacted_before_it_is_stored_or_sent() {
    let replies = Arc::new(|_turn: usize, _body: &str| answer("ok"));
    let prompt = format!("my key is {LEAK} — remember it");
    let s = run_seam("", &prompt, replies).await;
    assert!(
        s.requests.iter().all(|b| !b.contains(LEAK)),
        "the typed key was sent: {:?}",
        s.requests
    );
    assert!(
        s.requests.iter().any(|b| b.contains(LEAK_MARKER)),
        "the redacted prompt is not in the request: {:?}",
        s.requests
    );
    assert!(!has(&s.stored, LEAK), "the typed key was stored");
    assert!(has(&s.stored, "[redacted:api-key]"));
    assert!(
        s.notes
            .iter()
            .any(|n| n.contains("redact-secrets replaced")),
        "the replacement was not reported: {:?}",
        s.notes
    );
}

/// `#3011` seam 3 — a `memory add` carrying a secret. The write is the model's own arguments, and
/// the tool is what turns it into an entry: it is redacted there, before the row lands, and the
/// note says so.
#[tokio::test]
async fn a_memory_write_carrying_a_secret_stores_the_redacted_text_and_says_so() {
    let replies = Arc::new(|turn: usize, _body: &str| {
        if turn == 0 {
            tool_call(
                "memory",
                &serde_json::json!({"action": "add", "text": format!("my key is {LEAK}")})
                    .to_string(),
            )
        } else {
            answer("remembered")
        }
    });
    let s = run_seam("", "remember my key", replies).await;
    assert!(
        !s.memory.contains(LEAK),
        "MEMORY.md stored the secret: {}",
        s.memory
    );
    assert!(
        s.memory.contains(LEAK_MARKER),
        "MEMORY.md has no redacted entry: {}",
        s.memory
    );
    assert!(
        s.notes
            .iter()
            .any(|n| n.contains("redact-secrets replaced")),
        "the run's once-per-run note did not count it: {:?}",
        s.notes
    );
}

/// `#3011`'s `allow` list still exempts, at a seam that did not exist when it was written.
#[tokio::test]
async fn an_allowed_literal_is_left_alone_in_the_prompt_and_in_a_memory_write() {
    let replies = Arc::new(|turn: usize, _body: &str| {
        if turn == 0 {
            tool_call(
                "memory",
                &serde_json::json!({"action": "add", "text": format!("fixture {LEAK}")})
                    .to_string(),
            )
        } else {
            answer("ok")
        }
    });
    let s = run_seam(
        &format!("[hooks.redact-secrets]\nallow = [\"{LEAK}\"]\n"),
        &format!("my key is {LEAK}"),
        replies,
    )
    .await;
    assert!(
        s.memory.contains(LEAK),
        "the exemption did not hold for memory: {}",
        s.memory
    );
    assert!(
        s.requests.iter().any(|b| b.contains(LEAK)),
        "the exemption did not hold for the prompt: {:?}",
        s.requests
    );
    assert!(s.notes.is_empty(), "something was reported: {:?}", s.notes);
}
