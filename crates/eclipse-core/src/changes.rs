//! `#2709`: what one tool call changed, computed once and kept beside the call.
//!
//! A `patch` says what it changed in its own result. A `write_file` says it in its **arguments** —
//! the file the model wrote — and whether that file existed first is a question only the checkpoint
//! store can answer (`#1611`), so the answer used to be derived on **every read**: `GET
//! /api/sessions/:id` asked the store again for each stored `write_file` row, and the TUI's
//! `blocks_from` did the same on resume.
//!
//! That was wrong twice over.
//!
//! * **Wrong.** `before_write` diffs the snapshot against the file **as it is now**, not as the
//!   call left it. One later `write_file` to the same path silently rewrote the diff of every
//!   earlier row for that path, so a reopened session drew an old call's rows from the wrong state.
//!   A fact about a call cannot depend on what happened to the file afterwards.
//! * **Slow.** It is a `git diff` over the snapshot per row — 4.7 s per row on a 31,801-file
//!   project before `#2709`'s index fix, and seconds per session page.
//!
//! So the change is computed **when the call happens**, and the store keeps it: [`change`] here
//! answers for the live row, and [`Change::encode`] is what `runtime` writes into `tool_changes`
//! for the replay to read back (`SessionStore::set_tool_change` / `tool_changes`).
//!
//! Nothing in this module knows what a page or a terminal is: it returns rows, and the three
//! renderers choose colour and a cap from them.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::checkpoints::{Before, Checkpoints};
use crate::diff::{self, Row};

/// What a call changed, as a surface draws it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub added: usize,
    pub removed: usize,
    /// `+5 −3`, the same words the terminal would put beside the row.
    pub label: String,
    pub rows: Vec<Row>,
}

impl Change {
    /// The rows as the store keeps them — JSON, so the shape that went in is the shape that comes
    /// back out, and a later change to `Row` cannot silently rewrite a stored transcript.
    pub fn encode(&self) -> String {
        serde_json::to_string(&self.rows).unwrap_or_else(|_| "[]".to_string())
    }

    /// A stored change read back. `None` for a row that is not JSON this build understands, which
    /// the caller treats as "nothing recorded" rather than as an empty change.
    pub fn decode(rows: &str) -> Option<Change> {
        let rows: Vec<Row> = serde_json::from_str(rows).ok()?;
        (!rows.is_empty()).then(|| Change::of(rows))
    }

    /// The change a set of rows describes, or `None` when they describe none. The counts and the
    /// label are always derived from the rows, never stored separately and never formatted by a
    /// caller, so a replayed row cannot disagree with a live one about `+5 −3`.
    pub fn of(rows: Vec<Row>) -> Change {
        let (added, removed) = diff::change(&rows);
        Change {
            added,
            removed,
            label: diff::label(&rows),
            rows,
        }
    }
}

/// The change one call carries, or `None` when it carries none.
///
/// `patch` reads its own result. A `write_file` needs four answers: its arguments (the file the
/// model wrote), whether the result was the success sentence at all, and the store's `before-copy`
/// of that path. A write that did not succeed reports no rows: its result is the tool's complaint,
/// not a file, and the path it names may well have been left exactly as it was.
pub fn change(
    name: &str,
    arguments: &str,
    result: &str,
    store: Option<&Checkpoints>,
) -> Option<Change> {
    let rows = match name {
        "write_file" => {
            // The success sentence, which is also what the verdict reads: a failure is not a file
            // and its path is not evidence of one.
            result.strip_prefix("wrote ")?;
            let path = written_path(arguments)?;
            let before = match store {
                Some(store) => store.before_write(Path::new(&path)),
                None => Before::Unknown,
            };
            diff::of_write(arguments, &before)
        }
        _ => diff::of_tool(name, result),
    };
    if rows.is_empty() {
        return None;
    }
    Some(Change::of(rows))
}

/// `arguments.path` of the call whose path it is, unparsed by the caller.
fn written_path(arguments: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let path = value.get("path").and_then(serde_json::Value::as_str)?;
    (!path.trim().is_empty()).then(|| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored change comes back as the change that was stored — same rows, same counts, same
    /// label. Without this, a replayed row is a second derivation and the two can drift.
    #[test]
    fn a_change_survives_the_round_trip_through_the_store() {
        let rows = vec![
            Row {
                kind: diff::Kind::Sep,
                old: None,
                new: None,
                text: "@@ -1,1 +1,2 @@".into(),
            },
            Row {
                kind: diff::Kind::Context,
                old: Some(1),
                new: Some(1),
                text: "kept".into(),
            },
            Row {
                kind: diff::Kind::Add,
                old: None,
                new: Some(2),
                text: "added".into(),
            },
        ];
        let live = Change::of(rows);
        assert_eq!(live.added, 1);
        assert_eq!(live.removed, 0);
        assert_eq!(live.label, "+1 \u{2212}0");

        let back = Change::decode(&live.encode()).expect("a stored change reads back");
        assert_eq!(back, live);
    }

    /// A `patch` carries its own diff, so its change needs no store at all — which is what makes
    /// one `patch` row cheap to record and cheap to replay.
    #[test]
    fn a_patch_result_draws_its_own_rows() {
        let result = "--- a/x.rs\n+++ b/x.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n";
        let change = change("patch", "{}", result, None).expect("a patch is a change");
        assert_eq!((change.added, change.removed), (1, 1));
        assert!(change.rows.iter().any(|r| r.text == "new"));
    }

    /// A tool that changed nothing has no change: no rows, no card, and nothing for the store to
    /// keep. `None` is not an empty `Change`.
    #[test]
    fn a_call_that_changed_nothing_carries_no_change() {
        assert!(change("read_file", "{}", "hello", None).is_none());
        assert!(change("shell", "{}", "ok", None).is_none());
        // A write that failed is the tool's complaint, not a file.
        assert!(change(
            "write_file",
            r#"{"path":"a.md","content":"x"}"#,
            "refused: no such directory",
            None
        )
        .is_none());
    }

    /// A `write_file` with no store cannot know whether the file existed first, and the honest
    /// answer is `Unknown` — no rows at all, rather than an all-additions drawing of a rewrite.
    #[test]
    fn a_write_with_no_store_claims_nothing() {
        assert!(change(
            "write_file",
            r#"{"path":"a.md","content":"x\n"}"#,
            "wrote `a.md` (1 line)",
            None
        )
        .is_none());
    }

    /// A stored blob that is not rows this build understands is "nothing recorded", never an empty
    /// change: the reader falls back rather than drawing a call as having changed nothing.
    #[test]
    fn a_stored_change_that_is_not_rows_is_nothing_recorded() {
        assert!(Change::decode("not json").is_none());
        assert!(Change::decode("[]").is_none());
    }
}
