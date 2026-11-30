//! One line per tool call: the sentence a reader needs, not the JSON the model wrote.
//!
//! The dashboard shows a tool call as a single row and keeps its arguments behind a toggle.
//! What that row says is a rule, and it lives here rather than in the page because a rule in
//! JavaScript is a rule no test in this repository can check. The message itself is untouched:
//! `GET /api/sessions/:id` returns the stored messages exactly as the provider would see them and
//! adds the statements beside them, so nothing here can reach a request.
//!
//! The shape is "name, then what it acted on": `write_file src/x.rs · 44 KB`, `shell cargo test`.
//! A path or a URL is the statement for the tools that take one — the braces and the key names are
//! noise at a glance — and anything this does not know is the arguments themselves, cut.

use serde_json::{Map, Value};

/// Where a statement is cut. Wide enough for a path and a command, narrow enough that one call
/// cannot wrap into a paragraph of its own in a half-width window.
pub const WIDTH: usize = 72;

/// One line describing a call: the tool's name and the part of its arguments worth reading.
pub fn statement(name: &str, arguments: &str) -> String {
    let parsed = serde_json::from_str::<Value>(arguments);
    let args = match parsed {
        Ok(Value::Object(map)) => map,
        // Arguments that are not an object are not something to guess at; showing them cut is
        // more honest than inventing a summary of text this does not understand.
        _ => return cut(&format!("{name} {}", arguments.trim())),
    };
    let mut parts: Vec<String> = Vec::new();
    match name {
        "shell" => {
            if let Some(command) = text(&args, "command") {
                // A command is often several lines; the first one is the statement.
                parts.push(first_line(command).to_string());
            }
        }
        "write_file" => {
            if let Some(path) = text(&args, "path") {
                parts.push(path.to_string());
            }
            if let Some(size) = byte_size(&args, "content") {
                parts.push(format!("· {size}"));
            }
        }
        "patch" => {
            if let Some(path) = text(&args, "path") {
                parts.push(path.to_string());
            }
            if let Some(size) = byte_size(&args, "new_string") {
                parts.push(format!("· {size}"));
            }
        }
        "execute_code" => {
            if let Some(code) = text(&args, "code") {
                parts.push(format!("· {}", lines(code)));
            }
        }
        // The tools whose arguments are a target rather than a payload: the target is the whole
        // story. `name` is first for the ones that address something by name and path.
        _ => {
            for key in ["name", "path", "url"] {
                if let Some(value) = text(&args, key) {
                    parts.push(value.to_string());
                }
            }
            if parts.is_empty() {
                if let Some(query) = text(&args, "query") {
                    parts.push(query.to_string());
                }
            }
        }
    }
    if parts.is_empty() {
        // Nothing recognised: the arguments as written, which is what the toggle shows anyway.
        return cut(&format!("{name} {}", arguments.trim()));
    }
    cut(&format!("{name} {}", parts.join(" ")))
}

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn byte_size(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(|s| size(s.len()))
}

/// `512 B`, `4.2 KB`, `44 KB`, `1.4 MB`: one significant unit and no more. A reader deciding
/// whether to open the toggle needs the order of magnitude, not the byte.
fn size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < 10.0 * KB {
        format!("{:.1} KB", b / KB)
    } else if b < MB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{:.1} MB", b / MB)
    }
}

fn lines(code: &str) -> String {
    let n = code.lines().count().max(1);
    format!("{n} line{}", if n == 1 { "" } else { "s" })
}

fn first_line(command: &str) -> &str {
    command.lines().next().unwrap_or("").trim()
}

/// `text` cut to [`WIDTH`] characters, on a character boundary, with an ellipsis saying so.
fn cut(text: &str) -> String {
    if text.chars().count() <= WIDTH {
        return text.to_string();
    }
    let mut out: String = text.chars().take(WIDTH - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(name: &str, arguments: &str) -> String {
        statement(name, arguments)
    }

    /// A command is the statement for `shell`. One that runs over several lines says what it
    /// starts with, because the rest of it is on the row's toggle, not on the row.
    #[test]
    fn a_shell_call_shows_the_command_and_not_the_json_around_it() {
        assert_eq!(
            at("shell", r#"{"command":"cargo test -q --locked"}"#),
            "shell cargo test -q --locked"
        );
        assert_eq!(
            at(
                "shell",
                r#"{"command":"cargo fmt\ncargo clippy --all-targets","cwd":"/x"}"#
            ),
            "shell cargo fmt",
            "the first line is the sentence; the rest is the script"
        );
    }

    /// A write is a path and a size. The content is the wall of text the reader asked to fold,
    /// so it must not be in the statement.
    #[test]
    fn a_write_shows_its_path_and_the_size_of_what_it_wrote() {
        let content = "x".repeat(45_000);
        let line = at(
            "write_file",
            &serde_json::json!({"path": "crates/x/src/session.rs", "content": content}).to_string(),
        );
        assert_eq!(line, "write_file crates/x/src/session.rs · 44 KB");
        assert!(!line.contains("xxxx"), "{line}");

        let small = at("write_file", r#"{"path":"notes.txt","content":"hello"}"#);
        assert_eq!(small, "write_file notes.txt · 5 B");
    }

    /// A patch replaced something: the path and the size of the replacement are the act.
    #[test]
    fn a_patch_shows_its_path_and_the_size_of_the_replacement() {
        let line = at(
            "patch",
            &serde_json::json!({"path": "docs/USER.md", "old_string": "a", "new_string": "b".repeat(2048)}).to_string(),
        );
        assert_eq!(line, "patch docs/USER.md · 2.0 KB");
    }

    /// The tools whose argument *is* a target read as the target: a skill is named, a file is a
    /// path, a fetch is a URL. No braces, no key names.
    #[test]
    fn a_tool_that_addresses_something_shows_what_it_addresses() {
        assert_eq!(
            at("read_file", r#"{"path":"src/main.rs"}"#),
            "read_file src/main.rs"
        );
        assert_eq!(
            at(
                "fetch",
                r#"{"url":"https://example.invalid/page","raw":true}"#
            ),
            "fetch https://example.invalid/page"
        );
        assert_eq!(
            at(
                "skill_view",
                r#"{"name":"eclipse-dev-lab","path":"references/api.md"}"#
            ),
            "skill_view eclipse-dev-lab references/api.md"
        );
        assert_eq!(
            at("session_search", r#"{"query":"gateway restart"}"#),
            "session_search gateway restart"
        );
    }

    /// Anything unrecognised is still one line, cut with an ellipsis, and never more than the
    /// width. The row is a glance; the toggle holds the truth.
    #[test]
    fn an_unknown_tool_is_cut_to_one_line() {
        let long = serde_json::json!({"weird": "y".repeat(400)}).to_string();
        let line = at("unknown_tool", &long);
        assert_eq!(line.chars().count(), WIDTH, "{line}");
        assert!(line.ends_with('…'), "{line}");
        assert!(line.starts_with("unknown_tool "), "{line}");

        // Arguments that are not even an object are shown as they came.
        assert_eq!(at("weird", "not json at all"), "weird not json at all");
    }

    /// Cutting happens on characters, not bytes: half a multi-byte character is not a string.
    #[test]
    fn a_cut_never_splits_a_character() {
        let line = at("x", &"é".repeat(200));
        assert_eq!(line.chars().count(), WIDTH, "{line}");
        assert!(line.ends_with('…'));
        assert!(line
            .chars()
            .all(|c| c == 'é' || c == 'x' || c == ' ' || c == '…'));
    }

    /// `execute_code` carries a program, not an argument: its length is the honest summary.
    #[test]
    fn a_code_block_is_described_by_how_much_of_it_there_is() {
        assert_eq!(
            at("execute_code", "{\"code\":\"a\\nb\\nc\"}"),
            "execute_code · 3 lines"
        );
        assert_eq!(
            at("execute_code", "{\"code\":\"a\"}"),
            "execute_code · 1 line"
        );
    }
}
