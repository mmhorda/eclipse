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
/// The prose codes are the ones this renderer has always used, so a reader's terminal does not
/// change under them; the token codes are truecolour, because a code block needs six colours that
/// a 16-colour terminal does not have and the page has to agree with them exactly.
fn code_of(kind: Kind) -> String {
    match kind {
        Kind::Plain => String::new(),
        Kind::Strong => "1".into(),
        Kind::Em => "3".into(),
        Kind::Code => "33".into(),
        Kind::Link => "4;34".into(),
        Kind::Image => "2".into(),
        Kind::Bullet => "36".into(),
        Kind::Bar => "2".into(),
        Kind::Keyword => rgb(palette::CODE_KEYWORD),
        Kind::Str => rgb(palette::CODE_STRING),
        Kind::Comment => rgb(palette::CODE_COMMENT),
        Kind::Number => rgb(palette::CODE_NUMBER),
        Kind::Func => rgb(palette::CODE_FUNC),
        Kind::Type => rgb(palette::CODE_TYPE),
    }
}

/// Paint one line's spans under an enclosing style.
fn paint(spans: &[md::Span], base: &str) -> String {
    let mut out = String::new();
    for span in spans {
        let code = code_of(span.kind);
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
        LineKind::Body => paint(&line.spans, ""),
    }
}

/// Fence state carried between lines. Create one per reply and feed it every line in
/// order; call [`reset`](Self::reset) (or make a new one) between replies.
#[derive(Default)]
pub struct Renderer {
    parser: Parser,
}

impl Renderer {
    pub fn reset(&mut self) {
        self.parser.reset();
    }

    /// Render one line (without its newline) to an ANSI string.
    pub fn line(&mut self, line: &str) -> String {
        render_line(&self.parser.line(line))
    }
}

/// Render a complete reply (lines separated by `\n`, no trailing newline added).
pub fn render(text: &str) -> String {
    let mut r = Renderer::default();
    text.split('\n')
        .map(|l| r.line(l))
        .collect::<Vec<_>>()
        .join("\n")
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
        // After the inner reset the outer bold is switched back on.
        assert!(render("**bold *both* bold**").contains("\x1b[3mboth\x1b[0m\x1b[1m bold"));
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

    #[test]
    fn fence_needs_a_matching_closer_and_one_line_triple_ticks_are_inline() {
        let mut r = Renderer::default();
        r.line("````");
        assert_eq!(strip(&r.line("```")), "│ ```", "shorter run does not close");
        assert!(!r.line("x = 1").is_empty(), "still inside the fence");
        assert_eq!(strip(&r.line("````")), "└", "four close four");
        assert!(r.line("*x*").starts_with("\x1b[3m"));
        assert_eq!(strip(&render("```code``` here")), "code here");
        r.reset();
        r.line("~~~");
        assert_eq!(strip(&r.line("x")), "│ x");
    }

    #[test]
    fn tables_and_strikethrough_pass_through_untouched() {
        assert_eq!(render("| a | b |\n|---|---|"), "| a | b |\n|---|---|");
        assert_eq!(render("~~gone~~"), "~~gone~~");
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
}
