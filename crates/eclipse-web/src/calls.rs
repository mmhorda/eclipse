//! One line per tool call: the sentence a reader needs, not the JSON the model wrote.
//!
//! The dashboard shows a tool call as a card and keeps its arguments behind a toggle. What that
//! card says is a rule, and the rule is **not** this file's any more (`#1179`): the wording lives in
//! `eclipse_core::present`, because the chat lane, the terminal and this page are read as one
//! product and three tables answering the same question is how they stopped agreeing. What stays
//! here is everything only the page asks — how a call ended, what it changed, and which file it
//! handed over — and none of it can reach a request: `GET /api/sessions/:id` returns the stored
//! messages exactly as the provider would see them and adds these facts beside them.
//!
//! The shape the reader sees is `present::call`'s: `💻 Running` with the command under it, `📄
//! Reading plan.md from line 40`. Nothing here may put an argument blob on the line.

use serde_json::{Map, Value};

/// How a call ended, which is what the row's glyph says — the same four marks the full-screen
/// interface uses (`⏺`, `✓`, `⊘`, `✗`).
///
/// The live run knows this from the tool's own `is_error`; a stored session only has the result
/// text, because the message that carries it has no such field and must not grow one (that shape
/// belongs to the model). So the inference lives here, once, next to the statement — a rule in the
/// page would be a rule no test in this repository can check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Still running: no result yet, or a session that ended mid-call.
    Running,
    Ok,
    /// Nothing broke; someone said no. The interface gives it its own mark because a refusal is
    /// not a failure.
    Refused,
    Failed,
    /// `#3082`: the call did not fail and did not run — the gate deferred it and the turn is
    /// parked on it. It read as `running` before this, so a pane attached to a stopped turn drew
    /// a spinner over a call that was waiting for a person, and the page offered Stop for a run
    /// that had already returned.
    Waiting,
    /// `#3087`: someone stopped the call. Nothing broke — this is not a failure and, for a call
    /// that had not started, not a success either. It ranks below `Failed` and above `Ok` so a
    /// collapsed row that swallowed one still shows it.
    Cancelled,
}

impl Outcome {
    /// The mark, exactly as the terminal draws it.
    pub fn glyph(self) -> &'static str {
        match self {
            Outcome::Running => "\u{23fa}",
            Outcome::Ok => "\u{2713}",
            Outcome::Refused => "\u{2298}",
            Outcome::Failed => "\u{2717}",
            Outcome::Waiting => "\u{23f8}",
            // `#3087`: `■` (U+25A0), warn. Hermes' own value for a cancelled child
            // (`ui-tui/src/lib/subagentGlyph.ts`: `cancelled: '■'`, `interrupted: '■'`, both warn);
            // `⊘` there is `rejected`, which is the slot our `refused` already holds, so `■` is the
            // one that transfers without a collision. `✗` stays failure.
            Outcome::Cancelled => "\u{25a0}",
        }
    }

    /// The word the page puts in a class name and the API puts in `state`.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Running => "running",
            Outcome::Ok => "ok",
            Outcome::Refused => "refused",
            Outcome::Failed => "failed",
            Outcome::Waiting => "waiting",
            Outcome::Cancelled => "cancelled",
        }
    }
}

/// The verdict on one result. `live` is the tool's own `is_error` when the caller has it; a stored
/// result has none, and the verdict is read off the text. `cancelled` is the store's own column
/// (`#3087`), `None` for a session recorded before the column existed.
pub fn outcome(result: &str, live: Option<bool>, cancelled: Option<bool>) -> Outcome {
    // `#3087`: the cancellation wins over both readings, because a cancelled call is neither a
    // success nor a failure — its result is a `cancelled at your request …` sentence and
    // `is_error` was written `false`. Live and replayed rows go through here (`app.rs`: the live
    // frame and `GET /api/sessions/:id`), so they cannot disagree.
    if cancelled == Some(true)
        || (cancelled.is_none() && eclipse_core::cancel::is_cancelled_sentence(result))
    {
        return Outcome::Cancelled;
    }
    match live {
        Some(true) if refused(result) => Outcome::Refused,
        Some(true) => Outcome::Failed,
        Some(false) => Outcome::Ok,
        // Replay: the two things a result says about itself. A shell call opens with its exit code
        // (`exit code: 0\nstdout:\n…`), and a refusal opens with "declined".
        None if refused(result) => Outcome::Refused,
        None => match exit_code(result) {
            Some(0) => Outcome::Ok,
            Some(_) => Outcome::Failed,
            None => Outcome::Ok,
        },
    }
}

/// A refusal is the tool declining, not the tool breaking (`#825`).
///
/// The sentence a denied call produces names who refused — ``the user declined to run `shell`: …``,
/// ``the judge declined to run `shell`: …``, ``an approval rule declined to run `shell`: …`` — and
/// `approvals::is_declined` is the one place that knows the openings. It used to be one hard-coded
/// `the user declined to run ` prefix here, so a judge's refusal drew as a call that succeeded.
///
/// `#392`: it used to be `contains("declined")`, so any result that happened to *use* the word — a
/// `grep` over this file, a diff, a log line — replayed as ⊘ on a call that succeeded. Live and
/// replayed rows have to agree on the mark, and a prefix only the denial path writes is a signal
/// both of them can have.
fn refused(result: &str) -> bool {
    eclipse_core::approvals::is_declined(result)
}

/// `exit code: 3` on the first line, if there is one.
fn exit_code(result: &str) -> Option<i32> {
    let first = result.lines().next()?.trim();
    let rest = first.strip_prefix("exit code:")?.trim();
    rest.parse().ok()
}

/// The one argument a call's row prints beside the tool's own name.
///
/// The card the approved design draws is `read_file crates/x` / `shell cargo check …` with the
/// state as a light and the count at the right — a row that names the tool and the thing it
/// touched. `present::call` answers the same fact as a sentence (`Reading crates/x`, `Running`
/// plus a block), and the page may not read an argument to get it back: the argument is chosen
/// here, once, beside the phrase every surface shares. `None` for a tool with nothing of its own
/// to say — the row then falls back to the phrase, so an unfamiliar tool still reads as a
/// sentence rather than as an empty name.
pub fn subject(name: &str, arguments: &str) -> Option<String> {
    let Value::Object(args) = serde_json::from_str::<Value>(arguments).ok()? else {
        return None;
    };
    let text = |key: &str| -> Option<String> {
        let s = args.get(key)?.as_str()?.trim();
        (!s.is_empty()).then(|| s.to_string())
    };
    let one_line = |s: String| -> String {
        s.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_string()
    };
    match name {
        // The command is the call; the whole of it stays in the block under the row.
        "shell" => text("command").map(one_line),
        "read_file" | "view_image" | "write_file" | "patch" => text("path"),
        "search_files" => text("pattern"),
        "fetch" => text("url"),
        "skill_view" | "skill_manage" | "script" => text("name"),
        "session_search" => text("query"),
        _ => None,
    }
}

/// The phrase a call reads as, and the argument that belongs in its own block (`#1179`).
///
/// `described` is a stranger's own sentence about the call — a plugin's, an MCP server's
/// `describe_call`. The page has no registry to ask from here (the run's tools live in the agent,
/// not in this crate), so it passes `None` and a tool nobody here has heard of reads as its name:
/// `present` never falls back to the arguments, which is the whole point of the change. The web
/// server does hand the lane's description over when it has one — see `app.rs`.
pub fn phrase(name: &str, arguments: &str) -> eclipse_core::present::Call {
    eclipse_core::present::call(name, arguments, None)
}

/// `#3099`: the parts of a call's phrase that a card draws separately.
///
/// `verb` is muted, `target` is coloured by `target_kind`, `tail` is muted again, and the row's
/// `phrase` is the three of them joined — which is what the terminal and the chat have always
/// printed. Emitting them separately is what lets the page style a row without keeping a table of
/// verb prefixes, which is the table the phone had and had drifted by sixteen entries.
///
/// Empty strings for a phrase with no argument: a `delegate` call has no target, and a page that
/// drew one would be inventing a span. The whole sentence is still in `phrase`, so a surface that
/// wants one string needs nothing else.
pub fn parts(call: &eclipse_core::present::Call) -> serde_json::Value {
    match &call.target {
        Some(target) => serde_json::json!({
            "verb": target.verb,
            "target": target.text,
            "tail": target.tail,
            "target_kind": target.kind.as_str(),
        }),
        None => serde_json::json!({
            "verb": "",
            "target": "",
            "tail": "",
            "target_kind": "plain",
        }),
    }
}

/// `#3102`: the same parts, for a call that is **settled** — the past-tense verb, and the target
/// and tail unchanged because a path does not have a tense.
pub fn settled_parts(call: &eclipse_core::present::Call) -> serde_json::Value {
    parts(&call.settled())
}

/// The spans of a tool body, for a surface that can colour them (`#2981`).
///
/// `lang` is the language the body is in — `Lang::Bash` for a `shell` command, the file's own
/// language for a preview — and the tokenizer is `eclipse_core::md`'s, the same table the model's
/// markdown goes through. Nothing here tokenizes: a second highlighter in JavaScript is how the
/// dashboard and the terminal come to colour one file two ways.
///
/// `None` for a body that is empty or too big to be worth sending: a `read_file` of a 10 MB log
/// would otherwise put a span list per line on the wire beside the text it already carries.
pub fn spans(lang: eclipse_core::md::Lang, text: &str) -> Option<Vec<Vec<eclipse_core::md::Span>>> {
    /// The most lines one body may carry, and the most bytes the tokenizer will look at. A body
    /// past this is drawn as text: a surface that colour-coded half a file and cut the rest would
    /// be lying about what it read.
    const MAX_LINES: usize = 400;
    const MAX_BYTES: usize = 64 * 1024;
    if text.is_empty() || text.len() > MAX_BYTES || text.lines().count() > MAX_LINES {
        return None;
    }
    Some(eclipse_core::md::highlight_lines(lang, text))
}

/// The change a result describes, when it describes one (`#656`).
///
/// The rows are parsed once in core and travel beside the output, so the page draws what Rust
/// decided instead of re-reading the text — live and replay then cannot disagree about a diff.
/// The file a call hands the reader (`#812`): the workspace-relative path a row may offer to open.
///
/// Two tools write one path and say it: `write_file` and `patch`. `read_file` is not a delivery —
/// reading a file does not produce one — and `script` names a script in the scripts directory, not
/// a file it wrote, so it is not one either. The page draws a control from this field or draws
/// nothing: it never parses arguments itself, which is the rule the phrase established and
/// `docs/TECHNICAL.md` records — a rule in the page is a rule no test here can check.
///
/// Whether the file is still *reachable* is answered at the click, not here: a row is replayed from
/// the store long after the run, and the file may have moved. This says only that the call made a
/// deliverable.
pub fn deliverable(name: &str, arguments: &str) -> Option<String> {
    if !matches!(name, "write_file" | "patch") {
        return None;
    }
    let Value::Object(args) = serde_json::from_str::<Value>(arguments).ok()? else {
        return None;
    };
    let path = text(&args, "path")?.trim();
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

/// The file a tool's own words say it wrote: ``wrote `out/voice-reply.mp3` (565580 bytes, 11.8s)``.
///
/// `deliverable` reads the *arguments* of the two tools whose argument is a path. A tool that was
/// given no path and still produced a file — `speak` is the one that matters — says which file in
/// its result, and that is the only place the page can learn it. The shape is deliberately narrow:
/// a backticked token right after `wrote`, which is what the tools that write say.
pub fn written(result: &str) -> Option<String> {
    let at = result.find("wrote `")?;
    let rest = &result[at + "wrote `".len()..];
    let end = rest.find('`')?;
    let path = rest[..end].trim();
    (!path.is_empty()).then(|| path.to_string())
}

/// `label` is the count the row carries, built in core rather than formatted in JavaScript.
///
/// `#2709`: the type and the rule moved to `eclipse_core::changes`, because the change is now
/// computed when the call happens (and stored beside the verdict) rather than on every read. This
/// re-export is what keeps `calls::Change` the name the page's JSON is written from.
pub use eclipse_core::changes::Change;

/// The change a call carries, or `None` when it carries none.
///
/// The rule lives in `eclipse_core::changes` (`#2709`), where the runtime can reach it too: a
/// `write_file`'s rows are computed when the call happens and kept beside the verdict, so a
/// replayed row is not a second derivation — and the read path no longer runs a `git diff` per
/// stored row against the file as it is *now*.
pub fn change(
    name: &str,
    arguments: &str,
    result: &str,
    store: Option<&eclipse_core::checkpoints::Checkpoints>,
) -> Option<Change> {
    eclipse_core::changes::change(name, arguments, result, store)
}

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#1179`: the wording is `eclipse_core::present`'s. A card on this page, a line in the
    /// terminal and a block in the chat have to say the same thing about the same call, and the
    /// rule that keeps them agreeing is that none of them owns a table of its own.
    #[test]
    fn the_phrase_is_the_lanes_own() {
        let call = phrase("shell", r#"{"command":"cargo test -q --locked"}"#);
        assert_eq!(call.words, "Running");
        assert_eq!(call.block.as_deref(), Some("cargo test -q --locked"));
        assert_eq!(call.icon, "\u{1F4BB}");

        let call = phrase("read_file", r#"{"path":"src/main.rs","offset":40}"#);
        assert_eq!(call.words, "Reading src/main.rs from line 40");
        assert_eq!(call.block, None, "a path is not a block");

        // A tool nobody here has heard of is its name — never the JSON it was called with. That
        // fallback is the defect this change removes (`#1174`, `#1179`).
        let call = phrase("notes_add", r#"{"text":"buy milk"}"#);
        assert_eq!(call.words, "notes_add");
        assert!(!call.words.contains('{'), "{}", call.words);
        assert!(!call.words.contains("buy milk"), "{}", call.words);

        // An MCP server's tool is drawn from its own parts, for the same reason.
        assert_eq!(phrase("mcp__git__log", r#"{"n":3}"#).words, "git · log");
    }

    /// `#812`: only the two tools that write one path hand a file over, and only when the path is
    /// a path. `read_file` reads, `script` runs a script from the scripts directory, and neither
    /// produced the file the reader is being offered.
    #[test]
    fn only_a_written_path_is_a_deliverable() {
        assert_eq!(
            deliverable("write_file", r#"{"path":"a.md","content":"x"}"#).as_deref(),
            Some("a.md")
        );
        assert_eq!(
            deliverable("patch", r#"{"path":" src/x.rs "}"#).as_deref(),
            Some("src/x.rs"),
            "a path is not a sentence: surrounding space is not part of it"
        );
        for (name, args) in [
            ("read_file", r#"{"path":"a.md"}"#),
            ("shell", r#"{"command":"ls"}"#),
            ("script", r#"{"name":"backup.sh"}"#),
            ("write_file", r#"{"content":"x"}"#),
            ("write_file", r#"{"path":"  "}"#),
            ("write_file", "not json"),
        ] {
            assert_eq!(deliverable(name, args), None, "{name} {args}");
        }
    }

    /// Only an edit is a change. Another tool's result and a patch that changed nothing are not
    /// drawn as rows, and the page is told nothing rather than told zero.
    #[test]
    fn only_a_patch_that_changed_something_is_a_change() {
        assert!(change(
            "shell",
            r#"{"command":"ls"}"#,
            "@@ -1 +1 @@\n-a\n+b\n",
            None
        )
        .is_none());
        assert!(change(
            "patch",
            r#"{"path":"a.txt"}"#,
            "replaced 3 occurrence(s) of `x`",
            None
        )
        .is_none());
        assert!(change("patch", r#"{"path":"a.txt"}"#, "", None).is_none());

        // A patch row names the file and leaves the count to the result: how much changed is a
        // fact about the result, and the row gains it here (`#656`).
        let edit = change(
            "patch",
            r#"{"path":"a.txt"}"#,
            "@@ -1,2 +1,2 @@\n same\n-gone\n+kept\n",
            None,
        )
        .expect("a diff is a change");
        assert_eq!(edit.label, "+1 \u{2212}1");
        assert_eq!((edit.added, edit.removed), (1, 1));
        assert!(edit
            .rows
            .iter()
            .any(|r| r.kind == eclipse_core::diff::Kind::Add && r.text == "kept"));

        let change = change(
            "patch",
            r#"{"path":"a.txt"}"#,
            "@@ -1,3 +1,4 @@\n a\n b\n+c\n d\n",
            None,
        )
        .unwrap();
        assert_eq!(change.label, "+1 \u{2212}0");
    }

    /// `#1611`, at the page's own door: a write whose file did not exist is drawn as the file, and
    /// a write that replaced one carries the removals. A store that cannot say leaves no rows at
    /// all, so the page falls back to the preview and never to an invented all-green.
    #[test]
    fn a_write_is_drawn_from_the_store_and_not_from_optimism() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|out| !out.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let work = std::env::temp_dir().join(format!(
            "eclipse-web-calls-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("Cargo.toml"), "[package]\nname = \"t\"\n").unwrap();
        let cfg = eclipse_core::config::CheckpointsConfig {
            enabled: true,
            max_snapshots: 20,
            max_total_size_mb: 0,
            max_file_size_mb: 10,
            retention_days: 0,
            min_interval_hours: 0,
        };
        let store =
            eclipse_core::checkpoints::Checkpoints::new(&cfg, work.join(".store"), work.clone());

        // A new file: the snapshot is taken before it exists, so nothing is removed and the store
        // is what says so.
        assert!(store.capture_file(&work.join("Cargo.toml"), "before write_file"));
        std::fs::write(work.join("new.html"), "<h1>one</h1>\n").unwrap();
        let fresh = r#"{"path":"new.html","content":"<h1>one</h1>"}"#;
        let drawn = change(
            "write_file",
            fresh,
            "wrote 15 bytes to new.html",
            Some(&store),
        )
        .expect("a write is a change now");
        assert_eq!(drawn.label, "+1 \u{2212}0");
        assert!(drawn
            .rows
            .iter()
            .all(|row| row.kind == eclipse_core::diff::Kind::Add));

        // An overwrite: a new turn, a snapshot that holds the file, and a write over it. The line
        // it destroyed is in the counting.
        store.new_turn();
        assert!(store.capture_file(&work.join("new.html"), "before write_file"));
        std::fs::write(work.join("new.html"), "<h1>two</h1>\n").unwrap();
        let again = r#"{"path":"new.html","content":"<h1>two</h1>"}"#;
        let rewritten = change(
            "write_file",
            again,
            "wrote 15 bytes to new.html",
            Some(&store),
        )
        .expect("a rewrite is a change");
        assert_eq!(rewritten.removed, 1, "{rewritten:?}");
        assert!(
            rewritten
                .rows
                .iter()
                .any(|row| row.kind == eclipse_core::diff::Kind::Remove
                    && row.text == "<h1>one</h1>"),
            "the line the write replaced is drawn: {rewritten:?}"
        );

        // No store: no rows. The page draws the preview and says it is one.
        assert!(change("write_file", again, "wrote 15 bytes to new.html", None).is_none());
        // A write that failed wrote nothing worth drawing.
        assert!(change(
            "write_file",
            again,
            "no such file or directory",
            Some(&store)
        )
        .is_none());
        let _ = std::fs::remove_dir_all(&work);
    }

    /// A replayed row has no `is_error` to lean on — the stored result is text and nothing else —
    /// so the verdict is read off what the result says: a shell call opens with its exit code.
    #[test]
    fn a_stored_result_says_how_the_call_went() {
        assert_eq!(
            outcome("exit code: 0\nstdout:\nMon Nov 30\n\nstderr:\n", None, None),
            Outcome::Ok
        );
        assert_eq!(
            outcome(
                "exit code: 2\nstdout:\n\nstderr:\nno such file\n",
                None,
                None
            ),
            Outcome::Failed
        );
        // No exit code and no refusal: a tool that returned normally. Reading that as a failure
        // would paint every `read_file` red.
        assert_eq!(outcome("wrote 46080 bytes", None, None), Outcome::Ok);
        assert_eq!(outcome("", None, None), Outcome::Ok);
    }

    /// A refusal is not a failure: nothing broke, someone said no. It gets the third mark, and the
    /// same sentence produces it live and on replay. `#825`: every decider's sentence is one, so a
    /// judge's refusal and a lapsed card are not drawn as calls that succeeded.
    #[test]
    fn a_declined_call_is_its_own_mark() {
        let text = "the user declined to run `shell`: that would delete the tree";
        assert_eq!(outcome(text, Some(true), None), Outcome::Refused);
        assert_eq!(
            outcome(text, None, None),
            Outcome::Refused,
            "a reload has to agree with the turn it is replaying"
        );
        for other in [
            "the judge declined to run `shell`: that deletes the tree",
            "an approval rule declined to run `shell`: the request timed out before anyone answered",
        ] {
            assert_eq!(
                outcome(other, Some(true), None),
                Outcome::Refused,
                "every decider's refusal is the same mark: {other}"
            );
        }
    }

    /// `#392`: the word is not the refusal. A call that *succeeded* and whose output happens to
    /// contain "declined" — a grep over this module, a diff, a log line — replayed as ⊘, and a
    /// refusal that says it some other way would still have to be one. The check is anchored to the
    /// sentence the denial path writes.
    #[test]
    fn the_word_declined_is_not_a_refusal() {
        let output =
            "crates/eclipse-web/src/calls.rs:78: // the user declined to run it, so nothing";
        assert_eq!(
            outcome(output, None, None),
            Outcome::Ok,
            "a replay of a call that succeeded"
        );
        assert_eq!(
            outcome(output, Some(false), None),
            Outcome::Ok,
            "and the live flag agrees with the text"
        );
        // The anchored sentence, which is the only thing a refusal starts with.
        assert_eq!(
            outcome(
                "the user declined to run `shell`: that is a delete",
                None,
                None
            ),
            Outcome::Refused
        );
    }

    /// While a call is running there is no result, and the mark says so. Live, the tool's own flag
    /// is authoritative even when the text would read differently.
    #[test]
    fn the_live_flag_wins_over_the_text() {
        assert_eq!(outcome("exit code: 1", Some(false), None), Outcome::Ok);
        assert_eq!(outcome("all good", Some(true), None), Outcome::Failed);
        assert_eq!(Outcome::Running.as_str(), "running");
    }

    /// The marks are the terminal's, character for character, because the two surfaces are read as
    /// one product.
    #[test]
    fn the_marks_are_the_terminals_own() {
        assert_eq!(Outcome::Running.glyph(), "\u{23fa}");
        assert_eq!(Outcome::Ok.glyph(), "\u{2713}");
        assert_eq!(Outcome::Refused.glyph(), "\u{2298}");
        assert_eq!(Outcome::Failed.glyph(), "\u{2717}");
        assert_eq!(Outcome::Ok.as_str(), "ok");
        assert_eq!(Outcome::Refused.as_str(), "refused");
        assert_eq!(Outcome::Failed.as_str(), "failed");
    }

    /// `#2981`: the token spans a surface draws a tool body with, and the two limits that keep a
    /// 10 MB body from being tokenized line by line on the wire.
    #[test]
    fn a_tool_body_is_tokenized_and_over_the_limits_is_not() {
        let tok = spans(eclipse_core::md::Lang::Bash, "cargo test --lib")
            .expect("a shell command is small enough to tokenize");
        assert_eq!(tok.len(), 1);
        assert!(
            tok[0]
                .iter()
                .any(|s| s.kind == eclipse_core::md::Kind::Keyword && s.text == "cargo")
                || tok[0]
                    .iter()
                    .any(|s| s.kind == eclipse_core::md::Kind::Number),
            "the command is tokenized: {tok:?}"
        );
        // An empty body is not a body to colour.
        assert!(spans(eclipse_core::md::Lang::Bash, "").is_none());
        // Too many lines, and too many bytes.
        let long = "x\n".repeat(500);
        assert!(spans(eclipse_core::md::Lang::Bash, &long).is_none());
        let wide = "x".repeat(70 * 1024);
        assert!(spans(eclipse_core::md::Lang::Bash, &wide).is_none());
    }

    /// The row prints the tool's own name and the one argument it touched; a multi-line shell call
    /// reads as its first line there, because the command itself is the block under it.
    #[test]
    fn a_call_names_the_one_argument_it_touched() {
        assert_eq!(
            subject("read_file", r#"{"path":"crates/x.rs"}"#).as_deref(),
            Some("crates/x.rs")
        );
        assert_eq!(
            subject(
                "shell",
                r#"{"command":"  cargo check -p eclipse-web\n  && echo ok"}"#
            )
            .as_deref(),
            Some("cargo check -p eclipse-web")
        );
        assert_eq!(
            subject(
                "search_files",
                r#"{"pattern":"subject","target":"content"}"#
            )
            .as_deref(),
            Some("subject")
        );
        // A tool with nothing of its own to say falls back to the phrase on the page.
        assert_eq!(subject("plan", r#"{"steps":["a"]}"#), None);
        assert_eq!(subject("read_file", "{}"), None);
        assert_eq!(subject("read_file", "not json"), None);
    }
}
