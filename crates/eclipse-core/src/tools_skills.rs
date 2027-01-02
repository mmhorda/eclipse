//! The skill tools: `skill_view`, which loads a skill (or a file it links) into the conversation;
//! `skill_search`, which finds one the index had no room to name (`#350`); and `skill_manage`,
//! which lets the agent write one.
//!
//! They are separate because their risk is: reading a skill the agent was told about in its own
//! prompt is `allow`, while writing into the user's skills directory is `ask` — unlike
//! `MEMORY.md`, a skill is the user's procedure, and one that changes under them is worth a
//! prompt. Both discover skills on every call, so a skill created a moment ago is visible
//! without a restart (the prompt index, built once per agent, is the only thing that waits).
//!
//! Every path an argument names is resolved with [`skills::resolve_inside`]: a skill can only
//! ever read or write inside its own directory, and a refusal says which skill and why.

use crate::skills::{self, Found, Root, Source, SKILL_FILE, SUPPORT_DIRS};
use crate::tools::{
    replace_file, str_arg, CallScope, Spill, Tool, ToolError, SKILL_ALREADY_LOADED_MARKER,
};
use crate::tools_patch as patch_tool;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;

/// The largest body or supporting file `skill_manage` will write. A skill is a procedure, not a
/// data store; a model that wants to write more than this is usually looping.
const MAX_WRITE_BYTES: usize = 256 * 1024;

/// The longest skill name. Names become directory names.
const MAX_NAME_CHARS: usize = 64;

/// How much of the answer the linked-file list may take, kept back from `skill_view`'s cap so a long
/// body cannot push away the names of the files that go with it (`#2014`).
const LINKED_RESERVE: usize = 4 * 1024;

fn failed(message: String) -> ToolError {
    ToolError::Failed(message)
}

fn invalid(message: String) -> ToolError {
    ToolError::InvalidArgs(message)
}

/// The names that exist, for an error that helps the model correct itself.
fn available(report: &skills::Report) -> String {
    let mut names: Vec<&str> = report.active().map(|(f, _)| f.name.as_str()).collect();
    names.sort_unstable();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

/// `skill_view`: read a skill's body, or one file it links.
pub struct SkillViewTool {
    roots: Vec<Root>,
    /// `[bots.<name>].skills` (`#509`): the names this run may see. `None` is every root, which is
    /// the human's agent; a set list is exactly those names.
    only: Option<Vec<String>>,
    /// How many bytes of a skill this tool will hand back (`#2014`), from `tools.max_output_bytes`.
    max_bytes: usize,
}

impl SkillViewTool {
    pub fn new(roots: Vec<Root>) -> Self {
        Self {
            roots,
            only: None,
            max_bytes: crate::tools::DEFAULT_OUTPUT_CAP,
        }
    }

    /// Narrow this tool to the skills `only` names, or widen it back with `None`.
    pub fn with_only(mut self, only: Option<Vec<String>>) -> Self {
        self.only = only;
        self
    }

    /// The answer's own byte cap, handed in by whoever knows the configured one (`#2014`).
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    async fn load(&self, args: Value, scope: Option<&CallScope<'_>>) -> Result<String, ToolError> {
        let name = str_arg(&args, "name")?;
        // `#779`: `discover_only` re-reads every `SKILL.md` under every root. On a slow or network
        // filesystem that is a worker held for the length of the walk, and the TUI shares this
        // runtime — so the walk goes to the blocking pool and only the answer comes back.
        let report = {
            let roots = self.roots.clone();
            let only = self.only.clone();
            match tokio::task::spawn_blocking(move || {
                skills::discover_only(&roots, only.as_deref())
            })
            .await
            {
                Ok(report) => report,
                Err(e) => return Err(failed(format!("the skill library could not be read: {e}"))),
            }
        };
        let found = report.get(name).ok_or_else(|| {
            failed(format!(
                "no skill named {name:?}. Available: {}",
                available(&report)
            ))
        })?;
        if let Some(reason) = found.broken_reason() {
            return Err(failed(format!(
                "skill {name:?} is broken and cannot be loaded: {reason} ({})",
                found.path.display()
            )));
        }
        match args.get("path").filter(|v| !v.is_null()) {
            None => Ok(render_skill_scoped(found, self.max_bytes, scope)),
            Some(Value::String(path)) => read_linked_scoped(found, path, self.max_bytes, scope),
            Some(_) => Err(invalid("`path` must be a string".into())),
        }
    }
}

#[async_trait]
impl Tool for SkillViewTool {
    fn name(&self) -> &str {
        "skill_view"
    }

    fn description(&self) -> &str {
        "Load a saved skill by name: its instructions, and the list of files it links. Pass \
`path` (for example `references/api.md`) to read one of those files instead. A skill's scripts \
are run with the `shell` tool, with `cwd` set to the skill's directory."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The skill's name, as listed in the skills index"
                },
                "path": {
                    "type": "string",
                    "description": "A file the skill links, relative to its directory: references/…, scripts/… or templates/…. Omit to read the skill itself."
                }
            },
            "required": ["name"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let name = args["name"].as_str().unwrap_or("?");
        match args["path"].as_str() {
            Some(path) => format!("skill_view {name} {path}"),
            None => format!("skill_view {name}"),
        }
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        self.load(args, None).await
    }

    async fn call_scoped(&self, args: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
        self.load(args, Some(scope)).await
    }
}

/// Append `text` to `out` a line at a time while it fits `budget`, ending with `marker` when it
/// does not; `true` when every line went in.
///
/// `#2321`: `skill_view` formatted a whole body — or a whole linked file — into one string and
/// handed it to [`crate::tools::cap_lines`] to cut. A skill file may be `skills::MAX_SKILL_FILE_BYTES`
/// long, so walking the lines stops the copy at the cap instead of making a second one of the lot.
fn push_capped_with(out: &mut String, text: &str, budget: usize, marker: &str) -> bool {
    let room = budget.saturating_sub(marker.len());
    for line in text.split_inclusive('\n') {
        if out.len() + line.len() > room {
            // The notice starts with its own newline; a trailing one here would leave a blank line.
            // `#2394`: what is already in `out` is cut back into the room as well — a heading that
            // filled the budget left none for the notice, and the answer then ended past `budget`
            // before the line meant to say so was measured.
            let mut keep = out.trim_end_matches('\n').len().min(room);
            while !out.is_char_boundary(keep) {
                keep -= 1;
            }
            out.truncate(keep);
            if !out.ends_with(marker) {
                out.push_str(marker);
            }
            return false;
        }
        out.push_str(line);
    }
    true
}

fn push_capped(out: &mut String, text: &str, budget: usize) -> bool {
    push_capped_with(out, text, budget, crate::tools::TRUNCATION_MARKER)
}

fn skill_already_loaded_note(name: &str, path: Option<&str>, prev_seq: u64) -> String {
    match path {
        Some(path) => format!(
            "# skill: {name} — {path}{SKILL_ALREADY_LOADED_MARKER}{prev_seq} in this session \
             (unchanged on disk); refer to it there."
        ),
        None => format!(
            "# skill: {name}{SKILL_ALREADY_LOADED_MARKER}{prev_seq} in this session \
             (unchanged on disk); refer to it there."
        ),
    }
}

fn spill_marker(spill: Option<&Spill>, full: &str, budget: usize) -> Option<String> {
    let spill = spill?;
    let path = spill.path(full);
    let note = format!(
        "\n[output truncated: the whole {} bytes are in {} — read_file opens it]",
        full.len(),
        path.display()
    );
    if note.len() + 16 <= budget {
        Some(note)
    } else {
        None
    }
}

fn render_skill_full(found: &Found, linked: &[String]) -> String {
    let body = found.skill().map(|s| s.body.as_str()).unwrap_or_default();
    let mut out = format!(
        "# skill: {} ({}, {})\n\n",
        found.name,
        found.source.label(),
        found.dir.display()
    );
    out.push_str(body);
    out.push('\n');
    if !linked.is_empty() {
        out.push_str("\nLinked files (read one with `skill_view` and `path`):\n");
        for file in linked {
            out.push_str("- ");
            out.push_str(file);
            out.push('\n');
        }
    }
    out
}

fn render_skill_capped(
    found: &Found,
    linked: &[String],
    max_bytes: usize,
    marker: &str,
) -> (String, bool) {
    let body = found.skill().map(|s| s.body.as_str()).unwrap_or_default();
    let mut out = format!(
        "# skill: {} ({}, {})\n\n",
        found.name,
        found.source.label(),
        found.dir.display()
    );
    // `#2014`: the body is a file the agent may have written, and the linked list is as long as the
    // directory. Both used to be one unbounded string cut by the caller's cap, with nothing saying
    // which tool had been cut — the room `LINKED_RESERVE` keeps back is for that list, and never more
    // than a quarter of the cap, so a small cap still shows the body rather than only the notice.
    let reserved = if linked.is_empty() {
        0
    } else {
        LINKED_RESERVE.min(max_bytes / 4)
    };
    let mut truncated = false;
    // `#2321`: the body and the list below go in a line at a time, up to the room each has.
    if push_capped_with(&mut out, body, max_bytes.saturating_sub(reserved), marker) {
        out.push('\n');
    } else {
        truncated = true;
    }
    if !linked.is_empty() {
        // `#2394`: the header went in unconditionally, and on a cap small enough that
        // `reserved` drops under its own length the answer crossed `max_bytes` before the first
        // entry was weighed. It is measured like every other line now, and a cap that cannot
        // carry it ends the answer here instead of overrunning.
        if !push_capped_with(
            &mut out,
            "\nLinked files (read one with `skill_view` and `path`):\n",
            max_bytes,
            marker,
        ) {
            return (out, true);
        }
        for file in linked {
            if !push_capped_with(&mut out, &format!("- {file}\n"), max_bytes, marker) {
                return (out, true);
            }
        }
    }
    (out, truncated)
}

fn render_skill_scoped(found: &Found, max_bytes: usize, scope: Option<&CallScope<'_>>) -> String {
    let linked = skills::linked_files(&found.dir);
    let full = render_skill_full(found, &linked);
    let full_fp = crate::memory_bank::fingerprint(&full);
    let spill = scope.and_then(|s| s.run.spill.as_ref());
    let reserved = if linked.is_empty() {
        0
    } else {
        LINKED_RESERVE.min(max_bytes / 4)
    };
    let note = if full.len() > max_bytes {
        spill_marker(spill, &full, max_bytes.saturating_sub(reserved))
    } else {
        None
    };
    let marker = note.as_deref().unwrap_or(crate::tools::TRUNCATION_MARKER);
    let (rendered, truncated) = if full.len() <= max_bytes {
        (full.clone(), false)
    } else {
        render_skill_capped(found, &linked, max_bytes, marker)
    };
    if let Some(scope) = scope {
        let displayed_fp = crate::memory_bank::fingerprint(&rendered);
        if let Some(prev_seq) = scope.find_loaded_skill(&found.name, None, full_fp, displayed_fp) {
            return skill_already_loaded_note(&found.name, None, prev_seq);
        }
    }
    if truncated && note.is_some() {
        if let Some(spill) = spill {
            if spill.write(&full).is_none() {
                return render_skill_capped(
                    found,
                    &linked,
                    max_bytes,
                    crate::tools::TRUNCATION_MARKER,
                )
                .0;
            }
        }
    }
    rendered
}

fn read_linked_scoped(
    found: &Found,
    path: &str,
    max_bytes: usize,
    scope: Option<&CallScope<'_>>,
) -> Result<String, ToolError> {
    let refuse = |why: String| failed(format!("skill {:?}: refused {path:?}: {why}", found.name));
    let resolved = skills::resolve_inside(&found.dir, path).map_err(refuse)?;
    let meta = std::fs::metadata(&resolved).map_err(|e| {
        let linked = skills::linked_files(&found.dir);
        let hint = if linked.is_empty() {
            "this skill links no files".to_string()
        } else {
            format!("it links: {}", linked.join(", "))
        };
        refuse(format!("cannot read it ({e}); {hint}"))
    })?;
    if !meta.is_file() {
        return Err(refuse("it is not a regular file".into()));
    }
    if meta.len() > skills::MAX_SKILL_FILE_BYTES {
        return Err(refuse(format!(
            "it is {} bytes and the limit for a file a skill loads is {}",
            meta.len(),
            skills::MAX_SKILL_FILE_BYTES
        )));
    }
    let bytes = std::fs::read(&resolved).map_err(|e| refuse(format!("cannot read it: {e}")))?;
    let text = String::from_utf8(bytes).map_err(|_| refuse("it is not UTF-8 text".into()))?;
    let header = format!("# skill: {} — {path}\n\n", found.name);
    let mut full = String::with_capacity(header.len() + text.len());
    full.push_str(&header);
    full.push_str(&text);
    let full_fp = crate::memory_bank::fingerprint(&full);
    let spill = scope.and_then(|s| s.run.spill.as_ref());
    let note = if full.len() > max_bytes {
        spill_marker(spill, &full, max_bytes)
    } else {
        None
    };
    let marker = note.as_deref().unwrap_or(crate::tools::TRUNCATION_MARKER);
    let (rendered, truncated) = if full.len() <= max_bytes {
        (full.clone(), false)
    } else {
        let mut out = header.clone();
        // `#2127`: this answer had no ceiling of its own, so a `references/` file past
        // `tools.max_output_bytes` was built in full and then cut by the caller's cap wherever it
        // fell — mid-line, with nothing saying which tool had been cut (`#2014`'s shape, one verb on).
        // `#2321`: the file's lines go in one at a time, so the copy stops at that same ceiling.
        let fit = push_capped_with(&mut out, &text, max_bytes, marker);
        (out, !fit)
    };
    if let Some(scope) = scope {
        let displayed_fp = crate::memory_bank::fingerprint(&rendered);
        if let Some(prev_seq) =
            scope.find_loaded_skill(&found.name, Some(path), full_fp, displayed_fp)
        {
            return Ok(skill_already_loaded_note(&found.name, Some(path), prev_seq));
        }
    }
    if truncated && note.is_some() {
        if let Some(spill) = spill {
            if spill.write(&full).is_none() {
                let mut out = header;
                push_capped(&mut out, &text, max_bytes);
                return Ok(out);
            }
        }
    }
    Ok(rendered)
}

/// `skill_search`: the fourth verb, for the skills the index could not fit (`#350`).
///
/// Deliberately not a router. A matcher that runs before every turn costs a model round trip per
/// turn and buys back fewer tokens than it spends; this costs nothing until the model asks, and
/// the index tells it when asking is worth it. Same shape as `tool_search`: never touches a skill,
/// `allow` policy, and a miss says how many it looked at rather than "nothing found".
pub const SKILL_SEARCH: &str = "skill_search";

/// How many matches one search returns by default, and at most.
const SEARCH_DEFAULT_LIMIT: usize = 8;
const SEARCH_MAX_LIMIT: usize = 20;

pub struct SkillSearchTool {
    roots: Vec<Root>,
    /// See [`SkillViewTool::only`].
    only: Option<Vec<String>>,
    /// How many bytes of matches this tool will hand back (`#2320`), from
    /// `tools.max_output_bytes` — the cap `skill_view` already had (`#2014`).
    max_bytes: usize,
}

impl SkillSearchTool {
    pub fn new(roots: Vec<Root>) -> Self {
        Self {
            roots,
            only: None,
            max_bytes: crate::tools::DEFAULT_OUTPUT_CAP,
        }
    }

    pub fn with_only(mut self, only: Option<Vec<String>>) -> Self {
        self.only = only;
        self
    }

    /// The answer's own byte cap, handed in by whoever knows the configured one (`#2320`).
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Skills matching `query`, best first: the name contains the whole query, then every word in
    /// the name, then every word in the name-or-description, then a tag, then some of the words
    /// ranked by how many matched. Ties break on name, which is stable and therefore reviewable.
    fn ranked<'a>(
        &self,
        active: &'a [(&'a Found, &'a skills::Skill)],
        query: &str,
    ) -> Vec<&'a Found> {
        let query = query.trim().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut scored: Vec<(u8, std::cmp::Reverse<usize>, &Found)> = Vec::new();
        for (found, skill) in active {
            let name = found.name.to_lowercase();
            let description = skill.meta.description.to_lowercase();
            let tags = skill.meta.tags.join(" ").to_lowercase();
            let text = format!("{name} {description} {tags}");
            if words.is_empty() {
                scored.push((5, std::cmp::Reverse(0), found));
                continue;
            }
            let in_name = words.iter().filter(|w| name.contains(**w)).count();
            let in_text = words.iter().filter(|w| text.contains(**w)).count();
            let in_tags = words.iter().filter(|w| tags.contains(**w)).count();
            let tier = if name.contains(&query) {
                0
            } else if in_name == words.len() {
                1
            } else if in_text == words.len() {
                2
            } else if in_tags > 0 {
                3
            } else if in_text > 0 {
                4
            } else {
                continue;
            };
            scored.push((tier, std::cmp::Reverse(in_name + in_text), found));
        }
        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.name.cmp(&b.2.name))
        });
        scored.into_iter().map(|(_, _, found)| found).collect()
    }
}

#[async_trait]
impl Tool for SkillSearchTool {
    fn name(&self) -> &str {
        SKILL_SEARCH
    }

    fn description(&self) -> &str {
        "Find a skill the index did not have room to list: keyword search over every skill's \
name, description and tags. Use it when the index says skills were left out, then call \
`skill_view` on the one that fits. A skill already named in the index needs neither."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "query":{"type":"string","description":"Words from the task: a subject, a tool name, a format. Empty lists every skill that loaded."},
            "limit":{"type":"integer","description":format!("How many to return at most. Default {SEARCH_DEFAULT_LIMIT}, maximum {SEARCH_MAX_LIMIT}.")}
        },"required":[]})
    }

    fn describe_call(&self, args: &Value) -> String {
        format!(
            "skill_search {:?}",
            args["query"].as_str().unwrap_or("(everything)")
        )
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        false
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let query = args["query"].as_str().unwrap_or("").to_string();
        let limit = args["limit"]
            .as_u64()
            .map(|n| (n as usize).clamp(1, SEARCH_MAX_LIMIT))
            .unwrap_or(SEARCH_DEFAULT_LIMIT);

        // Fresh on every call, like `skill_view`: a skill created a moment ago is findable, and
        // the index in the prompt (built once per agent) is the only thing that waits. Off the
        // worker for the reason `skill_view` gives (`#779`).
        let report = {
            let roots = self.roots.clone();
            let only = self.only.clone();
            match tokio::task::spawn_blocking(move || {
                skills::discover_only(&roots, only.as_deref())
            })
            .await
            {
                Ok(report) => report,
                Err(e) => return Err(failed(format!("the skill library could not be read: {e}"))),
            }
        };
        let active: Vec<(&Found, &skills::Skill)> = report.active().collect();
        if active.is_empty() {
            return Ok(format!(
                "No skills loaded from {} root(s), so there is nothing to find.",
                self.roots.len()
            ));
        }
        let found = self.ranked(&active, &query);
        if found.is_empty() {
            // A miss says how much was looked at: "nothing found" alone reads like an empty box.
            return Ok(format!(
                "Nothing matched {query:?} among {} skill(s) that loaded. Try fewer words, or \
                 the name of the tool or format the task uses.",
                active.len()
            ));
        }
        // `#2772`: the header claimed `({limit} shown)` while the byte-cap loop below could still
        // break early — so a truncated list over-reported what it showed. Collect the entries that
        // fit first, then write the count that is actually in the output.
        //
        // `#2320`: the footer and the truncation notice are weighed before the first entry is
        // appended, so a page of long descriptions stops at the cap on a line boundary, naming the
        // cut, instead of being cut mid-line by the registry with nothing said.
        let footer = "\n\n`skill_view` loads one by name.";
        let prefix_len = format!(
            "{} of {} skill(s) matched ({} shown):",
            found.len(),
            active.len(),
            limit
        )
        .len();
        let room = self
            .max_bytes
            .saturating_sub(footer.len() + crate::tools::TRUNCATION_MARKER.len() + prefix_len);
        let mut entries: Vec<String> = Vec::new();
        let mut used = 0usize;
        let mut cut = false;
        for found in found.iter().take(limit) {
            let skill = found.skill().expect("active() yields loaded skills only");
            let entry = format!("\n{}", skills::entry_line(&skill.meta));
            if used + entry.len() > room {
                cut = true;
                break;
            }
            used += entry.len();
            entries.push(entry);
        }
        let shown = entries.len();
        let mut out = format!("{} of {} skill(s) matched", found.len(), active.len());
        if found.len() > limit || shown < found.len() {
            out.push_str(&format!(" ({shown} shown)"));
        }
        out.push(':');
        for entry in &entries {
            out.push_str(entry);
        }
        out.push_str(footer);
        if cut {
            // The notice begins with its own newline: a trailing one here would leave a blank line
            // between the footer and the sentence naming the cut.
            let keep = out.trim_end_matches('\n').len();
            out.truncate(keep);
            out.push_str(crate::tools::TRUNCATION_MARKER);
        }
        Ok(out)
    }
}

/// `skill_manage`: create a skill, patch one, or write a file under its `references/`,
/// `scripts/` or `templates/`.
#[derive(Clone)]
pub struct SkillManageTool {
    roots: Vec<Root>,
    /// See [`SkillViewTool::only`]. A skill this tool creates is not in the list, so it is written
    /// to disk and stays out of the bot's index until its declaration names it — the point of a
    /// list is that the run cannot grow its own reach.
    only: Option<Vec<String>>,
}

impl SkillManageTool {
    pub fn new(roots: Vec<Root>) -> Self {
        Self { roots, only: None }
    }

    pub fn with_only(mut self, only: Option<Vec<String>>) -> Self {
        self.only = only;
        self
    }

    /// The action itself, synchronous: `call` runs it on the blocking pool (`#779`).
    fn dispatch(&self, args: &Value) -> Result<String, ToolError> {
        match str_arg(args, "action")? {
            "create" => self.create(args),
            "patch" => self.patch(args),
            "write_file" => self.write_file(args),
            other => Err(invalid(format!(
                "unknown action {other:?}: use create, patch or write_file"
            ))),
        }
    }

    /// The file a `patch` call would write, resolved the way `patch` resolves it (`#2128`).
    ///
    /// The edit lock is keyed on the file, so the path has to be known before the read it protects
    /// — `patch` itself cannot take the lock, because it runs on the blocking pool where an async
    /// mutex cannot be awaited.
    fn patch_target(&self, args: &Value) -> Result<PathBuf, ToolError> {
        let name = str_arg(args, "name")?;
        let rel = match args.get("path").filter(|v| !v.is_null()) {
            None => SKILL_FILE,
            Some(Value::String(rel)) => rel.as_str(),
            Some(_) => return Err(invalid("`path` must be a string".into())),
        };
        let (_, target) = self.writable(name, rel)?;
        Ok(target)
    }

    fn create(&self, args: &Value) -> Result<String, ToolError> {
        let name = str_arg(args, "name")?;
        let description = str_arg(args, "description")?;
        let body = str_arg(args, "body")?;
        validate_name(name)?;
        if description.trim().is_empty() || description.contains(['\n', '\r']) {
            return Err(invalid(
                "`description` must be one non-empty line: it is what the skills index shows"
                    .into(),
            ));
        }
        if body.len() > MAX_WRITE_BYTES {
            return Err(invalid(format!(
                "`body` is {} bytes; the limit is {MAX_WRITE_BYTES}",
                body.len()
            )));
        }
        let root = skills::user_root(&self.roots).ok_or_else(|| {
            failed("cannot create a skill: there is no user skills directory (is HOME set?)".into())
        })?;

        let report = skills::discover_only(&self.roots, self.only.as_deref());
        if let Some(existing) = report.found.iter().find(|f| f.name == name) {
            return Err(failed(format!(
                "a skill named {name:?} already exists at {} ({}); `create` never overwrites. \
Use `patch` to change it, or choose another name",
                existing.path.display(),
                existing.source.label()
            )));
        }

        let text = format!(
            "---\nname: {name}\ndescription: \"{}\"\n---\n\n{}\n",
            description.replace('\\', "\\\\").replace('"', "\\\""),
            body.trim()
        );
        // The text we are about to write has to load as the skill the caller described.
        match skills::parse(&text) {
            Ok(skill)
                if skill.meta.name == name && skill.meta.description == description.trim() => {}
            Ok(_) => {
                return Err(invalid(
                    "the description did not survive being written as frontmatter; simplify it"
                        .into(),
                ))
            }
            Err(reason) => return Err(invalid(format!("this would be a broken skill: {reason}"))),
        }

        let dir = root.dir.join(name);
        std::fs::create_dir_all(&root.dir)
            .map_err(|e| failed(format!("cannot create {}: {e}", root.dir.display())))?;
        // `create_dir` fails when the directory exists, which makes the check above atomic: two
        // creates of one name cannot both succeed.
        std::fs::create_dir(&dir).map_err(|e| {
            failed(format!(
                "cannot create {}: {e} (a directory of that name may already exist)",
                dir.display()
            ))
        })?;
        let path = dir.join(SKILL_FILE);
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut f| f.write_all(text.as_bytes()));
        if let Err(e) = written {
            let _ = std::fs::remove_dir(&dir);
            return Err(failed(format!("cannot write {}: {e}", path.display())));
        }
        Ok(format!(
            "created skill {name:?} ({}) at {}\nIt is loadable now with `skill_view`; the skills index in the prompt picks it up next session.",
            root.source.label(),
            path.display()
        ))
    }

    fn patch(&self, args: &Value) -> Result<String, ToolError> {
        let name = str_arg(args, "name")?;
        // `#1833`: the same two spellings `memory` accepts, because one harness that asks for
        // `old_string` on one surface and `old` on the other is how a model learns to retry a
        // refused call forever. `old` wins when both are present.
        let old =
            match args.get("old").or_else(|| args.get("old_string")) {
                Some(Value::String(old)) => old.as_str(),
                None | Some(Value::Null) => return Err(invalid(
                    "patch needs the text to replace: `old` (also read as `old_string`); copy it \
                     exactly out of `skill_view`"
                        .into(),
                )),
                Some(_) => {
                    return Err(invalid(
                        "`old` must be a string (also read as `old_string`); copy the text from \
                     `skill_view`"
                            .into(),
                    ))
                }
            };
        // An argument that is present but of the wrong type is an error: reading it as "absent"
        // would turn a malformed `new` into a silent deletion.
        let new =
            match args
                .get("new")
                .filter(|v| !v.is_null())
                .or_else(|| args.get("new_string").filter(|v| !v.is_null()))
            {
                None => "",
                Some(Value::String(new)) => new.as_str(),
                Some(_) => return Err(invalid(
                    "`new` must be a string (also read as `new_string`); omit it to delete `old`"
                        .into(),
                )),
            };
        let rel = match args.get("path").filter(|v| !v.is_null()) {
            None => SKILL_FILE,
            Some(Value::String(rel)) => rel.as_str(),
            Some(_) => return Err(invalid("`path` must be a string".into())),
        };
        if old.is_empty() {
            return Err(invalid("`old` must not be empty".into()));
        }
        let (found, target) = self.writable(name, rel)?;
        // `#844`: `./SKILL.md` folds to `SKILL.md` for resolution but not for this comparison, so a
        // `./` prefix walked past the validation gate below.
        let rel_is_skill_md = normalised_rel(rel) == SKILL_FILE;
        // `#844`: the same reading rules `skill_view` uses. Without them a FIFO inside a skill
        // blocked a blocking-pool thread forever and an oversized file was read whole into memory.
        let meta = std::fs::symlink_metadata(&target)
            .map_err(|e| failed(format!("cannot read {}: {e}", target.display())))?;
        if !meta.is_file() {
            return Err(failed(format!(
                "{} is not a regular file (skill {name:?})",
                target.display()
            )));
        }
        if meta.len() > skills::MAX_SKILL_FILE_BYTES {
            return Err(failed(format!(
                "{} is {} bytes and the limit for a file a skill loads is {}",
                target.display(),
                meta.len(),
                skills::MAX_SKILL_FILE_BYTES
            )));
        }
        let current = std::fs::read(&target)
            .map_err(|e| failed(format!("cannot read {}: {e}", target.display())))?;
        let current = String::from_utf8(current)
            .map_err(|_| failed(format!("{} is not UTF-8 text", target.display())))?;
        // The same matcher `patch` uses, so the two cannot forgive different things: exact
        // first, then indentation-blind, and never a second place.
        let locations = patch_tool::hits(&current, old);
        match locations.len() {
            1 => {}
            0 => {
                return Err(failed(format!(
                    "`old` does not occur in {} (skill {name:?}); view it with `skill_view` and copy the text exactly",
                    target.display()
                )))
            }
            n => {
                return Err(failed(format!(
                    "`old` occurs {n} times in {} (skill {name:?}); include more surrounding text so it matches once",
                    target.display()
                )))
            }
        }
        // `#1954`: a relaxed (indentation-blind) match spans the file's own line start, so splicing
        // `new` verbatim would write the caller's indentation into the file — the silent change of
        // meaning `Patch::call` re-indents against. Same matcher, same re-indent.
        let replacement = patch_tool::reindent(&current, &locations, old, new)?;
        let updated = patch_tool::splice(&current, &locations, &replacement);
        // `#2018`: `create` and `write_file` both refuse a body over `MAX_WRITE_BYTES`, and `patch`
        // used to write a splice of any size. The bound is on what would be written, because `new`
        // replaces `old` and can be much larger than the file it lands in.
        if updated.len() > MAX_WRITE_BYTES {
            return Err(invalid(format!(
                "this patch would write {} bytes into {rel}; the limit is {MAX_WRITE_BYTES}. \
                 Nothing was written",
                updated.len()
            )));
        }
        if rel_is_skill_md {
            match skills::parse(&updated) {
                Err(reason) if found.skill().is_some() => {
                    return Err(failed(format!(
                    "refused: this patch would break skill {name:?}: {reason}. Nothing was written"
                )))
                }
                Ok(skill) if skill.meta.name != found.name => {
                    return Err(failed(format!(
                    "refused: this patch would rename skill {name:?} to {:?}. Nothing was written",
                    skill.meta.name
                )))
                }
                _ => {}
            }
        }
        replace_file(&target, &updated)?;
        Ok(format!(
            "patched {rel} of skill {name:?}: wrote {}",
            target.display()
        ))
    }

    fn write_file(&self, args: &Value) -> Result<String, ToolError> {
        let name = str_arg(args, "name")?;
        let rel = str_arg(args, "path")?;
        let content = str_arg(args, "content")?;
        if content.len() > MAX_WRITE_BYTES {
            return Err(invalid(format!(
                "`content` is {} bytes; the limit is {MAX_WRITE_BYTES}",
                content.len()
            )));
        }
        let (found, target) = self.writable(name, rel)?;
        if normalised_rel(rel) == SKILL_FILE {
            return Err(invalid(
                "use `patch` to change SKILL.md; `write_file` is for references/, scripts/ and templates/".into(),
            ));
        }
        let existed = match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(failed(format!(
                    "skill {:?}: refused {rel:?}: it is a symlink, and a write through one could land outside the skill",
                    found.name
                )))
            }
            Ok(meta) if meta.is_dir() => {
                return Err(failed(format!(
                    "skill {:?}: refused {rel:?}: it is a directory",
                    found.name
                )))
            }
            Ok(_) => true,
            Err(_) => false,
        };
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| failed(format!("cannot create {}: {e}", parent.display())))?;
        }
        replace_file(&target, content)?;
        Ok(format!(
            "{} {rel} of skill {name:?} ({} bytes): wrote {}",
            if existed { "replaced" } else { "created" },
            content.len(),
            target.display()
        ))
    }

    /// The skill `name` and the file `rel` inside it, if both may be written: the skill must
    /// exist and not belong to a plugin, and the file must be `SKILL.md` or sit under one of
    /// the supporting directories.
    fn writable(&self, name: &str, rel: &str) -> Result<(Found, PathBuf), ToolError> {
        let report = skills::discover_only(&self.roots, self.only.as_deref());
        let found = report.get(name).ok_or_else(|| {
            failed(format!(
                "no skill named {name:?}. Available: {}. Use `create` to make one",
                available(&report)
            ))
        })?;
        if let Source::Plugin(plugin) = &found.source {
            return Err(failed(format!(
                "skill {name:?} belongs to plugin {plugin:?} ({}); a plugin's files are not edited from here",
                found.dir.display()
            )));
        }
        let refuse = |why: &str| failed(format!("skill {name:?}: refused {rel:?}: {why}"));
        let normalised = normalised_rel(rel);
        let mut parts = normalised.split('/').filter(|p| !p.is_empty());
        let first = parts.next().unwrap_or("");
        let rest = parts.count();
        let allowed =
            (first == SKILL_FILE && rest == 0) || (SUPPORT_DIRS.contains(&first) && rest >= 1);
        if !allowed {
            return Err(refuse(
                "only SKILL.md and files under references/, scripts/ and templates/ can be written",
            ));
        }
        let target = skills::resolve_inside(&found.dir, rel).map_err(|why| refuse(&why))?;
        Ok((found.clone(), target))
    }
}

#[async_trait]
impl Tool for SkillManageTool {
    fn name(&self) -> &str {
        "skill_manage"
    }

    fn description(&self) -> &str {
        "Save or improve a skill — a reusable procedure for a kind of task. `create` makes a new \
skill (name, description, body); it refuses a name that exists. `patch` replaces one exact \
occurrence of `old` with `new` in SKILL.md or in a supporting file. `write_file` writes a file \
under the skill's references/, scripts/ or templates/. Each reports the path it wrote."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "patch", "write_file"],
                    "description": "create a new skill; patch text in an existing one; or write a supporting file"
                },
                "name": {
                    "type": "string",
                    "description": "The skill's name: letters, digits, `-` and `_`"
                },
                "description": {
                    "type": "string",
                    "description": "For create: one line saying what the skill is for and when to use it"
                },
                "body": {
                    "type": "string",
                    "description": "For create: the instructions, in Markdown"
                },
                "old": {
                    "type": "string",
                    "description": "For patch: the exact text to replace; it must occur once"
                },
                "new": {
                    "type": "string",
                    "description": "For patch: the replacement (omit to delete `old`)"
                },
                // `#1833`: advertised because they are read — a model that reached for the harness
                // spelling should not have to be told by a refusal that this surface takes it.
                "old_string": {
                    "type": "string",
                    "description": "For patch: the same thing as `old`, under the name the harness uses"
                },
                "new_string": {
                    "type": "string",
                    "description": "For patch: the same thing as `new`, under the name the harness uses"
                },
                "path": {
                    "type": "string",
                    "description": "For patch: the file to change (default SKILL.md). For write_file: where to write, under references/, scripts/ or templates/"
                },
                "content": {
                    "type": "string",
                    "description": "For write_file: the file's whole content"
                }
            },
            "required": ["action", "name"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let action = args["action"].as_str().unwrap_or("?");
        let name = args["name"].as_str().unwrap_or("?");
        let short =
            |key: &str| -> String { args[key].as_str().unwrap_or("").chars().take(60).collect() };
        // `#1955`: `patch` reads `old_string`/`new_string` as aliases of `old`/`new` (`#1833`), so
        // the card has to read them too — it used to show `"" -> ""` for an aliased call, hiding the
        // replacement from the person approving it. `old` wins when both are present, as in `patch`.
        let aliased = |key: &str, alias: &str| -> String {
            args.get(key)
                .filter(|v| !v.is_null())
                .or_else(|| args.get(alias))
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(60)
                .collect()
        };
        match action {
            "create" => {
                let at = skills::user_root(&self.roots)
                    .map(|r| r.dir.join(name).join(SKILL_FILE).display().to_string())
                    .unwrap_or_else(|| "?".into());
                let body = args["body"].as_str().unwrap_or("");
                format!(
                    "skill_manage create {name} at {at} ({:?}, {} chars of body, opens {:?})",
                    short("description"),
                    body.chars().count(),
                    opening(body, 80)
                )
            }
            "patch" => format!(
                "skill_manage patch {name} {}: {:?} -> {:?}",
                args["path"].as_str().unwrap_or(SKILL_FILE),
                aliased("old", "old_string"),
                aliased("new", "new_string")
            ),
            "write_file" => {
                let path = args["path"].as_str().unwrap_or("?");
                let content = args["content"].as_str().unwrap_or("");
                // A file under `scripts/` is a program `shell` will run later with no prompt, so
                // its opening line is the thing the person is actually approving (`#427`).
                // Normalised first (#779): `./scripts/run.py` and `scripts\run.py` do land in
                // `scripts/`, and the raw string check missed exactly the case the prompt exists
                // to warn about.
                let normalised = normalised_rel(path);
                let runs = if normalised.starts_with("scripts/") || normalised.ends_with(".sh") {
                    " — a script: `shell` can run it without asking again"
                } else {
                    ""
                };
                format!(
                    "skill_manage write_file {name} {path} ({} bytes, opens {:?}){runs}",
                    content.len(),
                    opening(content, 80)
                )
            }
            _ => format!("skill_manage {action} {name}"),
        }
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        // `#779`: every action here walks the skill library and then writes, all of it synchronous.
        // One hop to the blocking pool, so a slow disk cannot hold the runtime a TUI frame shares.
        //
        // `#2128`: `patch` is a read-modify-write, and two of them on one file both read the
        // pre-edit text, so the second rename dropped the first patch while both answered
        // "patched". The lock `Patch::call` takes is taken here, on the async side, and moved into
        // the blocking hop so it is held from before the read to after the rename. `create` and
        // `write_file` need none: they write a whole file and read nothing first.
        let edit = match args.get("action").and_then(Value::as_str) {
            Some("patch") => {
                let probe = self.clone();
                let probe_args = args.clone();
                let resolved =
                    tokio::task::spawn_blocking(move || probe.patch_target(&probe_args)).await;
                let target = match resolved {
                    Ok(Ok(target)) => target,
                    // The refusal `patch` would have given; nothing was read or written.
                    Ok(Err(e)) => return Err(e),
                    Err(e) => {
                        return Err(failed(format!(
                            "the skill library could not be written: {e}"
                        )))
                    }
                };
                Some(crate::tools::lock_for_edit(&target).await)
            }
            _ => None,
        };
        let this = self.clone();
        match tokio::task::spawn_blocking(move || {
            let _held = edit;
            this.dispatch(&args)
        })
        .await
        {
            Ok(result) => result,
            Err(e) => Err(failed(format!(
                "the skill library could not be written: {e}"
            ))),
        }
    }
}

/// The opening of some content, whitespace collapsed and clipped, for an approval summary.
///
/// A person approving a write is deciding what will exist on disk; a byte count is not that. Runs
/// of whitespace become one space so the first line of a script is not swallowed by indentation,
/// and the clip is by `char`, never by byte, so it cannot split one (`#427`).
fn opening(content: &str, max: usize) -> String {
    let collapsed = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut clipped: String = collapsed.chars().take(max).collect();
    if collapsed.chars().count() > max {
        clipped.push('…');
    }
    clipped
}

/// A skill file path as `writable` sees it: `\` is a separator and `.`/empty segments fold away,
/// so `./scripts/x` and `scripts\x` name the same file as `scripts/x`. `..` is kept, because it is
/// refused rather than folded: a path that climbs out of the skill is not silently repaired into
/// one that stays inside it.
fn normalised_rel(rel: &str) -> String {
    rel.replace('\\', "/")
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn validate_name(name: &str) -> Result<(), ToolError> {
    let ok = !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "{name:?} is not a usable skill name: use 1 to {MAX_NAME_CHARS} letters, digits, `-` or `_`"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn root(dir: &Path) -> Vec<Root> {
        vec![Root {
            source: Source::Shared,
            dir: dir.join("skills"),
        }]
    }

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn backup(dir: &Path) {
        let skill = dir.join("skills/backup");
        write(
            &skill.join("SKILL.md"),
            "---\nname: backup\ndescription: back things up\n---\nRun the script.\n",
        );
        write(&skill.join("references/layout.md"), "the layout");
        write(&skill.join("scripts/backup.sh"), "echo hi");
    }

    fn err(result: Result<String, ToolError>) -> String {
        result.unwrap_err().to_string()
    }

    /// `#844`: `./SKILL.md` resolves to `SKILL.md` and used to walk past both gates — `write_file`
    /// overwrote the skill's own file, and `patch` skipped the parse check that stops a broken
    /// frontmatter or a renamed skill.
    #[tokio::test]
    async fn a_dot_slash_skill_md_is_the_same_file_the_gates_protect() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let tool = SkillManageTool::new(root(tmp.path()));

        let why = err(tool
            .call(serde_json::json!({
                "action": "write_file",
                "name": "backup",
                "path": "./SKILL.md",
                "content": "gone"
            }))
            .await);
        assert!(why.contains("use `patch`"), "{why}");
        assert!(
            std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md"))
                .unwrap()
                .contains("name: backup"),
            "the skill's own file is untouched"
        );

        // A patch through the same path may not break the frontmatter: with the name gone the
        // skill no longer parses, and the gate has to refuse before anything is written.
        let before = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();
        let why = err(tool
            .call(serde_json::json!({
                "action": "patch",
                "name": "backup",
                "path": "./SKILL.md",
                "old": "name: backup",
                "new": ""
            }))
            .await);
        assert!(why.contains("refused"), "the parse gate refused: {why}");
        let after = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();
        assert_eq!(before, after, "nothing was written");
    }

    /// `#350`: the fourth verb. A skill the index could not name is still reachable by words from
    /// the task, and a miss says how much it looked at instead of "nothing found".
    #[tokio::test]
    async fn skill_search_finds_a_skill_the_index_could_not_name_and_says_what_it_scanned() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, description) in [
            ("pipeline-step-01", "stage one of the media pipeline"),
            ("pipeline-step-31", "stage thirty-one of the media pipeline"),
            ("pipeline-step-40", "the last stage of the media pipeline"),
            ("ledger", "write a ledger entry"),
        ] {
            write(
                &tmp.path().join(format!("skills/{name}/SKILL.md")),
                &format!(
                    "---\nname: {name}\ndescription: {description}\ntags: [media]\n---\nBody.\n"
                ),
            );
        }
        let tool = SkillSearchTool::new(root(tmp.path()));

        // The whole point: the index has no room for step 31, and search finds it anyway.
        let (index, _) = skills::index(
            &skills::discover(&root(tmp.path())),
            // Room for the preamble and one entry, so `pipeline-step-31` is provably not listed.
            skills::PREAMBLE.chars().count() + 60,
        );
        let listed = index.map(|i| i.names).unwrap_or_default();
        assert!(
            !listed.iter().any(|n| n == "pipeline-step-31"),
            "{listed:?}"
        );

        let out = tool
            .call(json!({"query": "media pipeline stage thirty-one"}))
            .await
            .unwrap();
        assert!(out.contains("pipeline-step-31"), "{out}");
        assert!(out.contains("of 4 skill(s) matched"), "the count: {out}");

        // A tag is words too — the index does not carry tags, search does.
        let out = tool.call(json!({"query": "media"})).await.unwrap();
        assert_eq!(out.matches("pipeline-step").count(), 3, "{out}");

        // A name beats a description, and the limit is honoured.
        let out = tool.call(json!({"query": "ledger"})).await.unwrap();
        assert!(out.starts_with("1 of 4"), "{out}");

        // A miss names the corpus: "nothing found" alone reads like an empty box.
        let out = tool.call(json!({"query": "kubernetes"})).await.unwrap();
        assert!(out.contains("Nothing matched"), "{out}");
        assert!(out.contains("among 4 skill(s)"), "{out}");
    }

    #[tokio::test]
    async fn viewing_a_skill_returns_its_body_and_lists_the_files_it_links() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let out = SkillViewTool::new(root(tmp.path()))
            .call(json!({"name": "backup"}))
            .await
            .unwrap();
        assert!(out.contains("Run the script."), "{out}");
        assert!(
            !out.contains("description:"),
            "the frontmatter is not the body: {out}"
        );
        assert!(out.contains("- references/layout.md"), "{out}");
        assert!(out.contains("- scripts/backup.sh"), "{out}");
    }

    /// `#2014`: a skill body is a file the agent may have written, so `skill_view` caps its own answer
    /// on a line boundary — the whole thing used to be built and then cut by the caller's cap.
    #[tokio::test]
    async fn a_long_skill_body_is_capped_where_it_is_built() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let body = "line of the procedure\n".repeat(2000);
        write(
            &tmp.path().join("skills/backup/SKILL.md"),
            &format!("---\nname: backup\ndescription: Run the script.\n---\n{body}"),
        );
        let out = SkillViewTool::new(root(tmp.path()))
            .with_max_bytes(2048)
            .call(json!({"name": "backup"}))
            .await
            .unwrap();
        assert!(out.len() <= 2048, "{} bytes", out.len());
        assert!(
            out.contains("[output truncated]"),
            "the cut is named: {out}"
        );
        assert!(
            out.starts_with("# skill: backup"),
            "the head is kept: {out}"
        );
        assert!(
            out.contains("Linked files"),
            "the list of files it links survives the body's cap: {out}"
        );
    }

    /// `#2772`: the header said `({limit} shown)` before the byte-cap loop ran, so a truncated
    /// answer over-reported how many skills it actually showed. The count in the header is now the
    /// number of entries that fit, and it matches the entries present.
    #[tokio::test]
    async fn the_shown_count_in_the_header_is_the_number_of_entries_actually_in_the_answer() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..20 {
            let name = format!("pipeline-step-{i:02}");
            write(
                &tmp.path().join(format!("skills/{name}/SKILL.md")),
                &format!(
                    "---\nname: {name}\ndescription: {}\ntags: [media]\n---\nBody.\n",
                    "the same long description of the media pipeline "
                        .repeat(4)
                        .trim_end()
                ),
            );
        }
        let out = SkillSearchTool::new(root(tmp.path()))
            .with_max_bytes(600)
            .call(json!({"query": "media pipeline", "limit": 10}))
            .await
            .unwrap();
        assert!(
            out.contains("[output truncated]"),
            "the premise: the answer was cut by the cap: {out}"
        );
        let header = out.lines().next().unwrap_or_default();
        let claimed: usize = header
            .rsplit_once("(")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no `(N shown)` in the header: {header}"));
        let entries = out.matches("\n- pipeline-step-").count();
        assert_eq!(
            claimed, entries,
            "the header claims {claimed} shown but {entries} entries are in the answer: {out}"
        );
        assert!(
            claimed < 10,
            "the answer was cut, so the count must be below the limit: {out}"
        );

        // The other side: when everything fits, the header still counts correctly.
        let whole = SkillSearchTool::new(root(tmp.path()))
            .with_max_bytes(64 * 1024)
            .call(json!({"query": "media pipeline", "limit": 5}))
            .await
            .unwrap();
        let whole_header = whole.lines().next().unwrap_or_default();
        assert!(
            whole_header.contains("(5 shown)"),
            "five of twenty with room for all five: {whole_header}"
        );
    }

    /// `#2394`: the `Linked files` header is a line of the answer like any other, weighed against
    /// `max_bytes` before it goes in — it used to be pushed unconditionally, so on a cap small
    /// enough that `reserved = max_bytes / 4` drops under the header's own length the answer ended
    /// past its ceiling before the first entry was measured. The band is swept rather than one
    /// budget guessed: the header's room moves with the skill's own path.
    #[tokio::test]
    async fn a_small_cap_never_ends_past_max_bytes_on_the_linked_header() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let body = "line of the procedure\n".repeat(500);
        write(
            &tmp.path().join("skills/backup/SKILL.md"),
            &format!("---\nname: backup\ndescription: Run the script.\n---\n{body}"),
        );
        for max_bytes in 96..=400 {
            let out = SkillViewTool::new(root(tmp.path()))
                .with_max_bytes(max_bytes)
                .call(json!({"name": "backup"}))
                .await
                .unwrap();
            // The `# skill:` heading has no cap of its own; a cap it does not fit is a different
            // question from this one.
            if out.lines().next().map_or(0, |line| line.len() + 1) >= max_bytes {
                continue;
            }
            assert!(
                out.len() <= max_bytes,
                "{max_bytes}-byte cap, {} bytes returned: {out}",
                out.len()
            );
        }
    }

    /// `#2321`: the body and the linked file are appended a line at a time, so the line that would
    /// cross the cap is never taken — the copy stops there, on a line boundary, and the notice says
    /// the answer was cut.
    #[test]
    fn a_skill_body_is_appended_a_line_at_a_time_up_to_the_cap() {
        let mut out = String::from("# skill: x\n\n");
        let long = "line of the procedure\n".repeat(100);
        assert!(!push_capped(&mut out, &long, 200));
        assert!(out.len() <= 200, "{} bytes: {out}", out.len());
        assert!(
            out.ends_with("procedure\n[output truncated]"),
            "cut on a line boundary and named: {out:?}"
        );
        // A body that fits goes in byte for byte, and the caller keeps its own newline.
        let mut short = String::new();
        assert!(push_capped(&mut short, "one\ntwo", 100));
        assert_eq!(short, "one\ntwo");
    }

    /// `#2320`: `skill_search` caps its own answer, like `skill_view` — the entries stop at the
    /// budget with the cut named, instead of the registry cutting the string mid-line.
    #[tokio::test]
    async fn a_skill_search_answers_inside_its_own_byte_cap() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..20 {
            let name = format!("pipeline-step-{i:02}");
            write(
                &tmp.path().join(format!("skills/{name}/SKILL.md")),
                &format!(
                    "---\nname: {name}\ndescription: {}\ntags: [media]\n---\nBody.\n",
                    "the same long description of the media pipeline "
                        .repeat(4)
                        .trim_end()
                ),
            );
        }
        let out = SkillSearchTool::new(root(tmp.path()))
            .with_max_bytes(600)
            .call(json!({"query": "media pipeline", "limit": 20}))
            .await
            .unwrap();
        assert!(out.len() <= 600, "{} bytes: {out}", out.len());
        assert!(
            out.ends_with("[output truncated]"),
            "the cut is named: {out}"
        );
        assert!(out.contains("pipeline-step-00"), "the head survives: {out}");
        assert!(
            !out.contains("pipeline-step-19"),
            "the tail is never appended: {out}"
        );
    }

    #[tokio::test]
    async fn a_linked_file_is_readable_and_parent_traversal_is_refused_naming_the_skill() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        write(&tmp.path().join("secret.txt"), "not yours");
        let tool = SkillViewTool::new(root(tmp.path()));

        let out = tool
            .call(json!({"name": "backup", "path": "references/layout.md"}))
            .await
            .unwrap();
        assert!(out.contains("the layout"), "{out}");

        for path in ["../../secret.txt", "references/../../../secret.txt"] {
            let message = err(tool.call(json!({"name": "backup", "path": path})).await);
            assert!(message.contains("backup"), "names the skill: {message}");
            assert!(message.contains("`..`"), "gives the reason: {message}");
        }
        let message = err(tool
            .call(json!({"name": "backup", "path": "/etc/passwd"}))
            .await);
        assert!(message.contains("absolute"), "{message}");
    }

    #[tokio::test]
    async fn a_symlink_that_leaves_the_skill_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let outside = tmp.path().join("outside");
        write(&outside.join("loot.txt"), "loot");
        let skill = tmp.path().join("skills/backup");
        std::os::unix::fs::symlink(&outside, skill.join("references/out")).unwrap();
        std::os::unix::fs::symlink(outside.join("loot.txt"), skill.join("references/loot"))
            .unwrap();

        let tool = SkillViewTool::new(root(tmp.path()));
        for path in ["references/out/loot.txt", "references/loot"] {
            let message = err(tool.call(json!({"name": "backup", "path": path})).await);
            assert!(
                message.contains("outside the skill's directory"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_skill_lists_what_exists_and_a_broken_one_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        write(
            &tmp.path().join("skills/bad/SKILL.md"),
            "---\ndescription: x\n---\nbody\n",
        );
        let tool = SkillViewTool::new(root(tmp.path()));

        let message = err(tool.call(json!({"name": "nope"})).await);
        assert!(message.contains("Available: backup"), "{message}");

        let message = err(tool.call(json!({"name": "bad"})).await);
        assert!(
            message.contains("broken") && message.contains("name"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_linked_file_over_the_size_limit_is_refused_rather_than_read() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let big = tmp.path().join("skills/backup/templates/big.txt");
        write(&big, &"x".repeat(skills::MAX_SKILL_FILE_BYTES as usize + 1));
        let tool = SkillViewTool::new(root(tmp.path()));
        let message = err(tool
            .call(json!({"name": "backup", "path": "templates/big.txt"}))
            .await);
        assert!(message.contains("limit"), "{message}");
        assert!(message.contains("backup"), "names the skill: {message}");
    }

    /// `#2127`: a linked file past `tools.max_output_bytes` was built whole and cut by the caller —
    /// mid-line, with nothing saying which tool had been cut. It is capped where it is built, the
    /// way the skill body already is (`#2014`).
    #[tokio::test]
    async fn a_linked_file_past_the_cap_is_capped_where_it_is_built() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        write(
            &tmp.path().join("skills/backup/references/layout.md"),
            &"a line of the reference\n".repeat(400),
        );
        let out = SkillViewTool::new(root(tmp.path()))
            .with_max_bytes(1024)
            .call(json!({"name": "backup", "path": "references/layout.md"}))
            .await
            .unwrap();
        assert!(out.len() <= 1024, "{} bytes", out.len());
        assert!(
            out.contains("[output truncated]"),
            "the cut is named: {out}"
        );
        assert!(
            out.starts_with("# skill: backup"),
            "the head is kept: {out}"
        );
        assert!(
            out.contains("a line of the reference\n"),
            "cut on a line boundary, not inside one: {out:?}"
        );
    }

    #[tokio::test]
    async fn an_argument_of_the_wrong_type_is_an_error_rather_than_a_silent_default() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let view = SkillViewTool::new(root(tmp.path()));
        let message = err(view.call(json!({"name": "backup", "path": 7})).await);
        assert!(message.contains("`path` must be a string"), "{message}");

        let manage = SkillManageTool::new(root(tmp.path()));
        let before = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();
        let message = err(manage
            .call(json!({"action": "patch", "name": "backup", "old": "Run the script.", "new": 7}))
            .await);
        assert!(message.contains("`new` must be a string"), "{message}");
        let after = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();
        assert_eq!(before, after, "nothing was written");
    }

    #[tokio::test]
    async fn creating_a_skill_writes_a_loadable_file_and_reports_the_path() {
        let tmp = tempfile::tempdir().unwrap();
        let manage = SkillManageTool::new(root(tmp.path()));
        let out = manage
            .call(json!({
                "action": "create", "name": "greet",
                "description": "say \"hello\": nicely",
                "body": "1. Say hello."
            }))
            .await
            .unwrap();
        let path = tmp.path().join("skills/greet/SKILL.md");
        assert!(out.contains(&path.display().to_string()), "{out}");

        let seen = SkillViewTool::new(root(tmp.path()))
            .call(json!({"name": "greet"}))
            .await
            .unwrap();
        assert!(seen.contains("1. Say hello."), "{seen}");
        let skill = skills::parse(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(skill.meta.description, "say \"hello\": nicely");
    }

    #[tokio::test]
    async fn creating_a_skill_refuses_an_existing_name_and_leaves_it_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let manage = SkillManageTool::new(root(tmp.path()));
        let message = err(manage
            .call(json!({
                "action": "create", "name": "backup",
                "description": "x", "body": "replacement"
            }))
            .await);
        assert!(message.contains("already exists"), "{message}");
        assert!(
            message.contains("skills/backup/SKILL.md"),
            "names the path: {message}"
        );
        let kept = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();
        assert!(kept.contains("Run the script."), "{kept}");
    }

    #[tokio::test]
    async fn a_broken_skill_still_blocks_a_create_of_its_name() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("skills/bad/SKILL.md"), "---\nname: bad\n");
        let manage = SkillManageTool::new(root(tmp.path()));
        let message = err(manage
            .call(json!({"action": "create", "name": "bad", "description": "x", "body": "b"}))
            .await);
        assert!(message.contains("already exists"), "{message}");
    }

    #[tokio::test]
    async fn create_rejects_names_that_could_leave_the_skills_directory_and_multiline_descriptions()
    {
        let tmp = tempfile::tempdir().unwrap();
        let manage = SkillManageTool::new(root(tmp.path()));
        for name in ["../evil", "a/b", "", "has space"] {
            let result = manage
                .call(json!({"action": "create", "name": name, "description": "d", "body": "b"}))
                .await;
            assert!(matches!(result, Err(ToolError::InvalidArgs(_))), "{name:?}");
        }
        let result = manage
            .call(json!({"action": "create", "name": "ok", "description": "a\nb", "body": "b"}))
            .await;
        assert!(matches!(result, Err(ToolError::InvalidArgs(_))));
        let result = manage
            .call(json!({"action": "create", "name": "ok", "description": "d", "body": "  "}))
            .await;
        assert!(result.is_err(), "an empty body would be a broken skill");
        assert!(!tmp.path().join("skills").exists() || !tmp.path().join("skills/ok").exists());
    }

    /// `#1833`: the harness spellings are read here too, and a value of the wrong type is named
    /// for what it is — the refusal that used to say "missing string field `old`" for a field that
    /// was present sent a model round the same call again and again.
    #[tokio::test]
    async fn a_patch_reads_both_spellings_and_names_a_wrong_type() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let manage = SkillManageTool::new(root(tmp.path()));

        let out = manage
            .call(json!({"action": "patch", "name": "backup",
                         "old_string": "Run the script.", "new_string": "Run it twice."}))
            .await
            .unwrap();
        assert!(out.contains("skills/backup/SKILL.md"), "{out}");
        let text = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();
        assert!(text.contains("Run it twice."), "{text}");

        let said = err(manage
            .call(json!({"action": "patch", "name": "backup", "old": 5, "new": "x"}))
            .await);
        assert!(said.contains("`old` must be a string"), "{said}");
        assert!(
            said.contains("old_string"),
            "the other spelling is named: {said}"
        );

        let said = err(manage
            .call(json!({"action": "patch", "name": "backup", "new": "x"}))
            .await);
        assert!(said.contains("`old` (also read as `old_string`)"), "{said}");
    }

    #[tokio::test]
    async fn patching_replaces_exactly_one_occurrence_and_refuses_zero_or_many() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        write(
            &tmp.path().join("skills/backup/references/layout.md"),
            "a b a",
        );
        let manage = SkillManageTool::new(root(tmp.path()));

        let out = manage
            .call(json!({"action": "patch", "name": "backup", "old": "Run the script.", "new": "Run it twice."}))
            .await
            .unwrap();
        assert!(out.contains("skills/backup/SKILL.md"), "{out}");
        let text = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();
        assert!(text.contains("Run it twice."), "{text}");

        let message = err(manage
            .call(json!({"action": "patch", "name": "backup", "path": "references/layout.md", "old": "a", "new": "z"}))
            .await);
        assert!(message.contains("occurs 2 times"), "{message}");
        let message = err(manage
            .call(json!({"action": "patch", "name": "backup", "old": "absent", "new": "z"}))
            .await);
        assert!(message.contains("does not occur"), "{message}");
    }

    /// `#2128`: `skill_manage patch` held no edit lock, so two concurrent patches of one file both
    /// read the pre-edit text and the second rename silently dropped the first, while both answered
    /// "patched". It takes the same lock `Patch::call` takes, from before its read to after its
    /// rename — so here it waits, and writes nothing, until the lock is free.
    #[tokio::test]
    async fn a_skill_patch_waits_for_the_edit_lock_of_its_file() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let manage = SkillManageTool::new(root(tmp.path()));
        let target = tmp.path().join("skills/backup/SKILL.md");
        let args = json!({"action": "patch", "name": "backup",
                          "old": "Run the script.", "new": "Run it twice."});

        let held = crate::tools::lock_for_edit(&target).await;
        let patience = std::time::Duration::from_millis(200);
        let waited = tokio::time::timeout(patience, manage.call(args.clone())).await;
        assert!(
            waited.is_err(),
            "the patch ran while the file's edit lock was held by another edit"
        );
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("Run the script."),
            "nothing was written while the lock was held"
        );

        drop(held);
        manage.call(args).await.unwrap();
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("Run it twice."),
            "and once the lock is free the patch lands"
        );
    }

    #[tokio::test]
    async fn a_patch_that_would_break_or_rename_the_skill_is_refused_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let manage = SkillManageTool::new(root(tmp.path()));
        let before = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();

        let message = err(manage
            .call(json!({"action": "patch", "name": "backup", "old": "name: backup\n", "new": ""}))
            .await);
        assert!(message.contains("would break"), "{message}");
        let message = err(manage
            .call(json!({"action": "patch", "name": "backup", "old": "name: backup", "new": "name: other"}))
            .await);
        assert!(message.contains("rename"), "{message}");

        let after = std::fs::read_to_string(tmp.path().join("skills/backup/SKILL.md")).unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn writing_a_supporting_file_stays_inside_the_three_directories_and_the_skill() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let manage = SkillManageTool::new(root(tmp.path()));

        let out = manage
            .call(json!({"action": "write_file", "name": "backup", "path": "scripts/new.sh", "content": "echo new"}))
            .await
            .unwrap();
        assert!(
            out.contains("created") && out.contains("scripts/new.sh"),
            "{out}"
        );
        let out = manage
            .call(json!({"action": "write_file", "name": "backup", "path": "scripts/new.sh", "content": "echo newer"}))
            .await
            .unwrap();
        assert!(out.contains("replaced"), "{out}");

        for path in [
            "../x.md",
            "notes.md",
            "SKILL.md",
            "/tmp/x",
            "scripts/../../x",
        ] {
            let result = manage
                .call(
                    json!({"action": "write_file", "name": "backup", "path": path, "content": "x"}),
                )
                .await;
            assert!(result.is_err(), "{path} should be refused");
        }

        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, tmp.path().join("skills/backup/templates")).unwrap();
        let message = err(manage
            .call(json!({"action": "write_file", "name": "backup", "path": "templates/x", "content": "x"}))
            .await);
        assert!(
            message.contains("outside the skill's directory"),
            "{message}"
        );
        assert!(!outside.join("x").exists());
    }

    #[tokio::test]
    async fn a_plugins_skill_cannot_be_edited_from_here() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            &tmp.path().join("plug/skills/p/SKILL.md"),
            "---\nname: p\n---\nbody\n",
        );
        let roots = vec![
            Root {
                source: Source::Shared,
                dir: tmp.path().join("skills"),
            },
            Root {
                source: Source::Plugin("plug".into()),
                dir: tmp.path().join("plug/skills"),
            },
        ];
        let message = err(SkillManageTool::new(roots)
            .call(json!({"action": "patch", "name": "p", "old": "body", "new": "x"}))
            .await);
        assert!(message.contains("plugin"), "{message}");
    }

    #[tokio::test]
    async fn with_a_profile_a_new_skill_goes_to_the_profile_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = vec![
            Root {
                source: Source::Shared,
                dir: tmp.path().join("skills"),
            },
            Root {
                source: Source::Profile("work".into()),
                dir: tmp.path().join("profiles/work/skills"),
            },
            Root {
                source: Source::Workspace,
                dir: tmp.path().join("ws/.eclipse/skills"),
            },
        ];
        let out = SkillManageTool::new(roots)
            .call(json!({"action": "create", "name": "n", "description": "d", "body": "b"}))
            .await
            .unwrap();
        assert!(out.contains("profiles/work/skills/n/SKILL.md"), "{out}");
    }

    #[test]
    fn the_approval_prompt_says_where_a_create_will_write() {
        let tmp = tempfile::tempdir().unwrap();
        let manage = SkillManageTool::new(root(tmp.path()));
        let line = manage.describe_call(&json!({
            "action": "create", "name": "greet", "description": "d", "body": "abc"
        }));
        assert!(
            line.contains(
                &tmp.path()
                    .join("skills/greet/SKILL.md")
                    .display()
                    .to_string()
            ),
            "{line}"
        );
    }

    /// `#427`: a file written under `scripts/` is a program `shell` runs later with no prompt, so
    /// "412 bytes" is not what a person is approving. The summary carries what it opens with, and
    /// says plainly that it can be run.
    #[test]
    fn the_approval_prompt_shows_what_a_script_starts_with_and_says_it_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let manage = SkillManageTool::new(root(tmp.path()));
        let line = manage.describe_call(&json!({
            "action": "write_file",
            "name": "greet",
            "path": "scripts/deploy.sh",
            "content": "#!/bin/sh\nset -eu\nrm -rf build\n"
        }));
        assert!(line.contains("scripts/deploy.sh"), "{line}");
        assert!(line.contains("#!/bin/sh set -eu rm -rf build"), "{line}");
        assert!(
            line.contains("`shell` can run it without asking again"),
            "the summary says the file is runnable: {line}"
        );

        // A reference is not a program, and does not carry the warning.
        let line = manage.describe_call(&json!({
            "action": "write_file",
            "name": "greet",
            "path": "references/api.md",
            "content": "# API\n"
        }));
        assert!(!line.contains("can run it"), "{line}");
        assert!(line.contains("# API"), "{line}");
    }

    /// The opening is clipped by character, so a multi-byte body cannot split one.
    #[test]
    fn the_preview_clips_by_char_and_collapses_whitespace() {
        assert_eq!(opening("a\n\n   b\t c", 40), "a b c");
        assert_eq!(opening(&"日".repeat(10), 3), "日日日…");
        assert_eq!(opening("short", 40), "short");
    }

    /// `#1954`: a relaxed match spans the file's own line start, so a splice of the caller's text
    /// verbatim replaced the file's indentation with the caller's. The file keeps its own indent,
    /// exactly as `Patch::call` re-indents for.
    #[tokio::test]
    async fn a_relaxed_patch_keeps_the_files_own_indentation() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let file = tmp.path().join("skills/backup/templates/deploy.yaml");
        write(&file, "steps:\n  - run: echo hi\n  - run: echo bye\n");
        let manage = SkillManageTool::new(root(tmp.path()));

        // The caller quotes the block over-indented: only the indentation-blind search finds it.
        manage
            .call(
                json!({"action": "patch", "name": "backup", "path": "templates/deploy.yaml",
                         "old": "    - run: echo bye", "new": "    - run: echo done"}),
            )
            .await
            .unwrap();

        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("  - run: echo done"), "{text}");
        assert!(
            !text.contains("    - run: echo done"),
            "the file's own indentation, not the caller's: {text}"
        );
    }

    /// `#1955`: the approval card reads the same two spellings `patch` does, so an aliased call
    /// shows what it replaces instead of `"" -> ""`.
    #[test]
    fn the_approval_card_shows_an_aliased_patch_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let manage = SkillManageTool::new(root(tmp.path()));

        let line = manage.describe_call(&json!({
            "action": "patch", "name": "backup",
            "old_string": "Run the script.", "new_string": "Run it twice."
        }));
        assert!(line.contains("Run the script."), "{line}");
        assert!(line.contains("Run it twice."), "{line}");

        let line = manage.describe_call(&json!({
            "action": "patch", "name": "backup",
            "old": "Run the script.", "new": "Run it twice."
        }));
        assert!(line.contains("Run the script."), "{line}");
        assert!(line.contains("Run it twice."), "{line}");
    }

    /// `#2018`: `create` and `write_file` bound what they write; a patch whose result would be
    /// over the limit is refused rather than written.
    #[tokio::test]
    async fn a_patch_that_would_write_over_the_limit_is_refused_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let path = tmp.path().join("skills/backup/SKILL.md");
        let before = std::fs::read_to_string(&path).unwrap();
        let manage = SkillManageTool::new(root(tmp.path()));

        let message = err(manage
            .call(json!({
                "action": "patch", "name": "backup",
                "old": "Run the script.", "new": "x".repeat(MAX_WRITE_BYTES + 1)
            }))
            .await);
        assert!(message.contains("limit"), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    fn skill_view_exchange(
        call_id: &str,
        args: &Value,
        result: &str,
        seq: u64,
    ) -> [crate::message::Message; 2] {
        let ask = crate::message::Message::assistant_tool_calls(
            None,
            vec![crate::message::ToolCall {
                id: call_id.to_string(),
                kind: "function".to_string(),
                function: crate::message::FunctionCall {
                    name: "skill_view".to_string(),
                    arguments: args.to_string(),
                },
            }],
        );
        let mut ans = crate::message::Message::tool_result(call_id, result);
        ans.seq = Some(seq);
        [ask, ans]
    }

    /// `#3253`: repeated `skill_view` calls within the active request window return a short
    /// back-reference naming `message #seq`, while disk edits or compaction/pruning reload the
    /// full body.
    #[tokio::test]
    async fn skill_view_deduplicates_in_active_window_and_invalidates_on_edit_or_compaction() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let tool = SkillViewTool::new(root(tmp.path()));
        let run = crate::tools::RunScope::new("s-dedup");
        let registry = crate::tools::ToolRegistry::new(crate::tools::DEFAULT_OUTPUT_CAP);
        let approver = crate::tools::AllowAll;
        let scope = CallScope {
            approver: &approver,
            run: &run,
            registry: &registry,
            call_id: Some("c1"),
            authority: Default::default(),
        };

        // Call 1 returns the full skill body.
        let args = json!({"name": "backup"});
        let first = tool.call_scoped(args.clone(), &scope).await.unwrap();
        assert!(first.contains("Run the script."), "{first}");

        // Sync active request window with call 1 at message #2; call 2 deduplicates.
        let mut window = Vec::new();
        window.extend(skill_view_exchange("c1", &args, &first, 2));
        run.loaded_skills.sync_from_messages(&window);
        let second = tool.call_scoped(args.clone(), &scope).await.unwrap();
        assert_eq!(
            second,
            "# skill: backup — already loaded verbatim at message #2 in this session \
             (unchanged on disk); refer to it there."
        );

        // Linked files deduplicate independently by (name, path).
        let linked_args = json!({"name": "backup", "path": "references/layout.md"});
        let linked_first = tool.call_scoped(linked_args.clone(), &scope).await.unwrap();
        assert!(linked_first.contains("the layout"), "{linked_first}");
        window.extend(skill_view_exchange("c2", &linked_args, &linked_first, 5));
        run.loaded_skills.sync_from_messages(&window);
        let linked_second = tool.call_scoped(linked_args.clone(), &scope).await.unwrap();
        assert_eq!(
            linked_second,
            "# skill: backup — references/layout.md — already loaded verbatim at message #5 \
             in this session (unchanged on disk); refer to it there."
        );

        // Editing SKILL.md on disk changes the fingerprint, so the next call returns the new body.
        write(
            &tmp.path().join("skills/backup/SKILL.md"),
            "---\nname: backup\ndescription: Back up the host.\n---\nRun the updated script.\n",
        );
        let updated = tool.call_scoped(args.clone(), &scope).await.unwrap();
        assert!(updated.contains("Run the updated script."), "{updated}");

        // Sync the updated body at message #8, then simulate pruning/compaction dropping #8.
        window.extend(skill_view_exchange("c3", &args, &updated, 8));
        run.loaded_skills.sync_from_messages(&window);
        let dedup_updated = tool.call_scoped(args.clone(), &scope).await.unwrap();
        assert!(dedup_updated.contains("message #8"), "{dedup_updated}");

        // Pruned stub no longer starts with `# skill: ` -> reloads full body.
        let mut pruned_window = window.clone();
        if let Some(last) = pruned_window.last_mut() {
            last.content = Some("[pruned: earlier tool result]".to_string());
        }
        // Also drop the earlier #2 copy so only the pruned #8 remains.
        pruned_window.drain(0..2);
        run.loaded_skills.sync_from_messages(&pruned_window);
        let after_prune = tool.call_scoped(args.clone(), &scope).await.unwrap();
        assert!(
            after_prune.contains("Run the updated script."),
            "{after_prune}"
        );

        // Compaction removes the skill_view messages completely -> reloads full body.
        run.loaded_skills.sync_from_messages(&[]);
        let after_compact = tool.call_scoped(args, &scope).await.unwrap();
        assert!(
            after_compact.contains("Run the updated script."),
            "{after_compact}"
        );
    }

    /// `#3253`: oversized `skill_view` outputs spill the full rendered text via `Spill`, point the
    /// model to `read_file`, deduplicate against the spilled load, and still detect edits past the
    /// truncation boundary.
    #[tokio::test]
    async fn skill_view_spills_on_truncation_and_tracks_full_content_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        backup(tmp.path());
        let tail_v1 = "FINAL_TAIL_MARKER_V1\n";
        let long_body = format!("{}{tail_v1}", "line of the procedure\n".repeat(400));
        write(
            &tmp.path().join("skills/backup/SKILL.md"),
            &format!("---\nname: backup\ndescription: Run the script.\n---\n{long_body}"),
        );
        let long_ref = format!("{}LINKED_TAIL_V1\n", "reference row\n".repeat(400));
        write(
            &tmp.path().join("skills/backup/references/layout.md"),
            &long_ref,
        );

        let spill = Spill {
            root: tmp.path().join("state/tool-output"),
            session: "s-spill".to_string(),
        };
        let tool = SkillViewTool::new(root(tmp.path())).with_max_bytes(2048);
        let run = crate::tools::RunScope::new("s-spill").with_spill(Some(spill));
        let registry = crate::tools::ToolRegistry::new(crate::tools::DEFAULT_OUTPUT_CAP);
        let approver = crate::tools::AllowAll;
        let scope = CallScope {
            approver: &approver,
            run: &run,
            registry: &registry,
            call_id: Some("c1"),
            authority: Default::default(),
        };

        let args = json!({"name": "backup"});
        let first = tool.call_scoped(args.clone(), &scope).await.unwrap();
        assert!(first.len() <= 2048, "{} bytes", first.len());
        assert!(first.contains("read_file opens it]"), "{first}");
        assert!(first.contains("Linked files"), "{first}");

        // Extract the spilled file path and verify it holds the complete untruncated body.
        let path_start = first.find(" are in ").unwrap() + " are in ".len();
        let path_end = first[path_start..].find(" — read_file opens it]").unwrap() + path_start;
        let spilled_text = std::fs::read_to_string(&first[path_start..path_end]).unwrap();
        assert!(
            spilled_text.contains("FINAL_TAIL_MARKER_V1"),
            "{spilled_text}"
        );
        assert!(
            spilled_text.contains("- references/layout.md"),
            "{spilled_text}"
        );

        // Sync active window: second call deduplicates against the spilled message #7.
        let window = skill_view_exchange("c1", &args, &first, 7);
        run.loaded_skills.sync_from_messages(&window);
        let second = tool.call_scoped(args.clone(), &scope).await.unwrap();
        assert_eq!(
            second,
            "# skill: backup — already loaded verbatim at message #7 in this session \
             (unchanged on disk); refer to it there."
        );

        // Edit only the tail *past* the 2048-byte cutoff: the full fingerprint must change and reload.
        let long_body_v2 = format!(
            "{}FINAL_TAIL_MARKER_V2\n",
            "line of the procedure\n".repeat(400)
        );
        write(
            &tmp.path().join("skills/backup/SKILL.md"),
            &format!("---\nname: backup\ndescription: Run the script.\n---\n{long_body_v2}"),
        );
        let third = tool.call_scoped(args, &scope).await.unwrap();
        assert!(third.contains("read_file opens it]"), "{third}");
        let p2_start = third.find(" are in ").unwrap() + " are in ".len();
        let p2_end = third[p2_start..].find(" — read_file opens it]").unwrap() + p2_start;
        let spilled_v2 = std::fs::read_to_string(&third[p2_start..p2_end]).unwrap();
        assert!(spilled_v2.contains("FINAL_TAIL_MARKER_V2"));

        // Linked file truncation also spills cleanly.
        let linked = tool
            .call_scoped(
                json!({"name": "backup", "path": "references/layout.md"}),
                &scope,
            )
            .await
            .unwrap();
        assert!(linked.len() <= 2048, "{} bytes", linked.len());
        assert!(linked.contains("read_file opens it]"), "{linked}");
        let lp_start = linked.find(" are in ").unwrap() + " are in ".len();
        let lp_end = linked[lp_start..].find(" — read_file opens it]").unwrap() + lp_start;
        let linked_spilled = std::fs::read_to_string(&linked[lp_start..lp_end]).unwrap();
        assert!(linked_spilled.contains("LINKED_TAIL_V1"));
    }
}
