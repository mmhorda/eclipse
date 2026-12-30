//! A line-oriented ANSI painter over [`eclipse_core::md`] (`#901`).
//!
//! What a line *is* — a heading, a fence, a bold run, a keyword — is decided in core, where three
//! surfaces share the answer and `cargo test` can reach it. This file decides only what it looks
//! like on a terminal: an SGR code per span kind, and the frame a fenced block is drawn in.
//!
//! It is the surface `eclipse run` and the interactive `eclipse` — with `--plain` for the
//! line REPL — use, so it paints one complete line at a time: a reply streams, and a partial line
//! cannot be parsed (its trailing `**` may be the start of an emphasis or two literal asterisks).
//!
//! The renderer always emits ANSI. Callers decide whether to use it: the CLI only does so when
//! stdout is a terminal, `NO_COLOR` is unset and `[cli] markdown` has not turned it off. Input must
//! already have its control characters escaped (see `ui::sanitize`), so model text cannot inject
//! escapes.

use eclipse_core::md::{self, Kind, LineKind, Parser};
use eclipse_core::palette;
use unicode_width::UnicodeWidthStr;

const RESET: &str = "\x1b[0m";

fn reapply(base: &str) -> String {
    if base.is_empty() {
        String::new()
    } else {
        format!("\x1b[{base}m")
    }
}

/// Wrap `inner` in `code`, then restore the enclosing style `base` (if any).
fn wrap(code: &str, inner: &str, base: &str) -> String {
    format!("\x1b[{code}m{inner}{RESET}{}", reapply(base))
}

fn join_codes(base: &str, add: &str) -> String {
    if base.is_empty() {
        add.to_string()
    } else {
        format!("{base};{add}")
    }
}

/// A terminal colour from the one palette both surfaces read.
fn rgb((r, g, b): (u8, u8, u8)) -> String {
    format!("38;2;{r};{g};{b}")
}

/// The SGR code for one span of a reply.
///
/// The token codes are truecolour from [`palette`], because a code block needs six colours a
/// 16-colour terminal does not have, and the page (`tui::view`) draws them from the same table —
/// a token cannot be violet on the page and amber here.
///
/// `#3053`: the prose codes are the deliberate exception, and the only one. They are the ANSI
/// 16-colour slots this renderer has always used, so a reader's terminal theme keeps deciding what
/// `33`, `4;34` and `36` look like and no installed session changes colour under an upgrade. The
/// pane (`view::span_style`) draws the same spans in palette RGB instead — it draws on whatever
/// background the reader chose, so it cannot lean on the terminal's own palette. The two answer
/// different questions and the mapping between them is pinned by
/// `prose_colours_are_the_documented_16_colour_fallback` below, so it cannot drift silently.
fn code_of(kind: Kind) -> String {
    match kind {
        Kind::Plain => String::new(),
        // The prose fallback — 16-colour slots on purpose (see the doc comment above).
        Kind::Code => "33".into(),
        Kind::Link => "4;34".into(),
        Kind::Url => "2".into(),
        Kind::Image => "2".into(),
        Kind::Bullet => "36".into(),
        Kind::Bar => "2".into(),
        // The tokens — the shared palette, truecolour, the same numbers the page gets.
        Kind::Keyword => rgb(palette::CODE_KEYWORD),
        Kind::Str => rgb(palette::CODE_STRING),
        Kind::Comment => rgb(palette::CODE_COMMENT),
        Kind::Number => rgb(palette::CODE_NUMBER),
        Kind::Func => rgb(palette::CODE_FUNC),
        Kind::Type => rgb(palette::CODE_TYPE),
    }
}

/// The emphasis a span carries, as SGR parameters (`#2719`, `#2721`).
///
/// Emphasis is a flag on the span and not a kind, so a bold word inside a link's label is drawn
/// bold *and* underlined: the two codes are joined rather than one replacing the other.
fn emphasis_of(style: md::Style) -> Vec<&'static str> {
    let mut out = Vec::new();
    if style.strong {
        out.push("1");
    }
    if style.em {
        out.push("3");
    }
    out
}

/// Paint one line's spans under an enclosing style.
fn paint(spans: &[md::Span], base: &str) -> String {
    let mut out = String::new();
    for span in spans {
        let mut codes: Vec<String> = Vec::new();
        let kind = code_of(span.kind);
        if !kind.is_empty() {
            codes.push(kind);
        }
        codes.extend(emphasis_of(span.style).into_iter().map(String::from));
        let code = codes.join(";");
        if code.is_empty() {
            out.push_str(&span.text);
        } else {
            out.push_str(&wrap(&join_codes(base, &code), &span.text, base));
        }
    }
    out
}

/// A fenced block's frame: `┌ rust`, `│ code`, `└`.
///
/// The printer does not know its width, so the frame is a left edge and a label, never a rule to
/// the margin: a line that guessed the terminal's width would be wrong the moment it was piped.
fn fence_open(info: &str) -> String {
    let label = if info.is_empty() {
        "┌".to_string()
    } else {
        format!("┌ {info}")
    };
    wrap("2", &label, "")
}

/// The ANSI rendering of one parsed line.
fn render_line(line: &md::Line) -> String {
    match &line.kind {
        LineKind::Fence { info, .. } => fence_open(info),
        LineKind::FenceEnd => wrap("2", "└", ""),
        LineKind::Code => {
            if line.spans.is_empty() {
                String::new()
            } else {
                format!("{}{}", wrap("2", "│ ", ""), paint(&line.spans, ""))
            }
        }
        LineKind::Heading(level) => {
            let base = match level {
                1 => "1;4;36",
                2 => "1;36",
                3 => "1;34",
                _ => "1",
            };
            format!("\x1b[{base}m{}{RESET}", paint(&line.spans, base))
        }
        // A table row draws its cells; the head is bold so the row under it reads as the head
        // (`#2718`). Alignment is the *table's*: a column's width belongs to every row of the table,
        // so `Renderer` buffers a table's rows and pads them together when it was given a width
        // (`#2746`). A renderer with no width — `render`, a pipe, a `--plain` run — still draws the
        // row as the parse wrote it, ` │ ` between the cells, because guessing a width would be
        // right only by accident.
        LineKind::Table { head, .. } => paint(&line.spans, if *head { "1" } else { "" }),
        // A list item's depth is a `Bar` span of indent, drawn like any other span.
        LineKind::ListItem { .. } | LineKind::Body => paint(&line.spans, ""),
    }
}

/// The column widths of one table in cells, when the whole table fits `room` (`#2746`).
///
/// `None` is the table being wider than the room it has: then no padding is drawn and every row
/// wraps the way a paragraph does. Padding a row past the width would make the terminal re-wrap it
/// at an arbitrary point, which reads worse than a row that does not line up.
pub fn table_widths(rows: &[&md::Line], room: usize) -> Option<Vec<usize>> {
    // A separator between two columns is ` │ ` — three cells, and they are not the cells' own.
    const SEP: usize = 3;
    let columns = rows
        .iter()
        .map(|line| md::table_cells_of(line).len())
        .max()
        .unwrap_or(0);
    if columns == 0 {
        return None;
    }
    let mut widths = vec![0usize; columns];
    for line in rows {
        for (i, cell) in md::table_cells_of(line).iter().enumerate() {
            let text: String = cell.iter().map(|s| s.text.as_str()).collect();
            widths[i] = widths[i].max(UnicodeWidthStr::width(text.as_str()));
        }
    }
    let total = widths.iter().sum::<usize>() + SEP * columns.saturating_sub(1);
    (total <= room).then_some(widths)
}

/// One table row as padded cells joined by the parse's own ` │ ` separators (`#2746`).
///
/// The padding spends the column's alignment: `left` pads after the text, `right` before it and
/// `center` splits the gap. A row shorter than the table has columns is padded out, so its last
/// cell is not drawn narrower and the pipe below it stays where it was.
pub fn table_row_spans(line: &md::Line, aligns: &[md::Align], widths: &[usize]) -> Vec<md::Span> {
    let cells = md::table_cells_of(line);
    let mut out: Vec<md::Span> = Vec::new();
    for (i, width) in widths.iter().enumerate() {
        if i > 0 {
            out.push(md::Span::new(" │ ", md::Kind::Bar));
        }
        let spans = cells.get(i).map(Vec::as_slice).unwrap_or(&[]);
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        let pad = width.saturating_sub(UnicodeWidthStr::width(text.as_str()));
        let (before, after) = match aligns.get(i).copied().unwrap_or(md::Align::Left) {
            md::Align::Left => (0, pad),
            md::Align::Right => (pad, 0),
            md::Align::Center => (pad / 2, pad - pad / 2),
        };
        // The last column is not padded *after* its text: nothing is to the right of it to line up
        // with, and a line of trailing spaces is a diff nobody asked for.
        let after = if i + 1 == widths.len() { 0 } else { after };
        if before > 0 {
            out.push(md::Span::new(" ".repeat(before), md::Kind::Plain));
        }
        out.extend(spans.iter().cloned());
        if after > 0 {
            out.push(md::Span::new(" ".repeat(after), md::Kind::Plain));
        }
    }
    out
}

/// Fence state carried between lines. Create one per reply and feed it every line in
/// order; call [`reset`](Self::reset) (or make a new one) between replies.
#[derive(Default)]
pub struct Renderer {
    parser: Parser,
    /// How many cells wide the reader's terminal is, when that is known (`#2746`). `None` pads
    /// nothing: a width guessed for a pipe is right only by accident.
    width: Option<usize>,
    /// The rows of the table being read. A column's width belongs to the whole table, so the rows
    /// wait for the table to end before any of them can be drawn — a table arrives at once rather
    /// than line by line, which is the price of it being aligned at all.
    table: Vec<md::Line>,
}

impl Renderer {
    /// A renderer that pads a table's columns to `width` cells (`#2746`).
    pub fn with_width(width: usize) -> Renderer {
        Renderer {
            width: Some(width.max(1)),
            ..Renderer::default()
        }
    }

    /// The width this renderer pads to, if it has one — so a caller can reset its own state without
    /// forgetting how wide the terminal is (`#2746`).
    pub fn width(&self) -> Option<usize> {
        self.width
    }

    pub fn reset(&mut self) {
        self.parser.reset();
        self.table.clear();
    }

    /// The rows of the table read so far, drawn — the table is over: a line that is not a row of it
    /// has arrived, or the reply ended.
    fn take_table(&mut self) -> Vec<String> {
        if self.table.is_empty() {
            return Vec::new();
        }
        let rows: Vec<&md::Line> = self.table.iter().collect();
        let widths = self.width.and_then(|w| table_widths(&rows, w));
        let aligns = match self.table.first().map(|l| &l.kind) {
            Some(LineKind::Table { align, .. }) => align.clone(),
            _ => Vec::new(),
        };
        let out = self
            .table
            .iter()
            .map(|line| {
                let head = matches!(line.kind, LineKind::Table { head: true, .. });
                let base = if head { "1" } else { "" };
                match &widths {
                    Some(w) => paint(&table_row_spans(line, &aligns, w), base),
                    None => paint(&line.spans, base),
                }
            })
            .collect();
        self.table.clear();
        out
    }

    /// Render one line (without its newline) to ANSI, one string per line it settled.
    ///
    /// A table's head row is held back until the delimiter under it arrives (`#2718`), so one line
    /// in can be two lines out, or none — and a table row is held back until the *table* ends
    /// (`#2746`), so a table can come out as none and then as all of its rows at once.
    pub fn line(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        for settled in self.parser.line(line) {
            if matches!(settled.kind, LineKind::Table { .. }) {
                self.table.push(settled);
                continue;
            }
            out.extend(self.take_table());
            out.push(render_line(&settled));
        }
        out
    }

    /// Anything the parser is still holding, for a reply that ends mid-table.
    pub fn flush(&mut self) -> Vec<String> {
        let mut out = self.take_table();
        if let Some(line) = self.parser.flush() {
            out.push(render_line(&line));
        }
        out
    }
}

/// Render a complete reply (lines separated by `\n`, no trailing newline added).
pub fn render(text: &str) -> String {
    let mut r = Renderer::default();
    let mut out: Vec<String> = Vec::new();
    for line in text.split('\n') {
        out.extend(r.line(line));
    }
    out.extend(r.flush());
    out.join("\n")
}

/// Render a complete reply into a terminal `width` cells wide: a table's columns line up (`#2746`).
pub fn render_at(text: &str, width: usize) -> String {
    let mut r = Renderer::with_width(width);
    let mut out: Vec<String> = Vec::new();
    for line in text.split('\n') {
        out.extend(r.line(line));
    }
    out.extend(r.flush());
    out.join("\n")
}

/// How many cells wide the terminal on stdout is, when it is a terminal at all (`#2746`).
///
/// A pipe has no width, and guessing one would be right only by accident: a line padded to 80
/// columns is 80 columns of noise in a file. Reading the size is one `ioctl`, and the answer is
/// only ever spent on padding a table's columns.
pub fn terminal_width() -> Option<usize> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: `TIOCGWINSZ` writes one `winsize` to the pointer given, on the descriptor this
        // process owns.
        let rc = unsafe { libc::ioctl(std::io::stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut size) };
        if rc == 0 && size.ws_col > 0 {
            // A terminal that just changed size can report one column for a moment; a table padded
            // to one cell is no table at all.
            return Some(size.ws_col as usize);
        }
        None
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn headers_levels_one_to_four_are_styled_and_five_is_plain() {
        for level in 1..=4 {
            let out = render(&format!("{} Title", "#".repeat(level)));
            assert!(out.starts_with("\x1b[1"), "{out:?}");
            assert_eq!(strip(&out), "Title");
        }
        assert_eq!(render("##### small"), "##### small");
        assert_eq!(render("#hashtag"), "#hashtag");
        assert_eq!(render("    # indented code"), "    # indented code");
    }

    #[test]
    fn a_heading_still_renders_its_own_emphasis() {
        let out = render("## a **b** c");
        assert_eq!(strip(&out), "a b c");
        assert!(out.contains("\x1b[1;36;1mb"), "{out:?}");
    }

    #[test]
    fn bold_italic_and_code_spans() {
        assert_eq!(render("a **b** c"), "a \x1b[1mb\x1b[0m c");
        assert_eq!(render("a *b* c"), "a \x1b[3mb\x1b[0m c");
        assert_eq!(render("a `b*c*` d"), "a \x1b[33mb*c*\x1b[0m d");
        assert_eq!(strip(&render("**bold *both* bold**")), "bold both bold");
        // `#2719`: emphasis is a flag on the span and not a kind, so the words that are both
        // carry both codes and the outer bold is not switched off by the inner italic.
        assert!(render("**bold *both* bold**").contains("\x1b[1;3mboth\x1b[0m\x1b[1m bold"));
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
            assert_eq!(strip(&render(s)), s, "{s}");
        }
        assert_eq!(render("2 * 3 * 4"), "2 * 3 * 4");
    }

    #[test]
    fn lists_use_bullets_and_keep_indentation() {
        for marker in ["-", "*", "+"] {
            let out = render(&format!("  {marker} item **x**"));
            assert_eq!(strip(&out), "  • item x");
        }
        assert_eq!(render("1. first"), "1. first");
        assert_eq!(render("-notalist"), "-notalist");
        assert_eq!(strip(&render("*emph* text")), "emph text");
    }

    #[test]
    fn blockquotes_get_a_bar_per_level() {
        assert_eq!(strip(&render("> quoted *q*")), "│ quoted q");
        assert_eq!(strip(&render(">> deep")), "│ │ deep");
        assert_eq!(strip(&render(">tight")), "│ tight");
    }

    #[test]
    fn links_show_text_and_url() {
        let out = render("see [the docs](https://example.com/a_b) now");
        assert_eq!(strip(&out), "see the docs (https://example.com/a_b) now");
        assert!(out.contains("\x1b[4;34mthe docs"));
        assert_eq!(
            strip(&render("![logo](http://x/y.png)")),
            "[image: logo] (http://x/y.png)"
        );
        assert_eq!(render("[no url]"), "[no url]");
        assert_eq!(render("[a](b c)"), "[a](b c)");
        assert_eq!(strip(&render("[a](http://x/(y))")), "a (http://x/(y))");
    }

    #[test]
    fn a_fence_is_framed_and_its_code_is_literal() {
        let text = "```rust\nlet x = **1**;\n\n# not a header\n```\n**after**";
        let lines: Vec<String> = render(text).split('\n').map(String::from).collect();
        assert_eq!(strip(&lines[0]), "┌ rust");
        assert_eq!(
            strip(&lines[1]),
            "│ let x = **1**;",
            "code is text, not markdown"
        );
        assert_eq!(lines[2], "", "a blank line in a fence stays blank");
        assert_eq!(strip(&lines[3]), "│ # not a header");
        assert_eq!(strip(&lines[4]), "└");
        assert_eq!(lines[5], "\x1b[1mafter\x1b[0m");
    }

    #[test]
    fn a_fence_names_its_language_or_says_nothing() {
        assert_eq!(
            strip(&render("```python\nx = 1\n```")),
            "┌ python\n│ x = 1\n└"
        );
        assert_eq!(
            strip(&render("```\nx = 1\n```")),
            "┌\n│ x = 1\n└",
            "an unnamed fence is unnamed, never 'plain'"
        );
        assert_eq!(
            strip(&render("```haskell\nmain = 1\n```")),
            "┌ haskell\n│ main = 1\n└",
            "an unknown language is named and drawn in one colour"
        );
        let unknown = render("```haskell\nmain = 1\n```");
        assert!(
            !unknown.contains("38;2;"),
            "no guessed token colour: {unknown:?}"
        );
    }

    #[test]
    fn a_code_block_is_coloured_from_the_palette() {
        let out = render("```rust\nfn main() {\n    let s = \"x\"; // hi\n}\n```");
        assert!(
            out.contains(&format!("\x1b[{}mfn", rgb(palette::CODE_KEYWORD))),
            "{out:?}"
        );
        assert!(
            out.contains(&format!("\x1b[{}mmain", rgb(palette::CODE_FUNC))),
            "{out:?}"
        );
        assert!(
            out.contains(&format!("\x1b[{}m\"x\"", rgb(palette::CODE_STRING))),
            "{out:?}"
        );
        assert!(
            out.contains(&format!("\x1b[{}m// hi", rgb(palette::CODE_COMMENT))),
            "{out:?}"
        );
        // What is drawn is what the model wrote.
        assert!(strip(&out).contains("    let s = \"x\"; // hi"));
    }

    /// The one line `r.line(..)` rendered, for a line the parser settles in one go.
    fn rendered(r: &mut Renderer, line: &str) -> String {
        let mut out = r.line(line);
        out.extend(r.flush());
        out.join("\n")
    }

    #[test]
    fn fence_needs_a_matching_closer_and_one_line_triple_ticks_are_inline() {
        let mut r = Renderer::default();
        r.line("````");
        assert_eq!(
            strip(&rendered(&mut r, "```")),
            "│ ```",
            "shorter run does not close"
        );
        assert!(
            !rendered(&mut r, "x = 1").is_empty(),
            "still inside the fence"
        );
        assert_eq!(strip(&rendered(&mut r, "````")), "└", "four close four");
        assert!(rendered(&mut r, "*x*").starts_with("\x1b[3m"));
        assert_eq!(strip(&render("```code``` here")), "code here");
        r.reset();
        r.line("~~~");
        assert_eq!(strip(&rendered(&mut r, "x")), "│ x");
    }

    /// `#2718`: a pipe table is drawn as a table — the head row bold, the cells behind a ` │ ` —
    /// and a line that only looks like one stays as written.
    #[test]
    fn a_pipe_table_renders_its_cells_and_strikethrough_passes_through() {
        assert_eq!(strip(&render("| a | b |\n|---|---|")), "a │ b");
        assert_eq!(
            render("~~gone~~"),
            "~~gone~~",
            "strikethrough is left as written"
        );
        // A pipe line with no delimiter row under it is prose, drawn exactly as it arrived.
        assert_eq!(render("| a | b |"), "| a | b |");
    }

    /// `#2746`: given a width, the columns of one table line up — every row's cell padded to the
    /// widest cell of its column, and the alignment the delimiter row asked for spent on the pad.
    #[test]
    fn a_table_lines_its_columns_up_when_the_renderer_was_given_a_width() {
        let table =
            "| reply | why |\n|---|---|\n| short | a long answer here |\n| much longer | x |";
        let out = strip(&render_at(table, 80));
        let rows: Vec<&str> = out.split('\n').collect();
        assert_eq!(rows.len(), 3, "the delimiter row is spent: {out:?}");
        // The second column starts at the same cell on every row: the pipe is at the same offset.
        let pipes: Vec<usize> = rows
            .iter()
            .map(|row| row.find('│').expect("every row carries its separator"))
            .collect();
        assert_eq!(
            pipes,
            vec![pipes[0]; 3],
            "the pipe sits at a different x on each row: {rows:?}"
        );
        // The first column is as wide as its widest cell: `much longer` is 11 cells.
        assert_eq!(rows[0].find('│'), Some(12), "{rows:?}");
        // The last column is not padded after its text: nothing is right of it to line up with,
        // and a row of trailing spaces is noise in a copy and a diff.
        assert!(rows[0].ends_with("why"), "{rows:?}");
        assert!(rows[2].ends_with(" x"), "{rows:?}");
        assert!(
            rows.iter().all(|r| r.trim_end() == *r),
            "no trailing spaces: {rows:?}"
        );

        // `:--` / `--:` / `:-:` are the alignment, spent on the padding: two columns two cells
        // wide, so the pad is real and which side it lands on says which alignment it came from.
        let aligned = strip(&render_at(
            "| h | t |\n|:-:|--:|\n| a | 1 |\n| bb | 22 |",
            80,
        ));
        let rows: Vec<&str> = aligned.split('\n').collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(
            rows[0], "h  │  t",
            "centre splits the pad, right puts it before"
        );
        assert_eq!(rows[1], "a  │  1", "{rows:?}");
        assert_eq!(rows[2], "bb │ 22", "{rows:?}");
        // The pipe lands at the same cell on all three, which is the alignment being shared.
        let pipes: Vec<usize> = rows.iter().map(|r| r.find('│').unwrap()).collect();
        assert_eq!(pipes, vec![3; 3], "{rows:?}");

        // A table with no width — `render`, a pipe, a `--plain` run — stays exactly the row the
        // parse wrote: padding a file to 80 columns is noise, and guessing a width is a lie.
        assert_eq!(strip(&render("| a | b |\n|---|---|")), "a │ b");

        // A table wider than the room is not padded at all: padding past the width would make the
        // terminal re-wrap it at an arbitrary point.
        let narrow = strip(&render_at(table, 10));
        assert!(!narrow.contains("  │"), "{narrow:?}");
    }

    /// `#2746`: a table's rows are drawn when the table ends — a row cannot be padded before its
    /// neighbour has been seen, because the column width belongs to the whole table.
    #[test]
    fn a_table_is_held_until_the_table_ends_and_then_drawn_whole() {
        let mut r = Renderer::with_width(80);
        assert!(
            r.line("| a | b |").is_empty(),
            "a held candidate draws nothing"
        );
        assert!(
            r.line("|---|---|").is_empty(),
            "the head row is settled, but the table is not over"
        );
        assert!(
            r.line("| 1 | 2 |").is_empty(),
            "a row that may still have a neighbour under it cannot be padded yet"
        );
        // The line that is not a row ends the table, and the whole thing comes out at once.
        let out: Vec<String> = r.line("after").iter().map(|l| strip(l)).collect();
        assert_eq!(out, vec!["a │ b", "1 │ 2", "after"], "{out:?}");

        // The reply ending mid-table draws the rows it had — a table that is the last thing in an
        // answer is not withheld for a neighbour that never comes.
        let mut r = Renderer::with_width(80);
        r.line("| a | b |");
        r.line("|---|---|");
        r.line("| 1 | 2 |");
        let out: Vec<String> = r.flush().into_iter().map(|l| strip(&l)).collect();
        assert_eq!(out, vec!["a │ b", "1 │ 2"], "{out:?}");

        // And the padding is real there too: the body row's pipe lines up with the head's.
        let mut r = Renderer::with_width(80);
        r.line("| head | h |");
        r.line("|---|---|");
        r.line("| a much longer cell | h |");
        let out: Vec<String> = r.flush().into_iter().map(|l| strip(&l)).collect();
        let pipes: Vec<usize> = out
            .iter()
            .map(|row| row.find('│').expect("every row carries its separator"))
            .collect();
        assert_eq!(pipes, vec![19, 19], "{out:?}");
    }

    #[test]
    fn multibyte_text_does_not_panic() {
        assert_eq!(strip(&render("## Ünïcode **日本語**")), "Ünïcode 日本語");
        assert_eq!(
            strip(&render("日本語 *éé* — [é](http://é)")),
            "日本語 éé — é (http://é)"
        );
        assert_eq!(strip(&render("```é\n日本\n```")), "┌ é\n│ 日本\n└");
    }

    /// `#3053`: the plain renderer paints prose in ANSI 16-colour slots while the pane paints the
    /// same spans from `eclipse_core::palette` — two surfaces, two palettes, which the issue read
    /// as a divergence. It is deliberate (documented on `code_of`) and this pins the mapping, so a
    /// later edit cannot change one side and leave the other behind.
    ///
    /// The token colours are *not* a divergence: both read `palette::CODE_*`, and the assertion
    /// below says so.
    #[test]
    fn prose_colours_are_the_documented_16_colour_fallback() {
        // Prose: 16-colour slots, the terminal theme decides what they look like.
        assert_eq!(code_of(Kind::Code), "33", "code in prose is ANSI yellow");
        assert_eq!(code_of(Kind::Link), "4;34", "a link is underlined blue");
        assert_eq!(code_of(Kind::Bullet), "36", "a bullet is cyan");
        assert_eq!(code_of(Kind::Url), "2", "a bare url is dim");
        assert_eq!(code_of(Kind::Image), "2", "an image reference is dim");
        assert_eq!(code_of(Kind::Bar), "2", "the code-block bar is dim");

        // Tokens: the shared palette, truecolour — the same numbers the pane is handed.
        for (kind, want) in [
            (Kind::Keyword, palette::CODE_KEYWORD),
            (Kind::Str, palette::CODE_STRING),
            (Kind::Comment, palette::CODE_COMMENT),
            (Kind::Number, palette::CODE_NUMBER),
            (Kind::Func, palette::CODE_FUNC),
            (Kind::Type, palette::CODE_TYPE),
        ] {
            assert_eq!(
                code_of(kind),
                rgb(want),
                "{kind:?} is not the shared palette's colour"
            );
        }
        // No prose span may carry a truecolour code: that is the invariant the doc comment states.
        for kind in [
            Kind::Code,
            Kind::Link,
            Kind::Url,
            Kind::Image,
            Kind::Bullet,
            Kind::Bar,
        ] {
            assert!(
                !code_of(kind).starts_with("38;2;"),
                "{kind:?} left the 16-colour fallback: {}",
                code_of(kind)
            );
        }

        // And the heading levels keep their own table, in the same spirit.
        for level in 1..=4 {
            let out = render(&format!("{} H", "#".repeat(level)));
            assert!(
                out.contains("\x1b["),
                "a heading of level {level} lost its style: {out:?}"
            );
        }
    }
}
