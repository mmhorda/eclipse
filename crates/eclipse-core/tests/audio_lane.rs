//! End-to-end tests for issue #648 (the `[audio]` lane):
//! - Load-time privacy gate (`allow_cloud = false` refuses cloud audio routes at config load,
//!   while a local route loads with no flag).
//! - Real `.wav` and `.m4a` files on disk go through `transcribe`, a loopback stub records the raw
//!   multipart body, the turn model answers from the transcript, and reopening the session from
//!   `SessionStore` shows the persisted labelled transcript (file + model, never "I heard").
//! - `doctor::check` reports healthy audio routes and flags chat-endpoint misconfigurations.

use eclipse_core::audio::{silent_wav_one_second, AudioRoute};
use eclipse_core::config::Config;
use eclipse_core::message::Role;
use eclipse_core::runtime::Agent;
use eclipse_core::session::SessionStore;
use eclipse_core::tools::AllowAll;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Build a minimal valid M4A (`ftyp` + `moov`/`mvhd` + `mdat`) container with the given duration
/// in seconds.
fn make_m4a(duration_secs: u32) -> Vec<u8> {
    let mut ftyp = Vec::new();
    ftyp.extend_from_slice(&20u32.to_be_bytes());
    ftyp.extend_from_slice(b"ftypM4A \x00\x00\x00\x00M4A ");

    let mut mvhd = vec![0u8; 108];
    mvhd[0..4].copy_from_slice(&108u32.to_be_bytes());
    mvhd[4..8].copy_from_slice(b"mvhd");
    let timescale: u32 = 1000;
    let duration: u32 = duration_secs.saturating_mul(timescale);
    mvhd[20..24].copy_from_slice(&timescale.to_be_bytes());
    mvhd[24..28].copy_from_slice(&duration.to_be_bytes());

    let moov_size = (8 + mvhd.len()) as u32;
    let mut moov = Vec::with_capacity(moov_size as usize);
    moov.extend_from_slice(&moov_size.to_be_bytes());
    moov.extend_from_slice(b"moov");
    moov.extend_from_slice(&mvhd);

    let mut mdat = Vec::new();
    mdat.extend_from_slice(&16u32.to_be_bytes());
    mdat.extend_from_slice(b"mdat");
    mdat.extend_from_slice(b"M4AAUDIO");

    let mut out = Vec::with_capacity(ftyp.len() + moov.len() + mdat.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out.extend_from_slice(&mdat);
    out
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut content_len: Option<usize> = None;
    let mut header_end: Option<usize> = None;
    loop {
        let n = stream.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none() {
            if let Some(idx) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(idx + 4);
                let headers = String::from_utf8_lossy(&raw[..idx]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().ok();
                        }
                    }
                }
            }
        }
        if let (Some(hend), Some(clen)) = (header_end, content_len) {
            if raw.len() >= hend + clen {
                break;
            }
        }
    }
    raw
}

#[test]
fn a_cloud_transcription_route_is_refused_at_config_load_unless_allow_cloud_is_true() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");

    // Cloud route without allow_cloud -> refused AT CONFIG LOAD naming `[audio] allow_cloud`.
    let cloud_denied = r#"
[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"

[[provider.route]]
name = "cloud-stt"
base_url = "https://api.openai.com/v1"
model = "whisper-1"

[audio]
transcribe = "cloud-stt"
"#;
    std::fs::write(&cfg_path, cloud_denied).unwrap();
    let no_env = |_: &str| None;
    let err = Config::load_with(Some(&cfg_path), &no_env)
        .unwrap_err()
        .to_string();
    assert!(err.contains("allow_cloud = true"), "{err}");
    assert!(
        err.contains("audio.transcribe") || err.contains("[audio] transcribe"),
        "{err}"
    );

    // Same cloud route with allow_cloud = true -> loads cleanly.
    let cloud_allowed = format!("{cloud_denied}allow_cloud = true\n");
    std::fs::write(&cfg_path, cloud_allowed).unwrap();
    let cfg = Config::load_with(Some(&cfg_path), &no_env).expect("loads when allow_cloud = true");
    assert_eq!(cfg.audio.transcribe, "cloud-stt");
    assert!(cfg.audio.allow_cloud);

    // Local route needs no allow_cloud flag.
    let local_ok = r#"
[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"

[[provider.route]]
name = "aux-audio"
base_url = "http://127.0.0.1:18001/v1"
model = "whisper-large-v3"

[audio]
transcribe = "aux-audio"
"#;
    std::fs::write(&cfg_path, local_ok).unwrap();
    let cfg = Config::load_with(Some(&cfg_path), &no_env).expect("local route needs no flag");
    assert!(!cfg.audio.allow_cloud);
    let route = AudioRoute::transcribe_from(&cfg).expect("resolved audio route");
    assert_eq!(route.model, "whisper-large-v3");
}

#[tokio::test]
async fn wav_and_m4a_transcribe_end_to_end_and_persist_labelled_messages_in_the_session_store() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let wav_bytes = silent_wav_one_second();
    let m4a_bytes = make_m4a(4);
    std::fs::write(ws.path().join("clip.wav"), &wav_bytes).unwrap();
    std::fs::write(ws.path().join("memo.m4a"), &m4a_bytes).unwrap();

    // Stub STT server: records every raw multipart body and returns a distinct transcript per file.
    let stt_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stt_base = format!("http://{}/v1", stt_listener.local_addr().unwrap());
    let recorded_stt: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_stt_bg = Arc::clone(&recorded_stt);
    tokio::spawn(async move {
        for reply in [
            r#"{"text":"deploy at 0900 sharp"}"#,
            r#"{"text":"bring the blue cable"}"#,
        ] {
            let (mut s, _) = stt_listener.accept().await.unwrap();
            let raw = read_http_request(&mut s).await;
            recorded_stt_bg.lock().unwrap().push(raw);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    // Stub chat model: calls `transcribe` for clip.wav, then memo.m4a, then answers from both.
    let llm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_base = format!("http://{}/v1", llm_listener.local_addr().unwrap());
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_prompts_bg = Arc::clone(&seen_prompts);
    tokio::spawn(async move {
        let replies = [
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "transcribe",
                                "arguments": r#"{"path":"clip.wav"}"#
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_2",
                            "type": "function",
                            "function": {
                                "name": "transcribe",
                                "arguments": r#"{"path":"memo.m4a"}"#
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "The transcripts say to deploy at 0900 sharp and bring the blue cable."
                    },
                    "finish_reason": "stop"
                }]
            }),
        ];
        let mut idx = 0usize;
        while idx < replies.len() {
            let (mut s, _) = llm_listener.accept().await.unwrap();
            let raw = read_http_request(&mut s).await;
            let head = String::from_utf8_lossy(&raw);
            if !head.starts_with("POST ") {
                let resp =
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                let _ = s.write_all(resp.as_bytes()).await;
                continue;
            }
            // Ignore any non-turn auxiliary POST (e.g. session naming) that carries no tools.
            if !head.contains("\"transcribe\"") {
                let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                continue;
            }
            seen_prompts_bg.lock().unwrap().push(head.into_owned());
            let body = replies[idx].to_string();
            idx += 1;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let cfg_path = home.path().join("config.toml");
    let cfg_text = format!(
        r#"
[provider]
base_url = "{llm_base}"
model = "turn-model"
stream = false

[[provider.route]]
name = "aux-audio"
base_url = "{stt_base}"
model = "whisper-large-v3"

[audio]
transcribe = "aux-audio"

[sessions]
autotitle = false

[tools]
workspace_root = "{}"
"#,
        ws.path().display()
    );
    std::fs::write(&cfg_path, cfg_text).unwrap();

    let home_str = home.path().display().to_string();
    let env = |k: &str| {
        if k == "ECLIPSE_HOME" {
            Some(home_str.clone())
        } else {
            None
        }
    };
    let cfg = Config::load_with(Some(&cfg_path), &env).expect("config loads");
    let agent = Agent::from_config_with_env(&cfg, &env).expect("agent builds");

    let session_id = "audio-lane-test";
    let result = agent
        .run(
            Some(session_id),
            "What do clip.wav and memo.m4a say?",
            &AllowAll,
            &|_| {},
        )
        .await
        .expect("turn succeeds");
    assert!(result.reply.contains("0900 sharp"), "{}", result.reply);
    assert!(result.reply.contains("blue cable"), "{}", result.reply);

    // `#1900`: assert what the *model was handed*, not what the stub echoed back — the fixture
    // wrote `replies[idx]` itself, so the reply assertion would pass even if both transcript blocks
    // had been dropped or mislabelled before the request. The store assertions below check what was
    // persisted; this checks what the turn carried.
    let prompts = seen_prompts.lock().unwrap().clone();
    for file in ["clip.wav", "memo.m4a"] {
        assert!(
            prompts
                .iter()
                .any(|prompt| prompt.contains(&format!("transcript of {file}"))
                    && prompt.contains("whisper-large-v3")),
            "no request carried the labelled transcript of {file}: {prompts:?}"
        );
    }

    // 1. Assert on the stub's recorded raw multipart bodies for both .wav and .m4a.
    let store = SessionStore::new(cfg.sessions_dir(&env).unwrap());
    let reloaded = store.load(session_id).expect("reopen session from store");
    let tool_texts: Vec<String> = reloaded
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| m.content.clone())
        .collect();
    let stt_reqs = recorded_stt.lock().unwrap();
    assert_eq!(
        stt_reqs.len(),
        2,
        "both files uploaded; tool_texts={tool_texts:?}"
    );
    assert!(String::from_utf8_lossy(&stt_reqs[0]).contains("filename=\"clip.wav\""));
    assert!(stt_reqs[0]
        .windows(wav_bytes.len())
        .any(|w| w == wav_bytes.as_slice()));
    assert!(String::from_utf8_lossy(&stt_reqs[1]).contains("filename=\"memo.m4a\""));
    assert!(stt_reqs[1]
        .windows(m4a_bytes.len())
        .any(|w| w == m4a_bytes.as_slice()));

    // 2. Assert on the reopened SessionStore (not on screen output) that both transcripts were
    // persisted as messages, labelled with file and model, and never claim "I heard".
    assert_eq!(tool_texts.len(), 2, "{tool_texts:?}");
    assert!(
        tool_texts[0].contains("transcript of clip.wav, written by whisper-large-v3")
            && tool_texts[0].contains("deploy at 0900 sharp"),
        "{}",
        tool_texts[0]
    );
    assert!(
        tool_texts[1].contains("transcript of memo.m4a, written by whisper-large-v3")
            && tool_texts[1].contains("bring the blue cable"),
        "{}",
        tool_texts[1]
    );
    for t in &tool_texts {
        assert!(!t.to_ascii_lowercase().contains("i heard"), "{t}");
    }
}

#[test]
fn doctor_check_reports_audio_route_status_and_flags_chat_endpoints() {
    let home = tempfile::tempdir().unwrap();
    let cfg_path = home.path().join("config.toml");
    let home_str = home.path().display().to_string();
    let env = |k: &str| {
        if k == "ECLIPSE_HOME" {
            Some(home_str.clone())
        } else {
            None
        }
    };

    // Valid dedicated route -> doctor ok finding in "audio".
    let good = r#"
[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"

[[provider.route]]
name = "aux-audio"
base_url = "http://127.0.0.1:18001/v1"
model = "whisper-large-v3"

[audio]
transcribe = "aux-audio"
"#;
    std::fs::write(&cfg_path, good).unwrap();
    let cfg = Config::load_with(Some(&cfg_path), &env).unwrap();
    let findings = eclipse_core::doctor::check(&cfg, &env);
    let audio_findings: Vec<_> = findings.iter().filter(|f| f.area == "audio").collect();
    assert_eq!(audio_findings.len(), 1, "{audio_findings:?}");
    assert_eq!(audio_findings[0].level, eclipse_core::doctor::Level::Ok);

    // Pointed at the default chat route -> doctor warns in "audio".
    let mispointed = r#"
[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"

[audio]
transcribe = "default"
"#;
    std::fs::write(&cfg_path, mispointed).unwrap();
    let cfg = Config::load_with(Some(&cfg_path), &env).unwrap();
    let findings = eclipse_core::doctor::check(&cfg, &env);
    let audio_findings: Vec<_> = findings.iter().filter(|f| f.area == "audio").collect();
    assert_eq!(audio_findings.len(), 1, "{audio_findings:?}");
    assert_eq!(audio_findings[0].level, eclipse_core::doctor::Level::Warn);
}
