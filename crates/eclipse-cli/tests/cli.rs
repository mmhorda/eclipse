use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

fn run(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_eclipse"))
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

/// `#2810`: an index entry may only name a `git:` repository, so a test that installs from an
/// index needs one. This makes a real repository holding `pdf-tools` at `version`, so the install
/// path exercised is the one production takes — a clone, not a directory copy.
#[cfg(unix)]
fn git_plugin_repo(dir: &std::path::Path, name: &str, version: &str) -> String {
    let repo = dir.join(format!("{name}-{version}"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("plugin.toml"),
        format!(
            "name = \"{name}\"\nversion = \"{version}\"\ndescription = \"Read PDFs\"\napi = 2\n"
        ),
    )
    .unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.email", "t@example.com"],
        vec!["config", "user.name", "t"],
        vec!["config", "commit.gpgsign", "false"],
        vec!["add", "-A"],
        vec!["commit", "-q", "-m", "plugin"],
    ] {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(&args)
            .output()
            .expect("git must run in tests");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }
    // `#3159`: `Index::parse` refuses local `git:/path` entries, so map a synthetic `https://`
    // remote to the local test repo directory via `$HOME/.gitconfig` (`insteadOf`) for offline
    // `git clone` in tests.
    let home = dir.parent().expect("plugins dir lives under temp HOME");
    std::fs::write(
        home.join(".gitconfig"),
        format!(
            "[url \"file://{}/\"]\n\tinsteadOf = https://plugins.example.invalid/\n",
            dir.display()
        ),
    )
    .unwrap();
    format!("git:https://plugins.example.invalid/{name}-{version}")
}

/// `#2713`: a plugin index — one JSON file at a URL, so a plugin can be found, versioned and
/// installed without already knowing its repository. Served from a loopback listener here, the
/// way the release tests serve a tarball.
#[cfg(unix)]
#[test]
fn a_plugin_index_is_read_searched_and_installed_by_name() {
    let index_json = r#"{
      "name": "acme",
      "plugins": [
        {
          "name": "pdf-tools",
          "title": "PDF tools",
          "description": "Read and split PDF files",
          "author": "Acme",
          "recommended": "1.2.0",
          "versions": [
            {"version": "1.1.0", "source": "PLACEHOLDER_A", "api": 2, "eclipse": ">=0.40"},
            {"version": "1.2.0", "source": "PLACEHOLDER_B", "api": 2, "eclipse": "PLACEHOLDER_ECLIPSE.x"}
          ]
        }
      ]
    }"#;
    let home = tempfile::tempdir().unwrap();
    // `#2810`: an index entry may only name a `git:` repository, so each version is a real repo and
    // the install path exercised is a clone rather than a directory copy.
    let plugins = home.path().join("src-plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    // The claim tracks this build's own minor, so a version bump does not turn a compatible
    // plugin into a refusal half-way through this test (`0.41.x` did, at 0.42.0).
    let minor = env!("CARGO_PKG_VERSION")
        .rsplit_once('.')
        .map(|(minor, _)| minor)
        .expect("a three-part version");
    let index_json = index_json
        .replace("PLACEHOLDER_ECLIPSE.x", &format!("{minor}.x"))
        .replace(
            "PLACEHOLDER_A",
            &git_plugin_repo(&plugins, "pdf-tools", "1.1.0"),
        )
        .replace(
            "PLACEHOLDER_B",
            &git_plugin_repo(&plugins, "pdf-tools", "1.2.0"),
        );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let _ = &buf[..n];
            let body = index_json.as_bytes();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(body);
        }
    });
    let url = format!("http://127.0.0.1:{port}/plugins.json");
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n[tools]\n",
    );

    // Add: the index is read, proved to parse and remembered with its document.
    let out = run(home.path(), &["plugins", "index", "add", &url]);
    assert!(out.status.success(), "{out:?}");
    let said = stdout(&out);
    assert!(said.contains("1 plugin(s)"), "{said}");
    assert!(
        said.contains("not a trust signal"),
        "the index is a pointer list, and every surface says so: {said}"
    );

    // List: the URL and what it listed.
    let listed = stdout(&run(home.path(), &["plugins", "index", "list"]));
    assert!(
        listed.contains(&url) && listed.contains("1 plugin(s)"),
        "{listed}"
    );

    // Search: by a word from the name, the description and the author.
    for query in ["pdf", "split", "acme"] {
        let hits = stdout(&run(home.path(), &["plugins", "search", query]));
        assert!(hits.contains("pdf-tools"), "search {query}: {hits}");
        assert!(hits.contains("1.2.0"), "the recommended version: {hits}");
    }
    let none = stdout(&run(
        home.path(),
        &["plugins", "search", "nothing-like-this"],
    ));
    assert!(none.contains("no plugin matches"), "{none}");

    // Install by name resolves to the recommended version's source and installs it.
    let out = run(home.path(), &["plugins", "install", "pdf-tools"]);
    assert!(out.status.success(), "{out:?}");
    let said = stdout(&out);
    assert!(
        said.contains("installed") && said.contains("pdf-tools"),
        "{said}"
    );
    assert!(said.contains("1.2.0"), "the recommended version: {said}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a trust signal"),
        "an install resolved from an index says its claims were not checked: {out:?}"
    );
    let installed = home.path().join(".eclipse/plugins/pdf-tools/plugin.toml");
    assert!(installed.exists(), "the plugin landed: {said}");
    assert!(
        std::fs::read_to_string(&installed)
            .unwrap()
            .contains("1.2.0"),
        "the recommended version was the one installed"
    );

    // A pin takes the version named, not the recommendation. `install` refuses to clobber a
    // directory it already wrote, so the first copy goes before the pinned one goes in.
    std::fs::remove_dir_all(home.path().join(".eclipse/plugins/pdf-tools")).unwrap();
    let out = run(home.path(), &["plugins", "install", "pdf-tools@1.1.0"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        std::fs::read_to_string(&installed)
            .unwrap()
            .contains("1.1.0"),
        "the pin was honoured: {}",
        stdout(&out)
    );

    // A version the index does not publish is refused by name, listing what it does publish.
    let bad = run(home.path(), &["plugins", "install", "pdf-tools@9.9.9"]);
    assert!(!bad.status.success(), "{bad:?}");
    let why = String::from_utf8_lossy(&bad.stderr).into_owned();
    assert!(why.contains("9.9.9") && why.contains("1.2.0"), "{why}");

    // The JSON surfaces keep stdout a bare payload, and say the same thing on stderr.
    let warn = "not a trust signal";
    let json_add = run(home.path(), &["plugins", "index", "add", &url, "--json"]);
    assert!(json_add.status.success(), "{json_add:?}");
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&json_add))
        .unwrap_or_else(|e| panic!("index add --json is not JSON ({e}): {json_add:?}"));
    assert_eq!(parsed["plugins"], 1, "{parsed}");
    assert!(
        String::from_utf8_lossy(&json_add.stderr).contains(warn),
        "index add --json warns on stderr: {json_add:?}"
    );

    let json_list = run(home.path(), &["plugins", "index", "list", "--json"]);
    assert!(json_list.status.success(), "{json_list:?}");
    let listed: serde_json::Value = serde_json::from_str(&stdout(&json_list))
        .unwrap_or_else(|e| panic!("index list --json is not JSON ({e}): {json_list:?}"));
    assert!(
        listed.is_array(),
        "index list --json stays a bare array: {listed}"
    );
    assert!(
        String::from_utf8_lossy(&json_list.stderr).contains(warn),
        "index list --json warns on stderr: {json_list:?}"
    );

    let json_search = run(home.path(), &["plugins", "search", "pdf", "--json"]);
    assert!(json_search.status.success(), "{json_search:?}");
    let hits: serde_json::Value = serde_json::from_str(&stdout(&json_search))
        .unwrap_or_else(|e| panic!("search --json is not JSON ({e}): {json_search:?}"));
    assert!(hits.is_array(), "search --json stays a bare array: {hits}");
    assert!(
        String::from_utf8_lossy(&json_search.stderr).contains(warn),
        "search --json warns on stderr: {json_search:?}"
    );

    // Remove: forget the index; the plugin already installed stays where it is.
    let out = run(home.path(), &["plugins", "index", "remove", &url]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        installed.exists(),
        "an installed plugin is not an index entry"
    );
    let gone = stdout(&run(home.path(), &["plugins", "index", "list"]));
    assert!(gone.contains("no index"), "{gone}");
}

/// `#2713`: a compatibility claim refuses rather than warning, and an unreadable range is a note —
/// a claim this build cannot parse is not a licence to refuse.
///
/// `#2858`: the name and this doc both promised the unreadable-range case and the body only ever
/// built one index, with `eclipse = ">=99.0"` — the refusal. An unreadable range is the other half
/// of the same rule: `satisfies` answers `None`, and the install goes ahead with a note saying so.
#[cfg(unix)]
#[test]
fn an_index_version_that_claims_another_eclipse_is_refused_and_an_unreadable_range_is_a_note() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("src");
    std::fs::create_dir_all(&plugins).unwrap();
    // `#2810`: the source has to be a `git:` repository now, so the refusal under test is the
    // compatibility claim and not the source shape.
    let src = git_plugin_repo(&plugins, "future", "1.0.0");
    // `#2858`: a second plugin whose claim this build cannot parse at all. `satisfies` reads
    // `>=`, `<`, `x`-suffixes and an exact version, so `not-a-range` is `None` — a note.
    let odd = git_plugin_repo(&plugins, "oddclaim", "1.0.0");
    let index_json = format!(
        r#"{{"plugins":[{{"name":"future","versions":[{{"version":"1.0.0","source":"{src}","eclipse":">=99.0"}}]}},{{"name":"oddclaim","versions":[{{"version":"1.0.0","source":"{odd}","eclipse":"not-a-range"}}]}}]}}"#
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let body = index_json.as_bytes();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(body);
        }
    });
    let url = format!("http://127.0.0.1:{port}/plugins.json");
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n[tools]\n",
    );
    let added = run(home.path(), &["plugins", "index", "add", &url]);
    assert!(added.status.success(), "{added:?}");

    let out = run(home.path(), &["plugins", "install", "future"]);
    assert!(!out.status.success(), "{out:?}");
    let why = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        why.contains(">=99.0") && why.contains("refuses"),
        "a mismatch refuses rather than warning: {why}"
    );
    assert!(
        !home.path().join(".eclipse/plugins/future").exists(),
        "and nothing was installed"
    );

    // The unreadable range: installed anyway, with the note saying what it could not read.
    let out = run(home.path(), &["plugins", "install", "oddclaim"]);
    assert!(
        out.status.success(),
        "an unreadable range is a note, not a refusal: {out:?}"
    );
    let note = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        note.contains("not-a-range") && note.contains("cannot read"),
        "the note names the range it could not read: {note}"
    );
    assert!(
        home.path().join(".eclipse/plugins/oddclaim").exists(),
        "and the plugin is installed: {out:?}"
    );
}

/// `#2713`: a source that is a path or a git ref is never looked up in an index — the old two
/// forms keep working exactly as before, and a name no index knows says so.
#[cfg(unix)]
#[test]
fn a_path_or_a_git_ref_is_not_looked_up_in_an_index() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n[tools]\n",
    );
    let plugin = home.path().join("here");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "name = \"here\"\nversion = \"0.1.0\"\ndescription = \"x\"\napi = 2\n",
    )
    .unwrap();
    // With no index registered at all, a path still installs.
    let out = run(
        home.path(),
        &["plugins", "install", &plugin.display().to_string()],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(home
        .path()
        .join(".eclipse/plugins/here/plugin.toml")
        .exists());
}

#[test]
fn config_init_then_sessions_list_in_fresh_home() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["config", "init"]);
    assert!(out.status.success(), "{out:?}");
    let cfg = home.path().join(".eclipse/config.toml");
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
    let cfg = home.path().join(".eclipse/config.toml");
    let dotenv = home.path().join(".eclipse/.env");
    // The token is a secret, so it lives in .env; the config only refers to it.
    let token_of = || {
        std::fs::read_to_string(&dotenv)
            .unwrap()
            .lines()
            .find_map(|l| {
                l.strip_prefix("ECLIPSE_WEB_AUTH_TOKEN=")
                    .map(str::to_string)
            })
            .expect("the token is written to .env")
    };

    let out = run(home.path(), &["config", "init"]);
    assert!(out.status.success(), "{out:?}");
    let first = token_of();
    assert_eq!(first.len(), 64);
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(
        std::fs::read_to_string(&cfg)
            .unwrap()
            .contains("${ECLIPSE_WEB_AUTH_TOKEN:-}"),
        "the config refers to the variable rather than carrying the value, and gives it an \
         empty default so a missing .env is not a load error"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in [&cfg, &dotenv] {
            assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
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
    // `--force` replaces the config; it never touches .env, because that file holds the
    // user's secrets and consent to rewrite a config is not consent to lose them.
    assert_eq!(token_of(), first, "the secret survives --force");
    assert!(String::from_utf8_lossy(&forced.stdout).contains(".env"));
    for stream in [&forced.stdout, &forced.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(&first));
    }
}

#[test]
fn sessions_list_shows_stored_sessions() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse/state/sessions");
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
/// `config check` exists because a key nothing reads is invisible: `api_key` under `[web]` loaded
/// cleanly, sent no key, and cost an afternoon. It reports, it does not refuse — a profile overlay
/// may carry a key this build does not know yet — and `--strict` is the exit code for a script.
#[test]
fn config_check_names_a_key_nothing_reads_and_strict_makes_it_fail() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
    let cfg = home.path().join(".eclipse").join("config.toml");
    std::fs::write(
        &cfg,
        "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
         stream = false\n\n[tools]\nworkspace_root = \"/tmp\"\nbogus_setting = 5\n\n\
         [web]\napi_key = \"sk-not-a-real-key\"\n",
    )
    .unwrap();

    let out = run(home.path(), &["config", "check"]);
    assert!(out.status.success(), "a warning is not a failure: {out:?}");
    let text = stdout(&out);
    assert!(text.contains("[tools], `bogus_setting`"), "{text}");
    // The M1 shape: the key is real, it is just in the wrong table, and the report says where it
    // belongs rather than only that it does nothing.
    assert!(text.contains("[web], `api_key`"), "{text}");
    assert!(text.contains("read under [provider]"), "{text}");
    assert!(
        !text.contains("workspace_root"),
        "a real key was reported: {text}"
    );
    assert!(!text.contains("stream"), "a real key was reported: {text}");

    let strict = run(home.path(), &["config", "check", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{strict:?}");

    let json = run(home.path(), &["config", "check", "--json"]);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    let found: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap())
        .collect();
    assert_eq!(found, ["bogus_setting", "api_key"], "{rows}");

    // A config whose keys are all read says so, and `--strict` is quiet about it.
    std::fs::write(
        &cfg,
        "[provider]\nmodel = \"m\"\n[tools]\nworkspace_root = \"/tmp\"\n",
    )
    .unwrap();
    let clean = run(home.path(), &["config", "check", "--strict"]);
    assert!(clean.status.success(), "{clean:?}");
    assert!(
        stdout(&clean).contains("every key is read"),
        "{:?}",
        stdout(&clean)
    );
}

/// `#1899`: `--strict` counted the audio route warnings while the JSON body carried `[]`, so a
/// script got exit 1 with no diagnostic at all.
#[test]
fn config_check_json_carries_the_audio_route_warnings_strict_counts() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
    let cfg = home.path().join(".eclipse").join("config.toml");
    std::fs::write(
        &cfg,
        "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\n\
         [[provider.route]]\nname = \"voice\"\n\
         base_url = \"http://127.0.0.1:1/v1/chat/completions\"\nmodel = \"m\"\n\n\
         [audio]\ntranscribe = \"voice\"\n",
    )
    .unwrap();

    let json = run(home.path(), &["config", "check", "--json"]);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|row| row["kind"] == "audio-route"
                && row["key"] == "audio.transcribe"
                && row["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("chat endpoint"))),
        "{rows}"
    );

    // The exit code and the body agree.
    let strict = run(home.path(), &["config", "check", "--json", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{strict:?}");
    assert!(
        stdout(&strict).contains("audio-route"),
        "a red exit with no diagnostic is the bug: {:?}",
        stdout(&strict)
    );
}

/// `#1639`: a `[tools] compose` line naming something that is never granted is reported, and the
/// file still loads — the whole point of drop-and-report is that one bad entry cannot brick a
/// config, and a person who wrote the line is told why it did nothing.
#[test]
fn config_check_reports_a_compose_name_that_is_not_granted() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
    let cfg = home.path().join(".eclipse").join("config.toml");
    std::fs::write(
        &cfg,
        "[provider]\nmodel = \"m\"\n\n[tools]\nworkspace_root = \"/tmp\"\n\
         compose = [\"read_file\", \"skill_manage\"]\n",
    )
    .unwrap();

    let out = run(home.path(), &["config", "check"]);
    assert!(out.status.success(), "one bad name is not fatal: {out:?}");
    let text = stdout(&out);
    assert!(
        text.contains("`tools.compose` names `skill_manage`"),
        "{text}"
    );
    assert!(text.contains("durable state"), "the why is named: {text}");
    assert!(text.contains("the rest of the list stands"), "{text}");
    assert!(
        !text.contains("every key is read"),
        "and the file is not called clean: {text}"
    );

    let json = run(home.path(), &["config", "check", "--json"]);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    let kinds: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["compose-not-granted"], "{rows}");
}

/// The overlay is a file too, and it is the file a profile's typo is in.
#[test]
fn config_check_reads_the_profile_overlay_as_well_as_the_base() {
    let home = tempfile::tempdir().unwrap();
    let overlay = home.path().join(".eclipse").join("profiles").join("work");
    std::fs::create_dir_all(&overlay).unwrap();
    std::fs::write(
        home.path().join(".eclipse").join("config.toml"),
        "[provider]\nmodel = \"m\"\n[agent]\nmax_iterations = 4\n",
    )
    .unwrap();
    std::fs::write(overlay.join("config.toml"), "[agent]\nmax_iteration = 9\n").unwrap();

    let out = run(home.path(), &["config", "check", "--profile", "work"]);
    let text = stdout(&out);
    assert!(text.contains("profiles/work/config.toml"), "{text}");
    assert!(text.contains("[agent], `max_iteration`"), "{text}");
    // The base file is clean, so it contributes nothing; the count is of what was found, not of
    // files read.
    assert!(
        text.contains("1 key(s) nothing reads in 2 file(s)"),
        "{text}"
    );
}

/// The CLI must print streamed text as it arrives, not after the reply is complete:
/// the mock server withholds the end of the stream until the first words showed up.
#[test]
fn run_prints_streamed_reply_incrementally() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (release, released) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let mut s = accept_within(&listener);
        let mut req = Vec::new();
        let mut chunk = [0u8; 4096];
        // Read the whole request, not just up to the flag: a request larger than one read left
        // unread bytes behind, and closing over them resets the connection.
        loop {
            let text = String::from_utf8_lossy(&req).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let want: usize = head
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:").map(str::to_string))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if body.len() >= want && text.contains("\"stream\":true") {
                    break;
                }
            }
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["run", "hi"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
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

fn seed_session(home: &std::path::Path, id: &str) -> std::path::PathBuf {
    seed_session_at(home, id, 1709210096000)
}

/// The same four records, stamped from `base_ts`: a test that needs one session to be *older*
/// than another cannot rely on file mtimes, because the imported rows carry the record's own
/// timestamp and the fixed seed gives every session the same one.
fn seed_session_at(home: &std::path::Path, id: &str, base_ts: u64) -> std::path::PathBuf {
    let dir = home.join(".eclipse/state/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let lines = [
        format!(r#"{{"ts":{base_ts},"message":{{"role":"user","content":"what is in a.txt?"}}}}"#),
        format!(
            r#"{{"ts":{},"message":{{"role":"assistant","content":null,"tool_calls":[{{"id":"c1","type":"function","function":{{"name":"read_file","arguments":"{{\"path\":\"a.txt\"}}"}}}}]}}}}"#,
            base_ts + 1000
        ),
        format!(
            r#"{{"ts":{},"message":{{"role":"tool","content":"hello from a.txt","tool_call_id":"c1"}}}}"#,
            base_ts + 2000
        ),
        format!(
            r#"{{"ts":{},"message":{{"role":"assistant","content":"It says hello."}}}}"#,
            base_ts + 3000
        ),
    ];
    std::fs::write(dir.join(format!("{id}.jsonl")), lines.join("\n") + "\n").unwrap();
    dir
}

#[test]
fn sessions_rename_changes_the_listing_and_delete_removes_it() {
    let home = tempfile::tempdir().unwrap();
    let dir = seed_session(home.path(), "abc");
    seed_session(home.path(), "keep");

    let out = run(home.path(), &["sessions", "rename", "abc", "Reading files"]);
    assert!(out.status.success(), "{out:?}");
    let list = stdout(&run(home.path(), &["sessions", "list"]));
    assert!(list.contains("Reading files"), "{list}");
    assert!(
        list.contains("what is in a.txt?"),
        "the other session keeps its preview"
    );

    for bad in [
        &["sessions", "rename", "abc", "   "][..],
        &["sessions", "rename", "nope", "t"][..],
        &["sessions", "rename", "../abc", "t"][..],
    ] {
        let o = run(home.path(), bad);
        assert!(!o.status.success(), "{bad:?}");
    }

    let out = run(home.path(), &["sessions", "delete", "abc"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!dir.join("abc.jsonl").exists() && !dir.join("abc.meta.json").exists());
    assert!(dir.join("keep.jsonl").exists());
    let again = run(home.path(), &["sessions", "delete", "abc"]);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("no such session"));
    assert!(!run(home.path(), &["sessions", "delete", "../keep"])
        .status
        .success());
    assert!(dir.join("keep.jsonl").exists());
}

#[test]
fn sessions_pin_puts_a_session_first_and_out_of_a_prune_s_reach() {
    let home = tempfile::tempdir().unwrap();
    seed_session_at(home.path(), "old", 1_700_000_000_000);
    seed_session_at(home.path(), "new", 1_700_000_100_000);

    let out = run(home.path(), &["sessions", "pin", "old"]);
    assert!(out.status.success(), "{out:?}");
    let list = stdout(&run(home.path(), &["sessions", "list"]));
    let first = list.lines().next().unwrap_or_default();
    assert!(
        first.contains("old") && first.contains('\u{2605}'),
        "pinned first, and marked: {list}"
    );
    assert!(
        list.lines().nth(1).unwrap_or_default().contains("new"),
        "{list}"
    );

    // `keep the newest one` ranks by activity, and the pinned one is the older of the two: it
    // matches the policy, holds its slot, and is not deleted.
    let pruned = run(
        home.path(),
        &["sessions", "prune", "--keep-count", "1", "--force"],
    );
    assert!(pruned.status.success(), "{pruned:?}");
    let said = stdout(&pruned);
    assert!(said.contains("pruned 0 sessions"), "{said}");
    assert!(said.contains("1 pinned session was out of reach"), "{said}");
    assert!(stdout(&run(home.path(), &["sessions", "list"])).contains("old"));

    // Unpinned, the same rule takes it.
    assert!(run(home.path(), &["sessions", "unpin", "old"])
        .status
        .success());
    let pruned = run(
        home.path(),
        &["sessions", "prune", "--keep-count", "1", "--force"],
    );
    assert!(pruned.status.success(), "{pruned:?}");
    let list = stdout(&run(home.path(), &["sessions", "list"]));
    assert!(!list.contains("old"), "{list}");
    assert!(list.contains("new"), "{list}");

    // A pin on a session that is not there is an error, not a new row.
    let bad = run(home.path(), &["sessions", "pin", "nope"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("no such session"));
}

/// `#240` end to end: the archive verb, the listing that hides it, the flag that shows it, and a
/// prune that leaves it alone and names the flag that would not.
#[test]
fn sessions_archive_files_a_session_away_from_the_list_and_out_of_a_prune() {
    let home = tempfile::tempdir().unwrap();
    seed_session_at(home.path(), "old", 1_700_000_000_000);
    seed_session_at(home.path(), "new", 1_700_000_100_000);

    let out = run(home.path(), &["sessions", "archive", "old"]);
    assert!(out.status.success(), "{out:?}");
    let said = stdout(&out);
    assert!(said.contains("archived session old"), "{said}");
    assert!(said.contains("still in `sessions search`"), "{said}");

    // Out of the default listing...
    let list = stdout(&run(home.path(), &["sessions", "list"]));
    assert!(!list.contains("old"), "{list}");
    assert!(list.contains("new"), "{list}");

    // ...and back under the flag, marked.
    let list = stdout(&run(home.path(), &["sessions", "list", "--archived"]));
    assert!(
        list.lines()
            .any(|l| l.contains("old") && l.contains("archived")),
        "marked as filed away: {list}"
    );

    // Still found by name and by what was said, and the transcript still opens.
    assert!(stdout(&run(home.path(), &["sessions", "search", "old"])).contains("old"));
    let shown = run(home.path(), &["sessions", "show", "old"]);
    assert!(shown.status.success(), "{shown:?}");
    assert!(
        stdout(&shown).contains("hello from a.txt"),
        "an archived transcript is still readable"
    );

    // The count rule would take it on activity alone; the flag keeps it and names `--archived`.
    let pruned = run(
        home.path(),
        &["sessions", "prune", "--keep-count", "1", "--force"],
    );
    assert!(pruned.status.success(), "{pruned:?}");
    let said = stdout(&pruned);
    assert!(said.contains("pruned 0 sessions"), "{said}");
    assert!(
        said.contains("1 archived session was left alone") && said.contains("--archived"),
        "{said}"
    );

    // Asked for explicitly, the same prune takes it.
    let pruned = run(
        home.path(),
        &[
            "sessions",
            "prune",
            "--keep-count",
            "1",
            "--archived",
            "--force",
        ],
    );
    assert!(pruned.status.success(), "{pruned:?}");
    assert!(stdout(&pruned).contains("pruned 1 session"));

    // And unarchive puts a row back where the list can see it.
    assert!(run(home.path(), &["sessions", "archive", "new"])
        .status
        .success());
    assert!(!stdout(&run(home.path(), &["sessions", "list"])).contains("new"));
    let out = run(home.path(), &["sessions", "unarchive", "new"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&run(home.path(), &["sessions", "list"])).contains("new"));

    // A word that is not there is the store's refusal, not a new row.
    let bad = run(home.path(), &["sessions", "archive", "nope"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("no such session"));
}

/// `#3016`: a tag written on the command line survives into the listing, `--tag` filters the
/// listing to the sessions that carry it, and taking it off puts the rail back.
#[test]
fn sessions_tag_marks_a_session_and_list_filters_on_it() {
    let home = tempfile::tempdir().unwrap();
    seed_session_at(home.path(), "old", 1_700_000_000_000);
    seed_session_at(home.path(), "new", 1_700_000_100_000);

    // The write, twice over two tags on one session.
    let out = run(home.path(), &["sessions", "tag", "old", "release"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("tagged"), "{}", stdout(&out));
    assert!(run(home.path(), &["sessions", "tag", "old", "audit"])
        .status
        .success());

    // The listing draws both tags beside the row, and an untagged row draws none.
    let list = stdout(&run(home.path(), &["sessions", "list"]));
    assert!(
        list.lines()
            .any(|l| l.contains("old") && l.contains("#audit #release")),
        "both tags on the row, sorted: {list}"
    );
    assert!(
        list.lines().any(|l| l.contains("new") && !l.contains('#')),
        "an untagged row is the row it always was: {list}"
    );

    // `--tag` filters the same listing to the sessions that carry it.
    let only = stdout(&run(home.path(), &["sessions", "list", "--tag", "release"]));
    assert!(only.contains("old"), "{only}");
    assert!(
        !only.contains("new"),
        "a session without the tag is not in it: {only}"
    );
    // A tag nobody carries says so rather than printing a listing nobody asked for.
    let none = stdout(&run(home.path(), &["sessions", "list", "--tag", "nobody"]));
    assert!(none.contains("no sessions tagged `nobody`"), "{none}");

    // Every tag and its count.
    let all = stdout(&run(home.path(), &["sessions", "tags"]));
    assert!(all.contains("audit") && all.contains("release"), "{all}");
    assert!(all.contains("1 session"), "{all}");

    // Taking one off leaves the other, and the filter follows.
    let out = run(
        home.path(),
        &["sessions", "tag", "old", "release", "--remove"],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("removed"), "{}", stdout(&out));
    let list = stdout(&run(home.path(), &["sessions", "list"]));
    assert!(list.contains("#audit"), "{list}");
    assert!(!list.contains("#release"), "{list}");
    assert!(
        stdout(&run(home.path(), &["sessions", "list", "--tag", "release"]))
            .contains("no sessions tagged"),
        "the filter no longer matches anything"
    );

    // Taking off a tag the session does not carry is not an error, and says which happened.
    let out = run(
        home.path(),
        &["sessions", "tag", "old", "release", "--remove"],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("does not carry"), "{}", stdout(&out));

    // The tag's shape is the store's rule, so it is refused in the store's words.
    let bad = run(home.path(), &["sessions", "tag", "old", "two words"]);
    assert!(!bad.status.success(), "{bad:?}");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("whitespace"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
    let bad = run(home.path(), &["sessions", "tag", "nope", "release"]);
    assert!(!bad.status.success(), "{bad:?}");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("no such session"));
}

#[test]
fn sessions_export_writes_full_json_and_markdown_transcripts() {
    let home = tempfile::tempdir().unwrap();
    seed_session(home.path(), "abc");
    run(home.path(), &["sessions", "rename", "abc", "Reading files"]);
    let out_dir = tempfile::tempdir().unwrap();

    let json_path = out_dir.path().join("t.json");
    let out = run(
        home.path(),
        &["sessions", "export", "abc", json_path.to_str().unwrap()],
    );
    assert!(out.status.success(), "{out:?}");
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(v["title"], "Reading files");
    let msgs = v["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 4);
    assert_eq!(
        msgs[1]["message"]["tool_calls"][0]["function"]["name"],
        "read_file"
    );
    assert_eq!(msgs[2]["message"]["content"], "hello from a.txt");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            json_path.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let md_path = out_dir.path().join("t.md");
    let out = run(
        home.path(),
        &[
            "sessions",
            "export",
            "abc",
            "--format",
            "markdown",
            md_path.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let md = std::fs::read_to_string(&md_path).unwrap();
    for needle in [
        "# Reading files",
        "what is in a.txt?",
        "**Tool call** `read_file` (id `c1`)",
        "\"path\": \"a.txt\"",
        "Tool result: read_file",
        "hello from a.txt",
        "It says hello.",
        "2024-02-29 12:34 UTC",
    ] {
        assert!(md.contains(needle), "missing {needle:?} in\n{md}");
    }

    // No silent overwrite; --force replaces; unknown ids and formats fail.
    let args = ["sessions", "export", "abc", md_path.to_str().unwrap()];
    let again = run(home.path(), &args);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("--force"));
    assert!(std::fs::read_to_string(&md_path)
        .unwrap()
        .contains("# Reading files"));
    let forced = run(
        home.path(),
        &[
            "sessions",
            "export",
            "abc",
            "--force",
            md_path.to_str().unwrap(),
        ],
    );
    assert!(forced.status.success());
    assert!(std::fs::read_to_string(&md_path)
        .unwrap()
        .trim_start()
        .starts_with('{'));
    let missing = out_dir.path().join("m.json");
    assert!(!run(
        home.path(),
        &["sessions", "export", "nope", missing.to_str().unwrap()]
    )
    .status
    .success());
    assert!(!missing.exists(), "a failed export leaves no file");
    assert!(!run(
        home.path(),
        &[
            "sessions",
            "export",
            "abc",
            "--format",
            "xml",
            missing.to_str().unwrap()
        ]
    )
    .status
    .success());
}

fn seed_aged_session(dir: &std::path::Path, id: &str, ts: u64) {
    let line = format!(r#"{{"ts":{ts},"message":{{"role":"user","content":"q {id}"}}}}"#);
    std::fs::write(dir.join(format!("{id}.jsonl")), line + "\n").unwrap();
}

#[test]
fn sessions_show_labels_memory_and_delete_and_prune_remove_it() {
    let home = tempfile::tempdir().unwrap();
    let dir = seed_session(home.path(), "abc");
    seed_session(home.path(), "keep");
    let memory = r###"{"version":3,"handoff":{"text":"## Session Log\n[#0] user reads a.txt\u001b[2J","version":"2.0.0","covered_turns":2,"covered_messages":4,"generated_at_ms":1709210099000}}"###;
    std::fs::write(dir.join("abc.memory.json"), memory).unwrap();
    // Written before the store first opens, so it is part of the import: a record with nothing
    // in it is stored but must never be used.
    std::fs::write(dir.join("keep.memory.json"), r#"{"version":3}"#).unwrap();
    let shown = stdout(&run(home.path(), &["sessions", "show", "abc"]));
    assert!(
        shown.contains("user: what is in a.txt?")
            && shown.contains("compiled handoff (deterministic compile;")
            && shown.contains("2 turn(s), 4 message(s)")
            && shown.contains("user reads a.txt"),
        "{shown}"
    );
    assert!(!shown.contains('\x1b'), "memory text is escaped");
    assert!(stdout(&run(home.path(), &["sessions", "list"])).contains("abc"));

    let out = run(home.path(), &["sessions", "show", "keep"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid and is ignored"));

    let out = run(home.path(), &["sessions", "delete", "abc"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!dir.join("abc.jsonl").exists() && !dir.join("abc.memory.json").exists());
    assert!(dir.join("keep.memory.json").exists());
}

#[test]
fn sessions_prune_by_age_count_and_config_defaults() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse/state/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    seed_aged_session(&dir, "recent", now);
    seed_aged_session(&dir, "recent2", now - 1000);
    seed_aged_session(&dir, "old", 1_000);
    run(home.path(), &["sessions", "rename", "old", "Old title"]);
    assert!(
        stdout(&run(home.path(), &["sessions", "list"])).contains("Old title"),
        "the title is stored with the session, not in a sidecar"
    );
    std::fs::write(
        dir.join("old.memory.json"),
        r#"{"summary":"m","covered_turns":1,"covered_messages":2,"generated_at_ms":1}"#,
    )
    .unwrap();

    // No limits anywhere: refuses instead of deleting anything.
    let none = run(home.path(), &["sessions", "prune"]);
    assert!(!none.status.success());
    assert!(String::from_utf8_lossy(&none.stderr).contains("nothing to prune"));
    assert!(dir.join("old.jsonl").exists());

    let out = run(home.path(), &["sessions", "prune", "--keep-days", "30"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("pruned 1 session"),
        "{}",
        stdout(&out)
    );
    assert!(!dir.join("old.jsonl").exists() && !dir.join("old.meta.json").exists());
    assert!(!dir.join("old.memory.json").exists());
    assert!(dir.join("recent.jsonl").exists());

    // Limits can come from the config file.
    let cfg = home.path().join("c.toml");
    std::fs::write(&cfg, "[sessions]\nretention_keep_count = 1\n").unwrap();
    let out = run(
        home.path(),
        &["--config", cfg.to_str().unwrap(), "sessions", "prune"],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("pruned 1 session"));
    let left = stdout(&run(home.path(), &["sessions", "list"]));
    assert!(
        left.contains("recent") && !left.contains("recent2"),
        "{left}"
    );
    assert!(
        !dir.join("old.jsonl").exists(),
        "the imported source is removed with the session, so it cannot be re-imported"
    );
}

#[test]
fn sessions_prune_needs_force_above_ten_sessions() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse/state/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..12 {
        seed_aged_session(&dir, &format!("s{i}"), 1_000 + i);
    }
    let refused = run(home.path(), &["sessions", "prune", "--keep-count", "1"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--force"));
    assert_eq!(count_sessions(home.path()), 12);

    // Exactly ten is allowed without --force.
    let ten = run(home.path(), &["sessions", "prune", "--keep-count", "2"]);
    assert!(ten.status.success(), "{ten:?}");
    assert!(stdout(&ten).contains("pruned 10 session"));

    for i in 12..24 {
        seed_aged_session(&dir, &format!("s{i}"), 1_000 + i);
    }
    let forced = run(
        home.path(),
        &["sessions", "prune", "--keep-count", "1", "--force"],
    );
    assert!(forced.status.success(), "{forced:?}");
    assert!(
        stdout(&forced).contains("pruned 13 session"),
        "{}",
        stdout(&forced)
    );
    assert_eq!(count_sessions(home.path()), 1);
}

/// Without a TTY the REPL reads plain lines from stdin and neither needs nor writes a
/// history file.
#[test]
fn repl_without_a_tty_reads_plain_lines_and_writes_no_history() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/id\n/bogus\n\n/help\n/exit\nignored after exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("you> "), "{text}");
    assert!(
        text.contains("(none yet)") && text.contains("unknown command"),
        "{text}"
    );
    for expected in ["/new", "/id", "/status", "/exit", "start a new session"] {
        assert!(
            text.contains(expected),
            "help should mention {expected}: {text}"
        );
    }
    assert!(!home.path().join(".eclipse/state/history").exists());
}

#[test]
fn repl_ends_cleanly_on_eof() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    // A run that ends cleanly says so instead of going quiet — and the REPL draws no screen, so
    // it says it without a single escape: the clearing is the full-screen interface's business.
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("no turns"),
        "the goodbye line says what happened: {text}"
    );
    assert!(
        !text.contains('\u{1b}'),
        "no escapes in a line-based exit: {text:?}"
    );
}

/// `!command` is the one thing typed at the composer that is not a turn.
///
/// The assertion is on the store, not on the screen: printing the output is what a turn would also
/// do, so `hi` in stdout proves nothing on its own. What proves it is that no session was created
/// — no user message, no tool result, nothing that would count against the context or break the
/// alternation on the next request.
#[test]
fn a_bang_line_runs_without_creating_a_session() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "!echo hi").unwrap();
        // An empty bang is a usage error, not a command and not a prompt.
        writeln!(stdin, "!").unwrap();
        stdin.flush().unwrap();
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(shown.contains("hi"), "the command printed: {shown}");
    assert!(
        shown.contains("! exit 0"),
        "and reported how it ended: {shown}"
    );
    assert!(
        shown.contains("usage: !command"),
        "an empty bang says how to use it: {shown}"
    );
    let sessions = home.path().join(".eclipse/state/sessions");
    let made = std::fs::read_dir(&sessions).map(|d| d.count()).unwrap_or(0);
    assert_eq!(made, 0, "a bang command wrote a session: {sessions:?}");
}

/// `eclipse run` has nobody at the keyboard, so a `!command` there is refused rather than obeyed.
///
/// The failure has to be the refusal, not a prompt: quietly demoting the line to prose would run a
/// model turn on text the caller meant as a shell command, and say nothing about it.
#[test]
fn a_bang_line_on_the_run_command_is_refused_and_runs_nothing() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["run", "!touch", "should-not-exist"])
        .current_dir(cwd.path())
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("nobody at one"), "{err}");
    assert!(
        !cwd.path().join("should-not-exist").exists(),
        "the command must not have run"
    );
}

/// A stub that answers every request it is given, and keeps listening until the test is done.
///
/// It used to accept exactly one connection. That is fine until the *first* attempt hiccups — and
/// then the client's retry (`max_retries`, 3 by default, 2 s apart) lands on a port the stub has
/// already closed, so the error the test prints is a bare "Connection refused" that describes the
/// stub's lifetime rather than the code under test. It only showed up on a loaded machine, where
/// the first attempt has room to hiccup. So: serve in a loop, and read the request *body* before
/// answering — replying after the headers alone and then dropping the socket races the client's
/// write, and that reset is one way the first attempt hiccups.
struct Stub {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Stub {
    /// Stop listening and wait for the stub thread. Signature-compatible with the `JoinHandle`
    /// this used to be, so `server.join().unwrap()` at the call sites still reads the same.
    fn join(mut self) -> std::thread::Result<()> {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        match self.handle.take() {
            Some(h) => h.join(),
            None => Ok(()),
        }
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Reads one HTTP request: the head, plus the body its `content-length` promises.
fn read_request(s: &mut std::net::TcpStream) -> Option<Vec<u8>> {
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let mut req: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => req.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&req[..head_end]).to_ascii_lowercase();
    let want = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while req.len() < head_end + want {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => req.extend_from_slice(&chunk[..n]),
        }
    }
    Some(req)
}

/// Serve plain (non-streaming) chat completions whose text is `content`, for as long as the test
/// needs the server.
fn serve_one_reply(content: &str) -> (String, Stub) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let body = serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}]
    })
    .to_string();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let handle = std::thread::spawn(move || {
        while !flag.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).unwrap();
                    if read_request(&mut s).is_none() {
                        continue;
                    }
                    let _ = write!(
                        s,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (
        base,
        Stub {
            stop,
            handle: Some(handle),
        },
    )
}

/// stdout is a pipe here, so the markdown renderer must stay off: no ANSI, source
/// text untouched, even though `NO_COLOR` is not set.
#[test]
fn run_with_piped_stdout_prints_markdown_source_without_ansi() {
    let (base, server) = serve_one_reply("# Title\n**bold** and `code`\n- item\n> quote");
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["run", "hi"])
        .env_clear()
        .env("HOME", home.path())
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .env("TERM", "xterm-256color")
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out),
        "# Title\n**bold** and `code`\n- item\n> quote\n"
    );
    assert!(!out.stderr.contains(&0x1b), "no ANSI on stderr either");
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// `eclipse run hi` against a one-reply mock server, with `config_toml` as the config.
fn run_with_config(home: &std::path::Path, config_toml: &str, extra: &[&str]) -> Output {
    let (base, server) = serve_one_reply("ok");
    let cfg = home.join("c.toml");
    std::fs::write(&cfg, config_toml).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--config", cfg.to_str().unwrap(), "run"])
        .args(extra)
        .arg("hi")
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .output()
        .unwrap();
    server.join().unwrap();
    out
}

/// The retry has to reach a *live* listener.
///
/// This pins the failure CI reported on a loaded machine: the stub hung up on the first
/// connection (the hiccup), the client retried, and a stub that had already stopped listening
/// answered that retry with "Connection refused" — an error about the harness, not the agent.
/// Here the first connection is dropped on purpose and the retry is served, so a stub that
/// accepts once fails this test instead of flaking somewhere else.
#[test]
fn a_retry_after_a_dropped_connection_finds_a_live_stub() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        // One window for the whole test, not one per poll: re-arming this on every `WouldBlock`
        // made "ten seconds with no connection" mean "for ever", so a client that stopped
        // retrying left `join()` here instead of failing the assertion (`#746`).
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut dropped_one = false;
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).unwrap();
                    if !dropped_one {
                        // Hang up without a byte: the client has to retry.
                        dropped_one = true;
                        continue;
                    }
                    if read_request(&mut s).is_some() {
                        let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .unwrap();
                    }
                    return;
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("c.toml");
    std::fs::write(
        &cfg,
        // The retry here is asked for: the first connection was written to before it was
        // dropped, and since `#746` the streaming path applies the same rule as a single
        // request — a billed request is only repeated when the config says so.
        "[provider]\nretry_base_delay_ms = 1\nmax_retries = 3\nretry_after_send = true\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--config", cfg.to_str().unwrap(), "run", "hi"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        out.status.success(),
        "the retry reached a closed port: {out:?}"
    );
    assert_eq!(stdout(&out), "ok\n");
}

/// The stub has to answer more than one request, because a retry opens a second connection.
#[test]
fn the_stub_answers_a_second_connection() {
    let (base, server) = serve_one_reply("ok");
    let addr = base.trim_start_matches("http://").trim_end_matches("/v1");
    for attempt in 1..=2 {
        let mut s = std::net::TcpStream::connect(addr).expect("the stub is still listening");
        write!(
            s,
            "POST /v1/chat/completions HTTP/1.1\r\nhost: {addr}\r\ncontent-length: 2\r\n\r\n{{}}"
        )
        .unwrap();
        let mut reply = Vec::new();
        let mut chunk = [0u8; 512];
        while !String::from_utf8_lossy(&reply).contains("ok") {
            let n = s.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            reply.extend_from_slice(&chunk[..n]);
        }
        let text = String::from_utf8_lossy(&reply).into_owned();
        assert!(
            text.starts_with("HTTP/1.1 200") && text.contains("ok"),
            "connection {attempt} was answered: {text:?}"
        );
    }
    server.join().unwrap();
}

fn sessions_dir(home: &std::path::Path) -> std::path::PathBuf {
    let dir = home.join(".eclipse/state/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// How many sessions the CLI knows about. Counting files would count the database and the
/// legacy transcripts it was imported from, which is not what these tests are about.
fn count_sessions(home: &std::path::Path) -> usize {
    let out = stdout(&run(home, &["sessions", "list"]));
    if out.starts_with("no sessions") {
        return 0;
    }
    out.lines().filter(|l| !l.trim().is_empty()).count()
}

#[test]
fn auto_prune_is_off_by_default() {
    let home = tempfile::tempdir().unwrap();
    let dir = sessions_dir(home.path());
    for i in 0..5 {
        seed_aged_session(&dir, &format!("s{i}"), 1_000 + i);
    }
    let out = run_with_config(home.path(), "[sessions]\nretention_keep_count = 1\n", &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(count_sessions(home.path()), 6, "5 seeded + the new run");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("auto-prune"));
}

#[test]
fn auto_prune_deletes_at_most_ten_and_says_so() {
    let home = tempfile::tempdir().unwrap();
    let dir = sessions_dir(home.path());
    let now = now_ms();
    for i in 0..12 {
        seed_aged_session(&dir, &format!("s{i:02}"), now - 10_000 + i);
    }
    let out = run_with_config(
        home.path(),
        "[sessions]\nauto_prune = true\nretention_keep_count = 2\n",
        &[],
    );
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("auto-prune: removed 10 old session(s)"),
        "{err}"
    );
    assert_eq!(count_sessions(home.path()), 3, "2 kept + the new run");
    assert!(dir.join("s11.jsonl").exists() && dir.join("s10.jsonl").exists());
    assert_eq!(stdout(&out), "ok\n", "reports go to stderr, not the reply");
}

#[test]
fn auto_prune_refuses_to_delete_more_than_ten() {
    let home = tempfile::tempdir().unwrap();
    let dir = sessions_dir(home.path());
    let now = now_ms();
    for i in 0..13 {
        seed_aged_session(&dir, &format!("s{i:02}"), now - 10_000 + i);
    }
    let out = run_with_config(
        home.path(),
        "[sessions]\nauto_prune = true\nretention_keep_count = 2\n",
        &[],
    );
    assert!(out.status.success(), "the run itself still works: {out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("auto-prune skipped: 11 sessions") && err.contains("nothing was deleted"),
        "{err}"
    );
    assert_eq!(
        count_sessions(home.path()),
        14,
        "13 seeded + the new run, none deleted"
    );
}

#[test]
fn auto_prune_without_any_limit_never_deletes() {
    let home = tempfile::tempdir().unwrap();
    let dir = sessions_dir(home.path());
    seed_aged_session(&dir, "ancient", 1_000);
    let out = run_with_config(home.path(), "[sessions]\nauto_prune = true\n", &[]);
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("neither retention_keep_days"), "{err}");
    assert!(dir.join("ancient.jsonl").exists());
}

#[test]
fn auto_prune_keeps_the_session_being_resumed() {
    let home = tempfile::tempdir().unwrap();
    let dir = sessions_dir(home.path());
    seed_aged_session(&dir, "resume-me", 1_000);
    seed_aged_session(&dir, "stale", 2_000);
    let out = run_with_config(
        home.path(),
        "[sessions]\nauto_prune = true\nretention_keep_days = 30\n",
        &["-s", "resume-me"],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(dir.join("resume-me.jsonl").exists());
    assert!(!dir.join("stale.jsonl").exists());
}

/// The interactive front, forced onto the line REPL: `--plain` with no terminal attached.
fn resume_without_a_tty(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// `#1495`: `-s` names one session, so an id the store does not hold is an answer the CLI has
/// before it draws anything. The screen it used to draw was indistinguishable from an empty
/// session — and the first message typed into that screen minted a `native` row under an id that
/// found nothing, which is how "it opened empty" and "it is gone" became the same event.
#[test]
fn an_unknown_session_id_is_refused_by_name() {
    let home = tempfile::tempdir().unwrap();
    let dir = seed_session(home.path(), "kept");
    let missing = "1796000000000-4242-0";
    let out = resume_without_a_tty(home.path(), &["--plain", "-s", missing]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success(),
        "-s refused instead of opening a blank screen: {out:?}"
    );
    assert!(err.contains(missing), "the full id it was given: {err}");
    assert!(
        err.contains(&dir.display().to_string()),
        "the directory it searched: {err}"
    );
    assert!(
        err.contains("eclipse sessions list") && err.contains("eclipse sessions search"),
        "and the two commands that find the right one: {err}"
    );
    assert_eq!(
        err.trim_end().lines().count(),
        1,
        "one line, not a paragraph: {err}"
    );
    // The id found nothing, so nothing may be filed under it — not now, not after a turn.
    let listed = stdout(&resume_without_a_tty(home.path(), &["sessions", "list"]));
    assert!(!listed.contains(missing), "no row was minted: {listed}");
}

/// The three ways an id gets mistyped rather than invented: the tail the screen shows, the
/// millisecond prefix two sessions started in the same second share, and a word from the title.
/// A refusal that only says "not found" leaves the person exactly where they were.
#[test]
fn a_mistyped_session_id_names_the_one_it_meant() {
    let home = tempfile::tempdir().unwrap();
    let real = "1796939987426-1677740-6";
    seed_session(home.path(), real);

    // The header draws the last eight characters, so that is what a person copies back.
    let out = resume_without_a_tty(home.path(), &["--plain", "-s", "677740-6"]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        err.contains(&format!("did you mean `{real}`")),
        "the tail names the session: {err}"
    );

    // A remembered millisecond stamp, with the middle of the id invented.
    let out = resume_without_a_tty(home.path(), &["--plain", "-s", "1796939987426-1-1"]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        err.contains(&format!("did you mean `{real}`")),
        "the millisecond prefix names the session: {err}"
    );
}

/// `#1554`: a flare run keeps the session it was given out of the retention sweep. Every other
/// front passes that session as the one the policy must not delete; `FlaresCmd::Run` passed `None`,
/// so `flares run -s <id>` could prune the very conversation it was about to write to.
///
/// The other half of the report — that `-s <unknown>` should be refused here as the interactive `-s`
/// is — is not a defect. `run` and `flares run` are documented to *name a new session*
/// (`docs/USER.md`, "Resuming a session with `-s`"), and
/// `a_session_running_in_another_process_is_refused_not_interleaved` depends on it.
#[test]
fn a_flare_run_keeps_the_session_it_was_given_out_of_the_prune() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse/state/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    // The session the run names is the oldest, so a sweep that does not protect it deletes it.
    seed_aged_session(&dir, "named", 1_000);
    seed_aged_session(&dir, "recent", now);
    write_config(
        home.path(),
        "[sessions]\nauto_prune = true\nretention_keep_count = 1\n",
    );

    let out = run_behind_a_dead_provider(home.path(), &["-s", "named", "flares", "run", "hi"]);
    assert!(
        !out.status.success(),
        "the provider is dead, so the run does not answer: {out:?}"
    );
    // The row comes back either way — the run writes its own prompt under that id — so what proves
    // the conversation survived is the transcript the policy was supposed to keep: with `None` the
    // sweep deletes it and the id is refilled from the new prompt alone.
    let shown = stdout(&run(home.path(), &["sessions", "show", "named"]));
    assert!(
        shown.contains("q named"),
        "the conversation the run was given survived the sweep: {shown}"
    );
}

/// `#1553`: `-s` is answered before the work the screen is cleared for. The registry starts every
/// configured MCP server, and this one writes a pid the moment it is spawned — so a refusal that
/// leaves the marker behind is a refusal that did the work first. `--plain` because a pipe is not a
/// terminal; the banner is drawn at that same point, which is what moving the check is about.
#[cfg(unix)]
#[test]
fn an_unknown_session_is_refused_before_any_server_starts() {
    let home = tempfile::tempdir().unwrap();
    seed_session(home.path(), "kept");
    let marker = home.path().join("spawned");
    let script = home.path().join(".eclipse/plugins/counting/server.py");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, COUNTING_MCP).unwrap();
    write_plugin(
        home.path(),
        "counting",
        &format!(
            "name = \"counting\"\n\n[[mcp]]\nname = \"counting\"\ncommand = \"python3\"\n\
             args = [\"{}\", \"{}\"]\ntimeout_secs = 15\n",
            script.display(),
            marker.display()
        ),
    );
    write_config(home.path(), "[plugins]\nenabled = [\"counting\"]\n");

    let missing = "1796000000000-4242-0";
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--plain", "-s", missing])
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        stderr(&out).contains(missing),
        "the refusal names the id: {}",
        stderr(&out)
    );
    assert!(
        !marker.exists(),
        "a server was started for a session that was never going to open"
    );
}

/// `#1557`: a column is padded in cells, and padded before the name is coloured. `{:<width$}`
/// measured the escape sequences a styled name carries, so on a terminal no row was padded at all
/// and every row put SOURCE wherever its own name happened to end.
///
/// The trigger the audit names — a wide job, tool or MCP name — cannot happen: all three are
/// validated to `[A-Za-z0-9_-]`, because each names a file or a directory. What is reachable is the
/// coloured spelling of the same defect, and the padding rule that fixes it is the same one.
#[cfg(unix)]
#[test]
fn a_coloured_server_name_still_leaves_the_column_where_it_belongs() {
    use std::os::unix::io::FromRawFd;

    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[[mcp]]\nname = \"s\"\ncommand = \"/nonexistent/a\"\n\n\
         [[mcp]]\nname = \"longer\"\ncommand = \"/nonexistent/b\"\n",
    );

    // A pty, because colour is off in a pipe — and with colour off the padding is never asked to
    // see past an escape sequence, which is the whole of what this pins.
    let (master, slave) = pty();
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["mcp", "list"])
        .env_clear()
        .env("HOME", home.path())
        .env("TERM", "xterm-256color")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .spawn()
        .unwrap();
    // SAFETY: each `Stdio` above owns a duplicate; this descriptor is ours alone.
    unsafe { libc::close(slave) };
    let status = child.wait().unwrap();
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: one read into a buffer of the length given, on the master side this test owns.
        let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n <= 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n as usize]);
    }
    // SAFETY: the master side is closed once, after this test is done reading it.
    unsafe { libc::close(master) };

    assert!(status.success(), "{status:?}");
    let text = String::from_utf8_lossy(&raw).into_owned();
    assert!(
        text.contains('\u{1b}'),
        "no colour reached the pty, so nothing was proved: {text:?}"
    );
    let visible: Vec<String> = text.lines().map(without_escapes).collect();
    let header = visible
        .iter()
        .find(|line| line.contains("NAME"))
        .expect("a header row");
    let column = header.find("SOURCE").unwrap();
    let rows: Vec<&String> = visible
        .iter()
        .filter(|line| line.contains("config:mcp:"))
        .collect();
    assert_eq!(rows.len(), 2, "{visible:?}");
    for row in rows {
        assert_eq!(
            row.find("config:mcp:"),
            Some(column),
            "the SOURCE column moved on this row: {row:?}"
        );
    }
}

/// The visible text of a line: what a terminal would draw, with its colour sequences removed.
fn without_escapes(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // One CSI sequence: `ESC [`, then parameters, then a final byte that ends it.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The CLI with a provider that answers on nobody's port: enough to get past config loading and to
/// the code a test is about, without a model to talk to.
fn run_behind_a_dead_provider(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Spawn the CLI with a mock provider that accepts the request and then never answers, so
/// the run stays in the model call. Returns the base URL, a receiver that fires once the
/// request arrived, and the server thread.
fn hanging_provider() -> (
    String,
    mpsc::Receiver<()>,
    std::thread::JoinHandle<()>,
    std::net::TcpListener,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let spare = listener.try_clone().unwrap();
    let (tx, rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf);
        let _ = tx.send(());
        // Hold the connection open until the client gives up on it.
        while let Ok(n) = s.read(&mut buf) {
            if n == 0 {
                break;
            }
        }
    });
    (base, rx, server, spare)
}

fn run_with(home: &std::path::Path, args: &[&str], base: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", base)
        .env("ECLIPSE_MODEL", "m")
        .output()
        .unwrap()
}

/// `sessions.lock_wait_secs = 0` so a refusal is immediate instead of a 30s wait.
fn config_with_lock_wait(home: &std::path::Path, secs: u64) {
    let dir = home.join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        format!("[sessions]\nlock_wait_secs = {secs}\n"),
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn a_session_running_in_another_process_is_refused_not_interleaved() {
    let (base, arrived, server, _listener) = hanging_provider();
    let home = tempfile::tempdir().unwrap();
    config_with_lock_wait(home.path(), 0);

    let mut holder = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["run", "--session", "held", "hi"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    arrived
        .recv_timeout(Duration::from_secs(10))
        .expect("the first run never reached the provider");

    let lock = home.path().join(".eclipse/state/sessions/held.lock");
    let holder_pid = holder.id().to_string();
    let recorded = std::fs::read_to_string(&lock).unwrap_or_default();
    assert!(
        recorded.contains(&holder_pid),
        "the lock file should name the holder: {recorded:?}"
    );

    // A second process on the same session is refused, and the message says who has it.
    let out = run_with(home.path(), &["run", "--session", "held", "hi"], &base);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the second run must not start");
    assert!(err.contains("in use by pid"), "{err}");
    assert!(
        err.contains(&holder_pid),
        "it must name the holder pid: {err}"
    );

    // Killing the holder (a crash, or `kill -9`) releases the lock: nothing is stuck.
    holder.kill().unwrap();
    holder.wait().unwrap();
    let freed = std::fs::read_to_string(&lock).unwrap_or_default();
    assert!(freed.starts_with("pid "), "{freed:?}");
    let _ = server.join();
}

/// #911: a launcher that blocks signals — `nohup`, a detached job, a backgrounded editor task —
/// leaves SIGINT and SIGQUIT blocked in every descendant it spawns. A `kill()` the test then
/// sends sits *pending* forever and the child never cancels, so the elapsed-time assertion in
/// `ctrl_c_cancels_the_run_and_keeps_the_prompt` reads a launcher fact as a product bug. The
/// child starts with both signals unblocked whatever its launcher did; the mask is set
/// explicitly so nobody removes it as redundant.
#[cfg(unix)]
fn unblock_ctrl_c() -> std::io::Result<()> {
    // SAFETY: runs in the forked child between fork and exec. sigemptyset, sigaddset and
    // pthread_sigmask are async-signal-safe, and `set` is initialised before use.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        if libc::sigemptyset(&mut set) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::sigaddset(&mut set, libc::SIGINT) != 0
            || libc::sigaddset(&mut set, libc::SIGQUIT) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        if libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// #911: the child's own blocked-signal mask, read from `/proc` while it is still alive. Used
/// to say *why* a cancellation test could not pass when it could not.
///
/// `SigBlk` is a **64-bit** mask printed as sixteen hex digits. Parsing it as `u32` overflowed —
/// returning `None` — as soon as any bit above 32 was set, which is the normal state on a machine
/// with realtime signals blocked, so the diagnostic silently never fired (#945).
#[cfg(unix)]
fn child_sigblk(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("SigBlk:") {
            return u64::from_str_radix(rest.trim(), 16).ok();
        }
    }
    None
}

#[cfg(unix)]
#[test]
fn ctrl_c_cancels_the_run_and_keeps_the_prompt() {
    let (base, arrived, server, _listener) = hanging_provider();
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eclipse"));
    cmd.args(["run", "--session", "interrupted", "hi"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // #911: the child starts with SIGINT and SIGQUIT unblocked whatever the launcher's
    // mask was — a detached run must still be able to test cancellation. Kept explicit
    // so nobody removes it as redundant.
    // SAFETY: the closure only calls async-signal-safe libc functions (sigemptyset,
    // sigaddset, pthread_sigmask), in the forked child between fork and exec.
    unsafe { cmd.pre_exec(unblock_ctrl_c) };
    let mut child = cmd.spawn().unwrap();
    arrived
        .recv_timeout(Duration::from_secs(10))
        .expect("the run never reached the provider");

    // #911: read the child's mask before the kill, so a long wait can name a blocked signal
    // instead of reading it as "Ctrl-C waits".
    let blocked = child_sigblk(child.id());

    let started = std::time::Instant::now();
    // SAFETY: the pid is this test's own child and is still alive.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    // `#1977`: `wait_with_output` here waited on a child the hanging provider keeps alive, so a
    // cancellation that never happened hung the runner instead of reaching the diagnostic below.
    // Bounded: a child still running at the deadline is killed, and the elapsed assertion says so.
    let deadline = started + Duration::from_secs(10);
    loop {
        match child.try_wait().unwrap() {
            Some(_) => break,
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            None => {
                let _ = child.kill();
                break;
            }
        }
    }
    let out = child.wait_with_output().unwrap();
    let elapsed = started.elapsed();
    // #911: SigBlk bit i-1 is signal i, so 0b110 is SIGINT (2) and SIGQUIT (3). The harness clears
    // both before `exec`, so a child observed with either blocked had it blocked by the *product*:
    // say that, and print the mask, rather than blaming a launcher that the spawn already
    // corrected for (#945).
    let blocked_int_or_quit = matches!(blocked, Some(mask) if mask & 0b110 != 0);
    if elapsed >= Duration::from_secs(10) && blocked_int_or_quit {
        panic!(
            "SIGINT is blocked in the child (SigBlk: {:016x}), so this run cannot test              cancellation — the harness clears SIGINT and SIGQUIT before exec, so the product              set this mask",
            blocked.unwrap_or(0)
        );
    }
    assert!(
        elapsed < Duration::from_secs(10),
        "Ctrl-C must not wait for the model call to finish"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert!(err.contains("[cancelled]"), "{err}");

    // The prompt is kept, so the conversation can be continued.
    let shown = stdout(&run(home.path(), &["sessions", "show", "interrupted"]));
    assert!(
        shown.contains("hi") && shown.contains("user:"),
        "the prompt should stay in the session: {shown}"
    );
    let _ = server.join();
}

fn write_plugin(home: &std::path::Path, name: &str, manifest: &str) {
    let dir = home.join(".eclipse/plugins").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugin.toml"), manifest).unwrap();
}

fn write_config(home: &std::path::Path, text: &str) {
    let dir = home.join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), text).unwrap();
}

/// `#3048`: `SIGTERM` used to kill the process outright — `watch_for_interrupt` listened for
/// `SIGINT` alone — so nothing unwound and `approve::Restore` never put the terminal back: the
/// shell the run was started from was left in raw mode with the cursor hidden. It now cancels the
/// same flag `^C` does, which the approval prompt polls, and the run ends as a cancellation with
/// the terminal restored.
#[cfg(unix)]
#[test]
fn a_sigterm_cancels_the_run_instead_of_killing_the_terminal() {
    let (base, arrived, server, _listener) = hanging_provider();
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eclipse"));
    cmd.args(["run", "--session", "terminated", "hi"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the closure only calls async-signal-safe libc functions, in the forked child
    // between fork and exec.
    unsafe { cmd.pre_exec(unblock_ctrl_c) };
    let mut child = cmd.spawn().unwrap();
    arrived
        .recv_timeout(Duration::from_secs(10))
        .expect("the run never reached the provider");

    let started = std::time::Instant::now();
    // SAFETY: the pid is this test's own child and is still alive.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let deadline = started + Duration::from_secs(10);
    loop {
        match child.try_wait().unwrap() {
            Some(_) => break,
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            None => {
                let _ = child.kill();
                break;
            }
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "SIGTERM must cancel the run, not wait for the model call to finish"
    );
    // The default disposition of `SIGTERM` is a death with no code and no unwinding; a run that
    // took this path says so and exits as a cancellation, which is what tells the two apart.
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(130),
        "SIGTERM should end as a cancellation, not a signal death: {out:?} {err}"
    );
    assert!(err.contains("[cancelled]"), "{err}");
    let _ = server.join();
}

#[cfg(unix)]
#[test]
fn plugins_list_shows_what_is_installed_enabled_and_broken() {
    let home = tempfile::tempdir().unwrap();
    write_plugin(
        home.path(),
        "good",
        "name = \"good\"\nversion = \"0.2.0\"\ndescription = \"Does good things\"\n\
         [[tool]]\nname = \"do_good\"\ndescription = \"x\"\ncommand = [\"true\"]\n\
         policy = \"allow\"\n",
    );
    write_plugin(home.path(), "broken", "name = \"broken\"\napi = 99\n");
    write_plugin(home.path(), "unlisted", "name = \"unlisted\"\n");
    write_config(home.path(), "[plugins]\nenabled = [\"good\", \"broken\"]\n");

    let out = run(home.path(), &["plugins", "list"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("good") && text.contains("v0.2.0"), "{text}");
    assert!(text.contains("do_good"), "the tool is listed: {text}");
    assert!(text.contains("enabled"), "{text}");
    assert!(
        text.contains("unlisted"),
        "installed but not enabled must still be visible: {text}"
    );
    assert!(
        text.contains("api 99"),
        "the load failure is explained: {text}"
    );
    assert!(text.contains("profile:"), "{text}");
}

#[cfg(unix)]
#[test]
fn plugins_test_runs_one_tool_with_the_real_envelope() {
    let home = tempfile::tempdir().unwrap();
    write_plugin(
        home.path(),
        "echoer",
        "name = \"echoer\"\nversion = \"0.1.0\"\n\
         [[tool]]\nname = \"image_edit\"\ndescription = \"echo\"\n\
         command = [\"sh\", \"-c\", \"cat\"]\npolicy = \"ask\"\n\
         [[tool]]\nname = \"refuser\"\ndescription = \"fail\"\n\
         command = [\"sh\", \"-c\", \"echo 'image and prompt are required' >&2; exit 4\"]\n\
         policy = \"ask\"\n",
    );
    write_config(home.path(), "[plugins]\nenabled = [\"echoer\"]\n");

    let out = run(
        home.path(),
        &[
            "plugins",
            "test",
            "image_edit",
            r#"{"image":"/abs/src.jpg","prompt":"probe"}"#,
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("echoer › image_edit: exit 0"), "{text}");
    assert!(
        text.contains(r#""arguments":{"image":"/abs/src.jpg","prompt":"probe"}"#),
        "the command got the real envelope: {text}"
    );
    assert!(text.contains(r#""plugin":"echoer""#), "{text}");

    let failed = run(home.path(), &["plugins", "test", "refuser", "{}"]);
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let text = stdout(&failed);
    assert!(text.contains("refuser: exit 4"), "{text}");
    assert!(text.contains("image and prompt are required"), "{text}");

    let missing = run(home.path(), &["plugins", "test", "nope", "{}"]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");
}

#[cfg(unix)]
#[test]
fn a_broken_plugin_warns_but_does_not_stop_a_run() {
    let home = tempfile::tempdir().unwrap();
    write_plugin(home.path(), "bad", "name = \"bad\"\napi = 7\n");
    write_config(home.path(), "[plugins]\nenabled = [\"bad\"]\n");
    // A server that answers, so the assertion is about the run *reaching* the model: pointing
    // this at a closed port made the warning the only thing the test could see, and a run that
    // stopped after the warning would have passed it (`#2084`).
    let (base, server) = serve_one_reply("ok");
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["run", "hi"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .output()
        .unwrap();
    server.join().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("plugin:"), "the failure is reported: {err}");
    assert!(err.contains("api 7"), "{err}");
    // …and the warning is a warning: the run went on and printed the model's reply.
    assert!(
        out.status.success(),
        "the run stopped at the warning: {out:?}"
    );
    assert!(
        stdout(&out).contains("ok"),
        "the run never reached the model: {out:?}"
    );
}

#[test]
fn a_profile_overlays_config_and_keeps_its_own_sessions() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[agent]\nmax_iterations = 4\n[sessions]\nretention_keep_days = 0\n",
    );
    let profile = home.path().join(".eclipse/profiles/work");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.toml"), "[agent]\nmax_iterations = 9\n").unwrap();

    // The profile's session directory is separate from the default one.
    let state = home.path().join(".eclipse/state");
    std::fs::create_dir_all(profile.join("state/sessions")).unwrap();
    std::fs::write(
        profile.join("state/sessions/pw.jsonl"),
        "{\"ts\":0,\"message\":{\"role\":\"user\",\"content\":\"profile-only\"}}\n",
    )
    .unwrap();
    std::fs::create_dir_all(state.join("sessions")).unwrap();
    std::fs::write(
        state.join("sessions/pd.jsonl"),
        "{\"ts\":0,\"message\":{\"role\":\"user\",\"content\":\"default-only\"}}\n",
    )
    .unwrap();

    let profile_list = stdout(&run(
        home.path(),
        &["sessions", "list", "--profile", "work"],
    ));
    assert!(profile_list.contains("profile-only"), "{profile_list}");
    assert!(!profile_list.contains("default-only"), "{profile_list}");

    let default_list = stdout(&run(home.path(), &["sessions", "list"]));
    assert!(default_list.contains("default-only"), "{default_list}");
    assert!(!default_list.contains("profile-only"), "{default_list}");

    // The overlay changed one key and left the base config alone.
    let shown = stdout(&run(home.path(), &["config", "show", "--profile", "work"]));
    assert!(shown.contains("# profile: work"), "{shown}");
    assert!(shown.contains("max_iterations = 9"), "{shown}");
    let base = stdout(&run(home.path(), &["config", "show"]));
    assert!(base.contains("max_iterations = 4"), "{base}");

    // The profile comes from the environment too.
    let via_env = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["config", "show"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_PROFILE", "work")
        .output()
        .unwrap();
    assert!(stdout(&via_env).contains("# profile: work"));
}

#[test]
fn profiles_list_marks_the_current_one_and_counts_sessions() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "");
    let dir = home.path().join(".eclipse/profiles/lab");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "").unwrap();
    let state = home.path().join(".eclipse/profiles/lab/state/sessions");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("s1.jsonl"), "").unwrap();

    let out = stdout(&run(home.path(), &["profiles", "list", "--profile", "lab"]));
    assert!(out.contains("default"), "{out}");
    assert!(
        out.lines().any(|l| l.starts_with("* lab")),
        "the profile in effect is marked: {out}"
    );
    assert!(out.contains("1 session"), "{out}");
    assert!(out.contains("config overlay"), "{out}");
}

/// `#228`: `/profile` in a running session names the profile, the file it was **started with**
/// (`--config`, which is not the default path), the home and the sessions directory — and refuses
/// a name, because a profile is a config file, a home and a store, none of which this transcript
/// can change underneath itself.
#[test]
fn profile_in_the_repl_names_the_file_the_home_and_the_store() {
    let home = tempfile::tempdir().unwrap();
    let (base, _server) = serve_turns(Some(Duration::from_millis(10)), "unused");
    let out = repl_against(
        home.path(),
        "[provider]\nmax_retries = 0\n",
        &base,
        "/profile\n/profile list\n/profile work\n/quit\n",
    );
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    let cfg = home.path().join("c.toml");
    let root = home.path().join(".eclipse");
    assert!(
        text.contains("profile: default (the default profile)"),
        "{text}"
    );
    assert!(
        text.contains(&format!("config    {}", cfg.display())),
        "the file this process read, not the default one: {text}"
    );
    assert!(
        text.contains(&format!("home      {}", root.display())),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "sessions  {}",
            root.join("state/sessions").display()
        )),
        "{text}"
    );
    // `/profile list` is the same renderer `eclipse profiles list` prints.
    assert!(text.contains("--profile or ECLIPSE_PROFILE"), "{text}");
    // A name is refused, and the refusal names both ways to switch.
    assert!(text.contains("not switching to work"), "{text}");
    assert!(text.contains("`/new`"), "{text}");
    assert!(text.contains("`--profile work`"), "{text}");
}

/// `#229`: `/gateway` in a running session says what the long-lived process is doing — its state,
/// when it started, the port it serves and whether that port answers, the jobs behind it and the
/// newest run's outcome — and names the profile the *unit* was installed for, which is not
/// necessarily the one this session loaded. `/platforms` is the same report plus the truth about
/// platforms: there are none.
///
/// The unit is a scratch one and `systemctl` is a stand-in on `PATH`: the live unit on a real box
/// must never be the thing a test reads.
/// `#1189`: a moment fires once and the tick writes the retirement, so the next tick has nothing
/// to do and the file says what happened. The model call cannot connect on purpose — a failed run
/// still spent the moment, which is exactly the case a crash-then-repeat would get wrong.
/// `#1189`: the gate. The endpoint is dead on purpose — the first run fails, and that is fine: what
/// this proves is that a second tick with the same reading does not start anything at all, and a
/// changed reading does. `--force` is the way past the gate, so the anchor is rewound by hand
/// instead of forcing.
#[cfg(unix)]
#[test]
fn a_monitor_that_has_not_moved_skips_the_run() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\nmax_retries = 0\n",
    );
    let root = home.path().join(".eclipse");
    std::fs::create_dir_all(root.join("cron")).unwrap();
    let watch = home.path().join("watch.txt");
    std::fs::write(&watch, "a\n").unwrap();
    // A reading written here, with shell builtins only, not `/bin/cat`: the run gets no `PATH` to
    // find `cat` on, and a non-FHS host need not have that path at all (`#2088`, `#2289`).
    use std::os::unix::fs::PermissionsExt;
    let read = home.path().join("read");
    std::fs::write(
        &read,
        "#!/bin/sh\nwhile IFS= read -r line; do printf '%s\\n' \"$line\"; done < \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&read, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        root.join("cron/jobs.toml"),
        format!(
            "[[job]]\nname = \"watch\"\nschedule = \"every 1h\"\nprompt = \"say it\"\n\
             monitor = [\"{}\", \"{}\"]\n",
            read.display(),
            watch.display()
        ),
    )
    .unwrap();

    // The first reading always runs: "unchanged" against nothing would swallow a change that was
    // already there.
    let first = run(home.path(), &["cron", "run", "--json"]);
    let doc: serde_json::Value = serde_json::from_str(&stdout(&first)).unwrap();
    assert_eq!(doc["ran"], 1, "{doc}");

    // Rewind the anchor: an hour passed, so the job is due again — and the reading has not moved.
    let state = root.join("state/cron.json");
    let rewind = || {
        let mut doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        doc["jobs"]["watch"]["last_started_ms"] = serde_json::json!(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64
                - 7_200_000
        );
        std::fs::write(&state, serde_json::to_string(&doc).unwrap()).unwrap();
    };

    rewind();
    let second = run(home.path(), &["cron", "run", "--json"]);
    let doc: serde_json::Value = serde_json::from_str(&stdout(&second)).unwrap();
    assert_eq!(doc["skipped"], 1, "{doc}");
    assert_eq!(doc["ran"], 0, "{doc}");

    // The body moves: the next tick runs, and the prompt carries what moved.
    std::fs::write(&watch, "b\n").unwrap();
    rewind();
    let third = run(home.path(), &["cron", "run", "--json"]);
    let doc: serde_json::Value = serde_json::from_str(&stdout(&third)).unwrap();
    // The run starts again; its log is the failure, because the endpoint is dead. That the prompt
    // carried the reading is `prompt_with_note`'s unit test, one layer in.
    assert_eq!(doc["ran"], 1, "{doc}");
    assert_eq!(doc["skipped"], 0, "{doc}");
}

/// `#1189`: a `script` job starts no agent. The endpoint here cannot be reached on purpose, so a
/// model call would fail the run — and the run has to pass.
#[cfg(unix)]
#[test]
fn a_script_job_runs_with_no_agent_and_no_session() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\nmax_retries = 0\n",
    );
    let root = home.path().join(".eclipse");
    std::fs::create_dir_all(root.join("cron")).unwrap();
    std::fs::write(
        root.join("cron/jobs.toml"),
        "[[job]]\nname = \"disk\"\nschedule = \"every 1h\"\n\
         script = [\"/bin/sh\", \"-c\", \"echo forty-two\"]\n",
    )
    .unwrap();

    let out = run(home.path(), &["cron", "run", "--force", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["ran"], 1, "{doc}");
    assert_eq!(doc["jobs"][0]["ok"], true, "{doc}");
    let log = doc["jobs"][0]["log"].as_str().unwrap();
    let body = std::fs::read_to_string(log).unwrap();
    assert!(body.contains("forty-two"), "{body}");

    // No conversation was opened: a script job has no session.
    let store = std::fs::read_dir(root.join("state"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().contains("sessions"))
        })
        .unwrap_or(false);
    assert!(!store, "a script job created a session store");
}

#[cfg(unix)]
#[test]
fn a_once_job_fires_once_and_retires_itself() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\nmax_retries = 0\n",
    );
    let root = home.path().join(".eclipse");
    std::fs::create_dir_all(root.join("cron")).unwrap();
    std::fs::write(
        root.join("cron/jobs.toml"),
        "[[job]]\nname = \"one\"\nschedule = \"once 2026-01-01T07:30\"\nprompt = \"say it\"\n",
    )
    .unwrap();

    let first = run(home.path(), &["cron", "run", "--json"]);
    // `#2833`: the `--json` record carries the same outcome string `cron.json` does, so a `once`
    // job reads `fired` here too. It used to hardcode `ok`/`failed` and contradict the state file
    // the very next command reads back.
    let firstdoc: serde_json::Value = serde_json::from_str(&stdout(&first)).unwrap();
    let ran_outcome = firstdoc["jobs"][0]["outcome"].as_str().unwrap_or_default();
    assert!(
        ran_outcome.starts_with("fired"),
        "a once job's run record says it fired: {firstdoc}"
    );

    let out = run(home.path(), &["cron", "list", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let job = &doc["jobs"][0];
    assert_eq!(job["enabled"], false, "{doc}");
    let outcome = job["last_outcome"].as_str().unwrap_or_default();
    assert!(outcome.starts_with("fired"), "{doc}");

    // The moment is spent: the next tick has nothing to run.
    let again = run(home.path(), &["cron", "run", "--json"]);
    let doc: serde_json::Value = serde_json::from_str(&stdout(&again)).unwrap();
    assert_eq!(doc["ran"], 0, "{doc}");
}

#[cfg(unix)]
#[test]
fn gateway_in_the_repl_reports_the_unit_the_port_and_the_jobs() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("c.toml");
    let root = home.path().join(".eclipse");
    let unit = home
        .path()
        .join(".config/systemd/user/eclipse-gateway.service");
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::create_dir_all(root.join("cron")).unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    // A port nothing listens on: the answer has to be "down" without waiting for a timeout. Port 1,
    // not a `:0` bind that is dropped again — a released ephemeral port is free for a parallel
    // test's server to take before the probe, and then the row says "answers" (`#2227`). Nothing
    // in the suite binds port 1.
    let free = 1;
    std::fs::write(
        &cfg,
        format!("[provider]\nmax_retries = 0\n\n[web]\nport = {free}\n"),
    )
    .unwrap();
    std::fs::write(
        &unit,
        format!(
            "[Service]\nEnvironment=\"ECLIPSE_PROFILE=work\"\nEnvironment=\"ECLIPSE_CONFIG={}\"\n",
            cfg.display()
        ),
    )
    .unwrap();
    let jobs =
        "[[job]]\nname = \"brief\"\nschedule = \"daily 07:30\"\nprompt = \"say good morning\"\n";
    std::fs::write(root.join("cron/jobs.toml"), jobs).unwrap();
    std::fs::write(
        root.join("state/cron.json"),
        r#"{"jobs": {"brief": {"runs": 4, "last_started_ms": 1764400000000, "last_finished_ms": 1764400060000, "last_outcome": "ok"}}}"#,
    )
    .unwrap();

    // A stand-in systemctl: the unit is up, its start time is not on offer, and the pid is one
    // nobody has to own. `0` for the monotonic stamp is systemd's own word for "never", which is
    // how this test asserts "unknown age" rather than a number it cannot know.
    let bin = home.path().join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("systemctl");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho ActiveState=active\necho ActiveEnterTimestampMonotonic=0\necho ExecMainPID=4242\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (base, _server) = serve_turns(Some(Duration::from_millis(10)), "unused");
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--config", cfg.to_str().unwrap(), "--plain"])
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"/gateway\n/platforms\n/quit\n")
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);

    assert!(text.contains("gateway: up"), "{text}");
    assert!(
        text.contains("  up for    unknown"),
        "systemd offered no start time, so none is claimed: {text}"
    );
    assert!(text.contains("  pid       4242"), "{text}");
    assert!(
        text.contains(&format!("  port      127.0.0.1:{free} — down")),
        "the port comes from the config the unit names: {text}"
    );
    assert!(
        text.contains("1 scheduled, 1 enabled") && text.contains("newest run brief: ok"),
        "{text}"
    );
    assert!(
        text.contains("profile work") && text.contains("not this session's (this one is default"),
        "the unit's own profile, not this session's: {text}"
    );
    assert!(
        text.contains("platforms: none configured"),
        "`/platforms` says there are none: {text}"
    );
    // Read-only: the jobs file the report read is byte-identical afterwards.
    assert_eq!(
        std::fs::read_to_string(root.join("cron/jobs.toml")).unwrap(),
        jobs,
        "the verb wrote the jobs file it was reporting on"
    );
}

/// Accept one connection, but not for ever (`#1979`): a run that exits before it makes the request
/// the mock was built to answer used to leave the server thread blocked in `accept()`, so the
/// test's `join()` hung the whole binary instead of failing. The deadline turns that into a panic
/// the test reports, with the child's own output already in hand.
fn accept_within(listener: &std::net::TcpListener) -> std::net::TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no request arrived within 20s: the run exited before it asked"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    }
}

/// Serve a tool call and then a reply, handing back the request bodies the CLI sent. The
/// second body is what the runtime sent after running (or refusing) the tool, which is how a
/// test can see the tool's result without knowing the session format.
fn serve_tool_then_reply(
    tool: &str,
    args: &str,
    content: &str,
) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel::<String>();
    let tool = tool.to_string();
    let args = args.to_string();
    let content = content.to_string();
    let handle = std::thread::spawn(move || {
        for turn in 0..2 {
            let mut s = accept_within(&listener);
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut chunk).unwrap();
                if n == 0 {
                    return;
                }
                req.extend_from_slice(&chunk[..n]);
            }
            let split = req.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let head = String::from_utf8_lossy(&req[..split]).to_ascii_lowercase();
            let want: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut body = req[split..].to_vec();
            while body.len() < want {
                let n = s.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            let _ = tx.send(String::from_utf8_lossy(&body).into_owned());

            let reply = if turn == 0 {
                serde_json::json!({"choices": [{
                    "message": {"role": "assistant", "content": null, "tool_calls": [{
                        "id": "c1", "type": "function",
                        "function": {"name": tool, "arguments": args}
                    }]},
                    "finish_reason": "tool_calls"
                }]})
                .to_string()
            } else {
                serde_json::json!({"choices": [
                    {"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}
                ]})
                .to_string()
            };
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    (base, rx, handle)
}

/// A REPL-shaped endpoint: the composer asks the provider for its model list before the first
/// turn, so a stub that answers exactly two connections answers the wrong two. This one answers
/// every `GET` with a model list, the first `POST` with a tool call and the second with `content`,
/// and hands back each `POST` **whole** — head and body — because the assertion these tests make is
/// about what the model was sent, and the composer's requests must not be assumed to carry a
/// `content-length`.
fn serve_tool_for_repl(
    tool: &str,
    args: &str,
    content: &str,
) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel::<String>();
    let tool = tool.to_string();
    let args = args.to_string();
    let content = content.to_string();
    listener.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut posts = 0;
        while posts < 2 && std::time::Instant::now() < deadline {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&chunk[..n]),
                }
            }
            // Whatever follows the head: with a `content-length` it is the body, and a client that
            // chunks is read to the end of what it sent rather than to a header it did not write.
            loop {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&chunk[..n]),
                }
            }
            let head = String::from_utf8_lossy(&req[..req.len().min(64)]).to_ascii_lowercase();
            let text = String::from_utf8_lossy(&req).to_ascii_lowercase();
            let reply = if head.starts_with("get") {
                serde_json::json!({"data": [{"id": "m"}]}).to_string()
            } else if !text.contains("\"tools\":") {
                // The composer asks the model to name the session before the first turn. A stub
                // that answered that with a tool call would spend the scripted turn on a title.
                serde_json::json!({"choices": [
                    {"message": {"role": "assistant", "content": "a session"}, "finish_reason": "stop"}
                ]})
                .to_string()
            } else {
                posts += 1;
                let _ = tx.send(String::from_utf8_lossy(&req).into_owned());
                if posts == 1 {
                    serde_json::json!({"choices": [{
                        "message": {"role": "assistant", "content": null, "tool_calls": [{
                            "id": "c1", "type": "function",
                            "function": {"name": tool, "arguments": args}
                        }]},
                        "finish_reason": "tool_calls"
                    }]})
                    .to_string()
                } else {
                    serde_json::json!({"choices": [
                        {"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}
                    ]})
                    .to_string()
                }
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (base, rx, handle)
}

/// Run `run hi` against `base` with `config_toml`, stdin closed so nothing can be typed at an
/// approval prompt.
fn run_against(home: &std::path::Path, config_toml: &str, base: &str) -> Output {
    let cfg = home.join("c.toml");
    std::fs::write(&cfg, config_toml).unwrap();
    Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--config", cfg.to_str().unwrap(), "run", "hi"])
        // The tool workspace is the working directory, so run inside the temp home and keep
        // the test's files inside it: `read_file` refuses anything outside on purpose.
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("TERM", "xterm-256color")
        .env("ECLIPSE_BASE_URL", base)
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// `[cli] approval = "auto"` is the `--yes` flag written down: a tool whose policy is `ask`
/// runs instead of waiting for a prompt that a script can never answer.
#[test]
fn approval_auto_runs_a_tool_whose_policy_is_ask() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "FILE-CONTENT-BY-NOX").unwrap();
    let (base, bodies, server) = serve_tool_then_reply("read_file", "{\"path\":\"a.txt\"}", "done");
    let out = run_against(
        home.path(),
        "[tools]\nread_file = \"ask\"\n[cli]\napproval = \"auto\"\n",
        &base,
    );
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 2, "one tool call, one follow-up");
    assert!(
        sent[1].contains("FILE-CONTENT-BY-NOX"),
        "the tool should have run; the model was sent: {}",
        sent[1]
    );
}

/// The same tool under the default `ask` policy, with no terminal to prompt on: it must be
/// `#869`: with no keyboard the call is left undecided, not "declined". A pipe that ends,
/// `/dev/null` and a task with no terminal all read EOF, and reading that as a refusal told the
/// model a person had said no — the run then "succeeded" with the tool never executed.
#[test]
fn approval_ask_with_no_keyboard_defers_instead_of_declining() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "FILE-CONTENT-BY-NOX").unwrap();
    let tool_call = serde_json::json!({"choices": [{
        "message": {"role": "assistant", "content": null, "tool_calls": [{
            "id": "c1", "type": "function",
            "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}
        }]},
        "finish_reason": "tool_calls"
    }]})
    .to_string();
    let (base, server) = serve_bodies(vec![tool_call]);
    let out = run_against(home.path(), "[tools]\nread_file = \"ask\"\n", &base);
    let seen = server.join().unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "a call nobody answered is a run that stopped: {out:?}"
    );
    assert_eq!(
        seen.len(),
        1,
        "the turn did not continue after the deferral"
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        !said.contains("declined to run"),
        "the model was told a person refused: {said}"
    );
}

/// `#1415`: this test used to pin the opposite — `[cli] markdown = true` forcing ANSI through a
/// pipe — while the manual promised what the renderer could not deliver: a pipe "you get the raw
/// markdown source with no escape codes at all" (`docs/USER.md`). The setting can turn rendering
/// *off*; it cannot turn a terminal on, because `markdown::render` emits SGR unconditionally and
/// what a redirect captures has to stay readable (`docs/USER.md` on `markdown = true`).
#[test]
fn markdown_does_not_escape_a_pipe_even_when_the_config_forces_it() {
    let (base, server) = serve_one_reply("**bold** word");
    let home = tempfile::tempdir().unwrap();
    let out = run_against(home.path(), "[cli]\nmarkdown = true\n", &base);
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(
        !text.contains("\u{1b}["),
        "a pipe gets characters, not escapes: {text:?}"
    );
    assert!(
        text.contains("**bold**"),
        "the markers are what a reader of the redirected file can use: {text:?}"
    );
}

#[test]
fn a_run_budget_of_zero_is_refused_rather_than_silently_read_as_one() {
    // No config file is needed: the flag is checked before the config is loaded, so the
    // refusal is about the number the user typed, not about the setup.
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["run", "--max-iterations", "0", "hi"]);
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("at least 1"), "{err}");
}

#[test]
fn the_run_command_documents_its_budget_flag() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["run", "--help"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("--max-iterations"),
        "{}",
        stdout(&out)
    );
}

/// `#3015`: `eclipse run --timeout N` is the per-run override of the turn's wall clock, and the
/// help says what it does and that 0 is the way to say "no limit".
#[test]
fn the_run_command_documents_its_turn_timeout_flag() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["run", "--help"]);
    assert!(out.status.success(), "{out:?}");
    let help = stdout(&out);
    assert!(help.contains("--timeout"), "{help}");
    assert!(
        help.contains("wall clock"),
        "the flag says which clock it bounds: {help}"
    );
}

// ---- M16: the front door ---------------------------------------------------------------
//
// A fresh install must be able to reach a working `eclipse` without hand-editing TOML. These
// drive the real binary with piped answers against a local server, so they test the prompts,
// the files written, and that the config those files make actually runs.

/// A server that answers `GET /models` with `models` and `POST` (chat) with `content`.
/// Serves `accepts` connections, then stops: the test never waits on a request it did not make.
fn serve_models_and_replies(
    models: &[&str],
    content: &str,
    accepts: usize,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let ids: Vec<String> = models.iter().map(|m| (*m).to_string()).collect();
    let content = content.to_string();
    // Fail fast rather than hang the suite when the count is wrong: a test that blocks on a
    // request nobody makes is worse than a test that fails.
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let handle = std::thread::spawn(move || {
        let mut served = 0;
        while served < accepts && std::time::Instant::now() < deadline {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            served += 1;
            s.set_nonblocking(false).unwrap();
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&chunk[..n]),
                }
            }
            let head = String::from_utf8_lossy(&req).to_ascii_lowercase();
            let reply = if head.starts_with("get") {
                let rows: Vec<String> = ids
                    .iter()
                    .map(|id| format!("{{\"id\":\"{id}\"}}"))
                    .collect();
                format!("{{\"data\":[{}]}}", rows.join(","))
            } else {
                serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": content},
                                 "finish_reason": "stop"}]
                })
                .to_string()
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (base, handle)
}

/// Like [`serve_models_and_replies`], but it also hands back the `Authorization` header of every
/// request it saw — the observable `#2829` needs, because the defect is a key that was *sent* to an
/// endpoint the person had just typed a blank answer for.
fn serve_models_recording_auth(
    models: &[&str],
    accepts: usize,
) -> (
    String,
    Arc<std::sync::Mutex<Vec<String>>>,
    std::thread::JoinHandle<()>,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let ids: Vec<String> = models.iter().map(|m| (*m).to_string()).collect();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = seen.clone();
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let handle = std::thread::spawn(move || {
        let mut served = 0;
        while served < accepts && std::time::Instant::now() < deadline {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            served += 1;
            s.set_nonblocking(false).unwrap();
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&chunk[..n]),
                }
            }
            let text = String::from_utf8_lossy(&req).to_string();
            for line in text.lines() {
                if line.to_ascii_lowercase().starts_with("authorization:") {
                    recorded.lock().unwrap().push(line.trim().to_string());
                }
            }
            let reply = if text.to_ascii_lowercase().starts_with("get") {
                let rows: Vec<String> = ids
                    .iter()
                    .map(|id| format!("{{\"id\":\"{id}\"}}"))
                    .collect();
                format!("{{\"data\":[{}]}}", rows.join(","))
            } else {
                serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": "ok"},
                                 "finish_reason": "stop"}]
                })
                .to_string()
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (base, seen, handle)
}

/// `#2832`: `verify --detect-only --json` and `--save --json` printed the bare `Recipe` while every
/// other `--json` path printed a report carrying `verdict` — so a caller that switches on `verdict`
/// (as the module's own doc comment promises it can) got a missing field on the one outcome that
/// had succeeded. The document is the envelope now, with `unverified`, the same word the exit code
/// `2` carries.
#[test]
fn verify_detect_only_json_carries_the_verdict_every_other_path_does() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("package.json"),
        r#"{"name":"probe","scripts":{"test":"true"}}"#,
    )
    .unwrap();

    let out = run(
        home.path(),
        &[
            "verify",
            "--detect-only",
            "--json",
            project.to_str().unwrap(),
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "--detect-only proves nothing, so it exits unverified: {out:?}"
    );
    let text = stdout(&out);
    let doc: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("not one JSON document: {e}\n{text}"));
    assert_eq!(
        doc["verdict"], "unverified",
        "the object says what the exit code says: {doc}"
    );
    assert!(
        doc["recipe"].is_object(),
        "and the recipe it proposes is still in it: {doc}"
    );
    assert!(
        doc["phases"].as_array().is_some_and(|p| p.is_empty()),
        "an empty list, not a missing key: {doc}"
    );
    // The other `--json` paths answer with the same keys — that is what makes one code path work.
    let bare = run(
        home.path(),
        &["verify", "--json", "/nonexistent-eclipse-verify-root"],
    );
    let bare_doc: serde_json::Value = serde_json::from_str(&stdout(&bare)).unwrap();
    for key in ["root", "recipe", "verdict", "phases", "error"] {
        assert!(
            doc.get(key).is_some() && bare_doc.get(key).is_some(),
            "both documents carry `{key}`: {doc} / {bare_doc}"
        );
    }
}

/// `eclipse` with something on stdin (the wizard, and the first-run question).
fn run_with_stdin(home: &std::path::Path, args: &[&str], input: &str) -> Output {
    run_with_env_stdin(home, &[], args, input)
}

/// The same, with a few extra variables — `ECLIPSE_BASE_URL` for a preset whose address a test has
/// to point at a stub.
fn run_with_env_stdin(
    home: &std::path::Path,
    extra: &[(&str, &str)],
    args: &[&str],
    input: &str,
) -> Output {
    use std::process::Stdio;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eclipse"));
    cmd.args(args)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1");
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn setup_turns_a_fresh_install_into_a_working_one() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small", "big"], "hello from the model", 2);

    // provider preset, url, key (none), model by its number, wire profile, tools, search (none),
    // audio (none), comfyui (none), dashboard
    let answers = format!("1\n{base}\n\n2\n1\n1\n\n\n\ny\n");
    let out = run_with_stdin(home.path(), &["setup"], &answers);
    assert!(out.status.success(), "{out:?}");

    let cfg = home.path().join(".eclipse/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(text.contains(&format!("base_url = \"{base}\"")), "{text}");
    assert!(text.contains("model = \"big\""), "picked by number: {text}");
    assert!(text.contains("profile = \"openai\""), "{text}");
    assert!(
        text.contains("write_file = \"ask\""),
        "the standard preset is the default: {text}"
    );
    // The file stays settings-only: no paragraph was written into it by the wizard, and the
    // three header lines are all the prose there is.
    assert!(text.contains("# What one does, and what it accepts: `eclipse config docs`"));
    assert!(
        !text.contains("Any OpenAI-compatible"),
        "the explanation moved to the manual: {text}"
    );
    // The dashboard token is a secret in .env, never in the config.
    let dotenv = home.path().join(".eclipse/.env");
    let secrets = std::fs::read_to_string(&dotenv).unwrap();
    assert!(secrets.contains("ECLIPSE_WEB_AUTH_TOKEN="), "{secrets}");
    assert!(!text.contains("ECLIPSE_WEB_AUTH_TOKEN="), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in [&cfg, &dotenv] {
            let mode = std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", f.display());
        }
    }

    // ...and the config it wrote is one the real program can run a prompt with.
    let run = run_with_stdin(home.path(), &["run", "hi"], "");
    server.join().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert!(stdout(&run).contains("hello from the model"), "{run:?}");
}

#[test]
fn setup_offers_ollama_cloud_and_writes_only_the_token() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small"], "ok", 1);

    // preset 3 (Ollama Cloud), the token, the model typed by hand, tools, search, audio (none),
    // comfyui (none), dashboard.
    // `ECLIPSE_BASE_URL` stands in for the cloud's address so the probe has somewhere to answer;
    // the preset is what decides the profile and the key variable.
    let answers = "3\ntok-cloud\ngpt-oss:120b\n\n\n\n\nn\n";
    let out = run_with_env_stdin(
        home.path(),
        &[("ECLIPSE_BASE_URL", &base)],
        &["setup"],
        answers,
    );
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");

    let cfg = home.path().join(".eclipse/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        text.contains("profile = \"ollama-cloud\""),
        "the preset writes the profile: {text}"
    );
    assert!(
        text.contains("api_key_env = \"OLLAMA_API_KEY\""),
        "the variable is the cloud's own: {text}"
    );
    assert!(
        !text.contains("tok-cloud"),
        "the secret never lands in the config: {text}"
    );

    let dotenv = home.path().join(".eclipse/.env");
    let secrets = std::fs::read_to_string(&dotenv).unwrap();
    assert!(
        secrets.contains("OLLAMA_API_KEY=tok-cloud"),
        "the token is in .env under the variable the config names: {secrets}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&dotenv).unwrap().permissions().mode() & 0o777,
            0o600,
            "the secrets file stays private"
        );
    }
}

/// `#642`: a cloud that cannot be reached yet is still an install. The token is asked for before
/// the probe, and a failed probe is reported and never blocks the write — the same rule M16 set
/// for a local server that is not up.
#[test]
fn setup_writes_ollama_cloud_even_when_the_probe_cannot_answer() {
    let home = tempfile::tempdir().unwrap();
    // Nothing listens on port 9: the probe is refused at once rather than timing out.
    let answers = "3\ntok-cloud\ntyped-by-hand\n\n\n\n\nn\n";
    let out = run_with_env_stdin(
        home.path(),
        &[("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")],
        &["setup"],
        answers,
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("could not list models"),
        "the failure is said out loud: {out:?}"
    );
    let text = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    assert!(text.contains("model = \"typed-by-hand\""), "{text}");
    assert!(text.contains("profile = \"ollama-cloud\""), "{text}");
}

/// `#1726`: the answers the wizard's probes got are written down, so `config check` can say later
/// that the file and the machine have drifted apart — which nothing could say while they lived only
/// in one run's scrollback.
#[test]
fn setup_records_what_each_probe_answered_and_config_check_names_the_drift() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small"], "hello", 1);

    // provider preset, url, key (none), model 1, wire profile 1, tools 1, search (none),
    // audio (none), comfyui (none), dashboard n; the second endpoint is EOF.
    let answers = format!("1\n{base}\n\n1\n1\n1\n\n\n\nn\n");
    let out = run_with_stdin(home.path(), &["setup"], &answers);
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");

    let record = home.path().join(".eclipse/state/setup.json");
    let text = std::fs::read_to_string(&record).expect("setup writes the record");
    assert!(
        text.contains("\"connection\":\"provider\""),
        "the provider is one of the recorded connections: {text}"
    );
    assert!(
        text.contains(&format!("\"url\":\"{base}\"")),
        "the address that was probed, not the file's later spelling: {text}"
    );
    assert!(text.contains("\"answered\":true"), "{text}");

    // The file moves on — a hand edit, or a later `config set` — and the record is now stale.
    let cfg = home.path().join(".eclipse/config.toml");
    let edited = std::fs::read_to_string(&cfg).unwrap().replace(
        &format!("base_url = \"{base}\""),
        "base_url = \"http://127.0.0.1:1/v1\"",
    );
    std::fs::write(&cfg, edited).unwrap();

    let check = run(home.path(), &["config", "check"]);
    let said = stdout(&check);
    assert!(
        check.status.success(),
        "a moved address is not a failure: {said}"
    );
    assert!(
        said.contains(&format!("setup recorded {base} on ")),
        "the record is quoted with its day: {said}"
    );
    assert!(
        said.contains("the config now says http://127.0.0.1:1/v1"),
        "and against what the file says now: {said}"
    );
}

/// `#1726`: a provider that did not answer is recorded with the reason, and `config check` warns
/// about it rather than leaving the install to find out mid-turn — the wizard writes the address
/// anyway, so this is the one failing probe a person has to be able to see again.
#[test]
fn setup_records_a_provider_that_did_not_answer_and_config_check_warns_about_it() {
    let home = tempfile::tempdir().unwrap();
    // Nothing listens on port 9: the probe is refused at once rather than timing out.
    let answers = "3\ntok-cloud\ntyped-by-hand\n\n\n\n\nn\n";
    let out = run_with_env_stdin(
        home.path(),
        &[("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")],
        &["setup"],
        answers,
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("could not list models"),
        "said out loud at setup time: {out:?}"
    );

    let record = std::fs::read_to_string(home.path().join(".eclipse/state/setup.json")).unwrap();
    assert!(record.contains("\"answered\":false"), "{record}");
    assert!(
        record.contains("\"detail\":\""),
        "the reason is kept, not just the verdict: {record}"
    );

    let check = run(home.path(), &["config", "check"]);
    let said = stdout(&check);
    assert!(
        said.contains("warn:"),
        "the provider is the loud one: {said}"
    );
    assert!(
        said.contains("setup recorded http://127.0.0.1:9/v1 on ")
            && said.contains("as not answering"),
        "{said}"
    );
    assert!(
        said.contains("eclipse setup` again"),
        "and it names what re-records it: {said}"
    );
}

/// `#641`: a config that still says `profile = "llamacpp"` loads, and `config check` names the new
/// word without failing — a rename that breaks every existing config is a rename nobody installs
/// twice.
#[test]
fn config_check_names_the_llamacpp_alias_and_does_not_fail() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
    std::fs::write(
        home.path().join(".eclipse/config.toml"),
        "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
         profile = \"llamacpp\"\n\n[tools]\nworkspace_root = \"/tmp\"\n",
    )
    .unwrap();

    let out = run(home.path(), &["config", "check"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains("pre-0.19.0 spelling of `custom`"),
        "the alias is named: {text}"
    );

    let strict = run(home.path(), &["config", "check", "--strict"]);
    assert!(
        strict.status.success(),
        "the alias is not a failure: {strict:?} {}",
        stdout(&strict)
    );
}

/// `#641`: `setup` can add a second endpoint as a named route. It probes that endpoint for its
/// models, writes the block at the end of the file (nothing above it moves), puts the key in
/// `.env` under a variable derived from the route's name, and the route then answers a turn.
#[test]
fn setup_adds_a_second_endpoint_as_a_named_route() {
    let home = tempfile::tempdir().unwrap();
    let (main, main_server) = serve_models_and_replies(&["main-model"], "from the main", 1);
    let (aux, aux_server) = serve_models_and_replies(&["aux-model"], "from the aux route", 2);

    // preset 1, main url, no key, model 1, wire profile 1, tools, search, audio (none),
    // comfyui (none), dashboard n, second endpoint y, name aux, aux url, key, model 1, profile 1.
    let answers = format!("1\n{main}\n\n1\n1\n\n\n\n\nn\ny\naux\n{aux}\nsk-aux\n1\n1\n");
    let out = run_with_stdin(home.path(), &["setup"], &answers);
    main_server.join().unwrap();
    assert!(out.status.success(), "{out:?}");

    let cfg = home.path().join(".eclipse/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        text.contains("[[provider.route]]"),
        "a route block, not a key: {text}"
    );
    let block = text.split("[[provider.route]]").nth(1).unwrap_or("");
    assert!(block.contains("name = \"aux\""), "{text}");
    assert!(block.contains(&format!("base_url = \"{aux}\"")), "{text}");
    assert!(
        block.contains("model = \"aux-model\""),
        "picked by number: {text}"
    );
    assert!(block.contains("profile = \"custom\""), "{text}");
    assert!(
        block.contains("api_key_env = \"AUX_API_KEY\""),
        "the key has its own variable: {text}"
    );
    assert!(
        !text.contains("sk-aux"),
        "the secret is not in the config: {text}"
    );

    let secrets = std::fs::read_to_string(home.path().join(".eclipse/.env")).unwrap();
    assert!(secrets.contains("AUX_API_KEY=sk-aux"), "{secrets}");

    // The second endpoint answers a turn, which is the only proof the block is a working route.
    let run = run(
        home.path(),
        &["run", "--route", "aux", "--max-iterations", "1", "hi"],
    );
    aux_server.join().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert!(stdout(&run).contains("from the aux route"), "{run:?}");
}

/// `#2829`: the second-endpoint prompt says "API key for it (empty = none)", and the probe used to
/// fall back to the *primary* provider's `ECLIPSE_API_KEY` from `.env` anyway — so the key for one
/// endpoint was sent as a Bearer header to a different `base_url` the person had just typed. An
/// empty answer is the caller saying this endpoint has no key.
#[test]
fn a_second_endpoint_with_no_key_typed_is_probed_with_no_key() {
    let home = tempfile::tempdir().unwrap();
    let (main, main_server) = serve_models_and_replies(&["main-model"], "from the main", 1);
    let (aux, aux_auth, aux_server) = serve_models_recording_auth(&["aux-model"], 1);

    // The main endpoint's key is in `.env` before the run, which is the whole trap: it belongs to
    // the primary provider and to no other endpoint.
    let eclipse = home.path().join(".eclipse");
    std::fs::create_dir_all(&eclipse).unwrap();
    std::fs::write(eclipse.join(".env"), "ECLIPSE_API_KEY=sk-primary\n").unwrap();

    // preset 1, main url, keep the key it found, model 1, wire profile 1, tools, search, audio
    // (none), comfyui (none), dashboard n, second endpoint y, name aux, aux url, key (blank!),
    // model 1, profile 1.
    let answers = format!("1\n{main}\n\n1\n1\n\n\n\n\nn\ny\naux\n{aux}\n\n1\n1\n");
    let out = run_with_stdin(home.path(), &["setup"], &answers);
    main_server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    aux_server.join().unwrap();

    let seen = aux_auth.lock().unwrap().clone();
    assert!(
        !seen.iter().any(|h| h.contains("sk-primary")),
        "the primary provider's key was sent to the new endpoint: {seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|h| h.to_ascii_lowercase().contains("bearer")),
        "an endpoint with no key gets no Authorization header: {seen:?}"
    );

    // And the route is still written, keyless — the block names no key variable to resolve.
    let text = std::fs::read_to_string(eclipse.join("config.toml")).unwrap();
    let block = text.split("[[provider.route]]").nth(1).unwrap_or("");
    assert!(block.contains("name = \"aux\""), "{text}");
    assert!(
        !block.contains("api_key_env"),
        "no key variable is named for a keyless route: {text}"
    );
}

/// A SearXNG that answers `accepts` requests with one canned JSON answer. Enough for `setup`'s
/// probe and a `web_search` call; nothing else about the instance is simulated.
fn serve_searxng(
    status: &'static str,
    body: &'static str,
    accepts: usize,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let handle = std::thread::spawn(move || {
        let mut served = 0;
        while served < accepts && std::time::Instant::now() < deadline {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            served += 1;
            s.set_nonblocking(false).unwrap();
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&chunk[..n]),
                }
            }
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, handle)
}

#[test]
fn setup_writes_the_search_url_only_when_the_instance_answers() {
    const ANSWER: &str =
        r#"{"results":[{"title":"T","url":"https://example.invalid","content":"C"}]}"#;

    // It answers: the section is written with the URL that was probed.
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small"], "ok", 1);
    let (search, searx) = serve_searxng("200 OK", ANSWER, 1);
    // provider preset, url, key, model, wire profile, tools, search, audio (none), comfyui (none),
    // dashboard
    let answers = format!("1\n{base}\n\n1\n1\n1\n{search}\n\n\ny\n");
    let out = run_with_stdin(home.path(), &["setup"], &answers);
    server.join().unwrap();
    searx.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    let section = text
        .split("[search]")
        .nth(1)
        .and_then(|rest| rest.split("\n[").next())
        .expect("a [search] section");
    assert!(section.contains(&format!("url = \"{search}\"")), "{text}");

    // It does not answer: the key is left empty and the refusal is said out loud, because a
    // `[search] url` that points at nothing is a tool that fails on every call.
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small"], "ok", 1);
    let (dead, searx) = serve_searxng("403 Forbidden", "", 1);
    let answers = format!("1\n{base}\n\n1\n1\n1\n{dead}\n\n\ny\n");
    let out = run_with_stdin(home.path(), &["setup"], &answers);
    server.join().unwrap();
    searx.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("did not answer") && stdout(&out).contains("format=json"),
        "the wizard says why: {out:?}"
    );
    let text = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    let section = text
        .split("[search]")
        .nth(1)
        .and_then(|rest| rest.split("\n[").next())
        .expect("a [search] section");
    assert!(
        section.contains("url = \"\""),
        "a dead instance is not written: {text}"
    );
}

#[test]
fn setup_writes_the_audio_section_only_when_the_silent_clip_probe_answers() {
    fn serve_stt(
        status: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut s = accept_within(&listener);
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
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
                }
            }
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            raw
        });
        (base, handle)
    }

    // 1. Answers the 1s silent clip: writes `[audio] transcribe = "aux-audio"` and the route.
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small"], "ok", 1);
    let (stt, stt_handle) = serve_stt("200 OK", r#"{"text":""}"#);
    // url, key, model, wire profile, tools, search (none), audio url, audio model,
    // comfyui (none), dashboard
    let answers = format!("1\n{base}\n\n1\n1\n1\n\n{stt}\nwhisper-large-v3\n\ny\n");
    let out = run_with_stdin(home.path(), &["setup"], &answers);
    server.join().unwrap();
    let raw_probe = stt_handle.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let head = String::from_utf8_lossy(&raw_probe[..raw_probe.len().min(512)]);
    assert!(head.contains("POST /v1/audio/transcriptions"), "{head}");
    assert!(head.contains("filename=\"probe.wav\""), "{head}");
    let text = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    assert!(text.contains("transcribe = \"aux-audio\""), "{text}");
    assert!(text.contains("name = \"aux-audio\""), "{text}");
    assert!(text.contains(&format!("base_url = \"{stt}\"")), "{text}");
    assert!(text.contains("model = \"whisper-large-v3\""), "{text}");

    // 2. Does not answer: says so plainly and leaves `[audio] transcribe = ""`.
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small"], "ok", 1);
    let (dead_stt, stt_handle) = serve_stt("503 Service Unavailable", "");
    let answers = format!("1\n{base}\n\n1\n1\n1\n\n{dead_stt}\nwhisper-1\n\ny\n");
    let out = run_with_stdin(home.path(), &["setup"], &answers);
    server.join().unwrap();
    let _ = stt_handle.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("did not answer the 1s silent clip"),
        "setup must say plainly when it does not answer: {out:?}"
    );
    let text = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    assert!(
        text.contains("transcribe = \"\"") && !text.contains("name = \"aux-audio\""),
        "a dead STT endpoint must not be written: {text}"
    );
}

#[test]
fn setup_with_a_profile_writes_its_overlay_and_leaves_the_base_alone() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["work-model"], "hello from the profile", 2);

    // provider preset, url, key (none), model by its number, wire profile, tools, search (none),
    // audio (none), comfyui (none). No dashboard question: the dashboard reads the base config, so
    // a profile has nothing to say about it.
    let answers = format!("1\n{base}\n\n1\n1\n1\n\n\n\n");
    let out = run_with_stdin(home.path(), &["--profile", "work", "setup"], &answers);
    assert!(out.status.success(), "{out:?}");

    let overlay = home.path().join(".eclipse/profiles/work/config.toml");
    let text = std::fs::read_to_string(&overlay).unwrap();
    assert!(text.contains(&format!("base_url = \"{base}\"")), "{text}");
    assert!(text.contains("model = \"work-model\""), "{text}");
    assert!(
        text.contains("A profile overlay"),
        "a profile starts from the overlay starter: {text}"
    );
    assert!(
        !text.contains("# eclipse configuration"),
        "a profile must not restate the whole config: {text}"
    );
    // The base config was never touched: a profile is the exception, not the rule.
    assert!(!home.path().join(".eclipse/config.toml").exists());

    // ...and the profile it wrote is one the real program can run a prompt with.
    let run = run_with_stdin(home.path(), &["--profile", "work", "run", "hi"], "");
    server.join().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert!(stdout(&run).contains("hello from the profile"), "{run:?}");
}

#[test]
fn setup_keeps_the_token_and_everything_it_was_not_asked_about() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small"], "ok", 1);
    let answers = format!("1\n{base}\n\n1\n1\n1\n\n\n\ny\n");
    assert!(run_with_stdin(home.path(), &["setup"], &answers)
        .status
        .success());
    server.join().unwrap();

    let cfg = home.path().join(".eclipse/config.toml");
    let dotenv = home.path().join(".eclipse/.env");
    let token = |p: &std::path::Path| {
        std::fs::read_to_string(p)
            .unwrap()
            .lines()
            .find(|l| l.starts_with("ECLIPSE_WEB_AUTH_TOKEN="))
            .unwrap()
            .to_string()
    };
    let first_token = token(&dotenv);
    // Something the wizard never asks about, written by hand before the second run.
    let edited = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("timeout_secs = 120", "timeout_secs = 999");
    std::fs::write(&cfg, &edited).unwrap();

    // Second run: keep the preset, the URL and the model, add a key, keep the rest. The saved URL is
    // the first run's server, and that one has stopped: the re-run keeps the address it was given
    // even with nothing answering it, which is the point of the empty line (`#2288` — a second
    // server here was started and its address thrown away, so its thread only waited out the
    // accept deadline).
    let answers = "1\n\nsk-typed\n\n\n\n\n\n\n\n";
    let out = run_with_stdin(home.path(), &["setup"], answers);
    assert!(out.status.success(), "{out:?}");

    let text = std::fs::read_to_string(&cfg).unwrap();
    assert_eq!(
        token(&dotenv),
        first_token,
        "the dashboard token must survive"
    );
    assert!(
        text.contains("timeout_secs = 999"),
        "unrelated lines survive: {text}"
    );
    assert!(text.contains("api_key_env = \"ECLIPSE_API_KEY\""), "{text}");
    let secrets = std::fs::read_to_string(&dotenv).unwrap();
    assert!(secrets.contains("ECLIPSE_API_KEY=sk-typed"), "{secrets}");
    // The key itself never lands in the config.
    assert!(!text.contains("sk-typed"), "{text}");
}

#[test]
fn setup_keeps_a_deny_policy_and_a_profile_it_cannot_name() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["small"], "ok", 1);
    let answers = format!("1\n{base}\n\n1\n1\n1\n\n\n\ny\n");
    assert!(run_with_stdin(home.path(), &["setup"], &answers)
        .status
        .success());
    server.join().unwrap();

    // Two things the wizard's own questions cannot express, written by hand: a tool it will not
    // offer (`write_file`/`fetch` denied) and a wire profile a plugin declares, which this build
    // cannot name and so used to overwrite with `openai` (#586).
    let cfg = home.path().join(".eclipse/config.toml");
    let hand_set = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("write_file = \"ask\"", "write_file = \"deny\"")
        .replace("fetch = \"ask\"", "fetch = \"deny\"")
        .replace("profile = \"openai\"", "profile = \"acme\"");
    assert!(hand_set.contains("write_file = \"deny\""), "{hand_set}");
    assert!(hand_set.contains("profile = \"acme\""), "{hand_set}");
    std::fs::write(&cfg, &hand_set).unwrap();

    // Second run, and every answer is Enter: nothing was decided, so nothing may be rewritten. The
    // saved URL is the first run's server, which has stopped — the same dead probe the previous
    // test reads, and no second server to start and throw away (`#2288`).
    let out = run_with_stdin(home.path(), &["setup"], "1\n\n\n\n\n\n\n\n\n\n\n");
    assert!(out.status.success(), "{out:?}");

    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        text.contains("write_file = \"deny\""),
        "a hand-set deny survives Enter: {text}"
    );
    assert!(
        text.contains("fetch = \"deny\""),
        "a hand-set deny survives Enter: {text}"
    );
    assert!(
        text.contains("profile = \"acme\""),
        "the profile a plugin declares survives Enter: {text}"
    );
    // And the summary does not claim a preset it did not apply.
    let out_text = stdout(&out);
    assert!(
        out_text.contains("tools     kept ("),
        "the summary says what is in force: {out_text}"
    );
}

#[test]
fn bare_eclipse_with_nothing_configured_says_what_to_do_and_does_not_hang() {
    let home = tempfile::tempdir().unwrap();
    // No stdin at all: this is the cron/pipe case, and it must fail fast rather than block.
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    let out_text = stdout(&out);
    assert!(
        err.contains("eclipse setup") || out_text.contains("eclipse setup"),
        "it must name the fix: {err} {out_text}"
    );
    assert!(
        !out_text.contains("nothing was written"),
        "no config may be invented"
    );
    assert!(!home.path().join(".eclipse/config.toml").exists());
}

#[test]
fn the_first_run_question_can_set_everything_up_in_one_go() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models_and_replies(&["only-model"], "hi", 1);
    // provider preset, "y" answers the first-run question, then the wizard's nine answers
    // (search, audio and comfyui are one each, and the dashboard is the last).
    let answers = format!("y\n1\n{base}\n\n1\n1\n1\n\n\n\nn\n");
    let out = run_with_stdin(home.path(), &[], &answers);
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    assert!(text.contains(&format!("base_url = \"{base}\"")), "{text}");
    assert!(text.contains("model = \"only-model\""), "{text}");
    // Dashboard declined: the config must still load. The starter refers to
    // ${ECLIPSE_WEB_AUTH_TOKEN}, so the token is written regardless — the answer only decides
    // what the wizard tells you about. `config show` loading is what proves it.
    assert!(stdout(&out).contains("dashboard left alone"), "{out:?}");
    let show = run_with_stdin(home.path(), &["config", "show"], "");
    assert!(show.status.success(), "{show:?}");
}

// ---- M2: the layered context files ------------------------------------------------------
//
// The claim under test is the whole point of the milestone: a file on disk reaches the model's
// system prompt, in a documented order, labelled with where it came from — and the agent can
// write one back.

/// A repository with a root and a nested directory, and every context file a profile can have.
fn context_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repo");
    let leaf = repo.join("crates/app");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&leaf).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
    std::fs::write(repo.join("AGENT.md"), "REPO RULE: use the Makefile").unwrap();
    std::fs::write(leaf.join("AGENT.md"), "LEAF RULE: this crate is no_std").unwrap();

    // The context files live in `memory/`, one folder, while the config sits at the root.
    let cfgdir = home.path().join(".eclipse");
    let memdir = cfgdir.join("memory");
    std::fs::create_dir_all(&memdir).unwrap();
    std::fs::write(memdir.join("AGENT.md"), "GLOBAL RULE: answer in English").unwrap();
    std::fs::write(memdir.join("USER.md"), "USER FACT: Max runs two servers").unwrap();
    std::fs::write(
        memdir.join("MEMORY.md"),
        "MEMORY FACT: prefers local inference",
    )
    .unwrap();
    std::fs::write(
        cfgdir.join("config.toml"),
        format!(
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \"{}\"\n",
            leaf.display()
        ),
    )
    .unwrap();
    (home, repo, leaf)
}

/// One reply, with the request body handed back for inspection.
fn serve_capturing(content: &str) -> (String, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let body = serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}]
    })
    .to_string();
    let handle = std::thread::spawn(move || {
        let mut s = accept_within(&listener);
        let mut req = Vec::new();
        let mut chunk = [0u8; 4096];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            req.extend_from_slice(&chunk[..n]);
        }
        let split = req.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = String::from_utf8_lossy(&req[..split]).to_ascii_lowercase();
        let want: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        let mut body_bytes = req[split..].to_vec();
        while body_bytes.len() < want {
            let n = s.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            body_bytes.extend_from_slice(&chunk[..n]);
        }
        write!(
            s,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        String::from_utf8_lossy(&body_bytes).into_owned()
    });
    (base, handle)
}

#[test]
fn every_context_file_reaches_the_model_labelled_and_in_order() {
    let (home, repo, _leaf) = context_fixture();
    let cfg = home.path().join(".eclipse/config.toml");
    let (base, server) = serve_capturing("ok");
    let text = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("http://127.0.0.1:9/v1", &base);
    std::fs::write(&cfg, text).unwrap();

    let out = run(home.path(), &["run", "hi"]);
    let sent = server.join().unwrap();
    assert!(out.status.success(), "{out:?}");

    let body: serde_json::Value = serde_json::from_str(&sent).unwrap();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert_eq!(body["messages"][0]["role"], "system");

    // Every layer is there...
    for needle in [
        "GLOBAL RULE: answer in English",
        "REPO RULE: use the Makefile",
        "LEAF RULE: this crate is no_std",
        "USER FACT: Max runs two servers",
        "MEMORY FACT: prefers local inference",
    ] {
        assert!(system.contains(needle), "{needle} missing from:\n{system}");
    }
    // ...in the documented order: global, repo, leaf, user, memory.
    let at = |needle: &str| system.find(needle).unwrap_or_else(|| panic!("{needle}"));
    assert!(at("GLOBAL RULE") < at("REPO RULE"), "global before project");
    assert!(
        at("REPO RULE") < at("LEAF RULE"),
        "outermost project file first"
    );
    assert!(
        at("LEAF RULE") < at("USER FACT"),
        "instructions before the user model"
    );
    assert!(at("USER FACT") < at("MEMORY FACT"), "memory last");
    // ...and each file layer is labelled with its own path, so a bad rule is traceable.
    assert!(system.contains(&format!(
        "## AGENT.md ({})",
        repo.join("AGENT.md").display()
    )));
    assert!(system.contains(&format!(
        "## USER.md ({})",
        home.path().join(".eclipse/memory/USER.md").display()
    )));
    // The storage format is not what the model reads.
    assert!(
        !system.contains('§'),
        "MEMORY.md is injected as a list, not as the file"
    );
    assert!(
        system.contains("- MEMORY FACT: prefers local inference"),
        "{system}"
    );
}

/// `#268`: a save from the dashboard's editor is a save of the file the prompt reads, so the next
/// run's system message contains it — proved on the request body, not on the screen.
///
/// The save goes through `context_files::write_file`, which is the function `POST /api/context`
/// calls; the route's own tests prove that wiring. What this test adds is the other half: that what
/// lands on disk is what the model is told on the next turn, with no restart and no cache in the
/// way.
#[test]
fn a_save_from_the_dashboard_reaches_the_next_system_prompt() {
    let (home, _repo, leaf) = context_fixture();
    let cfg_path = home.path().join(".eclipse/config.toml");

    // Point the fixture's provider at a server that hands the request body back.
    let (base, server) = serve_capturing("ok");
    let text = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("http://127.0.0.1:9/v1", &base);
    std::fs::write(&cfg_path, text).unwrap();

    // The dashboard's view of the same configuration: the file it was started with, read with the
    // same `HOME` a run gets.
    let env = |key: &str| match key {
        "HOME" => Some(home.path().display().to_string()),
        _ => None,
    };
    let cfg = eclipse_core::config::Config::load_with_profile(Some(&cfg_path), None, &env)
        .expect("the fixture's config loads");

    let user = eclipse_core::context_files::write_file(
        &cfg,
        &env,
        eclipse_core::context_files::Which::User,
        "USER FACT: edited in the browser\n",
    )
    .expect("a legal save");
    // The row it answered with is the file it wrote, and nothing outside the fixture moved.
    assert!(
        user.path.starts_with(home.path()),
        "{}",
        user.path.display()
    );
    assert_eq!(
        std::fs::read_to_string(&user.path).unwrap(),
        "USER FACT: edited in the browser\n"
    );

    let out = run(home.path(), &["run", "hi"]);
    let sent = server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let body: serde_json::Value = serde_json::from_str(&sent).unwrap();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("USER FACT: edited in the browser"),
        "the saved line is in the prompt:\n{system}"
    );
    assert!(
        !system.contains("USER FACT: Max runs two servers"),
        "the line it replaced is gone:\n{system}"
    );
    // And the workspace's own rules are still there: a save to one file is not a reset of the others.
    assert!(
        system.contains("LEAF RULE: this crate is no_std"),
        "{system}"
    );
    let _ = leaf;
}

#[test]
fn context_show_prints_what_would_be_injected() {
    let (home, repo, _leaf) = context_fixture();
    let out = run(home.path(), &["context", "show"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    // One line per layer, with a path and a character count.
    assert!(text.contains("AGENT.md"), "{text}");
    assert!(
        text.contains(&repo.join("AGENT.md").display().to_string()),
        "{text}"
    );
    assert!(text.contains("chars"), "{text}");
    assert!(text.contains("USER.md"), "{text}");
    assert!(text.contains("MEMORY.md"), "{text}");
    assert!(text.contains("# total:"), "{text}");
    // ...and then the prompt itself, which is the thing being explained.
    assert!(text.contains("REPO RULE: use the Makefile"), "{text}");
    assert!(text.contains("## USER.md"), "{text}");
}

#[test]
fn context_show_prints_the_skills_index_with_byte_counts_and_the_drop_notes() {
    let (home, _repo, _leaf) = context_fixture();
    let skills = home.path().join(".eclipse/skills");
    for (name, desc) in [("backup", "back up the notes"), ("deploy", "ship it")] {
        std::fs::create_dir_all(skills.join(name)).unwrap();
        std::fs::write(
            skills.join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\nSTEPS for {name}\n"),
        )
        .unwrap();
    }
    std::fs::create_dir_all(skills.join("nameless")).unwrap();
    std::fs::write(
        skills.join("nameless/SKILL.md"),
        "---\ndescription: x\n---\nbody\n",
    )
    .unwrap();

    let out = run(home.path(), &["context", "show"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("skills index"), "{text}");
    assert!(text.contains("bytes"), "{text}");
    assert!(text.contains("## Skills"), "{text}");
    assert!(text.contains("- backup: back up the notes"), "{text}");
    assert!(
        !text.contains("STEPS for backup"),
        "the body is not injected: {text}"
    );
    assert!(
        text.find("MEMORY FACT").unwrap() < text.find("## Skills").unwrap(),
        "the index follows MEMORY.md: {text}"
    );
    assert!(text.contains("# skill `nameless` is broken"), "{text}");

    // The budget covers the preamble, so a fixed number here would break every time the wording
    // changes — which is exactly what happened when the preamble became an instruction (`#1197`).
    // Take the uncapped size from the run above and spend all but the smallest entry.
    let total: usize = text
        .lines()
        .find(|line| line.contains("skills index —"))
        .and_then(|line| line.split('—').nth(1))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .expect("the index line names its own size");
    assert!(total > 0);
    let cfg = home.path().join(".eclipse/config.toml");
    let tight = format!(
        "{}\n[skills]\nindex_budget_chars = {}\n",
        std::fs::read_to_string(&cfg).unwrap(),
        total - 6
    );
    std::fs::write(&cfg, tight).unwrap();
    let out = run(home.path(), &["context", "show"]);
    let text = stdout(&out);
    assert!(
        text.contains(&format!("# skills index budget: {} chars", total - 6)),
        "{text}"
    );
    assert!(text.contains("left out 1 of 2 skills"), "{text}");
    assert!(
        text.contains("- backup:") && !text.contains("- deploy:"),
        "{text}"
    );
}

/// A home with a config whose workspace is a temp directory of its own, so a `.eclipse/skills`
/// in the checkout running the tests cannot leak in. Returns the shared skills directory.
fn skills_home() -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \"{}\"\n",
            workspace.display()
        ),
    );
    let skills = home.path().join(".eclipse/skills");
    (home, skills)
}

fn write_skill(dir: &std::path::Path, name: &str, text: &str) {
    std::fs::create_dir_all(dir.join(name)).unwrap();
    std::fs::write(dir.join(name).join("SKILL.md"), text).unwrap();
}

#[test]
fn skills_list_names_source_and_path_and_says_why_a_skill_is_broken_and_who_won() {
    let (home, shared) = skills_home();
    write_skill(
        &shared,
        "backup",
        "---\nname: backup\ndescription: shared copy\n---\nbody\n",
    );
    write_skill(&shared, "nameless", "---\ndescription: x\n---\nbody\n");
    let profile = home.path().join(".eclipse/profiles/work/skills");
    write_skill(
        &profile,
        "backup",
        "---\nname: backup\ndescription: profile copy\n---\nbody\n",
    );
    write_skill(
        &home.path().join("ws/.eclipse/skills"),
        "deploy",
        "---\nname: deploy\ndescription: ship\n---\nbody\n",
    );

    let out = run(home.path(), &["--profile", "work", "skills", "list"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("3 found, 1 broken"), "{text}");
    let winner = profile.join("backup/SKILL.md").display().to_string();
    let loser = shared.join("backup/SKILL.md").display().to_string();
    assert!(text.contains(&format!("profile:work  {winner}")), "{text}");
    assert!(
        text.contains(&format!("shadows: {loser} (shared)")),
        "{text}"
    );
    assert!(text.contains("workspace"), "{text}");
    assert!(text.contains("BROKEN: missing `name`"), "{text}");

    let out = run(
        home.path(),
        &["--profile", "work", "skills", "list", "--json"],
    );
    let listed: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let backup = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "backup")
        .unwrap();
    assert_eq!(backup["source"], "profile:work");
    assert_eq!(backup["description"], "profile copy");
    assert_eq!(backup["shadows"][0]["source"], "shared");
}

#[test]
fn skills_view_prints_a_real_hermes_skill_and_the_files_it_ships() {
    // A verbatim `latest-news-search` skill from Hermes, with its nested `metadata.hermes`
    // frontmatter, committed for the core tests and reused here.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../eclipse-core/tests/fixtures/hermes-skill/SKILL.md");
    let text = std::fs::read_to_string(&fixture).unwrap_or_else(|e| {
        panic!(
            "the Hermes fixture is missing ({}): {e}. It is committed at \
             crates/eclipse-core/tests/fixtures/hermes-skill/SKILL.md",
            fixture.display()
        )
    });
    let (home, shared) = skills_home();
    write_skill(&shared, "latest-news-search", &text);
    std::fs::create_dir_all(shared.join("latest-news-search/references")).unwrap();
    std::fs::write(shared.join("latest-news-search/references/sources.md"), "s").unwrap();

    let out = run(home.path(), &["skills", "view", "latest-news-search"]);
    assert!(out.status.success(), "{out:?}");
    let shown = stdout(&out);
    assert!(shown.contains("latest-news-search"), "{shown}");
    assert!(shown.contains("description:"), "{shown}");
    assert!(shown.contains("references/sources.md"), "{shown}");

    let out = run(home.path(), &["skills", "view", "nope"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("Available: latest-news-search"), "{err}");
}

#[test]
fn skills_validate_fails_naming_each_broken_skill_and_passes_when_there_are_none() {
    let (home, shared) = skills_home();
    write_skill(&shared, "fine", "---\nname: fine\n---\nbody\n");
    let out = run(home.path(), &["skills", "validate"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("ok: 1 skill(s)"), "{}", stdout(&out));

    write_skill(
        &shared,
        "unclosed",
        "---\nname: unclosed\nbody never closes\n",
    );
    write_skill(&shared, "empty", "---\nname: empty\n---\n\n");
    let out = run(home.path(), &["skills", "validate"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("broken: unclosed"), "{text}");
    assert!(text.contains("broken: empty"), "{text}");
    assert!(!text.contains("broken: fine"), "{text}");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("2 problem(s)"), "{err}");
}

#[test]
fn the_memory_tool_writes_the_profiles_memory_file() {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (base, bodies, server) = serve_tool_then_reply(
        "memory",
        r#"{"action":"add","text":"Max prefers to be told when a command changes state"}"#,
        "noted",
    );
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n[tools]\nworkspace_root = \"{}\"\n",
            workspace.display()
        ),
    );

    let out = run(home.path(), &["run", "remember this"]);
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");

    let memory = home.path().join(".eclipse/memory/MEMORY.md");
    let stored = std::fs::read_to_string(&memory).unwrap();
    assert!(
        stored.contains("Max prefers to be told when a command changes state"),
        "{stored}"
    );
    // The model is told what happened: turn 1 is the first request, turn 2 carries the result.
    let _first = bodies.recv().unwrap();
    let second = bodies.recv().unwrap();
    assert!(second.contains("memory:"), "{second}");
    // ...and so is the person watching (tool output goes to stderr, like every other tool).
    let shown = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(shown.contains("memory:"), "{shown}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&memory).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the memory file is private");
    }
}

#[test]
fn the_memory_tool_refuses_past_the_budget_and_says_what_is_stored() {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let cfgdir = home.path().join(".eclipse");
    let memdir = cfgdir.join("memory");
    std::fs::create_dir_all(&memdir).unwrap();
    // Two thirds of a tiny budget is already gone.
    std::fs::write(memdir.join("MEMORY.md"), "a".repeat(30)).unwrap();

    let (base, _bodies, server) = serve_tool_then_reply(
        "memory",
        r#"{"action":"add","text":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#,
        "ok",
    );
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \"{}\"\n\
             [user]\nmemory_budget_chars = 40\n",
            workspace.display()
        ),
    );

    let out = run(home.path(), &["run", "remember more"]);
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let stored = std::fs::read_to_string(memdir.join("MEMORY.md")).unwrap();
    assert_eq!(stored.trim(), "a".repeat(30), "the refusal wrote nothing");
    let shown = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(shown.contains("memory is full"), "{shown}");
}

#[test]
fn memory_list_and_prune_work_on_the_profile_file() {
    let home = tempfile::tempdir().unwrap();
    let cfgdir = home.path().join(".eclipse");
    let memdir = cfgdir.join("memory");
    std::fs::create_dir_all(&memdir).unwrap();
    write_config(home.path(), "[user]\nmemory_budget_chars = 40\n");
    let memory = memdir.join("MEMORY.md");
    std::fs::write(
        &memory,
        "oldest entry here\n§\nmiddle entry here\n§\nnewest one\n",
    )
    .unwrap();

    let listed = run(home.path(), &["memory", "list"]);
    assert!(listed.status.success(), "{listed:?}");
    let text = stdout(&listed);
    assert!(text.contains("3 entries"), "{text}");
    assert!(text.contains("1. oldest entry here"), "{text}");

    let pruned = run(home.path(), &["memory", "prune"]);
    assert!(pruned.status.success(), "{pruned:?}");
    let after = std::fs::read_to_string(&memory).unwrap();
    assert!(after.contains("newest one"), "the newest survives: {after}");
    assert!(
        !after.contains("oldest entry here"),
        "the oldest goes first: {after}"
    );
    assert!(stdout(&pruned).contains("pruned"), "{pruned:?}");
}

#[test]
fn a_context_file_over_the_total_budget_is_dropped_and_said_so() {
    let (home, _repo, _leaf) = context_fixture();
    let cfg = home.path().join(".eclipse/config.toml");
    let text = format!(
        "{}\n[agent]\ncontext_files_budget_chars = 60\n",
        std::fs::read_to_string(&cfg).unwrap()
    );
    // `[agent]` has to come before other table headers to stay in the root table.
    let text = text.replace("[agent]", "");
    let text = format!("[agent]\ncontext_files_budget_chars = 60\n{text}");
    std::fs::write(&cfg, text).unwrap();

    let out = run(home.path(), &["context", "show"]);
    assert!(out.status.success(), "{out:?}");
    let shown = stdout(&out);
    assert!(
        shown.contains("dropped") && shown.contains("budget"),
        "the drop is never silent: {shown}"
    );
}

/// The tools a plain config registers, and how many of them it offers to the model.
///
/// Read from the registry the listing is drawn from — `runtime::registry_for`, the one the agent
/// itself is built with, given the same `HOME` a run gets — not from `tools list --json`. A
/// baseline derived from the command under test moves with its bugs: a listing that dropped or
/// doubled a row kept every delta below green, and the count never said which tools it counted.
/// The `tools list` tests assert their numbers as a delta from this, so adding a built-in still
/// moves one baseline instead of breaking a hardcoded integer in every listing test (`#2086`,
/// `#2287`).
#[cfg(unix)]
fn plain_tools() -> (Vec<String>, usize) {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n[tools]\n",
    );
    let env = |key: &str| match key {
        "HOME" => Some(home.path().display().to_string()),
        _ => None,
    };
    let cfg_path = home.path().join(".eclipse/config.toml");
    let cfg = eclipse_core::config::Config::load_with_profile(Some(&cfg_path), None, &env)
        .expect("the plain config loads");
    let plugins = eclipse_core::plugins::load(&[], &[]);
    let mut problems = Vec::new();
    let workspace = cfg.workspace_root(&env);
    let registry =
        eclipse_core::runtime::registry_for(&cfg, &plugins, &workspace, &env, &mut problems);
    (registry.names(), registry.advertised_names().len())
}

#[cfg(unix)]
#[test]
fn tools_list_shows_policy_provenance_and_whether_the_model_is_offered_a_tool() {
    let home = tempfile::tempdir().unwrap();
    write_plugin(
        home.path(),
        "greeter",
        "name = \"greeter\"\nversion = \"0.1.0\"\n\
         [[tool]]\nname = \"greet\"\ndescription = \"Say hello\"\n\
         command = [\"true\"]\npolicy = \"allow\"\n",
    );
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
         [plugins]\nenabled = [\"greeter\"]\ntrust = [\"greeter:greet\"]\n\
         [tools]\ndisabled = [\"shell\"]\n",
    );

    let out = run(home.path(), &["tools", "list"]);
    assert!(out.status.success(), "{out:?}");
    let listed = stdout(&out);

    // Every built-in is there, with the policy the defaults give it. Spacing is collapsed before
    // comparing: the columns are padding, and the fact under test is name, policy, source.
    let flat = |text: &str| {
        text.lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    for row in [
        "read_file allow builtin yes",
        "view_image allow builtin yes",
        "write_file allow builtin yes",
        "patch allow builtin yes",
        "execute_code ask builtin yes",
        "fetch ask builtin yes",
        "script ask builtin yes",
        "search_files allow builtin yes",
        "memory ask builtin yes",
        "skill_view allow builtin yes",
        "skill_manage ask builtin yes",
        "delegate ask builtin yes",
        "cronjob_manage ask builtin yes",
        "session_search allow builtin yes",
        // `#657`: the one built-in with no policy key in the file — it writes one row in the
        // session store and nothing else, so it is registered `allow` and always offered.
        "plan allow builtin yes",
        // `#1729`: the second, for the same reason — it reads the manual that ships beside the
        // config and the checkout the install marker records, and writes nothing at all.
        "docs allow builtin yes",
    ] {
        assert!(flat(&listed).contains(row), "{row} missing from:\n{listed}");
    }
    // A plugin's tool says which plugin.
    assert!(
        flat(&listed).contains("greet allow plugin:greeter yes"),
        "{listed}"
    );
    // Disabled is not the same as denied, and the listing says which.
    assert!(listed.contains("no (disabled)"), "{listed}");
    // The counts are a delta from a plain config, not a number to edit whenever a built-in is
    // added: the plugin contributes one tool of its own, and `shell` is disabled here and so
    // leaves the offered set — the two cancel out (`#2086`).
    let (tools, offered) = plain_tools();
    assert!(
        listed.contains(&format!(
            "{} tools, {} offered to the model",
            tools.len() + 1,
            offered
        )),
        "{listed}"
    );

    // --json is the same facts, machine-readable.
    let out = run(home.path(), &["tools", "list", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let described: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let by_name = |name: &str| {
        described
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing"))
            .clone()
    };
    assert_eq!(by_name("greet")["source"], "plugin:greeter");
    assert_eq!(by_name("greet")["policy"], "allow");
    assert_eq!(by_name("greet")["advertised"], true);
    assert_eq!(by_name("shell")["advertised"], false);
    assert_eq!(
        by_name("shell")["policy"],
        "ask",
        "disabled is not a policy change"
    );
}

/// `#2714`: the advertised schemas are the largest thing in a fresh request, so the listing says
/// what each tool costs and what the block adds up to — the number "defer this one" is a decision
/// against. The column is the schema as it goes on the wire: name, description and parameters,
/// JSON-encoded, counted in bytes.
#[cfg(unix)]
#[test]
fn tools_list_says_what_each_schema_costs_and_what_the_block_adds_up_to() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n[tools]\n",
    );

    let out = run(home.path(), &["tools", "list"]);
    assert!(out.status.success(), "{out:?}");
    let listed = stdout(&out);
    assert!(listed.contains("BYTES"), "no cost column:\n{listed}");

    // The total is the sum of the advertised rows, and it is a real number rather than a stub.
    let described: serde_json::Value =
        serde_json::from_str(&stdout(&run(home.path(), &["tools", "list", "--json"]))).unwrap();
    let rows = described.as_array().unwrap();
    let expected: usize = rows
        .iter()
        .filter(|d| d["advertised"] == true)
        .map(|d| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": d["name"],
                    "description": d["description"],
                    "parameters": d["parameters"],
                }
            })
            .to_string()
            .len()
        })
        .sum();
    assert!(
        expected > 1000,
        "a stock install's schemas are tens of kilobytes, not nothing: {expected}"
    );
    assert!(
        listed.contains(&format!("{expected} bytes of schema advertised")),
        "the header does not carry the total the rows add up to {expected}:\n{listed}"
    );

    // Every row carries a byte figure of its own, in the column the header names.
    let header = listed
        .lines()
        .find(|l| l.contains("BYTES"))
        .expect("the BYTES header");
    let at = header.find("BYTES").unwrap();
    let read_file = listed
        .lines()
        .find(|l| l.starts_with("read_file"))
        .unwrap_or_else(|| panic!("no read_file row:\n{listed}"));
    let digits: String = read_file[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let said: usize = digits.parse().unwrap_or(0);
    let real = rows.iter().find(|d| d["name"] == "read_file").unwrap();
    let real_bytes = serde_json::json!({
        "type": "function",
        "function": {
            "name": real["name"],
            "description": real["description"],
            "parameters": real["parameters"],
        }
    })
    .to_string()
    .len();
    assert_eq!(
        said, real_bytes,
        "the read_file row says {said} bytes, the schema is {real_bytes}:\n{listed}"
    );

    // And `context show` names the same total, beside the other budgets it prints.
    let shown = stdout(&run(home.path(), &["context", "show"]));
    assert!(
        shown.contains("# tool schemas:") && shown.contains("bytes across"),
        "context show does not name what the tool block costs:\n{shown}"
    );
    assert!(
        shown.contains(&format!("{expected} bytes across")),
        "context show disagrees with tools list about the total {expected}:\n{shown}"
    );
}

#[cfg(unix)]
#[test]
fn tools_list_json_carries_the_row_the_dashboard_pane_draws() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
         [tools]\ndeferred = [\"shell\"]\n",
    );
    let out = run(home.path(), &["tools", "list", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let rows = rows.as_array().expect("a list of rows");
    let shell = rows
        .iter()
        .find(|d| d["name"] == "shell")
        .unwrap_or_else(|| panic!("no shell row"));
    // `#2997`: the row the pane draws is the row `--json` prints — the descriptor's own fields
    // plus what it costs and why it is hidden — so the two surfaces cannot answer differently.
    assert_eq!(shell["state"], "deferred", "{shell}");
    assert_eq!(shell["advertised"], false, "{shell}");
    assert!(
        shell["matched_by"].as_str().unwrap().contains("shell"),
        "the deferred row names the pattern that hides it: {shell}"
    );
    assert!(
        shell["reason"]
            .as_str()
            .unwrap()
            .contains("`[tools] deferred`"),
        "the row says why it is hidden: {shell}"
    );
    assert!(
        shell["bytes"].as_u64().expect("a byte cost") > 0,
        "the row carries its wire cost: {shell}"
    );
    // An offered tool is hidden by nothing, and the field is empty rather than absent.
    let read = rows.iter().find(|d| d["name"] == "read_file").unwrap();
    assert_eq!(read["state"], "offered", "{read}");
    assert_eq!(read["reason"], "", "{read}");
    assert!(read["matched_by"].is_null(), "{read}");
    // A name that is not in the deferred list is not marked deferred by a source pattern either.
    let deferred_names: Vec<&str> = rows
        .iter()
        .filter(|d| d["state"] == "deferred")
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(
        deferred_names.contains(&"shell"),
        "the deferred set is `shell` and the bridge: {deferred_names:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_deferred_tool_is_listed_as_deferred_and_adds_exactly_three_offered_tools() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
         [tools]\ndeferred = [\"shell\", \"note_*\"]\n",
    );
    // `note_*` matches nothing, and saying so is the point: a pattern that silently defers
    // nothing is a tool the operator believes is out of the prompt.
    let out = run(home.path(), &["tools", "list"]);
    assert!(out.status.success(), "{out:?}");
    let listed = stdout(&out);
    // A pattern that matches nothing is a warning, not a row: it is a mistake in the file, so it
    // goes where the other problems go.
    let warned = stderr(&out);
    assert!(
        warned.contains("matches no registered tool: note_*"),
        "{warned}"
    );
    // Deferred, not disabled: the policy is untouched and the tool is still there. `#2714` added a
    // BYTES column between OFFERED and the description, so this reads the row's own fields rather
    // than assuming the description follows the word `deferred` — the column is not a fixed width.
    let shell_row = listed
        .lines()
        .find(|l| l.starts_with("shell "))
        .unwrap_or_else(|| panic!("no shell row:\n{listed}"));
    let fields: Vec<&str> = shell_row.split_whitespace().collect();
    assert_eq!(
        &fields[..4],
        ["shell", "ask", "builtin", "deferred"],
        "the policy is untouched and the tool is still there: {shell_row}"
    );
    assert!(
        shell_row.contains("Run a command"),
        "the description is beside its own row: {shell_row}"
    );
    // One built-in is deferred and the three tools that reach it are registered: the deferred one
    // leaves the offered set and the bridge joins it, so the deltas against a plain config are +3
    // registered and +2 offered (`#2086`).
    let (tools, offered) = plain_tools();
    assert!(
        listed.contains(&format!(
            "{} tools, {} offered to the model",
            tools.len() + 3,
            offered + 2
        )),
        "{listed}"
    );
    assert!(listed.contains("tool_search"), "{listed}");
    assert!(listed.contains("tool_describe"), "{listed}");
    assert!(listed.contains("tool_call"), "{listed}");

    // Without a deferral the three are not registered at all: no tokens for nothing to reach.
    let plain = tempfile::tempdir().unwrap();
    write_config(
        plain.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n[tools]\n",
    );
    let listed = stdout(&run(plain.path(), &["tools", "list"]));
    assert!(!listed.contains("tool_search"), "{listed}");
    // With nothing deferred there is no bridge to add, so the plain config's own counts appear
    // unchanged (`#2086`) — and the listing has to name exactly the registry's tools, once each:
    // a row the command dropped or doubled is the bug, not a moved baseline (`#2287`).
    assert!(
        listed.contains(&format!(
            "{} tools, {offered} offered to the model",
            tools.len()
        )),
        "{listed}"
    );
    let out = run(plain.path(), &["tools", "list", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let described: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let named: Vec<String> = described
        .as_array()
        .expect("a list of descriptors")
        .iter()
        .map(|row| {
            row["name"]
                .as_str()
                .expect("every row names its tool")
                .to_string()
        })
        .collect();
    assert_eq!(
        named, tools,
        "`tools list --json` and the registry disagree about what is registered"
    );

    // A deferred tool is in the schema's `$defs` and not in its `oneOf`, like a disabled one:
    // the document says what may be called and still describes what may not.
    let out = run(home.path(), &["tools", "schema"]);
    assert!(out.status.success(), "{out:?}");
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let branches = doc["oneOf"].as_array().unwrap();
    assert!(!branches
        .iter()
        .any(|b| b["properties"]["name"]["const"] == "shell"));
    assert!(branches
        .iter()
        .any(|b| b["properties"]["name"]["const"] == "tool_call"));
    assert!(
        doc["$defs"]["shell"].is_object(),
        "still described in $defs"
    );
}

#[cfg(unix)]
#[test]
fn tools_schema_is_one_document_and_leaves_disabled_tools_out_of_its_branches() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
         [tools]\ndisabled = [\"shell\"]\n",
    );
    let out = run(home.path(), &["tools", "schema"]);
    assert!(out.status.success(), "{out:?}");
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();

    assert_eq!(
        doc["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(doc["$id"], "urn:eclipse:tools");
    let branches: Vec<&str> = doc["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["properties"]["name"]["const"].as_str().unwrap())
        .collect();
    assert!(
        branches.contains(&"read_file") && branches.contains(&"memory"),
        "{branches:?}"
    );
    assert!(
        !branches.contains(&"shell"),
        "a disabled tool is not a branch"
    );
    // Its arguments schema is still described: the tool exists, this configuration just does
    // not offer it.
    assert!(doc["$defs"]["shell"].is_object(), "{:?}", doc["$defs"]);
    // Every $ref resolves into $defs.
    for b in doc["oneOf"].as_array().unwrap() {
        let r = b["properties"]["arguments"]["$ref"].as_str().unwrap();
        let name = r.strip_prefix("#/$defs/").expect("a local ref");
        assert!(doc["$defs"].get(name).is_some(), "{r} does not resolve");
    }
    // The schema is a usable description of the arguments, not just names.
    let read = &doc["$defs"]["read_file"];
    assert_eq!(read["type"], "object");
    assert!(read["properties"]["path"]["type"] == "string", "{read:#?}");
}

#[cfg(unix)]
#[test]
fn a_disabled_tool_is_neither_offered_to_the_model_nor_run_when_the_model_asks_anyway() {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (base, bodies, server) = serve_tool_then_reply(
        "shell",
        r#"{"command":"touch canary.txt"}"#,
        "I could not run it",
    );
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \"{}\"\nshell = \"allow\"\ndisabled = [\"shell\"]\n",
            workspace.display()
        ),
    );

    let out = run(home.path(), &["run", "make a file"]);
    server.join().unwrap();
    assert!(
        out.status.success(),
        "the run survives a refused call: {out:?}"
    );

    let first = bodies.recv().unwrap();
    let body: serde_json::Value = serde_json::from_str(&first).unwrap();
    let offered: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(
        !offered.contains(&"shell"),
        "not advertised even though its policy is allow: {offered:?}"
    );
    assert!(offered.contains(&"read_file"), "{offered:?}");

    // The model asked anyway — a hallucinated call gets a refusal that names the reason.
    let second = bodies.recv().unwrap();
    assert!(
        second.contains("disabled in the config"),
        "the refusal says why: {second}"
    );
    assert!(
        !workspace.join("canary.txt").exists(),
        "the command never ran"
    );
}

#[test]
fn a_disabled_entry_that_names_nothing_is_reported_rather_than_ignored() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
         [tools]\ndisabled = [\"shel\"]\n",
    );
    let out = run(home.path(), &["tools", "list"]);
    assert!(out.status.success(), "{out:?}");
    let warned = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(warned.contains("shel"), "{warned}");
    assert!(warned.contains("Available:"), "{warned}");
}

/// A server that answers `GET /models` with the given ids and refuses everything else.
fn serve_models(ids: &[&str]) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let body = serde_json::json!({
        "object": "list",
        "data": ids.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>(),
    })
    .to_string();
    let handle = std::thread::spawn(move || {
        let mut s = accept_within(&listener);
        let mut req = Vec::new();
        let mut chunk = [0u8; 2048];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s.read(&mut chunk).unwrap();
            if n == 0 {
                return;
            }
            req.extend_from_slice(&chunk[..n]);
        }
        let head = String::from_utf8_lossy(&req).to_ascii_lowercase();
        assert!(head.starts_with("get "), "the listing is a GET:\n{head}");
        assert!(head.contains("/v1/models"), "{head}");
        let out = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(out.as_bytes());
    });
    (base, handle)
}

#[test]
fn models_lists_what_the_endpoint_serves_and_marks_the_configured_one() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_models(&["small-model", "big-model"]);
    write_config(
        home.path(),
        &format!("[provider]\nbase_url = \"{base}\"\nmodel = \"big-model\"\n"),
    );
    let out = run(home.path(), &["models"]);
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let listed = stdout(&out);
    assert!(listed.contains("1) small-model"), "{listed}");
    assert!(
        listed.contains("* 2) big-model"),
        "the configured one is marked: {listed}"
    );
    // Numbered, so `/model 1` inside the interface means the same thing.
    assert!(
        listed.contains("`*` is what this configuration uses"),
        "{listed}"
    );
}

#[test]
fn a_run_with_model_sends_that_model_and_leaves_the_config_alone() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_capturing("hi");
    let cfg = format!("[provider]\nbase_url = \"{base}\"\nmodel = \"the-configured-one\"\n");
    write_config(home.path(), &cfg);

    let out = run(
        home.path(),
        &["--model", "chosen-for-this-run", "run", "hello"],
    );
    let sent = server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let body: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(body["model"], "chosen-for-this-run", "{body}");

    // The file is not the switch: `--model` is per run.
    let after = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    assert_eq!(after, cfg, "the config must be untouched");
}

#[test]
fn the_plain_prompt_still_answers_on_a_pipe() {
    // The menu needs a terminal; a pipe must keep working, because that is what a script and
    // every other test in this file drives.
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    // `rm` is the class of command the prompt exists for; `true` would simply run.
    let (base, bodies, server) =
        serve_tool_then_reply("shell", r#"{"command":"rm -rf build"}"#, "ok");
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \"{}\"\nshell = \"ask\"\n",
            workspace.display()
        ),
    );
    let out = run_with_stdin(home.path(), &["run", "go"], "s\n");
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let shown = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        shown.contains("[y/s/N]"),
        "the prompt names the three answers: {shown}"
    );
    let _first = bodies.recv().unwrap();
    let second = bodies.recv().unwrap();
    assert!(
        !second.contains("declined"),
        "`s` is one of the two ways to say yes: {second}"
    );
}

/// The other half of the same rule, and the reason people were declining the harness: a command
/// that cannot destroy anything must run without a question. Without this, "only dangerous
/// commands ask" is a claim no test holds.
#[test]
fn an_ordinary_command_runs_without_asking_anything() {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("work");
    std::fs::create_dir_all(&workspace).unwrap();
    let (base, bodies, server) = serve_tool_then_reply("shell", r#"{"command":"ls -la"}"#, "ok");
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \"{}\"\nshell = \"ask\"\n",
            workspace.display()
        ),
    );
    let out = run_with_stdin(home.path(), &["run", "go"], "\n");
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let shown = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !shown.contains("[y/s/N]"),
        "`ls` is not a decision: {shown}"
    );
    let _first = bodies.recv().unwrap();
    let second = bodies.recv().unwrap();
    assert!(!second.contains("declined"), "it ran: {second}");
}

#[test]
fn continue_reopens_the_newest_session_so_it_carries_the_earlier_turns() {
    let home = tempfile::tempdir().unwrap();
    let (base, bodies, server) = serve_tool_then_reply("shell", r#"{"command":"true"}"#, "first");
    write_config(
        home.path(),
        &format!("[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n"),
    );
    let first = run(home.path(), &["run", "remember this"]);
    assert!(first.status.success(), "{first:?}");
    server.join().unwrap();
    // Drain the first conversation: a call and its reply are two requests.
    let _ = bodies.recv();
    let _ = bodies.recv();

    // A second server, because the first has finished.
    let (base2, bodies2, server2) =
        serve_tool_then_reply("shell", r#"{"command":"true"}"#, "second");
    write_config(
        home.path(),
        &format!("[provider]\nbase_url = \"{base2}\"\nmodel = \"m\"\n"),
    );
    let second = run(home.path(), &["--continue", "run", "and then"]);
    assert!(second.status.success(), "{second:?}");
    server2.join().unwrap();

    let carried = bodies2.recv().unwrap();
    assert!(
        carried.contains("remember this"),
        "--continue must carry the earlier turn, not start over:\n{carried}"
    );
    assert!(carried.contains("and then"), "{carried}");
}

#[test]
fn continue_with_nothing_to_continue_says_so_and_does_not_invent_a_session() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    );
    let out = run(home.path(), &["--continue", "run", "hello"]);
    assert!(
        !out.status.success(),
        "it must not pretend to resume: {out:?}"
    );
    let shown = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        shown.contains("no sessions to continue"),
        "the message names the problem: {shown}"
    );
    // And it did not create one on the way out.
    let listed = run(home.path(), &["sessions", "list"]);
    let text = stdout(&listed);
    assert!(text.contains("no sessions"), "still empty:\n{text}");
}

#[test]
fn sessions_show_last_keeps_the_end_and_says_what_it_left_out() {
    let home = tempfile::tempdir().unwrap();
    let (base, bodies, server) =
        serve_tool_then_reply("shell", r#"{"command":"true"}"#, "the reply");
    write_config(
        home.path(),
        &format!("[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n"),
    );
    let run_out = run(home.path(), &["run", "the question"]);
    assert!(run_out.status.success(), "{run_out:?}");
    server.join().unwrap();
    let _ = bodies.recv();
    let _ = bodies.recv();

    let listed = run(home.path(), &["sessions", "list"]);
    let id = String::from_utf8_lossy(&listed.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    let shown = run(home.path(), &["sessions", "show", &id, "--last", "1"]);
    assert!(shown.status.success(), "{shown:?}");
    let text = stdout(&shown);
    assert!(
        text.contains("the reply"),
        "the tail is what is shown:\n{text}"
    );
    assert!(
        !text.contains("the question"),
        "--last 1 means one message:\n{text}"
    );
    let note = String::from_utf8_lossy(&shown.stderr).into_owned();
    assert!(note.contains("earlier messages not shown"), "{note}");
}

#[test]
fn show_without_last_still_prints_everything() {
    let home = tempfile::tempdir().unwrap();
    let (base, bodies, server) =
        serve_tool_then_reply("shell", r#"{"command":"true"}"#, "the reply");
    write_config(
        home.path(),
        &format!("[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n"),
    );
    let run_out = run(home.path(), &["run", "the question"]);
    assert!(run_out.status.success(), "{run_out:?}");
    server.join().unwrap();
    let _ = bodies.recv();
    let _ = bodies.recv();

    let listed = run(home.path(), &["sessions", "list"]);
    let id = String::from_utf8_lossy(&listed.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let text = stdout(&run(home.path(), &["sessions", "show", &id]));
    assert!(
        text.contains("the question") && text.contains("the reply"),
        "{text}"
    );
}

/// A home with a config and an (empty) scripts directory where `eclipse` looks for one.
#[cfg(unix)]
fn scripts_home() -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    );
    let scripts = home.path().join(".eclipse/scripts");
    (home, scripts)
}

#[cfg(unix)]
fn write_script(dir: &std::path::Path, name: &str, text: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    // `#3013`: a script may live in a subdirectory (`backup/run.sh`), so the parents are made.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[cfg(unix)]
#[test]
fn scripts_list_with_no_directory_prints_the_path_and_says_there_are_none() {
    let (home, scripts) = scripts_home();
    let out = run(home.path(), &["scripts", "list"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains(&scripts.display().to_string()), "{text}");
    assert!(text.contains("no scripts"), "{text}");
    assert!(!scripts.exists(), "listing must not create the directory");

    let out = run(home.path(), &["scripts", "list", "--json"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out).trim(), "[]");
}

#[cfg(unix)]
#[test]
fn scripts_list_shows_name_description_and_path_as_text_and_as_json() {
    let (home, scripts) = scripts_home();
    write_script(
        &scripts,
        "backup-media.sh",
        "#!/bin/sh\n# Copy new photos to the NAS.\necho ok\n",
        0o755,
    );
    write_script(&scripts, "bare.sh", "#!/bin/sh\necho ok\n", 0o644);

    let text = stdout(&run(home.path(), &["scripts", "list"]));
    assert!(
        text.contains("backup-media.sh") && text.contains("Copy new photos to the NAS."),
        "{text}"
    );
    assert!(
        text.contains(&scripts.join("backup-media.sh").display().to_string()),
        "{text}"
    );
    assert!(text.contains("not executable"), "{text}");
    assert!(
        text.find("backup-media.sh").unwrap() < text.find("bare.sh").unwrap(),
        "sorted by name: {text}"
    );

    let out = run(home.path(), &["scripts", "list", "--json"]);
    let listed: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(listed[0]["name"], "backup-media.sh");
    assert_eq!(listed[0]["description"], "Copy new photos to the NAS.");
    assert_eq!(listed[0]["executable"], true);
    assert_eq!(listed[1]["description"], serde_json::Value::Null);
    assert_eq!(listed[1]["executable"], false);
}

#[cfg(unix)]
#[test]
fn scripts_cat_prints_the_file_with_its_shebang_even_when_it_is_not_executable() {
    let (home, scripts) = scripts_home();
    let body = "#!/bin/sh\n# Say hi.\necho hi\n";
    write_script(&scripts, "hi.sh", body, 0o644);
    let out = run(home.path(), &["scripts", "cat", "hi.sh"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), body);

    for bad in ["../config.toml", "missing.sh"] {
        let out = run(home.path(), &["scripts", "cat", bad]);
        assert!(!out.status.success(), "{bad}");
        assert!(stderr(&out).contains("refused"), "{}", stderr(&out));
    }
}

#[cfg(unix)]
#[test]
fn scripts_run_passes_arguments_through_and_exits_with_the_scripts_own_code() {
    let (home, scripts) = scripts_home();
    write_script(
        &scripts,
        "args.sh",
        "#!/bin/sh\necho \"n=$# first=$1 second=$2\"\necho \"dir=$PWD\"\necho oops >&2\nexit 7\n",
        0o755,
    );
    let out = run(
        home.path(),
        &["scripts", "run", "args.sh", "--dry-run", "two words"],
    );
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains("n=2 first=--dry-run second=two words"),
        "{text}"
    );
    assert!(text.contains("dir="), "{text}");
    assert!(stderr(&out).contains("oops"), "{}", stderr(&out));

    write_script(&scripts, "fine.sh", "#!/bin/sh\necho fine\n", 0o755);
    let out = run(home.path(), &["scripts", "run", "fine.sh"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out).trim(), "fine");
}

#[cfg(unix)]
#[test]
fn scripts_run_refuses_what_the_tool_refuses_with_a_reason_and_its_own_exit_code() {
    let (home, scripts) = scripts_home();
    write_script(&scripts, "plain.sh", "#!/bin/sh\necho no\n", 0o644);
    let absolute = scripts.join("plain.sh").display().to_string();
    for (name, why) in [
        ("a..b", "`..`"),
        ("../config.toml", "`..`"),
        ("sub\\x.sh", "backslash"),
        (absolute.as_str(), "absolute path"),
        ("missing.sh", "no such file"),
        ("plain.sh", "chmod +x"),
    ] {
        let out = run(home.path(), &["scripts", "run", name]);
        assert_eq!(out.status.code(), Some(126), "{name}: {out:?}");
        assert!(stdout(&out).is_empty(), "{name}: nothing may have run");
        let err = stderr(&out);
        assert!(
            err.contains("refused") && err.contains(why),
            "{name}: {err}"
        );
    }
    // `#3013`: a forward slash is a subdirectory now, and one that is not there says so.
    let out = run(home.path(), &["scripts", "run", "sub/x.sh"]);
    assert_eq!(out.status.code(), Some(126), "{out:?}");
    assert!(stderr(&out).contains("no such file"), "{}", stderr(&out));
}

/// `#3013`: a script in a subdirectory runs by the name a person types, from the CLI as from the
/// tool, and `scripts list` shows it under that same name.
#[cfg(unix)]
#[test]
fn scripts_run_runs_a_script_in_a_subdirectory_by_its_path() {
    let (home, scripts) = scripts_home();
    write_script(
        &scripts,
        "backup/run.sh",
        "#!/bin/sh\n# Back up the workspace\necho backed up\n",
        0o755,
    );
    let out = run(home.path(), &["scripts", "run", "backup/run.sh"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out).trim(), "backed up");

    let listed = stdout(&run(home.path(), &["scripts", "list"]));
    assert!(
        listed.contains("backup/run.sh"),
        "the listing names it by the path inside the directory: {listed}"
    );
    assert!(
        listed.contains("Back up the workspace"),
        "and keeps its description: {listed}"
    );
}

/// `#3013`: `eclipse scripts run` has a timeout, and it stops the script's **process group**.
///
/// A `sleep` that starts a second `sleep` is the shape a timeout has to be right about: killing
/// only the pid leaves the grandchild holding the terminal's stdout, so the test asks the
/// grandchild's own pid whether it is still alive.
#[cfg(unix)]
#[test]
fn scripts_run_stops_a_script_and_its_children_when_the_timeout_runs_out() {
    let (home, scripts) = scripts_home();
    let pid_file = home.path().join("child.pid");
    write_script(
        &scripts,
        "hang.sh",
        &format!(
            "#!/bin/sh\nsleep 120 &\necho $! > '{}'\nwait\n",
            pid_file.display()
        ),
        0o755,
    );
    let started = std::time::Instant::now();
    let out = run(
        home.path(),
        &["scripts", "run", "hang.sh", "--timeout", "1"],
    );
    let elapsed = started.elapsed();
    // 124 is what `timeout(1)` returns, and distinct from a script's own non-zero exit.
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "the run must stop near the timeout, not at the script's own 120 s: {elapsed:?}"
    );
    assert!(
        stderr(&out).contains("timed out"),
        "and says so: {}",
        stderr(&out)
    );
    // The grandchild is gone too: the group was stopped, not just the one pid.
    let pid = std::fs::read_to_string(&pid_file)
        .expect("the script recorded its child's pid")
        .trim()
        .parse::<i32>()
        .expect("a pid");
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(
        !alive,
        "the grandchild {pid} outlived the timeout — the group was not stopped"
    );
}

#[cfg(unix)]
#[test]
fn the_script_tool_is_in_tools_list_and_tools_schema() {
    let (home, _) = scripts_home();
    let listed = stdout(&run(home.path(), &["tools", "list"]));
    // Column padding is not the fact under test: a new tool with a longer name re-widths the
    // table, and that should not fail a test about whether `script` is offered.
    let flat = listed
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(flat.contains("script ask builtin yes"), "{listed}");

    let schema = stdout(&run(home.path(), &["tools", "schema"]));
    let schema: serde_json::Value = serde_json::from_str(&schema).unwrap();
    // `#2859`: the assertion used to be `schema.to_string().contains("\"list\"")` and
    // `.contains("\"script\"")` — across the whole document. Either string turns up somewhere in
    // a 41-tool schema whatever the `script` entry does, so dropping the tool from `oneOf`, or
    // dropping its `list` action, passed. The script branch is named by its `const`, and the
    // definition it points at is the one that has to describe `list`.
    let branch = schema["oneOf"]
        .as_array()
        .expect("oneOf is an array")
        .iter()
        .find(|b| b["properties"]["name"]["const"] == "script")
        .unwrap_or_else(|| panic!("no `script` branch in oneOf: {schema}"));
    assert_eq!(
        branch["properties"]["arguments"]["$ref"], "#/$defs/script",
        "the script branch has to point at its own definition: {branch}"
    );
    let def = &schema["$defs"]["script"]["properties"];
    assert_eq!(
        def["list"]["type"], "boolean",
        "the `list` action is bool-typed and named: {def}"
    );
    assert!(
        def["list"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("List the scripts")),
        "the `list` action still says what it lists: {def}"
    );
}

/// Serve `replies` one per request, in order, and send each request body down the channel.
#[cfg(unix)]
fn serve_replies(
    replies: Vec<serde_json::Value>,
) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel::<String>();
    let handle = std::thread::spawn(move || {
        for reply in replies {
            let mut s = accept_within(&listener);
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut chunk).unwrap();
                if n == 0 {
                    return;
                }
                req.extend_from_slice(&chunk[..n]);
            }
            let split = req.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let head = String::from_utf8_lossy(&req[..split]).to_ascii_lowercase();
            let want: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut body = req[split..].to_vec();
            while body.len() < want {
                let n = s.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
            let reply = reply.to_string();
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    (base, rx, handle)
}

/// Hand the answer to the kernel and then close the way a server is supposed to.
///
/// `write!` only queues bytes. Closing while the client still has anything in flight — a request
/// body half sent, or our answer not yet read — makes the kernel send an RST instead of a FIN, and
/// an RST throws away what the client has not read: that is how a request that *was* answered came
/// back as "the connection dropped while reading it" (#310). So: half-close to say the answer is
/// complete, then read until the client hangs up, bounded so a client that never closes cannot hang
/// the test.
#[cfg(unix)]
fn answer_and_hang_up(s: &mut std::net::TcpStream) {
    let _ = s.flush();
    let _ = s.shutdown(std::net::Shutdown::Write);
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let mut sink = [0u8; 1024];
    while let Ok(n) = s.read(&mut sink) {
        if n == 0 {
            break;
        }
    }
}

/// One failing request, then one answer: the shape of a turn that failed and was retried.
///
/// Counts the chat requests it saw, because "the retry was answered" is only true if nothing else
/// was: a session-title call is a `/chat/completions` request too, and when one of those took the
/// answer this test passed on the strength of the first turn's reply (#310).
#[cfg(unix)]
fn serve_failure_then_answer(
    content: &str,
) -> (String, std::thread::JoinHandle<()>, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let content = content.to_string();
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = asked.clone();
    let handle = std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut s = conn;
            // The head first, then the body `content-length` promises: answering a client that is
            // still writing looks like a broken connection rather than a 502, and a byte left
            // unread in the buffer is what turns the close into a reset.
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&chunk[..n]);
            }
            // A connection that opened and closed without a request is not a turn — a reachability
            // probe looks exactly like that, and answering the next real request with its 502
            // would make the test pass or fail for the wrong reason.
            let Some(split) = req.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4) else {
                continue;
            };
            let head = String::from_utf8_lossy(&req[..split]).to_ascii_lowercase();
            let want: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            while req.len() < split + want {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&chunk[..n]);
            }
            let line = req
                .split(|b| *b == b'\n')
                .next()
                .map(|l| String::from_utf8_lossy(l).into_owned())
                .unwrap_or_default();
            // `/models` and whatever else the endpoint is asked about its capabilities are not
            // turns: they are answered every time, and only `/chat/completions` decides which
            // attempt fails.
            if !line.contains("/chat/completions") {
                let body = if line.contains("/models") {
                    r#"{"object":"list","data":[{"id":"m","object":"model"}]}"#
                } else {
                    "{}"
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                answer_and_hang_up(&mut s);
                continue;
            }
            let attempt = counted.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 {
                let _ = write!(
                    s,
                    "HTTP/1.1 502 Bad Gateway\r\ncontent-type: text/plain\r\ncontent-length: 4\r\nconnection: close\r\n\r\nboom"
                );
                answer_and_hang_up(&mut s);
                continue;
            }
            let body = serde_json::json!({"choices": [
                {"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}
            ]})
            .to_string();
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            // The client hangs up here, which is the signal that the answer arrived whole; then
            // the loop (and the listener) ends. Dropping the listener the instant the bytes were
            // written is what refused the *next* connection while this one was still closing.
            answer_and_hang_up(&mut s);
            return;
        }
    });
    (base, handle, asked)
}

/// The REPL, driven by a pipe, against a given endpoint.
#[cfg(unix)]
fn repl_against(
    home: &std::path::Path,
    config_toml: &str,
    base: &str,
    input: &str,
) -> std::process::Output {
    repl_with_args(home, config_toml, base, &[], input)
}

/// The same session with flags in front of `--config` — `--yes` is the one these tests need,
/// because `/yolo off` has to be able to undo a flag the process was started with.
fn repl_with_args(
    home: &std::path::Path,
    config_toml: &str,
    base: &str,
    args: &[&str],
    input: &str,
) -> std::process::Output {
    use std::process::Stdio;
    let cfg = home.join("c.toml");
    std::fs::write(&cfg, config_toml).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(args)
        .args(["--config", cfg.to_str().unwrap()])
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", base)
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// M224: `/retry` sends the last question again and the store keeps one copy of it.
///
/// The assertion is on the store, not on the screen: a retry that looks right in the transcript but
/// writes a second user row is the bug this verb exists to avoid — compaction would then see two
/// questions where the person asked one.
#[cfg(unix)]
#[test]
fn a_retry_runs_the_last_question_without_storing_it_twice() {
    let home = tempfile::tempdir().unwrap();
    let (base, server, asked) = serve_failure_then_answer("the sky is blue");
    // `autotitle = false` is not tidiness: the session title is a `/chat/completions` request of
    // its own, so with it on the mock's "the first attempt fails" lands on the title call and the
    // answer goes to the turn rather than the retry — the test then passed on the first turn's
    // reply while the retry was refused (#310).
    let config = "[provider]\nmax_retries = 0\n[sessions]\nautotitle = false\n";
    let out = repl_against(
        home.path(),
        config,
        &base,
        "why is the sky blue\n/retry\n/quit\n",
    );
    server.join().unwrap();

    let text = format!("{}{}", stdout(&out), String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("retrying the last question"), "{text}");
    assert!(
        text.contains("the sky is blue"),
        "the retry was answered: {text}"
    );
    // And it is the *retry's* answer: the first chat request fails, so an answer printed before
    // the retry line would mean the mock answered a request that was not the retry — exactly how
    // this test passed on the wrong reply before #310.
    let printed = stdout(&out);
    let at = |needle: &str| {
        printed
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is missing from stdout: {printed}"))
    };
    assert!(
        at("retrying the last question") < at("the sky is blue"),
        "the answer comes after the retry: {printed}"
    );
    assert_eq!(
        asked.load(Ordering::SeqCst),
        2,
        "one turn that failed and one retry that answered, and nothing else asked: {text}"
    );

    let sessions = home.path().join(".eclipse/state/sessions");
    let store = eclipse_core::session::SessionStore::new(&sessions);
    let listed = store.list().unwrap();
    assert_eq!(listed.len(), 1, "one session, not two");
    let records = store.load_records(&listed[0].id).unwrap();
    let users = records
        .iter()
        .filter(|r| r.message.role == eclipse_core::message::Role::User)
        .count();
    let answers = records
        .iter()
        .filter(|r| r.message.role == eclipse_core::message::Role::Assistant)
        .count();
    assert_eq!(
        users, 1,
        "the question is stored once however many attempts it took: {records:?}"
    );
    assert_eq!(
        answers, 1,
        "and the attempt that worked is stored: {records:?}"
    );
    let question = records
        .iter()
        .find(|r| r.message.role == eclipse_core::message::Role::User)
        .and_then(|r| r.message.content.clone())
        .unwrap_or_default();
    assert_eq!(question, "why is the sky blue");
}

#[cfg(unix)]
fn tool_call_reply(id: &str, tool: &str, args: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"choices": [{
        "message": {"role": "assistant", "content": null, "tool_calls": [{
            "id": id, "type": "function",
            "function": {"name": tool, "arguments": args.to_string()}
        }]},
        "finish_reason": "tool_calls"
    }]})
}

#[cfg(unix)]
fn text_reply(content: &str) -> serde_json::Value {
    serde_json::json!({"choices": [
        {"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}
    ]})
}

/// M5's done-when: one run writes a script and runs it, a second run calls it by name.
#[cfg(unix)]
#[test]
fn a_run_writes_a_script_and_a_later_run_calls_it_by_name() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    // `#867`: the scripts directory follows the config that was loaded, and this harness passes
    // `--config <home>/c.toml` — so it is `<home>/scripts`, not the default `<home>/.eclipse`.
    let scripts = home.path().join("scripts");
    let target = scripts.join("greet.sh");
    let config = "[cli]\napproval = \"auto\"\n";

    let (base, bodies, server) = serve_replies(vec![
        tool_call_reply(
            "c1",
            "write_file",
            serde_json::json!({
                "path": target.display().to_string(),
                "content": "#!/bin/sh\n# Greet whoever is named.\necho \"hello $1 from the script\"\n",
            }),
        ),
        tool_call_reply(
            "c2",
            "shell",
            serde_json::json!({"command": format!("chmod +x {}", target.display())}),
        ),
        tool_call_reply(
            "c3",
            "script",
            serde_json::json!({"name": "greet.sh", "args": ["world"]}),
        ),
        text_reply("greeted"),
    ]);
    let first = run_against(home.path(), config, &base);
    server.join().unwrap();
    assert!(first.status.success(), "{first:?}");
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 4);
    assert!(
        sent[0].contains("There are no scripts yet"),
        "the first run starts with an empty directory"
    );
    assert!(sent[1].contains("wrote"), "write_file ran: {}", sent[1]);
    assert!(
        sent[3].contains("hello world from the script") && sent[3].contains("exit code: 0"),
        "the script tool ran what was written: {}",
        sent[3]
    );
    assert!(stdout(&first).contains("greeted"), "{first:?}");
    let mode = std::fs::metadata(&target).unwrap().permissions().mode();
    assert_ne!(mode & 0o111, 0, "chmod +x ran");

    let (base, bodies, server) = serve_replies(vec![
        tool_call_reply(
            "c1",
            "script",
            serde_json::json!({"name": "greet.sh", "args": ["again"]}),
        ),
        text_reply("greeted again"),
    ]);
    let second = run_against(home.path(), config, &base);
    server.join().unwrap();
    assert!(second.status.success(), "{second:?}");
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 2);
    assert!(
        sent[0].contains("Scripts when this run started: greet.sh"),
        "the second run is told what exists: {}",
        sent[0]
    );
    assert!(
        sent[1].contains("hello again from the script") && sent[1].contains("exit code: 0"),
        "{}",
        sent[1]
    );
    assert!(stdout(&second).contains("greeted again"), "{second:?}");
}

// ---- M12: routes --------------------------------------------------------------------------

/// The `local` route's base: port 1, which nothing in the suite binds, rather than a `:0` bind
/// that is dropped again — a released ephemeral port is free for a parallel test's mock server or
/// gateway to take before the CLI dials it, and then the "dead" route answers instead of refusing
/// (`#2226`).
fn dead_base() -> String {
    "http://127.0.0.1:1/v1".to_string()
}

/// A chain of a dead `local` route and a live `big` one, written to `home/routes.toml`.
fn routes_config(home: &std::path::Path, live: &str) -> std::path::PathBuf {
    let path = home.join("routes.toml");
    std::fs::write(
        &path,
        format!(
            "[provider]\nfallback = [\"local\", \"big\"]\n\
             [[provider.route]]\nname = \"local\"\nbase_url = \"{}\"\nmodel = \"small\"\n\
             stream = false\nmax_retries = 0\napi_key = \"sk-local-secret\"\n\
             [[provider.route]]\nname = \"big\"\nbase_url = \"{live}\"\nmodel = \"large\"\n\
             stream = false\nmax_retries = 0\n",
            dead_base()
        ),
    )
    .unwrap();
    path
}

fn err_text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn eclipse_with(
    home: &std::path::Path,
    cfg: &std::path::Path,
    env: &[(&str, &str)],
    args: &[&str],
) -> Output {
    Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--config", cfg.to_str().unwrap()])
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

#[test]
fn run_prints_the_route_line_when_it_hopped_and_nothing_when_the_first_route_answered() {
    let home = tempfile::tempdir().unwrap();
    let (live, server) = serve_one_reply("from the big one");
    let cfg = routes_config(home.path(), &live);
    let out = eclipse_with(home.path(), &cfg, &[], &["run", "hi"]);
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "from the big one\n");
    assert!(
        err_text(&out).contains("route: local \u{2192} big (unreachable)"),
        "{}",
        err_text(&out)
    );

    // Pinned to the live route: it answers first time, so there is nothing to say.
    let (live, server) = serve_one_reply("straight answer");
    let cfg = routes_config(home.path(), &live);
    let out = eclipse_with(home.path(), &cfg, &[], &["run", "--route", "big", "hi"]);
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!err_text(&out).contains("route:"), "{}", err_text(&out));
}

#[test]
fn a_pinned_cli_run_fails_naming_the_route_and_eclipse_route_does_the_same() {
    let home = tempfile::tempdir().unwrap();
    let (live, server) = serve_one_reply("never asked");
    let cfg = routes_config(home.path(), &live);
    let by_flag = eclipse_with(home.path(), &cfg, &[], &["run", "--route", "local", "hi"]);
    assert!(!by_flag.status.success());
    assert!(
        err_text(&by_flag).contains("route `local` failed"),
        "{}",
        err_text(&by_flag)
    );

    let by_env = eclipse_with(
        home.path(),
        &cfg,
        &[("ECLIPSE_ROUTE", "local")],
        &["run", "hi"],
    );
    assert!(!by_env.status.success());
    assert!(
        err_text(&by_env).contains("route `local` failed"),
        "{}",
        err_text(&by_env)
    );
    // Nothing reached the live server, so release its accept().
    let _ =
        std::net::TcpStream::connect(live.trim_start_matches("http://").trim_end_matches("/v1"));
    server.join().unwrap();
}

#[test]
fn an_unknown_route_flag_lists_the_routes_that_exist() {
    let home = tempfile::tempdir().unwrap();
    let cfg = routes_config(home.path(), "http://127.0.0.1:9/v1");
    let out = eclipse_with(home.path(), &cfg, &[], &["run", "--route", "nope", "hi"]);
    assert!(!out.status.success());
    let err = err_text(&out);
    assert!(err.contains("nope"), "{err}");
    assert!(err.contains("local") && err.contains("big"), "{err}");
}

#[test]
fn config_show_prints_the_route_table_with_keys_redacted() {
    let home = tempfile::tempdir().unwrap();
    let cfg = routes_config(home.path(), "http://127.0.0.1:9/v1");
    let out = eclipse_with(home.path(), &cfg, &[], &["config", "show"]);
    assert!(out.status.success(), "{out:?}");
    let shown = stdout(&out);
    assert!(
        shown.contains("# routes: local \u{2192} big (fallback chain)"),
        "{shown}"
    );
    assert!(shown.contains("[[provider.route]]"), "{shown}");
    assert!(shown.contains("name = \"local\""), "{shown}");
    assert!(!shown.contains("sk-local-secret"), "{shown}");
}

#[test]
fn config_show_prints_the_aux_key_and_the_role_table() {
    let home = tempfile::tempdir().unwrap();
    let cfg = routes_config(home.path(), "http://127.0.0.1:9/v1");
    let out = eclipse_with(home.path(), &cfg, &[], &["config", "show"]);
    let shown = stdout(&out);
    assert!(shown.contains("# aux: (not set)"), "{shown}");
    assert!(
        shown.contains("#   judgement \u{2192} local (no aux route set)"),
        "{shown}"
    );
    assert!(
        shown.contains("#   delegate \u{2192} local (no delegate route set)"),
        "{shown}"
    );
    assert!(shown.contains("# delegate: (not set)"), "{shown}");
    // No `title` key of its own: the sessions table has `autotitle`, which is a different key and
    // a different promise, so what is refused here is a line that *starts* with `title`.
    assert!(
        !shown
            .lines()
            .any(|l| l.starts_with("title") || l.starts_with("title ")),
        "{shown}"
    );

    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(
        &cfg,
        text.replacen("fallback", "aux = \"big\"\nfallback", 1),
    )
    .unwrap();
    let shown = stdout(&eclipse_with(home.path(), &cfg, &[], &["config", "show"]));
    assert!(shown.contains("# aux: big"), "{shown}");
    assert!(shown.contains("#   judgement \u{2192} big\n"), "{shown}");
    assert!(shown.contains("aux = \"big\""), "{shown}");

    std::fs::write(
        &cfg,
        text.replacen("fallback", "aux = \"ghost\"\nfallback", 1),
    )
    .unwrap();
    let out = eclipse_with(home.path(), &cfg, &[], &["config", "show"]);
    assert!(!out.status.success());
    let err = err_text(&out);
    assert!(
        err.contains("ghost") && err.contains("local") && err.contains("big"),
        "{err}"
    );
}

#[test]
fn slash_status_in_the_repl_lists_the_chain_and_the_model_each_route_serves() {
    let home = tempfile::tempdir().unwrap();
    let cfg = routes_config(home.path(), "http://127.0.0.1:9/v1");
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--config", cfg.to_str().unwrap()])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/status\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("local \u{2192} big"), "{text}");
    assert!(text.contains("local: small @"), "{text}");
    assert!(text.contains("big: large @"), "{text}");
}

#[test]
fn slash_status_names_the_aux_route_only_when_one_is_set() {
    let status = |aux: bool| {
        let home = tempfile::tempdir().unwrap();
        let cfg = routes_config(home.path(), "http://127.0.0.1:9/v1");
        if aux {
            let text = std::fs::read_to_string(&cfg).unwrap();
            std::fs::write(
                &cfg,
                text.replacen("fallback", "aux = \"big\"\nfallback", 1),
            )
            .unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
            .args(["--config", cfg.to_str().unwrap()])
            .env_clear()
            .env("HOME", home.path())
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"/status\n/exit\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        stdout(&out)
    };
    let with = status(true);
    assert!(
        with.contains("roles") && with.contains("judgement \u{2192} big"),
        "{with}"
    );
    let without = status(false);
    assert!(!without.contains("summary"), "{without}");
}

#[test]
fn config_show_and_slash_status_say_where_delegate_goes_when_it_has_a_route() {
    let home = tempfile::tempdir().unwrap();
    let cfg = routes_config(home.path(), "http://127.0.0.1:9/v1");
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(
        &cfg,
        text.replacen("fallback", "delegate = \"big\"\nfallback", 1),
    )
    .unwrap();
    let shown = stdout(&eclipse_with(home.path(), &cfg, &[], &["config", "show"]));
    assert!(shown.contains("# delegate: big"), "{shown}");
    assert!(shown.contains("#   delegate \u{2192} big\n"), "{shown}");
    assert!(
        shown.contains("#   judgement \u{2192} local (no aux route set)"),
        "{shown}"
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--config", cfg.to_str().unwrap()])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/status\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let status = stdout(&out);
    assert!(
        status.contains("roles") && status.contains("delegate \u{2192} big"),
        "{status}"
    );
    assert!(!status.contains("summary"), "{status}");
}

/// A child session made the way `delegate` makes one, newer than everything else in the store.
fn seed_subagent(home: &std::path::Path, id: &str, parent: &str, route: &str) {
    let store = eclipse_core::session::SessionStore::new(home.join(".eclipse/state/sessions"));
    store.begin_subagent(id, parent, route).unwrap();
    store
        .append(id, &eclipse_core::message::Message::user("CHILD-JOB"))
        .unwrap();
}

#[test]
fn sessions_list_shows_a_subagent_session_and_whose_it_is() {
    let home = tempfile::tempdir().unwrap();
    seed_session(home.path(), "parent1");
    seed_subagent(home.path(), "child1", "parent1", "big");
    let list = stdout(&run(home.path(), &["sessions", "list"]));
    let child = list.lines().find(|l| l.contains("child1")).expect(&list);
    assert!(
        child.contains("[subagent of parent1 \u{b7} big]") && child.contains("CHILD-JOB"),
        "{list}"
    );
    let parent = list.lines().find(|l| l.contains("parent1  ")).expect(&list);
    assert!(!parent.contains("subagent"), "{list}");
}

#[test]
fn continue_skips_a_subagent_session_even_when_it_is_the_newest() {
    let home = tempfile::tempdir().unwrap();
    seed_session(home.path(), "parent1");
    seed_subagent(home.path(), "child1", "parent1", "big");
    let (base, server) = serve_capturing("ok");
    write_config(
        home.path(),
        &format!("[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n"),
    );
    let out = run(home.path(), &["--continue", "run", "next"]);
    assert!(out.status.success(), "{out:?}");
    let sent = server.join().unwrap();
    assert!(
        sent.contains("what is in a.txt?") && !sent.contains("CHILD-JOB"),
        "--continue went to the conversation, not the child:\n{sent}"
    );
}

/// A server that answers its n-th request with `bodies[n]` and hands back what it was asked.
fn serve_bodies(bodies: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for body in bodies {
            let mut s = accept_within(&listener);
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            let split = loop {
                let n = s.read(&mut chunk).unwrap();
                req.extend_from_slice(&chunk[..n]);
                if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break p + 4;
                }
                if n == 0 {
                    return seen;
                }
            };
            let head = String::from_utf8_lossy(&req[..split]).to_ascii_lowercase();
            let want: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            while req.len() < split + want {
                let n = s.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&chunk[..n]);
            }
            seen.push(String::from_utf8_lossy(&req[split..]).into_owned());
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).unwrap();
        }
        seen
    });
    (base, handle)
}

fn chat_body(content: &str, usage: Option<(u64, u64)>) -> String {
    let mut body = serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}]
    });
    if let Some((p, c)) = usage {
        body["usage"] = serde_json::json!({"prompt_tokens": p, "completion_tokens": c});
    }
    body.to_string()
}

#[test]
fn a_run_that_delegated_says_what_its_child_cost_and_the_child_session_is_listed() {
    let home = tempfile::tempdir().unwrap();
    let call = serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{
            "id": "c1", "type": "function",
            "function": {"name": "delegate", "arguments": "{\"prompt\":\"dig into it\"}"}
        }]}, "finish_reason": "tool_calls"}]
    })
    .to_string();
    let (small, small_seen) = serve_bodies(vec![call, chat_body("PARENT-FINAL", Some((7, 3)))]);
    let (big, big_seen) = serve_bodies(vec![chat_body("CHILD-ANSWER", Some((40, 9)))]);
    let cfg = home.path().join("c.toml");
    std::fs::write(
        &cfg,
        format!(
            "[provider]\nfallback = [\"small\"]\ndelegate = \"big\"\n\
             [[provider.route]]\nname = \"small\"\nbase_url = \"{small}\"\nmodel = \"s\"\n\
             stream = false\nmax_retries = 0\n\
             [[provider.route]]\nname = \"big\"\nbase_url = \"{big}\"\nmodel = \"b\"\n\
             stream = false\nmax_retries = 0\n\
             [cli]\napproval = \"auto\"\n"
        ),
    )
    .unwrap();
    let out = eclipse_with(home.path(), &cfg, &[], &["run", "go"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "PARENT-FINAL\n");
    let err = err_text(&out);
    assert!(
        err.contains(
            "delegated: 1 subagent (big) \u{2014} child usage: 40 prompt / 9 completion tokens, 1 iteration"
        ),
        "{err}"
    );
    assert!(big_seen.join().unwrap()[0].contains("dig into it"));
    let parent_second = &small_seen.join().unwrap()[1];
    assert!(parent_second.contains("CHILD-ANSWER"), "{parent_second}");

    let listed = stdout(&eclipse_with(home.path(), &cfg, &[], &["sessions", "list"]));
    assert!(listed.contains("[subagent of "), "{listed}");
    assert!(listed.contains("big"), "{listed}");
    assert!(listed.contains("hi") || listed.contains("go"), "{listed}");
}

/// `#3019`: a malformed state file is named by `doctor`, `--fix` leaves it alone, and
/// `doctor --repair <file>` is the one explicit path that moves it aside and writes a fresh one.
#[test]
fn doctor_repairs_a_malformed_state_file_only_when_asked() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let state = home.path().join(".eclipse/state");
    std::fs::create_dir_all(&state).unwrap();
    // An interrupted write: half a JSON object, the record is genuinely gone.
    std::fs::write(state.join("cron.json"), "{\"jobs\": [").unwrap();

    // `doctor` names it, says the transcripts are safe, and names the recovery.
    let out = run(home.path(), &["doctor", "--offline"]);
    let said = stdout(&out);
    assert!(
        said.contains("cron.json") && said.contains("malformed"),
        "the malformed file is named: {said}"
    );
    assert!(
        said.contains("--repair cron.json"),
        "the fix names the command: {said}"
    );
    assert!(
        said.contains("the transcripts are still on disk"),
        "the safe-store sentence is kept: {said}"
    );

    // `--fix` must NOT touch it — a guessed fix to somebody's file is worse than a refusal.
    let fixed = run(home.path(), &["doctor", "--offline", "--fix"]);
    assert!(
        !stdout(&fixed).contains("fixed: moved cron.json"),
        "--fix rewrote a malformed state file: {}",
        stdout(&fixed)
    );
    assert_eq!(
        std::fs::read_to_string(state.join("cron.json")).unwrap(),
        "{\"jobs\": [",
        "`--fix` left the malformed file exactly as it was"
    );

    // The operator asks. The original is preserved beside the fresh one, timestamped.
    let repaired = run(home.path(), &["doctor", "--repair", "cron.json"]);
    assert!(repaired.status.success(), "{repaired:?}");
    let said = stdout(&repaired);
    assert!(
        said.contains("repaired:") && said.contains("cron.json.bad-"),
        "the repair says what it moved: {said}"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("cron.json")).unwrap(),
        "{}",
        "a fresh cron.json is written"
    );
    let backups: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("cron.json.bad-")
        })
        .collect();
    assert_eq!(backups.len(), 1, "exactly one backup: {backups:?}");
    assert_eq!(
        std::fs::read_to_string(backups[0].path()).unwrap(),
        "{\"jobs\": [",
        "the original is preserved byte for byte"
    );

    // The next doctor run is clean about it.
    let after = run(home.path(), &["doctor", "--offline"]);
    assert!(
        !stdout(&after).contains("cron.json is malformed"),
        "the repair left a finding behind: {}",
        stdout(&after)
    );

    // A name doctor does not repair says so, and changes nothing.
    let other = run(home.path(), &["doctor", "--repair", "state.db"]);
    assert!(other.status.success(), "{other:?}");
    assert!(
        stdout(&other).contains("nothing was changed"),
        "{}",
        stdout(&other)
    );
}

/// `#3006`: `--repair <area>` is the other half of the one value — a name that is a doctor area
/// re-probes that area instead of rewriting a state file. A stopped endpoint is the case the
/// issue names: the probe is asked again and says whether it answers now, and nothing is written.
#[test]
fn doctor_repair_of_an_area_reprobes_the_endpoint_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    // A dead endpoint: port 9 refuses at once, the house fixture for a stopped server.
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    );
    let before = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();

    // `--offline` is ignored on this path: a repair that refused to look would do nothing at all.
    let repaired = run(
        home.path(),
        &["doctor", "--repair", "provider", "--offline"],
    );
    assert!(repaired.status.success(), "a repair exits 0: {repaired:?}");
    let said = stdout(&repaired);
    assert!(
        said.contains("a doctor area, not a state file"),
        "the output says which kind of name it read: {said}"
    );
    assert!(
        said.contains("cannot be reached"),
        "the stopped endpoint is re-probed and named: {said}"
    );
    assert!(
        said.contains("fix:") && said.contains("correct provider.base_url"),
        "the finding's own fix is printed as the thing to do: {said}"
    );
    assert!(
        !said.contains("repaired:") && !said.contains("cron.json"),
        "an area repair rewrites no state file: {said}"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap(),
        before,
        "an area repair writes nothing — picking an endpoint is a person's decision"
    );

    // And when the endpoint does answer, the same command says so, with the model count.
    let (base, server) = serve_models(&["m", "other"]);
    write_config(
        home.path(),
        &format!("[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n"),
    );
    let answered = run(home.path(), &["doctor", "--repair", "provider"]);
    assert!(answered.status.success(), "{answered:?}");
    let said = stdout(&answered);
    assert!(
        said.contains("answers: 2 model(s) at"),
        "the re-probe reports what it found: {said}"
    );
    assert!(said.contains("a doctor area, not a state file"), "{said}");
    server.join().unwrap();
}

#[test]
fn doctor_finds_what_is_wrong_fixes_what_is_safe_and_goes_quiet() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());

    // A fresh install has nothing dangerous; the session directory is created on first use.
    let out = run(home.path(), &["doctor", "--offline"]);
    assert!(out.status.success(), "{out:?}");
    let first = stdout(&out);
    assert!(first.contains("eclipse doctor"), "{first}");
    assert!(first.contains("ok"), "{first}");

    // Break two things a doctor exists for: a secret file anyone can read, and a plugin the
    // config names but nothing can find.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dotenv = home.path().join(".eclipse/.env");
        std::fs::set_permissions(&dotenv, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    write_config(
        home.path(),
        "[provider]\nbase_url = \"\"\n[plugins]\nenabled = [\"gone\"]\n",
    );

    let out = run(home.path(), &["doctor", "--offline"]);
    let said = stdout(&out);
    assert!(
        said.contains("is enabled but its directory is not there"),
        "{said}"
    );
    #[cfg(unix)]
    assert!(
        said.contains("only its owner should be able to read it"),
        "{said}"
    );

    // `--fix` applies the safe repairs and says what it did.
    let fixed = run(home.path(), &["doctor", "--offline", "--fix"]);
    let said = stdout(&fixed);
    assert!(said.contains("fixed:"), "{said}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.path().join(".eclipse/.env"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the doctor did not restore the permission");
    }
    let config = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    assert!(
        !config.contains("\"gone\""),
        "the broken plugin came out of [plugins] enabled: {config}"
    );

    // What was broken is gone. (The `shell` area is not asserted on: this harness runs the
    // binary with a minimal environment, so a machine that really has bubblewrap may still be
    // reported as not having it — which is what the doctor is *for*, not a flake to hide.)
    let again = run(home.path(), &["doctor", "--offline", "--json"]);
    assert!(again.status.success(), "{again:?}");
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&again)).expect("valid json");
    assert_eq!(parsed["problems"], 0, "{}", stdout(&again));
    let findings = parsed["findings"].as_array().unwrap();
    assert!(
        !findings
            .iter()
            .any(|f| f["detail"].as_str().unwrap_or_default().contains("gone")),
        "the missing plugin is still reported: {parsed}"
    );
    #[cfg(unix)]
    assert!(
        !findings
            .iter()
            .any(|f| f["area"] == "permissions" && f["level"] == "warn"),
        "{parsed}"
    );
}

/// `#1060`: after a repair the whole finding list was replaced with the config row and the local
/// checks, so every online finding went with it — including the `Problem` that says the model
/// endpoint cannot be reached — and the tally counted a healthy install and exited 0.
#[test]
fn doctor_fix_keeps_the_online_findings_and_still_fails_on_a_dead_endpoint() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    // A dead endpoint — port 1 refuses at once — and one repair this pass can apply, so the
    // re-check after the repair is on the path.
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
         [plugins]\nenabled = [\"gone\"]\n",
    );

    let out = run(home.path(), &["doctor", "--fix"]);
    let said = stdout(&out);
    assert!(
        said.contains("fixed:"),
        "a repair ran, so the re-check is the path under test: {said}"
    );
    assert!(
        said.contains("cannot be reached"),
        "the dead endpoint survived the repair: {said}"
    );
    assert!(
        !out.status.success(),
        "a dead endpoint is not a healthy install: {out:?}"
    );

    // The run without a repair agrees, so this is not the probe being skipped.
    let plain = run(home.path(), &["doctor"]);
    assert!(
        stdout(&plain).contains("cannot be reached"),
        "{}",
        stdout(&plain)
    );
    assert!(!plain.status.success(), "{plain:?}");
}

#[test]
fn doctor_reports_a_config_that_does_not_load_instead_of_refusing_to_run() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
    std::fs::write(
        home.path().join(".eclipse/config.toml"),
        "[provider\nbase_url = \"\"\n",
    )
    .unwrap();
    let out = run(home.path(), &["doctor", "--offline"]);
    assert!(
        !out.status.success(),
        "a broken config is not a passing doctor"
    );
    let said = stdout(&out);
    assert!(said.contains("does not load"), "{said}");
}

#[test]
fn config_set_changes_one_key_and_leaves_the_rest_of_the_file_alone() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".eclipse/config.toml");
    assert!(run(home.path(), &["config", "init"]).status.success());
    let before = std::fs::read_to_string(&path).unwrap();

    let out = run(
        home.path(),
        &["config", "set", "provider.model", "qwen3.8-27b"],
    );
    assert!(out.status.success(), "{out:?}");
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("model = \"qwen3.8-27b\""), "{after}");
    assert_eq!(
        after.lines().count(),
        before.lines().count(),
        "one line changed in place: no line added, none lost"
    );
    assert!(
        after.starts_with("# Every setting this build reads"),
        "the header survived, and the file is still the shipped shape: {after}"
    );
    assert!(
        after.contains("# A commented key is not in use"),
        "and so did the convention line: {after}"
    );

    // A fresh load — which is what the next run does — reads the value back.
    let shown = stdout(&run(home.path(), &["config", "show"]));
    assert!(shown.contains("qwen3.8-27b"), "{shown}");
    let keys = stdout(&run(home.path(), &["config", "keys"]));
    assert!(keys.contains("provider.model = \"qwen3.8-27b\""), "{keys}");
    assert!(
        keys.contains("provider.api_key = «redacted»"),
        "a secret is listed, never printed: {keys}"
    );

    // A wrong type, and a key that lives elsewhere, are both refused with the file untouched.
    for (key, value, want) in [
        ("web.port", "nine", "an integer"),
        ("web.model", "x", "read under [provider]"),
        ("provider.modl", "x", "not a setting"),
    ] {
        let out = run(home.path(), &["config", "set", key, value]);
        assert!(!out.status.success(), "{key} was accepted");
        let said = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(said.contains(want), "{key}: {said}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            after,
            "{key} edited the file"
        );
    }

    // The dashboard's own keys say when they take effect.
    let out = run(home.path(), &["config", "set", "web.port", "9000"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("restart eclipse-web"),
        "{}",
        stdout(&out)
    );

    // Unsetting comments the line out and the default comes back.
    let out = run(home.path(), &["config", "unset", "web.port"]);
    assert!(out.status.success(), "{out:?}");
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("# port = 9000"), "{after}");
    assert!(
        stdout(&run(home.path(), &["config", "keys"])).contains("web.port = 8787 (default)"),
        "the default is back"
    );
}

/// `#596` on the command line: `config set` saved the file and only then loaded it, so an edit the
/// *loader* refuses — `provider.fallback` naming a route that does not exist — left a config the
/// next command could not read at all. `parse_text` runs the loader's checks now (`#2040`), and the
/// loader itself still has the last word, so the refusal is the same either way.
#[test]
fn config_set_refuses_a_value_the_loader_would_reject_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let path = home.path().join(".eclipse/config.toml");
    assert!(
        run(home.path(), &["config", "set", "provider.model", "kept"])
            .status
            .success()
    );
    let before = std::fs::read_to_string(&path).unwrap();

    let out = run(
        home.path(),
        &["config", "set", "provider.fallback", "[\"nope\"]"],
    );
    assert!(!out.status.success(), "an unloadable value was accepted");
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(said.contains("nothing was saved"), "{said}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "the file is untouched"
    );
    assert!(
        stdout(&run(home.path(), &["config", "keys"])).contains("provider.model = \"kept\""),
        "and the config still loads"
    );
}

#[test]
fn config_show_says_which_hooks_run_and_where_they_are_wired() {
    let home = tempfile::tempdir().unwrap();
    let shown = stdout(&run(home.path(), &["config", "show"]));
    assert!(shown.contains("# hooks, in run order"), "{shown}");
    assert!(
        shown.contains("#   1. redact-secrets @ on_dispatch, on_outcome, on_run_settled"),
        "{shown}"
    );
    // Shipped but off: `config show` names it so the question "why does a new session carry old
    // text" has an answer in the output rather than in the source.
    assert!(
        shown.contains("#   - recall-sessions @ on_completion_call (off)"),
        "{shown}"
    );
    assert!(
        shown.contains("[hooks]"),
        "the section itself is printed: {shown}"
    );

    write_config(home.path(), "[hooks]\norder = []\n");
    let shown = stdout(&run(home.path(), &["config", "show"]));
    assert!(shown.contains("# hooks: none (order = []"), "{shown}");
}

#[test]
fn a_hooks_section_that_would_silently_do_nothing_stops_the_command_and_names_the_file() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[hooks]\norder = []\n[hooks.redact-secrets]\nallow = []\n",
    );
    let out = run(home.path(), &["config", "show"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("config.toml"), "{err}");
    assert!(err.contains("never run"), "{err}");
}

/// A model that asks to read `env.txt`, then answers with what the tool result looked like.
fn serve_a_reader() -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut bodies = Vec::new();
        for _ in 0..2 {
            let mut s = accept_within(&listener);
            let mut req = Vec::new();
            let mut chunk = [0u8; 8192];
            let body = loop {
                let n = s.read(&mut chunk).unwrap();
                assert!(n > 0, "client closed early");
                req.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&req).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let want: usize = head
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:").map(str::to_string))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    if body.len() >= want {
                        break body.to_string();
                    }
                }
            };
            let reply = if body.contains("\"role\":\"tool\"") {
                r#"{"choices":[{"message":{"role":"assistant","content":"the file was read"}}]}"#
            } else {
                r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"env.txt\"}"}}]}}]}"#
            };
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            bodies.push(body);
        }
        bodies
    });
    (base, server)
}

fn run_reading_a_key(hooks: &str) -> (Output, Vec<String>) {
    let home = tempfile::tempdir().unwrap();
    let ws = home.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("env.txt"),
        "API_TOKEN=abcdef0123456789abcdef\nkey sk-proj-ZmFrZWtleWZvcnRlc3RzMDEyMzQ1Njc4OQ\n",
    )
    .unwrap();
    let (base, server) = serve_a_reader();
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\nstream = false\nmax_retries = 0\n\
             [tools]\nworkspace_root = \"{}\"\n{hooks}",
            ws.display()
        ),
    );
    let out = run(home.path(), &["run", "--yes", "read env.txt"]);
    (out, server.join().unwrap())
}

#[test]
fn a_run_redacts_what_a_tool_read_and_says_so_once_on_stderr() {
    let (out, bodies) = run_reading_a_key("");
    assert!(out.status.success(), "{out:?}");
    assert!(
        !bodies[1].contains("abcdef0123456789abcdef") && !bodies[1].contains("ZmFrZWtleWZvcnRl")
    );
    assert!(bodies[1].contains("[redacted:token]") && bodies[1].contains("[redacted:api-key]"));
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        err.matches("note: redact-secrets replaced 2 secrets in this run")
            .count(),
        1,
        "{err}"
    );
    assert!(err.contains("[hooks] order turns it off"), "{err}");
}

#[test]
fn a_run_with_an_empty_order_sends_the_file_as_it_is_and_prints_no_note() {
    let (out, bodies) = run_reading_a_key("[hooks]\norder = []\n");
    assert!(out.status.success(), "{out:?}");
    assert!(bodies[1].contains("abcdef0123456789abcdef"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("redact-secrets"));
}

/// Serve a llama.cpp-shaped streaming reply — one reasoning fragment, one text fragment and a
/// final chunk carrying `finish_reason` and `usage` — and answer the startup probes so the run
/// gets as far as its request. The listener is dropped when the thread ends, which is what
/// leaves the port with nothing behind it.
#[cfg(unix)]
fn serve_one_stream(
    reasoning: &str,
    content: &str,
) -> (String, std::net::SocketAddr, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}/v1");
    let sse = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices": [{"index": 0, "delta": {"reasoning_content": reasoning}}]}),
        serde_json::json!({"choices": [{"index": 0, "delta": {"content": content}}]}),
        serde_json::json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 9, "completion_tokens": 3, "total_tokens": 12}
        }),
    );
    let handle = std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut s) = conn else { return };
            let mut head = Vec::new();
            let mut chunk = [0u8; 2048];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&chunk[..n]),
                }
            }
            // The startup probe asks /props and /v1/models; only the turn is worth an answer.
            if String::from_utf8_lossy(&head).starts_with("POST") {
                // Read the body off the socket before answering, so the client is not writing
                // into a closed connection.
                s.set_read_timeout(Some(Duration::from_millis(200))).ok();
                let want: usize = String::from_utf8_lossy(&head)
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")
                            .map(|v| v.trim().to_string())
                    })
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let split = head.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let mut body = head[split..].to_vec();
                while body.len() < want {
                    match s.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => body.extend_from_slice(&chunk[..n]),
                    }
                }
                write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{sse}"
                )
                .unwrap();
                return; // one turn, then this server is gone for good
            }
            write!(
                s,
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            )
            .unwrap();
        }
    });
    (base, addr, handle)
}

/// M14's done-when: a recorded run replays with no server running. The recorder is a stub that
/// speaks llama.cpp's wire shape; it is stopped before the replay, the replay points at the
/// same dead port, and the only way it can print the reply is from the cassette.
#[cfg(unix)]
#[test]
fn a_recorded_run_replays_with_no_server_running() {
    let (base, addr, server) =
        serve_one_stream("weighing the options", "replayed from the cassette");
    let home = tempfile::tempdir().unwrap();
    let eclipse = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_eclipse"));
        c.env_clear()
            .env("HOME", home.path())
            .env("ECLIPSE_MODEL", "m")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null());
        c
    };

    let recorded = eclipse()
        .args(["run", "--cassette", "offline", "hi"])
        .env("ECLIPSE_BASE_URL", &base)
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(recorded.status.success(), "{recorded:?}");
    let first = stdout(&recorded);
    assert!(first.contains("replayed from the cassette"), "{first}");
    assert!(
        !first.contains("weighing the options"),
        "the reasoner's fragments are not prose: {first}"
    );
    assert!(
        std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_err(),
        "the stub that recorded the cassette must be gone: {addr} still answers"
    );

    let replayed = eclipse()
        .args(["run", "--replay-cassette", "offline", "hi"])
        .env("ECLIPSE_BASE_URL", &base)
        .output()
        .unwrap();
    assert!(replayed.status.success(), "{replayed:?}");
    assert_eq!(
        stdout(&replayed),
        first,
        "the replay answers from the cassette, not from a server that is not there"
    );
}

/// `eclipse context show` is a configuration readout: it names the window policy and the rail it
/// implies, and it says plainly when it cannot know the window rather than inventing one.
#[test]
fn context_show_names_the_window_policy_and_the_rail() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [context]\ncompact_at = 0.5\nprotect_last_n = 7\nwindow_tokens = 131072\n",
    )
    .unwrap();

    let out = run(home.path(), &["context", "show"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{out:?}");
    assert!(
        text.contains("# window: 131072 (stated for route `default`; compact_at 0.5)"),
        "the window, where it came from and the share are named: {text}"
    );
    assert!(
        text.contains(
            "# budget: 65536 estimated tokens (protect_last_n 7 turns, at most 32768 tokens \
             verbatim at the tail)"
        ),
        "the rail and the tail are named: {text}"
    );

    // Off is off: no threshold, and a budget only from an explicit one.
    std::fs::write(
        dir.join("config.toml"),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [context]\ncompact_at = 0\n",
    )
    .unwrap();
    let text = stdout(&run(home.path(), &["context", "show"]));
    assert!(
        text.contains("compaction off (context.compact_at = 0)")
            && text.contains("# budget: none: a request is never shortened"),
        "{text}"
    );
}

/// With no window stated anywhere, the readout says so — a guessed window would be a rail
/// nobody can explain.
#[test]
fn context_show_does_not_invent_a_window() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    )
    .unwrap();
    let text = stdout(&run(home.path(), &["context", "show"]));
    assert!(text.contains("# window: unknown"), "{text}");
    assert!(text.contains("# budget: none"), "{text}");
}

/// `#1315`: the read-out has to say how much of the tail's budget the plan spent — a tail that
/// stopped after two of six turns is the budget working, and a count alone cannot explain it.
#[test]
fn context_show_names_how_much_of_the_tail_budget_a_session_spends() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [context]\nprotect_last_n = 6\nprotect_last_tokens = 12000\nwindow_tokens = 20000\n",
    )
    .unwrap();

    let store = eclipse_core::session::SessionStore::new(dir.join("state/sessions"));
    for index in 0..8 {
        store
            .append(
                "tail-budget-1",
                &eclipse_core::message::Message::user(format!("q{index}")),
            )
            .unwrap();
        store
            .append(
                "tail-budget-1",
                &eclipse_core::message::Message::tool_result(
                    format!("c{index}"),
                    "r".repeat(20_000),
                ),
            )
            .unwrap();
    }

    let text = stdout(&run(
        home.path(),
        &["-s", "tail-budget-1", "context", "show"],
    ));
    assert!(
        text.contains("# session tail-budget-1:") && text.contains("of 12000 estimated tokens"),
        "the tail's spend and its budget are named: {text}"
    );
    assert!(
        !text.contains("no token budget"),
        "a written budget is not reported as absent: {text}"
    );
}

/// `eclipse context handoff` prints what a compaction would put in the system prompt: read out
/// of the transcript, bounded, and citing rows the session actually has.
#[test]
fn context_handoff_prints_the_compiled_middle() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [context]\nprotect_last_n = 2\nhandoff_chars = 4000\n",
    )
    .unwrap();

    let store = eclipse_core::session::SessionStore::new(dir.join("state/sessions"));
    store
        .append(
            "handoff-1",
            &eclipse_core::message::Message::user("fix the port in /etc/eclipse/config.toml"),
        )
        .unwrap();
    for index in 0..6 {
        store
            .append(
                "handoff-1",
                &eclipse_core::message::Message::assistant(format!("step {index} done")),
            )
            .unwrap();
        store
            .append(
                "handoff-1",
                &eclipse_core::message::Message::user(format!("and now step {index}")),
            )
            .unwrap();
    }

    let out = run(home.path(), &["context", "handoff", "-s", "handoff-1"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("## Original Request"), "{text}");
    assert!(
        text.contains("fix the port in /etc/eclipse/config.toml"),
        "the first ask is not in the handoff: {text}"
    );
    assert!(text.contains("## Session Log (oldest first)"), "{text}");
    assert!(text.contains("[#"), "no row is cited: {text}");
    assert!(
        text.lines()
            .any(|line| line.starts_with("# ") && line.contains("compiled to")),
        "the header does not say what was compiled: {text}"
    );

    // A budget too small to say everything still says something, and says what it left out.
    let small = stdout(&run(
        home.path(),
        &["context", "handoff", "-s", "handoff-1", "--chars", "300"],
    ));
    assert!(
        small.contains("omitted") || small.contains("compiled to 3"),
        "{small}"
    );

    // JSON for anything that wants to read it.
    let json = stdout(&run(
        home.path(),
        &["context", "handoff", "-s", "handoff-1", "--json"],
    ));
    let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
    assert_eq!(value["session"], "handoff-1");
    assert!(value["handoff"]
        .as_str()
        .unwrap()
        .contains("## Session Log"));

    // An unknown session is an error, not an empty handoff.
    let missing = run(home.path(), &["context", "handoff", "-s", "nope"]);
    assert!(!missing.status.success());
}

/// `eclipse compact verify` and `compare`: the harness measures a stored session, reports the
/// numbers a person can read, and stays green only while the log's refs actually resolve.
#[test]
fn compact_verify_and_compare_measure_a_stored_session() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [context]\nprotect_last_n = 2\nhandoff_chars = 4000\n",
    )
    .unwrap();

    let store = eclipse_core::session::SessionStore::new(dir.join("state/sessions"));
    store
        .append(
            "compact-1",
            &eclipse_core::message::Message::user(
                "why is the port in /etc/eclipse/config.toml wrong",
            ),
        )
        .unwrap();
    for index in 0..8 {
        store
            .append(
                "compact-1",
                &eclipse_core::message::Message::assistant_tool_calls(
                    None,
                    vec![eclipse_core::message::ToolCall {
                        id: format!("c{index}"),
                        kind: "function".into(),
                        function: eclipse_core::message::FunctionCall {
                            name: "read_file".into(),
                            arguments: format!(r#"{{"path":"/etc/eclipse/conf.d/{index}.toml"}}"#),
                        },
                    }],
                ),
            )
            .unwrap();
        store
            .append(
                "compact-1",
                &eclipse_core::message::Message::tool_result(
                    format!("c{index}"),
                    format!(r#"{{"resolved_path":"/etc/eclipse/conf.d/{index}.toml"}}"#),
                ),
            )
            .unwrap();
    }

    let verify = run(
        home.path(),
        &["compact", "verify", "-s", "compact-1", "--determinism"],
    );
    let text = stdout(&verify);
    assert!(verify.status.success(), "{text}");
    assert!(text.contains("byte-identical"), "{text}");
    assert!(text.contains("0 violation(s)"), "{text}");
    assert!(
        text.lines()
            .any(|line| line.starts_with("# session compact-1")),
        "the header does not name the session: {text}"
    );

    let compare = run(home.path(), &["compact", "compare", "-s", "compact-1"]);
    let text = stdout(&compare);
    assert!(compare.status.success(), "{text}");
    assert!(text.contains("files"), "{text}");
    assert!(text.contains("retained"), "{text}");

    // The tallies are what a script reads, so they have to be in the JSON.
    let json = stdout(&run(
        home.path(),
        &["compact", "compare", "-s", "compact-1", "--json"],
    ));
    let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
    assert_eq!(value["session"], "compact-1");
    assert!(
        value["retention"]["total"].as_u64().unwrap() >= 8,
        "{value}"
    );
    assert!(value["log_lines"].as_u64().unwrap() > 0);
    assert_eq!(value["violations"].as_array().unwrap().len(), 0);
    // `#606`: this session is under the rail, so nothing would be dropped — and without these two
    // fields the JSON said `messages: 17` and left a script to guess whether that was the session
    // or a middle of it.
    assert_eq!(value["drops"], false, "{value}");
    assert_eq!(
        value["total_messages"], value["messages"],
        "a middle that is the whole transcript is what \'nothing dropped\' means: {value}"
    );
    assert!(
        text.contains("nothing is over the rail"),
        "compare reported a session that would not be compacted as if it had been: {text}"
    );

    // An unknown session is an error here too, not a measurement of nothing.
    let missing = run(home.path(), &["compact", "verify", "-s", "nope"]);
    assert!(!missing.status.success());
}

// ---- M13: durable approvals ---------------------------------------------------------------

/// Any command against a temp home, with a config file and a scripted provider. Both halves of the
/// M13 flow need this: `run` with `--approvals-out`, then `approve` after the first process is gone.
#[cfg(unix)]
fn run_cmd(home: &std::path::Path, config_toml: &str, base: &str, args: &[&str]) -> Output {
    let cfg = home.join("c.toml");
    std::fs::write(&cfg, config_toml).unwrap();
    Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .arg("--config")
        .arg(&cfg)
        .args(args)
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("TERM", "xterm-256color")
        .env("ECLIPSE_BASE_URL", base)
        .env("ECLIPSE_MODEL", "m")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// `#230`: `/cron` in the composer is the table `eclipse cron list` prints — the same bytes, because
/// both go through `cron_cli::table` — and it says what is not going to fire it.
///
/// The comparison is against the command's own stdout rather than a copy of the strings: a second
/// copy is exactly what the issue asks not to grow.
#[cfg(unix)]
#[test]
fn the_cron_verb_prints_the_table_the_command_prints() {
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\n";
    let added = run_cmd(
        home.path(),
        config,
        "http://127.0.0.1:9/v1",
        &[
            "cron",
            "add",
            "--name",
            "brief",
            "--schedule",
            "every 1h",
            "--prompt",
            "summarise",
        ],
    );
    assert!(added.status.success(), "{added:?}");

    let listed = run_cmd(
        home.path(),
        config,
        "http://127.0.0.1:9/v1",
        &["cron", "list"],
    );
    let listed_text = String::from_utf8_lossy(&listed.stdout)
        .trim_end()
        .to_string();
    assert!(listed_text.contains("brief"), "{listed_text}");

    let said = repl_says(home.path(), config, "/cron\n/quit\n");
    assert!(
        said.contains(&listed_text),
        "the composer's table is the command's table, byte for byte:\n-- command --\n{listed_text}\n-- composer --\n{said}"
    );
    // This scratch home has no timer unit, which is the "nothing is scheduling these" case.
    assert!(
        said.contains("scheduler:") && said.contains("install-timer"),
        "the line under it names what is missing and how to fix it: {said}"
    );
}

/// `/cron run <name>` fires the job, reports its exit code, and leaves the composer open.
///
/// `ECLIPSE_BIN` points at a stand-in, so what is being tested is the composer's half — spawn, wait,
/// report — and not a model call. The follow-up command is the proof the session survived it.
#[cfg(unix)]
#[test]
fn the_cron_verb_runs_a_job_and_stays_in_the_composer() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\n";
    run_cmd(
        home.path(),
        config,
        "http://127.0.0.1:9/v1",
        &[
            "cron",
            "add",
            "--name",
            "brief",
            "--schedule",
            "every 1h",
            "--prompt",
            "summarise",
        ],
    );

    // A stand-in that reports what it was asked and fails, so the exit code is not the happy one.
    let stub = home.path().join("stand-in-eclipse");
    std::fs::write(&stub, "#!/bin/sh\necho \"stand-in ran: $*\"\nexit 3\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let said = repl_says_env(
        home.path(),
        config,
        &[("ECLIPSE_BIN", stub.to_str().unwrap())],
        "/cron run brief\n/id\n/quit\n",
    );
    // `#442`: the child is pinned to the config this process read. It used to be told the profile
    // and not the config, so a composer started with `--config somewhere.toml` fired its job
    // against whatever the default path resolved to — found and listed here, run there.
    let expected_config = home.path().join("c.toml");
    assert!(
        said.contains(&format!(
            "stand-in ran: --config {} cron run brief",
            expected_config.display()
        )),
        "the job's child is told which config to read: {said}"
    );
    assert!(
        said.contains("exit code: 3"),
        "and its code is reported: {said}"
    );
    assert!(
        said.contains("(none yet)"),
        "the composer took the next command: {said}"
    );

    // An unknown name refuses, and says which names exist.
    let refused = repl_says(home.path(), config, "/cron run breg\n/quit\n");
    assert!(
        refused.contains("breg") && refused.contains("`brief`"),
        "{refused}"
    );
}

/// `#230`: adding a job is the CLI's, and the refusal names the command.
#[cfg(unix)]
#[test]
fn the_cron_verb_refuses_to_add_or_remove_and_names_the_cli() {
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\n";
    let said = repl_says(
        home.path(),
        config,
        "/cron add --name x\n/cron remove brief\n/quit\n",
    );
    assert!(said.contains("eclipse cron add"), "{said}");
    assert!(said.contains("eclipse cron remove"), "{said}");
    // Nothing was written: a refusal that still leaves a job behind is not a refusal.
    assert!(
        !home.path().join(".eclipse/cron/jobs.toml").exists(),
        "no job file was created"
    );
}

/// A REPL run on a scratch home with nothing typed at a terminal.
fn repl_says(home: &std::path::Path, config_toml: &str, input: &str) -> String {
    repl_says_env(home, config_toml, &[], input)
}

/// The same, with extra environment for the child.
fn repl_says_env(
    home: &std::path::Path,
    config_toml: &str,
    env: &[(&str, &str)],
    input: &str,
) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_eclipse"));
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .env("NO_COLOR", "1")
        .env("ECLIPSE_CONFIG", home.join("c.toml"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    // Written before the spawn (`#1922`): the child opens `ECLIPSE_CONFIG` as it starts, so a
    // write after `spawn` raced that load.
    std::fs::write(home.join("c.toml"), config_toml).unwrap();
    let mut child = command.spawn().unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        write!(stdin, "{input}").unwrap();
        stdin.flush().unwrap();
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    format!(
        "{}\n--stderr--\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// `#588`: the listing someone reads just before typing `--all` is built from the model's own
/// arguments, so a control character in a path must not be able to redraw the terminal or fake a
/// second row. `approve.rs` already escaped these in the prompt; the listing did not.
#[cfg(unix)]
#[test]
fn the_approve_listing_escapes_what_the_model_wrote() {
    let home = tempfile::tempdir().unwrap();
    let waiting = home.path().join("waiting.json");
    let config = "[tools]\nwrite_file = \"ask\"\n[cli]\napproval = \"ask\"\n";
    let poisoned = "made\u{1b}[2K.txt\n 2. bash  rm -rf ~";

    let (base, _bodies, _server) = serve_replies(vec![tool_call_reply(
        "c1",
        "write_file",
        serde_json::json!({"path": poisoned, "content": "x"}),
    )]);

    let first = run_cmd(
        home.path(),
        config,
        &base,
        &[
            "run",
            "-s",
            "s1",
            "--approvals-out",
            waiting.to_str().unwrap(),
            "write made.txt",
        ],
    );
    assert_eq!(
        first.status.code(),
        Some(3),
        "a waiting run exits 3: {first:?}"
    );

    let listed = run_cmd(home.path(), config, &base, &["approve", "s1", "--list"]);
    assert!(listed.status.success(), "{listed:?}");
    let out = stdout(&listed);
    assert!(
        !out.contains('\u{1b}'),
        "an escape sequence reached the terminal: {out:?}"
    );
    assert!(
        !out.lines().any(|l| l.trim_start().starts_with("2. bash")),
        "a newline in the summary faked a second row: {out:?}"
    );
    assert!(
        out.contains("\\u{1b}") && out.contains("\\n"),
        "the escapes are shown as text, so the row stays one row: {out:?}"
    );
}

/// M13's done-when, end to end across two processes: a run that stops on a gate it cannot answer
/// leaves the call on record, `approve` resolves it, the resumed run really executes it, and the
/// transcript carries the approval as the tool result instead of "interrupted".
#[cfg(unix)]
#[test]
fn a_run_paused_on_an_approval_is_finished_by_approve_in_another_process() {
    let home = tempfile::tempdir().unwrap();
    let waiting = home.path().join("waiting.json");
    let config = "[tools]\nwrite_file = \"ask\"\n[cli]\napproval = \"ask\"\n";
    let target = home.path().join("made.txt");

    let (base, bodies, server) = serve_replies(vec![
        tool_call_reply(
            "c1",
            "write_file",
            serde_json::json!({"path": "made.txt", "content": "written after the approval"}),
        ),
        // The resumed turn: the call has run, so the model is asked once more for its answer.
        text_reply("done: made.txt is written"),
    ]);

    // ---- process 1: nobody to answer, so it stops with the call on record
    let first = run_cmd(
        home.path(),
        config,
        &base,
        &[
            "run",
            "-s",
            "s1",
            "--approvals-out",
            waiting.to_str().unwrap(),
            "write made.txt",
        ],
    );
    assert_eq!(
        first.status.code(),
        Some(3),
        "a waiting run exits 3, so a script can branch on it: {first:?}"
    );
    let err = String::from_utf8_lossy(&first.stderr).into_owned();
    assert!(
        err.contains("eclipse approve s1 --all"),
        "the hint has to name the command that resolves it: {err}"
    );
    assert!(!target.exists(), "a waiting call has not run");
    let set = std::fs::read_to_string(&waiting).expect("the waiting set is written");
    assert!(set.contains("c1") && set.contains("write_file"), "{set}");
    assert!(
        set.contains("made.txt"),
        "the arguments travel with the call: {set}"
    );

    // `--list` changes nothing, and says what is waiting.
    let listed = run_cmd(home.path(), config, &base, &["approve", "s1", "--list"]);
    assert!(listed.status.success(), "{listed:?}");
    assert!(
        stdout(&listed).contains("write_file") && stdout(&listed).contains("made.txt"),
        "{listed:?}"
    );

    // ---- process 2: answer it, and the run picks itself back up
    let approved = run_cmd(home.path(), config, &base, &["approve", "s1", "--all"]);
    server.join().unwrap();
    assert!(approved.status.success(), "{approved:?}");
    assert_eq!(
        std::fs::read_to_string(&target).expect("the approved call ran"),
        "written after the approval"
    );
    assert!(
        stdout(&approved).contains("done: made.txt is written"),
        "the resumed run finishes the turn: {approved:?}"
    );
    // The model read an approval, not an interruption.
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 2, "one call, one follow-up");
    assert!(
        sent[1].contains("written after the approval") && !sent[1].contains("interrupted"),
        "the transcript's tool result is what the tool said: {}",
        sent[1]
    );

    // ---- and the answer is spent: a second approve has nothing to do. A dead base proves it
    // never asks the model: nothing was waiting, so there is no turn to continue.
    let again = run_cmd(
        home.path(),
        config,
        &dead_base(),
        &["approve", "s1", "--all"],
    );
    assert!(again.status.success(), "{again:?}");
    assert!(
        stdout(&again).contains("nothing was waiting"),
        "a resolved run is not resumed twice: {again:?}"
    );
}

/// A denial is a decision with a reason, and it travels to the model as one.
#[cfg(unix)]
#[test]
fn an_approve_deny_reaches_the_model_as_the_reason_and_runs_nothing() {
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\nwrite_file = \"ask\"\n[cli]\napproval = \"ask\"\n";
    let target = home.path().join("made.txt");

    let (base, bodies, server) = serve_replies(vec![
        tool_call_reply(
            "c1",
            "write_file",
            serde_json::json!({"path": "made.txt", "content": "never written"}),
        ),
        text_reply("understood, I will not"),
    ]);
    let first = run_cmd(
        home.path(),
        config,
        &base,
        &[
            "run",
            "-s",
            "s2",
            "--approvals-out",
            "/dev/null",
            "write made.txt",
        ],
    );
    assert_eq!(first.status.code(), Some(3), "{first:?}");

    let denied = run_cmd(
        home.path(),
        config,
        &base,
        &[
            "approve",
            "s2",
            "--all",
            "--deny",
            "that file is not mine to write",
        ],
    );
    server.join().unwrap();
    assert!(denied.status.success(), "{denied:?}");
    assert!(!target.exists(), "a denied call runs nothing");
    let sent: Vec<String> = bodies.iter().collect();
    assert!(
        sent[1].contains("declined") && sent[1].contains("not mine to write"),
        "the model reads the reason: {}",
        sent[1]
    );
}

/// `--index` counts from one and refuses a number that is not waiting, before writing anything.
#[cfg(unix)]
#[test]
fn approve_refuses_an_index_that_is_not_waiting_and_changes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\nwrite_file = \"ask\"\n[cli]\napproval = \"ask\"\n";
    let (base, _bodies, server) = serve_replies(vec![tool_call_reply(
        "c1",
        "write_file",
        serde_json::json!({"path": "made.txt", "content": "x"}),
    )]);
    let first = run_cmd(
        home.path(),
        config,
        &base,
        &["run", "-s", "s3", "--approvals-out", "/dev/null", "write"],
    );
    server.join().unwrap();
    assert_eq!(first.status.code(), Some(3), "{first:?}");

    let out = run_cmd(
        home.path(),
        config,
        "http://127.0.0.1:9/v1",
        &["approve", "s3", "--index", "2"],
    );
    assert!(!out.status.success(), "there is no second call: {out:?}");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("does not exist"), "{err}");

    // Still waiting, with nothing answered.
    let listed = run_cmd(
        home.path(),
        config,
        "http://127.0.0.1:9/v1",
        &["approve", "s3"],
    );
    assert!(stdout(&listed).contains("write_file"), "{listed:?}");
}

// ---- M15: structured output ---------------------------------------------------------------

/// A schema on the command line shapes the request and judges the reply; what comes back on
/// stdout is the document, because that is what a shell can hand to `jq`.
#[cfg(unix)]
#[test]
fn a_schema_run_sends_the_schema_and_prints_the_json_reply() {
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\nwrite_file = \"allow\"\n";
    let (base, bodies, server) = serve_replies(vec![text_reply(
        r#"{"goal": "ship M15", "steps": ["ask", "parse"]}"#,
    )]);

    let out = run_cmd(
        home.path(),
        config,
        &base,
        &[
            "run",
            "-s",
            "s1",
            "--schema",
            r#"{"type":"object","required":["goal","steps"]}"#,
            "plan it",
        ],
    );
    server.join().unwrap();
    assert!(
        out.status.success(),
        "a JSON reply is not a failure: {out:?}"
    );
    // The reply is printed as it came, so a pipe can read it.
    let doc: serde_json::Value = serde_json::from_str(stdout(&out).trim())
        .expect("stdout is the JSON document, not prose about it");
    assert_eq!(doc["goal"], "ship M15");

    // ...and the request asked for that shape, in the wire's own spelling.
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 1);
    let body: serde_json::Value = serde_json::from_str(&sent[0]).unwrap();
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert_eq!(
        body["response_format"]["json_schema"]["schema"]["required"][0],
        "goal"
    );
}

/// A backend that ignores `response_format` gets one retry carrying the parse error, and then a
/// status of its own — not a silent empty value, and not a success with prose in it.
#[cfg(unix)]
#[test]
fn a_prose_reply_is_retried_once_with_the_error_then_exits_4() {
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\nwrite_file = \"allow\"\n";
    let (base, bodies, server) = serve_replies(vec![
        text_reply("Sure! Here is your plan: ship it."),
        text_reply("Still prose, I am afraid."),
    ]);

    let out = run_cmd(
        home.path(),
        config,
        &base,
        &[
            "run",
            "-s",
            "s2",
            "--schema",
            r#"{"type":"object"}"#,
            "plan it",
        ],
    );
    server.join().unwrap();
    assert_eq!(
        out.status.code(),
        Some(4),
        "a parse failure has its own status: {out:?}"
    );
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        err.contains("did not match the schema") && err.contains("Still prose"),
        "the refusal says what was expected and what it said instead: {err}"
    );

    // Exactly two requests, and the second one carried the error back to the model.
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 2, "one answer and one retry, no more");
    let second: serde_json::Value = serde_json::from_str(&sent[1]).unwrap();
    let last = second["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(
        last["content"]
            .as_str()
            .unwrap_or_default()
            .contains("does not match the JSON schema"),
        "the retry's feedback is the parse error: {last}"
    );
}

/// A schema path that does not exist fails before a request is sent, and says which path.
#[cfg(unix)]
#[test]
fn a_missing_schema_file_is_reported_before_any_request() {
    let home = tempfile::tempdir().unwrap();
    let out = run_cmd(
        home.path(),
        "[tools]\nwrite_file = \"allow\"\n",
        &dead_base(),
        &["run", "--schema", "no/such/schema.json", "plan it"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("no/such/schema.json"), "{err}");
}

/// A job may demand a shape. The schema is stored in the job file, sent as `response_format`, and
/// a backend that answers in prose fails the job — which is the whole reason to put a shape on an
/// unattended prompt: nobody reads the log at 07:30 to notice a shrug.
#[cfg(unix)]
#[test]
fn a_cron_job_with_a_schema_fails_when_the_answer_is_prose() {
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\nwrite_file = \"allow\"\n";
    let (base, bodies, server) = serve_replies(vec![
        text_reply("Sure! Here is your headline."),
        text_reply("Still prose, sorry."),
    ]);

    let added = run_cmd(
        home.path(),
        config,
        &base,
        &[
            "cron",
            "add",
            "--name",
            "shaped",
            "--schedule",
            "every 1m",
            "--prompt",
            "summarise the news",
            "--schema",
            r#"{"type":"object","required":["headline"]}"#,
        ],
    );
    assert!(added.status.success(), "{added:?}");
    let jobs = std::fs::read_to_string(home.path().join(".eclipse/cron/jobs.toml")).unwrap();
    assert!(jobs.contains("schema = "), "the schema is kept: {jobs}");

    let ran = run_cmd(home.path(), config, &base, &["cron", "run", "shaped"]);
    server.join().unwrap();
    assert_eq!(
        ran.status.code(),
        Some(1),
        "a job whose answer was prose has failed: {ran:?}"
    );

    // The job's own schema went out on the wire, not the machine-wide default.
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 2, "one answer and the one retry M15 promises");
    let body: serde_json::Value = serde_json::from_str(&sent[0]).unwrap();
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert_eq!(
        body["response_format"]["json_schema"]["schema"]["required"][0], "headline",
        "{body}"
    );

    // And the run log carries the failure, with the parse error, where the next reader looks.
    let runs = home.path().join(".eclipse/cron/runs/shaped");
    let log = std::fs::read_dir(&runs).unwrap().next().unwrap().unwrap();
    let text = std::fs::read_to_string(log.path()).unwrap();
    assert!(text.contains("# shaped — failed"), "{text}");
    assert!(text.contains("schema"), "the log says why: {text}");
}

/// `--workdir` is where the job's tools run. It was parsed, stored and written to `jobs.toml`, and
/// nothing read it: a job scoped to a directory wrote into the default workspace instead, while the
/// flag read as working.
#[cfg(unix)]
#[test]
fn a_cron_job_starts_in_the_directory_it_was_given() {
    let home = tempfile::tempdir().unwrap();
    let notes = home.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let config = "[tools]\nwrite_file = \"allow\"\n";
    let (base, _bodies, server) = serve_replies(vec![
        tool_call_reply(
            "c1",
            "write_file",
            serde_json::json!({"path": "where.txt", "content": "here"}),
        ),
        text_reply("wrote it"),
    ]);

    let added = run_cmd(
        home.path(),
        config,
        &base,
        &[
            "cron",
            "add",
            "--name",
            "scoped",
            "--schedule",
            "every 1m",
            "--prompt",
            "write where.txt",
            "--workdir",
            notes.to_str().unwrap(),
        ],
    );
    assert!(added.status.success(), "{added:?}");

    let ran = run_cmd(home.path(), config, &base, &["cron", "run", "scoped"]);
    server.join().unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert!(
        notes.join("where.txt").is_file(),
        "the job's own directory is where its files land: {:?}",
        ran
    );
}

/// A directory that does not exist is caught at `add`: a job that starts somewhere else than the
/// person asked is worse than a job that refuses to be written.
#[cfg(unix)]
#[test]
fn a_cron_job_refuses_a_workdir_that_is_not_a_directory() {
    let home = tempfile::tempdir().unwrap();
    let missing = home.path().join("no/such/place");
    let out = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &[
            "cron",
            "add",
            "--name",
            "nowhere",
            "--schedule",
            "every 1m",
            "--prompt",
            "touch things",
            "--workdir",
            missing.to_str().unwrap(),
        ],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("no/such/place"), "{err}");
    assert!(
        !home.path().join(".eclipse/cron/jobs.toml").exists(),
        "nothing is written for a job that could never run where it was told"
    );
}

/// `#598`: two ticks over one state dir run each due job once, and the counters are the ones the
/// tick that ran them wrote.
///
/// The tick read the state that decides what is due *before* it took the lock, so a tick could read
/// just before another one recorded its run, wait for the lock, find it free, and decide from a
/// snapshot that still said "never run": the same job went twice, and the second tick wrote its
/// older copy of `cron.json` over the first one's counters. That window is microseconds wide in
/// real life, so this test holds it open: the second tick's state read is a FIFO, and the first
/// tick is frozen with `SIGSTOP` while the test installs it, so neither can get out of step while
/// the window is being built.
#[cfg(unix)]
#[test]
fn two_ticks_over_one_state_dir_run_each_job_once() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".eclipse");
    std::fs::create_dir_all(root.join("cron")).unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(
        root.join("cron/jobs.toml"),
        "[[job]]\nname = \"alpha\"\nschedule = \"every 1m\"\nprompt = \"first\"\n\n\
         [[job]]\nname = \"beta\"\nschedule = \"every 1m\"\nprompt = \"second\"\n",
    )
    .unwrap();
    let cfg = home.path().join("c.toml");
    std::fs::write(&cfg, "[provider]\nmax_retries = 0\n").unwrap();

    // Answers arrive slowly, which is what gives the test time to build the window while the first
    // tick is inside a job with the lock held.
    let (base, asked, _server) = serve_slowly(Duration::from_millis(400));
    let spawn = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_eclipse"))
            .args(["--config", cfg.to_str().unwrap()])
            .args(args)
            .current_dir(home.path())
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .env("ECLIPSE_BASE_URL", &base)
            .env("ECLIPSE_MODEL", "m")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };

    let first = spawn(&["cron", "run"]);
    asked
        .recv_timeout(Duration::from_secs(20))
        .expect("the first tick never asked the model anything");
    assert!(
        root.join("state/cron.lock").exists(),
        "the first tick is not holding the lock while it runs a job"
    );
    // Frozen, so it cannot save `cron.json` over the FIFO between the two lines below.
    signal(first.id(), libc::SIGSTOP);

    let state_path = root.join("state/cron.json");
    std::fs::remove_file(&state_path).unwrap();
    let fifo = std::ffi::CString::new(state_path.to_str().unwrap()).unwrap();
    // SAFETY: a path in a directory this test made, passed as a NUL-terminated string.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert_eq!(
        std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o170000,
        0o010000,
        "the state path is not a FIFO"
    );

    let second = spawn(&["cron", "run"]);

    // A writer's open of a FIFO returns only once a reader has it open: this is the second tick
    // saying it is about to read its state, and it is now inside the window the audit described.
    let (opened, seen_open) = mpsc::channel();
    let fifo_for_thread = state_path.clone();
    std::thread::spawn(move || {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo_for_thread)
            .unwrap();
        let _ = opened.send(file);
    });
    let mut writer = seen_open
        .recv_timeout(Duration::from_secs(20))
        .expect("the second tick never opened its state file");

    // `#865`: a tick re-reads the state before each write now, so the *first* tick opens this path
    // when it resumes — and a read-open on a pipe nobody is going to write again blocks for ever.
    // The pipe has done its job: the second tick is held inside that read and its own handle still
    // points at the pipe. The path goes back to a regular empty state, which is exactly what the
    // second tick is about to be handed.
    std::fs::remove_file(&state_path).unwrap();
    std::fs::write(&state_path, "{\"jobs\":{}}").unwrap();

    // The first tick finishes both jobs, records them and lets go of the lock.
    signal(first.id(), libc::SIGCONT);
    let done = first.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");

    // Only now does the second tick's read return — with the empty state a tick starting a moment
    // before the first one would have taken, which says both jobs have still never run.
    writer.write_all(b"{\"jobs\":{}}").unwrap();
    drop(writer);

    let second = second.wait_with_output().unwrap();
    assert!(second.status.success(), "{second:?}");

    let runs = |job: &str| {
        std::fs::read_dir(root.join("cron/runs").join(job))
            .map(|entries| entries.flatten().count())
            .unwrap_or(0)
    };
    assert_eq!(
        (runs("alpha"), runs("beta")),
        (1, 1),
        "a tick decided from a state it had read before the other tick recorded its run, so a job \
         ran twice: {}",
        stdout(&second)
    );

    // And the record is the record: one entry per run that happened, written by the tick that ran
    // it rather than by the one holding the older snapshot.
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    for job in ["alpha", "beta"] {
        assert_eq!(
            state["jobs"][job]["runs"].as_u64(),
            Some(1),
            "{job}'s count does not match the one run it had: {state}"
        );
        assert_eq!(
            state["jobs"][job]["last_outcome"].as_str(),
            Some("ok"),
            "{job}'s outcome was overwritten: {state}"
        );
        assert!(
            state["jobs"][job]["last_finished_ms"].as_i64().is_some(),
            "{job} finished but the record does not say when: {state}"
        );
    }
}

/// Answer chat requests after `delay`, and say when one arrives: the caller wants to know the
/// moment a tick is inside a job, which `serve_turns` does not report.
#[cfg(unix)]
fn serve_slowly(delay: Duration) -> (String, mpsc::Receiver<()>, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut s) = conn else { return };
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&chunk[..n]),
                }
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            if !(text.starts_with("POST")
                && text.to_ascii_lowercase().contains("/chat/completions"))
            {
                let body = "{\"data\":[{ \"id\": \"m\" }]}";
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                continue;
            }
            let _ = tx.send(());
            std::thread::sleep(delay);
            let body = serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}]
            })
            .to_string();
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, rx, handle)
}

/// The pane and the terminal read one struct: `cron list --json` is the same shape the dashboard
/// renders, so a field added for the page cannot exist only in the page.
#[test]
fn cron_list_json_is_the_struct_the_dashboard_renders() {
    let home = tempfile::tempdir().unwrap();
    let added = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &[
            "cron",
            "add",
            "--name",
            "brief",
            "--schedule",
            "daily 07:30",
            "--prompt",
            "brief me",
        ],
    );
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );

    let out = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &["cron", "list", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json on stdout");
    let jobs = parsed["jobs"].as_array().expect("a jobs array");
    assert_eq!(jobs.len(), 1, "{parsed}");
    assert_eq!(jobs[0]["name"], "brief");
    assert_eq!(jobs[0]["schedule"], "daily 07:30");
    assert_eq!(jobs[0]["prompt"], "brief me");
    assert_eq!(jobs[0]["enabled"], true);
    assert!(jobs[0]["next_ms"].as_i64().is_some(), "{parsed}");
    assert!(parsed["now_ms"].as_i64().unwrap_or(0) > 0);
    assert!(
        parsed["jobs_file"]
            .as_str()
            .unwrap_or("")
            .ends_with("jobs.toml"),
        "{parsed}"
    );
}

/// Switching a job off is not removing it: the file keeps the prompt, and `--json` says so.
#[test]
fn cron_disable_keeps_the_job_and_enable_brings_it_back() {
    let home = tempfile::tempdir().unwrap();
    let added = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &[
            "cron",
            "add",
            "--name",
            "brief",
            "--schedule",
            "hourly",
            "--prompt",
            "brief me",
        ],
    );
    assert!(added.status.success());

    let off = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &["cron", "disable", "brief"],
    );
    assert!(
        off.status.success(),
        "{}",
        String::from_utf8_lossy(&off.stderr)
    );
    let out = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &["cron", "list", "--json"],
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(parsed["jobs"][0]["enabled"], false, "{parsed}");
    assert_eq!(parsed["jobs"][0]["prompt"], "brief me");
    assert!(
        parsed["jobs"][0]["next_ms"].is_null(),
        "a disabled job has no next fire"
    );

    let on = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &["cron", "enable", "brief"],
    );
    assert!(on.status.success());
    let out = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &["cron", "list", "--json"],
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(parsed["jobs"][0]["enabled"], true);

    let missing = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &["cron", "disable", "nope"],
    );
    assert!(!missing.status.success());
    let err = String::from_utf8_lossy(&missing.stderr);
    assert!(err.contains("no job named `nope`"), "{err}");
}

/// `cron logs --json`: the answer, the text, and how much of it was left on disk.
#[test]
fn cron_logs_json_hands_over_the_answer_and_the_text() {
    let home = tempfile::tempdir().unwrap();
    let added = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &[
            "cron",
            "add",
            "--name",
            "brief",
            "--schedule",
            "hourly",
            "--prompt",
            "brief me",
        ],
    );
    assert!(added.status.success());
    let runs = home.path().join(".eclipse/cron/runs/brief");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::write(
        runs.join("1700000000000.md"),
        "# brief \u{2014} 2026-11-14 22:13\n\nschedule every 1h\n\n---\n\nthe answer\n",
    )
    .unwrap();

    let out = run_cmd(
        home.path(),
        "",
        "http://127.0.0.1:1/v1",
        &["cron", "logs", "brief", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(parsed["job"], "brief");
    let runs = parsed["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1, "{parsed}");
    assert_eq!(runs[0]["answer"], "the answer");
    assert_eq!(runs[0]["truncated"], false);
    assert!(runs[0]["text"].as_str().unwrap().contains("the answer"));
    assert!(runs[0]["path"]
        .as_str()
        .unwrap()
        .ends_with("1700000000000.md"));
}

/// `--no-mcp` takes the servers out of the process, not out of a menu: with the flag nothing is
/// spawned and nothing is reported, so a server that hangs or is missing cannot cost a startup.
#[cfg(unix)]
#[test]
fn no_mcp_means_no_server_is_started_and_nothing_is_reported() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("plugins");
    std::fs::create_dir_all(plugins.join("dead")).unwrap();
    std::fs::write(
        plugins.join("dead").join("plugin.toml"),
        "name = \"dead\"\n\n[[mcp]]\nname = \"gone\"\ncommand = \"/nonexistent/server\"\n",
    )
    .unwrap();
    let config = format!(
        "[plugins]\ndir = \"{}\"\nenabled = [\"dead\"]\n",
        plugins.display()
    );

    let without = run_cmd(home.path(), &config, &dead_base(), &["tools", "list"]);
    let with = run_cmd(
        home.path(),
        &config,
        &dead_base(),
        &["--no-mcp", "tools", "list"],
    );
    let said = |out: &std::process::Output| {
        format!(
            "{}{}",
            stdout(out),
            String::from_utf8_lossy(&out.stderr).into_owned()
        )
    };
    let a = said(&without);
    assert!(
        a.contains("gone") || a.contains("nonexistent"),
        "the broken server is reported when MCP is on: {a}"
    );
    let b = said(&with);
    assert!(
        !b.contains("gone") && !b.contains("nonexistent"),
        "--no-mcp still mentioned the server it was told to skip: {b}"
    );
}

/// A status subcommand exists so a script can branch on it. `systemctl is-active` answering
/// `inactive` (exit 3) printed a line and returned success — exit 0 for a gateway that is down.
#[cfg(unix)]
#[test]
fn gateway_status_exits_non_zero_when_the_unit_is_down() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let fake = bin.path().join("systemctl");
    let write_fake = |body: &str| {
        std::fs::write(&fake, body).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let run_status = || {
        Command::new(env!("CARGO_BIN_EXE_eclipse"))
            .args(["gateway", "status"])
            .env_clear()
            .env("HOME", home.path())
            .env("NO_COLOR", "1")
            .env("PATH", bin.path())
            .output()
            .unwrap()
    };

    // Down: systemctl says so with its own exit status, and the CLI must not call that success.
    write_fake("#!/bin/sh\necho inactive\nexit 3\n");
    let out = run_status();
    assert_eq!(
        out.status.code(),
        Some(1),
        "a gateway that is not running is a failure for a script: {out:?}"
    );
    assert!(stdout(&out).contains("inactive"), "{}", stdout(&out));

    // Up: the same call is a success.
    write_fake("#!/bin/sh\necho active\nexit 0\n");
    let out = run_status();
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("is up"), "{}", stdout(&out));
}

/// One shared shape for the three unit commands: a fake `systemctl` on `PATH` that answers whatever
/// the test needs, and a HOME with no units in it.
#[cfg(unix)]
fn with_fake_systemctl(exits_zero: bool, args: &[&str]) -> (Output, tempfile::TempDir) {
    use std::os::unix::fs::PermissionsExt;

    // The fake lives inside the same temp dir as HOME, so one TempDir owns both and nothing leaks.
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("systemctl");
    std::fs::write(
        &fake,
        if exits_zero {
            "#!/bin/sh\nexit 0\n"
        } else {
            "#!/bin/sh\necho 'Failed to disable unit: Interactive authentication required.' >&2\nexit 1\n"
        },
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(args)
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("PATH", &bin)
        .output()
        .unwrap();
    (out, home)
}

/// `stop` ignored the `disable --now` status and printed "stopped and disabled" either way: a
/// gateway that refused to stop looked like a successful one.
#[cfg(unix)]
#[test]
fn gateway_stop_says_it_failed_when_systemctl_did_not_take_it() {
    let (out, _home) = with_fake_systemctl(false, &["gateway", "stop"]);
    assert!(
        !out.status.success(),
        "a stop that did not happen is not a success: {out:?}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("may still be running"),
        "the failure says what state the gateway may be in: {err}"
    );
    assert!(
        !stdout(&out).contains("stopped and disabled"),
        "and it does not claim it stopped: {}",
        stdout(&out)
    );

    let (out, _home) = with_fake_systemctl(true, &["gateway", "stop"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("stopped and disabled"));
}

/// `start` is the inverse of `stop`: `enable --now`, never a `disable`, and no unit rewrite. The
/// argv is what the test reads, because the tempting implementation — "restart is stop then
/// start" — would disable the unit that the next reboot needs.
#[cfg(unix)]
#[test]
fn gateway_start_enables_and_never_disables() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let unit = home
        .path()
        .join(".config/systemd/user/eclipse-gateway.service");
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, "[Unit]\nDescription=test\n").unwrap();
    let bin = home.path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = home.path().join("calls.txt");
    // Inactive until the enable lands, active afterwards: a `start` that reported success without
    // watching the unit settle would pass the first half and fail this one.
    std::fs::write(
        bin.join("systemctl"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\n\
             case \"$*\" in\n  *is-active*)\n    \
             if grep -q enable {log}; then echo active; exit 0; fi\n    \
             echo inactive; exit 3;;\nesac\nexit 0\n",
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        bin.join("systemctl"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["gateway", "start"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        // The fake first, so it wins; the system dirs behind it for `grep` inside the fake.
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("started and enabled"),
        "{}",
        stdout(&out)
    );

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("--user enable --now eclipse-gateway.service"),
        "the unit has to be enabled as well as started: {calls}"
    );
    assert!(
        !calls.contains("disable"),
        "start must never disable what it starts: {calls}"
    );
    assert!(
        !calls.contains("daemon-reload") && !calls.contains("install"),
        "start does not rewrite the unit: {calls}"
    );
}

/// With no unit on disk, `start` names `install` and does not guess a profile: writing a unit
/// takes the `--profile`/`--config` the person has to choose.
#[cfg(unix)]
#[test]
fn gateway_start_refuses_when_nothing_is_installed() {
    let (out, _home) = with_fake_systemctl(true, &["gateway", "start"]);
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("eclipse gateway install"), "{err}");
}

/// `stop` is `disable --now`, so the obvious `systemctl start` afterwards comes back for one boot
/// and then vanishes. The command that restores both halves is the line this guards.
#[cfg(unix)]
#[test]
fn gateway_stop_says_how_to_come_back() {
    let (out, _home) = with_fake_systemctl(true, &["gateway", "stop"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("eclipse gateway start"),
        "{}",
        stdout(&out)
    );
}

/// `cron install-timer` wrote both units, failed to enable the timer, printed the manual steps and
/// exited 0 — a provisioning script saw a working schedule that does not tick.
#[cfg(unix)]
#[test]
fn cron_install_timer_fails_when_the_timer_cannot_be_enabled() {
    let (out, home) = with_fake_systemctl(false, &["cron", "install-timer"]);
    assert!(
        !out.status.success(),
        "a timer that is written but not enabled is a failed install: {out:?}"
    );
    // The files are still written — the error is about enabling, and it names the directory.
    let unit = home
        .path()
        .join(".config/systemd/user/eclipse-cron.service");
    assert!(unit.is_file(), "the unit still lands on disk: {out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("did not enable the timer"),
        "stderr names what failed: {err}"
    );
    assert!(
        stdout(&out).contains("systemctl --user enable --now eclipse-cron.timer"),
        "stdout carries the two commands to run: {}",
        stdout(&out)
    );
}

/// The same rule for the gateway unit. Needs the sibling `eclipse-gateway` binary, which the gate
/// builds (`verify.sh` builds the workspace before the tests); a tree that only built this crate
/// fails here, naming the missing binary, rather than passing a test that asserted nothing (`#1980`).
#[cfg(unix)]
#[test]
fn gateway_install_fails_when_the_unit_cannot_be_enabled() {
    require_gateway_binary();
    let (out, home) = with_fake_systemctl(false, &["gateway", "install"]);
    assert!(
        !out.status.success(),
        "a unit that is written but not enabled is a failed install: {out:?}"
    );
    assert!(
        home.path()
            .join(".config/systemd/user/eclipse-gateway.service")
            .is_file(),
        "the unit is still written, so the message can point at it: {out:?}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("did not enable it"), "{err}");
}

/// A `systemctl` that answers `is-active` and `is-enabled` from what the test says, and records every
/// argv — so "did it restart" is an assertion about the calls, not an inference from the printed line.
#[cfg(unix)]
fn fake_systemd(
    home: &std::path::Path,
    active: bool,
    enabled: bool,
) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let bin = home.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = home.join("calls.txt");
    let (active_word, active_code) = if active {
        ("active", 0)
    } else {
        ("inactive", 3)
    };
    let (enabled_word, enabled_code) = if enabled {
        ("enabled", 0)
    } else {
        ("disabled", 1)
    };
    std::fs::write(
        bin.join("systemctl"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\n\
             case \"$*\" in\n\
             \t*is-active*) echo {active_word}; exit {active_code};;\n\
             \t*is-enabled*) echo {enabled_word}; exit {enabled_code};;\n\
             esac\nexit 0\n",
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        bin.join("systemctl"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    (bin, log)
}

/// The sibling `eclipse-gateway` binary, asserted present instead of silently skipped (`#1980`).
///
/// `gateway install` writes a unit whose `ExecStart` is that binary, so a test of the install path
/// is meaningless without it. Returning `()` from the test said "ok" for three tests that asserted
/// nothing on a single-crate run; a build order the gate already keeps (`verify.sh` builds the
/// workspace first) is now a requirement the test states.
#[cfg(unix)]
fn require_gateway_binary() {
    let beside =
        std::path::Path::new(env!("CARGO_BIN_EXE_eclipse")).with_file_name("eclipse-gateway");
    assert!(
        beside.is_file(),
        "{} is not built — build the workspace (`cargo build --workspace`, or ./verify.sh) so \
         `gateway install` has a binary to point the unit at",
        beside.display()
    );
}

#[cfg(unix)]
fn run_gateway(home: &std::path::Path, bin: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .unwrap()
}

/// `#603`: `start` returned on `is_active()` alone, so a gateway that was running but never enabled
/// printed "already up; nothing to do" and then vanished at the next reboot.
#[cfg(unix)]
#[test]
fn gateway_start_enables_a_running_unit_that_was_never_enabled() {
    let home = tempfile::tempdir().unwrap();
    let unit = home
        .path()
        .join(".config/systemd/user/eclipse-gateway.service");
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, "[Unit]\nDescription=test\n").unwrap();
    let (bin, log) = fake_systemd(home.path(), true, false);

    let out = run_gateway(home.path(), &bin, &["gateway", "start"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("enabled it so it survives a reboot"),
        "an active gateway that was never enabled is not \"nothing to do\": {}",
        stdout(&out)
    );

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("--user enable eclipse-gateway.service"),
        "the enable is the half that survives a reboot: {calls}"
    );
    assert!(
        !calls.contains("--now") && !calls.contains("restart"),
        "the process is already up; enabling must not bounce it: {calls}"
    );
}

/// And the unchanged half: running *and* enabled is still a no-op, with no `enable` in the log.
#[cfg(unix)]
#[test]
fn gateway_start_on_a_running_enabled_gateway_does_nothing() {
    let home = tempfile::tempdir().unwrap();
    let unit = home
        .path()
        .join(".config/systemd/user/eclipse-gateway.service");
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, "[Unit]\nDescription=test\n").unwrap();
    let (bin, log) = fake_systemd(home.path(), true, true);

    let out = run_gateway(home.path(), &bin, &["gateway", "start"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("already up; nothing to do"));

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        !calls.contains("--user enable eclipse-gateway.service")
            && !calls.contains("--user restart eclipse-gateway.service"),
        "nothing to do means nothing done: {calls}"
    );
}

/// `#603`: `enable --now` is a no-op on an active unit, so re-running `install` after an upgrade left
/// the *old* process serving the *old* binary while the command reported the new unit as up.
#[cfg(unix)]
#[test]
fn gateway_install_restarts_a_running_gateway() {
    require_gateway_binary();
    let home = tempfile::tempdir().unwrap();
    let (bin, log) = fake_systemd(home.path(), true, true);

    let out = run_gateway(home.path(), &bin, &["gateway", "install"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("restarted"),
        "an install over a running gateway says it replaced the process: {}",
        stdout(&out)
    );

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("--user restart eclipse-gateway.service"),
        "the running process is still the old one without this: {calls}"
    );
    assert!(
        calls.contains("--user enable --now eclipse-gateway.service"),
        "the unit is still enabled: {calls}"
    );
}

/// A stopped gateway was just started by `enable --now`; restarting it too would be a bounce nobody
/// asked for, and on a oneshot-style start it would double the boot work.
#[cfg(unix)]
#[test]
fn gateway_install_does_not_restart_a_stopped_gateway() {
    require_gateway_binary();
    let home = tempfile::tempdir().unwrap();
    let (bin, log) = fake_systemd(home.path(), false, false);

    let out = run_gateway(home.path(), &bin, &["gateway", "install"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("enabled"), "{}", stdout(&out));

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        !calls.contains("restart"),
        "nothing was running, so nothing is bounced: {calls}"
    );
}

/// `--profile` used to change nothing about where the write went: `config set` edited the base file
/// every profile shares, while the profile's own overlay pinned the key — so the command printed the
/// overlay's old value and the profile kept serving it.
#[test]
fn config_set_with_a_profile_writes_the_overlay_that_actually_wins() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let base = home.path().join(".eclipse/config.toml");
    let before = std::fs::read_to_string(&base).unwrap();

    // What the profile serves today: its overlay pins the model.
    let overlay = home.path().join(".eclipse/profiles/work/config.toml");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, "[provider]\nmodel = \"old-model\"\n").unwrap();

    let out = run(
        home.path(),
        &[
            "--profile",
            "work",
            "config",
            "set",
            "provider.model",
            "new-model",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(&base).unwrap(),
        before,
        "the base file is shared by every profile and does not change"
    );
    let written = std::fs::read_to_string(&overlay).unwrap();
    assert!(written.contains("model = \"new-model\""), "{written}");
    // The echo is what the profile will serve next, not the value it shadowed.
    let said = stdout(&out);
    assert!(
        said.contains("new-model") && said.contains(&overlay.display().to_string()),
        "{said}"
    );
    let keys = stdout(&run(home.path(), &["--profile", "work", "config", "keys"]));
    assert!(
        keys.contains("provider.model = \"new-model\""),
        "a fresh load under the profile agrees: {keys}"
    );

    // Unsetting goes to the same file, for the same reason.
    let out = run(
        home.path(),
        &["--profile", "work", "config", "unset", "provider.model"],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        std::fs::read_to_string(&overlay)
            .unwrap()
            .contains("# model = \"new-model\""),
        "the overlay is where the line was commented out"
    );

    // A profile with no overlay yet gets one, rather than an error about the shared file.
    let fresh = home.path().join(".eclipse/profiles/fresh/config.toml");
    let out = run(
        home.path(),
        &["--profile", "fresh", "config", "set", "web.port", "9100"],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        std::fs::read_to_string(&fresh)
            .unwrap()
            .contains("port = 9100"),
        "the first set under a new profile creates its overlay"
    );
    assert_eq!(
        std::fs::read_to_string(&base).unwrap(),
        before,
        "and still leaves the shared file alone"
    );
}

/// `#1063`: `/set` in a profile session wrote the base file every profile shares and then reported
/// the overlay's value — so the edit looked like a no-op while the shared file changed underneath.
/// It now writes where `config set` writes, and the base file is left alone.
#[test]
fn set_in_a_profile_session_writes_the_overlay_and_leaves_the_base_alone() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"base-model\"\n",
    );
    let base = home.path().join(".eclipse/config.toml");
    let before = std::fs::read_to_string(&base).unwrap();

    // The overlay already pins the key: the shape in which the old echo was the overlay's value.
    let overlay = home.path().join(".eclipse/profiles/work/config.toml");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, "[provider]\nmodel = \"old-model\"\n").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--profile", "work", "--plain"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"/set provider.model new-model\n/quit\n")
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let said = stdout(&out);
    assert!(
        said.contains("new-model"),
        "the echo is the value written: {said}"
    );
    assert_eq!(
        std::fs::read_to_string(&base).unwrap(),
        before,
        "the shared base file does not change"
    );
    assert!(
        std::fs::read_to_string(&overlay)
            .unwrap()
            .contains("model = \"new-model\""),
        "the overlay is where it landed"
    );
    let keys = stdout(&run(home.path(), &["--profile", "work", "config", "keys"]));
    assert!(
        keys.contains("provider.model = \"new-model\""),
        "a fresh load under the profile agrees: {keys}"
    );
}

/// `--approvals-out` promises "record the calls that wait, write them here, exit 3". With `--yes` —
/// or `[cli] approval = "auto"` in the config, the same decision written down — nothing waits, so the
/// run did not park, wrote no file, and exited 0. Accepted with no warning.
#[test]
fn approvals_out_is_refused_when_approvals_are_automatic() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let out_file = home.path().join("waiting.json");

    for (args, why) in [
        (
            vec![
                "-y",
                "run",
                "--approvals-out",
                out_file.to_str().unwrap(),
                "hello",
            ],
            "--yes",
        ),
        (
            vec![
                "run",
                "--approvals-out",
                out_file.to_str().unwrap(),
                "hello",
            ],
            "[cli] approval = auto",
        ),
    ] {
        if why == "[cli] approval = auto" {
            assert!(run(home.path(), &["config", "set", "cli.approval", "auto"])
                .status
                .success());
        }
        let out = run(home.path(), &args);
        assert!(
            !out.status.success(),
            "{why}: the pair is not a run that can park: {out:?}"
        );
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            err.contains("--approvals-out") && err.contains("nothing waits"),
            "{why}: {err}"
        );
        assert!(
            !out_file.exists(),
            "{why}: and no file is written by a run that refused to start"
        );
        // Back to asking, so the next round tests its own spelling and not this one.
        assert!(run(home.path(), &["config", "set", "cli.approval", "ask"])
            .status
            .success());
    }
}

/// A delivery path that cannot be written is a fact about one job, not a reason to abandon the tick.
/// The `?` on the write skipped every other due job and lost this one's outcome, so `cron list` kept
/// reporting the run before it — a job that ran, invisibly, every minute.
#[cfg(unix)]
#[test]
fn one_jobs_failed_delivery_does_not_abort_the_tick() {
    let home = tempfile::tempdir().unwrap();
    let config = "[tools]\nwrite_file = \"allow\"\n";
    let (base, bodies, server) =
        serve_replies(vec![text_reply("first reply"), text_reply("second reply")]);

    // The delivery target is itself a directory: the write fails every time.
    let blocked = home.path().join("blocked");
    std::fs::create_dir_all(&blocked).unwrap();
    for (name, deliver) in [("alpha", blocked), ("beta", home.path().join("beta.md"))] {
        let added = run_cmd(
            home.path(),
            config,
            &base,
            &[
                "cron",
                "add",
                "--name",
                name,
                "--schedule",
                "every 1m",
                "--prompt",
                "say something",
                "--deliver",
                deliver.to_str().unwrap(),
            ],
        );
        assert!(added.status.success(), "{added:?}");
    }

    let ran = run_cmd(home.path(), config, &base, &["cron", "run", "--force"]);
    // The mock server is still waiting for the second job's request when the tick gave up on it, so
    // joining it here would hang a broken build instead of failing it. Wait a bounded time for it to
    // finish and carry on either way: the assertions below say what actually happened.
    let (done, waited) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(server.join().is_ok());
    });
    let _ = waited.recv_timeout(Duration::from_secs(10));
    let out = String::from_utf8_lossy(&ran.stdout).to_string();
    let err = String::from_utf8_lossy(&ran.stderr).to_string();

    // Both jobs ran, even though the first could not deliver.
    assert_eq!(
        // `try_iter`, not `iter`: draining the channel to its end would wait for a message that a
        // broken tick never sends, hanging the test instead of failing it.
        bodies.try_iter().count(),
        2,
        "both jobs reached the model: {out}"
    );
    assert!(out.contains("beta"), "the second job still ran: {out}");
    assert!(
        out.contains("the delivery to") && out.contains("failed"),
        "the problem is said out loud: {out}{err}"
    );
    assert!(
        home.path().join("beta.md").is_file(),
        "the second job's delivery landed"
    );

    // The tick reports the failure, and the job whose delivery failed still recorded its outcome.
    assert_eq!(ran.status.code(), Some(1), "{out}{err}");
    let listed = run_cmd(home.path(), config, &base, &["cron", "list"]);
    let listed = String::from_utf8_lossy(&listed.stdout).to_string();
    assert!(listed.contains("alpha"), "{listed}");
    assert!(
        !listed.contains("never run"),
        "a job that ran is not listed as never run: {listed}"
    );

    // And the run log for the job whose delivery failed carries the problem.
    let runs = home.path().join(".eclipse/cron/runs/alpha");
    let log = std::fs::read_dir(&runs).unwrap().next().unwrap().unwrap();
    let text = std::fs::read_to_string(log.path()).unwrap();
    assert!(text.contains("the delivery to"), "{text}");
}

/// `restart` is `systemctl --user restart` and nothing else: composing it out of `stop` and
/// `start` would disable the unit on the way past, and the next boot would have no gateway.
#[cfg(unix)]
#[test]
fn gateway_restart_restarts_without_disabling() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let unit = home
        .path()
        .join(".config/systemd/user/eclipse-gateway.service");
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, "[Unit]\nDescription=test\n").unwrap();
    let bin = home.path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = home.path().join("calls.txt");
    std::fs::write(
        bin.join("systemctl"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\n\
             case \"$*\" in\n  *is-active*) echo active; exit 0;;\nesac\nexit 0\n",
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        bin.join("systemctl"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["gateway", "restart"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("restarted"), "{}", stdout(&out));
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("--user restart eclipse-gateway.service"),
        "{calls}"
    );
    assert!(
        !calls.contains("disable"),
        "restart never disables: {calls}"
    );
    assert!(!calls.contains("enable"), "nor touches enablement: {calls}");
}

/// With no unit there is nothing to restart, and the refusal names the command that writes one.
#[cfg(unix)]
#[test]
fn gateway_restart_refuses_when_nothing_is_installed() {
    let (out, _home) = with_fake_systemctl(true, &["gateway", "restart"]);
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("eclipse gateway install"), "{err}");
}

// ---------------------------------------------------------------------------------------------
// M225: `/bg` and `/tasks` — work that outlives the prompt.
// ---------------------------------------------------------------------------------------------

/// A stub endpoint that answers every non-chat request at once and chat requests after `delay`.
///
/// `delay: None` never answers: the run stays in flight until something kills it, which is what
/// the cancel and the kill tests need. Probes (`/models`, `/props`, anything that opens and
/// closes without a request line) are answered immediately, or counted as turns — the lesson from
/// #224's test, where a reachability probe was answered as if it were the question.
#[cfg(unix)]
fn serve_turns(delay: Option<Duration>, content: &str) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let content = content.to_string();
    let handle = std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut s) = conn else { return };
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&chunk[..n]),
                }
            }
            // A connection that closed before sending anything is a probe, not a request.
            if head.windows(4).position(|w| w == b"\r\n\r\n").is_none() {
                continue;
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            let is_chat =
                text.starts_with("POST") && text.to_ascii_lowercase().contains("/chat/completions");
            if !is_chat {
                let body = "{\"data\":[{ \"id\": \"m\" }]}";
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                continue;
            }
            let body = serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}]
            })
            .to_string();
            match delay {
                // Hold the connection open and answer nothing: the run is waiting on a model,
                // which is where a task spends most of its time.
                None => std::thread::sleep(Duration::from_secs(30)),
                Some(d) => {
                    std::thread::sleep(d);
                    let _ = write!(
                        s,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            }
        }
    });
    (base, handle)
}

#[cfg(unix)]
fn registry_of(home: &std::path::Path) -> eclipse_core::tasks::Registry {
    eclipse_core::tasks::Registry::new(home.join(".eclipse/state"))
}

/// Poll the registry until `done` holds for the only task in it, or the deadline passes.
#[cfg(unix)]
/// Wait until the child has written its first record. A background entry is visible before the
/// child has appended anything, so a test that signals the pid the moment the row says `running`
/// is racing the child's first write.
#[cfg(unix)]
fn wait_for_records(
    store: &eclipse_core::session::SessionStore,
    session: &str,
) -> Vec<eclipse_core::session::Record> {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(records) = store.load_records(session) {
            if !records.is_empty() {
                return records;
            }
        }
        if std::time::Instant::now() > deadline {
            panic!("timed out waiting for {session} to have a transcript");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_task(
    registry: &eclipse_core::tasks::Registry,
    what: &str,
    done: impl Fn(&eclipse_core::tasks::Task) -> bool,
) -> eclipse_core::tasks::Task {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(task) = registry.list().into_iter().next() {
            if done(&task) {
                return task;
            }
        }
        if std::time::Instant::now() > deadline {
            panic!("timed out waiting for {what}: {:?}", registry.list());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn signal(pid: u32, sig: libc::c_int) {
    // SAFETY: sending a signal to a pid this test started; nothing is dereferenced.
    assert_eq!(
        unsafe { libc::kill(pid as libc::pid_t, sig) },
        0,
        "kill({pid}, {sig})"
    );
}

/// #225's first promise: `/bg` returns at once, and the run it started is still going afterwards.
#[cfg(unix)]
#[test]
fn a_background_task_outlives_the_prompt_that_started_it() {
    let home = tempfile::tempdir().unwrap();
    let (base, server) = serve_turns(Some(Duration::from_millis(2_500)), "done and dusted");
    let out = repl_against(
        home.path(),
        "[provider]\nmax_retries = 0\n",
        &base,
        "/bg summarise the issues\n/tasks\n/quit\n",
    );
    let registry = registry_of(home.path());

    // `/bg` answered with an id, and the composer took the next line before the run finished:
    // `/tasks` printed a live state, which is the proof that the prompt came back at once.
    let text = format!("{}{}", stdout(&out), String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("background:"), "{text}");
    assert!(text.contains("summarise the issues"), "{text}");
    assert!(
        text.contains("running") || text.contains("starting"),
        "the task was already finished when /tasks listed it: {text}"
    );
    let listed = registry.list();
    assert_eq!(listed.len(), 1, "one task: {listed:?}");
    let id = listed[0].session.clone();
    assert!(
        text.contains(&id),
        "/tasks did not name the id /bg printed: {text}"
    );
    assert!(
        !listed[0].settled(),
        "the run must outlive the prompt that started it: {:?}",
        listed[0]
    );

    // It finishes on its own, in a process that is not the REPL's.
    let done = wait_for_task(&registry, "the task to finish", |t| t.settled());
    assert_eq!(
        done.state_now(),
        eclipse_core::tasks::State::Done,
        "{done:?}"
    );
    assert_eq!(done.session, id);

    // And it is a session like any other: stored, answered, and listed.
    let store =
        eclipse_core::session::SessionStore::new(home.path().join(".eclipse/state/sessions"));
    let records = store.load_records(&id).expect("the transcript is stored");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0].message.role, eclipse_core::message::Role::User);
    assert_eq!(
        records[0].message.content.as_deref(),
        Some("summarise the issues")
    );
    assert_eq!(
        records[1].message.content.as_deref(),
        Some("done and dusted"),
        "the answer landed in the background session"
    );
    let list = run(
        home.path(),
        &[
            "--config",
            home.path().join("c.toml").to_str().unwrap(),
            "sessions",
            "list",
        ],
    );
    assert!(list.status.success(), "{list:?}");
    assert!(stdout(&list).contains(&id), "{}", stdout(&list));

    // The stub thread is left looping on `accept`: it has one more connection to answer than
    // this test has turns, and joining it would wait for a request nobody is going to make.
    drop(server);
}

/// The honest answer for a process that was killed: `died`, not `running` for the rest of the day.
#[cfg(unix)]
#[test]
fn a_killed_background_task_reads_died_not_running() {
    let home = tempfile::tempdir().unwrap();
    let (base, _server) = serve_turns(None, "never");
    let out = repl_against(
        home.path(),
        "[provider]\nmax_retries = 0\n",
        &base,
        "/bg wait for a model that never answers\n/quit\n",
    );
    // `#1981`: `success() || !success()` asserted nothing; `/quit` leaving the background task to
    // its own process is a clean exit, and the sibling test above says the same.
    assert!(out.status.success(), "{out:?}");
    let registry = registry_of(home.path());
    let live = wait_for_task(&registry, "the child to start working", |t| {
        t.state == eclipse_core::tasks::State::Running
    });
    let pid = live.pid;
    signal(pid, libc::SIGKILL);

    let dead = wait_for_task(&registry, "the entry to read died", |t| t.died());
    assert_eq!(
        dead.state,
        eclipse_core::tasks::State::Running,
        "nothing rewrote it"
    );
    assert_eq!(dead.state_now(), eclipse_core::tasks::State::Died);

    // `/tasks` says so, and the row still carries what the run last did.
    let out = repl_against(
        home.path(),
        "[provider]\nmax_retries = 0\n",
        &base,
        "/tasks\n/quit\n",
    );
    let text = stdout(&out);
    assert!(text.contains("died"), "{text}");
    assert!(text.contains(&dead.session), "{text}");
}

/// Stopping a task cancels the turn, so the transcript keeps the question and the entry says it
/// was stopped — the same record a cancelled dashboard run leaves.
#[cfg(unix)]
#[test]
fn stopping_a_background_task_records_that_it_was_stopped() {
    let home = tempfile::tempdir().unwrap();
    let (base, _server) = serve_turns(None, "never");
    let out = repl_against(
        home.path(),
        "[provider]\nmax_retries = 0\n",
        &base,
        "/bg wait for a model that never answers\n/quit\n",
    );
    assert!(out.status.success(), "{out:?}");
    let registry = registry_of(home.path());
    let live = wait_for_task(&registry, "the child to start working", |t| {
        t.state == eclipse_core::tasks::State::Running
    });
    // The row says `running` the moment the child starts; the child appends its question a moment
    // later. Signalling in between kills a run that has a row and no transcript, which is a
    // different case from the one this test is about — and a race the machine gets to decide.
    let store =
        eclipse_core::session::SessionStore::new(home.path().join(".eclipse/state/sessions"));
    let question = wait_for_records(&store, &live.session);

    let pid = live.pid;
    signal(pid, libc::SIGTERM);

    let stopped = wait_for_task(&registry, "the entry to say stopped", |t| t.settled());
    assert_eq!(
        stopped.state_now(),
        eclipse_core::tasks::State::Stopped,
        "{stopped:?}"
    );
    assert!(stopped.detail.contains("signal"), "{stopped:?}");

    // The process is gone, and the question is still in the session with no answer beside it.
    let records = store
        .load_records(&stopped.session)
        .expect("the transcript");
    assert_eq!(
        question.len(),
        1,
        "the child had written its question: {question:?}"
    );
    assert_eq!(
        records.len(),
        1,
        "the question stays, unanswered: {records:?}"
    );
    assert_eq!(
        records[0].message.content.as_deref(),
        Some("wait for a model that never answers")
    );
}

/// `/bg` is a composer's verb: a run, a cron job and the gateway all refuse it in one sentence.
#[cfg(unix)]
#[test]
fn a_run_a_cron_job_and_the_gateway_refuse_bg() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();

    let out = run(home.path(), &["run", "/bg count the files"]);
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("/bg"), "{err}");
    assert!(err.contains("eclipse run"), "{err}");

    let out = run(
        home.path(),
        &[
            "cron",
            "add",
            "--name",
            "spawner",
            "--schedule",
            "hourly",
            "--prompt",
            "/bg count the files",
        ],
    );
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("/bg") && err.contains("cron job"), "{err}");
    assert!(
        !home.path().join(".eclipse/cron/jobs.toml").exists(),
        "a refused job is not written"
    );
}

/// The third surface the sentence names: a gateway `/v1` caller has no composer to return to
/// either, and a regression that answered `/bg` as a question would have been invisible to a test
/// of `run` and `cron` alone (`#2087`). The gateway is asked over HTTP, the way a caller asks it.
#[cfg(unix)]
#[test]
fn the_gateway_refuses_bg_too() {
    use std::io::BufRead;

    require_gateway_binary();
    // The token a real install has is 32 random hex characters; this one is a longer, obviously
    // test-shaped phrase, because the same value has to be written into the config and into the
    // request below.
    let token = "the-suite-shared-test-token-0001";
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\nmax_retries = 0\n\
             [web]\nhost = \"127.0.0.1\"\nport = 0\nauth_token = \"{token}\"\n"
        ),
    );
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_eclipse")).with_file_name("eclipse-gateway");
    let mut child = Command::new(bin)
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // `port = 0` and the banner, never a `:0` bind that is dropped again: the port this process
    // actually got is the only one no parallel test can take from it (`#329`).
    let mut banner = String::new();
    {
        let mut lines = std::io::BufReader::new(child.stdout.take().unwrap());
        for _ in 0..20 {
            let mut line = String::new();
            if lines.read_line(&mut line).unwrap() == 0 {
                break;
            }
            if line.contains("http://") {
                banner = line;
                break;
            }
        }
    }
    let addr = banner
        .rsplit("http://")
        .next()
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_default()
        .to_string();
    assert!(
        !addr.is_empty(),
        "the gateway never said where it listens: {banner:?}"
    );

    let body = "{\"messages\":[{\"role\":\"user\",\"content\":\"/bg count the files\"}]}";
    let mut s = std::net::TcpStream::connect(&addr).unwrap();
    // A deadline, so a gateway that answers and then keeps the socket open fails this test instead
    // of hanging the binary the way an untimed `accept()` used to (`#1979`).
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "POST /v1/chat/completions HTTP/1.1\r\nhost: {addr}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\
         authorization: Bearer {token}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    let _ = child.kill();
    let _ = child.wait();

    assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
    assert!(
        resp.contains("/bg") && resp.contains("the gateway"),
        "the gateway did not refuse it in the shared sentence: {resp}"
    );
}

/// `#226`: `/yolo on` is a mode this *process* enters, and the assertion is the tool outcome —
/// `read_file` is under `ask`, so with no keyboard it would be declined; under `/yolo on` it runs
/// and the model is sent its output.
#[cfg(unix)]
#[test]
fn yolo_on_runs_a_tool_the_ask_policy_would_have_declined() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "FILE-CONTENT-BY-NOX").unwrap();
    let config = "[tools]\nread_file = \"ask\"\n[provider]\nmax_retries = 0\n";
    let (base, bodies, server) = serve_tool_for_repl("read_file", "{\"path\":\"a.txt\"}", "done");
    let out = repl_against(home.path(), config, &base, "/yolo on\nread a.txt\n/quit\n");
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 2, "one tool call, one follow-up");
    assert!(
        sent[1].contains("FILE-CONTENT-BY-NOX"),
        "the call should have run; the model was sent: {}",
        sent[1]
    );
}

/// And `/yolo off` takes it back inside a session a `--yes` flag started: "this session" is what
/// the flag meant, so the switch has to work in both directions.
#[cfg(unix)]
#[test]
fn yolo_off_parks_the_call_again_in_a_yes_session() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "FILE-CONTENT-BY-NOX").unwrap();
    let config = "[tools]\nread_file = \"ask\"\n[provider]\nmax_retries = 0\n";
    let (base, bodies, server) = serve_tool_for_repl("read_file", "{\"path\":\"a.txt\"}", "done");
    let out = repl_with_args(
        home.path(),
        config,
        &base,
        &["--yes"],
        "/yolo off\nread a.txt\n/quit\n",
    );
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let sent: Vec<String> = bodies.iter().collect();
    assert_eq!(sent.len(), 2, "one tool call, one follow-up");
    assert!(
        !sent[1].contains("FILE-CONTENT-BY-NOX"),
        "the call should have parked: {}",
        sent[1]
    );
    assert!(
        sent[1].contains("declined to run"),
        "expected a refusal, got: {}",
        sent[1]
    );
}

/// The mode lives in the process and nowhere else: toggling it twice leaves the config
/// byte-identical, which is the whole reason a forgotten `/yolo on` cannot become the next
/// session's policy.
#[cfg(unix)]
#[test]
fn yolo_writes_nothing_to_the_config_and_a_new_process_is_back_to_the_file() {
    let home = tempfile::tempdir().unwrap();
    let config =
        "[tools]\nread_file = \"ask\"\n[cli]\napproval = \"ask\"\n[provider]\nmax_retries = 0\n";
    let before = {
        let out = repl_against(
            home.path(),
            config,
            "http://127.0.0.1:1/v1",
            "/yolo on\n/quit\n",
        );
        assert!(out.status.success(), "{out:?}");
        std::fs::read(home.path().join("c.toml")).unwrap()
    };
    let out = repl_against(
        home.path(),
        config,
        "http://127.0.0.1:1/v1",
        "/yolo on\n/yolo off\n/quit\n",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read(home.path().join("c.toml")).unwrap(),
        before,
        "`/yolo` is a process setting: the file is untouched"
    );

    // A fresh session from the same config, with no `/yolo` and no `--yes`, is back to `ask` —
    // asserted the same way, through what the tool did.
    std::fs::write(home.path().join("a.txt"), "FILE-CONTENT-BY-NOX").unwrap();
    let (base, bodies, server) = serve_tool_for_repl("read_file", "{\"path\":\"a.txt\"}", "done");
    let out = repl_against(home.path(), config, &base, "read a.txt\n/quit\n");
    server.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let sent: Vec<String> = bodies.iter().collect();
    assert!(
        sent[1].contains("declined to run") && !sent[1].contains("FILE-CONTENT-BY-NOX"),
        "the mode did not survive the process: {}",
        sent[1]
    );
}

/// A job that starts with every approval pre-answered is a mode nobody can see and nobody can
/// undo, so `cron add` refuses the line instead of storing it.
#[cfg(unix)]
#[test]
fn cron_add_refuses_yolo() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
    let out = run(
        home.path(),
        &[
            "cron",
            "add",
            "--name",
            "yolo",
            "--schedule",
            "hourly",
            "--prompt",
            "/yolo on",
        ],
    );
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("/yolo"), "{err}");
    assert!(err.contains("cron job"), "{err}");
    assert!(err.contains("--yes"), "{err}");
    assert!(
        !home.path().join(".eclipse/cron/jobs.toml").exists(),
        "a refused job is not written"
    );
}

/// `/tasks` with no registry is one line and a clean exit, in both front ends.
#[cfg(unix)]
#[test]
fn tasks_with_nothing_registered_says_so_and_exits_cleanly() {
    let home = tempfile::tempdir().unwrap();
    let (base, _server) = serve_turns(Some(Duration::from_millis(10)), "unused");
    let out = repl_against(
        home.path(),
        "[provider]\nmax_retries = 0\n",
        &base,
        "/tasks\n/tasks 1\n/quit\n",
    );
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("no background tasks"), "{text}");
    assert!(text.contains("no task matches"), "{text}");
    assert!(
        !home.path().join(".eclipse/state/tasks").exists(),
        "nothing was created"
    );
}

/// `#266`: `eclipse web passwd` is the only way a password is meant to reach `.env`, so the test
/// is about what reaches the file and what does not reach the terminal.
fn passwd(home: &std::path::Path, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .arg("web")
        .arg("passwd")
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// `#597`: the `(None, None)` arm prompted for a user *before* checking whether anything could
/// answer, so `printf '%s\n' "$PASS" | eclipse web passwd --stdin` ate the password as the username —
/// and then quoted it back at the reader in the rejection, into stderr and a CI log.
#[test]
fn web_passwd_piped_without_a_user_refuses_and_never_prints_the_password() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
    let out = passwd(home.path(), &["--stdin"], "hunter2 #nope\n");
    assert!(!out.status.success(), "{out:?}");
    let said = format!("{}{}", stdout(&out), String::from_utf8_lossy(&out.stderr));
    assert!(
        !said.contains("hunter2"),
        "the password reached the output: {said}"
    );
    assert!(
        said.contains("--user"),
        "and the refusal says what to do instead: {said}"
    );
    assert!(
        !dotenv_of(home.path()).contains("ECLIPSE_WEB_USER"),
        "nothing was written"
    );
}

/// ...and a stored user still means `--user` is not needed: the password alone is enough, which is
/// the case the arm above exists for.
#[test]
fn web_passwd_piped_with_a_stored_user_keeps_it() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".env"), "ECLIPSE_WEB_USER=max\n").unwrap();
    let out = passwd(home.path(), &["--stdin"], "open sesame please\n");
    assert!(out.status.success(), "{out:?}");
    let text = dotenv_of(home.path());
    assert!(text.contains("ECLIPSE_WEB_USER=max"), "{text}");
    assert!(text.contains("ECLIPSE_WEB_PASSWORD_HASH"), "{text}");
}

fn dotenv_of(home: &std::path::Path) -> String {
    std::fs::read_to_string(home.join(".eclipse/.env")).unwrap_or_default()
}

fn hash_in(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|l| l.strip_prefix("ECLIPSE_WEB_PASSWORD_HASH="))
}

#[test]
fn web_passwd_writes_a_hash_and_keeps_the_rest_of_env() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    let dotenv = dir.join(".env");
    std::fs::write(
        &dotenv,
        "# this install's secrets\n\
         ECLIPSE_WEB_AUTH_TOKEN=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n\
         OTHER_SECRET=keep-me\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dotenv, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let out = passwd(home.path(), &["max", "--stdin"], "open sesame please\n");
    assert!(out.status.success(), "{out:?}");
    let printed = stdout(&out);
    // Neither the password nor the hash is printed: a scrollback and a CI log are both readable.
    assert!(!printed.contains("open sesame"), "{printed}");
    assert!(!printed.contains("pbkdf2"), "{printed}");
    assert!(printed.contains("ECLIPSE_WEB_PASSWORD_HASH"), "{printed}");

    let text = dotenv_of(home.path());
    assert!(
        text.contains("OTHER_SECRET=keep-me"),
        "other keys survive: {text}"
    );
    assert!(
        text.contains("ECLIPSE_WEB_AUTH_TOKEN=0123456789"),
        "the token stays: {text}"
    );
    assert!(
        text.contains("# this install's secrets"),
        "comments stay: {text}"
    );
    assert!(text.contains("ECLIPSE_WEB_USER=max\n"), "{text}");
    let hash = hash_in(&text).expect("a hash was written").to_string();
    assert!(hash.starts_with("pbkdf2-sha256$600000$"), "{hash}");
    assert!(eclipse_core::auth::verify_password(
        "open sesame please",
        &hash
    ));
    assert!(!eclipse_core::auth::verify_password("open sesame", &hash));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dotenv).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a file with a hash in it is owner-only");
    }

    // What was written is what the dashboard will accept — through the same `resolve` the server
    // uses, so this is not a test of a second parser.
    let creds = eclipse_core::auth::Credentials::resolve(|name| {
        let key = format!("{name}=");
        text.lines()
            .find_map(|l| l.strip_prefix(&key).map(str::to_string))
    })
    .expect("the file it wrote loads back");
    assert!(creds.check("max", "open sesame please", "the-token-is-not-this"));
    assert!(!creds.check("max", "something else", "the-token-is-not-this"));

    // A reset without a username keeps the one in the file: retyping a name to change a password
    // is a chance to typo it.
    let again = passwd(home.path(), &["--stdin"], "a better passphrase\n");
    assert!(again.status.success(), "{again:?}");
    let text = dotenv_of(home.path());
    assert!(text.contains("ECLIPSE_WEB_USER=max\n"), "{text}");
    let hash = hash_in(&text).unwrap().to_string();
    assert!(eclipse_core::auth::verify_password(
        "a better passphrase",
        &hash
    ));
    assert!(
        !eclipse_core::auth::verify_password("open sesame please", &hash),
        "the old one is gone"
    );
    // The old hash line is replaced, not appended beside a stale one.
    assert_eq!(
        text.matches("ECLIPSE_WEB_PASSWORD_HASH=").count(),
        1,
        "{text}"
    );
}

#[test]
fn web_passwd_refuses_a_password_or_name_that_would_not_work() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".eclipse")).unwrap();
    std::fs::write(home.path().join(".eclipse/.env"), "OTHER=1\n").unwrap();

    let short = passwd(home.path(), &["max", "--stdin"], "short\n");
    assert!(!short.status.success(), "{short:?}");
    assert!(
        String::from_utf8_lossy(&short.stderr).contains("at least 8 characters"),
        "{}",
        String::from_utf8_lossy(&short.stderr)
    );

    let spaces = passwd(
        home.path(),
        &["bad name", "--stdin"],
        "a long enough password\n",
    );
    assert!(!spaces.status.success(), "{spaces:?}");
    assert!(
        String::from_utf8_lossy(&spaces.stderr).contains("not usable"),
        "{}",
        String::from_utf8_lossy(&spaces.stderr)
    );

    // Nothing was written by either refusal.
    let text = dotenv_of(home.path());
    assert_eq!(
        text.trim(),
        "OTHER=1",
        "a refused run leaves .env alone: {text}"
    );
}

// ---- the manual (#docs) ---------------------------------------------------------------

/// The page the install carries: written beside the config, self-contained, and describing keys
/// from the same catalogue the program reads. A manual that only exists in a repository is a
/// manual the person who installed a tarball does not have.
#[test]
fn config_docs_writes_a_self_contained_page_beside_the_config() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let page = home.path().join(".eclipse/docs/configuration.html");

    let out = run(home.path(), &["config", "docs"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("configuration.html"), "{out:?}");
    let html = std::fs::read_to_string(&page).unwrap();
    // Every key in the catalogue is on the page, by name.
    for key in [
        "timeout_secs",
        "shell_isolate",
        "reasoning_effort",
        "memory_budget_chars",
        "ECLIPSE_WEB_PASSWORD_HASH",
    ] {
        assert!(html.contains(key), "the manual names `{key}`");
    }
    // Self-contained: a page that fetches a font or a script is a page that breaks offline, and
    // this is the documentation for a tool that runs offline. What has to be absent is a
    // *reference* — `src=`, `href=`, an `@import` — not the four letters `http`: a key's
    // description may name an example address (`[browser] url` does, because "the DevTools port"
    // is not a thing anybody can type), and the page prints that as text, which fetches nothing.
    assert!(!html.contains("<script"), "no scripts: {html:.2000}");
    for reference in [
        "src=\"http",
        "src='http",
        "href=\"http",
        "href='http",
        "@import",
        "url(http",
    ] {
        assert!(
            !html.contains(reference),
            "the page pulls in a remote asset: {reference}"
        );
    }
    assert!(html.starts_with("<!doctype html>"), "{html:.200}");
    // The text twin, for the reader that is not a person. Same rows, no markup: an agent that has
    // to answer "what does this key accept" should not be stripping tags to find out.
    let twin = home.path().join(".eclipse/docs/configuration.txt");
    let text = std::fs::read_to_string(&twin).expect("the text manual sits beside the page");
    assert!(text.contains("memory_budget_chars"), "{text:.2000}");
    assert!(text.contains("ECLIPSE_WEB_PASSWORD_HASH"), "{text:.2000}");
    assert!(
        !text.contains("<!doctype") && !text.contains("<p>"),
        "the twin is text, not html: {text:.600}"
    );
    assert!(
        text.len() < html.len(),
        "and it is the smaller file: {} vs {}",
        text.len(),
        html.len()
    );
    // And `config init` already wrote it: the manual is part of a first install, not an extra step.
    std::fs::remove_file(&page).unwrap();
    std::fs::remove_file(&twin).unwrap();
    assert!(run(home.path(), &["config", "init", "--force"])
        .status
        .success());
    assert!(page.exists(), "a first install carries its manual");
    assert!(twin.exists(), "both forms of it");
}

/// The same rows for a model: `--format json` is what an agent reads when it needs to know what a
/// key accepts, and it must parse — one document, both sources.
#[test]
fn config_docs_json_is_a_document_a_model_can_read() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let out = run(home.path(), &["config", "docs", "--format", "json"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    let rows: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    let rows = rows.as_array().expect("an array of rows");
    assert!(rows.len() > 100, "every key and variable: {}", rows.len());
    let one = rows
        .iter()
        .find(|r| r["name"] == "provider.max_retries")
        .expect("a known key");
    assert_eq!(one["kind"], "number");
    assert!(!one["about"].as_str().unwrap().is_empty(), "{one}");
    let env = rows
        .iter()
        .find(|r| r["name"] == "ECLIPSE_WEB_AUTH_TOKEN")
        .expect("the token is documented");
    assert_eq!(env["source"], "env");
    assert_eq!(env["accepts"], "in `.env`");
}

#[test]
fn config_explain_answers_for_a_key_and_for_a_variable() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let text = stdout(&run(
        home.path(),
        &["config", "explain", "provider.temperature"],
    ));
    assert!(text.contains("Sampling temperature"), "{text}");
    assert!(text.contains("now:"), "{text}");
    assert!(
        text.contains("eclipse config set provider.temperature"),
        "{text}"
    );
    let text = stdout(&run(
        home.path(),
        &["config", "explain", "ECLIPSE_WEB_USER"],
    ));
    assert!(text.contains("sign-in name"), "{text}");
    // An unknown name gets the two commands that list the real ones, not a guess.
    let out = run(home.path(), &["config", "explain", "provider.nonsense"]);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("config docs"),
        "{out:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// `config migrate` — the file comes forward, the values stay.
// ---------------------------------------------------------------------------------------------

/// A config as an older build left it: no stamp, and one line missing entirely.
fn an_older_config(home: &std::path::Path) -> std::path::PathBuf {
    let out = run(home, &["config", "init"]);
    assert!(out.status.success(), "{out:?}");
    let path = home.join(".eclipse/config.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let stamp = format!(
        "config_version = {}\n",
        eclipse_core::config::CONFIG_VERSION
    );
    let older = text.replace(&stamp, "").replace("max_retries = 3\n", "");
    std::fs::write(&path, &older).unwrap();
    path
}

#[test]
fn config_migrate_says_what_it_would_do_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let path = an_older_config(home.path());
    let before = std::fs::read_to_string(&path).unwrap();

    let out = run(home.path(), &["config", "migrate", "--dry-run"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains(&format!(
            "config_version 0 -> {}",
            eclipse_core::config::CONFIG_VERSION
        )),
        "{text}"
    );
    assert!(text.contains("added    provider.max_retries"), "{text}");
    assert!(text.contains("dry run: nothing was written"), "{text}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "a dry run does not touch the file"
    );
    assert!(
        !home.path().join(".eclipse/config.toml.bak").exists(),
        "and it does not leave a backup either"
    );
}

#[test]
fn config_migrate_adds_the_missing_key_stamps_the_file_and_keeps_a_backup() {
    let home = tempfile::tempdir().unwrap();
    let path = an_older_config(home.path());
    let before = std::fs::read_to_string(&path).unwrap();

    let out = run(home.path(), &["config", "migrate"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("migrated:"), "{}", stdout(&out));

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("max_retries = 3"),
        "the key is back: {after}"
    );
    assert!(
        after.contains(&format!(
            "config_version = {}",
            eclipse_core::config::CONFIG_VERSION
        )),
        "and it is stamped"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join(".eclipse/config.toml.bak")).unwrap(),
        before,
        "the file as it was survives in the backup"
    );

    // And the result is a config the build can read, with nothing stale in it.
    let check = run(home.path(), &["config", "check", "--strict"]);
    assert!(check.status.success(), "{check:?}");
    let again = run(home.path(), &["config", "migrate"]);
    assert!(
        stdout(&again).contains("already current"),
        "{}",
        stdout(&again)
    );
}

#[test]
fn config_migrate_never_touches_a_value_someone_chose() {
    let home = tempfile::tempdir().unwrap();
    let path = an_older_config(home.path());
    let set = run(
        home.path(),
        &["config", "set", "provider.timeout_secs", "300"],
    );
    assert!(set.status.success(), "{set:?}");
    let set = run(
        home.path(),
        &["config", "set", "provider.model", "my-model"],
    );
    assert!(set.status.success(), "{set:?}");

    let out = run(home.path(), &["config", "migrate"]);
    assert!(out.status.success(), "{out:?}");

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("timeout_secs = 300"), "{after}");
    assert!(after.contains("model = \"my-model\""), "{after}");
    let shown = run(home.path(), &["config", "show"]);
    let shown = stdout(&shown);
    assert!(shown.contains("my-model"), "{shown}");
    assert!(shown.contains("300"), "{shown}");
}

#[test]
fn config_migrate_refuses_a_file_that_does_not_load() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "this is not = toml [[[").unwrap();

    let out = run(home.path(), &["config", "migrate"]);
    assert!(!out.status.success(), "a broken file is not migrated");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("does not load"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join("config.toml")).unwrap(),
        "this is not = toml [[[",
        "and it is left exactly as it was"
    );
}

#[test]
fn config_migrate_says_nothing_to_migrate_when_there_is_no_config() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["config", "migrate"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no config to migrate"), "{err}");
}

#[test]
fn doctor_names_the_migration_when_the_file_is_a_shape_behind() {
    let home = tempfile::tempdir().unwrap();
    an_older_config(home.path());
    let out = run(home.path(), &["doctor"]);
    let text = stdout(&out);
    assert!(text.contains("written for shape v0"), "{text}");
    assert!(text.contains("eclipse config migrate --dry-run"), "{text}");
}

/// `#352`: a server that will not start is *failed*, with the reason — not zero tools, which is
/// what a reader had to interpret before (and could not tell from "never configured").
#[cfg(unix)]
#[test]
fn mcp_list_says_where_a_server_is_declared_and_whether_it_started() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [[mcp]]\nname = \"ghost\"\ncommand = \"/nonexistent/eclipse-mcp-binary\"\n\
         prefix = \"ghost_\"\n",
    );
    let out = run(home.path(), &["mcp", "list"]);
    assert!(out.status.success(), "{out:?}");
    let listed = stdout(&out);
    // The source says which file declared it, and the row says it did not start.
    assert!(listed.contains("ghost"), "{listed}");
    assert!(listed.contains("config:mcp:ghost"), "{listed}");
    assert!(listed.contains("failed"), "{listed}");
    assert!(listed.contains("1 declared in config.toml"), "{listed}");

    // `test` is the verb that proves it: non-zero, and the reason.
    let out = run(home.path(), &["mcp", "test", "ghost"]);
    assert!(!out.status.success(), "a failed server must not exit 0");
    let said = format!("{}{}", stdout(&out), stderr(&out));
    assert!(said.contains("failed:"), "{said}");
    assert!(said.contains("nonexistent"), "{said}");

    // And a name nobody configured is an error, not an empty table.
    let out = run(home.path(), &["mcp", "test", "nope"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("no MCP server is called"), "{out:?}");
}

/// `#516`: the variable a `token_env` names is looked up in the environment first and in `.env`
/// second, so a token kept where eclipse keeps secrets is found by this path too. Before the fix
/// `mcp test` refused the variable by name without ever trying the connection.
#[cfg(unix)]
#[test]
fn a_token_env_variable_kept_in_dotenv_resolves_for_mcp_test() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:9/api/mcp\"\n\
         token_env = \"ECLIPSE_TEST_HA_TOKEN\"\n",
    );
    // The value lives only in `.env`; nothing exports it, and `run` clears the environment.
    std::fs::write(
        home.path().join(".eclipse/.env"),
        "ECLIPSE_TEST_HA_TOKEN=kept-in-dotenv\n",
    )
    .unwrap();

    let out = run(home.path(), &["mcp", "test", "ha"]);
    let said = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        !said.contains("names a variable that is set neither"),
        "the token in `.env` was not seen: {said}"
    );
    // Port 9 is the discard port: the token resolved and the connection is what failed next.
    assert!(
        !out.status.success(),
        "a dead endpoint is not a pass: {said}"
    );
    assert!(said.contains("ha"), "{said}");
    assert!(
        !said.contains("kept-in-dotenv"),
        "a value is never printed: {said}"
    );
}

/// A plugin whose whole content is a server used to be summarised as contributing nothing.
#[cfg(unix)]
#[test]
fn plugins_list_counts_a_server_only_plugin_as_a_server() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [plugins]\nenabled = [\"notes-pack\"]\n",
    );
    let dir = home.path().join(".eclipse/plugins/notes-pack");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        "name = \"notes-pack\"\nversion = \"0.1.0\"\ndescription = \"a server\"\n\n\
         [[mcp]]\nname = \"notes\"\ncommand = \"/nonexistent/eclipse-mcp-binary\"\n",
    )
    .unwrap();
    let listed = stdout(&run(home.path(), &["plugins", "list"]));
    assert!(
        listed.contains("1 MCP server(s)"),
        "a server-only plugin must not read as empty: {listed}"
    );
    // The same row, for a script.
    let json: serde_json::Value =
        serde_json::from_str(&stdout(&run(home.path(), &["plugins", "list", "--json"]))).unwrap();
    assert_eq!(json[0]["mcp_servers"][0], "notes", "{json}");
}

/// `#352`: the verbs edit `config.toml` in place — a comment a person wrote survives every one of
/// them, and the file is a config the loader reads right after each.
#[cfg(unix)]
#[test]
fn mcp_add_disable_and_remove_edit_the_config_without_eating_comments() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".eclipse/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        "# hand-written, must survive\n[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\n\
         model = \"m\"\n\n# the notes server\n[[mcp]]\nname = \"notes\"\ncommand = \"true\"\n",
    )
    .unwrap();

    let added = run(
        home.path(),
        &[
            "mcp",
            "add",
            "fs",
            "--command",
            "npx",
            "--arg",
            "-y",
            "--arg",
            "server-fs",
            "--prefix",
            "fs_",
            "--policy",
            "allow",
        ],
    );
    assert!(added.status.success(), "{added:?}");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("# hand-written, must survive"), "{text}");
    assert!(text.contains("# the notes server"), "{text}");
    assert!(text.contains("args = [\"-y\", \"server-fs\"]"), "{text}");
    assert!(text.contains("prefix = \"fs_\""), "{text}");

    // It is a server, and `mcp list` shows the tool count rather than a promise.
    let out = run(home.path(), &["mcp", "list"]);
    let listed = stdout(&out);
    let why = || {
        format!(
            "rc={:?} stdout={listed:?} stderr={:?}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    assert!(
        listed.contains("fs") && listed.contains("config:mcp:fs"),
        "{}",
        why()
    );
    assert!(listed.contains("2 server(s)"), "{}", why());

    // Off, and the entry stays: `mcp list` says `off` rather than pretending it is gone.
    assert!(run(home.path(), &["mcp", "disable", "fs"]).status.success());
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("disabled = true"), "{text}");
    assert!(
        text.contains("command = \"npx\""),
        "disable must not touch the rest:\n{text}"
    );
    let listed = stdout(&run(home.path(), &["mcp", "list"]));
    assert!(listed.contains("off"), "{listed}");

    // Back on.
    assert!(run(home.path(), &["mcp", "enable", "fs"]).status.success());
    assert!(std::fs::read_to_string(&config)
        .unwrap()
        .contains("disabled = false"));

    // Gone — and only it.
    assert!(run(home.path(), &["mcp", "remove", "fs"]).status.success());
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(!text.contains("server-fs"), "{text}");
    assert!(
        text.contains("name = \"notes\""),
        "the other entry stayed:\n{text}"
    );
    assert!(
        text.ends_with("command = \"true\"\n"),
        "no trailing blank left:\n{text:?}"
    );
    assert!(!text.contains("\n\n\n"), "{text:?}");
}

#[cfg(unix)]
#[test]
fn mcp_add_refuses_a_duplicate_and_an_entry_that_makes_no_sense() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
         [[mcp]]\nname = \"notes\"\ncommand = \"true\"\n",
    );
    let dup = run(home.path(), &["mcp", "add", "notes", "--command", "false"]);
    assert!(!dup.status.success());
    assert!(stderr(&dup).contains("already declared"), "{dup:?}");

    // `--url` with `--command` is refused by `Spec::validate`, with the reason, and nothing is
    // written: a half-configured entry that looks configured is the failure this avoids.
    let before = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    let mixed = run(
        home.path(),
        &[
            "mcp",
            "add",
            "bad",
            "--url",
            "http://h/mcp",
            "--command",
            "x",
        ],
    );
    assert!(!mixed.status.success(), "{mixed:?}");
    assert!(stderr(&mixed).contains("not usable"), "{mixed:?}");
    let after = std::fs::read_to_string(home.path().join(".eclipse/config.toml")).unwrap();
    assert_eq!(before, after, "a refused entry must not touch the file");
}

/// `#352`: a server that exits the instant it starts used to kill the process with `SIGPIPE` — the
/// CLI sets `SIG_DFL` so `eclipse … | head` exits quietly, and the handshake write then *is* the
/// signal. `mcp list` starts every server, so one dead entry killed the command meant to report it.
/// Repeated, because the race is real: the write lands before the child exits, or it does not.
#[cfg(unix)]
#[test]
fn a_server_that_exits_instantly_is_a_failed_row_not_a_dead_process() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    // A program written here, not `/usr/bin/true`: a non-FHS host or a minimal CI image need not
    // have that path, and what this test is about is a server that exits at once, not where
    // `true` is installed (`#2088`).
    let dies = home.path().join("dies");
    std::fs::write(&dies, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&dies, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n\
             [[mcp]]\nname = \"dies\"\ncommand = \"{}\"\n",
            dies.display()
        ),
    );
    for attempt in 0..10 {
        let out = run(home.path(), &["mcp", "list"]);
        assert!(
            out.status.success(),
            "attempt {attempt}: killed, not reported: {out:?}"
        );
        let listed = stdout(&out);
        assert!(
            listed.contains("dies") && listed.contains("failed"),
            "{listed}"
        );
    }
}

/// `#171`: the run ledger has a surface, and it is honest about an empty one. The engine is
/// covered in `eclipse-core`; here is the verb a person types.
#[cfg(unix)]
/// `#589`: a `--json` run that repaired something must report the state *after* its own repairs.
/// The re-check was gated on `!json`, so a machine consumer was told about the findings that had
/// just been fixed — and exited 1 for a machine that was fine.
#[test]
fn a_json_run_reports_the_state_after_its_own_repairs() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    write_config(
        home.path(),
        "[provider]\nbase_url = \"\"\n[plugins]\nenabled = [\"gone\"]\n",
    );

    let out = run(home.path(), &["doctor", "--offline", "--fix", "--json"]);
    let said = stdout(&out);
    let parsed: serde_json::Value = serde_json::from_str(&said).expect("valid json");
    assert_eq!(
        parsed["problems"], 0,
        "the report is the state after the repair: {said}"
    );
    assert!(
        !said.contains("gon"),
        "a finding that was just fixed is still reported: {said}"
    );
    assert!(out.status.success(), "{out:?}");
}

/// `#592`: `--dry-run` promises to dispatch nothing, and it used to prune stored sessions before
/// the turn even started — a dry run that deletes is worse than no dry run.
#[test]
fn a_flare_dry_run_prunes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let dir = sessions_dir(home.path());
    let now = now_ms();
    for i in 0..3 {
        seed_aged_session(&dir, &format!("s{i:02}"), now - 10_000 + i);
    }
    write_config(
        home.path(),
        "[provider]\nbase_url = \"\"\nmodel = \"m\"\n\
         [sessions]\nauto_prune = true\nretention_keep_count = 1\n",
    );
    // The stub from `run_with_config`, but with this command's own words: that helper wraps
    // everything in `run`, so `flares` would have arrived as prompt text and the test would have
    // proved nothing about a dry run.
    let (base, server) = serve_one_reply("1. one\n2. two");
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["flares", "run", "--dry-run", "split this task"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .output()
        .unwrap();
    server.join().unwrap();

    // `#2362`: without these the test passed for a binary that died at startup — nothing was
    // pruned because nothing ran. The status says it was a run and not a usage error, and the
    // stub's own words on stdout say the dry run actually reached the model.
    assert!(out.status.success(), "the dry run failed: {out:?}");
    let plan = stdout(&out);
    assert!(
        plan.contains("1. one") && plan.contains("2. two"),
        "the dry run never asked the model for the split: {plan:?}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !err.contains("auto-prune"),
        "a dry run pruned stored sessions: {err}"
    );
    let listed = stdout(&run(home.path(), &["sessions", "list"]));
    for id in ["s00", "s01", "s02"] {
        assert!(listed.contains(id), "a dry run pruned {id}: {listed}");
    }
}

#[test]
fn flares_list_and_cancel_say_what_they_found() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    );
    let out = run(home.path(), &["flares", "list"]);
    assert!(out.status.success(), "{out:?}");
    let listed = stdout(&out);
    assert!(
        listed.contains("no flare runs yet"),
        "an empty ledger says so instead of printing nothing: {listed}"
    );
    assert!(
        listed.contains("eclipse flares run"),
        "and names the verb that starts one: {listed}"
    );

    // A cancel for a run that does not exist is a refusal, not a silent success: the caller
    // asked for something to stop, and it did not stop.
    let out = run(home.path(), &["flares", "cancel", "no-such-run"]);
    assert!(
        !out.status.success(),
        "a missing run was reported as cancelled"
    );
    assert!(stderr(&out).contains("no flare run"), "{}", stderr(&out));

    // `show` on one is the same refusal.
    let out = run(home.path(), &["flares", "show", "no-such-run"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("no flare run"), "{}", stderr(&out));

    // `-n` is read, and a bad `--merge` is refused before any model is asked.
    let out = run(
        home.path(),
        &["flares", "run", "split me", "-n", "2", "--merge", "nope"],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("concat"), "{}", stderr(&out));
}

#[test]
fn flares_run_write_flag_requests_isolated_worktree_writes() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "[provider]\nbase_url = \"\"\nmodel = \"m\"\n");
    // `#1982`: the stub's canned reply said nothing about `--write`, so a flag that stopped
    // reaching the request still passed. The prompt is what `--write` changes — it asks for
    // write-capable jobs in isolated worktree branches — so the request body is the assertion.
    let (base, server) = serve_capturing("1. edit a\n2. edit b");
    let out = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args([
            "flares",
            "run",
            "--write",
            "--dry-run",
            "-n",
            "2",
            "edit a and b",
        ])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .output()
        .unwrap();
    let asked = server.join().unwrap();
    assert!(
        out.status.success(),
        "flares run --write --dry-run failed: {}",
        stderr(&out)
    );
    assert!(stdout(&out).contains("1. edit a"), "{}", stdout(&out));
    assert!(
        asked.contains("write-capable") && asked.contains("isolated git worktree"),
        "`--write` must reach the split prompt: {asked}"
    );
    assert!(asked.contains("edit a and b"), "{asked}");
}

#[test]
fn config_show_and_check_cover_audio_routes_and_refuse_unapproved_cloud_routes() {
    let home = tempfile::tempdir().unwrap();

    // 1. Valid local STT route shows in `config show` and passes `config check --strict`.
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"qwen\"\n\n\
         [[provider.route]]\nname = \"aux-audio\"\nbase_url = \"http://127.0.0.1:18001/v1\"\n\
         model = \"whisper-large-v3\"\n\n[audio]\ntranscribe = \"aux-audio\"\n",
    );
    let shown = run(home.path(), &["config", "show"]);
    assert!(shown.status.success(), "{shown:?}");
    let out = stdout(&shown);
    assert!(out.contains("[audio]"), "{out}");
    assert!(out.contains("transcribe = \"aux-audio\""), "{out}");
    assert!(out.contains("allow_cloud = false"), "{out}");
    assert!(out.contains("max_seconds = 600"), "{out}");

    let check = run(home.path(), &["config", "check", "--strict"]);
    assert!(check.status.success(), "{check:?}");

    // 2. Pointing `[audio] transcribe` at a chat endpoint warns in `config check` and fails --strict.
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"qwen\"\n\n\
         [audio]\ntranscribe = \"default\"\n",
    );
    let check = run(home.path(), &["config", "check", "--strict"]);
    assert!(
        !check.status.success(),
        "chat endpoint audio route must fail --strict"
    );
    let out = stdout(&check);
    assert!(out.contains("audio.transcribe"), "{out}");
    assert!(out.contains("/audio/transcriptions"), "{out}");

    // 3. Cloud route without allow_cloud = true is refused at config load naming the key.
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"qwen\"\n\n\
         [[provider.route]]\nname = \"cloud-stt\"\nbase_url = \"https://api.openai.com/v1\"\n\
         model = \"whisper-1\"\n\n[audio]\ntranscribe = \"cloud-stt\"\n",
    );
    let check = run(home.path(), &["config", "check"]);
    assert!(
        !check.status.success(),
        "cloud route must fail at config load"
    );
    let err = stderr(&check);
    assert!(err.contains("allow_cloud = true"), "{err}");
}

/// `#1044`: with `--config` the file that is written *is* the base, so the proof has to load the
/// text about to be written. Proving the old text as the base with the edit laid over it kept every
/// key the edit removed, so an `unset` that fixes a broken file was refused as if it broke it.
#[test]
fn config_unset_with_config_and_profile_proves_the_file_it_writes() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let path = home.path().join("scratch.toml");
    // A file the loader refuses, whose refusal is the key the edit removes.
    std::fs::write(&path, "[provider]\nmodel = \"m\"\nfallback = [\"nope\"]\n").unwrap();
    let refuse = run(
        home.path(),
        &["--config", path.to_str().unwrap(), "config", "show"],
    );
    assert!(
        !refuse.status.success(),
        "the file has to be one the loader rejects for the test to mean anything: {refuse:?}"
    );

    let out = run(
        home.path(),
        &[
            "--config",
            path.to_str().unwrap(),
            "--profile",
            "work",
            "config",
            "unset",
            "provider.fallback",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("# fallback = [\"nope\"]"),
        "the unset commented the key out, so the file no longer carries it: {after}"
    );
    assert!(
        run(
            home.path(),
            &["--config", path.to_str().unwrap(), "config", "show"]
        )
        .status
        .success(),
        "and the file it wrote loads"
    );
}

/// `#1045`: the overlay arm returned `Ok(cfg)` without `pin_route`, so `--profile work --route typo
/// config set` wrote a file whose own pin does not resolve while the same command without
/// `--profile` was refused.
#[test]
fn a_route_pin_that_does_not_resolve_is_refused_under_a_profile_too() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());
    let overlay = home.path().join(".eclipse/profiles/work/config.toml");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, "[provider]\nmodel = \"old\"\n").unwrap();
    let before = std::fs::read_to_string(&overlay).unwrap();

    for args in [
        vec!["--route", "typo", "config", "set", "provider.model", "x"],
        vec![
            "--profile",
            "work",
            "--route",
            "typo",
            "config",
            "set",
            "provider.model",
            "x",
        ],
        vec![
            "--profile",
            "work",
            "--route",
            "typo",
            "config",
            "unset",
            "provider.model",
        ],
    ] {
        let out = run(home.path(), &args);
        assert!(
            !out.status.success(),
            "{args:?} saved a pin the file cannot satisfy: {out:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&overlay).unwrap(),
            before,
            "{args:?} wrote the overlay anyway"
        );
    }
}

/// A server that accepts the connection and then never answers `initialize` (`#1251`).
const DEAF_MCP: &str = r#"#!/usr/bin/env python3
import json, sys, time

for line in sys.stdin:
    if not line.strip():
        continue
    if json.loads(line).get("method") == "initialize":
        time.sleep(600)
"#;

/// The two ends of a fresh pty (`#1251`). The terminal attributes and the window size are left to
/// whatever this process inherits, which is all a test needs.
#[cfg(unix)]
fn pty() -> (std::os::unix::io::RawFd, std::os::unix::io::RawFd) {
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: `openpty` writes the two descriptors and reads nothing this process owns.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(
        rc,
        0,
        "could not open a pty: {}",
        std::io::Error::last_os_error()
    );
    (master, slave)
}

/// `#2901`: what is typed at the startup banner is a keystroke, not an echo.
///
/// The banner is printed before the MCP servers start, so for a moment the process is an ordinary
/// program on an echoing tty. Typing in that window used to echo the text onto the banner and hold
/// the line in canonical mode; the interface then read the whole line, `\n` and all, as a raw-mode
/// keystroke — a `Ctrl+J` instead of the `Enter` it was, so the prompt stayed typed and unsent.
/// This drives the real binary through a pty with a server that never answers, types at the banner
/// and presses Enter, and asks the provider's log whether the turn was submitted.
#[cfg(unix)]
#[test]
fn typing_at_the_startup_banner_submits_rather_than_echoing() {
    use std::os::unix::io::FromRawFd;

    let home = tempfile::tempdir().unwrap();
    let script = home.path().join(".eclipse/plugins/slow/server.py");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, SLOW_MCP).unwrap();
    write_plugin(
        home.path(),
        "slow",
        &format!(
            "name = \"slow\"\n\n[[mcp]]\nname = \"slow\"\ncommand = \"python3\"\nargs = [\"{}\"]\ntimeout_secs = 30\n",
            script.display()
        ),
    );
    // A provider that records what it was asked. Bound to port 0 so the test never collides with
    // anything else on the box; the port is written to `port.txt` for the child to be told.
    let port_file = home.path().join("port.txt");
    let seen = home.path().join("asked.log");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let port = listener.local_addr().unwrap().port();
    std::fs::write(&port_file, port.to_string()).unwrap();
    let seen_for_thread = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = seen_for_thread.clone();
            std::thread::spawn(move || answer_with_sse(stream, &seen));
        }
    });

    write_config(
        home.path(),
        &format!(
            "[plugins]\nenabled = [\"slow\"]\n\n[provider]\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodel = \"fake-model\"\n"
        ),
    );

    let (master, slave) = pty();
    // `#3217`: duplicate the master fd before moving `master` into the reader thread that closes
    // it on EOF/error, so writing keystrokes from the test thread never races with `close(master)`.
    // SAFETY: `dup` of a descriptor this test just opened.
    let writer = unsafe { libc::dup(master) };
    assert!(writer >= 0, "could not duplicate the pty master");
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("TERM", "xterm-256color")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .spawn()
        .unwrap();
    // SAFETY: each `Stdio` above owns a duplicate; this descriptor is ours alone.
    unsafe { libc::close(slave) };

    let screen = Arc::new(std::sync::Mutex::new(String::new()));
    {
        let screen = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut answered = 0usize;
            loop {
                // SAFETY: one read into a buffer of the length given, on the master side owned by
                // the thread.
                let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n <= 0 {
                    break;
                }
                let chunk = String::from_utf8_lossy(&buf[..n as usize]).to_string();
                let mut full = screen.lock().unwrap();
                full.push_str(&chunk);
                // ratatui asks where the cursor is at init (`ESC[6n`) and refuses to start
                // without an answer. A pty is not a terminal, so this test has to be one.
                let queries = full.matches("\u{1b}[6n").count();
                let asking = queries > answered;
                if asking {
                    answered = queries;
                }
                drop(full);
                if asking {
                    let reply = "\u{1b}[1;1R".as_bytes();
                    // SAFETY: one write of a fixed buffer to a descriptor this thread owns.
                    unsafe { libc::write(master, reply.as_ptr() as *const _, reply.len()) };
                }
            }
            // SAFETY: the reader owns the master side for its whole life.
            unsafe { libc::close(master) };
        });
    }

    // Wait for the banner — the window this is about — then type and press Enter into it.
    let began = std::time::Instant::now();
    let mut text = String::new();
    while began.elapsed() < Duration::from_secs(10) {
        text = screen.lock().unwrap().clone();
        if text.contains("starting mcp servers") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        text.contains("starting mcp servers"),
        "the banner never arrived: {text:?}"
    );
    // SAFETY: writing to our own duplicated master fd of a pty this test owns.
    unsafe {
        let typed = b"early boot prompt\r";
        libc::write(writer, typed.as_ptr() as *const _, typed.len());
    }

    // The turn is submitted: the provider is asked. The MCP server never settles, so this is the
    // only evidence available — and it is the one the bug was about.
    let mut sent = String::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        sent = std::fs::read_to_string(&seen).unwrap_or_default();
        if sent.contains("early boot prompt") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    // SAFETY: `writer` is a duplicate owned solely by this thread.
    unsafe { libc::close(writer) };

    assert!(
        sent.contains("early boot prompt"),
        "what was typed at the banner was never submitted: {sent:?}\nscreen: {:?}",
        screen
            .lock()
            .unwrap()
            .chars()
            .rev()
            .take(400)
            .collect::<String>()
    );
}

/// Answers one request with a complete, if empty, SSE reply and records the body (`#2901`).
#[cfg(unix)]
fn answer_with_sse(mut stream: std::net::TcpStream, seen: &std::path::Path) {
    use std::io::{Read as _, Write as _};
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    // Read the headers, then the body the content-length names.
    let header_end = loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let want: usize = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap_or(0))
        })
        .unwrap_or(0);
    while buf.len() < header_end + want {
        let n = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(seen)
    {
        let _ = writeln!(file, "{body}");
    }
    let reply = "{\"id\":\"f\",\"object\":\"chat.completion.chunk\",\"model\":\"fake-model\",\
                 \"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}";
    let sse = format!("data: {reply}\n\ndata: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\
         content-length: {}\r\n\r\n{sse}",
        sse.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// An MCP server that answers, but only after a second — long enough for the banner to be the
/// only thing on screen while keys are typed at it (`#2901`).
const SLOW_MCP: &str = r#"#!/usr/bin/env python3
import json, sys, time

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    mid, method = msg.get("id"), msg.get("method")
    if method == "initialize":
        time.sleep(1.5)
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05",
              "capabilities": {"tools": {}}, "serverInfo": {"name": "slow", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": []}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no"}})
"#;

/// `#1251`: opening the terminal must not be a blank wait while the MCP servers start.
///
/// The one server here never answers, so the registry cannot settle for thirty seconds. The screen
/// is read through a pty — the only way the binary takes its interactive path — and it has to show,
/// well inside that window, both that servers are starting and which one is in flight. A first frame
/// that waited for the registry would show nothing at all until the window expired.
#[cfg(unix)]
#[test]
fn the_first_frame_does_not_wait_for_mcp() {
    use std::os::unix::io::FromRawFd;

    let home = tempfile::tempdir().unwrap();
    let script = home.path().join(".eclipse/plugins/deaf/server.py");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, DEAF_MCP).unwrap();
    write_plugin(
        home.path(),
        "deaf",
        &format!(
            "name = \"deaf\"\n\n[[mcp]]\nname = \"slow\"\ncommand = \"python3\"\nargs = [\"{}\"]\ntimeout_secs = 30\n",
            script.display()
        ),
    );
    write_config(home.path(), "[plugins]\nenabled = [\"deaf\"]\n");

    let (master, slave) = pty();
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("TERM", "xterm-256color")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        // A route that answers nothing: the registry is built before the first request, so this
        // test never reaches a model.
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .spawn()
        .unwrap();
    // SAFETY: each `Stdio` above owns a duplicate; this descriptor is ours alone.
    unsafe { libc::close(slave) };

    let screen = Arc::new(std::sync::Mutex::new(String::new()));
    {
        let screen = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                // SAFETY: one read into a buffer of the length given, on the master side this
                // thread owns.
                let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n <= 0 {
                    break;
                }
                if let Ok(mut text) = screen.lock() {
                    text.push_str(&String::from_utf8_lossy(&buf[..n as usize]));
                }
            }
            // SAFETY: the reader owns the master side for its whole life.
            unsafe { libc::close(master) };
        });
    }

    let began = std::time::Instant::now();
    let mut text = String::new();
    while began.elapsed() < Duration::from_secs(5) {
        text = screen.lock().unwrap().clone();
        if text.contains("starting mcp servers") && text.contains("starting mcp `slow`") {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = began.elapsed();
    let alive = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        text.contains("starting mcp servers"),
        "the pane said nothing while the registry was building: {text:?}"
    );
    assert!(
        text.contains("starting mcp `slow`"),
        "the screen did not name the server in flight: {text:?}"
    );
    assert!(
        took < Duration::from_secs(5),
        "the first content took {took:?}, against a server whose own window is thirty seconds"
    );
    assert!(alive, "the process exited instead of waiting: {text:?}");
    assert!(
        !text.contains("mcp `slow`:"),
        "the server never answered, so it cannot have settled: {text:?}"
    );
}

/// A server that writes its pid down as soon as it is spawned, then answers the handshake.
///
/// `#1268`: the opening pane used to build its own registry, and a fresh `Plugins` owns a fresh
/// server cache, so every `[[mcp]]` entry was started a second time and kept running beside the
/// first for the whole session. Counting spawns is the one thing that can tell one registry from
/// two — the second one is silent, because its `Plugins` carries no progress sink.
const COUNTING_MCP: &str = r#"#!/usr/bin/env python3
import json, os, sys

with open(sys.argv[1], "a") as f:
    f.write("%d\n" % os.getpid())

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    mid, method = msg.get("id"), msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05",
              "capabilities": {"tools": {}},
              "serverInfo": {"name": "counting", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "count_me", "description": "Fixture tool",
             "inputSchema": {"type": "object", "properties": {}}}]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no"}})
"#;

/// `#1268`: one registry per process means one process per stdio server. The stub appends its pid
/// to a marker file when it is spawned; the interface is driven through a pty until its welcome
/// pane is on screen, and the marker must hold exactly one line.
#[cfg(unix)]
#[test]
fn the_opening_pane_starts_no_second_registry() {
    use std::os::unix::io::FromRawFd;

    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("spawned");
    let script = home.path().join(".eclipse/plugins/counting/server.py");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, COUNTING_MCP).unwrap();
    write_plugin(
        home.path(),
        "counting",
        &format!(
            "name = \"counting\"\n\n[[mcp]]\nname = \"counting\"\ncommand = \"python3\"\n\
             args = [\"{}\", \"{}\"]\ntimeout_secs = 15\n",
            script.display(),
            marker.display()
        ),
    );
    write_config(home.path(), "[plugins]\nenabled = [\"counting\"]\n");

    let (master, slave) = pty();
    // A fresh pty has no window, and ratatui draws nothing into a 0x0 area: give it the size a
    // terminal would have.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    size.ws_row = 45;
    size.ws_col = 120;
    // SAFETY: `TIOCSWINSZ` reads one `winsize` from this process for the descriptor we own.
    let rc = unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &size) };
    assert_eq!(
        rc,
        0,
        "could not size the pty: {}",
        std::io::Error::last_os_error()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("TERM", "xterm-256color")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .spawn()
        .unwrap();
    // SAFETY: each `Stdio` above owns a duplicate; this descriptor is ours alone.
    unsafe { libc::close(slave) };

    let screen = Arc::new(std::sync::Mutex::new(String::new()));
    {
        let screen = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut answered = 0usize;
            loop {
                // SAFETY: one read into a buffer of the length given, on the master side this
                // thread owns.
                let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n <= 0 {
                    break;
                }
                let chunk = String::from_utf8_lossy(&buf[..n as usize]).to_string();
                let mut full = screen.lock().unwrap();
                full.push_str(&chunk);
                // ratatui asks where the cursor is at init (`ESC[6n`) and refuses to start
                // without an answer. A pty is not a terminal, so this test has to be one.
                let queries = full.matches("\u{1b}[6n").count();
                let asking = queries > answered;
                if asking {
                    answered = queries;
                }
                drop(full);
                if asking {
                    let reply = "\u{1b}[1;1R";
                    let reply = reply.as_bytes();
                    // SAFETY: one write of a fixed buffer to a descriptor this thread owns.
                    unsafe { libc::write(master, reply.as_ptr() as *const _, reply.len()) };
                }
            }
            // SAFETY: the reader owns the master side for its whole life.
            unsafe { libc::close(master) }
        });
    }

    // Wait for the welcome pane, then for the spawn count to stop moving: a second registry is
    // built on the same path, milliseconds after the first, and the pane is drawn after both.
    let began = std::time::Instant::now();
    let mut last = 0usize;
    let mut stable = std::time::Instant::now();
    let mut text = String::new();
    while began.elapsed() < Duration::from_secs(30) {
        text = screen.lock().unwrap().clone();
        let count = std::fs::read_to_string(&marker)
            .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0);
        if count != last {
            last = count;
            stable = std::time::Instant::now();
        } else if (text.contains("/ commands") || text.contains("new session"))
            && count > 0
            && stable.elapsed() > Duration::from_millis(700)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        text.contains("/ commands") || text.contains("new session"),
        "the pane never drew, so nothing was proved: {text:?}"
    );
    assert_eq!(
        last,
        1,
        "the stub was spawned {last} times; one registry is one process (pane seen: {})",
        text.contains("counting")
    );
}

/// `#1868`, `#1869`: the graphs are files, and the copies compiled in are the fallback — which is
/// easy to say and invisible from the outside. The verb resolves each lane the way the loader
/// will, `--export` writes the shipped ones out, and neither can quietly overwrite an edit.
#[test]
fn generation_templates_resolves_each_lane_and_exports_what_ships() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["config", "init"]).status.success());

    // A fresh home has no template directory at all: every graph is the compiled-in copy.
    let text = stdout(&run(home.path(), &["generation", "templates"]));
    assert!(
        text.contains("absent: every lane is using the graph compiled into this binary"),
        "{text}"
    );
    for name in [
        "qwen-image-2.1",
        "qwen-image-2.1-edit",
        "minimax-h3-ref2v",
        "yue2",
    ] {
        assert!(text.contains(name), "{name} missing:\n{text}");
        assert!(
            text.lines()
                .any(|l| l.contains(name) && l.contains("built in")),
            "{name} is not marked built in:\n{text}"
        );
    }
    assert!(text.contains("built in"), "{text}");

    // `--export` writes them, byte for byte what the tree ships.
    let out = run(home.path(), &["generation", "templates", "--export"]);
    assert!(out.status.success(), "{out:?}");
    let dir = home.path().join(".eclipse/generation-templates");
    assert_eq!(
        std::fs::read_to_string(dir.join("video/minimax-h3-ref2v.json")).unwrap(),
        include_str!("../../eclipse-core/templates/generation/video/minimax-h3-ref2v.json")
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("image/qwen-image-2.1-edit.json")).unwrap(),
        include_str!("../../eclipse-core/templates/generation/image/qwen-image-2.1-edit.json")
    );

    // Resolved again, every graph is now a file — and the fallback is not consulted.
    let text = stdout(&run(home.path(), &["generation", "templates"]));
    assert!(text.contains("exists"), "{text}");
    for name in [
        "qwen-image-2.1",
        "qwen-image-2.1-edit",
        "minimax-h3-ref2v",
        "yue2",
    ] {
        assert!(
            text.lines().any(|l| l.contains(name) && l.contains("file")),
            "{name} is not a file after export:\n{text}"
        );
    }

    // A second export keeps the files: one of them may be the graph being edited.
    let second = stdout(&run(home.path(), &["generation", "templates", "--export"]));
    assert!(second.contains("kept"), "{second}");
    // Unless it is asked to replace them.
    let forced = stdout(&run(
        home.path(),
        &["generation", "templates", "--export", "--force"],
    ));
    assert!(forced.contains("wrote"), "{forced}");

    // An edit survives a resolve, and `--dir` moves both the report and the writing.
    let elsewhere = home.path().join("graphs");
    assert!(run(
        home.path(),
        &[
            "generation",
            "templates",
            "--export",
            "--dir",
            elsewhere.to_str().unwrap()
        ]
    )
    .status
    .success());
    std::fs::write(elsewhere.join("image/qwen-image-2.1.json"), "{}").unwrap();
    let text = stdout(&run(
        home.path(),
        &[
            "generation",
            "templates",
            "--dir",
            elsewhere.to_str().unwrap(),
        ],
    ));
    assert!(text.contains(&elsewhere.display().to_string()), "{text}");
    assert!(
        text.lines()
            .any(|l| l.contains("qwen-image-2.1 ") && l.contains("file")),
        "{text}"
    );
}

/// `#2210`: `--json` is a contract, so "nothing to update" is `[]` and not a sentence a caller
/// cannot parse. The branch is reachable only with `--all`: a named skill is a one-element list.
#[test]
fn skills_update_all_json_with_nothing_installed_is_an_empty_array() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    );
    let out = run(home.path(), &["skills", "update", "--all", "--json"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out).trim(),
        "[]",
        "a --json caller gets an array, not prose"
    );
}

/// `#2211`: the same contract for plugins — an empty ledger answers `[]`.
#[test]
fn plugins_update_all_json_with_nothing_installed_is_an_empty_array() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    );
    let out = run(home.path(), &["plugins", "update", "--all", "--json"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out).trim(),
        "[]",
        "a --json caller gets an array, not prose"
    );
}

/// `#2566`, `#2567`, `#2568`: one `/model` pick in the full-screen interface, driven through a pty
/// against the real binary and a fresh home with no session yet.
///
/// A pick before the first turn must pin *that* session (`#2567`: the row was only created by the
/// first message, so `save_session_pin` refused the minted id with "no such session" and the pick
/// was lost), the frame must repaint the moment Enter lands and with no further keystroke (`#2568`:
/// nothing marked the screen dirty, so the picker stayed up until the next key), and the
/// `route pick:` record the pin writes at info must not be painted into the frame (`#2566`: the
/// subscriber wrote to the terminal the frame is drawn on).
#[cfg(unix)]
#[test]
fn a_model_pick_before_the_first_turn_pins_the_session_and_repaints() {
    use std::os::unix::io::FromRawFd;

    // An endpoint that answers `GET /v1/models` every time it is asked, with two models. The
    // configured one is `beta-model`, so the picker opens on it and Up lands on `alpha-model`.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let body = serde_json::json!({
        "object": "list",
        "data": [{"id": "alpha-model"}, {"id": "beta-model"}],
    })
    .to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut req = Vec::new();
            let mut chunk = [0u8; 2048];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&chunk[..n]),
                }
            }
            let out = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(out.as_bytes());
        }
    });

    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"beta-model\"\n\
             [context]\nwindow_tokens = 327680\n"
        ),
    );

    let (master, slave) = pty();
    // A pty has no window of its own, and ratatui draws nothing into a 0x0 area.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    size.ws_row = 45;
    size.ws_col = 120;
    // SAFETY: `TIOCSWINSZ` reads one `winsize` from this process for a descriptor we own.
    let rc = unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &size) };
    assert_eq!(
        rc,
        0,
        "could not size the pty: {}",
        std::io::Error::last_os_error()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("TERM", "xterm-256color")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "beta-model")
        .stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .spawn()
        .unwrap();
    // SAFETY: each `Stdio` above owns a duplicate; this descriptor is ours alone.
    unsafe { libc::close(slave) };
    // `#3217`: duplicate the master fd before moving `master` into the reader thread so
    // `type_keys` never races with the reader's `close(master)`.
    // SAFETY: `dup` of a descriptor this test owns.
    let writer = unsafe { libc::dup(master) };
    assert!(writer >= 0, "could not duplicate the pty master");

    let screen = Arc::new(std::sync::Mutex::new(String::new()));
    {
        let screen = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut answered = 0usize;
            loop {
                // SAFETY: one read into a buffer of the length given, on the master side this
                // thread owns.
                let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n <= 0 {
                    break;
                }
                let chunk = String::from_utf8_lossy(&buf[..n as usize]).to_string();
                let mut full = screen.lock().unwrap();
                full.push_str(&chunk);
                // ratatui asks where the cursor is at init (`ESC[6n`) and refuses to start
                // without an answer. A pty is not a terminal, so this test has to be one.
                let queries = full.matches("\u{1b}[6n").count();
                let asking = queries > answered;
                if asking {
                    answered = queries;
                }
                drop(full);
                if asking {
                    let reply = "\u{1b}[1;1R";
                    let reply = reply.as_bytes();
                    // SAFETY: one write of a fixed buffer to a descriptor this thread owns.
                    unsafe { libc::write(master, reply.as_ptr() as *const _, reply.len()) };
                }
            }
            // SAFETY: the reader owns the master side for its whole life.
            unsafe { libc::close(master) }
        });
    }

    let type_keys = |text: &str| {
        // SAFETY: one write of the bytes given to our own duplicate of the pty master fd.
        let n = unsafe { libc::write(writer, text.as_ptr() as *const _, text.len()) };
        assert_eq!(n, text.len() as isize, "the pty took the keystrokes");
    };
    let wait_for = |want: &str, secs: u64| -> bool {
        let began = std::time::Instant::now();
        while began.elapsed() < Duration::from_secs(secs) {
            if screen.lock().unwrap().contains(want) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };

    // The welcome pane first: nothing is meaningful before the interface drew it.
    let mut drew = false;
    let began = std::time::Instant::now();
    while began.elapsed() < Duration::from_secs(30) {
        let text = screen.lock().unwrap().clone();
        if text.contains("/ commands") || text.contains("new session") {
            drew = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        drew,
        "the welcome pane never drew: {:?}",
        screen.lock().unwrap()
    );

    type_keys("/model\r");
    assert!(
        wait_for("alpha-model", 15),
        "the model picker never listed what the endpoint serves: {:?}",
        screen.lock().unwrap()
    );
    // Up to `alpha-model`, Enter to pick it — and then nothing: the note has to reach the screen
    // on its own (`#2568`).
    type_keys("\u{1b}[A\r");
    let repainted = wait_for("this session only", 6);
    let _ = child.kill();
    let _ = child.wait();
    // SAFETY: `writer` is a duplicate owned solely by this thread.
    unsafe { libc::close(writer) };
    let text = screen.lock().unwrap().clone();

    assert!(
        repainted,
        "the pick never repainted: no note on screen before the next keystroke: {text:?}"
    );
    assert!(
        text.contains("model: alpha-model"),
        "the note names the picked model: {text:?}"
    );
    assert!(
        !text.contains("no such session"),
        "the pick before the first turn was refused by the store: {text:?}"
    );
    assert!(
        !text.contains("route pick:"),
        "the pin's info record was painted into the frame: {text:?}"
    );
    // `#2570`: everything this run printed above the live region was inserted by a scroll region
    // (`DECSTBM` — `ESC[<top>;<bottom>r` — then SU/SD), not by the fallback `insert_before`, which
    // ends every insert with `clear()` and so sends `ESC[J` over the whole live region. Nothing in
    // this test types `/clear`, so a `ESC[J` here is that clear→repaint cycle.
    assert!(
        !text.contains("\u{1b}[J"),
        "a block insert cleared the live region instead of scrolling it: {text:?}"
    );
    assert!(
        text.contains("r\u{1b}["),
        "no scroll region was ever set, so insert_before took the fallback: {text:?}"
    );
}

/// `#3063`: a `SIGTERM` to the full-screen interface gave the terminal back cleanly — the `#410`
/// handler — and then exited **0**, which reads as "finished" to the shell, the supervisor or the
/// `systemctl stop` that asked it to stop. `note_termination` stored a `bool` and the number went
/// with it; the run now leaves by re-raising the signal it was sent, so the status is the death of
/// that signal and not a success.
#[cfg(unix)]
#[test]
fn a_sigterm_to_the_interface_ends_it_as_a_sigterm_not_a_success() {
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::ExitStatusExt as _;

    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
         [context]\nwindow_tokens = 327680\n",
    );

    let (master, slave) = pty();
    // A pty has no window of its own, and ratatui draws nothing into a 0x0 area.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    size.ws_row = 45;
    size.ws_col = 120;
    // SAFETY: `TIOCSWINSZ` reads one `winsize` from this process for a descriptor we own.
    let rc = unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &size) };
    assert_eq!(
        rc,
        0,
        "could not size the pty: {}",
        std::io::Error::last_os_error()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("TERM", "xterm-256color")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ECLIPSE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ECLIPSE_MODEL", "m")
        .stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .spawn()
        .unwrap();
    // SAFETY: each `Stdio` above owns a duplicate; this descriptor is ours alone.
    unsafe { libc::close(slave) };

    let screen = Arc::new(std::sync::Mutex::new(String::new()));
    {
        let screen = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut answered = 0usize;
            loop {
                // SAFETY: one read into a buffer of the length given, on the master side this
                // thread owns.
                let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n <= 0 {
                    break;
                }
                let chunk = String::from_utf8_lossy(&buf[..n as usize]).to_string();
                let mut full = screen.lock().unwrap();
                full.push_str(&chunk);
                // ratatui asks where the cursor is at init (`ESC[6n`) and refuses to start
                // without an answer. A pty is not a terminal, so this test has to be one.
                let queries = full.matches("\u{1b}[6n").count();
                let asking = queries > answered;
                if asking {
                    answered = queries;
                }
                drop(full);
                if asking {
                    let reply = "\u{1b}[1;1R";
                    let reply = reply.as_bytes();
                    // SAFETY: one write of a fixed buffer to a descriptor this thread owns.
                    unsafe { libc::write(master, reply.as_ptr() as *const _, reply.len()) };
                }
            }
            // SAFETY: the reader owns the master side for its whole life.
            unsafe { libc::close(master) }
        });
    }

    // The welcome pane first: nothing is meaningful before the interface drew it, and the signal
    // has to land while the loop is up rather than during startup.
    let drew = {
        let began = std::time::Instant::now();
        let mut drew = false;
        while began.elapsed() < Duration::from_secs(30) {
            let text = screen.lock().unwrap().clone();
            if text.contains("/ commands") || text.contains("new session") {
                drew = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        drew
    };
    assert!(
        drew,
        "the welcome pane never drew: {:?}",
        screen.lock().unwrap()
    );

    // SAFETY: the pid is this test's own child and is still alive.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            None => {
                let _ = child.kill();
                break child.wait().unwrap();
            }
        }
    };

    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "a SIGTERM to the interface must end it as that signal; its code was {:?} — 0 is the \
         status a shell reads as a clean finish",
        status.code()
    );
}

/// `#3063`: `Ctrl-Z` at a prompt that was hiding what was typed left the tty's echo **off** in the
/// shell the job handed the terminal back to. `term.rs` armed handlers for `SIGINT`, `SIGTERM` and
/// `SIGHUP` only, so a stop restored nothing: the reader typed at their own shell invisibly until
/// the job was resumed or killed. The guard now restores on `SIGTSTP` and mutes again on `SIGCONT`.
///
/// Driven through a real prompt: `eclipse web passwd --user max` on a pty, which is the `EchoOff`
/// guard over a read that blocks until somebody types.
#[cfg(unix)]
#[test]
fn a_stopped_secret_prompt_gives_the_tty_its_echo_back_and_takes_it_again_on_resume() {
    use std::os::unix::io::FromRawFd;

    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".eclipse");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(".env"),
        "ECLIPSE_WEB_USER=max\nECLIPSE_WEB_AUTH_TOKEN=[redacted:token]\n",
    )
    .unwrap();

    let (master, slave) = pty();
    // The attribute reads below have to happen while the reader thread owns the master, so this is
    // a duplicate of the same pty: the two ends share one `termios`, and `tcgetattr` on either
    // answers what the shell would inherit.
    // SAFETY: `dup` of a descriptor this test just opened.
    let probe = unsafe { libc::dup(master) };
    assert!(probe >= 0, "could not duplicate the pty master");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eclipse"));
    cmd.args(["web", "passwd", "max"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("TERM", "xterm-256color")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave)) });
    // The child gets a process group of its own. Without this it inherits the test harness's, and
    // on a runner whose harness is a session leader that group is **orphaned** — and the kernel
    // discards a stop signal sent to an orphaned group (POSIX: there is nothing left to `SIGCONT`
    // it), so `SIGTSTP` never arrives and this test fails with "the prompt did not stop" while
    // passing in an ordinary shell. Measured both ways: with `setpgid(0, 0)` the child's parent is
    // still in its session, so the group has a parent and the stop is delivered.
    //
    // The pty is deliberately *not* this child's controlling terminal, so the `tcsetattr` the
    // guard does from a background group raises no `SIGTTOU`: that signal is only for the
    // controlling terminal of the caller's session.
    // SAFETY: `setpgid` is async-signal-safe and runs in the forked child before `exec`.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    // SAFETY: each `Stdio` above owns a duplicate; this descriptor is ours alone.
    unsafe { libc::close(slave) };

    let screen = Arc::new(std::sync::Mutex::new(String::new()));
    {
        let screen = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                // SAFETY: one read into a buffer of the length given, on the master side this
                // thread owns.
                let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n <= 0 {
                    break;
                }
                if let Ok(mut text) = screen.lock() {
                    text.push_str(&String::from_utf8_lossy(&buf[..n as usize]));
                }
            }
            // SAFETY: the reader owns the master side for its whole life.
            unsafe { libc::close(master) }
        });
    }

    // The echo bit the prompt is holding on the tty, read from the master end — the same tty, and
    // the same attributes the shell would inherit while the job is stopped.
    let echo_is_on = |fd: libc::c_int| -> bool {
        // SAFETY: `tcgetattr` writes one `termios` for a descriptor this test owns.
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            assert_eq!(
                libc::tcgetattr(fd, &mut term),
                0,
                "could not read the pty's attributes: {}",
                std::io::Error::last_os_error()
            );
            term.c_lflag & libc::ECHO != 0
        }
    };
    // Wait for the prompt: the guard is armed before `read_line` blocks, and the prompt is printed
    // in front of it.
    let began = std::time::Instant::now();
    let mut shown = false;
    while began.elapsed() < Duration::from_secs(20) {
        if screen.lock().unwrap().contains("Password:") {
            shown = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        shown,
        "the password prompt never appeared: {:?}",
        screen.lock().unwrap()
    );
    assert!(
        !echo_is_on(probe),
        "the prompt should be hiding what is typed, and the tty is echoing"
    );

    // SAFETY: the pid is this test's own child and is still alive.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTSTP) }, 0);
    let stopped = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut stopped = false;
        while std::time::Instant::now() < deadline {
            let mut status: libc::c_int = 0;
            // SAFETY: `waitpid` with `WUNTRACED` reports the stop without reaping the child.
            let rc = unsafe {
                libc::waitpid(
                    child.id() as i32,
                    &mut status,
                    libc::WNOHANG | libc::WUNTRACED,
                )
            };
            if rc == child.id() as i32 && libc::WIFSTOPPED(status) {
                stopped = true;
                break;
            }
            if rc == child.id() as i32 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        stopped
    };
    assert!(stopped, "the prompt did not stop on SIGTSTP");
    assert!(
        echo_is_on(probe),
        "the shell inherits this tty when the job stops, and it cannot echo:  `Ctrl-Z` at the \
         password prompt left the terminal mute"
    );

    // SAFETY: the child is stopped, not gone.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGCONT) }, 0);
    let remuted = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut remuted = false;
        while std::time::Instant::now() < deadline {
            if !echo_is_on(probe) {
                remuted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        remuted
    };
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        remuted,
        "resuming the prompt left the tty echoing the password being typed"
    );
}

/// `#3063`: `approve::menu` read the terminal width **once**, before its loop, and dropped
/// `Event::Resize` on the floor. Shrinking the window while an approval prompt was up left the
/// rows cut for the width they no longer had: they wrapped, `count_lines` then moved up fewer rows
/// than the block it drew, and stale menu lines sat above the prompt — on the one screen that
/// decides whether a dangerous call runs. The menu now cuts its rows again on every resize.
///
/// The observable is the re-cut itself: at 120 cells the session row reads `Allow shell for this
/// session` whole, and only a re-cut for a 20-cell window can produce `Allow shell for…`.
#[cfg(unix)]
#[test]
fn a_resize_re_cuts_the_approval_menu_it_cut_when_the_prompt_opened() {
    use std::os::unix::io::FromRawFd;

    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (base, _bodies, server) =
        serve_tool_then_reply("shell", r#"{"command":"rm -rf build"}"#, "ok");
    write_config(
        home.path(),
        &format!(
            "[provider]\nbase_url = \"{base}\"\nmodel = \"m\"\n\
             [tools]\nworkspace_root = \"{}\"\nshell = \"ask\"\n",
            workspace.display()
        ),
    );

    let (master, slave) = pty();
    // The reader thread below takes ownership of `master`; this duplicate is what the resize below
    // ioctls. Both refer to the same pty, so the window size is one fact.
    // SAFETY: `dup` of a descriptor this test just opened.
    let resize_fd = unsafe { libc::dup(master) };
    assert!(resize_fd >= 0, "could not duplicate the pty master");
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    size.ws_row = 40;
    size.ws_col = 120;
    // SAFETY: `TIOCSWINSZ` reads one `winsize` from this process for a descriptor we own.
    let rc = unsafe { libc::ioctl(resize_fd, libc::TIOCSWINSZ, &size) };
    assert_eq!(
        rc,
        0,
        "could not size the pty: {}",
        std::io::Error::last_os_error()
    );

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eclipse"));
    cmd.args(["run", "go"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("TERM", "xterm-256color")
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("ECLIPSE_BASE_URL", &base)
        .env("ECLIPSE_MODEL", "m")
        .stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stdout(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
        .stderr(unsafe { Stdio::from_raw_fd(libc::dup(slave)) });
    // The pty has to be the child's *controlling terminal*, or the kernel sends no `SIGWINCH` when
    // the master's window size changes and crossterm never hears about the resize. `stdin` is
    // already the slave here: Rust applies the stdio redirections before the `pre_exec` hooks.
    // SAFETY: `setsid` and `tcsetattr`-family ioctls are async-signal-safe, and `TIOCSCTTY` is a
    // plain ioctl on the descriptor the child just inherited.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    // SAFETY: each `Stdio` above owns a duplicate; this descriptor is ours alone.
    unsafe { libc::close(slave) };

    let screen = Arc::new(std::sync::Mutex::new(String::new()));
    {
        let screen = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                // SAFETY: one read into a buffer of the length given, on the master side this
                // thread owns.
                let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n <= 0 {
                    break;
                }
                if let Ok(mut text) = screen.lock() {
                    text.push_str(&String::from_utf8_lossy(&buf[..n as usize]));
                }
            }
            // SAFETY: the reader owns the master side for its whole life.
            unsafe { libc::close(master) }
        });
    }

    let wait_for = |want: &str, secs: u64| -> bool {
        let began = std::time::Instant::now();
        while began.elapsed() < Duration::from_secs(secs) {
            if screen.lock().unwrap().contains(want) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };

    // The menu is up, cut for the 120-cell window: the session row is whole.
    assert!(
        wait_for("Allow shell for this session", 20),
        "the approval menu never drew at the wide size: {:?}",
        screen.lock().unwrap()
    );

    // Shrink the window. The kernel sends `SIGWINCH` to the child's process group because the pty
    // is its controlling terminal, crossterm reads the new size, and the menu has to cut again.
    let mut narrow: libc::winsize = unsafe { std::mem::zeroed() };
    narrow.ws_row = 40;
    narrow.ws_col = 20;
    // SAFETY: `TIOCSWINSZ` reads one `winsize` from this process for a descriptor we own.
    let rc = unsafe { libc::ioctl(resize_fd, libc::TIOCSWINSZ, &narrow) };
    assert_eq!(
        rc,
        0,
        "could not shrink the pty: {}",
        std::io::Error::last_os_error()
    );

    let recut = wait_for("Allow shell for\u{2026}", 10);
    let _ = child.kill();
    let _ = child.wait();
    // The run is killed at the prompt, so the provider's second turn never arrives: the server
    // thread is left to time out on its own and must not be joined (its `accept_within` panics).
    drop(server);
    assert!(
        recut,
        "the menu kept the rows it cut at 120 cells after the window shrank to 20: {:?}",
        screen.lock().unwrap()
    );
}

/// `#2994`: a session records the project it ran in, so `-c` in one project reopens that project's
/// newest session and never another's — the coin flip the issue names. A session written before
/// the column existed has no workspace, and **that matches every workspace**, so an upgrade does
/// not empty `-c`.
#[test]
fn continue_reopens_this_projects_newest_session_and_never_anothers() {
    use eclipse_core::message::Message;
    use eclipse_core::session::SessionStore;
    let home = tempfile::tempdir().unwrap();
    let project_a = home.path().join("project-a");
    let project_b = home.path().join("project-b");
    std::fs::create_dir_all(&project_a).unwrap();
    std::fs::create_dir_all(&project_b).unwrap();
    write_config(
        home.path(),
        "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    );
    let dir = home.path().join(".eclipse/state/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    // One session written in each project, through the store a run writes with: the canonical
    // workspace root — no `[tools] workspace_root` here, so it is the process cwd.
    let in_project = |cwd: &std::path::Path| {
        SessionStore::new(dir.clone()).in_workspace(Some(cwd.to_path_buf()))
    };
    let a = in_project(&project_a);
    let a_id = a.new_id();
    a.append(&a_id, &Message::user("from project a")).unwrap();
    // B's row is the newer one — it is written second, so it is newer or ties and wins the
    // `rowid DESC` tiebreak — and a workspace-blind `-c` from A would reopen it.
    let b = in_project(&project_b);
    let b_id = b.new_id();
    b.append(&b_id, &Message::user("from project b")).unwrap();

    // A listing filtered to one project names only that project's session.
    let only_a = stdout(&run(
        home.path(),
        &[
            "sessions",
            "list",
            "--workspace",
            project_a.to_str().unwrap(),
        ],
    ));
    let only_b = stdout(&run(
        home.path(),
        &[
            "sessions",
            "list",
            "--workspace",
            project_b.to_str().unwrap(),
        ],
    ));
    assert_eq!(
        only_a.lines().count(),
        1,
        "A's listing names A's session alone: {only_a}"
    );
    assert_eq!(
        only_b.lines().count(),
        1,
        "B's listing names B's session alone: {only_b}"
    );
    assert!(only_a.contains(&a_id), "{only_a}");
    assert!(only_b.contains(&b_id), "{only_b}");
    // The listing draws the workspace as a column, so a row says which project it belongs to.
    assert!(
        only_a.contains("project-a"),
        "the listing draws the workspace each row is in: {only_a}"
    );
    assert!(
        !only_a.contains("project-b"),
        "and never the other project's: {only_a}"
    );
    // `--workspace any` is the explicit opt-out: both projects.
    let both = stdout(&run(
        home.path(),
        &["sessions", "list", "--workspace", "any"],
    ));
    assert!(
        both.contains(&a_id) && both.contains(&b_id),
        "`any` lists every project: {both}"
    );

    // `-c` from A reopens A's session, not B's — the newest match *in this workspace*, where B's
    // is the newer row overall. The provider is unreachable, so the run fails after the session
    // is chosen; what is asserted is which session it chose.
    let from_a = Command::new(env!("CARGO_BIN_EXE_eclipse"))
        .args(["--continue", "run", "next"])
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .current_dir(&project_a)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&from_a.stderr).into_owned();
    assert!(
        !err.contains("no sessions to continue"),
        "-c from A must find A's own session, though B's is the newer row: {err}"
    );
    let a_after = a.load(&a_id).unwrap();
    assert!(
        a_after.len() >= 2,
        "the continued turn was appended to A's session: {a_after:?}"
    );
    assert_eq!(
        b.load(&b_id).unwrap().len(),
        1,
        "B's session was left alone"
    );

    // A session with no recorded workspace — the shape of every row written before the column
    // existed — is found in every workspace, so the upgrade empties nobody's `-c`. A bare store
    // that was never told a project writes exactly that row.
    let bare = SessionStore::new(dir.clone());
    let legacy = bare.new_id();
    bare.append(&legacy, &Message::user("from before")).unwrap();
    for (cwd, what) in [(&project_a, "project-a"), (&project_b, "project-b")] {
        let listed = stdout(&run(
            home.path(),
            &["sessions", "list", "--workspace", cwd.to_str().unwrap()],
        ));
        assert!(
            listed.contains(&legacy),
            "a NULL workspace matches {what} too: {listed}"
        );
    }
}
