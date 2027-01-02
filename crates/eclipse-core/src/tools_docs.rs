//! `#1729`: the `docs` tool — Eclipse's own manual and source, answered with a citation.
//!
//! `docs/TODO.md` kept this as the last roadmap ask with a shape decision attached, and the
//! decision (`#1729`, D1) is that it is a **tool**, not a skill index. The reason is the issue's own
//! done-when: an index is prose about prose, so nothing can check it, and the first sentence it gets
//! wrong stays wrong until a person notices. A tool can do the one thing the index cannot —
//! **resolve a citation and refuse to serve a claim the line it names does not support**.
//!
//! Three actions, one contract:
//!
//! - `search` — the lines that carry the question's words, each printed as `path:line` with the
//!   heading it sits under. This is what a model answers *from*.
//! - `check` — a list of `path:line` citations, with the words the answer relies on. A line that
//!   does not hold them is flagged, not served: the summary names how many do not hold, and each
//!   row says where the words actually are.
//! - `index` — what this install can answer from at all, so a zero-hit search is a fact about the
//!   install rather than a mystery.
//!
//! **What `check` does not do.** It checks the *citation*, not the inference: a quote that holds at
//! its line is a sentence the tree does not contradict, which is not the same claim as "the
//! mechanism is as the answer describes it". Saying otherwise would be the mistake `#1710` names —
//! describing a policy as though it were an enforcement. The judgement stays with the reader; what
//! this tool removes is the citation that was invented.
//!
//! **Two halves, from two places.** The prose is whatever this install ships: `<config>/docs/`
//! (`configuration.txt` today, and the markdown when a build or a person puts it there) plus the
//! recorded checkout's `docs/`. The source is `crates/**/*.rs` under the checkout `install.json`
//! records — a release install has no checkout, so the source half is empty there and `index` says
//! so in one sentence. The docs are **not** compiled in: a copy embedded in the binary would be a
//! second copy of 1.1 MB of prose that could not be edited, and `cargo package` refuses a crate
//! whose `include_str!` points above the package root, so an embedded copy would have failed the
//! release publish rather than the gate.
//!
//! Nothing here is a config key. It reads two fixed places, one of them named by a machine-written
//! file — the same shape as `session_search` and `skill_view`, which read the store and the skill
//! roots with no policy of their own. A `Policy` would have an `ask` nobody can answer usefully,
//! and a key with no legitimate human author is the shape decision 21 refuses for the setup record.

use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::config::EnvFn;
use crate::tools::{str_arg, Tool, ToolError};

pub const NAME: &str = "docs";

/// The suffixes a prose file may have. `configuration.txt` is the settings manual the agent is
/// meant to read (its `.html` twin is for a browser and is not indexed: the same words twice would
/// halve the room every row gets).
const PROSE_SUFFIXES: [&str; 2] = ["md", "txt"];

/// Directories the walk never enters, for the reason `search_files` never enters them: a `target/`
/// walk is most of a second and a search is not a place to spend it.
const SKIP_DIRS: [&str; 7] = [
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
];

/// A file larger than this is skipped: the docs tree is prose and the source tree is source, and
/// something bigger than this in either is a generated artefact.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// How many files one action may read. A backstop against a root that has been pointed at a home
/// directory; the count is reported, so a truncated index is a stated one.
const MAX_FILES: usize = 4_000;

/// How deep [`descend`] may recurse (`#1766`). A directory tree deep enough to exhaust the stack
/// is not a documentation tree, and the walk had no bound at all.
const MAX_DEPTH: usize = 32;

/// The bytes one `prose`/`code` pass may read in total (`#1766`). [`MAX_FILES`] ×
/// [`MAX_FILE_BYTES`] was the only bound, which let one action load gigabytes into memory before
/// `search` filtered them.
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// The first bytes of a file are checked for NUL, as in `search_files`: a match in a binary is a
/// row of replacement characters.
const SNIFF_BYTES: usize = 8 * 1024;

/// How much of one line a row shows. A prose line is one sentence; a minified line is not.
const ROW_CHARS: usize = 220;

const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 40;

/// Words a question is made of rather than about. Short on purpose: a word dropped here is a word
/// that cannot make a hit, and a wrong hit is cheaper to skip than a right one to lose.
const STOP: [&str; 36] = [
    "a", "about", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from",
    "how", "i", "in", "is", "it", "of", "on", "or", "should", "that", "the", "then", "there",
    "this", "to", "was", "what", "when", "where", "which", "with", "work",
];

/// Where the tool may read, discovered once and read by both the registry and `doctor`.
///
/// `checkout` is kept even when the directory is gone: "recorded, and not there" is the finding
/// `doctor` has to report, and it cannot be reported by a field that quietly became `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sources {
    /// `<config>/docs` — what `eclipse config docs` writes into, and where an install's markdown
    /// lands when one ships it.
    pub install_docs: Option<PathBuf>,
    /// The checkout `install.json` records. `None` for a release install.
    pub checkout: Option<PathBuf>,
}

/// The two halves as this installation has them.
pub fn sources(env: EnvFn<'_>) -> Sources {
    let install_docs = crate::config::config_dir(env).map(|dir| dir.join("docs"));
    let checkout = crate::update::InstallMarker::path(env)
        .and_then(|path| crate::update::InstallMarker::load(&path).ok().flatten())
        .and_then(|marker| marker.workspace);
    Sources {
        install_docs,
        checkout,
    }
}

impl Sources {
    /// The prose roots, in the order a citation resolves against them: the install's own docs
    /// first, then the checkout's. Two copies of `USER.md` is the only case where the order
    /// matters, and then the install's copy is the one the run was built against.
    fn prose_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        if let Some(dir) = &self.install_docs {
            roots.push(dir.clone());
        }
        // `#1765`: a checkout `install.json` recorded but that no longer looks like this tree is
        // not a place to read prose from — `doctor` reports it as gone, and a search answers
        // "nothing" rather than quoting a stale copy.
        if let Some(ws) = self.checkout_dir() {
            roots.push(ws.join("docs"));
        }
        roots
    }

    /// Whether any prose root holds a file this tool would read (`#1767`).
    ///
    /// `doctor` asks this before it prints a healthy "prose from …" row: a directory that exists
    /// and holds nothing answers `nothing` from `search` and `index`, which is a different fact.
    pub fn has_prose(&self) -> bool {
        self.prose_roots()
            .iter()
            .any(|root| !walk(root, &is_prose).is_empty())
    }

    /// The checkout, if it is still there and still looks like this tree.
    pub fn checkout_dir(&self) -> Option<&Path> {
        self.checkout
            .as_deref()
            .filter(|ws| ws.join("crates").is_dir())
    }
}

/// One file the tool read, with the path its citation prints.
struct Leaf {
    /// `docs/TECHNICAL.md`, `crates/eclipse-core/src/format.rs` — the same spelling the repository
    /// uses, so a citation copied out of this tool reads like a path in the tree.
    cite: String,
    text: String,
}

pub struct Docs {
    sources: Sources,
    version: &'static str,
    max_bytes: usize,
}

impl Docs {
    pub fn new(sources: Sources, version: &'static str, max_bytes: usize) -> Self {
        Self {
            sources,
            version,
            max_bytes,
        }
    }

    /// The tool an install gets: its own docs directory, and the checkout the marker names.
    pub fn for_install(env: EnvFn<'_>, max_bytes: usize) -> Self {
        Self::new(sources(env), env!("CARGO_PKG_VERSION"), max_bytes)
    }

    /// The prose this install can read, one entry per citation path.
    ///
    /// The first root that has a name wins, and a later root's identically-named file is skipped —
    /// otherwise a citation could be printed from one root and resolved against another.
    fn prose(&self) -> Vec<Leaf> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut bytes = 0usize;
        'roots: for root in self.sources.prose_roots() {
            for path in walk(&root, &is_prose) {
                let Ok(rest) = path.strip_prefix(&root) else {
                    continue;
                };
                let cite = format!("docs/{}", rest.display());
                if !seen.insert(cite.clone()) {
                    continue;
                }
                let Some(text) = read_text(&path) else {
                    continue;
                };
                // `#1766`: a budget for the whole action, not per file. Past it the walk stops
                // rather than loading the rest to throw it away.
                if bytes.saturating_add(text.len()) > MAX_TOTAL_BYTES {
                    break 'roots;
                }
                bytes += text.len();
                out.push(Leaf { cite, text });
            }
        }
        out
    }

    /// The source half: `crates/**/*.rs` under the recorded checkout, and nothing without one.
    fn code(&self) -> Vec<Leaf> {
        let Some(root) = self.sources.checkout_dir() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut bytes = 0usize;
        for path in walk(&root.join("crates"), &|p| {
            p.extension().and_then(|e| e.to_str()) == Some("rs")
        }) {
            let Ok(rest) = path.strip_prefix(root) else {
                continue;
            };
            let cite = rest.display().to_string();
            let Some(text) = read_text(&path) else {
                continue;
            };
            if bytes.saturating_add(text.len()) > MAX_TOTAL_BYTES {
                break;
            }
            bytes += text.len();
            out.push(Leaf { cite, text });
        }
        out
    }

    /// `docs/…` or `crates/…` as a citation prints it, with the file it names, or `None` when the
    /// tree does not have it.
    ///
    /// A citation is a path *inside* the tree. `..`, a root, or a drive letter is refused here
    /// rather than confined later: there is no reading of a relative path in a citation, and the
    /// tool reads files that are not under the workspace's read roots, so the only thing keeping it
    /// to the tree is this function.
    ///
    /// `#1763`: refusing the components is not enough, because a symlink inside a root resolves out
    /// of it and `is_file()` follows the link. Both sides are canonicalised and the answer is
    /// returned only when the target still sits under the root it was asked for — `docs/TECHNICAL.md`
    /// promises a path is served "only when it resolves inside one of the roots", and until this
    /// the word did no work: a link to `~/.hermes/.env` in `<checkout>/docs` was quoted back.
    fn resolve(&self, path: &str) -> Option<(String, PathBuf)> {
        let raw = Path::new(path);
        if raw.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return None;
        }
        let rest = path.strip_prefix("docs/").unwrap_or(path);
        // `#2771`: `resolve` skipped both filters the walkers apply — `descend`'s dotfile skip and
        // the `.md`/`.txt` (prose) and `.rs` (code) suffixes — so `docs check` could read and echo
        // a hidden or non-documentation file that `search` and `index` refuse. A path with any
        // component starting with `.` is not reachable through the tree, and the suffix has to be
        // the one the root is walked for.
        if Path::new(rest).components().any(|c| match c {
            Component::Normal(part) => part.to_string_lossy().starts_with('.'),
            _ => false,
        }) {
            return None;
        }
        for root in self.sources.prose_roots() {
            if let Some(file) = inside(&root, rest) {
                if !is_prose(&file) {
                    return None;
                }
                return Some((format!("docs/{rest}"), file));
            }
        }
        if path.starts_with("crates/") {
            let root = self.sources.checkout_dir()?;
            if let Some(file) = inside(root, path) {
                if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                    return None;
                }
                return Some((path.to_string(), file));
            }
        }
        None
    }

    fn index(&self) -> String {
        let prose = self.prose();
        let mut out = format!(
            "docs {} · what this install can answer from\n",
            self.version
        );
        if prose.is_empty() {
            out.push_str(
                "  nothing: no `.md` or `.txt` file under a directory this install reads\n",
            );
            for root in self.sources.prose_roots() {
                out.push_str(&format!("  looked in: {}\n", root.display()));
            }
        }
        // `#1764`: the index described every file the install reads and grew with the tree. It ends
        // on a line now, saying so, instead of being cut by the registry.
        let notice = format!(
            "\n… more than {}-bytes of index; ask a narrower question, or read one file with \
             `search`\n",
            self.max_bytes
        );
        // `#2319`: the notice's own bytes come out of the budget before the first row is formatted,
        // so a big tree stops being described here instead of being described in full and cut.
        let room = self.max_bytes.saturating_sub(notice.len() + 1);
        let mut lines_total = 0usize;
        for leaf in &prose {
            let lines = leaf.text.lines().count();
            lines_total += lines;
            let first = leaf
                .text
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("")
                .trim();
            let row = format!(
                "  {:<24} {:>7} lines  {}\n",
                leaf.cite,
                lines,
                clip(first, 70)
            );
            if out.len() + row.len() > room {
                out.push_str(&notice);
                return out;
            }
            out.push_str(&row);
        }
        if !prose.is_empty() {
            out.push_str(&format!(
                "  {} file(s), {lines_total} lines of prose\n",
                prose.len()
            ));
        }
        match (self.sources.checkout_dir(), &self.sources.checkout) {
            (Some(dir), _) => {
                let code = self.code();
                let lines: usize = code.iter().map(|leaf| leaf.text.lines().count()).sum();
                out.push_str(&format!(
                    "code: {} — {} file(s) under crates/, {lines} lines\n",
                    dir.display(),
                    code.len()
                ));
            }
            (None, Some(recorded)) => out.push_str(&format!(
                "code: none — `install.json` records {} and it is not there, so the source cannot \
                 be searched\n",
                recorded.display()
            )),
            (None, None) => out.push_str(
                "code: none — a release install has no checkout, so questions about the source \
                 cannot be answered here; the documentation above is what this build ships\n",
            ),
        }
        cap_lines(&out, self.max_bytes, &notice)
    }

    fn search(&self, query: &str, scope: Scope, limit: usize) -> String {
        let terms = terms(query);
        if terms.is_empty() {
            return format!(
                "search: no word in {query:?} is a word to look for; ask with the nouns from the question"
            );
        }
        let mut hits: Vec<Hit> = Vec::new();
        let mut files = 0usize;
        let leaves = match scope {
            Scope::Docs => self.prose(),
            Scope::Code => self.code(),
            Scope::All => {
                let mut all = self.prose();
                all.extend(self.code());
                all
            }
        };
        for leaf in &leaves {
            files += 1;
            let code = leaf.cite.starts_with("crates/");
            let mut heading = String::new();
            for (index, line) in leaf.text.lines().enumerate() {
                let lower = line.to_lowercase();
                if is_heading(line) {
                    heading = line.trim().trim_end_matches('#').trim().to_string();
                }
                // A line answers the question only if **every** term is somewhere in reach — on the
                // line, or in the heading over it. Asking for half of them was the first cut, and on
                // the real tree `compaction budget` returned 1886 lines, most of which held one word
                // under a heading about the other.
                let heading_lower = heading.to_lowercase();
                let mut covered = 0;
                let mut on_line = 0;
                let mut in_heading = 0;
                for term in &terms {
                    let here = lower.contains(term.as_str());
                    let above = heading_lower.contains(term.as_str());
                    if here || above {
                        covered += 1;
                    }
                    if here {
                        on_line += 1;
                    }
                    if above {
                        in_heading += 1;
                    }
                }
                if covered < terms.len() || on_line == 0 {
                    continue;
                }
                hits.push(Hit {
                    cite: leaf.cite.clone(),
                    line: index + 1,
                    heading: heading.clone(),
                    text: line.trim().to_string(),
                    // The words on the line itself are what the answer will quote; a heading is a
                    // pointer to them. One on the line is worth three in the heading above it.
                    score: 3 * on_line + in_heading,
                    code,
                });
            }
        }
        // Rank first, then cut: a page chosen by file order is a page that answers with whatever
        // happens to be in `USER.md`, which is how a search tool ends up unused (`#1728`).
        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then(a.code.cmp(&b.code))
                .then(a.cite.cmp(&b.cite))
                .then(a.line.cmp(&b.line))
        });
        let found = hits.len();
        let mut out =
            format!("docs search {query:?}: {found} line(s) of {files} file(s) answer it\n");
        if found == 0 {
            out.push_str(
                "  no line carries these words — `{\"action\":\"index\"}` says which half this \
                 install has, or search fewer words\n",
            );
            return out;
        }
        // Two rows per section, at most: one long section can hold every term in a dozen places,
        // and a page of four rows from one heading is a page that found one paragraph.
        let mut per_section: std::collections::HashMap<(&str, &str), usize> =
            std::collections::HashMap::new();
        let mut chosen: Vec<&Hit> = Vec::new();
        for hit in &hits {
            if chosen.len() >= limit {
                break;
            }
            let seen = per_section
                .entry((hit.cite.as_str(), hit.heading.as_str()))
                .or_insert(0);
            if *seen >= 2 {
                continue;
            }
            *seen += 1;
            chosen.push(hit);
        }
        let mut used = out.len();
        // `#1764`: the sentence that says how many lines answer the query and did not fit is part of
        // the page, so its widest form is reserved before the first row is measured — appended after
        // the rows, it was the bytes that took a `max_bytes` answer over its budget.
        //
        // `#2122`: the widest form is the one with `` raise `limit` `` in it. Reserving the short
        // sentence and then appending the long one put a `docs search` answer 15 bytes over the cap
        // in exactly the band where the page still fit without that clause.
        let widest = format!(
            "\n… {} more line(s) answer it; raise `limit` or narrow the query.\n",
            found
        );
        for (index, hit) in chosen.iter().enumerate() {
            // A heading is already the breadcrumb of the rows under it, so a heading that is the hit
            // does not print itself twice.
            let above = if hit.heading.is_empty() || hit.heading == hit.text {
                String::new()
            } else {
                clip(&hit.heading, 80)
            };
            let row = if above.is_empty() {
                format!(
                    "\n{}:{}\n  {}\n",
                    hit.cite,
                    hit.line,
                    clip(&hit.text, ROW_CHARS)
                )
            } else {
                format!(
                    "\n{}:{} · {}\n  {}\n",
                    hit.cite,
                    hit.line,
                    above,
                    clip(&hit.text, ROW_CHARS)
                )
            };
            // The first row is always shown (`#1532`): a notice that says "40 more" and nothing
            // else teaches less than one clipped row.
            if used + row.len() + widest.len() > self.max_bytes && index > 0 {
                // `#2253`: the row above was admitted unconditionally, so `used` can already be
                // past the budget when the page stops here — and the notice then went on top of
                // it. A notice that does not fit is dropped, exactly as the footer's is.
                let notice = format!(
                    "\n… {} more line(s) answer it; narrow the query.\n",
                    found - index
                );
                if out.len() + notice.len() <= self.max_bytes {
                    out.push_str(&notice);
                }
                return out;
            }
            used += row.len();
            out.push_str(&row);
        }
        if found > chosen.len() {
            // Reserved above, so this fits: a notice the budget cannot carry is not written on top
            // of the page (`#1764`) — unless the first row was forced in past the budget, which
            // `#2253` is the case this guard covers.
            let notice = format!(
                "\n… {} more line(s) answer it; raise `limit` or narrow the query.\n",
                found - chosen.len()
            );
            if out.len() + notice.len() <= self.max_bytes {
                out.push_str(&notice);
            }
        }
        out
    }

    fn check(&self, citations: &[Value]) -> Result<String, ToolError> {
        if citations.is_empty() {
            return Err(ToolError::InvalidArgs(
                "`check` needs `citations`: at least one `{path, line, quote}`".to_string(),
            ));
        }
        let mut rows = Vec::new();
        let mut used = 0usize;
        let (mut holds, mut unchecked, mut flagged) = (0usize, 0usize, 0usize);
        let total = citations.len();
        let notice = format!(
            "\n… more citations than fit a {}-byte answer; check them in smaller batches\n",
            self.max_bytes
        );
        // `#2319`: the header this answer opens with and the notice it ends with are weighed out of
        // the budget before the first citation is read, so a long list stops here instead of
        // reading and checking every file to have the tail cut afterwards.
        let header_len = format!(
            "flagged: {total} of {total} citation(s) do not hold against the tree — do not state \
             the part they carry until the citation and the claim agree.\n"
        )
        .len();
        let room = self.max_bytes.saturating_sub(notice.len() + header_len + 1);
        for (index, entry) in citations.iter().enumerate() {
            let position = index + 1;
            let object = entry.as_object().ok_or_else(|| {
                ToolError::InvalidArgs(format!("citation {position} is not an object"))
            })?;
            let path = object.get("path").and_then(Value::as_str).ok_or_else(|| {
                ToolError::InvalidArgs(format!("citation {position}: `path` must be a string"))
            })?;
            let line = object.get("line").and_then(Value::as_u64).ok_or_else(|| {
                ToolError::InvalidArgs(format!("citation {position}: `line` must be a number"))
            })? as usize;
            let end = object
                .get("end_line")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .filter(|n| *n >= line);
            let quote = object.get("quote").and_then(Value::as_str);

            let Some((cite, file)) = self.resolve(path) else {
                // `#2773`: the path appeared twice, unclipped — so a long one could push the row
                // past the page budget and `cap_lines` then dropped it, leaving a header claiming
                // one citation over zero rows. The path is clipped to the row budget now, and named
                // once.
                let shown = clip(path, ROW_CHARS);
                let row = format!(
                    "{position}. {shown}:{line} — does not hold: the tree this install can read \
                     has no such file"
                );
                if !push_row(&mut rows, &mut used, room, row) {
                    break;
                }
                flagged += 1;
                continue;
            };
            let Some(text) = read_text(&file) else {
                let row = format!(
                    "{position}. {cite}:{line} — does not hold: the file is not readable as text"
                );
                if !push_row(&mut rows, &mut used, room, row) {
                    break;
                }
                flagged += 1;
                continue;
            };
            let lines: Vec<&str> = text.lines().collect();
            if line == 0 || line > lines.len() {
                let row = format!(
                    "{position}. {cite}:{line} — does not hold: {cite} has {} line(s); there is no \
                      line {line}",
                    lines.len()
                );
                if !push_row(&mut rows, &mut used, room, row) {
                    break;
                }
                flagged += 1;
                continue;
            }
            let cited = match quote {
                None => {
                    let row = format!(
                        "{position}. {cite}:{line} — unchecked (no `quote`): the line reads: {}",
                        clip(lines[line - 1].trim(), ROW_CHARS)
                    );
                    if !push_row(&mut rows, &mut used, room, row) {
                        break;
                    }
                    unchecked += 1;
                    continue;
                }
                Some(quote) => quote,
            };
            let span = end.unwrap_or(line);
            if span_holds(&lines, line, span, cited) {
                let row = format!(
                    "{position}. {cite}:{line} — holds: {}",
                    clip(lines[line - 1].trim(), ROW_CHARS)
                );
                if !push_row(&mut rows, &mut used, room, row) {
                    break;
                }
                holds += 1;
                continue;
            }
            let row = match find_span(&lines, cited) {
                Some(at) => format!(
                    "{position}. {cite}:{line} — does not hold there: those words are at line \
                     {at}. Cite {cite}:{at}."
                ),
                None => format!(
                    "{position}. {cite}:{line} — does not hold: {cite} has {} line(s) and none of \
                     them says \"{}\". The sentence is not in this tree.",
                    lines.len(),
                    clip(cited.trim(), 160)
                ),
            };
            if !push_row(&mut rows, &mut used, room, row) {
                break;
            }
            flagged += 1;
        }
        let out_counts = rows.len().min(total);
        let mut out = if flagged > 0 {
            format!(
                "flagged: {flagged} of {out_counts} citation(s) do not hold against the tree — do \
                 not state the part they carry until the citation and the claim agree.\n"
            )
        } else if unchecked > 0 {
            format!(
                "checked: {holds} citation(s) hold; {unchecked} of {out_counts} named no quote, so \
                 only the line was read.\n"
            )
        } else {
            format!("ok: {out_counts} citation(s) hold against the tree.\n")
        };
        for row in rows {
            out.push_str(&row);
            out.push('\n');
        }
        if out_counts < total {
            // The walk stopped at the budget, so the notice measured above names the citations
            // that were never read (`#2319`); `cap_lines` trims the rows it still needs room from.
            if out.len() + notice.len() <= self.max_bytes {
                out.push_str(&notice);
                return Ok(out);
            }
        }
        Ok(cap_lines(&out, self.max_bytes, &notice))
    }
}

/// Which half a search reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    All,
    Docs,
    Code,
}

struct Hit {
    cite: String,
    line: usize,
    heading: String,
    text: String,
    score: usize,
    code: bool,
}

#[async_trait]
impl Tool for Docs {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        "Eclipse's own documentation and source, answered with a citation. `search` finds the lines \
         that carry a question and prints them as `path:line`; `check` reads a `path:line` citation \
         and the words it relies on, and flags one the tree does not hold rather than serving it; \
         `index` says which halves this install can answer from. A citation that holds is checked, \
         not endorsed: the mechanism is still yours to get right."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["search", "check", "index"],
                    "description": "`search` (default) answers a question with cited lines; `check` verifies citations before you state them; `index` lists what this install has."
                },
                "query": {
                    "type": "string",
                    "description": "`search`: the words to look for — the nouns from the question, not a sentence."
                },
                "scope": {
                    "type": "string",
                    "enum": ["all", "docs", "code"],
                    "description": "`search`: `all` (default) reads the documentation and the source under `install.json`'s checkout; `docs` reads only the prose; `code` only `crates/`."
                },
                "limit": {
                    "type": "integer",
                    "description": "`search`: how many rows to return (default 10, at most 40)."
                },
                "citations": {
                    "type": "array",
                    "description": "`check`: the citations the answer rests on.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string", "description": "`docs/USER.md` or `crates/eclipse-core/src/format.rs`"},
                            "line": {"type": "integer", "description": "the 1-based line the answer cites"},
                            "end_line": {"type": "integer", "description": "the last line, for a quote that spans a few"},
                            "quote": {"type": "string", "description": "the words the answer relies on, copied from the tree; leave it out and the line is read back but not called a pass"}
                        },
                        "required": ["path", "line"]
                    }
                }
            },
            "required": ["action"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("search");
        match action {
            "check" => {
                let count = args
                    .get("citations")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                format!("docs check {count} citation(s)")
            }
            "index" => "docs index".to_string(),
            _ => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                format!("docs search {query:?}")
            }
        }
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        match args.get("action").and_then(Value::as_str) {
            None | Some("search") => {
                let query = str_arg(&args, "query")?;
                let scope = match args.get("scope").and_then(Value::as_str) {
                    None | Some("all") => Scope::All,
                    Some("docs") => Scope::Docs,
                    Some("code") => Scope::Code,
                    Some(other) => {
                        return Err(ToolError::InvalidArgs(format!(
                            "`scope` is `all`, `docs` or `code`, not `{other}`"
                        )))
                    }
                };
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(1, MAX_LIMIT))
                    .unwrap_or(DEFAULT_LIMIT);
                Ok(self.search(query, scope, limit))
            }
            Some("check") => {
                let list = args
                    .get("citations")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                self.check(&list)
            }
            Some("index") => Ok(self.index()),
            Some(other) => Err(ToolError::InvalidArgs(format!(
                "`action` is `search`, `check` or `index`, not `{other}`"
            ))),
        }
    }
}

/// The words a query is made of: lowercase, deduplicated, stop-words and one-letter words gone.
fn terms(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in query.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')) {
        let word = word.trim_matches('-').to_lowercase();
        if word.len() < 2 || STOP.contains(&word.as_str()) || out.contains(&word) {
            continue;
        }
        out.push(word);
    }
    out
}

fn is_prose(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| PROSE_SUFFIXES.contains(&ext))
        .unwrap_or(false)
}

/// A markdown heading, which is what gives a row its breadcrumb and its second look.
fn is_heading(line: &str) -> bool {
    let trimmed = line.trim_start();
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&hashes) && trimmed.chars().nth(hashes) == Some(' ')
}

/// `text` with every run of whitespace — newlines included — become one space.
///
/// A quote has to match a file it was not copied from verbatim: a wrapped paragraph is written as
/// one line by whoever quotes it, so the comparison forgets where the line breaks are on both
/// sides. [`find_span`] is the one caller that needs the line structure, and it keeps that
/// separately.
fn squeeze(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether the lines `from..=to` say `quote`.
fn span_holds(lines: &[&str], from: usize, to: usize, quote: &str) -> bool {
    let end = to.min(lines.len());
    if from == 0 || from > end {
        return false;
    }
    let said = lines[from - 1..end]
        .iter()
        .map(|line| squeeze(line))
        .collect::<Vec<_>>()
        .join(" ");
    let needle = squeeze(quote);
    !needle.is_empty() && said.contains(&needle)
}

/// The first line of the quote, when the file says it somewhere other than where it was cited.
///
/// The whole file is flattened with a space between lines, and where each line *starts* in that
/// flattened text is kept beside it — so a quote written across a line break is found and reported
/// at the line its first word is on, which is the line the answer should have cited. Searching one
/// line at a time would miss it; searching every window and reporting the window's first line
/// would name the paragraph instead of the sentence.
fn find_span(lines: &[&str], quote: &str) -> Option<usize> {
    let needle = squeeze(quote);
    if needle.is_empty() {
        return None;
    }
    let mut joined = String::new();
    let mut begins: Vec<usize> = Vec::with_capacity(lines.len());
    for line in lines {
        begins.push(joined.len());
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(&squeeze(line));
    }
    let at = joined.find(&needle)?;
    let line = begins
        .partition_point(|begin| *begin <= at)
        .saturating_sub(1);
    Some(line + 1)
}

/// `root/rest`, canonicalised, when it is a file that still resolves inside `root` (`#1763`).
///
/// A symlink is the whole reason this exists: `root.join(rest).is_file()` follows a link out of the
/// tree, and the file it lands on is then read and quoted as though it were the project's own
/// documentation. `canonicalize` on both sides is what makes "inside the root" mean the place the
/// bytes actually are.
fn inside(root: &Path, rest: &str) -> Option<PathBuf> {
    let real_root = root.canonicalize().ok()?;
    let candidate = root.join(rest);
    if !candidate.is_file() {
        return None;
    }
    let real = candidate.canonicalize().ok()?;
    let rel = real.strip_prefix(&real_root).ok()?;
    // `#3129`: reject dotfiles after symlink canonicalisation too, so `docs/alias.md -> .secret.md`
    // cannot bypass the `#2771` dotfile filter.
    if rel.components().any(|c| match c {
        Component::Normal(part) => part.to_string_lossy().starts_with('.'),
        _ => false,
    }) {
        return None;
    }
    Some(real)
}

/// Every file under `root` that `keep` accepts, in a stable order, bounded by [`MAX_FILES`].
fn walk(root: &Path, keep: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    descend(root, keep, &mut out, 0);
    out
}

fn descend(root: &Path, keep: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>, depth: usize) {
    if out.len() >= MAX_FILES || depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if out.len() >= MAX_FILES {
            return;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            let skip = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with('.') || SKIP_DIRS.contains(&name))
                .unwrap_or(true);
            if !skip {
                descend(&path, keep, out, depth + 1);
            }
        } else if kind.is_file() && keep(&path) {
            out.push(path);
        }
    }
}

/// A file's text, or `None` when it is too big, unreadable or not text.
fn read_text(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let sniff = &bytes[..bytes.len().min(SNIFF_BYTES)];
    if sniff.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// One row of a `check` answer, with the running byte count its budget is measured against.
///
/// `#2319`: `check` used to format every citation and hand the lot to [`cap_lines`]; counting each
/// row as it lands is what lets the walk stop at the ceiling instead. `#2396`: the row is weighed
/// *before* it lands — the old guard read `used` before the next row was formatted, so the row that
/// tipped the budget over was taken here and then dropped by [`cap_lines`], while the header went on
/// counting it. `false` means this row did not fit and the walk is over; the first row always lands,
/// so an answer never opens empty (the same allowance [`cap_lines`] makes).
fn push_row(rows: &mut Vec<String>, used: &mut usize, room: usize, row: String) -> bool {
    if !rows.is_empty() && *used + row.len() + 1 > room {
        return false;
    }
    *used += row.len() + 1;
    rows.push(row);
    true
}

/// `text` on one line, cut to `max` characters.
///
/// A row is a sentence out of a document, so its own indentation and line breaks are noise: the
/// squeeze makes a wrapped mechanism one row and a code line readable at the left margin.
fn clip(text: &str, max: usize) -> String {
    let flat = squeeze(text);
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max).collect();
    // A cut mid-word reads as a typo; back up to the last space unless that would lose most of the
    // row (a minified line has none).
    if let Some(at) = out.rfind(' ') {
        if at > max / 2 {
            out.truncate(at);
        }
    }
    out.push('…');
    out
}

/// `text` cut to `max_bytes` on a line boundary, with `notice` saying what was left out.
///
/// `#1764`: `index` and `check` answered with every file or every citation the tree had — thousands
/// of rows — and it was the registry that cut them, mid-line and without saying why. The notice is
/// measured first, so the answer plus the sentence that ends it stays inside the budget.
fn cap_lines(text: &str, max_bytes: usize, notice: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let room = max_bytes.saturating_sub(notice.len() + 1);
    let mut out = String::new();
    for line in text.lines() {
        if out.len() + line.len() + 1 > room {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(notice);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in files {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
        dir
    }

    fn tool_with(dir: &Path) -> Docs {
        Docs::new(
            Sources {
                install_docs: Some(dir.join("docs")),
                checkout: None,
            },
            "0.0.0-test",
            64 * 1024,
        )
    }

    fn with_checkout(dir: &Path) -> Docs {
        Docs::new(
            Sources {
                install_docs: Some(dir.join("docs")),
                checkout: Some(dir.join("checkout")),
            },
            "0.0.0-test",
            64 * 1024,
        )
    }

    const MANUAL: &str = "# The manual\n\n\
        ## Compaction\n\n\
        A session is compacted when the window is 85% full.\n\
        The log keeps 40% of the handoff budget.\n";

    /// The whole point: a question is answered with the line that answers it, and the line is
    /// named so the answer can be checked.
    #[tokio::test]
    async fn a_question_is_answered_with_the_line_that_says_it() {
        let dir = tree(&[("docs/USER.md", MANUAL)]);
        let out = tool_with(dir.path())
            .call(json!({"action": "search", "query": "handoff budget"}))
            .await
            .unwrap();
        assert!(out.contains("docs/USER.md:6"), "{out}");
        assert!(out.contains("40% of the handoff budget"), "{out}");
        assert!(
            out.contains("## Compaction"),
            "the breadcrumb is missing: {out}"
        );
    }

    /// `#2771`: `Docs::resolve` skipped both filters the walkers apply — `descend`'s dotfile skip
    /// and the prose (`.md`/`.txt`) / code (`.rs`) suffixes — so `docs check` could read and echo a
    /// hidden or non-documentation file inside a docs root, which `search` and `index` refuse.
    #[tokio::test]
    async fn a_hidden_or_non_prose_file_is_not_resolved_and_check_cannot_echo_it() {
        let dir = tree(&[
            ("docs/USER.md", MANUAL),
            ("docs/.secret", "PASSWORD=hunter2\n"),
            ("docs/notes.bak", "not prose\n"),
            ("checkout/crates/x/notes.txt", "not rust\n"),
        ]);
        let tool = with_checkout(dir.path());

        // The dotfile and the non-prose file are both refused, out loud.
        let out = tool
            .call(json!({"action": "check", "citations": [
                {"path": "docs/.secret", "line": 1}
            ]}))
            .await
            .unwrap();
        assert!(
            !out.contains("hunter2"),
            "a hidden file's line was echoed back: {out}"
        );
        assert!(out.contains("does not hold"), "{out}");

        let out = tool
            .call(json!({"action": "check", "citations": [
                {"path": "docs/notes.bak", "line": 1}
            ]}))
            .await
            .unwrap();
        assert!(!out.contains("not prose"), "{out}");
        assert!(out.contains("does not hold"), "{out}");

        // The same rule under `crates/`: only `.rs` is code the tree is walked for.
        let out = tool
            .call(json!({"action": "check", "citations": [
                {"path": "crates/x/notes.txt", "line": 1}
            ]}))
            .await
            .unwrap();
        assert!(!out.contains("not rust"), "{out}");
        assert!(out.contains("does not hold"), "{out}");

        // The other side: a real prose file and a real `.rs` file still resolve.
        let out = tool
            .call(json!({"action": "check", "citations": [
                {"path": "docs/USER.md", "line": 5,
                 "quote": "A session is compacted when the window is 85% full."}
            ]}))
            .await
            .unwrap();
        assert!(out.starts_with("ok: 1 citation(s) hold"), "{out}");
    }

    /// `#2773`: the missing-path row repeated the path twice and unclipped, so a long one pushed
    /// the row past the page budget — and `cap_lines` then dropped it, leaving a header claiming
    /// one citation over zero rows.
    #[tokio::test]
    async fn a_missing_path_row_names_the_path_once_and_keeps_its_row() {
        let dir = tree(&[("docs/USER.md", MANUAL)]);
        let long = format!("docs/{}.md", "d".repeat(2000));
        let tool = Docs::new(
            Sources {
                install_docs: Some(dir.path().join("docs")),
                checkout: None,
            },
            "0.0.0-test",
            // A page barely bigger than the row: an unclipped 2000-character path would not fit.
            900,
        );
        let out = tool
            .call(json!({"action": "check", "citations": [{"path": long, "line": 1}]}))
            .await
            .unwrap();
        assert!(out.contains("does not hold"), "the row was dropped: {out}");
        assert!(
            out.contains("1. ") || out.contains("flagged."),
            "the header claims a citation and the row is there: {out}"
        );
        let named = out.matches("docs/dd").count();
        assert_eq!(named, 1, "the path was repeated in one row: {out}");
        assert!(
            out.contains('…'),
            "and it is clipped, not printed whole: {out}"
        );
        assert!(
            out.len() <= 1200,
            "the row was clipped to the page budget: {} bytes",
            out.len()
        );
    }

    /// `#1729`'s done-when, in one test: an answer the tree contradicts is flagged, not served.
    #[tokio::test]
    async fn a_quoted_line_the_tree_does_not_hold_is_flagged_not_served() {
        let dir = tree(&[("docs/USER.md", MANUAL)]);
        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/USER.md", "line": 5, "quote": "A session is compacted when the window is 85% full."}
            ]}))
            .await
            .unwrap();
        assert!(out.starts_with("ok: 1 citation(s) hold"), "{out}");

        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/USER.md", "line": 5, "quote": "A session is compacted at half a window."}
            ]}))
            .await
            .unwrap();
        assert!(out.starts_with("flagged:"), "{out}");
        assert!(out.contains("do not state"), "{out}");
    }

    /// `#1764`: `index` and `check` answered with every file and every citation the tree had — the
    /// budget went unread by both, and it was the registry that cut the answer mid-line. Both end
    /// inside `max_bytes` now, on a line, saying they were cut.
    #[tokio::test]
    async fn index_and_check_end_inside_the_byte_budget() {
        let mut files: Vec<(String, String)> = Vec::new();
        for i in 0..80 {
            files.push((
                format!("docs/file{i:02}.md"),
                format!("# Doc {i}\n\nbody {i}\n"),
            ));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        let dir = tree(&refs);
        let small = Docs::new(
            Sources {
                install_docs: Some(dir.path().join("docs")),
                checkout: None,
            },
            "0.0.0-test",
            700,
        );
        let out = small.call(json!({"action": "index"})).await.unwrap();
        assert!(
            out.len() <= 700,
            "{} bytes for a 700-byte index: {out}",
            out.len()
        );
        assert!(out.contains("of index"), "the cut is named: {out}");

        let cites: Vec<Value> = (0..20)
            .map(|i| {
                json!({"path": format!("docs/file{i:02}.md"), "line": 3, "quote": format!("body {i}")})
            })
            .collect();
        let out = small
            .call(json!({"action": "check", "citations": cites}))
            .await
            .unwrap();
        assert!(
            out.len() <= 700,
            "{} bytes for a 700-byte check: {out}",
            out.len()
        );
        assert!(out.contains("smaller batches"), "the cut is named: {out}");
    }

    /// `#2319`: `check` weighs its header and its notice before it reads the first citation, and
    /// the walk stops at the budget — so the count the answer opens with is the number of rows it
    /// actually read, not the number it was handed.
    #[tokio::test]
    async fn check_stops_reading_citations_at_the_byte_budget() {
        let files: Vec<(String, String)> = (0..40)
            .map(|i| {
                (
                    format!("docs/f{i:02}.md"),
                    format!("# Doc {i}\n\nbody {i}\n"),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        let dir = tree(&refs);
        let docs = Docs::new(
            Sources {
                install_docs: Some(dir.path().join("docs")),
                checkout: None,
            },
            "0.0.0-test",
            600,
        );
        let cites: Vec<Value> = (0..40)
            .map(|i| {
                json!({"path": format!("docs/f{i:02}.md"), "line": 3, "quote": format!("body {i}")})
            })
            .collect();
        let out = docs
            .call(json!({"action": "check", "citations": cites}))
            .await
            .unwrap();
        assert!(out.len() <= 600, "{} bytes: {out}", out.len());
        assert!(out.contains("smaller batches"), "the cut is named: {out}");
        let rows = out
            .lines()
            .filter(|line| line.starts_with(char::is_numeric))
            .count();
        assert!(rows > 0 && rows < 40, "{rows} rows: {out}");
        assert!(
            out.starts_with(&format!("ok: {rows} citation(s) hold against the tree.")),
            "{rows} rows but the header says otherwise: {out}"
        );
    }

    /// `#2396`: a row is weighed *before* it lands, so the count the answer opens with is the number
    /// of rows it returns. The old guard read `used` before the next row was formatted, so the row
    /// that tipped the budget over was admitted and then dropped by `cap_lines` — the header counted
    /// a citation the answer no longer carried.
    #[tokio::test]
    async fn check_counts_only_the_rows_it_returns() {
        // 400 characters on one line clip to a 220-character row, so a row is 251 bytes and the room
        // a 465-byte cap leaves after its header and notice is 252: the first row fits, the second
        // cannot, and the old guard admitted it anyway.
        let line = "x".repeat(400);
        let file = format!("# Doc\n\n{line}\n");
        let dir = tree(&[
            ("docs/f00.md", file.as_str()),
            ("docs/f01.md", file.as_str()),
            ("docs/f02.md", file.as_str()),
        ]);
        let docs = Docs::new(
            Sources {
                install_docs: Some(dir.path().join("docs")),
                checkout: None,
            },
            "0.0.0-test",
            465,
        );
        let cites: Vec<Value> = (0..3)
            .map(|i| json!({"path": format!("docs/f{i:02}.md"), "line": 3, "quote": line.as_str()}))
            .collect();
        let out = docs
            .call(json!({"action": "check", "citations": cites}))
            .await
            .unwrap();
        assert!(out.len() <= 465, "{} bytes: {out}", out.len());
        let rows = out
            .lines()
            .filter(|line| line.starts_with(char::is_numeric))
            .count();
        assert_eq!(rows, 1, "{rows} rows: {out}");
        assert!(
            out.starts_with("ok: 1 citation(s) hold against the tree."),
            "{rows} rows but the header says otherwise: {out}"
        );
        assert!(out.contains("smaller batches"), "the cut is named: {out}");
    }

    /// `#2122`: the "n more line(s) answer it" sentence is reserved in its **widest** form before
    /// the rows are measured. Reserving `narrow the query.` and then appending
    /// `raise \`limit\` or narrow the query.` put the answer up to 15 bytes over `max_bytes` in
    /// exactly the band where the page fitted without that clause — so the band is swept, not one
    /// budget guessed.
    #[tokio::test]
    async fn a_search_never_ends_over_its_byte_budget_across_the_notice_band() {
        let files: Vec<(String, String)> = (0..12)
            .map(|i| {
                (
                    format!("docs/f{i:02}.md"),
                    format!("# Doc {i}\n\nthe needle is here in doc {i}\n"),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        let dir = tree(&refs);
        let sources = Sources {
            install_docs: Some(dir.path().join("docs")),
            checkout: None,
        };
        for max_bytes in 200..=1000 {
            let docs = Docs::new(sources.clone(), "0.0.0-test", max_bytes);
            let out = docs
                .call(json!({"action": "search", "query": "needle"}))
                .await
                .unwrap();
            assert!(
                out.len() <= max_bytes,
                "{max_bytes}-byte budget, {} bytes returned: {out}",
                out.len()
            );
        }
    }

    /// `#2253`: the first row is admitted even when it does not fit (`#1532`), so a small budget
    /// ends the page already over it — and the "more line(s)" sentence was then appended on top,
    /// past the budget the footer's own comment says a notice never crosses. In this band the
    /// header and the first row alone are over `max_bytes`, so the page cannot fit; what must not
    /// happen is the notice adding to it.
    #[tokio::test]
    async fn a_notice_is_dropped_rather_than_added_to_a_page_the_first_row_already_overran() {
        let files: Vec<(String, String)> = (0..12)
            .map(|i| {
                (
                    format!("docs/f{i:02}.md"),
                    format!("# Doc {i}\n\nthe needle is here in doc {i}\n"),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        let dir = tree(&refs);
        let sources = Sources {
            install_docs: Some(dir.path().join("docs")),
            checkout: None,
        };
        // 60 bytes is under the header and one row (~110); 140 is over them and still under the
        // point where a row and the notice both fit.
        for max_bytes in 60..=140 {
            let docs = Docs::new(sources.clone(), "0.0.0-test", max_bytes);
            let out = docs
                .call(json!({"action": "search", "query": "needle"}))
                .await
                .unwrap();
            assert!(
                !out.contains("more line(s)") || out.len() <= max_bytes,
                "{max_bytes}-byte budget, notice appended at {} bytes: {out}",
                out.len()
            );
        }
    }

    /// A citation that is off by a few lines still tells the person where the words are, rather
    /// than only that they are somewhere else.
    #[tokio::test]
    async fn a_quote_that_moved_is_reported_at_the_line_that_holds_it() {
        let dir = tree(&[("docs/USER.md", MANUAL)]);
        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/USER.md", "line": 2, "quote": "The log keeps 40% of the handoff budget."}
            ]}))
            .await
            .unwrap();
        assert!(out.contains("at line 6"), "{out}");
        assert!(out.contains("Cite docs/USER.md:6"), "{out}");
    }

    #[tokio::test]
    async fn a_citation_to_a_file_the_tree_does_not_have_is_flagged() {
        let dir = tree(&[("docs/USER.md", MANUAL)]);
        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/TECHNICAL.md", "line": 1, "quote": "anything"}
            ]}))
            .await
            .unwrap();
        assert!(out.starts_with("flagged:"), "{out}");
        // `#2773`: the row names the path once — it used to repeat it, unclipped, on both sides
        // of the sentence.
        assert!(out.contains("docs/TECHNICAL.md:1"), "{out}");
        assert!(
            out.contains("has no such file"),
            "the row says what is missing without naming the path a second time: {out}"
        );
    }

    #[tokio::test]
    async fn a_line_past_the_end_of_a_file_is_flagged_with_the_line_count() {
        let dir = tree(&[("docs/USER.md", MANUAL)]);
        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/USER.md", "line": 900, "quote": "anything"}
            ]}))
            .await
            .unwrap();
        assert!(
            out.contains("9 line(s)") || out.contains("line(s); there is no line 900"),
            "{out}"
        );
        assert!(out.starts_with("flagged:"), "{out}");
    }

    /// A mechanism is often one wrapped sentence; a quote that spans two lines holds when both
    /// say it in order.
    #[tokio::test]
    async fn a_quote_spanning_two_lines_holds_when_both_lines_say_it() {
        let dir = tree(&[(
            "docs/TECHNICAL.md",
            "# Wiring\n\nThe record is merged on the connection\nname, and never re-probed.\n",
        )]);
        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/TECHNICAL.md", "line": 3, "end_line": 4, "quote": "merged on the connection name"}
            ]}))
            .await
            .unwrap();
        assert!(out.starts_with("ok:"), "{out}");
    }

    /// Reading a line back is useful; calling it a pass is not.
    #[tokio::test]
    async fn a_citation_that_names_no_quote_is_read_but_not_called_a_pass() {
        let dir = tree(&[("docs/USER.md", MANUAL)]);
        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [{"path": "docs/USER.md", "line": 5}]}))
            .await
            .unwrap();
        assert!(out.starts_with("checked:"), "{out}");
        assert!(out.contains("unchecked"), "{out}");
        assert!(out.contains("85% full"), "the line is not read back: {out}");
    }

    /// A release install has no checkout, and the tool says so instead of answering from a tree it
    /// does not have.
    #[tokio::test]
    async fn the_source_half_is_searched_only_when_the_install_records_a_checkout() {
        let dir = tree(&[
            ("docs/USER.md", MANUAL),
            (
                "checkout/crates/eclipse-core/src/format.rs",
                "const BUILTINS: &[Entry] = &[ktlint];\n",
            ),
        ]);
        let without = tool_with(dir.path())
            .call(json!({"action": "search", "query": "ktlint"}))
            .await
            .unwrap();
        assert!(without.contains("0 line(s) of 1 file(s)"), "{without}");

        let with = with_checkout(dir.path())
            .call(json!({"action": "search", "query": "ktlint"}))
            .await
            .unwrap();
        assert!(
            with.contains("crates/eclipse-core/src/format.rs:1"),
            "{with}"
        );
    }

    #[tokio::test]
    async fn the_index_names_the_half_this_install_cannot_answer_from() {
        let dir = tree(&[("docs/USER.md", MANUAL)]);
        let out = tool_with(dir.path())
            .call(json!({"action": "index"}))
            .await
            .unwrap();
        assert!(out.contains("docs/USER.md"), "{out}");
        assert!(
            out.contains("a release install has no checkout"),
            "the missing half is not named: {out}"
        );
    }

    /// A citation is a path inside the tree, and the tool reads files that are not under the
    /// workspace's read roots — so this is the only thing keeping it there.
    #[tokio::test]
    async fn a_citation_cannot_walk_out_of_the_tree_with_a_parent_component() {
        let dir = tree(&[
            ("docs/USER.md", MANUAL),
            ("secret.md", "a sentence the tool must never read\n"),
        ]);
        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/../secret.md", "line": 1, "quote": "a sentence the tool must never read"}
            ]}))
            .await
            .unwrap();
        assert!(out.starts_with("flagged:"), "{out}");
        assert!(!out.contains("holds:"), "{out}");
    }

    /// `#1763`: refusing `..` is not enough — a symlink inside a root resolves out of it, and
    /// `is_file()` follows the link. The citation has to name a file the tree actually holds.
    #[tokio::test]
    async fn a_citation_cannot_leave_the_tree_through_a_symlink() {
        let dir = tree(&[
            ("docs/USER.md", MANUAL),
            ("secret.md", "a sentence the tool must never read\n"),
        ]);
        std::os::unix::fs::symlink(
            dir.path().join("secret.md"),
            dir.path().join("docs/ESCAPE.md"),
        )
        .unwrap();
        let out = tool_with(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/ESCAPE.md", "line": 1, "quote": "a sentence the tool must never read"}
            ]}))
            .await
            .unwrap();
        assert!(out.starts_with("flagged:"), "{out}");
        assert!(
            !out.contains("a sentence the tool must never read"),
            "the line behind the link came back: {out}"
        );
    }

    /// Two roots can hold the same name; the install's copy is the one a citation resolves to, so
    /// a search and a check can never disagree about which file they read.
    #[tokio::test]
    async fn the_first_root_that_has_a_document_is_the_one_a_citation_resolves_to() {
        let dir = tree(&[
            ("docs/USER.md", MANUAL),
            (
                "checkout/docs/USER.md",
                "# The manual\n\nsomething else entirely\n",
            ),
        ]);
        let out = with_checkout(dir.path())
            .call(json!({"action": "check", "citations": [
                {"path": "docs/USER.md", "line": 5, "quote": "85% full"}
            ]}))
            .await
            .unwrap();
        assert!(out.starts_with("ok:"), "{out}");
        let index = with_checkout(dir.path())
            .call(json!({"action": "index"}))
            .await
            .unwrap();
        assert_eq!(index.matches("docs/USER.md").count(), 1, "{index}");
    }

    /// `#1765`: a checkout that no longer looks like this tree is not a prose root — the index says
    /// there is nothing to read rather than quoting a stale copy the person no longer has.
    #[tokio::test]
    async fn a_recorded_checkout_that_is_not_this_tree_is_not_read() {
        let dir = tree(&[("checkout/docs/USER.md", MANUAL)]);
        let out = with_checkout(dir.path())
            .call(json!({"action": "index"}))
            .await
            .unwrap();
        assert!(out.contains("nothing: no `.md`"), "{out}");
        assert!(
            !out.contains("checkout/docs"),
            "the stale root must not be named as one this install reads: {out}"
        );
    }

    #[test]
    fn a_stop_word_never_becomes_a_thing_to_look_for() {
        assert_eq!(terms("how does the window work"), vec!["window"]);
        assert_eq!(
            terms("Session_Search and session_search"),
            vec!["session_search"]
        );
    }

    /// `#1766`: the walk had no depth bound, so a deep hierarchy could recurse until the stack
    /// ran out even while staying under `MAX_FILES`.
    #[test]
    fn a_deep_tree_is_not_walked_past_the_depth_bound() {
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        for level in 0..(MAX_DEPTH + 3) {
            deep = deep.join(format!("d{level}"));
            std::fs::create_dir(&deep).unwrap();
        }
        std::fs::write(deep.join("too-deep.md"), "# far down\n").unwrap();
        assert!(
            walk(dir.path(), &is_prose).is_empty(),
            "a file past MAX_DEPTH is not part of the tree this tool reads"
        );
        // And a tree inside the bound still walks: the check above is the bound, not a broken walk.
        std::fs::write(dir.path().join("near.md"), "# near\n").unwrap();
        assert_eq!(walk(dir.path(), &is_prose).len(), 1);
    }

    /// `#1766`: `MAX_FILES` × `MAX_FILE_BYTES` was the only bound on an action's memory, so one
    /// `prose` pass could load gigabytes before `search` threw them away. The action stops at its
    /// total byte budget.
    #[test]
    fn a_prose_pass_stops_at_the_total_byte_budget() {
        let dir = tree(&[]);
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let body = "x".repeat(1_900_000);
        for n in 0..9 {
            std::fs::write(docs.join(format!("big-{n}.md")), &body).unwrap();
        }
        let tool = tool_with(dir.path());
        let leaves = tool.prose();
        let total: usize = leaves.iter().map(|leaf| leaf.text.len()).sum();
        assert!(
            total <= MAX_TOTAL_BYTES,
            "read {total} bytes past a {MAX_TOTAL_BYTES} budget"
        );
        assert!(leaves.len() < 9, "the pass stopped: {} files", leaves.len());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_refuses_a_symlink_to_a_dotfile_inside_the_docs_root() {
        let dir = tree(&[]);
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join(".secret.md"), "# hidden\n").unwrap();
        std::os::unix::fs::symlink(docs.join(".secret.md"), docs.join("alias.md")).unwrap();
        let tool = tool_with(dir.path());
        assert!(
            tool.resolve("docs/alias.md").is_none(),
            "symlink to a dotfile must be refused after canonicalisation"
        );
    }
}
