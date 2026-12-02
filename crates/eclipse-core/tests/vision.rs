//! Sight end to end: a real config, a real `Agent`, and real local servers (`#346`).
//!
//! Every claim here is asserted on the request bodies the servers actually received, not on what
//! the harness intended to send: "the turn model never saw the bytes" is a fact about a body, and a
//! note on stderr cannot establish it.

use eclipse_core::config::Config;
use eclipse_core::message::ImagePart;
use eclipse_core::tools::AllowAll;
use eclipse_core::Agent;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const REPLY: &str = r#"{"choices":[{"message":{"role":"assistant","content":"answered"}}]}"#;
const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==";

/// A server that appends each request body it is sent and answers with `REPLY`, unless the
/// responder says otherwise.
async fn spawn(
    answer: impl Fn(usize, &str) -> Option<(u16, String)> + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&bodies);
    let answer = Arc::new(answer);
    let count = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let seen = Arc::clone(&seen);
            let answer = Arc::clone(&answer);
            let n = count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let request = loop {
                    let mut chunk = [0u8; 4096];
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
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
                seen.lock().unwrap().push(request.clone());
                let (status, body) = match answer(n, &request) {
                    Some((status, body)) => (status, body),
                    None => (200, REPLY.to_string()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (base, bodies)
}

fn config(base: &str, extra: &str) -> Config {
    Config::from_toml_str(&format!(
        r#"
[provider]
base_url = "{base}"
model = "stub-stream"
api_key = "none"
[sessions]
autotitle = false
[context]
judge = false
{extra}
"#
    ))
    .unwrap()
}

/// A manifest that claims vision, for a route that describes pictures. Without one the planner
/// refuses to send a picture to it — which is decision 1 of `#346`: declared, never probed.
fn seeing_plugin(dir: &std::path::Path) {
    let manifest = dir.join(".eclipse/plugins/seeing");
    std::fs::create_dir_all(&manifest).unwrap();
    std::fs::write(
        manifest.join("plugin.toml"),
        "name = \"seeing\"\nversion = \"0.1.0\"\n\n[[provider_profile]]\nname = \"seeing\"\nvision = true\n",
    )
    .unwrap();
}

/// `[[provider.route]]` for the describing model, as text for a config.
fn sight_route(base: &str) -> String {
    format!(
        "[[provider.route]]\nname = \"sight\"\nbase_url = \"{base}\"\nmodel = \"sight-model\"\n\
         api_key = \"none\"\nprofile = \"seeing\"\n"
    )
}

fn temp_home() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".eclipse/memory")).unwrap();
    dir
}

fn env_of(dir: &std::path::Path) -> impl Fn(&str) -> Option<String> {
    let home = dir.display().to_string();
    move |k: &str| (k == "HOME").then(|| home.clone())
}

/// One run over a history whose last user message carries a picture: the attach and the question
/// are one message, so the turn is resumed on it rather than asking again.
async fn run_with_photo(cfg: &Config, home: &std::path::Path, question: &str) -> (Agent, String) {
    let env = env_of(home);
    let agent = Agent::from_config_with_env(cfg, &env).unwrap();
    let id = agent.store().new_id();
    let message = eclipse_core::message::Message::user(question).with_image(ImagePart::new(
        "shot.png",
        "image/png",
        PNG,
    ));
    agent.store().append(&id, &message).unwrap();
    let result = agent
        .run_with(
            Some(&id),
            "",
            &AllowAll,
            &|_| {},
            &eclipse_core::runtime::RunOptions {
                resume: true,
                ..Default::default()
            },
        )
        .await;
    let text = match result {
        Ok(run) => run.reply,
        Err(e) => format!("error: {e}"),
    };
    (agent, text)
}

/// `native` with a model whose manifest says it cannot see: the turn is refused before anything is
/// sent, and the sentence names the model.
#[tokio::test]
async fn native_refuses_before_the_turn_when_the_model_cannot_see() {
    let (base, bodies) = spawn(|_, _| None).await;
    let cfg = config(&base, "[vision]\nmode = \"native\"\n");
    let home = temp_home();
    let (_agent, text) = run_with_photo(&cfg, home.path(), "what is this?").await;
    assert!(text.contains("cannot see images"), "{text}");
    assert!(text.contains("stub-stream"), "names the model: {text}");
    assert!(
        bodies.lock().unwrap().is_empty(),
        "nothing was sent: {:?}",
        bodies.lock().unwrap()
    );
}

/// `text`: the describe route receives the picture, the turn's model receives a description and
/// never the bytes. Two servers, two bodies.
#[tokio::test]
async fn text_sends_the_picture_to_the_describe_route_and_words_to_the_turn() {
    let (sight_base, sight_bodies) = spawn(|_, _| {
        Some((
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"a red square with the word STOP"}}]}"#
                .to_string(),
        ))
    })
    .await;
    let (turn_base, turn_bodies) = spawn(|_, _| None).await;
    let home = temp_home();
    seeing_plugin(home.path());
    let cfg = config(
        &turn_base,
        &format!(
            "{}\n[plugins]\nenabled = [\"seeing\"]\n[vision]\nmode = \"text\"\nroute = \"sight\"\n",
            sight_route(&sight_base)
        ),
    );
    let (_agent, text) = run_with_photo(&cfg, home.path(), "what does the sign say?").await;
    assert!(!text.contains("error:"), "{text}");

    let sight = sight_bodies.lock().unwrap();
    assert_eq!(sight.len(), 1, "the describe route was asked once");
    assert!(sight[0].contains("image_url"), "it got the picture");
    assert!(
        sight[0].contains("what does the sign say?"),
        "and the question"
    );

    let turn = turn_bodies.lock().unwrap();
    assert_eq!(turn.len(), 1, "one turn request");
    let body = &turn[0];
    assert!(
        !body.contains("image_url"),
        "the turn model never saw it: {body}"
    );
    assert!(!body.contains("iVBORw0KGgo"), "not even the bytes");
    assert!(
        body.contains("a red square with the word STOP"),
        "the description arrived: {body}"
    );
    assert!(
        body.contains("described by `sight`") && body.contains("cannot see"),
        "and says where it came from: {body}"
    );
}

/// The description is written beside the picture, so the second turn does not pay for it again.
#[tokio::test]
async fn a_stored_description_is_not_asked_for_twice() {
    let (sight_base, sight_bodies) = spawn(|_, _| {
        Some((
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"a red square"}}]}"#
                .to_string(),
        ))
    })
    .await;
    let (turn_base, _turn_bodies) = spawn(|_, _| None).await;
    let home = temp_home();
    seeing_plugin(home.path());
    let cfg = config(
        &turn_base,
        &format!(
            "{}\n[plugins]\nenabled = [\"seeing\"]\n[vision]\nmode = \"text\"\nroute = \"sight\"\n",
            sight_route(&sight_base)
        ),
    );
    let env = env_of(home.path());
    let agent = Agent::from_config_with_env(&cfg, &env).unwrap();
    let id = agent.store().new_id();
    let message = eclipse_core::message::Message::user("what is this?").with_image(ImagePart::new(
        "shot.png",
        "image/png",
        PNG,
    ));
    agent.store().append(&id, &message).unwrap();
    for turn in 0..2 {
        let _ = agent
            .run_with(
                Some(&id),
                "and now?",
                &AllowAll,
                &|_| {},
                &eclipse_core::runtime::RunOptions {
                    resume: turn == 0,
                    ..Default::default()
                },
            )
            .await;
    }
    assert_eq!(
        sight_bodies.lock().unwrap().len(),
        1,
        "the picture was described once, not once per turn"
    );
}

/// `auto` with a model that declares vision: no describe call at all.
#[tokio::test]
async fn auto_does_not_call_the_describe_route_when_the_turn_model_can_see() {
    let (sight_base, sight_bodies) = spawn(|_, _| {
        Some((
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"unused"}}]}"#.to_string(),
        ))
    })
    .await;
    let (turn_base, turn_bodies) = spawn(|_, _| None).await;
    // The turn's own route is described by a manifest that claims vision.
    let dir = temp_home();
    seeing_plugin(dir.path());
    let cfg = Config::from_toml_str(&format!(
        r#"
[provider]
base_url = "{turn_base}"
model = "stub-stream"
api_key = "none"
profile = "seeing"
[sessions]
autotitle = false
[context]
judge = false
[plugins]
enabled = ["seeing"]
[[provider.route]]
name = "sight"
base_url = "{sight_base}"
model = "sight-model"
api_key = "none"
[vision]
mode = "auto"
route = "sight"
"#
    ))
    .unwrap();
    let (_agent, text) = run_with_photo(&cfg, dir.path(), "what is this?").await;
    assert!(!text.contains("error:"), "{text}");
    assert!(
        sight_bodies.lock().unwrap().is_empty(),
        "the describe route was never asked"
    );
    let turn = turn_bodies.lock().unwrap();
    assert_eq!(turn.len(), 1);
    assert!(
        turn[0].contains("image_url"),
        "the turn's own model got the picture: {}",
        turn[0]
    );
}

/// `auto` with a model that declares vision and a backend that then refuses the part: exactly one
/// second attempt, with the picture described.
#[tokio::test]
async fn a_backend_that_refuses_the_part_gets_one_described_retry() {
    let (sight_base, sight_bodies) = spawn(|_, _| {
        Some((
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"a red square"}}]}"#
                .to_string(),
        ))
    })
    .await;
    // The turn's server refuses the first body that carries an image, and answers afterwards.
    let (turn_base, turn_bodies) = spawn(|_, body| {
        if body.contains("image_url") {
            Some((
                400,
                r#"{"error":{"message":"this model does not support image_url content"}}"#
                    .to_string(),
            ))
        } else {
            None
        }
    })
    .await;
    let dir = temp_home();
    seeing_plugin(dir.path());
    let cfg = Config::from_toml_str(&format!(
        r#"
[provider]
base_url = "{turn_base}"
model = "stub-stream"
api_key = "none"
profile = "seeing"
max_retries = 0
[sessions]
autotitle = false
[context]
judge = false
[plugins]
enabled = ["seeing"]
[[provider.route]]
name = "sight"
base_url = "{sight_base}"
model = "sight-model"
api_key = "none"
profile = "seeing"
[vision]
mode = "auto"
route = "sight"
"#
    ))
    .unwrap();
    let (_agent, text) = run_with_photo(&cfg, dir.path(), "what is this?").await;
    assert!(
        !text.contains("error:"),
        "one answer, not a failure: {text}"
    );
    let turn = turn_bodies.lock().unwrap();
    assert_eq!(
        turn.len(),
        2,
        "two attempts, the second read as a description"
    );
    assert!(
        turn[0].contains("image_url"),
        "the first carried the picture"
    );
    assert!(!turn[1].contains("image_url"), "the second did not");
    assert_eq!(
        sight_bodies.lock().unwrap().len(),
        1,
        "and the picture was described once"
    );
}

/// `text` with a describe route off this machine, and the default `allow_cloud = false`: the turn
/// is refused before anything is sent. This goes through `Agent::from_config_with_env` — the
/// constructor the runtime uses — because a hand-built `Describe` proves nothing about whether the
/// call site remembers to ask where the route is (`#356`).
#[tokio::test]
async fn a_describe_route_off_this_machine_is_refused_before_the_turn() {
    let (turn_base, turn_bodies) = spawn(|_, _| None).await;
    let home = temp_home();
    seeing_plugin(home.path());
    let cfg = config(
        &turn_base,
        &format!(
            "{}\n[plugins]\nenabled = [\"seeing\"]\n[vision]\nmode = \"text\"\nroute = \"sight\"\n",
            // A public host name that never resolves: this test must fail on the privacy gate,
            // never because a request went out and timed out.
            sight_route("http://api.openai.invalid/v1")
        ),
    );
    let (_agent, text) = run_with_photo(&cfg, home.path(), "what is this?").await;
    assert!(text.contains("error:"), "the turn was refused: {text}");
    assert!(
        text.contains("allow_cloud = true") && text.contains("\"sight\""),
        "the privacy gate, naming the route: {text}"
    );
    assert!(
        !text.contains("cannot see images"),
        "the route declares vision, so the model is not the objection: {text}"
    );
    assert!(
        turn_bodies.lock().unwrap().is_empty(),
        "nothing left the machine: {:?}",
        turn_bodies.lock().unwrap()
    );
}

/// `auto`, a model whose manifest declares vision and a backend that then refuses the part, with the
/// describe route off this machine: the retry plans again instead of building a `Describe` by hand,
/// so the locality check applies to the fallback exactly as it does to a route chosen up front
/// (`#356`).
#[tokio::test]
async fn the_auto_fallback_does_not_route_a_refused_picture_to_a_remote_route() {
    let (turn_base, turn_bodies) = spawn(|_, body| {
        if body.contains("image_url") {
            Some((
                400,
                r#"{"error":{"message":"this model does not support image_url content"}}"#
                    .to_string(),
            ))
        } else {
            None
        }
    })
    .await;
    let dir = temp_home();
    seeing_plugin(dir.path());
    let cfg = Config::from_toml_str(&format!(
        r#"
[provider]
base_url = "{turn_base}"
model = "stub-stream"
api_key = "none"
profile = "seeing"
max_retries = 0
[sessions]
autotitle = false
[context]
judge = false
[plugins]
enabled = ["seeing"]
{}
[vision]
mode = "auto"
route = "sight"
"#,
        sight_route("http://api.openai.invalid/v1")
    ))
    .unwrap();
    let (_agent, text) = run_with_photo(&cfg, dir.path(), "what is this?").await;
    assert!(
        text.contains("allow_cloud = true") && text.contains("\"sight\""),
        "the fallback is gated too: {text}"
    );
    let turn = turn_bodies.lock().unwrap();
    assert_eq!(
        turn.len(),
        1,
        "one attempt, the one that carried the picture: {turn:?}"
    );
    assert!(turn[0].contains("image_url"), "and it did carry it");
}
