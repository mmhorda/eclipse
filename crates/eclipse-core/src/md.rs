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
}

/// What a span of a line is: prose emphasis, or a kind of code token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Text drawn as written.
    Plain,
    Strong,
    Em,
    /// An inline `` `code` `` span, and — inside a fence — nothing: fenced text is [`Kind::Plain`]
    /// until a token table claims part of it.
    Code,
    Link,
    /// The `[image: alt]` a picture's markdown collapses to.
    Image,
    /// A list's bullet.
    Bullet,
    /// A block quote's bar.
    Bar,
    Keyword,
    Str,
    Comment,
    Number,
    Func,
    Type,
}

/// One run of a line and what it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub text: String,
    pub kind: Kind,
}

impl Span {
    fn new(text: impl Into<String>, kind: Kind) -> Span {
        Span {
            text: text.into(),
            kind,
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
}

/// One line of a parsed reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub kind: LineKind,
    pub spans: Vec<Span>,
}

impl Line {
    fn new(kind: LineKind, spans: Vec<Span>) -> Line {
        Line { kind, spans }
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
}

impl Parser {
    /// Forget any open fence. Call between replies.
    pub fn reset(&mut self) {
        self.fence = None;
    }

    /// Whether a fence is still open — the state a surface needs when it stops mid-block.
    pub fn in_fence(&self) -> bool {
        self.fence.is_some()
    }

    /// Parse one line (without its newline).
    pub fn line(&mut self, line: &str) -> Line {
        let trimmed = line.trim_start();
        if let Some((ch, len, lang, _)) = self.fence.clone() {
            let run = trimmed.chars().take_while(|&c| c == ch).count();
            if run >= len && trimmed[run * ch.len_utf8()..].trim().is_empty() {
                self.fence = None;
                return Line::new(LineKind::FenceEnd, Vec::new());
            }
            if line.is_empty() {
                return Line::new(LineKind::Code, Vec::new());
            }
            return Line::new(LineKind::Code, code_spans(lang, line));
        }
        if let Some((ch, len, info)) = fence_open(trimmed) {
            let lang = Lang::of(&info);
            self.fence = Some((ch, len, lang, info.clone()));
            return Line::new(LineKind::Fence { lang, info }, Vec::new());
        }
        if let Some((level, text)) = header(line) {
            // A heading's own markers are still markers: `## **bold**` is a bold heading, not a
            // heading with two asterisks in it.
            return Line::new(LineKind::Heading(level), inline(text));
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
            return Line::new(LineKind::Body, spans);
        }
        let indent = &line[..line.len() - trimmed.len()];
        if let Some(item) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|m| trimmed.strip_prefix(m))
        {
            let mut spans = Vec::new();
            if !indent.is_empty() {
                spans.push(Span::new(indent, Kind::Plain));
            }
            spans.push(Span::new("•", Kind::Bullet));
            spans.push(Span::new(" ", Kind::Plain));
            spans.extend(inline(item));
            return Line::new(LineKind::Body, spans);
        }
        Line::new(LineKind::Body, inline(line))
    }
}

/// Parse a whole reply, one entry per line, no trailing newline added.
pub fn parse(text: &str) -> Vec<Line> {
    let mut parser = Parser::default();
    text.split('\n').map(|l| parser.line(l)).collect()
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
        let parsed = parser.line(line);
        if at >= from && at < to {
            out.push(parsed);
        }
        at += line.chars().count() + 1; // the newline that ended it
    }
    out
}

fn fence_open(trimmed: &str) -> Option<(char, usize, String)> {
    let ch = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    let info = &trimmed[len..];
    // "```code```" on one line is inline code, not a fence.
    if len < 3 || (ch == '`' && info.contains('`')) {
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

/// A `*` run opens a span only when the character after it can begin one: CommonMark refuses
/// `* text` and a run of three or more stars.
fn opens(c: Option<&char>) -> bool {
    c.is_some_and(|c| !c.is_whitespace() && *c != '*')
}

/// Can the `*` at `j` close an emphasis run? The same test the scan used to apply, restated so it
/// can be evaluated once per position instead of once per marker (#1057).
fn is_em_closer(chars: &[char], j: usize) -> bool {
    chars.get(j) == Some(&'*')
        && chars.get(j + 1) != Some(&'*')
        && chars[j - 1] != '*'
        && !chars[j - 1].is_whitespace()
}

/// Can the `**` at `j` close a strong run?
fn is_strong_closer(chars: &[char], j: usize) -> bool {
    chars.get(j) == Some(&'*') && chars.get(j + 1) == Some(&'*') && !chars[j - 1].is_whitespace()
}

/// The closer tables one line's inline scan needs, built once and shared by every nested span.
///
/// `em`/`strong` index the first legal closer at or after each position; `brackets`/`parens` the
/// matching closer of every `[` and `(`; `ticks` the start of every backtick run by its length. A
/// nested span used to rebuild all of them over its own substring, so a line nested a thousand
/// deep rebuilt a thousand tables (`#1997`).
struct Tables {
    em: Vec<usize>,
    strong: Vec<usize>,
    brackets: Vec<usize>,
    parens: Vec<usize>,
    ticks: BTreeMap<usize, Vec<usize>>,
}

impl Tables {
    /// One right-to-left pass indexes the first legal closer at or after every position. Each `*`
    /// used to scan to the end of the line for one, and in a line where no `*` can close (each is
    /// preceded by a space) every marker rescanned the whole tail: 32 000 markers took 19 s, on the
    /// UI thread of both front-ends (#1057). A lookup that fails is now O(1) and a line is O(n).
    fn of(chars: &[char]) -> Self {
        let n = chars.len();
        let mut em = vec![usize::MAX; n + 1];
        let mut strong = vec![usize::MAX; n + 1];
        for j in (1..n).rev() {
            em[j] = if is_em_closer(chars, j) { j } else { em[j + 1] };
            strong[j] = if is_strong_closer(chars, j) {
                j
            } else {
                strong[j + 1]
            };
        }
        // The same treatment for links, and only on a line that can hold one: the tables cost two
        // `usize` per character, and prose without a `[` is most of a reply (#1403).
        let (brackets, parens) = if chars.contains(&'[') {
            closers(chars)
        } else {
            (Vec::new(), Vec::new())
        };
        // `#2100`: a code span is closed by a run of exactly `n` backticks, and an unmatched run
        // used to rescan to the end of the span looking for one — on a line of runs of distinct
        // lengths that is `O(N·√N)`, while every other marker was indexed. One pass records where
        // each run of a given length starts; only on a line that holds a backtick at all.
        let ticks = if chars.contains(&'`') {
            let mut ticks: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
            let mut i = 0;
            while i < n {
                if chars[i] == '`' {
                    let start = i;
                    while i < n && chars[i] == '`' {
                        i += 1;
                    }
                    ticks.entry(i - start).or_default().push(start);
                } else {
                    i += 1;
                }
            }
            ticks
        } else {
            BTreeMap::new()
        };
        Self {
            em,
            strong,
            brackets,
            parens,
            ticks,
        }
    }

    /// The first run of exactly `n` backticks at or after `from`, ending at or before `to`.
    ///
    /// The run has to fit inside the span: a closer past `to` belongs to an enclosing one.
    fn backtick_closer(&self, from: usize, n: usize, to: usize) -> Option<usize> {
        let starts = self.ticks.get(&n)?;
        let at = starts.partition_point(|&start| start < from);
        starts.get(at).copied().filter(|&start| start + n <= to)
    }
}

/// The inline spans of one line of prose.
///
/// `strong` and `em` are carried on the nested spans, not on a wrapper: a surface that draws
/// bold-inside-italic chooses how to combine them, and a line-oriented renderer never has to
/// reopen a style.
fn inline(s: &str) -> Vec<Span> {
    let chars: Vec<char> = s.chars().collect();
    let tables = Tables::of(&chars);
    let mut out: Vec<Span> = Vec::new();
    let to = chars.len();
    scan(&chars, 0, to, &tables, &mut out);
    merge(out)
}

/// The inline spans of `chars[from..to]`, read against the whole line's [`Tables`].
///
/// A nested span is a range of the same character vector, not a copied substring: the markers
/// inside it close on positions the top-level pass already indexed.
fn scan(chars: &[char], from: usize, to: usize, tables: &Tables, out: &mut Vec<Span>) {
    let mut i = from;
    let mut plain = String::new();
    macro_rules! flush {
        () => {
            if !plain.is_empty() {
                out.push(Span::new(std::mem::take(&mut plain), Kind::Plain));
            }
        };
    }
    while i < to {
        let c = chars[i];
        match c {
            '`' => {
                let n = chars[i..to].iter().take_while(|&&c| c == '`').count();
                if let Some(end) = tables.backtick_closer(i + n, n, to) {
                    let code: String = chars[i + n..end].iter().collect();
                    flush!();
                    // CommonMark's rule, not a trim: one space comes off each end, and only when both
                    // ends have one. `trim_matches` took every space, so `` ` a ` `` was drawn as `a`
                    // and a span written to show padding lost it (#947).
                    out.push(Span::new(strip_one_space(&code), Kind::Code));
                    i = end + n;
                    continue;
                }
                plain.push_str(&"`".repeat(n));
                i += n;
                continue;
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                let start = i + 2;
                // The opener is validated *before* the closer is looked up, and the closer comes
                // from the index above instead of a scan. It has to fall inside this range: a
                // closer past `to` belongs to an enclosing span, not to this one.
                let closer = tables.strong.get(start + 1).copied().unwrap_or(usize::MAX);
                if opens(chars.get(start)) && closer != usize::MAX && closer + 2 <= to {
                    let j = closer;
                    flush!();
                    let at = out.len();
                    scan(chars, start, j, tables, out);
                    for span in &mut out[at..] {
                        if span.kind == Kind::Plain {
                            span.kind = Kind::Strong;
                        }
                    }
                    i = j + 2;
                    continue;
                }
            }
            '*' => {
                let start = i + 1;
                let closer = tables.em.get(start + 1).copied().unwrap_or(usize::MAX);
                if opens(chars.get(start)) && closer != usize::MAX && closer < to {
                    let j = closer;
                    flush!();
                    let at = out.len();
                    scan(chars, start, j, tables, out);
                    for span in &mut out[at..] {
                        if span.kind == Kind::Plain {
                            span.kind = Kind::Em;
                        }
                    }
                    i = j + 1;
                    continue;
                }
            }
            '[' | '!' => {
                let is_image = c == '!';
                let open = if is_image { i + 1 } else { i };
                if chars.get(open) == Some(&'[') {
                    if let Some((text, url, next)) =
                        parse_link(chars, open, &tables.brackets, &tables.parens, to)
                    {
                        flush!();
                        if is_image {
                            out.push(Span::new(format!("[image: {text}]"), Kind::Image));
                        } else {
                            out.push(Span::new(text, Kind::Link));
                        }
                        out.push(Span::new(format!(" ({url})"), Kind::Plain));
                        i = next;
                        continue;
                    }
                }
            }
            _ => {}
        }
        plain.push(c);
        i += 1;
    }
    flush!();
}

/// Join adjacent spans of the same kind, and drop the empty ones: a line of prose is one span,
/// not one span per character, and a surface draws a run per span.
fn merge(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.kind == span.kind => last.text.push_str(&span.text),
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
        },
        Lang::Python => Spec {
            keywords: PYTHON_KEYWORDS,
            comments: &["#"],
            quotes: &['"', '\''],
            func_after: &["def", "class"],
            capitals: true,
            values: false,
        },
        Lang::Bash => Spec {
            keywords: BASH_KEYWORDS,
            comments: &["#"],
            quotes: &['"', '\''],
            func_after: &["function"],
            capitals: false,
            values: true,
        },
        Lang::Json => Spec {
            keywords: JSON_KEYWORDS,
            comments: &[],
            quotes: &['"'],
            func_after: &[],
            capitals: false,
            values: false,
        },
        Lang::Toml => Spec {
            keywords: TOML_KEYWORDS,
            comments: &["#"],
            quotes: &['"', '\''],
            func_after: &[],
            capitals: false,
            values: false,
        },
        Lang::Js => Spec {
            keywords: JS_KEYWORDS,
            comments: &["//", "/*"],
            quotes: &['"', '\'', '`'],
            func_after: &["function"],
            capitals: true,
            values: false,
        },
        Lang::Other => return None,
    };
    Some(s)
}

/// The spans of one line inside a fence.
fn code_spans(lang: Lang, line: &str) -> Vec<Span> {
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

    #[test]
    fn a_line_of_unmatched_emphasis_markers_parses_in_linear_time() {
        // Every marker is followed by a word and preceded by a space, so none of them can close:
        // the shape that rescanned the whole tail per marker and held the renderer for 19 s at this
        // size (#1057). 20 000 markers is milliseconds here and tens of seconds if the scan comes
        // back, and the bound keeps a regression from hanging the suite.
        let line: String = "*a ".repeat(20_000);
        let started = std::time::Instant::now();
        let parsed = Parser::default().line(&line);
        let elapsed = started.elapsed();
        assert!(
            !parsed
                .spans
                .iter()
                .any(|s| matches!(s.kind, Kind::Em | Kind::Strong)),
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
            let line = Parser::default().line(&format!("{} Title", "#".repeat(level as usize)));
            assert_eq!(line.kind, LineKind::Heading(level));
            assert_eq!(line.text(), "Title");
        }
        assert_eq!(Parser::default().line("##### small").kind, LineKind::Body);
        assert_eq!(
            Parser::default().line("    # indented code").kind,
            LineKind::Body
        );
    }

    #[test]
    fn inline_emphasis_and_code_become_spans() {
        let line = Parser::default().line("a **b** c");
        assert_eq!(line.text(), "a b c");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Strong && s.text == "b"));

        let line = Parser::default().line("a *b* c");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Em && s.text == "b"));

        let line = Parser::default().line("a `b*c*` d");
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
        let line = Parser::default().line("**bold *both* bold**");
        assert_eq!(line.text(), "bold both bold");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Strong && s.text.contains("bold")));
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Em && s.text == "both"));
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
            assert_eq!(Parser::default().line(s).text(), s, "{s}");
        }
    }

    #[test]
    fn lists_get_a_bullet_span_and_keep_their_indent() {
        for marker in ["-", "*", "+"] {
            let line = Parser::default().line(&format!("  {marker} item **x**"));
            assert_eq!(line.text(), "  • item x");
            assert_eq!(line.spans[0].text, "  ");
            assert_eq!(line.spans[1].kind, Kind::Bullet);
        }
        assert_eq!(Parser::default().line("-notalist").text(), "-notalist");
    }

    #[test]
    fn blockquotes_get_a_bar_span_per_level() {
        let line = Parser::default().line(">> deep");
        assert_eq!(line.text(), "│ │ deep");
        assert_eq!(line.spans[0].kind, Kind::Bar);
    }

    #[test]
    fn links_and_pictures_keep_their_url_and_say_what_they_are() {
        let line = Parser::default().line("see [the docs](https://example.com/a_b) now");
        assert_eq!(line.text(), "see the docs (https://example.com/a_b) now");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Link && s.text == "the docs"));

        let line = Parser::default().line("![logo](http://x/y.png)");
        assert_eq!(line.text(), "[image: logo] (http://x/y.png)");
        assert!(line.spans.iter().any(|s| s.kind == Kind::Image));

        assert_eq!(Parser::default().line("[no url]").text(), "[no url]");
        assert_eq!(Parser::default().line("[a](b c)").text(), "[a](b c)");
    }

    /// `#1997`: CommonMark's target may carry a quoted title, and refusing every target with
    /// whitespace in it drew those links as their own source. The URL is what a renderer is
    /// given, so the title goes and the link stays a link.
    #[test]
    fn a_link_with_a_title_renders_as_a_link() {
        let line = Parser::default().line("see [the docs](https://example.com/a \"Docs\") now");
        assert_eq!(line.text(), "see the docs (https://example.com/a) now");
        assert!(line
            .spans
            .iter()
            .any(|s| s.kind == Kind::Link && s.text == "the docs"));

        let line = Parser::default().line("![logo](http://x/y.png 'Logo')");
        assert_eq!(line.text(), "[image: logo] (http://x/y.png)");
        assert!(line.spans.iter().any(|s| s.kind == Kind::Image));

        // A second word that is not quoted is not a title, so the target still has whitespace in
        // it and there is no link to draw.
        assert_eq!(Parser::default().line("[a](b c)").text(), "[a](b c)");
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
        let parsed = Parser::default().line(&line);
        let elapsed = started.elapsed();
        assert!(
            parsed
                .spans
                .iter()
                .any(|s| matches!(s.kind, Kind::Em | Kind::Strong)),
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
        let parsed = Parser::default().line(&line);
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
        let parsed = Parser::default().line(&line);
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
        let parsed = Parser::default().line(&line);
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
            let parsed = Parser::default().line(line);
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
            let parsed = Parser::default().line(line);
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
            let parsed = Parser::default().line(line);
            assert!(
                parsed.spans.iter().any(|s| s.kind == Kind::Link),
                "{line} lost its link to a colon that is not a scheme"
            );
        }
        // A real scheme is still a scheme, so the allow-list did not widen into "anything".
        let parsed = Parser::default().line("[x](javascript:alert(1))");
        assert!(
            !parsed.spans.iter().any(|s| s.kind == Kind::Link),
            "a refused scheme became a link"
        );
    }

    #[test]
    fn a_fence_carries_its_language_and_closes_on_its_own_run() {
        let mut p = Parser::default();
        let open = p.line("```rust");
        assert_eq!(
            open.kind,
            LineKind::Fence {
                lang: Lang::Rust,
                info: "rust".into()
            }
        );
        assert!(p.in_fence());
        assert_eq!(p.line("let x = 1;").kind, LineKind::Code);
        assert_eq!(p.line("```").kind, LineKind::FenceEnd);
        assert!(!p.in_fence());

        // A shorter run does not close a longer fence; four backticks close four.
        let mut p = Parser::default();
        p.line("````");
        assert_eq!(p.line("```").kind, LineKind::Code);
        assert_eq!(p.line("````").kind, LineKind::FenceEnd);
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
        assert!(lines[5].spans.iter().any(|s| s.kind == Kind::Strong));
    }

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
    fn tables_and_strikethrough_pass_through_untouched() {
        let lines = parse("| a | b |\n|---|---|\n~~gone~~");
        assert_eq!(text_of(&lines), vec!["| a | b |", "|---|---|", "~~gone~~"]);
    }

    #[test]
    fn multibyte_text_does_not_panic_or_split() {
        let line = Parser::default().line("## Ünïcode **日本語**");
        assert_eq!(line.kind, LineKind::Heading(2));
        assert_eq!(line.text(), "Ünïcode 日本語");

        let line = Parser::default().line("日本語 *éé* — [é](http://é)");
        assert_eq!(line.text(), "日本語 éé — é (http://é)");

        let lines = parse("```é\n日本\n```");
        assert_eq!(lines[1].text(), "日本");
        assert_eq!(lines[1].kind, LineKind::Code);
    }

    #[test]
    fn a_line_is_merged_into_runs_not_characters() {
        let line = Parser::default().line("plain words with no markers at all");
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
