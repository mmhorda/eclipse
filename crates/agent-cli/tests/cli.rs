use std::process::{Command, Output};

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
