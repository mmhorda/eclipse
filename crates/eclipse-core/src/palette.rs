//! The colours, in one place.
//!
//! Two surfaces draw this program: the full-screen interface, in terminal colours, and the
//! dashboard, in CSS. They had drifted — the terminal was amber and the page was blue — because
//! each kept its own list of numbers. The list is here now, and both of them read it: the interface
//! builds its `ratatui::style::Color` from these triples, and the dashboard is handed them as CSS
//! custom properties when the page is rendered. Nothing else may spell a brand colour out.
//!
//! These are RGB triples rather than either surface's own type so that this crate stays free of
//! both ratatui and CSS; the conversion belongs to whichever side is drawing.
//!
//! The surfaces are the dashboard's, not the terminal's: a terminal's background is the user's
//! choice, and the interface draws on whatever it finds.

/// The one accent: a warm amber. Everything the reader is meant to look at first.
pub const ACCENT: (u8, u8, u8) = (214, 137, 58);
/// The two ends of the wordmark's gradient, cream at the top of the letters and amber at the foot.
pub const WORDMARK_TOP: (u8, u8, u8) = (255, 231, 200);
pub const WORDMARK_FOOT: (u8, u8, u8) = (232, 147, 64);
/// What the person at the keyboard typed.
pub const USER: (u8, u8, u8) = (126, 176, 199);
/// A call that worked, a call that broke, a call that needs a decision.
pub const OK: (u8, u8, u8) = (126, 170, 126);
pub const BAD: (u8, u8, u8) = (198, 96, 96);
pub const WARN: (u8, u8, u8) = (214, 176, 90);
/// Secondary text, and the faintest rules and borders — the terminal's, which are drawn against
/// whatever background the user chose, so they are not held to our surfaces' contrast floor.
pub const DIM: (u8, u8, u8) = (128, 128, 128);
pub const FAINT: (u8, u8, u8) = (96, 96, 96);
/// The page's own two greys: secondary text, and the hairlines that carry meaning (a fold's spine,
/// a block's edge). They are warmer and lighter than the terminal's pair because they have a known
/// background to be legible against — 5.97:1 and 3.54:1 on the page.
pub const MUTED: (u8, u8, u8) = (150, 146, 140);
pub const RULE: (u8, u8, u8) = (112, 108, 102);
/// The page's body text.
pub const FG: (u8, u8, u8) = (230, 233, 238);

/// The six token colours a fenced code block is drawn in (`#901`). They live here for the same
/// reason the rest do: the terminal's truecolour codes and the page's CSS are built from one
/// list, so a keyword cannot be violet in the browser and amber in the terminal. All six clear
/// 3:1 against the page, and none of them is a decoration — a token we cannot classify is drawn
/// in the block's own colour, never in one of these.
pub const CODE_KEYWORD: (u8, u8, u8) = (198, 146, 214);
pub const CODE_STRING: (u8, u8, u8) = (154, 191, 134);
pub const CODE_COMMENT: (u8, u8, u8) = (124, 132, 120);
pub const CODE_NUMBER: (u8, u8, u8) = (222, 176, 112);
/// A function's name, and the type a capitalised identifier names — the same blue the person at
/// the keyboard types in, because both are "a name someone chose".
pub const CODE_FUNC: (u8, u8, u8) = (126, 176, 199);
pub const CODE_TYPE: (u8, u8, u8) = (222, 200, 160);

/// The pane's one colour per kind of file (`#1350`).
///
/// A name in a listing is scanned before it is read. Drawn entirely in `--fg`, twelve entries make
/// a person parse every row to find the one they want; a directory of voice notes and a directory
/// of renders looked identical. Five kinds get a colour and **everything else keeps `--fg`**,
/// because a colour per extension is confetti and a colour that means nothing is worse than none.
///
/// These are read as a set: each clears 3:1 on the page and on a panel, no two are the same, and
/// none is the body colour — a name whose kind nobody classifies has to look unremarkable rather
/// than like a sixth kind. They sit in the palette's own temperature on purpose: a kind colour is
/// part of this product, not a sticker on it.
pub const KIND_DIR: (u8, u8, u8) = (150, 176, 196);
pub const KIND_IMAGE: (u8, u8, u8) = (198, 150, 210);
pub const KIND_AUDIO: (u8, u8, u8) = (216, 174, 100);
pub const KIND_VIDEO: (u8, u8, u8) = (206, 132, 132);
pub const KIND_CODE: (u8, u8, u8) = (145, 188, 150);

/// The dashboard's surfaces: the page, a raised block, a hairline, and the row under the pointer.
pub const BG: (u8, u8, u8) = (17, 20, 24);
pub const PANEL: (u8, u8, u8) = (26, 31, 38);
pub const LINE: (u8, u8, u8) = (42, 49, 59);
pub const HOVER: (u8, u8, u8) = (34, 42, 52);
/// Text drawn *on* an accent fill, where the accent is the background.
pub const INK: (u8, u8, u8) = (4, 16, 31);

/// WCAG relative luminance of one colour, 0 (black) to 1 (white).
pub fn luminance((r, g, b): (u8, u8, u8)) -> f64 {
    fn channel(value: u8) -> f64 {
        let c = f64::from(value) / 255.0;
        if c <= 0.039_28 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// WCAG contrast between two colours, 1.0 (identical) to 21.0 (black on white).
pub fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (lighter, darker) = if la > lb { (la, lb) } else { (lb, la) };
    (lighter + 0.05) / (darker + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The palette has to be readable, not just consistent. 4.5:1 for body text and 3:1 for large
    /// text and for the borders and marks that carry meaning is the floor; if a colour fails, the
    /// *surface* moves, never the brand.
    #[test]
    fn the_page_is_readable_at_aa() {
        let body = contrast(FG, BG);
        assert!(body >= 4.5, "body text on the page: {body:.2}:1");
        let muted = contrast(MUTED, BG);
        assert!(muted >= 4.5, "secondary text on the page: {muted:.2}:1");
        let muted_on_panel = contrast(MUTED, PANEL);
        assert!(
            muted_on_panel >= 4.5,
            "secondary text on a panel: {muted_on_panel:.2}:1"
        );
        let rule = contrast(RULE, BG);
        assert!(rule >= 3.0, "a hairline on the page: {rule:.2}:1");
        let accent = contrast(ACCENT, BG);
        assert!(accent >= 3.0, "the accent on the page: {accent:.2}:1");
        let accent_on_panel = contrast(ACCENT, PANEL);
        assert!(
            accent_on_panel >= 3.0,
            "the accent on a panel: {accent_on_panel:.2}:1"
        );
        let ok = contrast(OK, BG);
        assert!(ok >= 3.0, "the ok mark on the page: {ok:.2}:1");
        let bad = contrast(BAD, BG);
        assert!(bad >= 3.0, "the failed mark on the page: {bad:.2}:1");
        let warn = contrast(WARN, BG);
        assert!(warn >= 3.0, "the warning mark on the page: {warn:.2}:1");
        // Text on an accent fill is the one pairing where the accent is the background.
        let ink = contrast(INK, ACCENT);
        assert!(ink >= 4.5, "text on an accent button: {ink:.2}:1");
    }

    /// A code block's colours are read as a set: each has to clear the 3:1 mark floor on the page,
    /// and no two may be the same colour, or a keyword and a string would be one thing.
    #[test]
    fn the_code_tokens_are_readable_and_distinct() {
        let tokens = [
            ("keyword", CODE_KEYWORD),
            ("string", CODE_STRING),
            ("comment", CODE_COMMENT),
            ("number", CODE_NUMBER),
            ("func", CODE_FUNC),
            ("type", CODE_TYPE),
        ];
        for (name, colour) in tokens {
            let on_page = contrast(colour, BG);
            assert!(on_page >= 3.0, "{name} on the page: {on_page:.2}:1");
            let on_panel = contrast(colour, PANEL);
            assert!(on_panel >= 3.0, "{name} on a panel: {on_panel:.2}:1");
        }
        for i in 0..tokens.len() {
            for j in i + 1..tokens.len() {
                assert_ne!(
                    tokens[i].1, tokens[j].1,
                    "{} and {} are the same colour",
                    tokens[i].0, tokens[j].0
                );
            }
        }
    }

    /// `#1350`: the pane's kind colours are read as a set. Each has to clear the 3:1 mark floor on
    /// the page and on a panel, no two may be one colour, and none may be the body colour — the
    /// unknown kind is drawn in `--fg`, so a kind colour that reached `FG` would make "we do not
    /// know" look like a kind of its own.
    #[test]
    fn the_file_kinds_are_readable_and_distinct() {
        let kinds = [
            ("dir", KIND_DIR),
            ("image", KIND_IMAGE),
            ("audio", KIND_AUDIO),
            ("video", KIND_VIDEO),
            ("code", KIND_CODE),
        ];
        for (name, colour) in kinds {
            let on_page = contrast(colour, BG);
            assert!(on_page >= 3.0, "{name} on the page: {on_page:.2}:1");
            let on_panel = contrast(colour, PANEL);
            assert!(on_panel >= 3.0, "{name} on a panel: {on_panel:.2}:1");
            assert_ne!(
                colour, FG,
                "{name} is the body colour, and the body colour is what an unknown kind wears"
            );
        }
        for i in 0..kinds.len() {
            for j in i + 1..kinds.len() {
                assert_ne!(
                    kinds[i].1, kinds[j].1,
                    "{} and {} are the same colour",
                    kinds[i].0, kinds[j].0
                );
            }
        }
    }

    /// The accent is the colour the terminal draws; a second amber somewhere else is how the two
    /// surfaces drifted apart the first time.
    #[test]
    fn the_accent_is_the_warm_one_and_stays_warm() {
        let (r, g, b) = ACCENT;
        assert!(r > g && g > b, "amber, not a tint of blue: {ACCENT:?}");
        assert!(
            f64::from(r) - f64::from(b) > 100.0,
            "enough of a difference to read as amber: {ACCENT:?}"
        );
    }
}
