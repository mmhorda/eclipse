//! `#656`: one parse of a unified diff, in core, for three surfaces to draw.
//!
//! `patch` already returns a small unified diff (`tools_patch::render_diff`), and every surface
//! threw that shape away — the TUI by drawing one line per call, the REPL by collapsing whitespace
//! with `clip`, the dashboard by putting it in a `<pre>`. Each of those is a rendering decision,
//! and none of them can be checked by a test that lives in a page.
//!
//! So the parse lives here, where `cargo test` reaches it, and the renderers only choose colours,
//! a cap and how many rows to show. Three surfaces that agree by parsing the same rows once is a
//! weaker guarantee than three that each re-read the text, and it is the difference between a
//! change that reads at a glance and one that has to be scanned for `+` and `-` by eye.
//!
//! Nothing in this module knows what a terminal, a browser or a prompt is. Its callers are the
//! three renderers: the TUI's tool block, the REPL's stderr printer and the dashboard's call rows
//! (`eclipse_web::calls`), each of which chooses colour and a cap from what this file returns.
//!
//! Two rules are worth stating because they are the ones a page gets wrong:
//!
//! * **A file preamble is not a change.** `--- a/x` / `+++ b/x` before the first `@@` are the two
//!   file names, not a removed and an added line. Read as changes they inflate every count by one
//!   in each direction, which is the sort of error nobody notices until they trust the number.
//! * **A partial line is shown as it is.** `render_diff` deliberately emits a `-`/`+` pair whose
//!   text is a fragment of a line when the match began mid-line. The fragment is what a person
//!   needs to see; pretending it is a whole line would be a different, wrong edit.

use serde::{Deserialize, Serialize};

use crate::checkpoints::Before;

/// What one row of a diff is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A line the edit adds. It exists only after the change.
    Add,
    /// A line the edit removes. It exists only before it.
    Remove,
    /// A line that is in both, kept for context.
    Context,
    /// Not a line of the file: a `@@` header, the trailing `… N more` row, a preamble, or a note
    /// such as `\ No newline at end of file`. Drawn, never counted.
    Sep,
}

/// One row, with the line numbers it has on each side.
///
/// `old` is the line in the file before the edit, `new` the line after it; an added row has no
/// `old` and a removed row has no `new`. Numbers start at 1, as a person counts lines, and a
/// hunk against an empty file legitimately starts the old side at 0 — there is no first line of a
/// file that has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub kind: Kind,
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
}

/// Read a unified diff into rows.
///
/// Anything the format does not describe as a line of the file becomes [`Kind::Sep`] with its text
/// kept: an unreadable row is a row a person should see, not a row to drop silently. That is also
/// what makes this safe on a diff written by git, which carries a preamble and `\ No newline`
/// notes this crate's own renderer never emits.
pub fn parse(text: &str) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut old = 1;
    let mut new = 1;
    let mut in_hunk = false;

    for line in text.lines() {
        if let Some((old_start, new_start)) = hunk_header(line) {
            in_hunk = true;
            old = old_start;
            new = new_start;
            rows.push(sep(line));
            continue;
        }
        // Before the first hunk, `---`/`+++` are the two file names. After one they are a removed
        // and an added line, so the same three characters mean different things by position.
        if !in_hunk && is_preamble(line) {
            rows.push(sep(line));
            continue;
        }
        let Some(marker) = line.chars().next() else {
            // An empty line is not a line of any file: a file's empty line is ` ` in a diff.
            rows.push(sep(line));
            continue;
        };
        // `char_indices` rather than `split_at(1)`: a line can begin with a multi-byte character,
        // and splitting on a byte boundary panics.
        let text = &line[marker.len_utf8()..];
        match marker {
            '+' => {
                rows.push(Row {
                    kind: Kind::Add,
                    old: None,
                    new: Some(new),
                    text: text.to_string(),
                });
                new += 1;
            }
            '-' => {
                rows.push(Row {
                    kind: Kind::Remove,
                    old: Some(old),
                    new: None,
                    text: text.to_string(),
                });
                old += 1;
            }
            ' ' => {
                rows.push(Row {
                    kind: Kind::Context,
                    old: Some(old),
                    new: Some(new),
                    text: text.to_string(),
                });
                old += 1;
                new += 1;
            }
            _ => rows.push(sep(line)),
        }
    }
    rows
}

/// How many lines the edit adds and removes: `(added, removed)`.
///
/// The count a surface shows beside the row. Context and separators are not changes, which is the
/// whole reason this is a function and not `.len()`.
pub fn change(rows: &[Row]) -> (usize, usize) {
    let count = |kind| rows.iter().filter(|r| r.kind == kind).count();
    (count(Kind::Add), count(Kind::Remove))
}

/// The count a surface shows beside the row: `+5 −3`.
///
/// `−` is U+2212, the minus sign, not the hyphen a shell would use: this is a number a person
/// reads beside a sentence, and the typographic minus is what every other count on both surfaces
/// already uses.
pub fn label(rows: &[Row]) -> String {
    let (added, removed) = change(rows);
    format!("+{added} \u{2212}{removed}")
}

/// The rows to draw and how many were left out, for a surface with a row budget.
///
/// The cap belongs to the surface, not to the parse: a live frame has two to eight rows to give
/// and a page has a whole scroll region, and neither should be decided in core. What core can
/// say is that cutting is a count, never a silent truncation.
pub fn preview(rows: &[Row], cap: usize) -> (&[Row], usize) {
    let shown = rows.len().min(cap);
    (&rows[..shown], rows.len() - shown)
}

/// The rows a tool result should be drawn as, or nothing.
///
/// This reads the *result* text, which is why only `patch` speaks this shape: a tool that failed is
/// not a change, a result with no `+`/`-` row is not one either, and a `write_file` result does not
/// carry the file it wrote. A write's rows come from its arguments instead — [`of_write`].
///
/// The rule lives here, not in each renderer, so the terminal, the page and the pipe cannot
/// disagree about which results are edits.
pub fn of_tool(tool: &str, result: &str) -> Vec<Row> {
    if tool != "patch" {
        return Vec::new();
    }
    let rows = parse(result);
    let (added, removed) = change(&rows);
    if added + removed == 0 {
        Vec::new()
    } else {
        rows
    }
}

/// The rows a `write_file` call should be drawn as (`#1611`).
///
/// The content comes from the call's own `arguments.content` — the file the model wrote, which no
/// result string carries. What was there *before* comes from the checkpoint store
/// ([`crate::checkpoints::Checkpoints::before_write`]), and the three answers are three different
/// drawings:
///
/// * [`Before::Absent`] — nothing existed, so every line is an addition. That is not a summary of a
///   diff; it is the file.
/// * [`Before::Diff`] — the store held a copy, and its own unified diff is parsed here with the one
///   parser this module has. Removals stay removals: a rewrite drawn as a file that appeared from
///   nowhere is the lie this function exists to prevent.
/// * [`Before::Unknown`] — no rows. The caller draws the plain preview and says it is a preview; a
///   count nobody computed is worse than no count.
pub fn of_write(arguments: &str, before: &Before) -> Vec<Row> {
    match before {
        Before::Unknown => Vec::new(),
        Before::Diff(text) => {
            let rows = parse(text);
            let (added, removed) = change(&rows);
            if added + removed == 0 {
                Vec::new()
            } else {
                rows
            }
        }
        Before::Absent => content(arguments)
            .lines()
            .enumerate()
            .map(|(index, line)| Row {
                kind: Kind::Add,
                old: None,
                // A person counts the first line of a file as 1.
                new: Some(index as u32 + 1),
                text: line.to_string(),
            })
            .collect(),
    }
}

/// `arguments.content` of a `write_file` call, or `""`.
///
/// A `write_file` that arrived without its content (a truncated stream, a call that never reached
/// the tool) is not a file, and drawing nothing is the only honest answer.
fn content(arguments: &str) -> String {
    serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|value| {
            value
                .get("content")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default()
}

fn sep(line: &str) -> Row {
    Row {
        kind: Kind::Sep,
        old: None,
        new: None,
        text: line.to_string(),
    }
}

/// `@@ -12,7 +12,6 @@` → `(12, 12)`.
///
/// Only the starting numbers matter: the counts are what a renderer would use to decide how much
/// to draw, and this module draws everything it was given.
fn hunk_header(line: &str) -> Option<(u32, u32)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(' ')?;
    let rest = rest.strip_prefix('+')?;
    let (new, _) = rest.split_once(' ')?;
    Some((start_of(old)?, start_of(new)?))
}

/// `7` or `7,3` → `7`. A bare `-0,0` is the empty file on that side, and `0` is honest there.
fn start_of(range: &str) -> Option<u32> {
    range.split(',').next()?.parse().ok()
}

/// The lines git writes above the first hunk: `diff --git a/x b/x`, `index 1b2c…`, `--- a/x`,
/// `+++ b/x`. Recognising them by their own prefixes is enough — a line of a file cannot be
/// `diff --git ` and still be inside a hunk, because inside a hunk every line starts with a marker.
fn is_preamble(line: &str) -> bool {
    line.starts_with("diff ")
        || line.starts_with("index ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.text.as_str()).collect()
    }

    fn kinds(rows: &[Row]) -> Vec<Kind> {
        rows.iter().map(|r| r.kind).collect()
    }

    #[test]
    fn an_edit_at_the_top_of_a_file() {
        // `@@ -1,4 +1,4 @@` is what `render_diff` writes for a change on line 2 with one line of
        // context either side.
        let text = "@@ -1,4 +1,4 @@\n use std::fmt;\n-let x = 1;\n+let x = 2;\n fn main() {}\n";
        let rows = parse(text);
        assert_eq!(
            kinds(&rows),
            [
                Kind::Sep,
                Kind::Context,
                Kind::Remove,
                Kind::Add,
                Kind::Context
            ]
        );
        assert_eq!(
            texts(&rows),
            [
                "@@ -1,4 +1,4 @@",
                "use std::fmt;",
                "let x = 1;",
                "let x = 2;",
                "fn main() {}"
            ]
        );
        // A removed line keeps its old number and has no new one; an added line is the other way
        // round; a context line has both, and they are the same number only at the top of a file.
        assert_eq!(rows[1].old, Some(1));
        assert_eq!(rows[1].new, Some(1));
        assert_eq!(rows[2].old, Some(2));
        assert_eq!(rows[2].new, None);
        assert_eq!(rows[3].old, None);
        assert_eq!(rows[3].new, Some(2));
        assert_eq!(rows[4].old, Some(3));
        assert_eq!(rows[4].new, Some(3));
        assert_eq!(change(&rows), (1, 1));
    }

    #[test]
    fn an_edit_at_eof_with_no_trailing_newline() {
        // The last line of a file without a newline is the last line of the diff without one. It
        // must not vanish, which is what reading the text with `split('\n')` and skipping the
        // empty tail would do.
        let text = "@@ -3,2 +3,2 @@\n keep\n-old last";
        let rows = parse(text);
        assert_eq!(kinds(&rows), [Kind::Sep, Kind::Context, Kind::Remove]);
        assert_eq!(texts(&rows), ["@@ -3,2 +3,2 @@", "keep", "old last"]);
        assert_eq!(rows[2].old, Some(4));
        assert_eq!(change(&rows), (0, 1));
    }

    #[test]
    fn a_partial_line_match_shows_the_fragment() {
        // `render_diff` says so in its own words: a match that begins mid-line shows that partial
        // line as the `-`/`+` row. The fragment is not padded out to look like a whole line — the
        // marker column is the first character and everything after it is the text, whatever
        // length it happens to be.
        let text = "@@ -5,3 +5,3 @@\n context\n-middle\n+MIDDLE\n context\n";
        let rows = parse(text);
        assert_eq!(rows[2].kind, Kind::Remove);
        assert_eq!(rows[2].text, "middle");
        assert_eq!(rows[2].old, Some(6));
        assert_eq!(rows[3].text, "MIDDLE");
        assert_eq!(rows[3].new, Some(6));
        assert_eq!(change(&rows), (1, 1));
    }

    #[test]
    fn three_hunks_with_the_elision_row() {
        // `render_diff` caps at `MAX_HUNKS` and closes with `… N more edit(s)`. That row is drawn
        // and must never be counted as a change.
        let text = "@@ -1,2 +1,2 @@\n-a\n+A\n b\n@@ -20,2 +20,2 @@\n-c\n+C\n d\n@@ -40,2 +40,2 @@\n-e\n+E\n f\n… 2 more edit(s)\n";
        let rows = parse(text);
        assert_eq!(change(&rows), (3, 3));
        assert_eq!(kinds(&rows).iter().filter(|k| **k == Kind::Sep).count(), 4);
        assert_eq!(rows.last().unwrap().kind, Kind::Sep);
        assert_eq!(rows.last().unwrap().text, "… 2 more edit(s)");
        // Line numbers follow each hunk's own header, not the row count before it.
        let second = rows.iter().find(|r| r.text == "c").unwrap();
        assert_eq!(second.old, Some(20));
        let third = rows.iter().find(|r| r.text == "e").unwrap();
        assert_eq!(third.old, Some(40));
    }

    #[test]
    fn a_diff_against_an_empty_file() {
        // `-0,0` is a file with no lines: every row is an addition, and none of them has an old
        // number to have.
        let text = "@@ -0,0 +1,3 @@\n+one\n+two\n+three\n";
        let rows = parse(text);
        assert_eq!(kinds(&rows), [Kind::Sep, Kind::Add, Kind::Add, Kind::Add]);
        assert!(rows[1..].iter().all(|r| r.old.is_none()));
        assert_eq!(rows[1].new, Some(1));
        assert_eq!(rows[3].new, Some(3));
        assert_eq!(change(&rows), (3, 0));
    }

    #[test]
    fn a_git_preamble_is_not_a_change() {
        // The two file names look exactly like a removed and an added line. Read as changes they
        // add one to each count and put a `--- a/x` row in the middle of the drawing.
        let text = "diff --git a/src/x.rs b/src/x.rs\nindex 1b2c3d4..5e6f7a8 100644\n--- a/src/x.rs\n+++ b/src/x.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n same\n\\ No newline at end of file\n";
        let rows = parse(text);
        assert_eq!(change(&rows), (1, 1));
        assert!(rows
            .iter()
            .any(|r| r.text == "diff --git a/src/x.rs b/src/x.rs"));
        assert!(rows.iter().any(|r| r.text == "--- a/src/x.rs"));
        assert!(rows
            .iter()
            .any(|r| r.text == "\\ No newline at end of file"));
        assert_eq!(rows.last().unwrap().kind, Kind::Sep);
    }

    #[test]
    fn a_line_that_is_not_a_diff_is_kept_and_not_counted() {
        // A tool that printed something else must not be summarised as "0 added, 0 removed" with
        // the text thrown away: text that is not a diff still reaches the person who asked.
        let rows = parse("the file is not a diff at all\nnor this\n");
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.kind == Kind::Sep));
        assert_eq!(change(&rows), (0, 0));
    }

    #[test]
    fn a_header_with_a_count_but_no_comma_and_one_with_no_count_both_read() {
        // `@@ -1 +1 @@` is legal when the hunk is a single line, and git writes it.
        let rows = parse("@@ -1 +1 @@\n-old\n+new\n");
        assert_eq!(change(&rows), (1, 1));
        assert_eq!(rows[1].old, Some(1));
        assert_eq!(rows[2].new, Some(1));
    }

    #[test]
    fn a_multibyte_line_does_not_split_inside_a_character() {
        // The marker is one ASCII byte, but the text after it is not: the split has to be on a
        // character boundary or the parse panics.
        let rows = parse("@@ -1,2 +1,2 @@\n-žluťoučký\n+žluťoučký kůň\n same\n");
        assert_eq!(rows[1].text, "žluťoučký");
        assert_eq!(rows[2].text, "žluťoučký kůň");
        assert_eq!(change(&rows), (1, 1));
    }

    #[test]
    fn a_label_counts_the_change_and_not_the_context() {
        // The words the row above the drawing carries. Context and the `@@` header are not
        // changes, so a five-row hunk reads `+1 −1`, not `+2 −2`.
        let rows = parse("@@ -1,3 +1,3 @@\n one\n-two\n+three\n four\n");
        assert_eq!(label(&rows), "+1 \u{2212}1");
        assert_eq!(label(&parse("@@ -0,0 +1,2 @@\n+a\n+b\n")), "+2 \u{2212}0");
    }

    #[test]
    fn a_preview_says_how_many_rows_it_left_out() {
        let rows = parse("@@ -1,4 +1,4 @@\n a\n-b\n+c\n d\n");
        let (shown, hidden) = preview(&rows, 3);
        assert_eq!(shown.len(), 3, "the cap is the cap");
        assert_eq!(hidden, 2, "and the rest is a count, never silence");
        assert_eq!(preview(&rows, 99).1, 0);
        assert_eq!(preview(&rows, 0).0.len(), 0);
    }

    #[test]
    fn only_a_patch_that_changed_something_is_an_edit() {
        assert!(of_tool("shell", "@@ -1 +1 @@\n-a\n+b\n").is_empty());
        assert!(of_tool("patch", "replaced 3 occurrence(s)").is_empty());
        assert!(of_tool("patch", "").is_empty());
        assert_eq!(of_tool("patch", "@@ -1 +1 @@\n-a\n+b\n").len(), 3);
        // A write's rows are its arguments, not its result, so this door stays shut for it.
        assert!(of_tool("write_file", "wrote 37408 bytes to index.html").is_empty());
    }

    /// `#1611`: a write is an edit, and which *kind* of edit is the store's answer — not the
    /// renderer's optimism.
    #[test]
    fn a_write_is_its_content_and_a_rewrite_is_its_diff() {
        let rows = of_write(r#"{"path":"a.md","content":"one\ntwo\n"}"#, &Before::Absent);
        assert_eq!(kinds(&rows), [Kind::Add, Kind::Add]);
        assert_eq!(texts(&rows), ["one", "two"]);
        assert_eq!(label(&rows), "+2 \u{2212}0");

        // A rewrite: the store's own diff, parsed here, removals intact.
        let diff = "@@ -1,2 +1,2 @@\n keep\n-old\n+new\n";
        let rows = of_write(r#"{"content":"keep\nnew\n"}"#, &Before::Diff(diff.into()));
        assert_eq!(
            kinds(&rows),
            [Kind::Sep, Kind::Context, Kind::Remove, Kind::Add]
        );
        assert_eq!(change(&rows), (1, 1));

        // No copy, no claim: not one row and not one count.
        assert!(of_write(r#"{"content":"x\n"}"#, &Before::Unknown).is_empty());
        // A write that wrote what was already there changed nothing, and says so.
        assert!(of_write(r#"{"content":"x\n"}"#, &Before::Diff(String::new())).is_empty());
        // A call that arrived without its content has no lines to draw.
        assert!(of_write(r#"{"path":"a.md"}"#, &Before::Absent).is_empty());
        // An empty file is a real write with nothing in it.
        assert!(of_write(r#"{"content":""}"#, &Before::Absent).is_empty());
    }
}
