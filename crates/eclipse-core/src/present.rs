//! How a tool call and its verdict read in a chat (`#1174`).
//!
//! [`crate::tools::icon`] is the face a tool wears; this is the sentence beside it, and the one
//! line that says how the call went. It lives in core, next to the icons, because the dashboard,
//! the terminal and the chat all draw a running turn and a reader who learned what `💻 Running
//! \`cargo test\`` means in one of them should not have to learn a second shape in the next.
//!
//! The rule this file is written to: **no arm here may print the arguments as JSON.** A call line
//! is a phrase a person would say out loud — `Reading plan.md (from line 40)`, `Searching for
//! "sendVoice" in *.rs`. A tool this file has never heard of is described by the tool itself
//! ([`crate::tools::Tool::describe_call`], passed in as `described`) or by its own name, never by
//! the blob it was called with.
//!
//! Nothing here is allowed to panic on a shape it does not recognise: a result string is a
//! contract a tool may widen at any time, and a chat that draws a wrong line is better than a
//! turn that dies drawing one.

use serde_json::Value;

/// A call as a surface draws it: the words after the icon, and a block that belongs under them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The face, from [`crate::tools::icon`] — one vocabulary for every surface.
    pub icon: &'static str,
    /// The words after the icon: `Running`, `Reading notes.md`, `Updating memory (add)`.
    pub words: String,
    /// A command that belongs in its own block, unclipped. The first line of a shell call is
    /// rarely the whole of it, and a block may wrap but must not lie about what ran.
    pub block: Option<String>,
    /// `#1611`: the first lines of the file a call is writing, or of the code it is running, for a
    /// surface with a screen to put them on. Clipped by [`PREVIEW_LINES`], and **not** the block:
    /// `block` is drawn by every lane, Telegram included, and a preview there would drop twelve
    /// lines of somebody's HTML into a chat. A text-only lane draws the sentence and the count and
    /// never reads this field.
    pub preview: Option<String>,
}

impl Call {
    fn new(icon: &'static str, words: impl Into<String>) -> Self {
        Self {
            icon,
            words: words.into(),
            block: None,
            preview: None,
        }
    }

    fn with_block(mut self, block: Option<String>) -> Self {
        self.block = block;
        self
    }

    /// [`preview_of`]'s answer, attached to the call it describes.
    fn with_preview(mut self, preview: Option<String>) -> Self {
        self.preview = preview;
        self
    }

    /// The line as plain text, which is what a surface without rich text draws.
    pub fn plain(&self) -> String {
        line(self.icon, &self.words)
    }

    /// The same call, worded for a call that is **not running any more** (`#2919`).
    ///
    /// [`call`] words a call in the present tense because it was written for a row that appears
    /// while the call is in flight. A row that stays in the transcript — settled `✓`, `⊘` or `✗` —
    /// kept that wording for good, so `✓ 💻 Running · rm -f … · exit 0` said a call that had
    /// finished was still running, in every one of the three surfaces that draw a call. The verb a
    /// finished call reads with is the past one; every other tool's phrase is a noun (`Reading
    /// notes.md`, `Searching for …`) and is left exactly as it is.
    pub fn settled(&self) -> Call {
        Call {
            words: past_tense(&self.words),
            ..self.clone()
        }
    }
}

/// The past-tense spelling of a call phrase (`#2919`).
///
/// Only the leading verb is respelt, and only the ones [`call`] words that way: `Running` →
/// `Ran`, `Reading` → `Read`, `Searching` → `Searched`. A phrase that begins with anything else —
/// a tool's own name, an unfamiliar tool — is returned as it stands rather than guessed at.
fn past_tense(words: &str) -> String {
    for (now, then) in [
        ("Running", "Ran"),
        ("Reading", "Read"),
        ("Searching", "Searched"),
        ("Writing", "Wrote"),
        ("Updating", "Updated"),
        ("Listing", "Listed"),
        ("Fetching", "Fetched"),
        ("Calling", "Called"),
    ] {
        if let Some(rest) = words.strip_prefix(now) {
            // Only a whole word: `Runner` is not `Running`.
            if rest.is_empty() || rest.starts_with(' ') {
                return format!("{then}{rest}");
            }
        }
    }
    words.to_string()
}

/// A face and its words as one line, with no dangling space in front of a name that has none
/// (`#1124`).
pub fn line(icon: &str, words: &str) -> String {
    if icon.is_empty() {
        words.to_string()
    } else {
        format!("{icon} {words}")
    }
}

/// How many lines of a file or a program a call's preview carries (`#1611`).
///
/// Twelve is enough to recognise what was written — a doctype, an import block, the head of a
/// function — and short enough that a turn of fifteen writes is still a transcript rather than a
/// wall. The tail says how much more there is, so the number is never hidden either.
pub const PREVIEW_LINES: usize = 12;

/// The first [`PREVIEW_LINES`] lines of `text`, then `… N more lines`.
///
/// `None` when there is nothing to show, so a caller can tell "no content in this call" from "an
/// empty file" — a preview of nothing would draw an empty box under every call that has none.
pub fn preview_of(text: Option<&str>) -> Option<String> {
    let text = text?;
    if text.trim().is_empty() {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut out = lines
        .iter()
        .take(PREVIEW_LINES)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let hidden = lines.len().saturating_sub(PREVIEW_LINES);
    if hidden > 0 {
        let noun = if hidden == 1 { "line" } else { "lines" };
        out.push_str(&format!("\n… {hidden} more {noun}"));
    }
    Some(out)
}

/// One call, in the phrase this build uses for it.
///
/// `described` is the tool's own one-liner when a registry is at hand
/// ([`crate::tools::ToolRegistry::describe`]). It is what covers a plugin or an MCP server this
/// file has never heard of — a tool that knows its own arguments is a better narrator than a table
/// that does not, and the table stays for the tools whose arguments deserve a phrase rather than a
/// dump of their keys.
pub fn call(name: &str, arguments: &str, described: Option<&str>) -> Call {
    // `face`, not `icon`: a block draws calls beside each other and the verdict already says how
    // one went, so the placeholder in front of an unfamiliar name is noise (`#1124`, `#1155`).
    let icon = crate::tools::face(name);
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    match name {
        // The command is the call: it goes under the words as a block, whole.
        "shell" => Call::new(icon, "Running")
            .with_block(arg(&args, "command").map(|c| c.trim().to_string())),
        "script" => match arg(&args, "name") {
            Some(script) => Call::new(icon, format!("Running script {script}")),
            // `{"list": true}` and an empty call both read as the listing.
            None => Call::new(icon, "Listing scripts"),
        },
        "execute_code" => {
            let language = arg(&args, "language")
                .unwrap_or("code")
                .to_ascii_lowercase();
            let lines = arg(&args, "code")
                .map(|code| code.lines().count())
                .unwrap_or(0);
            let language = match language.as_str() {
                "python" | "python3" => "Python",
                "sh" | "bash" => "shell",
                other => other,
            };
            // `#1611`: the code itself, for a surface with room. `Running Python code, 24 lines`
            // and never a line of it was the same blind spot a write had.
            let call = match lines {
                0 => Call::new(icon, "Running code"),
                1 => Call::new(icon, format!("Running {language} code, 1 line")),
                n => Call::new(icon, format!("Running {language} code, {n} lines")),
            };
            call.with_preview(preview_of(arg(&args, "code")))
        }
        "read_file" => {
            let path = arg(&args, "path").unwrap_or("a file");
            match number(&args, "offset") {
                Some(from) => Call::new(icon, format!("Reading {path} from line {from}")),
                None => Call::new(icon, format!("Reading {path}")),
            }
        }
        // `#1300`: registered beside `read_file`, and it had no arm here — a turn that looked at a
        // picture drew the bare name and a clip of its JSON, while the tool's own one-liner already
        // said "look at shot.png".
        "view_image" => match arg(&args, "path") {
            Some(path) => Call::new(icon, format!("Looking at {path}")),
            None => Call::new(icon, "Looking at a picture"),
        },
        "write_file" => Call::new(
            icon,
            format!("Writing {}", arg(&args, "path").unwrap_or("a file")),
        )
        // `#1611`: the file itself, clipped, for a screen. The count on the row is the diff's own
        // (`· +421 −0`), never a number invented here.
        .with_preview(preview_of(arg(&args, "content"))),
        "patch" => {
            let path = arg(&args, "path").unwrap_or("a file");
            // `#1461`: this is a presentation path, so there is no call to refuse — but the line has
            // to agree with the one that ran. `present::call` is handed the JSON the model wrote
            // (a transcript row, a recorded call), never the coerced value, so it reads the
            // argument the way the dispatch pass does.
            let every = crate::argtypes::as_bool(&args["replace_all"]) == Some(true);
            Call::new(
                icon,
                format!("Editing {path}{}", if every { ", every match" } else { "" }),
            )
        }
        // `#1620`: the call says what it is asking about, and never prints the arguments as JSON.
        "diagnostics" => match args["paths"].as_array().filter(|paths| !paths.is_empty()) {
            Some(paths) => Call::new(
                icon,
                format!(
                    "Diagnosing {} file{} this run wrote",
                    paths.len(),
                    if paths.len() == 1 { "" } else { "s" }
                ),
            ),
            None => Call::new(icon, "Diagnosing the files this run wrote"),
        },
        "search_files" => {
            let pattern = arg(&args, "pattern").unwrap_or("");
            let named = args["target"].as_str() == Some("files");
            let mut words = if named {
                format!("Looking for files named \"{pattern}\"")
            } else {
                format!("Searching for \"{pattern}\"")
            };
            if let Some(glob) = arg(&args, "file_glob") {
                words.push_str(&format!(" in {glob}"));
            }
            Call::new(icon, words)
        }
        "fetch" => match arg(&args, "url") {
            Some(url) => Call::new(icon, format!("Fetching {}", bare_url(url))),
            None => Call::new(icon, "Fetching a URL"),
        },
        "session_search" => match arg(&args, "query") {
            Some(query) => Call::new(icon, format!("Searching past sessions for \"{query}\"")),
            None => Call::new(icon, "Reading past sessions"),
        },
        "skill_view" => Call::new(
            icon,
            format!("Reading skill {}", arg(&args, "name").unwrap_or("")),
        )
        .trimmed(),
        "skill_search" => Call::new(
            icon,
            format!(
                "Looking for a skill: \"{}\"",
                arg(&args, "query").unwrap_or("")
            ),
        )
        .trimmed(),
        "skill_manage" => Call::new(
            icon,
            format!(
                "Updating skill {} ({})",
                arg(&args, "name").unwrap_or(""),
                arg(&args, "action").unwrap_or("patch")
            ),
        )
        .trimmed(),
        // Only one of the four verbs writes (`#1484`): a recall and a reflect that both claimed to
        // be "Updating memory" told every front that a search had changed the bank.
        "memory" => match arg(&args, "action") {
            Some("recall") => match arg(&args, "query") {
                Some(query) => Call::new(icon, format!("Recalling facts: \"{query}\"")).trimmed(),
                None => Call::new(icon, "Recalling facts"),
            },
            Some("reflect") => Call::new(icon, "Reflecting over memory"),
            Some("add") => Call::new(icon, "Noting it down"),
            Some("list") => Call::new(icon, "Listing what the bank holds"),
            // Absent or unknown: the text this arm has always drawn, which reads right for `add`.
            other => Call::new(
                icon,
                format!("Updating memory ({})", other.unwrap_or("add")),
            ),
        },
        "plan" => match args["items"].as_array() {
            Some(items) if !items.is_empty() => {
                let live = items
                    .iter()
                    .filter(|item| item["status"].as_str() == Some("in_progress"))
                    .count();
                Call::new(
                    icon,
                    if live > 0 {
                        format!("Planning, {} steps ({live} in progress)", items.len())
                    } else {
                        format!("Planning, {} steps", items.len())
                    },
                )
            }
            _ => Call::new(icon, "Reading the plan"),
        },
        "question" => match arg(&args, "question") {
            Some(question) => Call::new(icon, format!("Asking: \"{question}\"")).trimmed(),
            None => Call::new(icon, "Asking a question"),
        },
        "delegate" => Call::new(icon, "Delegating to a subagent"),
        "flares" => match args["jobs"].as_array() {
            Some(jobs) if !jobs.is_empty() => {
                Call::new(icon, format!("Running {} agents at once", jobs.len()))
            }
            _ => Call::new(icon, "Running a fan-out"),
        },
        "cronjob_manage" => Call::new(
            icon,
            match arg(&args, "action") {
                Some(action) => format!("Scheduling ({action})"),
                None => "Scheduling".to_string(),
            },
        ),
        "speak" => {
            let words = arg(&args, "text")
                .map(|text| text.split_whitespace().count())
                .unwrap_or(0);
            match words {
                0 => Call::new(icon, "Speaking"),
                1 => Call::new(icon, "Speaking 1 word"),
                n => Call::new(icon, format!("Speaking {n} words")),
            }
        }
        "transcribe" => match arg(&args, "path").or_else(|| arg(&args, "file")) {
            Some(path) => Call::new(icon, format!("Transcribing {path}")),
            None => Call::new(icon, "Transcribing audio"),
        },
        "tool_search" => Call::new(icon, "Looking for a tool").trimmed(),
        "tool_describe" => Call::new(icon, "Reading tool docs").trimmed(),
        "tool_call" => match arg(&args, "name") {
            Some(called) => Call::new(icon, format!("Calling {called}")),
            None => Call::new(icon, "Calling a tool"),
        },
        "approve" => Call::new(icon, "Asking for approval"),
        // An MCP server's tool is `mcp__<server>__<tool>`: a name nobody here chose, so it is
        // drawn from its own parts rather than dumped with its arguments.
        _ => match name
            .strip_prefix("mcp__")
            .and_then(|rest| rest.split_once("__"))
        {
            Some((server, tool)) => Call::new(icon, format!("{server} · {tool}")),
            None => match described
                .map(str::trim)
                .filter(|line| !line.is_empty() && !dumps_arguments(line))
            {
                Some(line) => Call::new(icon, line),
                None => Call::new(icon, name),
            },
        },
    }
}

impl Call {
    /// Drop a trailing space left by a phrase whose argument was missing.
    fn trimmed(mut self) -> Self {
        self.words = self.words.trim_end().to_string();
        self
    }
}

/// How one call went, as one line a person reads.
///
/// The caller adds the mark (`✔`/`✖`): a verdict is what happened, not whether it was good.
pub fn verdict(name: &str, output: &str, is_error: bool) -> String {
    if is_error {
        let said = flatten(first_non_empty(output));
        return match said.as_str() {
            "" => "failed".to_string(),
            head => clip(head, 160),
        };
    }
    match name {
        // `[lines 40-79 of 312 — continue with offset=80]`, written at the end of the body.
        "read_file" => read_file_verdict(output),
        "write_file" => match output.strip_prefix("wrote ") {
            Some(rest) => match rest.split_once(" bytes to ") {
                Some((bytes, _)) => format!("wrote {}", size(bytes.parse().unwrap_or(0))),
                None => said_or_done(output, 140),
            },
            None => said_or_done(output, 140),
        },
        "patch" => patch_verdict(output),
        "shell" | "script" => shell_verdict(output),
        "search_files" => search_verdict(output),
        // `#1620`: the block's first line is the fence. What a fold should show is what the build
        // said — errors first, or the sentence naming the files a clean run checked.
        "diagnostics" => match output.lines().skip(1).find(|line| !line.trim().is_empty()) {
            Some(line) => clip(flatten(line), 140),
            None => said_or_done(output, 140),
        },
        "fetch" => match output
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("status: "))
        {
            Some(status) => {
                let body = output
                    .split_once("\n\n")
                    .map(|(_, body)| body)
                    .unwrap_or("");
                match count_lines(body) {
                    0 => status.trim().to_string(),
                    1 => format!("{} · 1 line", status.trim()),
                    n => format!("{} · {} lines", status.trim(), n),
                }
            }
            None => said_or_done(output, 140),
        },
        // `wrote \`out.mp3\` (12402 bytes, 6.1s, WAV)` — the tool's own report, re-said in the
        // units a chat reads.
        "speak" => speak_verdict(output),
        "question" => match flatten(output).as_str() {
            "" => "answered".to_string(),
            words => format!("answered: \"{}\"", clip(words, 80)),
        },
        // `shot.png (124000 bytes, image/png, 1920x1080, 121 KiB) - the picture is attached ...`
        "view_image" => view_image_verdict(output),
        _ => {
            let head = flatten(first_non_empty(output));
            if head.is_empty() {
                return "done".to_string();
            }
            if looks_like_json(output.trim()) {
                // `#1213`: a shape test is not a parse. `[INFO] 42 rows processed` began with a
                // bracket, failed `serde_json`, and became "returned a result" — the output was
                // simply lost, so an unparsable body falls through to the head.
                if let Some(shape) = json_shape(output.trim()) {
                    return shape;
                }
            }
            clip(head, 140)
        }
    }
}

/// How long a digest may be, in characters.
///
/// Enough for a command and an exit status beside it, short enough that replacing a shortened
/// result with its digest is always the smaller of the two — which is the whole point of it.
pub const DIGEST_CHARS: usize = 240;

/// The compact digest stored beside a tool result (`#3005`).
///
/// One line naming what a later reader needs: **what ran, on what, and how it went**. It exists so
/// the deterministic prune can replace a shortened result with something that is still the truth
/// rather than a head-and-tail cut of the text.
///
/// Built by the two per-tool classifiers a chat already draws with — [`call`] for the phrase and
/// [`verdict`] for the outcome — so the digest is decided in the one place that says what a tool's
/// output means, and never by a regex over the text. Past tense, because it describes a call that
/// has finished ([`Call::settled`]).
pub fn digest(name: &str, arguments: &str, output: &str, is_error: bool) -> String {
    let described = call(name, arguments, None).settled();
    let what = match described.block.as_deref() {
        // A shell call is its command: `Ran \`cargo test\`` says more than `Ran`.
        Some(block) => format!("{} `{}`", described.words, flatten(block)),
        None => described.words.clone(),
    };
    clip(
        format!("{what} — {}", verdict(name, output, is_error)),
        DIGEST_CHARS,
    )
}

/// What a tool that answered with something readable says, or `done` when it said nothing.
///
/// `#1999`: the tool-specific arms fell back to `clip(flatten(…), 140)` directly, so an empty
/// output became the empty string — a blank slot where `is_error` says `failed`, the `_` arm says
/// `done` and `read_file` says `no lines`. One helper makes every arm's silence the same word.
fn said_or_done(output: &str, limit: usize) -> String {
    let head = flatten(first_non_empty(output));
    if head.is_empty() {
        "done".to_string()
    } else {
        clip(head, limit)
    }
}

/// `40–79 of 312 lines`, or the line count when the notice is absent.
fn read_file_verdict(output: &str) -> String {
    // `#1214`: the notice is the tool's own last line — `[lines 40-79 of 312 — continue with
    // offset=80]` — so only that line is read, and only when both counts are digits. Searching the
    // whole body with `rfind` let a file whose *content* mentioned `[lines …]` replace the file's
    // honest count with whatever it happened to say.
    if let Some(line) = output.lines().rev().find(|line| !line.trim().is_empty()) {
        if let Some((range, tail)) = line
            .trim()
            .strip_prefix("[lines ")
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|notice| notice.split_once(" of "))
        {
            let total = tail.split_whitespace().next().unwrap_or("");
            let (first, last) = range.split_once('-').unwrap_or((range, ""));
            if [first, last, total]
                .iter()
                .all(|field| !field.is_empty() && field.chars().all(|c| c.is_ascii_digit()))
            {
                return format!("{first}–{last} of {total} lines");
            }
        }
    }
    match count_lines(output) {
        0 => "no lines".to_string(),
        1 => "1 line".to_string(),
        n => format!("{n} lines"),
    }
}

/// `1 hunk · +3 −1`, from the unified diff the tool renders.
fn patch_verdict(output: &str) -> String {
    let hunks = output.lines().filter(|line| line.starts_with("@@")).count();
    if hunks == 0 {
        return said_or_done(output, 140);
    }
    let added = output
        .lines()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .count();
    let removed = output
        .lines()
        .filter(|line| line.starts_with('-') && !line.starts_with("---"))
        .count();
    let noun = if hunks == 1 { "hunk" } else { "hunks" };
    format!("{hunks} {noun} · +{added} −{removed}")
}

/// `exit 0 · 14 lines`, or the failure the command itself reported.
///
/// Read section by section rather than by `split_once`: an empty `stdout:` puts `stderr:` on the
/// next line with no body between them, and a split on "\nstderr:" then swallowed the error text
/// into the output count.
fn shell_verdict(output: &str) -> String {
    let mut code = None;
    let mut in_stdout = false;
    let mut printed = 0usize;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("exit code: ") {
            code = Some(rest.trim().to_string());
            continue;
        }
        match line.trim_end() {
            "stdout:" => {
                in_stdout = true;
                continue;
            }
            "stderr:" => {
                in_stdout = false;
                continue;
            }
            _ => {}
        }
        if in_stdout && !line.trim().is_empty() {
            printed += 1;
        }
    }
    let Some(code) = code else {
        return said_or_done(output, 140);
    };
    match printed {
        0 => format!("exit {code}"),
        1 => format!("exit {code} · 1 line"),
        n => format!("exit {code} · {n} lines"),
    }
}

/// `12 matches in 3 files` — the count is what a person is deciding on, not the first hit.
fn search_verdict(output: &str) -> String {
    let mut hits = 0usize;
    let mut files: Vec<&str> = Vec::new();
    for line in output.lines() {
        let Some((path, rest)) = line.split_once(':') else {
            continue;
        };
        // `path:line:content` for a content search; a bare path for a name search.
        let numbered = rest
            .split_once(':')
            .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        let is_hit = numbered || (rest.is_empty() && !path.is_empty());
        if !is_hit {
            continue;
        }
        hits += 1;
        if !files.contains(&path) {
            files.push(path);
        }
    }
    match (hits, files.len()) {
        // A name search answers one path per line and no numbers at all.
        //
        // `#1212`: a content search that found nothing answers prose (`no file name matches …`),
        // and a paginated name search ends with a `[…]` notice. Neither is a file: the prose is
        // passed through, and the notice is not counted — the old count read one line as "1 file".
        //
        // `#1294`: what is not a file is the *notice*, not every line that opens with a bracket.
        // `[id].tsx` is a Next.js route, and `a.rs` beside it is two files, not one.
        (0, _) => {
            let prose = output.trim_start();
            let counted = output
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !is_notice(line))
                .count();
            match (prose.starts_with("no "), counted) {
                // `#1391`: a search that answered nothing at all — no prose, no notice, no line —
                // rendered as the empty string, which is a blank slot in the transcript. The other
                // half of this arm is the pagination notice with nothing in front of it, and that
                // one is worth reading, so only an empty head becomes a verdict of its own.
                (true, _) | (false, 0) => {
                    let head = flatten(first_non_empty(output));
                    match head.as_str() {
                        "" => "no matches".to_string(),
                        head => clip(head, 140),
                    }
                }
                (false, 1) => "1 file".to_string(),
                (false, n) => format!("{n} files"),
            }
        }
        (1, 1) => "1 match in 1 file".to_string(),
        (n, 1) => format!("{n} matches in 1 file"),
        (n, f) => format!("{n} matches in {f} files"),
    }
}

/// Whether a line is one of the trailing notices `search_files` writes in square brackets
/// (`#1294`).
///
/// `#1212` skipped every line starting with `[` to keep a pagination tail out of the count, which
/// also dropped every path whose first segment is bracketed — `[id].tsx`, `[...slug].ts`. The tool
/// writes exactly two shapes, `[50 of 300 files — raise `limit` …]` and
/// `[search stopped after 20000 entries — …]`, and a path is neither: it does not close with a
/// bracket around an ` of `.
fn is_notice(line: &str) -> bool {
    let Some(inner) = line
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return false;
    };
    inner.contains(" of ") || inner.starts_with("search stopped")
}

/// The `(…)` the tool writes its numbers in: `124000 bytes, image/png, 1920x1080, 121 KiB`.
///
/// `#1392`: the group cannot be found by the first `(` in the line, because the head is a path and
/// a path may hold one — `screenshot (1).png (124000 bytes, …)`. So the group is found from the
/// inside: the byte count the tool always writes locates it, and the `(` that opens it is the
/// nearest one whose `)` closes *after* that count. A bracket that closes before it is part of the
/// path, not a group.
fn number_group(output: &str) -> Option<&str> {
    let mut from = output.find(" bytes")?;
    while let Some(at) = output[..from].rfind('(') {
        let after = &output[at + 1..];
        let close = after.find(')')?;
        if at + 1 + close > from {
            return Some(&output[at + 1..at + 1 + close]);
        }
        from = at;
    }
    None
}

/// `1920x1080 · 121 KiB`, from `shot.png (124000 bytes, image/png, 1920x1080, 121 KiB) - the
/// picture is attached to this result.`
fn view_image_verdict(output: &str) -> String {
    // The path is the head of the line and the interesting numbers are inside the parentheses:
    // bytes, type, pixel size, weight. The size is what a person reads a screenshot for.
    //
    // `#1392`: the group is found by the byte count the tool writes, not by the first `(` in the
    // line — a screenshot called `shot (1).png` put a bracket in the head and stopped the split
    // before the numbers.
    let Some(inner) = number_group(output) else {
        return said_or_done(output, 140);
    };
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    match (parts.get(2), parts.get(3)) {
        (Some(shape), Some(weight)) if !shape.is_empty() && !weight.is_empty() => {
            format!("{shape} · {weight}")
        }
        _ => said_or_done(output, 140),
    }
}

/// `12.4 kB · 0:06`, from `wrote \`out.mp3\` (12402 bytes, 6.1s, WAV)`.
fn speak_verdict(output: &str) -> String {
    let Some(inner) = number_group(output) else {
        return said_or_done(output, 140);
    };
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    let bytes = parts
        .first()
        .and_then(|p| p.trim_end_matches(" bytes").trim().parse::<usize>().ok());
    let seconds = parts
        .get(1)
        .and_then(|p| p.trim_end_matches('s').trim().parse::<f64>().ok());
    match (bytes, seconds) {
        (Some(bytes), Some(secs)) => format!("{} · {}", size(bytes), clock(secs)),
        (Some(bytes), None) => size(bytes),
        _ => said_or_done(output, 140),
    }
}

/// The primary string argument of a call, when it is a string and not empty.
fn arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// A field that may arrive as a number or as a string, as `offset` does (`#1179`).
///
/// `read_file`'s `offset` is `"type":"integer"` in the schema, so `arg` — which reads strings —
/// silently answered `None` for every real call and the phrase lost its "from line 40" on all
/// three surfaces at once. A model may also write it as a string; both are the same number.
fn number(args: &Value, key: &str) -> Option<String> {
    match args.get(key)? {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.trim().to_string()).filter(|value| !value.is_empty()),
        _ => None,
    }
}

/// A URL without its scheme: `example.com/status` reads in a chat where `https://example.com/status`
/// is three quarters noise.
fn bare_url(url: &str) -> &str {
    url.trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or_else(|| url.trim())
}

fn first_non_empty(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Collapse whitespace, so a one-line slot cannot become a block of its own.
fn flatten(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn count_lines(text: &str) -> usize {
    text.lines().filter(|line| !line.trim().is_empty()).count()
}

/// Truncate on a character boundary, with the ellipsis inside the budget.
fn clip(text: impl AsRef<str>, max: usize) -> String {
    let text = text.as_ref();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

/// Whether a tool's one-liner is just its arguments (`#1174`).
///
/// [`crate::tools::Tool::describe_call`] defaults to `\"{name} {args}\"`, so a plugin that never
/// overrode it answers with the JSON this file exists to keep out of a chat. A brace in a phrase is
/// the tell: no description of a call legitimately contains one.
fn dumps_arguments(line: &str) -> bool {
    line.contains('{')
}

/// A result that is a JSON document says what shape it is rather than opening with a brace.
fn looks_like_json(text: &str) -> bool {
    let text = text.trim_start();
    (text.starts_with('{') || text.starts_with('[')) && text.len() > 1
}

/// `Some` only for a body that really parses as an object or an array (`#1213`).
fn json_shape(text: &str) -> Option<String> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Some(match map.len() {
            1 => "returned 1 field".to_string(),
            n => format!("returned {n} fields"),
        }),
        Ok(Value::Array(items)) => Some(match items.len() {
            1 => "returned 1 item".to_string(),
            n => format!("returned {n} items"),
        }),
        _ => None,
    }
}

/// Bytes as a chat reads them: one decimal above a kilobyte, whole units below.
fn size(bytes: usize) -> String {
    let bytes = bytes as f64;
    if bytes >= 1024.0 * 1024.0 {
        format!("{:.1} MB", bytes / (1024.0 * 1024.0))
    } else if bytes >= 1024.0 {
        format!("{:.1} kB", bytes / 1024.0)
    } else {
        format!("{bytes:.0} B")
    }
}

/// Seconds as `0:06` / `1:02`, which is how every player draws a clip.
fn clock(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#3005`: the digest a tool result is reduced to is one line saying **what ran and how it
    /// went**, built from the two classifiers a chat already draws with — never a regex over the
    /// text. It is past tense (the call has finished) and it is bounded, so replacing a shortened
    /// result with it is always the smaller of the two.
    #[test]
    fn a_digest_says_what_ran_and_how_it_went_in_one_bounded_line() {
        let ran = digest(
            "shell",
            r#"{"command":"cargo test -p eclipse-core"}"#,
            "exit code: 0\nstdout:\nok\ntest result: ok\nstderr:\n",
            false,
        );
        assert_eq!(ran, "Ran `cargo test -p eclipse-core` — exit 0 · 2 lines");

        let failed = digest(
            "read_file",
            r#"{"path":"notes.md"}"#,
            "error: no such file or directory: notes.md",
            true,
        );
        assert_eq!(
            failed, "Read notes.md — error: no such file or directory: notes.md",
            "a failed call says what went wrong, in the past tense"
        );

        // Bounded: a huge result cannot make a digest that is bigger than what it replaces.
        let huge = digest(
            "shell",
            r#"{"command":"seq 1 100000"}"#,
            &format!("exit code: 0\nstdout:\n{}", "1\n".repeat(10_000)),
            false,
        );
        assert!(
            huge.chars().count() <= DIGEST_CHARS,
            "the digest is bounded: {} chars",
            huge.chars().count()
        );
    }

    /// `#1461`: a recorded call is drawn from the JSON the model wrote, never from the coerced
    /// value, so this line has to read the argument the way the dispatch pass does — otherwise a
    /// call that edits every occurrence is drawn as an ordinary patch.
    #[test]
    fn a_replace_all_written_as_a_word_draws_what_the_call_will_do() {
        let drawn = call("patch", r#"{"path":"a.txt","replace_all":"True"}"#, None);
        assert_eq!(drawn.words, "Editing a.txt, every match");
        // A value the pass would leave alone is not claimed here either: the call will refuse it.
        let drawn = call("patch", r#"{"path":"a.txt","replace_all":"maybe"}"#, None);
        assert_eq!(drawn.words, "Editing a.txt");
    }

    #[test]
    fn a_shell_call_is_a_phrase_and_a_whole_command() {
        let call = call(
            "shell",
            r#"{"command":"cargo test -p eclipse-gateway"}"#,
            None,
        );
        assert_eq!(call.words, "Running");
        assert_eq!(call.block.as_deref(), Some("cargo test -p eclipse-gateway"));
        assert_eq!(call.plain(), "💻 Running");
    }

    /// The rule the whole file is written to: the arguments never reach the line as JSON.
    ///
    /// `#1215`: twelve hand-written names cannot guard a registry — a tool added tomorrow is
    /// uncovered by construction and the test stays green, which is `#1129`'s trap one layer over.
    /// So the registry is read and every name in it must have a case here: adding a tool to
    /// `ToolRegistry::from_config` fails this test until the table covers it. The runtime-owned
    /// tools that are registered later (`memory`, `delegate`, `flares`, `plan`, the deferral set)
    /// are not in this registry and are the cases below.
    #[test]
    fn no_registered_tool_prints_its_arguments_as_json() {
        let cases = [
            ("read_file", r#"{"path":"a.md","offset":40}"#),
            ("write_file", r#"{"path":"a.md","content":"x"}"#),
            (
                "patch",
                r#"{"path":"a.rs","old_string":"a","new_string":"b"}"#,
            ),
            ("search_files", r#"{"pattern":"voice","file_glob":"*.rs"}"#),
            ("fetch", r#"{"url":"https://example.com/status"}"#),
            ("shell", r#"{"command":"cargo test -p eclipse-gateway"}"#),
            ("process", r#"{"action":"list"}"#),
            (
                "execute_code",
                r#"{"language":"python","code":"print(1)\nprint(2)"}"#,
            ),
            ("memory", r#"{"action":"patch"}"#),
            ("speak", r#"{"text":"one two three"}"#),
            ("question", r#"{"question":"restart it?"}"#),
            ("skill_view", r#"{"name":"eclipse-dev-lab"}"#),
            ("delegate", r#"{"prompt":"do a thing"}"#),
            ("cronjob_manage", r#"{"action":"list"}"#),
            ("view_image", r#"{"path":"shot.png"}"#),
            ("diagnostics", r#"{"paths":["src/lib.rs"]}"#),
        ];
        let cfg = crate::config::ToolsConfig::default();
        let mut registry =
            crate::tools::ToolRegistry::from_config(&cfg, std::path::PathBuf::from("."));
        // `#1300`: the runtime registers `view_image` beside `read_file`, not `from_config`, so a
        // guard that read this registry alone never saw the tool the audit found uncovered.
        crate::tools_image::register(
            &mut registry,
            crate::tools::ReadRoots::new(std::path::Path::new("."), []),
            cfg.read_file,
        );
        let known: Vec<&str> = cases.iter().map(|(name, _)| *name).collect();
        for name in registry.names() {
            assert!(
                known.contains(&name.as_str()),
                "`{name}` is registered and no case here covers it"
            );
        }
        for (name, args) in cases {
            let line = call(name, args, None);
            assert!(
                !line.words.contains('{') && !line.words.contains("path\""),
                "{name} printed its arguments: {}",
                line.words
            );
            assert!(!line.words.is_empty(), "{name} has no words");
            assert!(
                !dumps_arguments(&line.words),
                "{name} has no phrase of its own"
            );
        }
    }

    /// `#1611`: a write shows its file, a program shows its code — clipped, and in their own field.
    ///
    /// The field must not be `block`: every lane draws `block`, Telegram included, and twelve lines
    /// of somebody's HTML in a chat is the one thing this issue is not asking for.
    #[test]
    fn a_write_and_a_program_carry_their_content_as_a_clipped_preview() {
        let mut content = String::new();
        for n in 1..=40 {
            content.push_str(&format!("line {n}\n"));
        }
        let args = serde_json::json!({ "path": "index.html", "content": content }).to_string();
        let drawn = call("write_file", &args, None);
        assert_eq!(drawn.words, "Writing index.html");
        assert_eq!(drawn.block, None, "a file is not the command that ran");
        let preview = drawn.preview.expect("a write previews its file");
        let lines: Vec<&str> = preview.lines().collect();
        assert_eq!(
            lines.len(),
            PREVIEW_LINES + 1,
            "twelve lines and the count of the rest"
        );
        assert_eq!(lines[0], "line 1");
        assert_eq!(lines[PREVIEW_LINES - 1], &format!("line {PREVIEW_LINES}"));
        assert_eq!(*lines.last().unwrap(), "… 28 more lines");

        // Short enough to fit: no tail, because nothing was left out.
        let small = call(
            "write_file",
            r#"{"path":"a.md","content":"one\ntwo\n"}"#,
            None,
        );
        assert_eq!(small.preview.as_deref(), Some("one\ntwo"));
        assert!(
            !small.preview.as_deref().unwrap().contains("more"),
            "a count of nothing left out is noise"
        );

        // The same clip for `execute_code`, which had the identical blind spot.
        let code = serde_json::json!({ "language": "python", "code": content }).to_string();
        let run = call("execute_code", &code, None);
        assert_eq!(run.words, "Running Python code, 40 lines");
        assert_eq!(run.block, None);
        assert!(run
            .preview
            .as_deref()
            .is_some_and(|preview| preview.ends_with("… 28 more lines")));

        // Nothing to show is not a preview of nothing.
        assert_eq!(call("write_file", r#"{"path":"a.md"}"#, None).preview, None);
        assert_eq!(
            call("execute_code", r#"{"code":"   "}"#, None).preview,
            None
        );
        // And a tool that is not writing or running a program carries none either.
        assert_eq!(call("shell", r#"{"command":"ls -la"}"#, None).preview, None);
        assert_eq!(call("read_file", r#"{"path":"a.md"}"#, None).preview, None);
    }

    /// `#1484`: four verbs, one of which writes. A recall drew `Updating memory (recall)`, so every
    /// front — Telegram, dashboard, TUI, worker log — claimed a search had changed the bank.
    #[test]
    fn a_memory_call_says_which_of_its_four_verbs_it_is() {
        let recall = call(
            "memory",
            r#"{"action":"recall","query":"release date"}"#,
            None,
        );
        assert_eq!(recall.words, "Recalling facts: \"release date\"");
        assert_eq!(recall.plain(), "🧠 Recalling facts: \"release date\"");
        assert!(
            !recall.words.contains("Updating"),
            "a recall is not a write: {}",
            recall.words
        );
        // A recall with no query is still a recall and still says so.
        assert_eq!(
            call("memory", r#"{"action":"recall"}"#, None).words,
            "Recalling facts"
        );
        assert_eq!(
            call(
                "memory",
                r#"{"action":"reflect","query":"the budget"}"#,
                None
            )
            .words,
            "Reflecting over memory"
        );
        assert_eq!(
            call("memory", r#"{"action":"add","text":"x"}"#, None).words,
            "Noting it down"
        );
        assert_eq!(
            call("memory", r#"{"action":"list"}"#, None).words,
            "Listing what the bank holds"
        );
        // An absent or unknown action keeps the words this arm has always drawn.
        assert_eq!(call("memory", r#"{}"#, None).words, "Updating memory (add)");
        assert_eq!(
            call("memory", r#"{"action":"patch"}"#, None).words,
            "Updating memory (patch)"
        );
    }

    /// `#1212`: a content search that found nothing answers prose, and a paginated name search
    /// ends with a `[…]` notice — counting either as a file read "1 file" for an empty search.
    #[test]
    fn a_search_that_found_nothing_says_so_instead_of_counting_a_line() {
        assert_eq!(
            verdict("search_files", "no file name matches `zzz` under /w", false),
            "no file name matches `zzz` under /w"
        );
        assert_eq!(
            verdict(
                "search_files",
                "a.rs\nb.rs\n[2 of 40 files — raise `limit` to see more]",
                false
            ),
            "2 files"
        );
        assert_eq!(
            verdict(
                "search_files",
                "a.rs:12:let x = 1;\na.rs:40:let y = 2;",
                false
            ),
            "2 matches in 1 file"
        );
    }

    /// `#1294`: the pagination notice is not a file, and a bracketed path is. `[id].tsx` is a
    /// Next.js route; the filter that skipped every line starting with `[` counted two files as
    /// one and one file as nothing.
    #[test]
    fn a_bracketed_file_name_is_a_file_and_only_the_notice_is_not() {
        assert_eq!(verdict("search_files", "a.rs\n[id].tsx", false), "2 files");
        assert_eq!(verdict("search_files", "[id].tsx", false), "1 file");
        assert_eq!(
            verdict(
                "search_files",
                "a.rs\nb.rs\n[2 of 40 files — raise `limit`]",
                false
            ),
            "2 files"
        );
        // A paginated run that matched nothing still says so: the notice is not a file, and the
        // prose in front of it is what the person needs to read.
        assert_eq!(
            verdict(
                "search_files",
                "no file name matches `zzz` under /w\n[search stopped after 20000 entries]",
                false
            ),
            "no file name matches `zzz` under /w"
        );
    }

    /// `#1300`: a picture's verdict says its shape and weight instead of clamping the tool's own
    /// sentence, and the call line says what it is looking at.
    #[test]
    fn a_picture_verdict_says_its_shape_and_weight() {
        let said = verdict(
            "view_image",
            "shot.png (124000 bytes, image/png, 1920×1080, 121 KiB) — the picture is attached to \
             this result.",
            false,
        );
        assert_eq!(said, "1920×1080 · 121 KiB");
        assert_eq!(
            call("view_image", r#"{"path":"shot.png"}"#, None).words,
            "Looking at shot.png"
        );
    }

    /// `#1391`: a search that answered nothing at all is not a blank verdict — the empty string
    /// rendered as no text beside the tool's mark. The notice half of that arm is still worth
    /// reading, so only an empty line becomes a verdict of its own.
    #[test]
    fn a_search_that_says_nothing_at_all_says_it_matched_nothing() {
        assert_eq!(verdict("search_files", "", false), "no matches");
        assert_eq!(verdict("search_files", "  \n\n", false), "no matches");
        assert_eq!(
            verdict(
                "search_files",
                "[50 of 300 files — raise `limit` to see more]",
                false
            ),
            "[50 of 300 files — raise `limit` to see more]"
        );
    }

    /// `#1392`: the head of the line is a path, and a path can hold a `(` — `screenshot (1).png`.
    /// Splitting on the first bracket stopped inside the name and the numbers were never read.
    #[test]
    fn a_picture_whose_path_holds_a_bracket_still_says_its_shape_and_weight() {
        assert_eq!(
            verdict(
                "view_image",
                "screenshot (1).png (124000 bytes, image/png, 1920×1080, 121 KiB) — the picture is \
                 attached to this result.",
                false
            ),
            "1920×1080 · 121 KiB"
        );
        assert_eq!(
            verdict(
                "speak",
                "wrote `out (1).mp3` (12402 bytes, 6.1s, WAV)",
                false
            ),
            "12.1 kB · 0:06"
        );
    }

    /// `#1213`: `[INFO] 42 rows processed` is not a JSON document, and saying "returned a result"
    /// about it threw the output away.
    #[test]
    fn output_that_starts_with_a_bracket_but_is_not_json_is_clipped_not_summarised() {
        assert_eq!(
            verdict("execute_code", "[INFO] 42 rows processed", false),
            "[INFO] 42 rows processed"
        );
        assert_eq!(
            verdict("execute_code", r#"{"a":1,"b":2}"#, false),
            "returned 2 fields"
        );
        assert_eq!(
            verdict("execute_code", "[1,2,3]", false),
            "returned 3 items"
        );
    }

    /// `#1214`: a `[lines …]` notice inside a file's own content is not the file's count.
    #[test]
    fn a_line_notice_in_a_files_content_is_not_the_files_count() {
        assert_eq!(
            verdict(
                "read_file",
                "one\ntwo\n[lines 1-900 of 900 — end of file]\n",
                false
            ),
            "1–900 of 900 lines"
        );
        assert_eq!(
            verdict(
                "read_file",
                "the log said: [lines 1-900 of 900 — end of file]\nand then stopped\n",
                false
            ),
            "2 lines"
        );
    }

    #[test]
    fn a_path_with_no_phrase_of_its_own_is_described_by_its_tool() {
        // An MCP server's tool is drawn from its own parts.
        let line = call("mcp__git__log", r#"{"n":3}"#, None);
        assert_eq!(line.words, "git · log");
        // A stranger's tool is drawn from what it says about the call — and never from the blob.
        let line = call(
            "notes_add",
            r#"{"text":"buy milk"}"#,
            Some("add a note: buy milk"),
        );
        assert_eq!(line.words, "add a note: buy milk");
        let line = call(
            "notes_add",
            r#"{"text":"buy milk"}"#,
            Some("notes_add {\"text\":\"buy milk\"}"),
        );
        assert_eq!(line.words, "notes_add", "raw arguments are not a phrase");
    }

    #[test]
    fn a_missing_argument_does_not_leave_a_dangling_space() {
        let line = call("skill_view", "{}", None);
        assert_eq!(line.words, "Reading skill");
    }

    #[test]
    fn a_verdict_counts_what_the_tool_did() {
        assert_eq!(
            verdict(
                "read_file",
                "alpha\nbeta\n\n[lines 40-79 of 312 — end of file]",
                false
            ),
            "40–79 of 312 lines"
        );
        assert_eq!(
            verdict("shell", "exit code: 0\nstdout:\na\nb\nstderr:\n", false),
            "exit 0 · 2 lines"
        );
        assert_eq!(
            verdict(
                "shell",
                "exit code: 127\nstdout:\nstderr:\nsh: nope: not found\n",
                false
            ),
            "exit 127"
        );
        assert_eq!(
            verdict(
                "search_files",
                "a.rs:3:voice\nb.rs:9:voice\nb.rs:11:voice\n",
                false
            ),
            "3 matches in 2 files"
        );
        assert_eq!(
            verdict("write_file", "wrote 2048 bytes to a.md", false),
            "wrote 2.0 kB"
        );
        assert_eq!(
            verdict("patch", "@@ -1,2 +1,2 @@\n a\n-b\n+c\n", false),
            "1 hunk · +1 −1"
        );
        assert_eq!(
            verdict(
                "fetch",
                "status: 200\nhttps://x\ntext/html → text\n\nbody\n",
                false
            ),
            "200 · 1 line"
        );
        assert_eq!(
            verdict("speak", "wrote `out.mp3` (12402 bytes, 6.1s, WAV)", false),
            "12.1 kB · 0:06"
        );
    }

    /// A result this file does not understand is never pasted raw.
    #[test]
    fn an_unknown_result_says_what_shape_it_is() {
        assert_eq!(
            verdict("plugin_thing", "{\"a\":1,\"b\":2}", false),
            "returned 2 fields"
        );
        assert_eq!(
            verdict("plugin_thing", "[1,2,3]", false),
            "returned 3 items"
        );
        assert_eq!(verdict("plugin_thing", "all good", false), "all good");
        assert_eq!(verdict("plugin_thing", "", false), "done");
    }

    /// `#1999`: an arm with nothing to say said it as the empty string, which is a blank slot in
    /// the transcript while `failed`, `done` and `no lines` are all words. Every tool that
    /// answered with silence now says `done`.
    #[test]
    fn a_tool_that_answered_nothing_says_done() {
        for name in [
            "write_file",
            "patch",
            "shell",
            "script",
            "diagnostics",
            "fetch",
            "speak",
            "view_image",
        ] {
            assert_eq!(verdict(name, "", false), "done", "for `{name}`");
            assert_eq!(verdict(name, "  \n\n", false), "done", "for `{name}`");
        }
    }

    #[test]
    fn a_failure_keeps_the_reason_and_nothing_else() {
        let line = verdict("shell", "the command could not start: ENOENT", true);
        assert_eq!(line, "the command could not start: ENOENT");
        assert_eq!(verdict("shell", "", true), "failed");
    }

    #[test]
    fn a_url_loses_its_scheme() {
        assert_eq!(bare_url("https://example.com/a"), "example.com/a");
        assert_eq!(bare_url("http://example.com/a"), "example.com/a");
    }

    /// `#1179`: `offset` is `"type":"integer"` in the schema, so a phrase that only read strings
    /// lost "from line 40" on all three surfaces at once — a bug this test was written to catch
    /// after the web crate's copy of it failed. A number and its string form are the same number.
    #[test]
    fn a_line_number_is_read_whether_it_is_a_number_or_a_string() {
        let line = call("read_file", r#"{"path":"src/main.rs","offset":40}"#, None);
        assert_eq!(line.words, "Reading src/main.rs from line 40");
        let line = call("read_file", r#"{"path":"src/main.rs","offset":"40"}"#, None);
        assert_eq!(line.words, "Reading src/main.rs from line 40");
        let line = call("read_file", r#"{"path":"src/main.rs"}"#, None);
        assert_eq!(line.words, "Reading src/main.rs");
    }

    /// `#2919`: a call row kept its present-tense phrase after the call settled — `✓ 💻 Running ·
    /// rm -f … · exit 0` said a finished call was still running. The settled spelling is the past
    /// one, and nothing else about the call changes.
    #[test]
    fn a_settled_call_is_worded_in_the_past_tense() {
        let args = r#"{"command":"rm -f /tmp/x"}"#;
        let running = call("shell", args, None);
        assert_eq!(running.words, "Running");
        let settled = running.settled();
        assert_eq!(settled.words, "Ran");
        assert_eq!(settled.icon, running.icon, "the face is the same call's");
        assert_eq!(
            settled.block, running.block,
            "the command under it is the same command"
        );
        // A tool that words its call as a noun — an unfamiliar name falls through to its own id —
        // is untouched: there is no verb to put in the past.
        let named = call("some_mcp_tool", r#"{"path":"plan.md"}"#, None);
        assert_eq!(
            named.settled().words,
            named.words,
            "a phrase that names no verb was rewritten: {:?}",
            named.words
        );
        // And the present participles this file does use all settle to their past form.
        let read = call("read_file", r#"{"path":"plan.md"}"#, None);
        assert_eq!(read.words, "Reading plan.md");
        assert_eq!(read.settled().words, "Read plan.md");
        // A phrase that opens with a word that merely starts like a verb is not a verb.
        assert_eq!(super::past_tense("Runner up"), "Runner up");
        assert_eq!(super::past_tense("Reading notes.md"), "Read notes.md");
        assert_eq!(
            super::past_tense("Running shell code, 3 lines"),
            "Ran shell code, 3 lines"
        );
    }
}
