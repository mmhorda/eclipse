//! A small, line-oriented markdown-to-ANSI renderer for assistant replies.
//!
//! This is **approximate**, not a full markdown renderer. It handles, per line:
//!
//! - `#` .. `####` headers (5 or more `#` are left as text),
//! - fenced code blocks (``` or ~~~), drawn in a single colour without highlighting,
//! - `-`, `*`, `+` bullet lists (shown as `•`, indentation kept),
//! - `>` blockquotes (a dim bar per level),
//! - inline `**bold**`, `*italic*`, `` `code` `` and `[text](url)` (shown as
//!   `text (url)`; images as `[image: alt] (url)`).
//!
//! Not supported: tables, strikethrough, horizontal rules, `_underscore_` emphasis,
//! numbered-list reformatting (they pass through as written), nested block structure
//! such as a list inside a quote, reference-style links, HTML, and any span that crosses
//! a line break (each line is rendered on its own so output can stream line by line).
//!
//! The renderer always emits ANSI. Callers decide whether to use it: the CLI only does so
//! when stdout is a terminal and `NO_COLOR` is unset. Input must already have its
//! control characters escaped (see `ui::sanitize`), so model text cannot inject escapes.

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

/// Position of the first run of exactly `n` backticks at or after `from`.
fn find_backtick_run(chars: &[char], from: usize, n: usize) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '`' {
            let start = i;
            while i < chars.len() && chars[i] == '`' {
                i += 1;
            }
            if i - start == n {
                return Some(start);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// `[text](url)` starting at `chars[i] == '['`: returns (text, url, index after `)`).
fn parse_link(chars: &[char], i: usize) -> Option<(String, String, usize)> {
    let mut depth = 0usize;
    let mut close = None;
    for (j, &c) in chars.iter().enumerate().skip(i) {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(j);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut end = None;
    for (j, &c) in chars.iter().enumerate().skip(close + 1) {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(j);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end?;
    let url: String = chars[close + 2..end].iter().collect();
    if url.is_empty() || url.chars().any(char::is_whitespace) {
        return None;
    }
    Some((chars[i + 1..close].iter().collect(), url, end + 1))
}

fn inline(s: &str, base: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '`' => {
                let n = chars[i..].iter().take_while(|&&c| c == '`').count();
                if let Some(end) = find_backtick_run(&chars, i + n, n) {
                    let code: String = chars[i + n..end].iter().collect();
                    out.push_str(&wrap("33", code.trim_matches(' '), base));
                    i = end + n;
                    continue;
                }
                out.push_str(&"`".repeat(n));
                i += n;
                continue;
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                let start = i + 2;
                let closing = (start + 1..chars.len().saturating_sub(1)).find(|&j| {
                    chars[j] == '*' && chars[j + 1] == '*' && !chars[j - 1].is_whitespace()
                });
                if let Some(j) = closing.filter(|_| {
                    chars
                        .get(start)
                        .is_some_and(|c| !c.is_whitespace() && *c != '*')
                }) {
                    let inner: String = chars[start..j].iter().collect();
                    let code = join_codes(base, "1");
                    out.push_str(&wrap("1", &inline(&inner, &code), base));
                    i = j + 2;
                    continue;
                }
            }
            '*' => {
                let start = i + 1;
                let closing = (start + 1..chars.len()).find(|&j| {
                    chars[j] == '*'
                        && chars.get(j + 1) != Some(&'*')
                        && chars[j - 1] != '*'
                        && !chars[j - 1].is_whitespace()
                });
                if let Some(j) = closing.filter(|_| {
                    chars
                        .get(start)
                        .is_some_and(|c| !c.is_whitespace() && *c != '*')
                }) {
                    let inner: String = chars[start..j].iter().collect();
                    let code = join_codes(base, "3");
                    out.push_str(&wrap("3", &inline(&inner, &code), base));
                    i = j + 1;
                    continue;
                }
            }
            '[' | '!' => {
                let is_image = c == '!';
                let open = if is_image { i + 1 } else { i };
                if chars.get(open) == Some(&'[') {
                    if let Some((text, url, next)) = parse_link(&chars, open) {
                        let shown = if is_image {
                            wrap("2", &format!("[image: {text}]"), base)
                        } else {
                            let code = join_codes(base, "4;34");
                            wrap("4;34", &inline(&text, &code), base)
                        };
                        out.push_str(&shown);
                        out.push_str(&wrap("2", &format!(" ({url})"), base));
                        i = next;
                        continue;
                    }
                }
            }
            _ => {}
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Fence state carried between lines. Create one per reply and feed it every line in
/// order; call [`reset`](Self::reset) (or make a new one) between replies.
#[derive(Default)]
pub struct Renderer {
    /// Inside a fenced code block opened with this character, this many times.
    fence: Option<(char, usize)>,
}

impl Renderer {
    pub fn reset(&mut self) {
        self.fence = None;
    }

    /// Render one line (without its newline) to an ANSI string.
    pub fn line(&mut self, line: &str) -> String {
        let trimmed = line.trim_start();
        if let Some((ch, len)) = self.fence {
            let run = trimmed.chars().take_while(|&c| c == ch).count();
            if run >= len && trimmed[run * ch.len_utf8()..].trim().is_empty() {
                self.fence = None;
                return wrap("2", line, "");
            }
            return if line.is_empty() {
                String::new()
            } else {
                wrap("33", line, "")
            };
        }
        if let Some(open) = fence_open(trimmed) {
            self.fence = Some(open);
            return wrap("2", line, "");
        }
        if let Some(h) = header(line) {
            return h;
        }
        if trimmed.starts_with('>') {
            let mut depth = 0;
            let mut body = trimmed;
            while let Some(rest) = body.strip_prefix('>') {
                depth += 1;
                body = rest.strip_prefix(' ').unwrap_or(rest);
            }
            return format!("{}{}", wrap("2", &"│ ".repeat(depth), ""), inline(body, ""));
        }
        let indent = &line[..line.len() - trimmed.len()];
        if let Some(item) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|m| trimmed.strip_prefix(m))
        {
            return format!("{indent}{} {}", wrap("36", "•", ""), inline(item, ""));
        }
        inline(line, "")
    }
}

fn fence_open(trimmed: &str) -> Option<(char, usize)> {
    let ch = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    let info = &trimmed[len..];
    // "```code```" on one line is inline code, not a fence.
    (len >= 3 && !(ch == '`' && info.contains('`'))).then_some((ch, len))
}

fn header(line: &str) -> Option<String> {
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
    let code = match level {
        1 => "1;4;36",
        2 => "1;36",
        3 => "1;34",
        _ => "1",
    };
    Some(wrap(code, text, ""))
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
    fn code_fences_are_literal_until_closed() {
        let text = "```rust\nlet x = **1**;\n\n# not a header\n```\n**after**";
        let lines: Vec<String> = render(text).split('\n').map(String::from).collect();
        assert_eq!(strip(&lines[0]), "```rust");
        assert_eq!(lines[1], "\x1b[33mlet x = **1**;\x1b[0m");
        assert_eq!(lines[2], "", "blank lines in a fence stay empty");
        assert_eq!(lines[3], "\x1b[33m# not a header\x1b[0m");
        assert_eq!(strip(&lines[4]), "```");
        assert_eq!(lines[5], "\x1b[1mafter\x1b[0m");
    }

    #[test]
    fn fence_needs_a_matching_closer_and_one_line_triple_ticks_are_inline() {
        let mut r = Renderer::default();
        r.line("````");
        assert_eq!(strip(&r.line("```")), "```", "shorter run does not close");
        assert!(
            r.line("*x*").starts_with("\x1b[33m"),
            "still inside the fence"
        );
        r.line("````");
        assert!(r.line("*x*").starts_with("\x1b[3m"));
        assert_eq!(strip(&render("```code``` here")), "code here");
        r.reset();
        r.line("~~~");
        assert!(r.line("**x**").starts_with("\x1b[33m"));
    }

    #[test]
    fn tables_and_strikethrough_pass_through_untouched() {
        assert_eq!(render("| a | b |\n|---|---|"), "| a | b |\n|---|---|");
        assert_eq!(render("~~gone~~"), "~~gone~~");
    }

    #[test]
    fn multibyte_text_does_not_panic() {
        assert_eq!(
            strip(&render("## Ünïcode **日本語**")),
            "Ünïcode **日本語**"
        );
        assert_eq!(
            strip(&render("日本語 *éé* — [é](http://é)")),
            "日本語 éé — é (http://é)"
        );
        assert_eq!(strip(&render("```é\n日本\n```")), "```é\n日本\n```");
    }
}
