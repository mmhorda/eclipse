use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn run(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rust-agent"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn config_init_then_sessions_list_in_fresh_home() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["config", "init"]);
    assert!(out.status.success(), "{out:?}");
    let cfg = home.path().join(".config/rust-agent/config.toml");
    assert!(cfg.exists());

    let again = run(home.path(), &["config", "init"]);
    assert!(!again.status.success());
    assert!(run(home.path(), &["config", "init", "--force"])
        .status
        .success());

    let list = run(home.path(), &["sessions", "list"]);
    assert!(list.status.success());
    assert!(stdout(&list).contains("no sessions"));
}

#[test]
fn config_init_stores_a_random_dashboard_token_and_never_prints_it() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join(".config/rust-agent/config.toml");
    let token_of = || {
        let text = std::fs::read_to_string(&cfg).unwrap();
        let line = text
            .lines()
            .find(|l| l.starts_with("auth_token"))
            .expect("auth_token written");
        line.split('"').nth(1).unwrap().to_string()
    };

    let out = run(home.path(), &["config", "init"]);
    assert!(out.status.success(), "{out:?}");
    let first = token_of();
    assert_eq!(first.len(), 64);
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(cfg.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    let shown = run(home.path(), &["config", "show"]);
    assert!(shown.status.success(), "{shown:?}");
    for o in [&out, &shown] {
        for stream in [&o.stdout, &o.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains(&first));
        }
    }

    let forced = run(home.path(), &["config", "init", "--force"]);
    assert!(forced.status.success());
    let second = token_of();
    assert_ne!(first, second);
    for stream in [&forced.stdout, &forced.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(&second));
    }
}

#[test]
fn sessions_list_shows_stored_sessions() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".local/state/rust-agent/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("abc.jsonl"),
        "{\"ts\":0,\"message\":{\"role\":\"user\",\"content\":\"hello there\"}}\n",
    )
    .unwrap();
    let out = stdout(&run(home.path(), &["sessions", "list"]));
    assert!(out.contains("abc") && out.contains("hello there"), "{out}");
    let shown = stdout(&run(home.path(), &["sessions", "show", "abc"]));
    assert!(shown.contains("user: hello there"), "{shown}");
}

#[test]
fn run_without_provider_config_fails_helpfully() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["run", "hi"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("base_url"));
}

/// The CLI must print streamed text as it arrives, not after the reply is complete:
/// the mock server withholds the end of the stream until the first words showed up.
#[test]
fn run_prints_streamed_reply_incrementally() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (release, released) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut req = Vec::new();
        let mut chunk = [0u8; 4096];
        while !String::from_utf8_lossy(&req).contains("\"stream\":true") {
            let n = s.read(&mut chunk).unwrap();
            assert!(n > 0, "client closed before sending a streaming request");
            req.extend_from_slice(&chunk[..n]);
        }
        s.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        )
        .unwrap();
        s.write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n")
            .unwrap();
        s.flush().unwrap();
        let _ = released.recv_timeout(Duration::from_secs(10));
        s.write_all(
            b"data: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
        .unwrap();
    });

    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-agent"))
        .args(["run", "hi"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("RUST_AGENT_BASE_URL", &base)
        .env("RUST_AGENT_MODEL", "m")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("Hello") {
        let part = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first streamed words were not printed while the reply was still running");
        seen.extend(part);
    }
    release.send(()).unwrap();
    let status = child.wait().unwrap();
    reader.join().unwrap();
    server.join().unwrap();
    for part in rx.try_iter() {
        seen.extend(part);
    }
    assert!(status.success());
    assert_eq!(String::from_utf8_lossy(&seen), "Hello world\n");
}
