//! `search_files`: find where a pattern appears, without reading files one at a time.
//!
//! Two targets, one tool, because they answer the same question — "where is this?" — and a model
//! that has to choose between `search_files` and `find_files` chooses wrong at least once a
//! session:
//!
//! - `target: "content"` (the default) walks the tree and matches `pattern` as a **regular
//!   expression against one line at a time**, printing `path:line:content`.
//! - `target: "files"` matches file **names** — a glob (`*.rs`) or, when the pattern has no glob
//!   characters in it, a substring.
//!
//! The walk is rooted at the workspace the way [`read_file`](crate::tools::ReadFile) is: one
//! [`confine`] call, so a search cannot reach a path a read would be refused. It is also bounded
//! in three places — matches (`limit`), files visited, and bytes per file — because a pattern
//! that matches everything is the normal case (`fn `) and an unbounded answer is a context bill,
//! not a result. Whatever the bound cuts is reported: a search that says "stopped at 50" is
//! usable, one that quietly returns the first 50 is a lie.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::tools::{confine, str_arg, Tool, ToolError};

/// Directories a search never enters. Not configurable on purpose: a `target/` walk is 30 seconds
/// of a tool call and `node_modules` is the same, and the answer to "why is my search slow" should
/// not be a config key.
const SKIP_DIRS: [&str; 8] = [
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
];

/// Files larger than this are skipped and counted. A 40 MB log is not what a search is for, and
/// reading it to find that out costs more than the search.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// How many directory entries one search may look at. A backstop against a tree that is not a
/// workspace (a home directory, a mount of the whole disk); the cap is reported like the others.
const MAX_ENTRIES: usize = 50_000;

/// The first bytes of a file are checked for NUL: a binary match is noise, and rendering it as
/// text floods the answer with replacement characters.
const SNIFF_BYTES: usize = 8 * 1024;

/// The smallest room a page gets when nothing has been reserved for it. `#1532` is that a budget
/// at the reserve size answered a tree full of hits with nothing but the cap notice; one clipped
/// match teaches more than "no match". `#1694`/`#1782` are the other half: a page may not spend the
/// whole budget *and* the notices, so [`page_room`] subtracts what the page must say about itself
/// first and this floor only applies to a page with nothing reserved.
const MIN_ROOM: usize = 64;

pub struct SearchFiles {
    root: PathBuf,
    max_bytes: usize,
}

impl SearchFiles {
    pub fn new(root: PathBuf, max_bytes: usize) -> Self {
        Self { root, max_bytes }
    }
}

/// What the call asked for, after the defaults are filled in.
struct Query {
    pattern: String,
    path: String,
    target: Target,
    file_glob: Option<String>,
    context: usize,
    mode: Mode,
    limit: usize,
    offset: usize,
    order: Order,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Target {
    Content,
    Files,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Mode {
    Content,
    FilesOnly,
    Count,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Order {
    Discovery,
    Modified,
}

impl Query {
    fn from_args(args: &Value) -> Result<Self, ToolError> {
        let target = match args.get("target").and_then(Value::as_str) {
            None | Some("content") => Target::Content,
            Some("files") => Target::Files,
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`target` is `content` or `files`, not `{other}`"
                )))
            }
        };
        let mode = match args.get("output_mode").and_then(Value::as_str) {
            None => {
                if target == Target::Files {
                    Mode::FilesOnly
                } else {
                    Mode::Content
                }
            }
            Some("content") => Mode::Content,
            Some("files_only") => Mode::FilesOnly,
            Some("count") => Mode::Count,
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`output_mode` is `content`, `files_only` or `count`, not `{other}`"
                )))
            }
        };
        let order = match args.get("order").and_then(Value::as_str) {
            None | Some("discovery") => Order::Discovery,
            Some("modified") => Order::Modified,
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`order` is `discovery` or `modified`, not `{other}`"
                )))
            }
        };
        let number = |key: &str, default: i64, low: i64, high: i64| -> Result<usize, ToolError> {
            match args.get(key) {
                None => Ok(default as usize),
                Some(v) => v
                    .as_i64()
                    .filter(|n| *n >= low && *n <= high)
                    .map(|n| n as usize)
                    .ok_or_else(|| {
                        ToolError::InvalidArgs(format!("`{key}` is a number from {low} to {high}"))
                    }),
            }
        };
        Ok(Self {
            pattern: str_arg(args, "pattern")?.to_string(),
            path: args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or(".")
                .to_string(),
            target,
            file_glob: args
                .get("file_glob")
                .and_then(Value::as_str)
                .map(str::to_string),
            context: number("context", 0, 0, 20)?,
            mode,
            limit: number(
                "limit",
                if target == Target::Files { 100 } else { 50 },
                1,
                5_000,
            )?,
            offset: number("offset", 0, 0, 1_000_000)?,
            order,
        })
    }
}

/// One file found by the walk, with what the caller may need about it.
struct Found {
    path: PathBuf,
    /// Relative to the search root, which is how every line of output is spelled.
    shown: String,
    modified: Option<std::time::SystemTime>,
}

#[async_trait]
impl Tool for SearchFiles {
    fn name(&self) -> &str {
        "search_files"
    }

    fn description(&self) -> &str {
        "Find where something is in the workspace, instead of reading files one at a time. \
`target: \"content\"` matches `pattern` as a regular expression against one line at a time and \
answers `path:line:content`; `file_glob` narrows to file names, `context` adds lines either side, \
and `output_mode` picks `content`, `files_only` or `count`. `target: \"files\"` matches file names \
(a glob like `*.rs`, or a plain substring) and answers one path per line, newest first with \
`order: \"modified\"`. `.git`, `node_modules`, `target` and virtualenvs are not walked. Stops at \
`limit` matches and says so; `offset` pages through a wide search."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regular expression matched against one line at a time (target `content`), or a file-name glob / substring (target `files`)"
                },
                "path": {
                    "type": "string",
                    "description": "Directory to walk, relative to the workspace (default `.`)"
                },
                "target": {
                    "type": "string",
                    "enum": ["content", "files"],
                    "description": "`content` searches inside files (default); `files` searches file names"
                },
                "file_glob": {
                    "type": "string",
                    "description": "Only files whose name matches this glob, e.g. `*.rs` (target `content`)"
                },
                "context": {
                    "type": "integer",
                    "description": "Lines before and after each match (0-20, default 0)"
                },
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_only", "count"],
                    "description": "`content` prints matching lines, `files_only` one path per file, `count` a per-file histogram"
                },
                "limit": {
                    "type": "integer",
                    "description": "Stop after this many matches (default 50) or files (default 100)"
                },
                "offset": {
                    "type": "integer",
                    "description": "Skip this many matches first, to page through a wide result"
                },
                "order": {
                    "type": "string",
                    "enum": ["discovery", "modified"],
                    "description": "Walk order (default) or newest-modified first (target `files`)"
                }
            },
            "required": ["pattern"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let pattern = args["pattern"].as_str().unwrap_or("?");
        let where_ = args["path"].as_str().unwrap_or(".");
        if args["target"].as_str() == Some("files") {
            return format!("search for files named {pattern} in {where_}");
        }
        format!("search {where_} for {pattern}")
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let query = Query::from_args(&args)?;
        let start = confine(&self.root, &query.path)?;
        if !start.is_dir() {
            return Err(ToolError::Failed(format!(
                "{}: not a directory",
                query.path
            )));
        }
        // The walk is blocking work over the filesystem, and the cap above is what keeps it
        // short; doing it off the runtime keeps one slow search from stalling a run's stream.
        let root = self.root.clone();
        let max_bytes = self.max_bytes;
        tokio::task::spawn_blocking(move || run(&root, &start, &query, max_bytes, MAX_ENTRIES))
            .await
            .map_err(|e| ToolError::Failed(format!("search panicked: {e}")))?
    }
}

/// How much NFA a supplied pattern may compile (`#427`). A megabyte is far past any pattern a
/// search needs and far short of what a pathological one would build.
const NFA_SIZE_LIMIT: usize = 1 << 20;

fn run(
    root: &Path,
    start: &Path,
    query: &Query,
    max_bytes: usize,
    max_entries: usize,
) -> Result<String, ToolError> {
    let matcher = match query.target {
        Target::Content => Some(
            // `#427`: a pattern is model-supplied and its NFA is not bounded by anything else, so
            // compiling `(a|b|c|…){1,1000}` could cost whatever it liked before the first file was
            // read. One megabyte of NFA refuses the monstrosity and leaves every real pattern
            // (a grep, a symbol, a line shape) untouched.
            regex_automata::meta::Regex::builder()
                .configure(
                    regex_automata::meta::Config::new()
                        .nfa_size_limit(Some(NFA_SIZE_LIMIT))
                        .dfa_size_limit(Some(NFA_SIZE_LIMIT)),
                )
                .build(&query.pattern)
                .map_err(|e| ToolError::InvalidArgs(format!("`pattern` is not a regex: {e}")))?,
        ),
        Target::Files => None,
    };
    let (mut files, truncated) = walk(start, root, query.order, max_entries)?;
    if query.order == Order::Modified {
        files.sort_by(|a, b| b.modified.cmp(&a.modified).then(a.shown.cmp(&b.shown)));
    }

    match query.target {
        Target::Files => Ok(list_files(files, query, truncated, max_bytes, max_entries)),
        Target::Content => Ok(search_content(
            files,
            matcher.as_ref().expect("a content search has a matcher"),
            query,
            max_bytes,
            truncated,
            max_entries,
        )),
    }
}

/// Every regular file under `start`, skipping the ignored directories, not following symlinks.
///
/// Symlinks are skipped rather than resolved: `confine` already refuses a path that leaves the
/// workspace, but a walk that follows links can still leave and come back, and "the search says
/// the file is in the workspace" is worth keeping simple.
fn walk(
    start: &Path,
    root: &Path,
    order: Order,
    max_entries: usize,
) -> Result<(Vec<Found>, bool), ToolError> {
    let mut out: Vec<Found> = Vec::new();
    let mut stack = vec![start.to_path_buf()];
    let mut looked = 0usize;
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // An unreadable directory is not an error the caller can act on: it is walked past,
            // the way `rg` walks past it.
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            looked += 1;
            if looked > max_entries {
                out.sort_by(|a, b| a.shown.cmp(&b.shown));
                return Ok((out, true));
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) {
                    stack.push(path);
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let shown = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string();
            let modified = if order == Order::Modified {
                entry.metadata().ok().and_then(|m| m.modified().ok())
            } else {
                None
            };
            out.push(Found {
                path,
                shown,
                modified,
            });
        }
    }
    out.sort_by(|a, b| a.shown.cmp(&b.shown));
    Ok((out, false))
}

/// How many bytes of a page are the caller's to spend, once the sentences that explain a cut are
/// reserved.
///
/// `#1694`: the floor is a floor on what a page *shows*, not a licence to spend the whole budget
/// and then append the notice that explains the cut on top of it. `#1781`/`#1782`: the room was
/// computed from the budget alone, so a 150-byte cap left 64 bytes for the page and then added
/// ~140 bytes of notices after it — an answer at ~200 bytes that the registry cut mid-sentence.
/// The notices a page cannot do without are measured first and subtracted here; the ones it can
/// drop are added afterwards only while they fit ([`with_notices`]).
fn page_room(max_bytes: usize, essential: &[String]) -> usize {
    let reserved: usize = essential.iter().map(|notice| notice.len() + 1).sum();
    let left = max_bytes.saturating_sub(reserved);
    if essential.is_empty() {
        // Nothing is reserved: a page that fits keeps all of `max_bytes`.
        left.max(MIN_ROOM.min(max_bytes))
    } else {
        left.max(1)
    }
}

/// Append the notices that still fit, in the order they were written.
///
/// A line the budget cannot carry is dropped rather than written on top of the page: the cap
/// sentence comes first in every caller's list because it is the one that explains the cut.
fn with_notices(mut page: String, notices: Vec<String>, max_bytes: usize) -> String {
    for notice in notices {
        if page.len() + notice.len() + 1 > max_bytes {
            continue;
        }
        page.push('\n');
        page.push_str(&notice);
    }
    page
}

/// What every capped page says, in one place so both targets say it the same way (`#1369`,
/// `#1531`).
fn cap_notice(max_bytes: usize) -> String {
    format!("[output reached the {max_bytes}-byte cap — narrow the pattern, or page with `offset`]")
}

/// Why a walk stopped before it was done (`#1532`).
fn stopped_notice(entry_cap: usize) -> String {
    format!("[search stopped after {entry_cap} entries — narrow `path`]")
}

/// A path that does not fit the room, cut on a character boundary and marked, so the answer stays
/// inside its budget without handing back half a name that looks whole (`#1781`).
fn clip_path(path: &str, room: usize) -> String {
    if path.len() <= room {
        return path.to_string();
    }
    let mark = "…";
    let mut cut = room.saturating_sub(mark.len());
    while cut > 0 && !path.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{mark}", &path[..cut])
}

/// A block that does not fit the room, cut on a character boundary and marked, so nothing the
/// caller reads looks like a whole line the file does not have (`#1532`). The flag says it had to
/// cut, which is also a page that reached its cap.
fn fit(block: &str, room: usize) -> (String, bool) {
    if block.len() <= room {
        return (block.to_string(), false);
    }
    let mark = "…\n";
    let mut cut = room.saturating_sub(mark.len());
    while cut > 0 && !block.is_char_boundary(cut) {
        cut -= 1;
    }
    (format!("{}{mark}", &block[..cut]), true)
}

fn list_files(
    files: Vec<Found>,
    query: &Query,
    truncated: bool,
    max_bytes: usize,
    entry_cap: usize,
) -> String {
    let wanted: Vec<&Found> = files
        .iter()
        .filter(|f| {
            let name = f.path.file_name().unwrap_or_default().to_string_lossy();
            name_matches(&query.pattern, &name)
        })
        .collect();
    let total = wanted.len();
    let page: Vec<&Found> = wanted
        .into_iter()
        .skip(query.offset)
        .take(query.limit)
        .collect();
    if page.is_empty() {
        let mut said = format!(
            "no file name matches `{}` under {}",
            query.pattern,
            if query.path.is_empty() {
                "."
            } else {
                &query.path
            }
        );
        if truncated {
            said.push_str(&format!("\n{}", stopped_notice(entry_cap)));
        }
        return said;
    }
    // `#1531`: this branch never received `max_bytes`, so a wide listing grew past the cap and the
    // registry cut it mid-path with `[output truncated]` — a page nobody can paste from. Stop on a
    // whole path and name the cap, the way the content branch does.
    //
    // `#1781`: the cap sentence is paid for before a path is measured, so the page and the line
    // that explains it cannot together exceed the budget; the file counter is added afterwards
    // only if it fits.
    //
    // The counter that says where the page ended in the tree is what makes the next page
    // reachable, so it is reserved beside the cap sentence, measured at its widest — every path the
    // page could hold. Without it a capped listing names the cap and forgets how much is left.
    let widest_counter = format!(
        "[{} of {total} files — raise `limit` or narrow the pattern]",
        query.offset + page.len()
    );
    let mut essential: Vec<String> = vec![cap_notice(max_bytes), widest_counter];
    if truncated {
        essential.push(stopped_notice(entry_cap));
    }
    let room = page_room(max_bytes, &essential);
    let mut out: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut capped = false;
    for f in &page {
        let cost = f.shown.len() + 1; // the newline that joins it to the next
                                      // A path is the answer, so the first one is kept whatever it costs — clipped and marked
                                      // when it alone is over the room, so the page still fits (`#1781`).
        if out.is_empty() {
            capped |= cost > room;
            let line = clip_path(&f.shown, room.saturating_sub(1));
            used += line.len() + 1;
            out.push(line);
            continue;
        }
        if used + cost > room {
            capped = true;
            break;
        }
        used += cost;
        out.push(f.shown.clone());
    }
    let shown = out.len();
    let mut optional: Vec<String> = Vec::new();
    if capped {
        optional.push(cap_notice(max_bytes));
    }
    if total > query.offset + shown {
        optional.push(format!(
            "[{} of {total} files — raise `limit` or narrow the pattern]",
            query.offset + shown
        ));
    }
    if truncated {
        optional.push(stopped_notice(entry_cap));
    }
    with_notices(out.join("\n"), optional, max_bytes)
}

fn search_content(
    files: Vec<Found>,
    matcher: &regex_automata::meta::Regex,
    query: &Query,
    max_bytes: usize,
    truncated: bool,
    entry_cap: usize,
) -> String {
    // The registry would cut a long answer mid-line and say `[output truncated]`. Stopping here
    // instead keeps the answer a set of whole matches and says which cap it hit, which is the
    // difference between a page someone can use and a page someone has to re-run.
    //
    // `#1782`: the cap sentence is part of the answer, so it comes out of the budget before the
    // first match is measured. The rest — "more may remain", the skip counts — are added after
    // the walk, and only while they fit, instead of being appended on top of a full page.
    let mut essential: Vec<String> = vec![cap_notice(max_bytes)];
    if truncated {
        essential.push(stopped_notice(entry_cap));
    }
    let room = page_room(max_bytes, &essential);
    let mut out = String::new();
    let mut capped = false;
    // Set when a match was seen that the page did not print, which is the only thing that makes
    // "more may remain" a fact rather than a guess (`#1532`).
    let mut more = false;
    let mut matches_seen = 0usize; // counted before `offset`, so paging is stable
    let mut printed = 0usize;
    let mut skipped_big = 0usize;
    let mut binary = 0usize;
    // `count` and `files_only` print one line per file, so they page by file, not by match.
    let per_file = query.mode != Mode::Content;
    let mut files_printed = 0usize;

    'files: for file in files {
        if let Some(glob) = &query.file_glob {
            let name = file.path.file_name().unwrap_or_default().to_string_lossy();
            if !glob_matches(glob, &name) {
                continue;
            }
        }
        let Ok(meta) = std::fs::metadata(&file.path) else {
            continue;
        };
        if meta.len() > MAX_FILE_BYTES {
            skipped_big += 1;
            continue;
        }
        let Ok(bytes) = std::fs::read(&file.path) else {
            continue;
        };
        let head = &bytes[..bytes.len().min(SNIFF_BYTES)];
        if head.contains(&0u8) {
            binary += 1;
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let hits: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| matcher.is_match(line.as_bytes()))
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() {
            continue;
        }
        if per_file {
            // Page by file, not by match: `hits.len()` has nothing to do with which file
            // page the caller is on. The match counter is for `content` mode only.
            //
            // `#1369`: one line per file is still a line the registry can cut in half. This branch
            // had no budget check at all, so `files_only`/`count` with a large `limit` grew past
            // `max_bytes` and the answer came back truncated mid-path instead of stopping here and
            // naming the cap.
            if files_printed >= query.offset + query.limit {
                // A file that matches and is not printed is proof the rest is worth asking for.
                // `#1532`: the old code also broke here the instant the page filled, so an exact
                // `limit` claimed "more may remain" over a tree it had finished walking.
                more = true;
                break 'files;
            }
            files_printed += 1;
            if files_printed > query.offset {
                let line = match query.mode {
                    Mode::FilesOnly => format!("{}\n", file.shown),
                    Mode::Count => format!("{}:{}\n", file.shown, hits.len()),
                    Mode::Content => String::new(),
                };
                // `#1532`: measured, and the first line is kept whatever it costs — a budget
                // smaller than one path still answers with a path.
                if !out.is_empty() && out.len() + line.len() > room {
                    capped = true;
                    break 'files;
                }
                let (line, clipped) = fit(&line, room);
                capped |= clipped;
                out.push_str(&line);
                printed += 1;
            }
            continue;
        }
        for i in &hits {
            matches_seen += 1;
            if matches_seen <= query.offset {
                continue;
            }
            if printed >= query.limit {
                // One match past the page is enough to know more remain; the rest of the walk is
                // spent for nothing.
                more = true;
                break 'files;
            }
            let mut block = String::new();
            if query.context > 0 {
                if !out.is_empty() {
                    block.push_str("--\n");
                }
                let from = i.saturating_sub(query.context);
                let to = (i + query.context).min(lines.len().saturating_sub(1));
                for (j, line) in lines.iter().enumerate().take(to + 1).skip(from) {
                    let sep = if j == *i { ':' } else { '-' };
                    block.push_str(&format!("{}{sep}{}{sep}{}\n", file.shown, j + 1, line));
                }
            } else {
                block.push_str(&format!("{}:{}:{}\n", file.shown, i + 1, lines[*i]));
            }
            // `#1532`: the check compared the page so far against the budget *before* the next
            // line existed, so the smallest caps stopped on the first hit with nothing printed,
            // and one long line went in whole for the registry to cut. Measure the block, keep
            // the first one even when it alone is over the room, and clip it so nothing is cut
            // behind this tool's back.
            if !out.is_empty() && out.len() + block.len() > room {
                capped = true;
                break 'files;
            }
            let (block, clipped) = fit(&block, room);
            capped |= clipped;
            out.push_str(&block);
            printed += 1;
        }
    }

    let mut tail: Vec<String> = Vec::new();
    // The cap sentence first: it is the line the budget was measured for, and the one that explains
    // every other notice below (`#1782`).
    if capped {
        tail.push(cap_notice(max_bytes));
    }
    if truncated {
        tail.push(stopped_notice(entry_cap));
    }
    if printed == 0 && !capped {
        let mut said = format!(
            "no match for `{}` under {}",
            query.pattern,
            if query.path.is_empty() {
                "."
            } else {
                &query.path
            }
        );
        if let Some(glob) = &query.file_glob {
            said.push_str(&format!(" in files named {glob}"));
        }
        if skipped_big > 0 || binary > 0 {
            said.push_str(&format!(
                " ({} file(s) over {} KiB and {binary} binary skipped)",
                skipped_big,
                MAX_FILE_BYTES / 1024
            ));
        }
        if truncated {
            said.push_str(&format!("\n{}", stopped_notice(entry_cap)));
        }
        return said;
    }
    if more {
        tail.push(format!(
            "[stopped at {} matches — more may remain; raise `limit` or narrow the pattern]",
            query.limit
        ));
    }
    if skipped_big > 0 {
        tail.push(format!(
            "[{skipped_big} file(s) over {} KiB skipped]",
            MAX_FILE_BYTES / 1024
        ));
    }
    if binary > 0 {
        tail.push(format!("[{binary} binary file(s) skipped]"));
    }
    let body = out.trim_end().to_string();
    with_notices(body, tail, max_bytes)
}

/// `*` and `?` against one file name, plus the substring reading a pattern without either gets.
fn name_matches(pattern: &str, name: &str) -> bool {
    if pattern.contains(['*', '?']) {
        glob_matches(pattern, name)
    } else {
        name.contains(pattern)
    }
}

fn glob_matches(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    // Iterative backtracking on `*`, so `*.tar.gz` and `a*b*c` work without a dependency.
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> tempdir_lite::Dir {
        let dir = tempdir_lite::Dir::new();
        for (path, body) in files {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
        dir
    }

    async fn search(dir: &tempdir_lite::Dir, args: Value) -> String {
        SearchFiles::new(dir.path().to_path_buf(), 60_000)
            .call(args)
            .await
            .unwrap()
    }

    /// `#427`: a supplied pattern is compiled before a single file is read, and the size of the
    /// machine it builds was bounded by nothing. A repetition over a wide union is a few hundred
    /// bytes of text and tens of megabytes of NFA, which is the shape that costs whatever it likes.
    #[tokio::test]
    async fn a_pattern_whose_nfa_is_too_large_is_refused() {
        let dir = tree(&[("a.txt", "hello\n")]);
        // A bounded repetition over any-byte, from a 12-character pattern: 2 000 copies of the
        // state is past a megabyte and under the library's own 10 MB default, so this tests the
        // cap and not the default. A union of literals was deduplicated away by the compiler.
        let pattern = "(?s).{1,2000}".to_string();
        let err = SearchFiles::new(dir.path().to_path_buf(), 60_000)
            .call(serde_json::json!({"pattern": pattern}))
            .await
            .expect_err("the NFA cap refuses it");
        let message = err.to_string();
        assert!(
            message.contains("not a regex"),
            "it is reported as the bad argument it is: {message}"
        );
    }

    #[tokio::test]
    async fn a_pattern_is_found_with_its_line_and_a_glob_narrows_it() {
        let dir = tree(&[
            ("a.rs", "fn main() {}\nlet needle = 1;\n"),
            ("b.md", "the needle is here too\n"),
            ("sub/c.rs", "// needle in a subdirectory\n"),
        ]);
        let all = search(&dir, json!({"pattern": "needle"})).await;
        assert!(all.contains("a.rs:2:let needle = 1;"), "{all}");
        assert!(all.contains("b.md:1:the needle is here too"), "{all}");
        assert!(
            all.contains(&format!("sub{}c.rs:1", std::path::MAIN_SEPARATOR)),
            "{all}"
        );

        let narrow = search(&dir, json!({"pattern": "needle", "file_glob": "*.rs"})).await;
        assert!(!narrow.contains("b.md"), "{narrow}");
        assert!(narrow.contains("a.rs:2"), "{narrow}");
        assert!(narrow.contains("c.rs:1"), "{narrow}");
    }

    /// `#1369`: `files_only` and `count` print one line per file, and that branch never looked at
    /// the byte budget — the answer grew until the registry cut it mid-path against
    /// `[output truncated]`. A page has to stop on a whole line and say which cap it hit.
    #[tokio::test]
    async fn a_files_only_page_stops_at_the_byte_cap_instead_of_being_cut() {
        let dir = tempdir_lite::Dir::new();
        for i in 0..40 {
            let name = format!("needle-{i:02}-in-a-name-long-enough-to-fill-a-whole-line.rs");
            std::fs::write(dir.path().join(name), "needle\n").unwrap();
        }
        let out = SearchFiles::new(dir.path().to_path_buf(), 400)
            .call(json!({"pattern": "needle", "output_mode": "files_only", "limit": 5000}))
            .await
            .unwrap();
        assert!(
            out.contains("output reached the 400-byte cap"),
            "the cap is reported rather than hit behind the caller's back: {out}"
        );
        assert!(
            !out.contains("output truncated"),
            "no line is cut in half: {out}"
        );
        assert!(
            out.len() <= 400,
            "the page stays inside the budget it was given: {} bytes, {out}",
            out.len()
        );
        // `count` pages by file too, and had the same hole.
        let counted = SearchFiles::new(dir.path().to_path_buf(), 400)
            .call(json!({"pattern": "needle", "output_mode": "count", "limit": 5000}))
            .await
            .unwrap();
        assert!(
            counted.contains("output reached the 400-byte cap"),
            "{counted}"
        );
    }

    #[tokio::test]
    async fn the_ignored_directories_are_not_walked_and_the_workspace_is_the_fence() {
        let dir = tree(&[
            ("src/a.rs", "needle\n"),
            ("target/debug/junk.rs", "needle\n"),
            ("node_modules/pkg/index.js", "needle\n"),
        ]);
        let found = search(&dir, json!({"pattern": "needle"})).await;
        assert!(found.contains("a.rs:1"), "{found}");
        assert!(!found.contains("target"), "{found}");
        assert!(!found.contains("node_modules"), "{found}");

        let outside = SearchFiles::new(dir.path().to_path_buf(), 60_000)
            .call(json!({"pattern": "needle", "path": "../.."}))
            .await;
        assert!(outside.is_err(), "a path above the workspace is refused");
    }

    #[tokio::test]
    async fn a_limit_is_reported_rather_than_silently_short() {
        let body: String = (1..=80).map(|i| format!("needle {i}\n")).collect();
        let dir = tree(&[("big.txt", &body)]);
        let page = search(&dir, json!({"pattern": "needle", "limit": 5})).await;
        assert_eq!(page.matches("needle ").count(), 5, "{page}");
        assert!(page.contains("stopped at 5 matches"), "{page}");

        let next = search(&dir, json!({"pattern": "needle", "limit": 5, "offset": 5})).await;
        assert!(next.starts_with("big.txt:6:needle 6"), "{next}");
    }

    #[tokio::test]
    async fn context_lines_come_with_the_match_and_are_not_confused_with_it() {
        let dir = tree(&[("a.txt", "one\ntwo\nneedle\nfour\nfive\n")]);
        let with = search(&dir, json!({"pattern": "needle", "context": 1})).await;
        assert!(with.contains("a.txt-2-two"), "{with}");
        assert!(with.contains("a.txt:3:needle"), "{with}");
        assert!(with.contains("a.txt-4-four"), "{with}");
        assert!(!with.contains("one"), "{with}");
    }

    #[tokio::test]
    async fn files_are_found_by_name_and_count_says_how_many_times() {
        let dir = tree(&[
            ("a.rs", "needle\nneedle\n"),
            ("b.rs", "needle\n"),
            ("c.md", "nothing\n"),
        ]);
        let names = search(&dir, json!({"target": "files", "pattern": "*.rs"})).await;
        assert_eq!(
            names.lines().filter(|l| l.ends_with(".rs")).count(),
            2,
            "{names}"
        );
        assert!(!names.contains("c.md"), "{names}");

        let histogram = search(&dir, json!({"pattern": "needle", "output_mode": "count"})).await;
        assert!(histogram.contains("a.rs:2"), "{histogram}");
        assert!(histogram.contains("b.rs:1"), "{histogram}");
        assert!(!histogram.contains("c.md"), "{histogram}");

        let only = search(
            &dir,
            json!({"pattern": "needle", "output_mode": "files_only"}),
        )
        .await;
        assert_eq!(
            only.lines().filter(|l| l.ends_with(".rs")).count(),
            2,
            "{only}"
        );
    }

    #[tokio::test]
    async fn a_pattern_that_is_not_a_regex_is_refused_by_name_and_nothing_is_walked() {
        let dir = tree(&[("a.txt", "x\n")]);
        let err = SearchFiles::new(dir.path().to_path_buf(), 60_000)
            .call(json!({"pattern": "a(b"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a regex"), "{err}");
    }

    #[tokio::test]
    async fn binary_files_are_skipped_and_said_to_be() {
        let dir = tree(&[("a.txt", "needle\n")]);
        std::fs::write(dir.path().join("blob.bin"), b"needle\x00\x01\x02").unwrap();
        let found = search(&dir, json!({"pattern": "needle"})).await;
        assert!(found.contains("a.txt:1"), "{found}");
        assert!(!found.contains("blob.bin"), "{found}");
    }

    /// #337: these tests share a process and a clock. Two directories made in the same tick must
    /// still be two directories, or one test's `Drop` deletes the tree another is searching.
    #[test]
    fn two_directories_made_together_are_two_directories() {
        let dirs: Vec<tempdir_lite::Dir> = (0..200).map(|_| tempdir_lite::Dir::new()).collect();
        let mut seen: Vec<&std::path::Path> = dirs.iter().map(|d| d.path()).collect();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 200, "every path is its own");
        for d in &dirs {
            assert!(
                d.path().is_dir(),
                "and every one is there: {}",
                d.path().display()
            );
        }
    }
    #[test]
    fn a_glob_matches_a_name_the_way_a_person_writes_it() {
        assert!(glob_matches("*.rs", "main.rs"));
        assert!(glob_matches("m?in.rs", "main.rs"));
        assert!(glob_matches("*.tar.gz", "a.tar.gz"));
        assert!(!glob_matches("*.rs", "main.rss"));
        assert!(!glob_matches("a*b*c", "abcx"));
        // A pattern with no glob characters is a substring, and the case is the caller's.
        assert!(!name_matches("cargo", "Cargo.toml"));
        assert!(name_matches("Cargo", "Cargo.toml"));
    }

    /// `#782`: a tree bigger than the entry cap still gets walked only so far, and the answer
    /// says so instead of passing as a complete listing.
    #[test]
    fn a_walk_stopped_by_the_entry_cap_says_so() {
        let dir = tree(&[
            ("a.txt", "needle\n"),
            ("b.txt", "needle\n"),
            ("c.txt", "needle\n"),
        ]);
        let query = Query {
            pattern: "needle".into(),
            path: ".".into(),
            target: Target::Content,
            file_glob: None,
            context: 0,
            mode: Mode::Content,
            limit: 50,
            offset: 0,
            order: Order::Discovery,
        };
        let out = run(dir.path(), dir.path(), &query, 60_000, 2).unwrap();
        assert!(
            out.contains("stopped after 2 entries"),
            "content mode says so: {out}"
        );

        let files_only = Query {
            mode: Mode::FilesOnly,
            ..query
        };
        let out = run(dir.path(), dir.path(), &files_only, 60_000, 2).unwrap();
        assert!(
            out.contains("stopped after 2 entries"),
            "files_only mode says so: {out}"
        );

        let names = Query {
            target: Target::Files,
            mode: Mode::FilesOnly,
            ..files_only
        };
        let out = run(dir.path(), dir.path(), &names, 60_000, 2).unwrap();
        assert!(
            out.contains("stopped after 2 entries"),
            "the files target says so: {out}"
        );
    }

    /// `#782`: when the walk is truncated before it reaches the end, a search that found nothing
    /// in the part it saw must not read as "no match anywhere in the tree".
    #[test]
    fn a_truncated_walk_that_found_nothing_still_says_it_stopped_early() {
        let dir = tree(&[
            ("a.txt", "needle\n"),
            ("b.txt", "needle\n"),
            ("c.txt", "needle\n"),
        ]);
        let query = Query {
            pattern: "absent".into(),
            path: ".".into(),
            target: Target::Content,
            file_glob: None,
            context: 0,
            mode: Mode::FilesOnly,
            limit: 50,
            offset: 0,
            order: Order::Discovery,
        };
        let out = run(dir.path(), dir.path(), &query, 60_000, 1).unwrap();
        assert!(out.contains("no match"), "{out}");
        assert!(
            out.contains("stopped after 1 entries"),
            "the cap is named too: {out}"
        );
    }

    /// `#783`: per-file modes page by file. Three one-hit files, paged one at a time, must each
    /// be listed exactly once — the old code compared a match counter against a file offset and
    /// skipped the middle file on every page.
    #[tokio::test]
    async fn files_only_pages_one_file_at_a_time_without_skipping() {
        let dir = tree(&[
            ("a.md", "needle\n"),
            ("b.md", "needle\n"),
            ("c.md", "needle\n"),
        ]);
        let mut seen = Vec::new();
        for offset in 0..3 {
            let out = search(
                &dir,
                json!({"pattern": "needle", "output_mode": "files_only", "offset": offset, "limit": 1}),
            )
            .await;
            assert!(!out.is_empty(), "page {offset} is not empty: {out}");
            seen.push(out.lines().next().unwrap_or_default().to_string());
        }
        assert_eq!(
            seen,
            ["a.md", "b.md", "c.md"],
            "every file exactly once, in order"
        );
    }

    /// `#783`: the "stopped at N" tail and the "no match" line were both gated on state only
    /// content mode maintained, so per-file modes paged silently into the void.
    #[tokio::test]
    async fn files_only_says_when_it_stopped_and_when_there_was_nothing() {
        let dir = tree(&[
            ("a.md", "needle\n"),
            ("b.md", "needle\n"),
            ("c.md", "needle\n"),
        ]);
        let stopped = search(
            &dir,
            json!({"pattern": "needle", "output_mode": "files_only", "limit": 2}),
        )
        .await;
        assert!(
            stopped.contains("a.md") && stopped.contains("b.md"),
            "{stopped}"
        );
        assert!(
            stopped.contains("stopped at 2"),
            "the cap is reported: {stopped}"
        );

        let counted = search(
            &dir,
            json!({"pattern": "needle", "output_mode": "count", "limit": 2}),
        )
        .await;
        assert!(
            counted.contains("stopped at 2"),
            "count mode reports it too: {counted}"
        );

        let none = search(
            &dir,
            json!({"pattern": "absent", "output_mode": "files_only"}),
        )
        .await;
        assert!(
            none.contains("no match"),
            "an empty files_only search says so: {none}"
        );
        let none = search(&dir, json!({"pattern": "absent", "output_mode": "count"})).await;
        assert!(
            none.contains("no match"),
            "an empty count search says so: {none}"
        );
    }

    /// `#1531`: `target: "files"` never received the byte budget — `max_bytes` stopped at the
    /// content branch — so a wide listing came back cut mid-path by the registry's own
    /// `truncate`, with no line naming the cap it hit.
    #[tokio::test]
    async fn a_files_listing_stops_at_the_byte_cap_on_a_whole_path() {
        let dir = tempdir_lite::Dir::new();
        for i in 0..400 {
            let name = format!("needle-{i:03}-in-a-name-long-enough-to-fill-a-whole-line.rs");
            std::fs::write(dir.path().join(name), "x\n").unwrap();
        }
        let out = SearchFiles::new(dir.path().to_path_buf(), 2_000)
            .call(json!({"target": "files", "pattern": "*", "limit": 5000}))
            .await
            .unwrap();
        assert!(
            out.contains("output reached the 2000-byte cap"),
            "the cap is named: {out}"
        );
        assert!(!out.contains("output truncated"), "no path is cut: {out}");
        assert!(out.len() <= 2_000, "{} bytes: {out}", out.len());
        for line in out.lines().filter(|l| l.ends_with(".rs")) {
            assert!(
                dir.path().join(line).is_file(),
                "every line is a whole path: {line}"
            );
        }
        assert!(out.contains("of 400 files"), "the rest is counted: {out}");
    }

    /// `#1532`: the budget was tested before the next block was formatted, against
    /// `max_bytes - 256`. At `max_bytes <= 256` that is zero, so a tree full of hits answered
    /// with a cap notice and no match at all; and one match longer than the whole budget went in
    /// whole and was cut mid-line by the registry instead.
    #[tokio::test]
    async fn a_small_budget_still_shows_a_match_and_a_long_line_is_clipped() {
        let dir = tree(&[("a.txt", "needle one\nneedle two\n")]);
        let tiny = SearchFiles::new(dir.path().to_path_buf(), 200)
            .call(json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert!(tiny.contains("needle"), "a hit at 200 bytes: {tiny:?}");
        assert!(tiny.len() <= 200, "{} bytes: {tiny:?}", tiny.len());

        let long = format!("needle {}\n", "x".repeat(4_000));
        let dir = tree(&[("big.txt", &long)]);
        let out = SearchFiles::new(dir.path().to_path_buf(), 1_000)
            .call(json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert!(!out.contains("output truncated"), "{out}");
        assert!(out.len() <= 1_000, "{} bytes: {out}", out.len());
        assert!(out.contains("needle"), "the match is still named: {out}");
        assert!(out.contains("1000-byte cap"), "and the cap is said: {out}");
    }

    /// `#1781`: `target: "files"` kept the first path whatever it cost and appended its footer
    /// notices after the page had spent the room, so a 150-byte cap answered at ~200 bytes and an
    /// oversized first path came back whole. The cap sentence is reserved now and a path that does
    /// not fit is cut and marked.
    #[tokio::test]
    async fn a_file_listing_fits_its_cap_with_its_notices() {
        let names: Vec<String> = (0..6)
            .map(|i| format!("component-{i}-a-rather-long-file-name.txt"))
            .collect();
        let tree_files: Vec<(&str, &str)> =
            names.iter().map(|name| (name.as_str(), "x\n")).collect();
        let dir = tree(&tree_files);
        let out = SearchFiles::new(dir.path().to_path_buf(), 150)
            .call(json!({"pattern": "component", "target": "files"}))
            .await
            .unwrap();
        assert!(
            out.len() <= 150,
            "{} bytes for a 150-byte listing: {out:?}",
            out.len()
        );
        assert!(
            out.contains("150-byte cap"),
            "the cut is named, not left to the registry: {out:?}"
        );

        let long = format!("{}.txt", "n".repeat(200));
        let dir = tree(&[(long.as_str(), "x\n")]);
        let out = SearchFiles::new(dir.path().to_path_buf(), 150)
            .call(json!({"pattern": "nnnn", "target": "files"}))
            .await
            .unwrap();
        assert!(
            out.len() <= 150,
            "{} bytes for one oversized path: {out:?}",
            out.len()
        );
        assert!(
            out.contains('…'),
            "the path is cut and marked rather than returned whole: {out:?}"
        );
    }

    /// `#1782`: `search_content` budgeted the page with `page_room` and then appended the notices
    /// that say what was cut on top of it — a 150-byte cap answered at ~229 bytes. The cap sentence
    /// is reserved before the first match is measured; the rest are added only while they fit.
    #[tokio::test]
    async fn a_content_page_and_its_notices_fit_the_cap() {
        let bin = "0binary.bin";
        let big = "1big.txt";
        let body = format!("{}{}", "x".repeat(2 * 1024 * 1024 + 1), "\n");
        let dir = tree(&[
            (bin, "needle\0\0\0\n"),
            (big, body.as_str()),
            ("2a.txt", "needle one\nneedle two\nneedle three\n"),
        ]);
        let out = SearchFiles::new(dir.path().to_path_buf(), 150)
            .call(json!({"pattern": "needle", "limit": 1}))
            .await
            .unwrap();
        assert!(
            out.len() <= 150,
            "{} bytes for a 150-byte page: {out:?}",
            out.len()
        );
        assert!(out.contains("needle"), "the match is still shown: {out:?}");
        assert!(
            out.contains("more may remain"),
            "the page says why it stopped: {out:?}"
        );
    }

    /// `#1694`: `MIN_ROOM` is a floor on what a page shows, not a licence to spend the whole budget
    /// and then add the notice that explains the cut on top of it. Below `MIN_ROOM + 256` the floor
    /// was the entire budget, so the page plus `cap_notice` went over it and the registry cut the
    /// notice off the end — the caller got a truncated sentence where the cap should be named.
    #[tokio::test]
    async fn a_budget_under_the_reserve_still_holds_its_cap_notice() {
        let dir = tree(&[(
            "a.txt",
            "needle one\nneedle two\nneedle three\nneedle four\n",
        )]);
        let out = SearchFiles::new(dir.path().to_path_buf(), 120)
            .call(json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert!(out.contains("needle"), "a match is still shown: {out:?}");
        assert!(
            out.contains("120-byte cap"),
            "the notice that says what was cut is whole: {out:?}"
        );
        assert!(
            out.len() <= 120,
            "{} bytes for a 120-byte budget: {out:?}",
            out.len()
        );
    }
}

#[cfg(test)]
mod tempdir_lite {
    //! A directory that deletes itself, without pulling a dev-dependency in for it.
    //!
    //! The name used to be the clock alone (`as_nanos() ^ (pid << 32)`), and that is not a source of
    //! uniqueness: cargo runs these tests as parallel threads of **one** process, so two of them
    //! calling `new()` inside the same clock tick got the *same* directory — and the first `Drop`
    //! then deleted it from under the second, which saw an empty tree and failed with "no match for
    //! `needle` under .". It happened on a CI runner with a coarse clock (`msrv` on #337) where it
    //! reads as a search bug. A counter makes the name unique per call, which no clock can promise.
    pub struct Dir(std::path::PathBuf);

    impl Dir {
        pub fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut path = std::env::temp_dir();
            let tag: u64 = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
                ^ (std::process::id() as u64) << 32;
            path.push(format!("eclipse-search-{tag:x}-{seq}"));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
