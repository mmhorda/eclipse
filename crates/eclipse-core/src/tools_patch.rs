//! `patch` — an edit, not a rewrite.
//!
//! `write_file` replaces a whole file, which is fine for a file the agent is creating and a bad
//! idea for one it is changing: the model has to reproduce every untouched line from memory, so
//! a 200-line file with a one-line change costs 200 lines of output and carries 200 chances to
//! drop something. `patch` takes the text to replace and the text to put there instead, and
//! writes back only if it found exactly one place that matches.
//!
//! Two rules make it safe to hand a model:
//!
//! - **Ambiguity is an error, not a guess.** If the old text appears twice the call fails and
//!   says where. `replace_all` is the caller saying it meant every one; nothing does that
//!   implicitly.
//! - **The file is written only when a match was found.** A patch that cannot find its text
//!   leaves the file exactly as it was, so there is no half-applied edit to recover from.
//!
//! The one relaxation: when the text is not found verbatim it is looked for line by line with
//! indentation and trailing spaces ignored, because a model re-indenting a block it quoted from
//! a read is the commonest near miss. The text that lands in the file is the caller's own, and
//! the result says the match was relaxed — a wrong-but-similar edit should be visible, not
//! silent.
//!
//! [`hits`], [`reindent`] and [`splice`] are `pub(crate)` because `skill_manage patch` is the same
//! operation over a skill's file: one matcher, so the two tools cannot end up forgiving or
//! re-indenting differently.

use crate::tools::{replace_file, str_arg, Tool, ToolError, WriteFile};
use async_trait::async_trait;
use serde_json::{json, Value};

/// Files larger than this are refused. A patch reads the whole file to find its text, and a
/// multi-megabyte file is a sign the caller wanted something else.
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;

/// Read at most `cap + 1` bytes of `path`.
///
/// `#2768`: `tokio::fs::read` buffered the whole file before the `MAX_BYTES` check refused it, so a
/// file that grew between the `metadata` gate and the read was allocated in full first. One byte
/// past the cap is enough for the caller to tell a file at the limit from one over it, and it is
/// the shape `ReadFile` already uses (`tools.rs`, `.take(max_bytes + 1)`).
async fn read_capped(path: &std::path::Path, cap: usize) -> Result<Vec<u8>, ToolError> {
    use tokio::io::AsyncReadExt;
    let fail = |e: std::io::Error| ToolError::Failed(format!("{}: {e}", path.display()));
    let file = tokio::fs::File::open(path).await.map_err(fail)?;
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(fail)?;
    Ok(bytes)
}

/// Lines of the file to show on either side of an edit.
const CONTEXT: usize = 2;
/// How many separate edits a single-hunk `replace_all` reports in full before summarising the rest.
const MAX_HUNKS: usize = 3;
/// How many separate hunks a multi-hunk `edits` call reports in full before summarising the rest.
const MAX_MULTI_HUNKS: usize = 8;
/// Maximum number of entries allowed in one `edits` array (`#3242`).
const MAX_EDITS: usize = 64;

/// How many line numbers the ambiguity error lists before it counts the rest. `replace_all` of a
/// one-byte needle over a multi-megabyte file has millions of hits, and formatting all of them into
/// one error string is a second unbounded allocation (#843).
const MAX_LISTED_LINES: usize = 20;

pub struct Patch {
    /// The `write_file` path rules: workspace-confined, plus the scripts directory.
    files: WriteFile,
}

impl Patch {
    pub fn new(files: WriteFile) -> Self {
        Self { files }
    }
}

/// One place the old text was found.
pub(crate) struct Hit {
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// 1-based line the match starts on.
    pub(crate) line: usize,
    /// Found by comparing trimmed lines rather than bytes.
    pub(crate) relaxed: bool,
}

/// How many lines a piece of text occupies, counting a trailing partial line.
pub(crate) fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.split_inclusive('\n').count()
    }
}

/// Every byte-exact occurrence of `needle`.
///
/// The line is counted incrementally (#779): rescanning `hay[..start]` for every hit is quadratic,
/// and `replace_all` of a short needle on a 4 MiB file is millions of hits — seconds to minutes of
/// CPU on a worker that the TUI's own event loop shares.
fn exact_occurrences(hay: &str, needle: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut scanned = 0;
    let mut line = 1;
    for (start, _) in hay.match_indices(needle) {
        line += hay[scanned..start].matches('\n').count();
        scanned = start;
        out.push(Hit {
            start,
            end: start + needle.len(),
            line,
            relaxed: false,
        });
    }
    out
}

/// Every occurrence where the lines match once indentation and trailing spaces are ignored.
///
/// The span is cut to the needle's own shape: a needle that does not end in a newline does not
/// swallow the file's newline either, so a relaxed match can neither join nor split lines.
fn relaxed_occurrences(hay: &str, needle: &str) -> Vec<Hit> {
    let lines: Vec<&str> = hay.split_inclusive('\n').collect();
    let wanted: Vec<&str> = needle.split_inclusive('\n').collect();
    if wanted.is_empty() || lines.len() < wanted.len() {
        return Vec::new();
    }
    // Byte offset of the start of every line, plus one past the end.
    let mut starts = Vec::with_capacity(lines.len() + 1);
    let mut at = 0;
    for line in &lines {
        starts.push(at);
        at += line.len();
    }
    starts.push(at);

    let mut hits = Vec::new();
    for i in 0..=(lines.len() - wanted.len()) {
        if !lines[i..i + wanted.len()]
            .iter()
            .zip(&wanted)
            .all(|(a, b)| a.trim() == b.trim())
        {
            continue;
        }
        let start = starts[i];
        // `#367`: two candidate offsets can overlap — a needle of repeated lines matches again
        // *inside* the match before it (`x\nx\n` in `x\nx\nx\n` hits at 0 and at the second line).
        // `splice` walks the hits with a single cursor, so an overlapping start is a slice with its
        // ends the wrong way round: `before[8..4]`, a panic out of the tool call and into the turn.
        // Leftmost-first, the way `str::matches` is: a match that begins inside the previous one is
        // not a second match.
        if hits.last().is_some_and(|last: &Hit| start < last.end) {
            continue;
        }
        let mut end = starts[i + wanted.len()];
        if !needle.ends_with('\n') && end > start && hay.as_bytes()[end - 1] == b'\n' {
            end -= 1;
        }
        hits.push(Hit {
            start,
            end,
            line: i + 1,
            relaxed: true,
        });
    }
    hits
}

/// Where `needle` is in `hay`: exact matches first, the indentation-blind search only when there
/// are none. Two callers, one answer — `patch` and `skill_manage patch`.
pub(crate) fn hits(hay: &str, needle: &str) -> Vec<Hit> {
    let exact = exact_occurrences(hay, needle);
    if exact.is_empty() {
        relaxed_occurrences(hay, needle)
    } else {
        exact
    }
}

/// Apply `hits` in order, one cursor walk rather than N rewrites — every offset is in terms of
/// the original text, so nothing needs re-finding.
pub(crate) fn splice(before: &str, hits: &[Hit], replacement: &str) -> String {
    // A hint, not the truth: `replacement.len() * hits.len()` overflows and, before that, asks for
    // tens of gigabytes on a `replace_all` that can never be written (#843). `Patch::call` refuses
    // such an edit up front with [`spliced_len_spans`]; this keeps the reservation bounded for the other
    // caller (`skill_manage patch`), so neither can abort the process on an allocation.
    let wanted = before
        .len()
        .saturating_add(replacement.len().saturating_mul(hits.len()));
    let mut out = String::with_capacity(wanted.min(before.len().saturating_add(MAX_BYTES)));
    let mut cursor = 0;
    for hit in hits {
        debug_assert!(
            hit.start >= cursor,
            "an edit at {} begins inside the one before it (cursor {}) — `#367`",
            hit.start,
            cursor
        );
        out.push_str(&before[cursor..hit.start]);
        out.push_str(replacement);
        cursor = hit.end;
    }
    out.push_str(&before[cursor..]);
    out
}

/// The leading whitespace of the line that byte `at` is on.
fn line_indent(text: &str, at: usize) -> &str {
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let line = &text[start..];
    &line[..line.len() - line.trim_start().len()]
}

/// The replacement as a relaxed match must write it.
///
/// A relaxed hit starts at the file's own line start, so the indentation of that line is inside
/// the span: writing `new_string` verbatim puts the caller's indentation into the file. A model that
/// quotes a block it over-indented is the normal reason for a relaxed match, and re-indenting the
/// file under it is a silent change of meaning in Python or YAML (#866).
///
/// Every line of the replacement that carries the needle's indentation is moved to the file's; a
/// line indented differently relative to the block is left where the caller put it. Two relaxed
/// hits at different indents cannot share one replacement, so that is refused rather than guessed.
///
/// `pub(crate)` because `skill_manage patch` splices with the same matcher (`#1954`): a relaxed
/// hit spans the file's own line start, so the skill writer has to re-indent exactly as this does.
pub(crate) fn reindent(
    before: &str,
    hits: &[Hit],
    needle: &str,
    replacement: &str,
) -> Result<String, ToolError> {
    let wanted = line_indent(needle, 0);
    let mut file: Option<&str> = None;
    for hit in hits.iter().filter(|h| h.relaxed) {
        let seen = line_indent(before, hit.start);
        match file {
            None => file = Some(seen),
            Some(first) if first == seen => {}
            Some(first) => {
                return Err(ToolError::Failed(format!(
                    "the relaxed match found the text at two indents ({first:?} on line {} and \
                     {seen:?} on line {}), so one `new_string` cannot fit both. Quote one block \
                     exactly, or patch them separately",
                    hits[0].line, hit.line
                )))
            }
        }
    }
    let Some(file) = file else {
        // Nothing was relaxed: the span is the caller's own text, indentation included.
        return Ok(replacement.to_string());
    };
    if file == wanted {
        return Ok(replacement.to_string());
    }
    let mut out = String::with_capacity(replacement.len() + hits.len());
    for line in replacement.split_inclusive('\n') {
        // A blank line is a blank line; indenting it would leave trailing whitespace behind.
        if line.trim_end().is_empty() {
            out.push_str(line);
        } else if let Some(rest) = line.strip_prefix(wanted) {
            out.push_str(file);
            out.push_str(rest);
        } else {
            out.push_str(line);
        }
    }
    Ok(out)
}

fn with_newline(line: &str) -> String {
    if line.ends_with('\n') {
        line.to_string()
    } else {
        format!("{line}\n")
    }
}

/// One validated edit request parsed from either top-level args or an entry in `edits` (`#3242`).
struct EditSpec<'a> {
    old: &'a str,
    new: &'a str,
    replace_all: bool,
}

/// One resolved, non-overlapping byte span ready for single-pass splicing (`#3242`).
struct PlannedSpan {
    /// 1-based index into the caller's `edits` array (always 1 for single-hunk calls).
    edit_index: usize,
    hit: Hit,
    replacement: String,
}

/// Prefix an error with `edit {idx}/{total}: ` when a call carried an `edits` array.
fn prefix_edit_err(err: ToolError, idx: usize, total: usize, is_multi: bool) -> ToolError {
    if !is_multi {
        return err;
    }
    match err {
        ToolError::InvalidArgs(msg) => ToolError::InvalidArgs(format!("edit {idx}/{total}: {msg}")),
        ToolError::Failed(msg) => ToolError::Failed(format!("edit {idx}/{total}: {msg}")),
        other => other,
    }
}

/// Parse either the single-hunk shape (`old_string`/`new_string`) or the multi-hunk shape
/// (`edits: [{old_string, new_string, replace_all?}, ...]`), refusing mixed or empty inputs
/// before the file is touched (`#3242`).
fn parse_edits(args: &Value) -> Result<(Vec<EditSpec<'_>>, bool), ToolError> {
    let has_edits = args.get("edits").is_some_and(|v| !v.is_null());
    let has_single = args.get("old_string").is_some_and(|v| !v.is_null())
        || args.get("new_string").is_some_and(|v| !v.is_null())
        || args.get("replace_all").is_some_and(|v| !v.is_null());

    if has_edits {
        if has_single {
            return Err(ToolError::InvalidArgs(
                "pass either `edits` or `old_string`/`new_string`, not both".into(),
            ));
        }
        let Some(list) = args["edits"].as_array() else {
            return Err(ToolError::InvalidArgs(
                "`edits` must be a list of `{old_string, new_string}` objects".into(),
            ));
        };
        if list.is_empty() {
            return Err(ToolError::InvalidArgs(
                "`edits` is empty; pass at least one edit".into(),
            ));
        }
        if list.len() > MAX_EDITS {
            return Err(ToolError::InvalidArgs(format!(
                "`edits` has {} entries, over the {MAX_EDITS}-edit limit",
                list.len()
            )));
        }
        let total = list.len();
        let mut specs = Vec::with_capacity(total);
        for (i, item) in list.iter().enumerate() {
            let idx = i + 1;
            if !item.is_object() {
                return Err(ToolError::InvalidArgs(format!(
                    "edit {idx}/{total}: must be an object with `old_string` and `new_string`"
                )));
            }
            let old =
                str_arg(item, "old_string").map_err(|e| prefix_edit_err(e, idx, total, true))?;
            let new =
                str_arg(item, "new_string").map_err(|e| prefix_edit_err(e, idx, total, true))?;
            let replace_all = crate::argtypes::bool_arg(item, "replace_all")
                .map_err(|e| prefix_edit_err(e, idx, total, true))?;
            if old.is_empty() {
                return Err(ToolError::InvalidArgs(format!(
                    "edit {idx}/{total}: `old_string` is empty; there is nothing to find"
                )));
            }
            if old == new {
                return Err(ToolError::InvalidArgs(format!(
                    "edit {idx}/{total}: `old_string` and `new_string` are the same; the file would not change"
                )));
            }
            specs.push(EditSpec {
                old,
                new,
                replace_all,
            });
        }
        return Ok((specs, true));
    }

    let old = str_arg(args, "old_string")?;
    let new = str_arg(args, "new_string")?;
    // `#1461`: `"replace_all": "True"` is the model asking for every occurrence, and this used
    // to read it as `false` — the opposite, silently. A present value that is not a boolean is
    // refused with the field named instead of defaulting.
    let replace_all = crate::argtypes::bool_arg(args, "replace_all")?;
    if old.is_empty() {
        return Err(ToolError::InvalidArgs(
            "`old_string` is empty; there is nothing to find".into(),
        ));
    }
    if old == new {
        return Err(ToolError::InvalidArgs(
            "`old_string` and `new_string` are the same; the file would not change".into(),
        ));
    }
    Ok((
        vec![EditSpec {
            old,
            new,
            replace_all,
        }],
        false,
    ))
}

/// Exact output length for a set of sorted, non-overlapping spans, or `None` on overflow (`#3242`).
fn spliced_len_spans(before: &str, spans: &[PlannedSpan]) -> Option<usize> {
    let mut removed = 0usize;
    let mut added = 0usize;
    for span in spans {
        removed = removed.checked_add(span.hit.end - span.hit.start)?;
        added = added.checked_add(span.replacement.len())?;
    }
    before.len().checked_sub(removed)?.checked_add(added)
}

/// Single-pass cursor splice over sorted, non-overlapping spans (`#3242`).
fn splice_spans(before: &str, spans: &[PlannedSpan], expected_len: usize) -> String {
    let mut out = String::with_capacity(expected_len.min(before.len().saturating_add(MAX_BYTES)));
    let mut cursor = 0;
    for span in spans {
        debug_assert!(
            span.hit.start >= cursor,
            "an edit at {} begins inside the one before it (cursor {}) — `#3242`",
            span.hit.start,
            cursor
        );
        out.push_str(&before[cursor..span.hit.start]);
        out.push_str(&span.replacement);
        cursor = span.hit.end;
    }
    out.push_str(&before[cursor..]);
    out
}

/// Render unified hunks for sorted, non-overlapping spans, adjusting `+new_start` by the
/// cumulative line delta of earlier hunks so multi-hunk line numbers stay accurate (`#3242`).
fn render_diff_spans(before: &str, spans: &[PlannedSpan], max_hunks: usize) -> String {
    let lines: Vec<&str> = before.split_inclusive('\n').collect();
    let shown = spans.len().min(max_hunks);
    let mut out = String::new();
    let mut line_delta: isize = 0;

    for span in &spans[..shown] {
        let hit = &span.hit;
        let old = &before[hit.start..hit.end];
        let old_n = line_count(old).max(1);
        let new_n = line_count(&span.replacement);
        let head = (hit.line - 1).saturating_sub(CONTEXT);
        let tail = (hit.line - 1 + old_n + CONTEXT).min(lines.len());
        let old_start = head + 1;
        let new_start = (old_start as isize + line_delta).max(1) as usize;

        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            old_start,
            tail - head,
            new_start,
            (tail - head) - old_n + new_n
        ));
        for line in &lines[head..hit.line - 1] {
            out.push(' ');
            out.push_str(&with_newline(line));
        }
        for line in old.split_inclusive('\n') {
            out.push('-');
            out.push_str(&with_newline(line));
        }
        for line in span.replacement.split_inclusive('\n') {
            out.push('+');
            out.push_str(&with_newline(line));
        }
        for line in &lines[(hit.line - 1 + old_n).min(lines.len())..tail] {
            out.push(' ');
            out.push_str(&with_newline(line));
        }
        line_delta += new_n as isize - old_n as isize;
    }
    if spans.len() > shown {
        out.push_str(&format!("… {} more edit(s)\n", spans.len() - shown));
    }
    out
}

/// One unified hunk per edit: the lines a person would look at to see that it landed.
///
/// Not a general diff — the edit is known, so there is nothing to compute. A match that starts
/// or ends mid-line shows that partial line as the `-`/`+` line rather than pretending to be a
/// whole-line change.
fn render_diff(before: &str, hits: &[Hit], replacement: &str) -> String {
    let lines: Vec<&str> = before.split_inclusive('\n').collect();
    let shown = hits.len().min(MAX_HUNKS);
    let mut out = String::new();

    for hit in &hits[..shown] {
        let old = &before[hit.start..hit.end];
        let old_n = line_count(old).max(1);
        let new_n = line_count(replacement);
        let head = (hit.line - 1).saturating_sub(CONTEXT);
        let tail = (hit.line - 1 + old_n + CONTEXT).min(lines.len());

        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            head + 1,
            tail - head,
            head + 1,
            (tail - head) - old_n + new_n
        ));
        for line in &lines[head..hit.line - 1] {
            out.push(' ');
            out.push_str(&with_newline(line));
        }
        for line in old.split_inclusive('\n') {
            out.push('-');
            out.push_str(&with_newline(line));
        }
        for line in replacement.split_inclusive('\n') {
            out.push('+');
            out.push_str(&with_newline(line));
        }
        for line in &lines[(hit.line - 1 + old_n).min(lines.len())..tail] {
            out.push(' ');
            out.push_str(&with_newline(line));
        }
    }
    if hits.len() > shown {
        out.push_str(&format!("… {} more edit(s)\n", hits.len() - shown));
    }
    out
}

#[async_trait]
impl Tool for Patch {
    fn name(&self) -> &str {
        "patch"
    }

    fn facts(&self, args: &Value) -> Vec<String> {
        self.files.facts(args)
    }

    fn description(&self) -> &str {
        "Replace one or more pieces of a text file in place. Pass `old_string`/`new_string` for a \
         single edit, or `edits: [{old_string, new_string, replace_all?}, ...]` to apply multiple \
         non-overlapping edits atomically in one call (all-or-nothing, one format pass). Each \
         `old_string` must occur exactly once — pass enough surrounding lines to be unique — or \
         set `replace_all`. Returns a small unified diff. Indentation and trailing spaces are \
         forgiven when nothing matches verbatim, and the result says so when that happens. The \
         file must already exist: use `write_file` to create one."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string","description":"Path relative to the workspace, or an absolute path inside the scripts directory"},
            "old_string":{"type":"string","description":"Single-edit mode: the text to replace, copied exactly. Long enough to be unique."},
            "new_string":{"type":"string","description":"Single-edit mode: what to put there instead. Empty deletes the text."},
            "replace_all":{"type":"boolean","description":"Single-edit mode: replace every occurrence instead of requiring exactly one. Default false."},
            "edits":{
                "type":"array",
                "description":"Multi-edit mode (mutually exclusive with top-level `old_string`/`new_string`): non-overlapping edits applied atomically in one write.",
                "items":{
                    "type":"object",
                    "properties":{
                        "old_string":{"type":"string","description":"The text to replace, copied exactly. Long enough to be unique."},
                        "new_string":{"type":"string","description":"What to put there instead. Empty deletes the text."},
                        "replace_all":{"type":"boolean","description":"Replace every occurrence instead of requiring exactly one. Default false."}
                    },
                    "required":["old_string","new_string"]
                }
            }
        },"required":["path"]})
    }

    fn describe_call(&self, args: &Value) -> String {
        let path = args["path"].as_str().unwrap_or("?");
        if let Some(list) = args["edits"].as_array().filter(|list| !list.is_empty()) {
            let old_lines: usize = list
                .iter()
                .map(|e| line_count(e["old_string"].as_str().unwrap_or("")).max(1))
                .sum();
            let new_lines: usize = list
                .iter()
                .map(|e| line_count(e["new_string"].as_str().unwrap_or("")))
                .sum();
            return format!(
                "patch {path}: {} edit(s), {} line(s) → {} line(s)",
                list.len(),
                old_lines,
                new_lines
            );
        }
        let old = args["old_string"].as_str().unwrap_or("");
        let new = args["new_string"].as_str().unwrap_or("");
        format!(
            "patch {path}: {} line(s) → {} line(s){}",
            line_count(old).max(1),
            line_count(new),
            if crate::argtypes::as_bool(&args["replace_all"]) == Some(true) {
                ", every occurrence"
            } else {
                ""
            }
        )
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let path_arg = str_arg(&args, "path")?;
        let (specs, is_multi) = parse_edits(&args)?;

        let (path, _root) = self.files.resolve(path_arg)?;
        // Held from before the read to after the rename (#779): two concurrent edits of one file
        // would otherwise both start from the same old content.
        let edit = crate::tools::lock_for_edit(&path).await;
        // Stat before reading: `ReadFile` refuses a non-regular file and caps the size up front
        // (#416), and `patch` is the same class of reader. Without this, a FIFO in the workspace
        // blocks the call for ever and a multi-gigabyte file reaches memory before the limit below
        // is applied.
        let md = tokio::fs::metadata(&path).await.map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ToolError::Failed(format!(
                "{}: no such file. `patch` edits a file that exists; use `write_file` to create one",
                path.display()
            )),
            _ => ToolError::Failed(format!("{}: {e}", path.display())),
        })?;
        if !md.is_file() {
            return Err(ToolError::Failed(format!(
                "{}: not a regular file; `patch` edits files",
                path.display()
            )));
        }
        if md.len() > MAX_BYTES as u64 {
            return Err(ToolError::Failed(format!(
                "{}: {} bytes, over the {MAX_BYTES}-byte limit for `patch`",
                path.display(),
                md.len()
            )));
        }
        // The stat above is the gate; this read can still fail, or the file can grow between the
        // two, so the cap stays here as well — and the read stops one byte past it rather than
        // buffering whatever the file grew into (`#2768`, the shape `ReadFile` was closed with).
        let bytes = read_capped(&path, MAX_BYTES).await?;
        if bytes.len() > MAX_BYTES {
            return Err(ToolError::Failed(format!(
                "{}: {} bytes, over the {MAX_BYTES}-byte limit for `patch`",
                path.display(),
                bytes.len()
            )));
        }
        let before = String::from_utf8(bytes)
            .map_err(|_| ToolError::Failed(format!("{}: not valid UTF-8", path.display())))?;

        // `#3242`: resolve and validate every edit against `before` before writing a single byte,
        // so any missing, ambiguous, or overlapping edit leaves the file on disk untouched.
        let total_specs = specs.len();
        let mut planned: Vec<PlannedSpan> = Vec::with_capacity(total_specs);
        for (i, spec) in specs.iter().enumerate() {
            let idx = i + 1;
            let found = hits(&before, spec.old);
            if found.is_empty() {
                // The commonest failure is the right block with a wrong first line, so point at
                // where that first line does appear.
                let first = spec.old.lines().next().unwrap_or("").trim().to_string();
                let near: Vec<String> = before
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| !first.is_empty() && line.trim() == first)
                    .map(|(i, _)| (i + 1).to_string())
                    .take(5)
                    .collect();
                let hint = if near.is_empty() {
                    String::new()
                } else {
                    format!(
                        " Its first line is at line {} — the rest of `old_string` differs from what \
                         is there.",
                        near.join(", ")
                    )
                };
                return Err(prefix_edit_err(
                    ToolError::Failed(format!(
                        "`old_string` not found in {}. Read the file and copy the text exactly.{hint}",
                        path.display()
                    )),
                    idx,
                    total_specs,
                    is_multi,
                ));
            }
            if found.len() > 1 && !spec.replace_all {
                let listed: Vec<String> = found
                    .iter()
                    .take(MAX_LISTED_LINES)
                    .map(|h| h.line.to_string())
                    .collect();
                let more = if found.len() > MAX_LISTED_LINES {
                    format!(" and {} more", found.len() - MAX_LISTED_LINES)
                } else {
                    String::new()
                };
                return Err(prefix_edit_err(
                    ToolError::Failed(format!(
                        "`old_string` appears {} times in {} (lines {}{more}). Include more of the surrounding \
                         text to say which one, or pass `replace_all` to change all of them.",
                        found.len(),
                        path.display(),
                        listed.join(", ")
                    )),
                    idx,
                    total_specs,
                    is_multi,
                ));
            }
            let replacement = reindent(&before, &found, spec.old, spec.new)
                .map_err(|e| prefix_edit_err(e, idx, total_specs, is_multi))?;
            for hit in found {
                planned.push(PlannedSpan {
                    edit_index: idx,
                    hit,
                    replacement: replacement.clone(),
                });
            }
        }

        planned.sort_by_key(|s| (s.hit.start, s.hit.end, s.edit_index));
        for pair in planned.windows(2) {
            if pair[0].hit.end > pair[1].hit.start {
                return Err(ToolError::Failed(format!(
                    "edit {}/{} (line {}) overlaps edit {}/{} (line {}) in {}; nothing was written",
                    pair[0].edit_index,
                    total_specs,
                    pair[0].hit.line,
                    pair[1].edit_index,
                    total_specs,
                    pair[1].hit.line,
                    path.display()
                )));
            }
        }

        // The size of what would be written, before anything is written: `MAX_BYTES` bounds the
        // input, and `replace_all` or a multi-hunk batch can turn a small input into an unwritable
        // output (#843, #3242).
        let final_len = match spliced_len_spans(&before, &planned) {
            Some(len) if len <= MAX_BYTES => len,
            Some(len) => {
                let added_bytes: usize = planned.iter().map(|s| s.replacement.len()).sum();
                return Err(ToolError::Failed(format!(
                    "{}: this edit would write {len} bytes, over the {MAX_BYTES}-byte limit for \
                     `patch` ({} edit(s), {added_bytes} replacement byte(s) into {} bytes). \
                     Narrow `old_string` or `replace_all`, or make the change with a program \
                     through `shell`",
                    path.display(),
                    planned.len(),
                    before.len()
                )));
            }
            None => {
                return Err(ToolError::Failed(format!(
                    "{}: this edit would be larger than this tool can measure ({} edit(s)); \
                     narrow `old_string` or `replace_all`",
                    path.display(),
                    planned.len()
                )));
            }
        };

        let after = splice_spans(&before, &planned, final_len);
        // The write is `canonicalize` + a temp file + a rename, all synchronous (#779): on a slow
        // or network filesystem it used to block a worker for the length of the write, and the
        // event loop shares that runtime. The edit lock above is still held across it.
        let target = path.clone();
        let body = after.clone();
        let Some(written) = tokio::task::spawn_blocking(move || replace_file(&target, &body))
            .await
            .ok()
        else {
            return Err(ToolError::Failed(format!(
                "{}: the write did not run; the blocking pool is gone. Nothing was written",
                path.display()
            )));
        };
        written?;

        // The formatter runs inside the same edit lock, and the diff below is still **the model's**
        // diff: it is rendered from the bytes this edit read and spliced, never re-read after the
        // formatter moved the file (`#1619`). A model shown a diff it did not make learns the wrong
        // lesson about its own edit.
        let note = self.files.format_after_write(&path).await;
        // `#1621`: the verdict is asked for **after** the edit lock is released (a server round trip
        // inside it would serialise every edit in the process behind a network-ish wait), and the
        // text it is asked about is the text this edit left — read back here, while the guard still
        // holds the path, because a formatter may have moved lines.
        let lsp = self.files.lsp();
        let post = if lsp.enabled() {
            crate::lsp::write::snapshot(&path)
                .await
                .as_text()
                .map(str::to_string)
                .unwrap_or_else(|| after.clone())
        } else {
            after.clone()
        };
        drop(edit);
        let verdict = lsp
            .after_write(
                &path,
                crate::lsp::write::Before::Text(before.clone()),
                &post,
            )
            .await;
        let relaxed = planned.iter().any(|s| s.hit.relaxed);
        let relaxed_note = if relaxed {
            ", matched ignoring indentation and trailing spaces"
        } else {
            ""
        };
        let fmt_note = note.map(|n| format!(" {n}")).unwrap_or_default();
        let lsp_note = verdict.map(|v| format!(" {v}")).unwrap_or_default();
        if !is_multi {
            let spec = &specs[0];
            let single_hits: Vec<Hit> = planned
                .iter()
                .map(|s| Hit {
                    start: s.hit.start,
                    end: s.hit.end,
                    line: s.hit.line,
                    relaxed: s.hit.relaxed,
                })
                .collect();
            let single_rep = planned
                .first()
                .map(|s| s.replacement.as_str())
                .unwrap_or(spec.new);
            Ok(format!(
                "patched {} — {} edit(s), {} line(s) → {} line(s) each{relaxed_note}.{fmt_note}{lsp_note}\n{}",
                path.display(),
                planned.len(),
                line_count(spec.old).max(1),
                line_count(spec.new),
                render_diff(&before, &single_hits, single_rep)
            ))
        } else {
            let old_lines: usize = planned
                .iter()
                .map(|s| line_count(&before[s.hit.start..s.hit.end]).max(1))
                .sum();
            let new_lines: usize = planned.iter().map(|s| line_count(&s.replacement)).sum();
            Ok(format!(
                "patched {} — {} edit(s) across {} hunk(s), {old_lines} line(s) → {new_lines} line(s){relaxed_note}.{fmt_note}{lsp_note}\n{}",
                path.display(),
                planned.len(),
                specs.len(),
                render_diff_spans(&before, &planned, MAX_MULTI_HUNKS)
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(dir: &std::path::Path) -> Patch {
        Patch::new(WriteFile::new(dir.to_path_buf(), Some(dir.join("scripts"))))
    }

    async fn write(dir: &std::path::Path, name: &str, text: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        tokio::fs::write(&path, text).await.unwrap();
        path
    }

    async fn contents(dir: &std::path::Path, name: &str) -> String {
        tokio::fs::read_to_string(dir.join(name)).await.unwrap()
    }

    /// `#1619`: the model's sentence keeps describing the model's edit — a formatter must not make
    /// the line counts lie — and the note goes after it, before the diff, which stays the diff the
    /// model made.
    #[tokio::test]
    async fn patch_leaves_the_edit_sentence_true_and_appends_the_formatter_note() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\n",
        )
        .unwrap();
        let source = "fn main() {\n    let x = 1;\n    println!(\"{}\", x);\n}\n";
        std::fs::write(dir.path().join("a.rs"), source).unwrap();

        let out = tool(dir.path())
            .call(json!({
                "path": "a.rs",
                "old_string": "let x = 1;",
                "new_string": "let x=1;"
            }))
            .await
            .unwrap();

        assert!(out.starts_with("patched "), "{out}");
        assert!(
            out.contains("1 edit(s), 1 line(s) → 1 line(s) each."),
            "the sentence still describes the edit: {out}"
        );
        let sentence = out.lines().next().unwrap();
        assert!(
            sentence.ends_with("(rustfmt: 1 line changed)"),
            "the formatter's note is appended to it: {out}"
        );
        assert!(
            out.contains("-let x = 1;") && out.contains("+let x=1;"),
            "the diff is still the model's own: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.rs")).unwrap(),
            source,
            "and the file is formatted again, so the model's next `patch` sees what a person would"
        );
    }

    #[tokio::test]
    async fn a_non_regular_file_is_refused_before_it_is_read() {
        // A FIFO in the workspace used to block `patch` for ever: the read happened before any
        // check on the file's type (#744).
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tool(dir.path()).call(json!({"path": "pipe", "old_string": "a", "new_string": "b"})),
        )
        .await
        .expect("`patch` blocked on a FIFO")
        .unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[tokio::test]
    async fn a_file_over_the_cap_is_refused_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_BYTES as u64 + 1).unwrap();
        drop(f);
        let err = tool(dir.path())
            .call(json!({"path": "big.bin", "old_string": "a", "new_string": "b"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("over the"), "{err}");
    }

    /// `#2768`: the read stopped one byte past the cap, so a file that grew between the `metadata`
    /// gate and the read is never buffered whole. `tokio::fs::read` returned every byte and only
    /// then compared the length, so the check and the allocation were in the wrong order.
    #[tokio::test]
    async fn a_read_stops_one_byte_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bin");
        std::fs::write(&path, vec![b'x'; 64]).unwrap();
        // Ten bytes past a 50-byte cap: `read_capped` hands back 51, and `tokio::fs::read` — the
        // old body — would have handed back all 64.
        let bytes = read_capped(&path, 50).await.unwrap();
        assert_eq!(bytes.len(), 51, "one byte past the cap, and no more");
        // A file at the cap is read whole and is not over it.
        let bytes = read_capped(&path, 64).await.unwrap();
        assert_eq!(bytes.len(), 64, "a file exactly at the cap is not refused");
    }

    #[tokio::test]
    async fn a_unique_patch_replaces_just_that_text() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "one\ntwo\nthree\n").await;
        let out = tool(dir.path())
            .call(json!({"path": "a.txt", "old_string": "two", "new_string": "2"}))
            .await
            .unwrap();
        assert!(out.contains("1 edit"), "{out}");
        assert_eq!(contents(dir.path(), "a.txt").await, "one\n2\nthree\n");
    }

    #[tokio::test]
    async fn an_ambiguous_patch_changes_nothing_and_names_the_lines() {
        let dir = tempfile::tempdir().unwrap();
        let before = "x = 1\ny = 2\nx = 1\n";
        write(dir.path(), "a.txt", before).await;
        let err = tool(dir.path())
            .call(json!({"path": "a.txt", "old_string": "x = 1", "new_string": "x = 9"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("appears 2 times"), "{err}");
        assert!(err.to_string().contains("lines 1, 3"), "{err}");
        assert_eq!(
            contents(dir.path(), "a.txt").await,
            before,
            "an ambiguous patch is not a guess"
        );
    }

    #[tokio::test]
    async fn replace_all_changes_every_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "x = 1\ny = 2\nx = 1\n").await;
        let out = tool(dir.path())
            .call(
                json!({"path": "a.txt", "old_string": "x = 1", "new_string": "x = 9",
                         "replace_all": true}),
            )
            .await
            .unwrap();
        assert!(out.contains("2 edit(s)"), "{out}");
        assert_eq!(contents(dir.path(), "a.txt").await, "x = 9\ny = 2\nx = 9\n");
    }

    /// `#1461`: `"replace_all": "True"` is a model asking for every occurrence. `as_bool()` answers
    /// `None` for a string and the reader defaulted that to `false`, so the call replaced the first
    /// occurrence — the opposite of what was asked, silently, and reported as success.
    #[tokio::test]
    async fn a_replace_all_written_as_a_word_replaces_every_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "x = 1\ny = 2\nx = 1\n").await;
        let out = tool(dir.path())
            .call(
                json!({"path": "a.txt", "old_string": "x = 1", "new_string": "x = 9",
                         "replace_all": "True"}),
            )
            .await
            .expect("`True` is `true`");
        assert!(out.contains("2 edit(s)"), "{out}");
        assert_eq!(
            contents(dir.path(), "a.txt").await,
            "x = 9\ny = 2\nx = 9\n",
            "the model's meaning was every occurrence"
        );
    }

    /// The other half of `#1461`: a value that is not a boolean at all must fail loudly.
    ///
    /// The fixture has **one** occurrence on purpose: read as `false`, the unfixed tool would edit
    /// that single match and answer success, so the model's ignored flag leaves no trace. A
    /// two-occurrence fixture cannot prove this — it errors on the ambiguity, and that message
    /// happens to mention `replace_all` too, which is a green test for the wrong reason.
    #[tokio::test]
    async fn a_replace_all_that_is_not_a_boolean_is_refused_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let before = "x = 1\ny = 2\n";
        write(dir.path(), "a.txt", before).await;
        let err = tool(dir.path())
            .call(
                json!({"path": "a.txt", "old_string": "x = 1", "new_string": "x = 9",
                         "replace_all": "maybe"}),
            )
            .await
            .expect_err("an unreadable boolean is a wrong argument");
        assert!(
            err.to_string().contains("`replace_all`"),
            "the refusal names the argument: {err}"
        );
        assert!(
            err.to_string().contains("\"maybe\""),
            "and the value the model wrote: {err}"
        );
        assert_eq!(
            contents(dir.path(), "a.txt").await,
            before,
            "nothing was written on the way to the refusal"
        );
    }

    /// `#367`: a needle of repeated lines matches at offsets that overlap each other, and
    /// `replace_all` spliced them with one cursor — `before[8..4]`, which is a panic out of a tool
    /// call and into the turn. The scan is leftmost-first now, the way `str::matches` is.
    #[tokio::test]
    async fn replace_all_does_not_slice_inside_its_own_last_match() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "  x\n  x\n  x\n").await;
        let out = tool(dir.path())
            .call(
                json!({"path": "a.txt", "old_string": "x\nx\n", "new_string": "y\n",
                         "replace_all": true}),
            )
            .await
            .expect("a repeated needle is a match, not a panic");
        assert!(out.contains("1 edit(s)"), "{out}");
        assert_eq!(
            contents(dir.path(), "a.txt").await,
            "  y\n  x\n",
            "the two lines it matched at the file's own indent, and the third left alone"
        );
    }

    #[tokio::test]
    async fn text_that_is_not_there_is_an_error_and_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let before = "fn main() {\n    println!(\"hi\");\n}\n";
        write(dir.path(), "a.txt", before).await;
        let err = tool(dir.path())
            .call(json!({"path": "a.txt", "old_string": "println!(\"bye\")", "new_string": "x"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
        assert!(
            !err.to_string().contains("Its first line"),
            "no hint when the first line is not there either: {err}"
        );
        assert_eq!(contents(dir.path(), "a.txt").await, before);
    }

    #[tokio::test]
    async fn a_near_miss_points_at_the_line_its_first_line_is_on() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "a\nb\nc\n").await;
        let err = tool(dir.path())
            .call(json!({"path": "a.txt", "old_string": "b\nc\nzzz", "new_string": "x"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("first line is at line 2"), "{err}");
    }

    #[tokio::test]
    async fn different_indentation_is_forgiven_and_the_result_says_so() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "fn f() {\n    let x = 1;\n}\n").await;
        // A tab where the file has four spaces: not a substring, so this is the relaxed path.
        let out = tool(dir.path())
            .call(json!({"path": "a.txt",
                         "old_string": "\tlet x = 1;\n}",
                         "new_string": "    let x = 2;\n}"}))
            .await
            .unwrap();
        assert!(out.contains("ignoring indentation"), "{out}");
        assert_eq!(
            contents(dir.path(), "a.txt").await,
            "fn f() {\n    let x = 2;\n}\n"
        );
    }

    #[tokio::test]
    async fn a_relaxed_match_does_not_swallow_the_line_ending() {
        // The needle has no trailing newline, so the file's must survive: a relaxed match that
        // took it would join two lines.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "first\nsecond\n").await;
        tool(dir.path())
            .call(json!({"path": "a.txt", "old_string": "  second  ", "new_string": "SECOND"}))
            .await
            .unwrap();
        assert_eq!(contents(dir.path(), "a.txt").await, "first\nSECOND\n");
    }

    #[tokio::test]
    async fn an_empty_new_string_deletes_the_text() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "keep\ndrop\nkeep2\n").await;
        tool(dir.path())
            .call(json!({"path": "a.txt", "old_string": "drop\n", "new_string": ""}))
            .await
            .unwrap();
        assert_eq!(contents(dir.path(), "a.txt").await, "keep\nkeep2\n");
    }

    #[tokio::test]
    async fn a_missing_file_says_to_use_write_file() {
        let dir = tempfile::tempdir().unwrap();
        let err = tool(dir.path())
            .call(json!({"path": "nope.txt", "old_string": "a", "new_string": "b"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("write_file"), "{err}");
    }

    #[tokio::test]
    async fn a_patch_cannot_reach_outside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let err = tool(dir.path())
            .call(json!({"path": "../../etc/passwd", "old_string": "a", "new_string": "b"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside the workspace"), "{err}");
    }

    #[tokio::test]
    async fn a_patch_to_a_script_in_the_scripts_directory_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::create_dir_all(dir.path().join("scripts"))
            .await
            .unwrap();
        write(&dir.path().join("scripts"), "run.sh", "echo one\n").await;
        let path = dir.path().join("scripts/run.sh");
        tool(dir.path())
            .call(json!({"path": path.to_str().unwrap(), "old_string": "one", "new_string": "two"}))
            .await
            .unwrap();
        assert_eq!(
            contents(&dir.path().join("scripts"), "run.sh").await,
            "echo two\n"
        );
    }

    #[tokio::test]
    async fn an_empty_or_unchanged_edit_is_refused_before_the_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool(dir.path());
        let empty = t
            .call(json!({"path": "a.txt", "old_string": "", "new_string": "x"}))
            .await
            .unwrap_err();
        assert!(empty.to_string().contains("nothing to find"), "{empty}");
        let same = t
            .call(json!({"path": "a.txt", "old_string": "x", "new_string": "x"}))
            .await
            .unwrap_err();
        assert!(same.to_string().contains("would not change"), "{same}");
    }

    #[tokio::test]
    async fn a_replace_all_that_would_outgrow_the_patch_cap_is_refused_before_it_allocates() {
        // `MAX_BYTES` bounded the input only: a one-byte needle over a 70 KB file with `replace_all`
        // and a 64-byte replacement is a 4.4 MB output — and with a 4 MiB file and a kilobyte
        // replacement it is four gigabytes asked of `String::with_capacity` (#843).
        let dir = tempfile::tempdir().unwrap();
        let before = "a".repeat(70_000);
        write(dir.path(), "a.txt", &before).await;
        let big = "b".repeat(64);
        let err = tool(dir.path())
            .call(
                json!({"path": "a.txt", "old_string": "a", "new_string": big,
                         "replace_all": true}),
            )
            .await
            .expect_err("an edit that cannot be written is refused, not attempted");
        assert!(
            err.to_string().contains("over the") && err.to_string().contains("limit for `patch`"),
            "{err}"
        );
        assert_eq!(
            contents(dir.path(), "a.txt").await,
            before,
            "a refused patch leaves the file alone"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_patch_lists_a_bounded_number_of_lines() {
        // The line list is a second unbounded allocation: `replace_all` of a one-byte needle over a
        // 4 MiB file has four million hits, and every one of them was formatted into the error.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", &"x\n".repeat(100)).await;
        let err = tool(dir.path())
            .call(json!({"path": "a.txt", "old_string": "x", "new_string": "y"}))
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("appears 100 times"), "{text}");
        assert!(text.contains("and 80 more"), "the rest is counted: {text}");
        assert!(
            text.len() < 400,
            "the message stays a message: {} chars",
            text.len()
        );
    }

    #[tokio::test]
    async fn a_relaxed_match_keeps_the_files_indentation() {
        // A relaxed hit starts at the file's line start, so the file's own indentation is inside the
        // span: a block the model quoted over-indented used to land the caller's indent in the file
        // — a silent change of meaning in Python or YAML (#866).
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.py", "def f():\n    return 1\n").await;
        let out = tool(dir.path())
            .call(json!({"path": "a.py",
                         "old_string": "            return 1",
                         "new_string": "            return 2"}))
            .await
            .unwrap();
        assert!(out.contains("ignoring indentation"), "{out}");
        assert_eq!(
            contents(dir.path(), "a.py").await,
            "def f():\n    return 2\n",
            "the file keeps its own indent, not the quote's"
        );
    }

    #[tokio::test]
    async fn a_relaxed_match_returns_the_diff_of_what_was_written() {
        // `#1794`: the diff is the model's evidence of its own edit, and a relaxed match rewrites
        // the indentation. Rendering the caller's `new_string` showed a file that does not exist.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.py", "def f():\n    return 1\n").await;
        let out = tool(dir.path())
            .call(json!({"path": "a.py",
                         "old_string": "            return 1",
                         "new_string": "            return 2"}))
            .await
            .unwrap();
        assert!(
            out.contains("+    return 2"),
            "the diff is the file's line: {out}"
        );
        assert!(
            !out.contains("+            return 2"),
            "not the caller's indent: {out}"
        );
    }

    #[test]
    fn the_diff_shows_the_old_line_under_a_minus_and_the_new_under_a_plus() {
        let before = "a\nb\nc\nd\n";
        let found = hits(before, "c\n");
        let diff = render_diff(before, &found, "C\n");
        assert!(diff.contains("@@ -1,4 +1,4 @@"), "{diff}");
        assert!(diff.contains("-c\n"), "{diff}");
        assert!(diff.contains("+C\n"), "{diff}");
        assert!(diff.contains(" b\n"), "{diff}");
        assert!(diff.contains(" d\n"), "{diff}");
    }

    #[test]
    fn an_edit_in_the_middle_of_a_line_is_shown_as_that_partial_line() {
        let before = "let x = 1;\n";
        let found = hits(before, "1");
        let diff = render_diff(before, &found, "2");
        assert!(diff.contains("-1\n"), "{diff}");
        assert!(diff.contains("+2\n"), "{diff}");
        // The untouched rest of the line is not invented as context.
        assert!(!diff.contains("let x"), "{diff}");
    }

    /// `#3242`: multiple non-overlapping edits land in one atomic write, regardless of the order
    /// they were listed in, with each hunk's `+new_start` reflecting earlier line-count deltas.
    #[tokio::test]
    async fn multi_hunk_edits_apply_atomically_in_one_call() {
        let dir = tempfile::tempdir().unwrap();
        let before = "fn a() {\n    let x = 1;\n}\n\nfn b() {\n    let y = 2;\n}\n\nfn c() {\n    let z = 3;\n}\n";
        write(dir.path(), "a.rs", before).await;
        let out = tool(dir.path())
            .call(json!({
                "path": "a.rs",
                "edits": [
                    {"old_string": "    let z = 3;\n", "new_string": ""},
                    {"old_string": "let x = 1;", "new_string": "let x = 10;\n    let x2 = 11;"},
                    {"old_string": "\tlet y = 2;", "new_string": "\tlet y = 20;"}
                ]
            }))
            .await
            .unwrap();
        assert!(
            out.contains("3 edit(s) across 3 hunk(s)"),
            "multi-hunk summary reports edit and hunk counts: {out}"
        );
        assert!(
            out.contains("ignoring indentation"),
            "relaxed match on any hunk is reported: {out}"
        );
        assert_eq!(
            contents(dir.path(), "a.rs").await,
            "fn a() {\n    let x = 10;\n    let x2 = 11;\n}\n\nfn b() {\n    let y = 20;\n}\n\nfn c() {\n}\n"
        );
        // Three unified hunks rendered, and `present::patch_verdict` counts all three.
        assert_eq!(
            out.lines().filter(|l| l.starts_with("@@")).count(),
            3,
            "{out}"
        );
    }

    /// `#3242`: if a later edit fails to match, the file on disk is left byte-identical and the
    /// error names the 1-based failing edit index.
    #[tokio::test]
    async fn a_failing_later_edit_leaves_the_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let before = "one\ntwo\nthree\n";
        write(dir.path(), "a.txt", before).await;
        let err = tool(dir.path())
            .call(json!({
                "path": "a.txt",
                "edits": [
                    {"old_string": "one", "new_string": "ONE"},
                    {"old_string": "missing", "new_string": "MISSING"}
                ]
            }))
            .await
            .expect_err("a missing second edit must fail the whole call");
        assert!(
            err.to_string().contains("edit 2/2"),
            "error names the failing edit index: {err}"
        );
        assert_eq!(
            contents(dir.path(), "a.txt").await,
            before,
            "the first edit must not have been written"
        );
    }

    /// `#3242`: overlapping spans between two edits in `edits` are refused before writing.
    #[tokio::test]
    async fn overlapping_edits_are_refused_and_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let before = "alpha\nbeta\ngamma\n";
        write(dir.path(), "a.txt", before).await;
        let err = tool(dir.path())
            .call(json!({
                "path": "a.txt",
                "edits": [
                    {"old_string": "alpha\nbeta", "new_string": "A\nB"},
                    {"old_string": "beta\ngamma", "new_string": "B2\nG"}
                ]
            }))
            .await
            .expect_err("overlapping edits must be refused");
        let msg = err.to_string();
        assert!(msg.contains("overlaps"), "{msg}");
        assert!(
            msg.contains("edit 1/2") && msg.contains("edit 2/2"),
            "{msg}"
        );
        assert_eq!(contents(dir.path(), "a.txt").await, before);
    }

    /// `#3242`: mixing `edits` with top-level `old_string`/`new_string`, passing an empty `edits`
    /// array, or passing a non-array `edits` returns `InvalidArgs`.
    #[tokio::test]
    async fn mixing_edits_with_old_string_or_passing_empty_edits_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool(dir.path());
        let mixed = t
            .call(json!({
                "path": "a.txt",
                "old_string": "a",
                "new_string": "b",
                "edits": [{"old_string": "a", "new_string": "b"}]
            }))
            .await
            .unwrap_err();
        assert!(matches!(mixed, ToolError::InvalidArgs(_)), "{mixed}");
        assert!(mixed.to_string().contains("not both"), "{mixed}");

        let empty = t
            .call(json!({"path": "a.txt", "edits": []}))
            .await
            .unwrap_err();
        assert!(matches!(empty, ToolError::InvalidArgs(_)), "{empty}");
        assert!(empty.to_string().contains("empty"), "{empty}");

        let wrong_type = t
            .call(json!({"path": "a.txt", "edits": "nope"}))
            .await
            .unwrap_err();
        assert!(
            matches!(wrong_type, ToolError::InvalidArgs(_)),
            "{wrong_type}"
        );
    }

    /// `#3242`: combined output across all hunks in `edits` is checked against `MAX_BYTES` before
    /// allocation or write.
    #[tokio::test]
    async fn multi_hunk_edits_that_outgrow_the_patch_cap_are_refused_before_allocating() {
        let dir = tempfile::tempdir().unwrap();
        let before = format!("{}\n{}", "a".repeat(40_000), "b".repeat(40_000));
        write(dir.path(), "a.txt", &before).await;
        let big = "x".repeat(64);
        let err = tool(dir.path())
            .call(json!({
                "path": "a.txt",
                "edits": [
                    {"old_string": "a", "new_string": big, "replace_all": true},
                    {"old_string": "b", "new_string": big, "replace_all": true}
                ]
            }))
            .await
            .expect_err("combined expansion past MAX_BYTES must be refused");
        assert!(
            err.to_string().contains("over the") && err.to_string().contains("limit for `patch`"),
            "{err}"
        );
        assert_eq!(contents(dir.path(), "a.txt").await, before);
    }

    /// `#3242`: multi-hunk `patch` runs `rustfmt` once after splicing all hunks and `describe_call`
    /// summarises the edit count cleanly.
    #[tokio::test]
    async fn multi_hunk_patch_formats_once_and_describes_its_edit_count() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\n",
        )
        .unwrap();
        let before = "fn main() {\n    let a = 1;\n    let b = 2;\n    println!(\"{a} {b}\");\n}\n";
        std::fs::write(dir.path().join("a.rs"), before).unwrap();
        let args = json!({
            "path": "a.rs",
            "edits": [
                {"old_string": "let a = 1;", "new_string": "let a=10;"},
                {"old_string": "let b = 2;", "new_string": "let b=20;"}
            ]
        });
        let t = tool(dir.path());
        assert_eq!(
            t.describe_call(&args),
            "patch a.rs: 2 edit(s), 2 line(s) → 2 line(s)"
        );
        let out = t.call(args).await.unwrap();
        assert!(
            out.lines().next().unwrap().contains("rustfmt:"),
            "single format pass runs after splicing: {out}"
        );
        assert_eq!(
            contents(dir.path(), "a.rs").await,
            "fn main() {\n    let a = 10;\n    let b = 20;\n    println!(\"{a} {b}\");\n}\n"
        );
    }
}
