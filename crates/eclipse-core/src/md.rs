//! `#901`: one parse of an assistant reply, in core, for three surfaces to draw.
//!
//! A reply is markdown, and three surfaces draw it: the CLI's stderr/stdout printer, the
//! full-screen interface, and the dashboard. Two of them had no parser at all, and the one that
//! did — `eclipse_cli::markdown` — emitted ANSI directly, so its rules could not be reused and
//! could not be checked anywhere but the terminal.
//!
//! This module answers *what a line is*, never *what it looks like*. It returns blocks and spans,
//! the same shape `diff::Row` already has, and each surface chooses colour, a frame and a width
//! from that. A rule that lives in a page is a rule no test in this repository can check; a rule
//! that lives here is checked once and obeyed by all three.
//!
//! Two rules are worth stating because they are the ones a renderer gets wrong:
//!
//! * **A fenced block is literal.** Inside a fence, `**1**` is four characters of code, not bold
//!   text. The fence's own state is carried by [`Parser`] between lines, so a block that opens on
//!   one line and closes ten lines later is one block.
//! * **A wrong highlight is worse than none.** Token colour comes from a small table per language,
//!   not a grammar: an unknown language — and anything the table does not recognise — is drawn in
//!   one colour. A reader cannot tell a keyword from a lie, so we never guess.
//!
//! The parse is line-oriented on purpose. A reply streams: the printer holds back an incomplete
//! line until its newline arrives, and the interface hands finished lines over to the scrollback
//! as they are done. A parser that needed the whole text would draw a different transcript while
//! a run was live than after a reload.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A language a fenced block can be coloured in.
///
/// The set is what this agent actually writes, not a catalogue. Everything else is [`Lang::Other`]
/// and is drawn in one colour, with the name the model gave it still shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lang {
    Rust,
    Python,
    Bash,
    Json,
    Toml,
    Js,
    Other,
}

impl Lang {
    /// The language of a fence's info string (` ```rust `, ` ```py title=x `).
    pub fn of(info: &str) -> Lang {
        let first = info
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        match first.as_str() {
            "rust" | "rs" => Lang::Rust,
            "python" | "py" | "python3" => Lang::Python,
            "bash" | "sh" | "shell" | "zsh" | "console" => Lang::Bash,
            "json" | "jsonc" | "json5" => Lang::Json,
            "toml" => Lang::Toml,
            "js" | "javascript" | "jsx" | "ts" | "typescript" | "tsx" | "mjs" | "node" => Lang::Js,
            _ => Lang::Other,
        }
    }

    /// The language a *file path* names, for a tool body that carries no fence info (`#2981`).
    ///
    /// `tools` hand back a `path` argument far more often than they hand back a fence, so
    /// `read_file`'s content and `write_file`'s preview need the same answer `Lang::of` gives a
    /// model's ` ```rust ` — one table, so the two surfaces colour one file the same way.
    /// Extensions with no entry are [`Lang::Other`], which draws plain rather than guessing wrong.
    pub fn from_path(path: &str) -> Lang {
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Lang::Rust,
            "py" | "pyi" | "pyw" => Lang::Python,
            "sh" | "bash" | "zsh" | "ksh" | "fish" => Lang::Bash,
            "json" | "jsonc" | "json5" => Lang::Json,
            "toml" => Lang::Toml,
            "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "node" => Lang::Js,
            _ => Lang::Other,
        }
    }
}

/// What a span of a line is: a kind of prose, or a kind of code token.
///
/// Emphasis is *not* one of these: a span can be bold and a link at once, or bold inside a link's
/// label, and one kind cannot say two things (`#2719`, `#2721`). It rides in [`Span::style`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Text drawn as written.
    Plain,
    /// An inline `` `code` `` span, and — inside a fence — nothing: fenced text is [`Kind::Plain`]
    /// until a token table claims part of it.
    Code,
    Link,
    /// The ` (target)` a link carries after its label: a target is not emphasis and is not bolded
    /// with the label it belongs to (`#2721`).
    Url,
    /// The `[image: alt]` a picture's markdown collapses to.
    Image,
    /// A list's bullet.
    Bullet,
    /// A block quote's bar, and the indent a nested list item is drawn at.
    Bar,
    Keyword,
    Str,
    Comment,
    Number,
    Func,
    Type,
}

/// The emphasis a span carries, as flags a surface combines with its kind (`#2719`, `#2721`).
///
/// Plain text has none, and the JSON keeps the old shape for it: a `Style` that says nothing
/// serialises to nothing at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Style {
    #[serde(default)]
    pub strong: bool,
    #[serde(default)]
    pub em: bool,
}

impl Style {
    /// Nothing at all — the style most spans have.
    pub fn is_plain(&self) -> bool {
        !self.strong && !self.em
    }
}

/// One run of a line and what it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub text: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Style::is_plain")]
    pub style: Style,
    /// The target a link span points at, already through [`allowed_target`] (`#2891`). Only a
    /// link carries one: a surface that can draw a link as a link needs the URL, and reading it
    /// back out of the ` (target)` tail is what the tail is for a surface that cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl Span {
    pub fn new(text: impl Into<String>, kind: Kind) -> Span {
        Span {
            text: text.into(),
            kind,
            style: Style::default(),
            url: None,
        }
    }
}

/// What a whole line is, before any colour is chosen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    /// Prose: paragraphs, list items and quotes alike. The spans carry the decoration.
    Body,
    /// A `#`..`####` header, with its level. Five or more `#` stay [`LineKind::Body`].
    Heading(u8),
    /// The opening line of a fence: a frame's top, carrying the language when one was named.
    Fence { lang: Lang, info: String },
    /// A line inside a fence, tokenised when the language is known.
    Code,
    /// The closing line of a fence: a frame's bottom.
    FenceEnd,
    /// One row of a GFM pipe table, with the alignment its columns asked for and whether it is the
    /// header row. The cells are the spans, ` │ ` between them, so a surface that draws no colour
    /// at all still reads a row. The delimiter line itself is not a line of its own: it is what
    /// turned the row above it into a header, and a surface draws its rule from `head` (`#2718`).
    Table { align: Vec<Align>, head: bool },
    /// A list item, and how deep it is nested: `-` is 0, `  -` is 1, `    -` is 2 (`#2720`).
    ListItem { depth: u8 },
}

/// How a table's column is meant to be read, from its `|---|` delimiter row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    Left,
    Center,
    Right,
}

/// One line of a parsed reply.
///
/// A `line` is not always one [`Line`]: a GFM table's header row is held back until the delimiter
/// row under it arrives, so the parser answers a delimiter line with the header it had held
/// (`#2718`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub kind: LineKind,
    pub spans: Vec<Span>,
}

impl Line {
    fn new(kind: LineKind, spans: Vec<Span>) -> Line {
        Line { kind, spans }
    }

    /// A line as prose, markers and all — what a held table candidate turns back into when the
    /// delimiter row under it never came (`#2718`).
    fn prose(text: &str) -> Line {
        Line::new(LineKind::Body, inline(text))
    }

    /// The line's text with every marker removed — what a reader would see on a surface that
    /// draws no colour at all.
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

/// Fence state carried between lines. Create one per reply and feed it every line in order.
#[derive(Debug, Clone, Default)]
pub struct Parser {
    /// Inside a fenced block opened with this character, this many times, in this language.
    fence: Option<(char, usize, Lang, String)>,
    /// A pipe-table row waiting for the delimiter line under it, as the raw line it was
    /// (`#2718`). One row, because only the first row of a table is ever in doubt.
    held: Option<String>,
    /// The alignments of the table being read, once its delimiter line has settled it.
    align: Option<Vec<Align>>,
}

impl Parser {
    /// Forget any open fence, table or held row. Call between replies.
    pub fn reset(&mut self) {
        self.fence = None;
        self.held = None;
        self.align = None;
    }

    /// Whether a fence is still open — the state a surface needs when it stops mid-block.
    pub fn in_fence(&self) -> bool {
        self.fence.is_some()
    }

    /// The row a table is holding back, still undecided: a surface that stops mid-reply should
    /// draw it as prose (`#2718`), because no delimiter row arrived to say otherwise.
    pub fn flush(&mut self) -> Option<Line> {
        self.held.take().map(|l| Line::prose(&l))
    }

    /// Parse one line (without its newline), answering every line it settles.
    ///
    /// Two lines can come back: a held table candidate that turned out to be prose, and then this
    /// line. And none can come back: a pipe row that may still become a table's header.
    pub fn line(&mut self, line: &str) -> Vec<Line> {
        let trimmed = line.trim_start();
        if let Some((ch, len, lang, _)) = self.fence.clone() {
            let run = trimmed.chars().take_while(|&c| c == ch).count();
            if run >= len && trimmed[run * ch.len_utf8()..].trim().is_empty() {
                self.fence = None;
                return vec![Line::new(LineKind::FenceEnd, Vec::new())];
            }
            if line.is_empty() {
                return vec![Line::new(LineKind::Code, Vec::new())];
            }
            return vec![Line::new(LineKind::Code, code_spans(lang, line))];
        }
        // Inside a table every pipe row is a row, until one is not.
        if let Some(align) = self.align.clone() {
            match table_row(line) {
                Some(cells) if cells.len() == align.len() => {
                    return vec![Line::new(
                        LineKind::Table { align, head: false },
                        table_spans(&cells),
                    )]
                }
                // `#2890`: two tables written one under the other. GFM absorbs any pipe row into
                // the table it is inside, so the second table's `|---|---|---|` arrived as a row
                // of `---` cells and both tables' columns scrambled into one. A row whose cell
                // count is not the table's is not a row of it: the table ends here and this line
                // goes through the ordinary pipe-row path, where a row followed by a delimiter
                // row is the next table's head — the same reading `readme` prose gets.
                Some(_) | None => self.align = None,
            }
        }
        // The held row is a header only when this line is its delimiter row.
        if let Some(held) = self.held.clone() {
            if let Some(align) = table_delimiter(line, table_row(&held).map_or(0, |c| c.len())) {
                self.held = None;
                self.align = Some(align.clone());
                let cells = table_row(&held).unwrap_or_default();
                return vec![Line::new(
                    LineKind::Table { align, head: true },
                    table_spans(&cells),
                )];
            }
        }
        if table_row(line).is_some() {
            // Hold it: this line is a table's header or it is prose, and only the next line knows.
            // Anything already held is prose now, and comes back ahead of the row going in.
            let out: Vec<Line> = self.flush().into_iter().collect();
            self.held = Some(line.to_string());
            return out;
        }
        let mut out: Vec<Line> = self.flush().into_iter().collect();
        if let Some((ch, len, info)) = fence_open(trimmed) {
            let lang = Lang::of(&info);
            self.fence = Some((ch, len, lang, info.clone()));
            out.push(Line::new(LineKind::Fence { lang, info }, Vec::new()));
            return out;
        }
        if let Some((level, text)) = header(line) {
            // A heading's own markers are still markers: `## **bold**` is a bold heading, not a
            // heading with two asterisks in it.
            out.push(Line::new(LineKind::Heading(level), inline(text)));
            return out;
        }
        if trimmed.starts_with('>') {
            let mut depth = 0u8;
            let mut body = trimmed;
            while let Some(rest) = body.strip_prefix('>') {
                depth = depth.saturating_add(1);
                body = rest.strip_prefix(' ').unwrap_or(rest);
            }
            let mut spans = vec![Span::new("│ ".repeat(depth as usize), Kind::Bar)];
            spans.extend(inline(body));
            out.push(Line::new(LineKind::Body, spans));
            return out;
        }
        let indent = &line[..line.len() - trimmed.len()];
        if let Some(item) = list_marker(trimmed) {
            // `#2720`: the indent is a depth, not four spaces of plain text — a surface can only
            // draw a hierarchy if the parse says there is one. Two cells per level, the width a
            // bullet and the space beside it already take.
            let depth = (indent.chars().count() / 2).min(u8::MAX as usize) as u8;
            let mut spans = Vec::new();
            if depth > 0 {
                spans.push(Span::new("  ".repeat(depth as usize), Kind::Bar));
            }
            spans.push(Span::new("•", Kind::Bullet));
            spans.push(Span::new(" ", Kind::Plain));
            spans.extend(inline(item));
            out.push(Line::new(LineKind::ListItem { depth }, spans));
            return out;
        }
        out.push(Line::prose(line));
        out
    }
}

/// Parse a whole reply, one entry per line, no trailing newline added.
pub fn parse(text: &str) -> Vec<Line> {
    let mut parser = Parser::default();
    let mut out = Vec::new();
    for line in text.split('\n') {
        out.extend(parser.line(line));
    }
    out.extend(parser.flush());
    out
}

/// The lines of `text` that start at or after `from` characters and before `to`.
///
/// The interface hands a growing answer to the scrollback in character ranges (`#837`), and a
/// fence that opened before the range still has to be drawn as a fence: the parse always starts at
/// the beginning of the reply and only the *reporting* is sliced.
pub fn parse_range(text: &str, from: usize, to: usize) -> Vec<Line> {
    let mut parser = Parser::default();
    let mut out = Vec::new();
    let mut at = 0usize;
    for line in text.split('\n') {
        let settled = parser.line(line);
        if at >= from && at < to {
            out.extend(settled);
        }
        at += line.chars().count() + 1; // the newline that ended it
    }
    if at >= from && at < to {
        out.extend(parser.flush());
    }
    out
}

/// A list marker at the head of an already-trimmed line, with the item's text after it.
fn list_marker(trimmed: &str) -> Option<&str> {
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|m| trimmed.strip_prefix(m))
}

/// The cells of a GFM pipe-table row — what a surface that draws its own frame needs, and what
/// `Parser::line` reads a table from (`#2718`).
pub fn table_cells(line: &str) -> Option<Vec<String>> {
    table_row(line)
}

/// The alignments a `|---|` delimiter row asks for, given the column count of the row above it.
pub fn table_aligns(line: &str, columns: usize) -> Option<Vec<Align>> {
    table_delimiter(line, columns)
}

/// The cells of a GFM pipe-table row, or `None` when the line has no pipe at all.
///
/// A `\|` inside a cell is a literal pipe, not a cell edge. The outer pipes are optional, which
/// is what GFM says, so `a | b` and `| a | b |` are the same two cells.
///
/// A pipe inside an inline code span is cell text too (`#2888`): GFM splits a row on its pipes
/// before it looks for code spans, which is what the dashboard's own table reader does, but this
/// scan feeds a parser that *does* parse each cell as markdown — so a row counted one way and
/// rendered the other lost its table altogether. The backticks are kept in the cell; `inline` is
/// what turns them into a code span. A backtick run with no closing run of the same length is not
/// a code span, so one stray backtick cannot swallow the rest of the row.
fn table_row(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if !t.contains('|') {
        return None;
    }
    let mut cells: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cur.push('|');
            }
            '`' => {
                let mut run = String::from('`');
                while chars.peek() == Some(&'`') {
                    run.push(chars.next().unwrap_or('`'));
                }
                let n = run.chars().count();
                cur.push_str(&run);
                // When this run opens a code span, take the rest of it — backticks included — into
                // the cell, so a pipe inside it is text rather than a cell edge.
                let rest: String = chars.clone().collect();
                if let Some(span) = code_span_text(&rest, n) {
                    let tail = span.to_string();
                    cur.push_str(&tail);
                    for _ in 0..tail.chars().count() {
                        chars.next();
                    }
                }
            }
            '|' => cells.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    cells.push(cur);
    if t.starts_with('|') {
        cells.remove(0);
    }
    if t.ends_with('|') && !cells.is_empty() {
        cells.pop();
    }
    if cells.is_empty() {
        return None;
    }
    Some(cells.iter().map(|c| c.trim().to_string()).collect())
}

/// How much of `rest` a code-span run of `run` backticks spans, when it spans anything: the
/// closing run and everything between (`#2888`).
///
/// A code span is allowed to contain a `|`, which is the whole point — the run is paired with the
/// next run of the *same length* anywhere on the line, and the pipes between them are its text.
/// `None` when there is no such run, so a backtick that opens nothing leaves the row split on its
/// pipes exactly as it was.
fn code_span_text(rest: &str, run: usize) -> Option<&str> {
    let mut i = 0usize;
    let bytes = rest.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - start == run {
                return Some(&rest[..i]);
            }
            continue;
        }
        i += 1;
    }
    None
}

/// The alignments a `|---|:---:|---:|` delimiter row asks for, and only when it has exactly one
/// entry per column of the row it sits under.
fn table_delimiter(line: &str, columns: usize) -> Option<Vec<Align>> {
    let t = line.trim();
    if columns == 0 || !t.contains('-') {
        return None;
    }
    let cells = table_row(t)?;
    if cells.len() != columns {
        return None;
    }
    let mut out = Vec::with_capacity(columns);
    for cell in &cells {
        let left = cell.starts_with(':');
        let right = cell.ends_with(':');
        let dashes = cell.trim_start_matches(':').trim_end_matches(':');
        if dashes.is_empty() || !dashes.chars().all(|c| c == '-') {
            return None;
        }
        out.push(if left && right {
            Align::Center
        } else if right {
            Align::Right
        } else {
            Align::Left
        });
    }
    Some(out)
}

/// One table row's spans: the cells with a ` │ ` between them, each cell parsed as prose.
fn table_spans(cells: &[String]) -> Vec<Span> {
    let mut out = Vec::new();
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(Span::new(" │ ", Kind::Bar));
        }
        out.extend(inline(cell));
    }
    out
}

/// The cells of one table row, split at the ` │ ` separators [`table_spans`] put between them
/// (`#2746`).
///
/// The parse keeps a row as one run of spans, which is what a surface that draws no columns reads
/// — and that was the whole of every surface, so a table arrived as a paragraph with pipes
/// floating wherever each row's own text ended. A surface that draws a *column* needs the cells
/// back, and it must not recover them by searching for the `│` glyph: the glyph is ours, and a
/// cell that happened to contain one would split a column in two.
///
/// Splitting on [`Kind::Bar`] is total and exact, because the parse emits that kind in a table row
/// for the separator and for nothing else — `inline` never produces one, which
/// `a_table_row_splits_back_into_its_cells` asserts.
pub fn table_cells_of(line: &Line) -> Vec<Vec<Span>> {
    let mut cells: Vec<Vec<Span>> = vec![Vec::new()];
    for span in &line.spans {
        if span.kind == Kind::Bar {
            cells.push(Vec::new());
        } else if let Some(cell) = cells.last_mut() {
            cell.push(span.clone());
        }
    }
    cells
}

fn fence_open(trimmed: &str) -> Option<(char, usize, String)> {
    let ch = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    let info = &trimmed[len..];
    if len < 3 {
        return None;
    }
    // `#2725`: a run of the fence's own character in the info string is a closing run, which
    // makes the whole line an inline code span and not a fence that never closes. A backtick
    // fence could never carry one; a tilde fence could, and `~~~inline~~~` took the rest of the
    // reply with it.
    let closes_here = info.chars().any(|c| c == ch) && {
        let mut rest = info.chars().peekable();
        let mut found = false;
        while let Some(c) = rest.next() {
            if c != ch {
                continue;
            }
            let mut run = 1;
            while rest.next_if_eq(&ch).is_some() {
                run += 1;
            }
            if run >= len {
                found = true;
                break;
            }
        }
        found
    };
    if closes_here {
        return None;
    }
    let first = info.split_whitespace().next().unwrap_or("");
    Some((ch, len, first.to_string()))
}

fn header(line: &str) -> Option<(u8, &str)> {
    let t = line.trim_start();
    if line.len() - t.len() > 3 {
        return None;
    }
    let level = t.chars().take_while(|&c| c == '#').count();
    if !(1..=4).contains(&level) {
        return None;
    }
    let text = t[level..].strip_prefix(' ')?.trim();
    if text.is_empty() {
        return None;
    }
    Some((level as u8, text))
}

/// Matching closer for every bracket on the line, in one pass.
///
/// `parse_link` used to scan to the end of the line for *every* unmatched `[` and every unmatched
/// `(` — the same quadratic shape `#1057` fixed for `*`, from the other side (#1403). A
/// right-to-left stack pass gives each opener its closer once, so a lookup is O(1) and a line is
/// O(n) however hostile it is. Nesting is preserved: `[[a]]`'s first `[` still closes on the last
/// `]`, which is what depth counting answered before.
fn closers(chars: &[char]) -> (Vec<usize>, Vec<usize>) {
    let n = chars.len();
    let mut brackets = vec![usize::MAX; n + 1];
    let mut parens = vec![usize::MAX; n + 1];
    let mut open_square: Vec<usize> = Vec::new();
    let mut open_round: Vec<usize> = Vec::new();
    for j in (0..n).rev() {
        match chars[j] {
            ']' => open_square.push(j),
            '[' => brackets[j] = open_square.pop().unwrap_or(usize::MAX),
            ')' => open_round.push(j),
            '(' => parens[j] = open_round.pop().unwrap_or(usize::MAX),
            _ => {}
        }
    }
    (brackets, parens)
}

/// May a renderer draw this target as a link?
///
/// An allow-list, not a block-list: `http`, `https`, `mailto`, and a target with no scheme at all
/// — relative, `#anchor`, `//host/path`. `javascript:`, `data:`, `vbscript:` and `file:` are
/// refused, and a refused target leaves the whole link as literal text, so no surface is ever
/// handed a target that runs or embeds something (#1404). A control character in the target is a
/// refusal too: the scheme is what runs, and `java\u{1}script:` is that scheme with a byte in it.
fn allowed_target(url: &str) -> bool {
    if url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, _)) = url.split_once(':') else {
        return true;
    };
    // `#1549`: a scheme is `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` (RFC 3986 §3.1), and
    // nothing else. Everything before the first `:` used to be taken as one, so `#section:1` and
    // `?q=a:b` — a same-document anchor and a query, both with a colon in them — were read as
    // schemes and refused, which turns the whole link into literal text. `#` and `?` cannot begin a
    // scheme; a target that does not begin with one is relative, and relative is allowed.
    if !is_scheme(scheme) {
        return true;
    }
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "mailto"
    )
}

/// Is `candidate` the shape of a URI scheme (`#1549`)? An empty one is not, and neither is anything
/// carrying a `/` — `//host/path` is a network-path reference, not a scheme.
fn is_scheme(candidate: &str) -> bool {
    let mut chars = candidate.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// `[text](url)` starting at `chars[i] == '['`: returns (text, url, index after `)`).
///
/// `brackets` and `parens` are [`closers`]' tables: the close of this `[` and the close of the `(`
/// that follows it. Both were scans to the end of the line before #1403. `to` is the end of the
/// span being scanned, so a closer outside a nested span is not taken for its own (`#1997`).
fn parse_link(
    chars: &[char],
    i: usize,
    brackets: &[usize],
    parens: &[usize],
    to: usize,
) -> Option<(String, String, usize)> {
    let close = *brackets.get(i).unwrap_or(&usize::MAX);
    if close == usize::MAX {
        return None;
    }
    let open = close + 1;
    if chars.get(open) != Some(&'(') {
        return None;
    }
    let end = *parens.get(open).unwrap_or(&usize::MAX);
    if end == usize::MAX {
        return None;
    }
    if end + 1 > to {
        return None;
    }
    // `#1997`: CommonMark's target may carry a title after the URL — `[a](https://x.test "q")` —
    // and refusing every target with whitespace in it made those links render as literal text. The
    // URL is the first word; anything after it is a title, and a title has to be quoted, so
    // `[a](b c)` is still not a link.
    let target: String = chars[close + 2..end].iter().collect();
    let mut words = target.split_whitespace();
    let url = words.next().unwrap_or_default().to_string();
    let title = words.collect::<Vec<_>>().join(" ");
    if url.is_empty() || !allowed_target(&url) {
        return None;
    }
    let quoted = title.len() >= 2
        && ((title.starts_with('"') && title.ends_with('"'))
            || (title.starts_with('\'') && title.ends_with('\'')));
    if !title.is_empty() && !quoted {
        return None;
    }
    Some((chars[i + 1..close].iter().collect(), url, end + 1))
}

/// CommonMark's inline-code rule: remove exactly one space from each end, and only when both ends
/// have one and the content is not all spaces. `` `  x  ` `` is ` x `, `` ` a ` `` is `a`, and
/// `` `   ` `` stays a code span rather than collapsing to nothing.
fn strip_one_space(code: &str) -> &str {
    if code.starts_with(' ') && code.ends_with(' ') && !code.trim().is_empty() {
        &code[1..code.len() - 1]
    } else {
        code
    }
}

/// A `*` run on a line: how many delimiters it has, whether it may open or close, and the matches
/// the emphasis pass made against it (`#2723`).
#[derive(Debug, Clone, Default)]
struct Star {
    len: usize,
    can_open: bool,
    can_close: bool,
    /// Each delimiter the run spent opening: 1 is em, 2 is strong. A run of three spends both.
    opens: Vec<u8>,
    /// Each delimiter the run spent closing, in the same vocabulary.
    closes: Vec<u8>,
}

impl Star {
    fn opened(&self) -> usize {
        self.opens.iter().map(|&n| usize::from(n)).sum()
    }

    fn closed(&self) -> usize {
        self.closes.iter().map(|&n| usize::from(n)).sum()
    }

    /// How many of the run's asterisks are still literal text.
    fn left(&self) -> usize {
        self.len.saturating_sub(self.opened() + self.closed())
    }
}

/// One piece of a line's inline parse, before the emphasis runs are paired up.
///
/// The flat form is what makes `***x***` and `**a *b***` come out right (`#2723`): a run of
/// asterisks is a thing the emphasis pass can spend one delimiter at a time, which a nested
/// "find the matching closer" scan cannot do. It is also what lets a link's label and a link's
/// target carry different styles (`#2719`, `#2721`).
enum Atom {
    /// Text whose kind is already settled: a literal character, a code span.
    Lit { text: String, kind: Kind },
    /// A link's or picture's label, parsed on its own so `[**bold**](url)` keeps its bold. A
    /// link's label carries the target too, because the surface that draws it as a link needs it
    /// (`#2891`).
    Label {
        spans: Vec<Span>,
        kind: Kind,
        url: Option<String>,
    },
    /// The ` (target)` a link carries. Never emphasised: it is not part of the label (`#2721`).
    Tail(String),
    /// A run of `*` (`#2723`).
    Star(Star),
}

/// The closer tables one line's inline scan needs, built once.
///
/// `brackets`/`parens` give the matching closer of every `[` and `(`; `ticks`/`tildes` the start of
/// every run of backticks or tildes by its length. Emphasis needs no table any more: the runs are
/// paired in one pass over the line (`#2723`).
struct Tables {
    brackets: Vec<usize>,
    parens: Vec<usize>,
    ticks: BTreeMap<usize, Vec<usize>>,
    tildes: BTreeMap<usize, Vec<usize>>,
}

/// Every run of `ch` on a line, indexed by the run's length (`#2100`).
fn runs_of(chars: &[char], ch: char) -> BTreeMap<usize, Vec<usize>> {
    let mut runs: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    if !chars.contains(&ch) {
        return runs;
    }
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ch {
            let start = i;
            while i < chars.len() && chars[i] == ch {
                i += 1;
            }
            runs.entry(i - start).or_default().push(start);
        } else {
            i += 1;
        }
    }
    runs
}

impl Tables {
    /// The two bracket tables cost two `usize` per character, and prose without a `[` is most of a
    /// reply (#1403); a line with no backtick owes no run index either (#2100).
    fn of(chars: &[char]) -> Self {
        let (brackets, parens) = if chars.contains(&'[') {
            closers(chars)
        } else {
            (Vec::new(), Vec::new())
        };
        Self {
            brackets,
            parens,
            ticks: runs_of(chars, '`'),
            tildes: runs_of(chars, '~'),
        }
    }

    /// The first run of exactly `n` `ch` at or after `from`, ending at or before `to`.
    ///
    /// The run has to fit inside the span: a closer past `to` belongs to an enclosing one.
    fn run_closer(
        &self,
        runs: &BTreeMap<usize, Vec<usize>>,
        from: usize,
        n: usize,
        to: usize,
    ) -> Option<usize> {
        let starts = runs.get(&n)?;
        let at = starts.partition_point(|&start| start < from);
        starts.get(at).copied().filter(|&start| start + n <= to)
    }

    fn backtick_closer(&self, from: usize, n: usize, to: usize) -> Option<usize> {
        self.run_closer(&self.ticks, from, n, to)
    }

    fn tilde_closer(&self, from: usize, n: usize, to: usize) -> Option<usize> {
        self.run_closer(&self.tildes, from, n, to)
    }
}

/// The inline spans of one line of prose.
///
/// Emphasis is a [`Style`] on a span and never a [`Kind`]: `**bold**` inside a link's label has to
/// be a bold link, and one enum cannot say two things (`#2719`).
fn inline(s: &str) -> Vec<Span> {
    let chars: Vec<char> = s.chars().collect();
    let tables = Tables::of(&chars);
    let mut atoms = atoms_of(&chars, 0, chars.len(), &tables);
    pair_emphasis(&mut atoms);
    let mut out: Vec<Span> = Vec::new();
    emit(&atoms, &mut out);
    merge(out)
}

/// Which characters of `chars[from..to]` a backslash made literal (`#2724`).
///
/// Both the backslash and the character it escapes are marked: the pair is one piece of plain text
/// as far as the emphasis pass is concerned.
fn escaped_mask(chars: &[char], from: usize, to: usize) -> Vec<bool> {
    let mut escaped = vec![false; chars.len()];
    let mut i = from;
    while i < to {
        if chars[i] == '\\' && i + 1 < to && chars[i + 1].is_ascii_punctuation() {
            escaped[i] = true;
            escaped[i + 1] = true;
            i += 2;
        } else {
            i += 1;
        }
    }
    escaped
}

/// Split `chars[from..to]` into the pieces the emphasis pass works on.
///
/// A code span, a `\`-escaped character and a link's target are consumed whole here, which is what
/// keeps `*` inside them from ever becoming a delimiter (`#2722`, `#2724`).
fn atoms_of(chars: &[char], from: usize, to: usize, tables: &Tables) -> Vec<Atom> {
    // `#2724`: which characters a `\` made literal. A `*` beside one of them is not a delimiter:
    // `\**not bold\**` escapes both markers, and reading the escaped `*` as text beside the run
    // would pair the two middle asterisks into emphasis the writer escaped away.
    let escaped = escaped_mask(chars, from, to);
    let mut out: Vec<Atom> = Vec::new();
    let mut plain = String::new();
    macro_rules! flush {
        () => {
            if !plain.is_empty() {
                out.push(Atom::Lit {
                    text: std::mem::take(&mut plain),
                    kind: Kind::Plain,
                });
            }
        };
    }
    let mut i = from;
    while i < to {
        let c = chars[i];
        match c {
            // `#2724`: a backslash before ASCII punctuation is the character, not a marker.
            '\\' if i + 1 < to && chars[i + 1].is_ascii_punctuation() => {
                plain.push(chars[i + 1]);
                i += 2;
            }
            '`' | '~' => {
                let n = chars[i..to].iter().take_while(|&&x| x == c).count();
                // `#2725`: a tilde run in prose is inline code only at three or more — `~~gone~~`
                // is strikethrough that this parse leaves as written, and a fence is decided a line
                // at a time in `Parser::line`, never here.
                let closer = match c {
                    '`' => tables.backtick_closer(i + n, n, to),
                    _ if n >= 3 => tables.tilde_closer(i + n, n, to),
                    _ => None,
                };
                match closer {
                    Some(end) => {
                        flush!();
                        let code: String = chars[i + n..end].iter().collect();
                        // CommonMark's rule, not a trim: one space comes off each end, and only
                        // when both ends have one. `trim_matches` took every space, so `` ` a ` ``
                        // was drawn as `a` and a span written to show padding lost it (#947).
                        out.push(Atom::Lit {
                            text: strip_one_space(&code).to_string(),
                            kind: Kind::Code,
                        });
                        i = end + n;
                    }
                    None => {
                        plain.push_str(&c.to_string().repeat(n));
                        i += n;
                    }
                }
            }
            '*' => {
                let len = chars[i..to].iter().take_while(|&&x| x == '*').count();
                // A `*` run opens only when what follows can begin text, and closes only when what
                // precedes it is text: `2 * 3` and `a * b` stay literal.
                let open_next = (i + len < to && !escaped[i + len]).then(|| chars[i + len]);
                let prev = (i > from && !escaped[i - 1]).then(|| chars[i - 1]);
                flush!();
                out.push(Atom::Star(Star {
                    len,
                    can_open: open_next.is_some_and(|x| !x.is_whitespace()),
                    can_close: prev.is_some_and(|x| !x.is_whitespace()),
                    opens: Vec::new(),
                    closes: Vec::new(),
                }));
                i += len;
            }
            '[' | '!' => {
                let is_image = c == '!';
                let open = if is_image { i + 1 } else { i };
                let link = (chars.get(open) == Some(&'['))
                    .then(|| parse_link(chars, open, &tables.brackets, &tables.parens, to))
                    .flatten();
                match link {
                    Some((text, url, next)) => {
                        flush!();
                        if is_image {
                            out.push(Atom::Lit {
                                text: "[image: ".to_string(),
                                kind: Kind::Image,
                            });
                            out.push(Atom::Label {
                                spans: inline(&text),
                                kind: Kind::Image,
                                url: None,
                            });
                            out.push(Atom::Lit {
                                text: "]".to_string(),
                                kind: Kind::Image,
                            });
                        } else {
                            out.push(Atom::Label {
                                spans: inline(&text),
                                kind: Kind::Link,
                                url: Some(url.clone()),
                            });
                        }
                        out.push(Atom::Tail(format!(" ({url})")));
                        i = next;
                    }
                    None => {
                        plain.push(c);
                        i += 1;
                    }
                }
            }
            _ => {
                plain.push(c);
                i += 1;
            }
        }
    }
    flush!();
    out
}

/// Pair the line's `*` runs up — CommonMark's emphasis, on a flat list of runs (`#2723`).
///
/// Each closer takes the nearest opener it may match, one `*` or two at a time, which is what makes
/// `**bold *and italic***` come out as bold and italic rather than as stray asterisks. The rule of
/// three (a `***` run may not close a `***` run when both could do the other job) is what keeps
/// `**a*b**` from eating its own middle.
fn pair_emphasis(atoms: &mut [Atom]) {
    let index: Vec<usize> = atoms
        .iter()
        .enumerate()
        .filter_map(|(i, a)| matches!(a, Atom::Star(_)).then_some(i))
        .collect();
    let mut stars: Vec<Star> = index
        .iter()
        .map(|&i| match &atoms[i] {
            Atom::Star(s) => s.clone(),
            _ => Star::default(),
        })
        .collect();
    // Where a search for an opener stops, by the class of closer asking. Without it a line of
    // closers with nothing to close rescans the same empty range once per closer (`#1057`).
    let mut bottom = [0usize; 6];
    for ci in 0..stars.len() {
        if !stars[ci].can_close {
            continue;
        }
        loop {
            let bucket = usize::from(stars[ci].can_open) * 3 + stars[ci].len % 3;
            let mut found: Option<usize> = None;
            for oi in (bottom[bucket]..ci).rev() {
                if stars[oi].left() == 0 || !stars[oi].can_open {
                    continue;
                }
                // A run that could itself open may not close with a run that could itself close
                // when the two lengths add up to a multiple of three — the rule of three.
                if (stars[oi].can_close || stars[ci].can_open)
                    && (stars[oi].len + stars[ci].len) % 3 == 0
                    && !(stars[oi].len % 3 == 0 && stars[ci].len % 3 == 0)
                {
                    continue;
                }
                found = Some(oi);
                break;
            }
            let Some(oi) = found else {
                bottom[bucket] = ci;
                break;
            };
            let take: u8 = if stars[oi].left() >= 2 && stars[ci].left() >= 2 {
                2
            } else {
                1
            };
            stars[oi].opens.push(take);
            stars[ci].closes.push(take);
            if stars[ci].left() == 0 {
                break;
            }
        }
    }
    for (k, &i) in index.iter().enumerate() {
        if let Atom::Star(s) = &mut atoms[i] {
            *s = stars[k].clone();
        }
    }
}

/// Flatten the atoms into spans, applying the emphasis each `*` run opened and closed.
fn emit(atoms: &[Atom], out: &mut Vec<Span>) {
    let mut strong = 0usize;
    let mut em = 0usize;
    for atom in atoms {
        let style = Style {
            strong: strong > 0,
            em: em > 0,
        };
        match atom {
            Atom::Lit { text, kind } => {
                if !text.is_empty() {
                    out.push(Span {
                        text: text.clone(),
                        kind: *kind,
                        style,
                        url: None,
                    });
                }
            }
            Atom::Label { spans, kind, url } => {
                for span in spans {
                    out.push(Span {
                        text: span.text.clone(),
                        // A label's own decoration wins; plain words inside it are the link or
                        // the picture they belong to (`#2719`).
                        kind: if span.kind == Kind::Plain {
                            *kind
                        } else {
                            span.kind
                        },
                        style: Style {
                            strong: style.strong || span.style.strong,
                            em: style.em || span.style.em,
                        },
                        // `#2891`: the whole label points where the link points, emphasis and
                        // inline code inside it included — a bold word in a link is still part of
                        // that link, and a surface that hung the target on only the plain runs
                        // would give a reader half a link.
                        url: url.clone(),
                    });
                }
            }
            // `#2721`: the target is not the label, and bolding the label must not bold it.
            Atom::Tail(text) => out.push(Span {
                text: text.clone(),
                kind: Kind::Url,
                style: Style::default(),
                url: None,
            }),
            Atom::Star(star) => {
                for n in &star.closes {
                    match n {
                        1 => em = em.saturating_sub(1),
                        _ => strong = strong.saturating_sub(1),
                    }
                }
                let left = star.left();
                if left > 0 {
                    out.push(Span {
                        text: "*".repeat(left),
                        kind: Kind::Plain,
                        style,
                        url: None,
                    });
                }
                for n in &star.opens {
                    match n {
                        1 => em += 1,
                        _ => strong += 1,
                    }
                }
            }
        }
    }
}

/// Join adjacent spans of the same kind and style, and drop the empty ones: a line of prose is one
/// span, not one span per character, and a surface draws a run per span.
fn merge(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.kind == span.kind && last.style == span.style => {
                last.text.push_str(&span.text)
            }
            _ => out.push(span),
        }
    }
    out
}

/// The token table for a language, or `None` when we have none.
///
/// `func_after` is the word that introduces a name (`fn`, `def`, `function`), `capitals` says an
/// identifier starting uppercase is a type, and `values` says `$name` is a value (the shell).
struct Spec {
    keywords: &'static [&'static str],
    comments: &'static [&'static str],
    quotes: &'static [char],
    func_after: &'static [&'static str],
    capitals: bool,
    values: bool,
    /// `#2981`: this is shell text, so `--flag` / `-x` is a flag and `|`, `&&`, `>` are
    /// operators. Both draw with the kinds the palette already has — no token invented for them.
    shell: bool,
}

const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "box", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true",
    "type", "unsafe", "use", "where", "while", "yield",
];

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

const BASH_KEYWORDS: &[&str] = &[
    "case", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if", "in", "local",
    "read", "return", "then", "until", "while", "export", "declare", "exit", "cd", "set", "echo",
    "printf", "test", "source", "sudo", "then",
];

const JSON_KEYWORDS: &[&str] = &["true", "false", "null"];

const TOML_KEYWORDS: &[&str] = &["true", "false"];

const JS_KEYWORDS: &[&str] = &[
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "let",
    "new",
    "null",
    "of",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "yield",
];

fn spec(lang: Lang) -> Option<Spec> {
    let s = match lang {
        Lang::Rust => Spec {
            keywords: RUST_KEYWORDS,
            comments: &["//"],
            quotes: &['"'],
            func_after: &["fn"],
            capitals: true,
            values: false,
            shell: false,
        },
        Lang::Python => Spec {
            keywords: PYTHON_KEYWORDS,
            comments: &["#"],
            quotes: &['"', '\''],
            func_after: &["def", "class"],
            capitals: true,
            values: false,
            shell: false,
        },
        Lang::Bash => Spec {
            keywords: BASH_KEYWORDS,
            comments: &["#"],
            quotes: &['"', '\''],
            func_after: &["function"],
            capitals: false,
            values: true,
            shell: true,
        },
        Lang::Json => Spec {
            keywords: JSON_KEYWORDS,
            comments: &[],
            quotes: &['"'],
            func_after: &[],
            capitals: false,
            values: false,
            shell: false,
        },
        Lang::Toml => Spec {
            keywords: TOML_KEYWORDS,
            comments: &["#"],
            quotes: &['"', '\''],
            func_after: &[],
            capitals: false,
            values: false,
            shell: false,
        },
        Lang::Js => Spec {
            keywords: JS_KEYWORDS,
            comments: &["//", "/*"],
            quotes: &['"', '\'', '`'],
            func_after: &["function"],
            capitals: true,
            values: false,
            shell: false,
        },
        Lang::Other => return None,
    };
    Some(s)
}

/// Every line of a tool body, tokenized (`#2981`).
///
/// The one call the dashboard and the TUI make for a `shell` command, a `read_file` body, an
/// `execute_code` preview or a `write_file` diff: `code_spans` per line, in order, one entry per
/// line so a surface can put its own line numbers beside them. An empty body is one empty line,
/// not zero, so a caller never indexes an empty `Vec`.
pub fn highlight_lines(lang: Lang, text: &str) -> Vec<Vec<Span>> {
    let mut lines: Vec<Vec<Span>> = text
        .split('\n')
        .map(|line| {
            let spans = code_spans(lang, line);
            // `code_spans` on an empty line is an empty `Vec` — no token to draw. A line of a
            // body is still a line, so it carries one empty span rather than none: a surface
            // that indexes `line[0]` must not have to check.
            if spans.is_empty() {
                vec![Span::new("", Kind::Plain)]
            } else {
                spans
            }
        })
        .collect();
    if lines.is_empty() {
        lines.push(vec![Span::new("", Kind::Plain)]);
    }
    lines
}

/// The spans of one line inside a fence.
///
/// `#2981`: public, because a tool body that is not a fenced block — `shell`'s command,
/// `read_file`'s content, `execute_code`'s preview — has to be coloured by the same token table
/// the model's markdown is. A second highlighter on either surface is how two surfaces come to
/// disagree about what a keyword looks like.
pub fn code_spans(lang: Lang, line: &str) -> Vec<Span> {
    let Some(spec) = spec(lang) else {
        return vec![Span::new(line, Kind::Plain)];
    };
    let chars: Vec<char> = line.chars().collect();
    let mut out: Vec<Span> = Vec::new();
    let mut i = 0;
    // The last word read, so `fn name` can colour the name as a function.
    let mut after: Option<String> = None;
    let push = |text: String, kind: Kind, out: &mut Vec<Span>| {
        if text.is_empty() {
            return;
        }
        match out.last_mut() {
            Some(last) if last.kind == kind => last.text.push_str(&text),
            _ => out.push(Span::new(text, kind)),
        }
    };
    while i < chars.len() {
        let c = chars[i];
        // A comment runs to the end of the line; there is no block state to carry.
        if spec.comments.iter().any(|m| starts_with(&chars[i..], m)) {
            let rest: String = chars[i..].iter().collect();
            push(rest, Kind::Comment, &mut out);
            break;
        }
        if spec.quotes.contains(&c) {
            let mut j = i + 1;
            while j < chars.len() {
                if chars[j] == '\\' {
                    j += 2;
                    continue;
                }
                if chars[j] == c {
                    j += 1;
                    break;
                }
                j += 1;
            }
            let j = j.min(chars.len());
            let text: String = chars[i..j].iter().collect();
            push(text, Kind::Str, &mut out);
            after = None;
            i = j;
            continue;
        }
        // A shell's `$name` / `${...}` is a value, and colouring it as one is the difference
        // between reading a script and scanning it.
        if spec.values && c == '$' {
            let mut j = i + 1;
            if chars.get(j) == Some(&'{') {
                while j < chars.len() && chars[j] != '}' {
                    j += 1;
                }
                j = (j + 1).min(chars.len());
            } else {
                while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
            }
            let text: String = chars[i..j].iter().collect();
            push(text, Kind::Str, &mut out);
            after = None;
            i = j;
            continue;
        }
        // `#2981`: in shell text a `--flag` / `-x` is a flag and `|`, `&&`, `>` are operators.
        // Both use kinds the palette already has: a flag is not a number and not a word, so it
        // takes `Number` (the closest "literal parameter" kind), and an operator takes `Func`
        // (the accent-coloured kind) rather than inventing a new token for either surface.
        if spec.shell && c == '-' && {
            // `--colour` starts with two dashes: the second one is not a word, so the check has
            // to look past it or the flag is split in two.
            match chars.get(i + 1) {
                Some(d) if d.is_ascii_alphabetic() => true,
                Some('-') => matches!(chars.get(i + 2), Some(d) if d.is_ascii_alphabetic()),
                _ => false,
            }
        } {
            let mut j = i;
            while j < chars.len() && (chars[j].is_alphanumeric() || matches!(chars[j], '-' | '_')) {
                j += 1;
            }
            let text: String = chars[i..j].iter().collect();
            push(text, Kind::Number, &mut out);
            after = None;
            i = j;
            continue;
        }
        if spec.shell && matches!(c, '|' | '&' | ';' | '<' | '>') {
            let mut j = i;
            while j < chars.len() && matches!(chars[j], '|' | '&' | ';' | '<' | '>') {
                j += 1;
            }
            let text: String = chars[i..j].iter().collect();
            push(text, Kind::Func, &mut out);
            after = None;
            i = j;
            continue;
        }
        if c.is_ascii_digit() {
            let mut j = i;
            while j < chars.len()
                && (chars[j].is_alphanumeric() || chars[j] == '_' || chars[j] == '.')
            {
                j += 1;
            }
            let text: String = chars[i..j].iter().collect();
            push(text, Kind::Number, &mut out);
            after = None;
            i = j;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            let kind = if after
                .as_deref()
                .is_some_and(|w| spec.func_after.contains(&w))
            {
                Kind::Func
            } else if spec.keywords.contains(&word.as_str()) {
                Kind::Keyword
            } else if spec.capitals && word.starts_with(|c: char| c.is_uppercase()) {
                Kind::Type
            } else {
                Kind::Plain
            };
            push(word.clone(), kind, &mut out);
            after = Some(word);
            i = j;
            continue;
        }
        // Whitespace and punctuation: kept, and drawn as written.
        if c.is_whitespace() {
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            let text: String = chars[i..j].iter().collect();
            push(text, Kind::Plain, &mut out);
            i = j;
            continue;
        }
        push(c.to_string(), Kind::Plain, &mut out);
        after = None;
        i += 1;
    }
    out
}

fn starts_with(chars: &[char], mark: &str) -> bool {
    let mut i = 0;
    for m in mark.chars() {
        match chars.get(i) {
            Some(&c) if c == m => i += 1,
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.text()).collect()
    }

    fn kinds(lines: &[Line]) -> Vec<Vec<Kind>> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.kind).collect())
            .collect()
    }

    /// The one line a piece of prose parses to.
    ///
    /// A `Parser::line` answers a *vec* since `#2718` — a held table candidate that turned out to
    /// be prose comes back with the line that settled it — so a test about prose takes the single
    /// line it expected and fails loudly on any other count.
    fn one(line: &str) -> Line {
        let mut parser = Parser::default();
        let mut lines = parser.line(line);
        lines.extend(parser.flush());
        assert_eq!(lines.len(), 1, "{line:?} parsed to {} lines", lines.len());
        lines.remove(0)
    }

    #[test]
    fn a_line_of_unmatched_emphasis_markers_parses_in_linear_time() {
        // Every marker is followed by a word and preceded by a space, so none of them can close:
        // the shape that rescanned the whole tail per marker and held the renderer for 19 s at this
        // size (#1057). 20 000 markers is milliseconds here and tens of seconds if the scan comes
        // back, and the bound keeps a regression from hanging the suite.
        let line: String = "*a ".repeat(20_000);
        let started = std::time::Instant::now();
        let parsed = one(&line);
        let elapsed = started.elapsed();
        assert!(
            !parsed.spans.iter().any(|s| !s.style.is_plain()),
            "no marker had a closer, so none may become a span"
        );
        assert!(
            parsed.text().starts_with("*a *a "),
            "{:?}",
            &parsed.text()[..16]
        );
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "an unmatched-marker line took {elapsed:?}, which is not linear"
        );
    }

    #[test]
    fn headers_one_to_four_are_headers_and_five_is_prose() {
        for level in 1..=4u8 {
            let line = one(&format!("{} Title", "#".repeat(level as usize)));
            assert_eq!(line.kind, LineKind::Heading(level));
            assert_eq!(line.text(), "Title");
        }
        assert_eq!(one("##### small").kind, LineKind::Body);
        assert_eq!(one("    # indented code").kind, LineKind::Body);
    }

    #[test]
    fn inline_emphasis_and_code_become_spans() {
        let line = one("a **b** c");
        assert_eq!(line.text(), "a b c");
        assert!(line.spans.iter().any(|s| s.style.strong && s.text == "b"));

        let line = one("a *b* c");
        assert!(line
            .spans
            .iter()
            .any(|s| s.style.em && !s.style.strong && s.text == "b"));

        let line = one("a `b*c*` d");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Code && s.text == "b*c*"));
        assert_eq!(line.text(), "a b*c* d");
    }

    #[test]
    fn nested_emphasis_is_one_span_with_both_kinds_available() {
        // `**bold *both* bold**`: the inner words are emphasis, the outer ones strong. A surface
        // that draws only one of them still draws readable text, which is why the kinds are on
        // the spans and not on a wrapper.
        let line = one("**bold *both* bold**");
        assert_eq!(line.text(), "bold both bold");
        assert!(line
            .spans
            .iter()
            .any(|s| s.style.strong && !s.style.em && s.text.contains("bold")));
        assert!(line
            .spans
            .iter()
            .any(|s| s.style.strong && s.style.em && s.text == "both"));
    }

    #[test]
    fn unbalanced_or_spaced_markers_stay_literal() {
        for s in [
            "2 * 3 * 4",
            "**not closed",
            "a * b",
            "snake_case_name",
            "`open",
        ] {
            assert_eq!(one(s).text(), s, "{s}");
        }
    }

    #[test]
    fn lists_get_a_bullet_span_and_keep_their_indent() {
        for marker in ["-", "*", "+"] {
            let line = one(&format!("  {marker} item **x**"));
            assert_eq!(line.text(), "  • item x");
            assert_eq!(line.spans[0].text, "  ");
            assert_eq!(line.spans[1].kind, Kind::Bullet);
        }
        assert_eq!(one("-notalist").text(), "-notalist");
    }

    #[test]
    fn blockquotes_get_a_bar_span_per_level() {
        let line = one(">> deep");
        assert_eq!(line.text(), "│ │ deep");
        assert_eq!(line.spans[0].kind, Kind::Bar);
    }

    #[test]
    fn links_and_pictures_keep_their_url_and_say_what_they_are() {
        let line = one("see [the docs](https://example.com/a_b) now");
        assert_eq!(line.text(), "see the docs (https://example.com/a_b) now");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Link && s.text == "the docs"));

        let line = one("![logo](http://x/y.png)");
        assert_eq!(line.text(), "[image: logo] (http://x/y.png)");
        assert!(line.spans.iter().any(|s| s.kind == Kind::Image));

        assert_eq!(one("[no url]").text(), "[no url]");
        assert_eq!(one("[a](b c)").text(), "[a](b c)");
    }

    /// `#1997`: CommonMark's target may carry a quoted title, and refusing every target with
    /// whitespace in it drew those links as their own source. The URL is what a renderer is
    /// given, so the title goes and the link stays a link.
    #[test]
    fn a_link_with_a_title_renders_as_a_link() {
        let line = one("see [the docs](https://example.com/a \"Docs\") now");
        assert_eq!(line.text(), "see the docs (https://example.com/a) now");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Link && s.text == "the docs"));

        let line = one("![logo](http://x/y.png 'Logo')");
        assert_eq!(line.text(), "[image: logo] (http://x/y.png)");
        assert!(line.spans.iter().any(|s| s.kind == Kind::Image));

        // A second word that is not quoted is not a title, so the target still has whitespace in
        // it and there is no link to draw.
        assert_eq!(one("[a](b c)").text(), "[a](b c)");
    }

    /// `#1997`: nested spans share the line's closer tables. Each recursion used to rebuild both
    /// tables over its own substring, so a line of alternating `*`/`**` nesting rebuilt a table per
    /// level and was quadratic on the UI thread of both front-ends. The markers mirror the way the
    /// issue builds it — `*a **b … a** a*` — and the bound keeps a regression from hanging the
    /// suite instead of failing it.
    #[test]
    fn a_deeply_nested_emphasis_line_builds_its_tables_once() {
        const DEPTH: usize = 1_000;
        let mut line = String::new();
        for level in 0..DEPTH {
            line.push_str(if level % 2 == 0 { "*a " } else { "**b " });
        }
        for level in (0..DEPTH).rev() {
            line.push_str(if level % 2 == 0 { " a*" } else { " b**" });
        }
        let started = std::time::Instant::now();
        let parsed = one(&line);
        let elapsed = started.elapsed();
        assert!(
            parsed.spans.iter().any(|s| !s.style.is_plain()),
            "the alternating markers still form spans"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "a {DEPTH}-level nesting took {elapsed:?}, which is not linear"
        );
    }

    /// `#1403`: a line of unmatched brackets is linear. `parse_link` scanned to the end of the line
    /// for every unmatched `[` — and again for every unmatched `(` — so a reply holding a few
    /// thousand of them was quadratic on the UI thread of both front-ends, the same shape `#1057`
    /// fixed for `*`. The bound keeps a regression from hanging the suite instead of failing it.
    #[test]
    fn a_line_of_unmatched_brackets_parses_in_linear_time() {
        let line = "[".repeat(40_000);
        let started = std::time::Instant::now();
        let parsed = one(&line);
        let elapsed = started.elapsed();
        assert_eq!(parsed.text(), line);
        assert!(!parsed.spans.iter().any(|s| s.kind == Kind::Link));
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "20 000 unmatched `[` took {elapsed:?}, which is not linear"
        );

        // The paren scan was the same bug: every `[a](` whose `(` never closes rescanned the tail.
        let line = "[a](".repeat(20_000);
        let started = std::time::Instant::now();
        let parsed = one(&line);
        let elapsed = started.elapsed();
        assert_eq!(parsed.text(), line);
        assert!(!parsed.spans.iter().any(|s| s.kind == Kind::Link));
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "20 000 unmatched `(` took {elapsed:?}, which is not linear"
        );
    }

    /// `#2100`: every unmatched backtick run rescanned to the end of the line for a run of its own
    /// length, so a line of runs of distinct lengths cost `O(N·√N)` while `*` and `[` were indexed
    /// (`#1057`, `#1403`). Each length appears exactly once here, so no run can close, and the
    /// scan must not walk the tail again for each of them.
    #[test]
    fn a_line_of_unmatched_backtick_runs_parses_in_linear_time() {
        let line: String = (1..=2000)
            .map(|n| "`".repeat(n))
            .collect::<Vec<_>>()
            .join("a");
        let started = std::time::Instant::now();
        let parsed = one(&line);
        let elapsed = started.elapsed();
        assert_eq!(parsed.text(), line, "every run stays literal text");
        assert!(
            !parsed.spans.iter().any(|span| span.kind == Kind::Code),
            "no length appears twice, so no run may close"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "an unmatched-backtick line took {elapsed:?}, which is not linear"
        );
    }

    /// `#1404`: a target whose scheme no renderer may draw is not a link. `md` hands a surface a
    /// span, never markup — so the URL goes out as text — and a `javascript:` or `data:` target is
    /// exactly the kind a consumer would turn into something that runs. The whole link stays as
    /// written instead, which changes nothing for a target a reply legitimately carries.
    #[test]
    fn a_link_target_outside_the_web_schemes_stays_literal_text() {
        for line in [
            "[x](javascript:alert(1))",
            "[x](JaVaScRiPt:alert(1))",
            "[x](data:text/html;base64,PHNjcmlwdD4=)",
            "[x](vbscript:msgbox(1))",
            "[x](file:///etc/passwd)",
            "[x](java\u{1}script:alert(1))",
            "![x](javascript:alert(1))",
        ] {
            let parsed = one(line);
            assert_eq!(parsed.text(), line, "a refused target stays as written");
            assert!(
                !parsed
                    .spans
                    .iter()
                    .any(|s| matches!(s.kind, Kind::Link | Kind::Image)),
                "{line} still produced a link span"
            );
        }

        // What a reply does carry still links, and a scheme is compared in any case.
        for (line, text) in [
            (
                "[docs](https://example.com/a)",
                "docs (https://example.com/a)",
            ),
            ("[docs](HTTP://example.com)", "docs (HTTP://example.com)"),
            ("[mail](mailto:a@b.example)", "mail (mailto:a@b.example)"),
            ("[rel](/a/b?c=d)", "rel (/a/b?c=d)"),
            ("[top](#section)", "top (#section)"),
            ("[proto](//example.com/x)", "proto (//example.com/x)"),
        ] {
            let parsed = one(line);
            assert_eq!(parsed.text(), text);
            assert!(
                parsed.spans.iter().any(|s| s.kind == Kind::Link),
                "{line} lost its link"
            );
        }
    }

    /// `#1549`: a colon inside a relative target is not a scheme. Everything before the first `:`
    /// was taken as one, so a same-document anchor carrying a colon (`#section:1`) and a query
    /// (`?q=a:b`) were read as schemes, refused, and the whole link went out as literal text. A
    /// scheme is `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` (RFC 3986 §3.1), and `#` and `?`
    /// cannot begin one.
    #[test]
    fn a_colon_inside_a_relative_target_is_not_a_scheme() {
        for line in [
            "[one](#section:1)",
            "[two](?q=a:b)",
            "[three](./notes?a=1:2#x)",
        ] {
            let parsed = one(line);
            assert!(
                parsed.spans.iter().any(|s| s.kind == Kind::Link),
                "{line} lost its link to a colon that is not a scheme"
            );
        }
        // A real scheme is still a scheme, so the allow-list did not widen into "anything".
        let parsed = one("[x](javascript:alert(1))");
        assert!(
            !parsed.spans.iter().any(|s| s.kind == Kind::Link),
            "a refused scheme became a link"
        );
    }

    /// The one line `p.line(...)` answered, for a line the parser settles in one go.
    fn next(p: &mut Parser, line: &str) -> Line {
        let lines = p.line(line);
        assert_eq!(lines.len(), 1, "{line:?} settled {} lines", lines.len());
        lines.into_iter().next().unwrap()
    }

    #[test]
    fn a_fence_carries_its_language_and_closes_on_its_own_run() {
        let mut p = Parser::default();
        let open = next(&mut p, "```rust");
        assert_eq!(
            open.kind,
            LineKind::Fence {
                lang: Lang::Rust,
                info: "rust".into()
            }
        );
        assert!(p.in_fence());
        assert_eq!(next(&mut p, "let x = 1;").kind, LineKind::Code);
        assert_eq!(next(&mut p, "```").kind, LineKind::FenceEnd);
        assert!(!p.in_fence());

        // A shorter run does not close a longer fence; four backticks close four.
        let mut p = Parser::default();
        p.line("````");
        assert_eq!(next(&mut p, "```").kind, LineKind::Code);
        assert_eq!(next(&mut p, "````").kind, LineKind::FenceEnd);
    }

    #[test]
    fn code_inside_a_fence_is_literal_text() {
        let lines = parse("```rust\nlet x = **1**;\n\n# not a header\n```\n**after**");
        assert_eq!(
            lines[0].kind,
            LineKind::Fence {
                lang: Lang::Rust,
                info: "rust".into()
            }
        );
        assert_eq!(lines[1].text(), "let x = **1**;");
        assert_eq!(lines[2].text(), "");
        assert_eq!(lines[3].text(), "# not a header");
        assert_eq!(lines[4].kind, LineKind::FenceEnd);
        assert!(lines[5].spans.iter().any(|s| s.style.strong));
    }

    /// `#2981`: the three helpers a tool body needs — a path names a language, a whole body is
    /// tokenized line by line, and one line is tokenized on its own.
    #[test]
    fn a_path_names_a_language_and_a_body_is_tokenized_line_by_line() {
        assert_eq!(Lang::from_path("src/main.rs"), Lang::Rust);
        assert_eq!(Lang::from_path("/tmp/memo.PY"), Lang::Python);
        assert_eq!(Lang::from_path("deploy.sh"), Lang::Bash);
        assert_eq!(Lang::from_path("Cargo.toml"), Lang::Toml);
        assert_eq!(Lang::from_path("index.html"), Lang::Other);
        assert_eq!(Lang::from_path("no_extension"), Lang::Other);

        let lines = highlight_lines(Lang::Rust, "fn a() {\n}\n");
        assert_eq!(
            lines.len(),
            3,
            "one entry per line, the trailing one included"
        );
        assert!(lines[0]
            .iter()
            .any(|s| s.kind == Kind::Keyword && s.text == "fn"));
        // An empty body is one empty line, never zero, so a caller may index it.
        let empty = highlight_lines(Lang::Rust, "");
        assert_eq!(empty.len(), 1);
        assert_eq!(
            empty[0].iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![Kind::Plain]
        );

        // `code_spans` is the per-line call, and an unknown language draws plain rather than
        // guessing.
        let plain = code_spans(Lang::Other, "fn not_coloured() {}");
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].kind, Kind::Plain);
    }

    /// `#2981`: a shell line's flags and operators are tokens of their own, so a command block
    /// reads as a command instead of a run of flat words.
    #[test]
    fn a_shell_line_colours_flags_and_operators() {
        let spans = code_spans(Lang::Bash, "ls -la | grep --colour x && echo done");
        assert!(
            spans
                .iter()
                .any(|s| s.kind == Kind::Number && s.text == "-la"),
            "{spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.kind == Kind::Number && s.text == "--colour"),
            "{spans:?}"
        );
        assert!(
            spans.iter().any(|s| s.kind == Kind::Func && s.text == "|"),
            "{spans:?}"
        );
        assert!(
            spans.iter().any(|s| s.kind == Kind::Func && s.text == "&&"),
            "{spans:?}"
        );
        // The text is never lost or reordered by tokenizing it.
        let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "ls -la | grep --colour x && echo done");
    }

    /// `#2981`: the flag/operator tokens are shell-only — a Rust `-` and `|` must not become
    /// them.
    #[test]
    fn a_flag_is_only_a_flag_in_shell_text() {
        let rust = code_spans(Lang::Rust, "let x = a - b;");
        assert!(
            !rust
                .iter()
                .any(|s| s.kind == Kind::Number && s.text.starts_with('-')),
            "{rust:?}"
        );
    }

    /// The existing token test, unchanged.
    #[test]
    fn tokens_are_classified_in_a_known_language() {
        let lines = parse("```rust\nfn main() {\n    let name = \"x\"; // say hi\n}\n```");
        let code = &lines[1];
        assert_eq!(code.kind, LineKind::Code);
        assert!(code
            .spans
            .iter()
            .any(|s| s.kind == Kind::Keyword && s.text == "fn"));
        assert!(code
            .spans
            .iter()
            .any(|s| s.kind == Kind::Func && s.text == "main"));

        let line = &lines[2];
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Keyword && s.text == "let"));
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Str && s.text == "\"x\""));
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Comment && s.text == "// say hi"));
        // What is drawn is what the model wrote: the token split changes colour, never text.
        assert_eq!(line.text(), "    let name = \"x\"; // say hi");
    }

    #[test]
    fn python_bash_json_and_toml_are_coloured_and_an_unknown_language_is_not() {
        let py = parse("```python\ndef go(n):\n    return n + 1  # note\n```");
        assert!(py[1]
            .spans
            .iter()
            .any(|s| s.kind == Kind::Func && s.text == "go"));
        assert!(py[2]
            .spans
            .iter()
            .any(|s| s.kind == Kind::Comment && s.text == "# note"));

        let sh = parse("```bash\nif [ -f \"$HOME/x\" ]; then echo 1; fi\n```");
        assert!(sh[1]
            .spans
            .iter()
            .any(|s| s.kind == Kind::Keyword && s.text == "if"));
        assert!(sh[1]
            .spans
            .iter()
            .any(|s| s.kind == Kind::Str && s.text == "\"$HOME/x\""));

        let js = parse("```json\n{\"a\": 2, \"b\": null}\n```");
        assert!(js[1].spans.iter().any(|s| s.kind == Kind::Str));
        assert!(js[1]
            .spans
            .iter()
            .any(|s| s.kind == Kind::Number && s.text == "2"));
        assert!(js[1]
            .spans
            .iter()
            .any(|s| s.kind == Kind::Keyword && s.text == "null"));

        let toml = parse("```toml\n[a]\nk = 1 # why\n```");
        assert!(toml[2]
            .spans
            .iter()
            .any(|s| s.kind == Kind::Number && s.text == "1"));
        assert!(toml[2].spans.iter().any(|s| s.kind == Kind::Comment));

        let other = parse("```haskell\nmain = putStrLn \"x\"\n```");
        assert_eq!(
            other[0].kind,
            LineKind::Fence {
                lang: Lang::Other,
                info: "haskell".into()
            }
        );
        assert_eq!(other[1].spans.len(), 1, "one colour, no guesses");
        assert_eq!(other[1].spans[0].kind, Kind::Plain);
    }

    #[test]
    fn a_range_still_knows_it_is_inside_a_fence() {
        // The interface hands a growing answer over in chunks; a chunk that begins mid-fence must
        // still be drawn as code, so the parse starts at the top of the reply.
        let text = "before\n```rust\nlet a = 1;\nlet b = 2;\n```\nafter";
        let from = "before\n```rust\n".len();
        let lines = parse_range(text, from, text.len());
        assert_eq!(lines[0].text(), "let a = 1;");
        assert_eq!(lines[0].kind, LineKind::Code);
        assert!(lines[0].spans.iter().any(|s| s.kind == Kind::Number));
        assert_eq!(lines[2].kind, LineKind::FenceEnd);
    }

    #[test]
    fn strikethrough_passes_through_untouched() {
        let lines = parse("~~gone~~");
        assert_eq!(text_of(&lines), vec!["~~gone~~"]);
        assert!(lines[0].spans.iter().all(|s| s.style.is_plain()));
    }

    /// `#2718`: a GFM pipe table was raw text on every surface. The head row is held one line
    /// until the delimiter under it says it is a table at all, and the rows are rows with a
    /// ` │ ` between their cells.
    #[test]
    fn a_pipe_table_is_a_table_and_not_raw_pipes() {
        let lines = parse(
            "| | delegate | flares |\n|---|---|---|\n| **How many** | 1 child | N siblings |",
        );
        assert_eq!(
            lines.len(),
            2,
            "the head and one body row: the delimiter is spent on the head"
        );
        assert_eq!(
            lines[0].kind,
            LineKind::Table {
                align: vec![Align::Left, Align::Left, Align::Left],
                head: true
            }
        );
        assert_eq!(lines[0].text(), " │ delegate │ flares");
        assert_eq!(
            lines[1].kind,
            LineKind::Table {
                align: vec![Align::Left, Align::Left, Align::Left],
                head: false
            }
        );
        assert_eq!(lines[1].text(), "How many │ 1 child │ N siblings");
        // The cell's own markdown still parses inside the cell.
        assert!(lines[1]
            .spans
            .iter()
            .any(|s| s.style.strong && s.text == "How many"));
        assert!(lines.iter().all(|l| !l.text().contains("|---")));
    }

    /// `#2718`: the alignments are the delimiter row's, one per column.
    #[test]
    fn a_table_keeps_the_alignment_its_delimiter_row_asked_for() {
        let lines = parse("| a | b | c |\n|:--|:-:|--:|\n| 1 | 2 | 3 |");
        assert_eq!(
            lines[0].kind,
            LineKind::Table {
                align: vec![Align::Left, Align::Center, Align::Right],
                head: true
            }
        );
    }

    /// `#2746`: a row splits back into its cells on the span kind, never on the glyph — so a cell
    /// that contains a `│` of its own is still one cell, and a surface can draw columns.
    #[test]
    fn a_table_row_splits_back_into_its_cells() {
        let lines = parse("| a | b |\n|---|---|\n| 2 | 3 |\n| 日本 | 5 |");
        let head = table_cells_of(&lines[0]);
        assert_eq!(head.len(), 2);
        assert_eq!(
            head[0].iter().map(|s| s.text.as_str()).collect::<String>(),
            "a"
        );
        assert_eq!(
            head[1].iter().map(|s| s.text.as_str()).collect::<String>(),
            "b"
        );
        // A cell's own markdown is still in the cell as spans, not flattened to text.
        let lines = parse("| **bold** and `code` | x |\n|---|---|");
        let cells = table_cells_of(&lines[0]);
        assert!(cells[0].iter().any(|s| s.style.strong && s.text == "bold"));
        assert!(cells[0]
            .iter()
            .any(|s| s.kind == Kind::Code && s.text == "code"));
        // The ` │ ` separator is a `Bar` span and nothing else is: inline never produces one, which
        // is what makes the split exact rather than a guess about the character.
        for line in parse("a │ b\n\n| a │ b |\n\n```\nx │ y\n```") {
            if !matches!(line.kind, LineKind::Table { .. }) {
                assert!(
                    line.spans.iter().all(|s| s.kind != Kind::Bar),
                    "an inline bar outside a table row: {:?}",
                    line.spans
                );
            }
        }
        // A one-column table is one cell, not zero and not two.
        let lines = parse("| only |\n|---|\n| one |");
        assert_eq!(table_cells_of(&lines[0]).len(), 1);
        assert_eq!(table_cells_of(&lines[1]).len(), 1);
        // Every cell of every row: the width a column is padded to comes from these.
        let lines = parse("| a | b |\n|---|---|\n| 日本 | 5 |");
        let second: String = table_cells_of(&lines[1])[0]
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(second, "日本");
    }

    /// `#2718`: a pipe row with no delimiter row under it is prose, as it was before — a reply
    /// with one stray `|` in it must not lose or reshape the line.
    #[test]
    fn a_pipe_row_with_no_delimiter_under_it_stays_prose() {
        let lines = parse("| not a table |\nnor | this");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].kind, LineKind::Body);
        assert_eq!(lines[0].text(), "| not a table |");
        assert_eq!(lines[1].kind, LineKind::Body);
        assert_eq!(text_of(&lines), vec!["| not a table |", "nor | this"]);

        // A delimiter with the wrong number of columns settles nothing either.
        let lines = parse("| a | b |\n|---|\n| 1 | 2 |");
        assert!(lines
            .iter()
            .all(|l| !matches!(l.kind, LineKind::Table { .. })));
        assert_eq!(text_of(&lines)[0], "| a | b |");

        // A held row at the end of a reply is still printed.
        let lines = parse("prose\n| last |");
        assert_eq!(text_of(&lines), vec!["prose", "| last |"]);
    }

    /// `#2888`: a pipe inside an inline code span is cell text, not a column edge — the backticks
    /// stay in the cell so `inline` can still make a code span of it.
    ///
    /// The row is written over a two-column delimiter on purpose: counting `` `x | y` `` as two
    /// cells makes the row three columns wide, which the delimiter refuses, so the whole pair came
    /// out as raw prose — the dashboard, which counts its own, drew a 3-column table with the two
    /// halves of one code span as separate cells.
    #[test]
    fn a_pipe_inside_inline_code_does_not_split_a_table_cell() {
        let lines = parse("| `x | y` | pipe inside inline code |\n|---|---|");
        assert!(
            matches!(lines[0].kind, LineKind::Table { head: true, .. }),
            "a pipe in a code span stopped the table forming: {:?}",
            text_of(&lines)
        );
        let head = table_cells_of(&lines[0]);
        assert_eq!(head.len(), 2, "{head:?}");
        let first: String = head[0].iter().map(|s| s.text.as_str()).collect();
        assert_eq!(first, "x | y");
        assert!(
            head[0]
                .iter()
                .any(|s| s.kind == Kind::Code && s.text == "x | y"),
            "the span is the code span, not two halves: {:?}",
            head[0]
        );
        // A backtick that never closes is not a code span: the pipe in it is still an edge, so one
        // stray backtick cannot swallow the rest of the row.
        let lines = parse("| a ` b | c |\n|---|---|");
        assert_eq!(table_cells_of(&lines[0]).len(), 2);
        // Two code spans in one cell: both pipes are text, and the plain pipe between them is not.
        let lines = parse("| `x | y` and `p | q` | second |\n|---|---|");
        assert_eq!(table_cells_of(&lines[0]).len(), 2);
        // The delimiter row's own cells are counted the same way, so its alignment still lands.
        let lines = parse("| `a | b` | c |\n|:--|--:|");
        assert!(
            matches!(
                lines[0].kind,
                LineKind::Table {
                    align: ref a,
                    head: true
                } if *a == vec![Align::Left, Align::Right]
            ),
            "{:?}",
            lines[0].kind
        );
    }

    /// `#2890`: a second table written directly under the first is its own table — a delimiter row
    /// under a pipe row ends the table above it, rather than being drawn as `---` data cells.
    #[test]
    fn two_adjacent_tables_are_two_tables() {
        let lines = parse(
            "| T1A | T1B |\n|---|---|\n| 1 | 2 |\n| T2A | T2B | T2C |\n|---|---|---|\n| 3 | 4 | 5 |",
        );
        assert_eq!(
            text_of(&lines),
            vec!["T1A │ T1B", "1 │ 2", "T2A │ T2B │ T2C", "3 │ 4 │ 5"]
        );
        assert!(
            lines.iter().all(|l| !l.text().contains("---")),
            "a delimiter row was drawn as data: {:?}",
            text_of(&lines)
        );
        let shape: Vec<(usize, bool)> = lines
            .iter()
            .map(|l| match &l.kind {
                LineKind::Table { align, head } => (align.len(), *head),
                _ => (0, false),
            })
            .collect();
        assert_eq!(shape, vec![(2, true), (2, false), (3, true), (3, false)]);

        // A mixed row — one dash cell beside real ones — is data, not a delimiter.
        let lines = parse("| a | b |\n|---|---|\n| - | 1 |");
        let shape: Vec<(usize, bool)> = lines
            .iter()
            .map(|l| match &l.kind {
                LineKind::Table { align, head } => (align.len(), *head),
                _ => (0, false),
            })
            .collect();
        assert_eq!(shape, vec![(2, true), (2, false)]);

        // A row of the table's own width stays a row even when it is all dashes: the rule is the
        // column count, not the text, so no dash-filling data row can end a table by accident.
        let lines = parse("| a |\n|---|\n| - |");
        let shape: Vec<(usize, bool)> = lines
            .iter()
            .map(|l| match &l.kind {
                LineKind::Table { align, head } => (align.len(), *head),
                _ => (0, false),
            })
            .collect();
        assert_eq!(shape, vec![(1, true), (1, false)], "{:?}", text_of(&lines));

        // The trade this rule makes, pinned so it is a decision and not a surprise: a *ragged* row
        // — fewer cells than the table has columns — is not a row of the table either. GFM pads a
        // short row out; here the table ends at it, and the rows after it are prose because no
        // delimiter row follows to make them a table. Two tables written flush against each other
        // are the case worth that, and a short row inside a well-formed table is a broken table
        // either way.
        let lines = parse("| a | b | c |\n|---|---|---|\n| 1 | 2 |\n| 3 | 4 | 5 |");
        assert_eq!(
            text_of(&lines),
            vec!["a │ b │ c", "| 1 | 2 |", "| 3 | 4 | 5 |"],
            "expected the short row to end the table: {:?}",
            text_of(&lines)
        );
    }

    /// `#2720`: a nested list item is a depth, not four spaces of plain text.
    #[test]
    fn a_nested_list_item_carries_its_depth() {
        let lines = parse("- one\n  - two\n    - three\n- back");
        let depths: Vec<u8> = lines
            .iter()
            .map(|l| match l.kind {
                LineKind::ListItem { depth } => depth,
                ref other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(depths, vec![0, 1, 2, 0]);
        assert_eq!(lines[1].text(), "  • two");
        assert_eq!(lines[2].text(), "    • three");
        // The indent is a Bar, the way a blockquote's is: no surface draws it as plain spaces.
        assert_eq!(lines[1].spans[0].kind, Kind::Bar);
        assert_eq!(lines[1].spans[0].text, "  ");
    }

    /// `#2719`: emphasis *inside* a link's label is the label's, not two literal asterisks.
    #[test]
    fn emphasis_inside_a_link_label_is_the_label() {
        let line = one("[**bold**](https://example.com)");
        assert_eq!(line.text(), "bold (https://example.com)");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Link && s.style.strong && s.text == "bold"));
        let url = line
            .spans
            .iter()
            .find(|s| s.kind == Kind::Url)
            .expect("the target");
        assert_eq!(url.text, " (https://example.com)");
        assert!(url.style.is_plain(), "the target is never emphasised");

        // Italic in a label too, and a picture's alt text is drawn as it was.
        let line = one("[*it*](https://example.com)");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Link && s.style.em));
        let line = one("![**logo**](http://x/y.png)");
        assert_eq!(line.text(), "[image: logo] (http://x/y.png)");
    }

    /// `#2721`: bolding a link makes the label bold, never the URL beside it.
    #[test]
    fn a_link_wrapped_in_emphasis_emphasises_the_label_and_not_the_target() {
        let line = one("**[click here](https://example.com)**");
        assert_eq!(line.text(), "click here (https://example.com)");
        let link = line
            .spans
            .iter()
            .find(|s| s.kind == Kind::Link)
            .expect("a link");
        assert_eq!(link.text, "click here");
        assert!(link.style.strong, "the label is bold");
        let url = line
            .spans
            .iter()
            .find(|s| s.text.contains("https://example.com"))
            .expect("the target");
        assert!(!url.style.strong, "the target is not bold: {url:?}");
        assert!(!url.style.em);

        let line = one("*[click here](https://example.com)*");
        let link = line.spans.iter().find(|s| s.kind == Kind::Link).unwrap();
        assert!(link.style.em && !link.style.strong);
    }

    /// `#2891`: a link span carries the target the parse validated, so a surface that can draw a
    /// link as a link has the URL without reading it back out of the ` (target)` tail.
    ///
    /// The tail is still there and still not the carrier: it is what a terminal and a pipe print,
    /// and it is why a page that draws no anchor is only ugly, not wrong. What changed is that the
    /// *label* also knows where it points.
    #[test]
    fn a_link_span_carries_its_target_and_nothing_else_does() {
        let line = one("see [the docs](https://example.com/guide) now");
        let link = line
            .spans
            .iter()
            .find(|s| s.kind == Kind::Link)
            .expect("a link");
        assert_eq!(link.text, "the docs");
        assert_eq!(
            link.url.as_deref(),
            Some("https://example.com/guide"),
            "the label does not know where it points"
        );
        // Every span of a label points where the label points, emphasis inside it included: a
        // page that hung the target on the plain runs only would give half a link.
        let line = one("[**bold** and *it*](https://example.com/x)");
        let labelled: Vec<&Span> = line.spans.iter().filter(|s| s.url.is_some()).collect();
        assert_eq!(labelled.len(), 3, "one label, three runs: {labelled:?}");
        assert!(labelled
            .iter()
            .all(|s| s.url.as_deref() == Some("https://example.com/x")));
        assert!(labelled.iter().any(|s| s.style.strong));
        assert!(labelled.iter().any(|s| s.style.em));
        // The target in words is not a link itself, and nothing that is not a link carries a URL.
        let tail = line
            .spans
            .iter()
            .find(|s| s.kind == Kind::Url)
            .expect("the target in words");
        assert_eq!(tail.url, None, "the tail points at itself");
        for span in &line.spans {
            if span.url.is_some() {
                assert_eq!(span.kind, Kind::Link, "{span:?} is not a link");
            }
        }
        // A picture's alt text is not a link either.
        let line = one("![logo](http://x/y.png)");
        assert!(
            line.spans.iter().all(|s| s.url.is_none()),
            "an image's alt text carries a target: {:?}",
            line.spans
        );
        // And a target the parse refused carries nothing: the link is literal text, so there is
        // no `href` anywhere for a page to trust.
        let line = one("[evil](javascript:alert(1))");
        assert!(
            line.spans.iter().all(|s| s.url.is_none()),
            "a refused scheme still handed the page a target: {:?}",
            line.spans
        );
    }

    /// `#2722`: a `*` inside an inline code span is code, not an emphasis closer.
    #[test]
    fn an_asterisk_inside_a_code_span_does_not_close_emphasis() {
        let line = one("*see `foo*bar` here*");
        assert_eq!(line.text(), "see foo*bar here");
        let code = line
            .spans
            .iter()
            .find(|s| s.kind == Kind::Code)
            .unwrap_or_else(|| panic!("no code span in {:?}", line.spans));
        assert_eq!(
            code.text, "foo*bar",
            "the code span did not close at its own backtick"
        );
        // The whole sentence is italic, the code span inside it included — the way CommonMark
        // reads it — and nothing stray was left as plain text.
        assert!(line.spans.iter().all(|s| s.style.em), "{:?}", line.spans);

        // A `**` inside a link's target does not destroy the link either.
        let line = one("**[glob](https://example.com/a**b)**");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Link && s.text == "glob"));
        assert!(
            line.text().ends_with("(https://example.com/a**b)"),
            "{}",
            line.text()
        );
    }

    /// `#2723`: a triple asterisk is strong and em together, and adjacent closers all spend.
    #[test]
    fn a_triple_asterisk_is_bold_italic_and_adjacent_closers_all_spend() {
        let line = one("***bold italic***");
        assert_eq!(line.text(), "bold italic");
        assert!(line
            .spans
            .iter()
            .any(|s| s.style.strong && s.style.em && s.text == "bold italic"));
        assert!(line.spans.iter().all(|s| !s.text.contains('*')));

        let line = one("**bold *and italic***");
        assert_eq!(line.text(), "bold and italic");
        assert!(line.spans.iter().any(|s| s.style.strong && s.style.em));
        assert!(line.spans.iter().all(|s| !s.text.contains('*')));

        let line = one("*italic **and bold***");
        assert_eq!(line.text(), "italic and bold");
        assert!(line.spans.iter().any(|s| s.style.strong && s.style.em));

        // And a run of two still reads as bold, with neither asterisk left over.
        let line = one("**bold**");
        assert_eq!(line.text(), "bold");
    }

    /// `#2724`: a backslash before ASCII punctuation is the character, not a marker.
    #[test]
    fn a_backslash_escapes_markdown_punctuation() {
        for (line, text) in [
            (r"\*not italic\*", "*not italic*"),
            (r"\**not bold\**", "**not bold**"),
            (r"\`not code\`", "`not code`"),
            (r"\[not link\](https://x)", "[not link](https://x)"),
        ] {
            let parsed = one(line);
            assert_eq!(parsed.text(), text, "{line}");
            assert!(
                parsed
                    .spans
                    .iter()
                    .all(|s| s.style.is_plain() && s.kind == Kind::Plain),
                "{line} produced a decorated span: {:?}",
                parsed.spans
            );
        }
        // A backslash before a letter is a backslash: a Windows path is not an escape.
        assert_eq!(one(r"C:\Users").text(), r"C:\Users");
    }

    /// `#2725`: `~~~inline~~~` on one line is an inline code span, not a fence that never closes.
    #[test]
    fn a_single_line_tilde_run_is_not_a_fence() {
        let lines = parse("~~~inline~~~\nnext line");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].kind, LineKind::Body);
        assert_eq!(lines[0].text(), "inline");
        assert!(lines[0].spans.iter().any(|s| s.kind == Kind::Code));
        assert_eq!(
            lines[1].kind,
            LineKind::Body,
            "the next line is still prose"
        );

        // A real tilde fence, with no closer on its own line, still opens a block.
        let mut p = Parser::default();
        assert!(matches!(next(&mut p, "~~~").kind, LineKind::Fence { .. }));
        assert_eq!(next(&mut p, "code").kind, LineKind::Code);
        assert_eq!(next(&mut p, "~~~").kind, LineKind::FenceEnd);
    }

    #[test]
    fn multibyte_text_does_not_panic_or_split() {
        let line = one("## Ünïcode **日本語**");
        assert_eq!(line.kind, LineKind::Heading(2));
        assert_eq!(line.text(), "Ünïcode 日本語");

        let line = one("日本語 *éé* — [é](http://é)");
        assert_eq!(line.text(), "日本語 éé — é (http://é)");

        let lines = parse("```é\n日本\n```");
        assert_eq!(lines[1].text(), "日本");
        assert_eq!(lines[1].kind, LineKind::Code);
    }

    #[test]
    fn a_line_is_merged_into_runs_not_characters() {
        let line = one("plain words with no markers at all");
        assert_eq!(line.spans.len(), 1);
        assert_eq!(kinds(&[line])[0], vec![Kind::Plain]);
    }

    /// `#947`: an inline code span is literal. CommonMark removes **one** space from each end, and
    /// only when both ends have one — `trim_matches` removed every space, so a span written to show
    /// padding lost it, which is the one place this parse rewrote model text.
    ///
    /// The issue's own example calls `` ` a ` `` "keeps its single spaces"; the rule it states, and
    /// CommonMark, both yield `a` there. The rule is what ships, and the example that shows it is
    /// `` `  x  ` `` → ` x `.
    #[test]
    fn an_inline_code_span_keeps_the_spaces_inside_it_minus_the_one_commonmark_removes() {
        let spans = inline("` a ` and `  x  ` and `   ` and `--flag`");
        let code: Vec<String> = spans
            .iter()
            .filter(|span| span.kind == Kind::Code)
            .map(|span| span.text.clone())
            .collect();
        assert_eq!(code, vec!["a", " x ", "   ", "--flag"]);
    }

    /// A span that is all spaces is still a span: it must not collapse to nothing.
    #[test]
    fn an_all_space_code_span_is_not_collapsed() {
        assert_eq!(strip_one_space("   "), "   ");
        assert_eq!(strip_one_space(" x "), "x");
        assert_eq!(strip_one_space("  x  "), " x ");
        assert_eq!(strip_one_space("x"), "x");
        assert_eq!(strip_one_space(" x"), " x");
        assert_eq!(strip_one_space("x "), "x ");
    }
}
