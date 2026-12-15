//! Big pastes, and the one rule about what "big" means.
//!
//! A person pasting three hundred lines into a composer did not ask for three hundred lines in the
//! composer: they asked for the text to go *somewhere* the agent can read it. So a large paste is
//! held aside and the line carries a chip instead — `[Pasted #1: 12 line(s), 4210 chars]` — and the
//! text goes back in on submit. The model never sees a chip.
//!
//! The rule lives here rather than in either surface because two surfaces disagreeing about what
//! counts as big is a bug waiting to be filed: the terminal's composer and the dashboard's both
//! read [`PASTE_INLINE_LIMIT`], and the dashboard's is rendered into the page from this constant.

/// A paste that fits on one line and is no longer than this stays inline: a path, a model name, a
/// sentence quoted from a page. Anything longer, or with a newline in it, becomes a chip.
pub const PASTE_INLINE_LIMIT: usize = 160;

/// One held-back paste: the chip that stands in for it, and the text itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paste {
    pub chip: String,
    pub text: String,
}

/// How many lines the text has. One trailing newline does not make it two lines — a copy from a
/// terminal almost always carries one, and "2 line(s)" for one line reads like a bug.
pub fn lines(text: &str) -> usize {
    text.trim_end_matches('\n').lines().count().max(1)
}

/// Whether this paste can go straight into the line it was dropped into.
pub fn fits_inline(text: &str) -> bool {
    lines(text) == 1 && text.chars().count() <= PASTE_INLINE_LIMIT
}

/// The chip that stands in for a paste, numbered from 1 the way the composer numbers them.
pub fn chip_for(text: &str, index: usize) -> String {
    format!(
        "[Pasted #{index}: {} line(s), {} chars]",
        lines(text),
        text.chars().count()
    )
}

/// The line with every chip it contains replaced by its text, left to right, once each.
///
/// `#[must_use]` on purpose: forgetting to call this sends a chip to the model, which reads as a
/// placeholder the user typed and answers about nothing.
#[must_use]
pub fn expand(line: &str, pastes: &[Paste]) -> String {
    // One left-to-right pass over `line` (`#1998`). Expanding paste by paste rewrote the string
    // that already held the earlier pastes' text, so a chip-shaped string inside one paste's body
    // was taken for the chip on the line and the real one was left for the model to read.
    let mut out = String::with_capacity(line.len());
    let mut at = 0;
    while at < line.len() {
        let next = pastes
            .iter()
            .filter(|paste| !paste.chip.is_empty())
            .filter_map(|paste| line[at..].find(&paste.chip).map(|off| (at + off, paste)))
            .min_by_key(|(start, _)| *start);
        match next {
            Some((start, paste)) => {
                out.push_str(&line[at..start]);
                out.push_str(&paste.text);
                at = start + paste.chip.len();
            }
            None => {
                out.push_str(&line[at..]);
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_short_line_stays_inline_and_everything_else_does_not() {
        assert!(fits_inline("~/src/eclipse"));
        assert!(
            fits_inline(&"x".repeat(PASTE_INLINE_LIMIT)),
            "the limit itself fits"
        );
        assert!(!fits_inline(&"x".repeat(PASTE_INLINE_LIMIT + 1)));
        assert!(
            !fits_inline("two\nlines"),
            "a newline is a paste, not a sentence"
        );
        // A tab is not a newline: a short tab-separated row is still one line, and it fits.
        assert!(fits_inline("with\ttab"));
        // A copy out of a terminal almost always carries a trailing newline; that is one line.
        assert!(
            fits_inline("one line\n"),
            "a trailing newline does not make it two"
        );
        assert!(!fits_inline("one\ntwo\n"), "but a real second line does");
    }

    #[test]
    fn a_chip_counts_what_it_stands_for() {
        let text = "a\nb\nc";
        assert_eq!(chip_for(text, 1), "[Pasted #1: 3 line(s), 5 chars]");
        assert_eq!(chip_for(text, 2), "[Pasted #2: 3 line(s), 5 chars]");
        assert_eq!(lines("single"), 1);
        assert_eq!(lines(""), 1, "an empty paste is still one line of nothing");
    }

    /// The property that matters: the model never sees a chip. Two pastes, out of order on the
    /// line, each replaced exactly once.
    #[test]
    fn expanding_puts_every_byte_back() {
        let big = "one\ntwo\nthree".repeat(40);
        let other = "second paste\nwith two lines";
        let pastes = vec![
            Paste {
                chip: chip_for(&big, 1),
                text: big.clone(),
            },
            Paste {
                chip: chip_for(other, 2),
                text: other.to_string(),
            },
        ];
        let line = format!("compare {} with {}", pastes[1].chip, pastes[0].chip);
        let out = expand(&line, &pastes);
        assert_eq!(out, format!("compare {other} with {big}"));
        assert!(
            !out.contains("[Pasted"),
            "nothing is left standing in for text"
        );
        // A paste whose chip was deleted from the line is simply not in the result.
        assert_eq!(expand("nothing here", &pastes), "nothing here");
    }

    /// `#1998`: text put back for a paste is text, never a chip to expand again. Expanding paste
    /// by paste ran `replacen` over the string that already held the first paste's body, so a body
    /// quoting the second chip consumed it and the real chip stayed on the line for the model.
    #[test]
    fn a_chip_inside_a_paste_body_stays_text() {
        let second = "second\nlines".to_string();
        let chip2 = chip_for(&second, 2);
        let first = format!("the docs say `{chip2}` verbatim\nand more");
        let pastes = vec![
            Paste {
                chip: chip_for(&first, 1),
                text: first.clone(),
            },
            Paste {
                chip: chip2,
                text: second.clone(),
            },
        ];
        let line = format!("{} {}", pastes[0].chip, pastes[1].chip);
        assert_eq!(expand(&line, &pastes), format!("{first} {second}"));
    }
}
