//! The Eclipse mark, drawn in braille dots.
//!
//! Every cell of the pane is a braille character, which is a 2x4 grid of dots drawn as one glyph in
//! the foreground colour. Dots are square in a normal 8x16 cell font, so the grid is uniform, and
//! because a braille character is a *glyph* rather than a shaded block, nothing here needs a
//! background colour: the terminal's own shows through the holes. That is the whole reason for the
//! change — the half-block version painted the near-black the mark was composed against, so on any
//! terminal whose background was a different dark, the mark carried a visible tile round its edge.
//!
//! The mark is the master's shape reduced honestly: a rim of light and the disc it encloses. The
//! disc is the mark's dark centre, so on a terminal it is simply left as dots that are not drawn;
//! what is drawn is the rim, and the light on it runs from a bright amber at the upper left to a
//! deeper one opposite, the way the master's corona is lit from one side.
//!
//! Two numbers are deliberately not the masters': the rim is thicker, because 9 units of 512 is
//! under a dot at this pitch and the line would break into beads, and the light never reaches
//! white or black — a white flare disappears on a light terminal and a deep one on a dark one, and
//! either way the rim comes out as an arc of dots with a gap in it.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;

/// Cells across the mark.
///
/// Fourteen: half what it was. At 28 the ring was the tallest thing the pane drew and the
/// seven-letter wordmark read as a caption hung under a logo. Halved, mark and name are one
/// lockup of the same height band — and the splash now needs 64 columns instead of 78, so a
/// pane that used to fall back to the text layout gets the picture.
///
/// The dot grid stays square: 14 cells of two dots across, 7 rows of four dots down, 28 dots
/// either way.
pub const MARK_COLS: usize = 14;
/// Cells down the mark. Each cell is 2x4 dots, and a normal 8x16 font makes those dots square, so
/// this is a square mark in cells of half the width.
pub const MARK_ROWS: usize = 7;

/// The master's geometry, in its 512-unit box (`assets/logo/build_logo.py`).
const RING_R: f32 = 151.5;
const RING_W: f32 = 9.0;

/// Both ends of the rim's light. Bright enough to read on a dark terminal, deep enough to read on a
/// light one: a rim that fades to either extreme stops being a ring on the background it matches.
const RIM_BRIGHT: [f32; 3] = [0xFF as f32, 0xC0 as f32, 0x74 as f32];
const RIM_DEEP: [f32; 3] = [0xC2 as f32, 0x56 as f32, 0x0F as f32];

/// The dot a braille character adds for each position in its 2x4 grid.
const BITS: [[u16; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];

fn colour(rgb: [f32; 3]) -> Color {
    Color::Rgb(
        rgb[0].clamp(0.0, 255.0).round() as u8,
        rgb[1].clamp(0.0, 255.0).round() as u8,
        rgb[2].clamp(0.0, 255.0).round() as u8,
    )
}

/// The rim's colour at `t`, where 0 is the lit side and 1 the far side.
fn rim_colour(t: f32) -> Color {
    let t = t.clamp(0.0, 1.0).powf(0.9);
    colour([
        RIM_BRIGHT[0] + (RIM_DEEP[0] - RIM_BRIGHT[0]) * t,
        RIM_BRIGHT[1] + (RIM_DEEP[1] - RIM_BRIGHT[1]) * t,
        RIM_BRIGHT[2] + (RIM_DEEP[2] - RIM_BRIGHT[2]) * t,
    ])
}

fn build() -> Vec<Line<'static>> {
    let (dot_w, _dot_h) = (MARK_COLS * 2, MARK_ROWS * 4);
    let centre = (dot_w as f32 - 1.0) / 2.0;
    // Dots per 512-unit of the master, chosen so the rim's outer edge lands on the edge of the
    // grid: the corona that fills the master's box is not drawn here, so scaling to it would put
    // the rim in the middle of the cells and leave the mark smaller than the space it was given.
    let scale = (centre - 0.5) / (RING_R + RING_W / 2.0);
    let ring = RING_R * scale;
    // The master's rim is a fortieth of the diameter, which is under one dot at this pitch: drawn
    // at that width the ring comes out as beads with gaps between them. So it is thickened until
    // it is a line — a band of two dots, which at the halved size is the same band held together
    // across half the pitch it used to cover.
    let half = 1.0;

    (0..MARK_ROWS)
        .map(|row| {
            let spans: Vec<Span<'static>> = (0..MARK_COLS)
                .map(|col| {
                    let mut bits = 0u16;
                    for (y, row_bits) in BITS.iter().enumerate() {
                        for (x, bit) in row_bits.iter().enumerate() {
                            let dx = (col * 2 + x) as f32 - centre;
                            let dy = (row * 4 + y) as f32 - centre;
                            if (((dx * dx + dy * dy).sqrt()) - ring).abs() <= half {
                                bits |= bit;
                            }
                        }
                    }
                    if bits == 0 {
                        return Span::raw(" ");
                    }
                    // The light is on one side: brightest where the corona's flare is, deepest
                    // opposite it, taken at the cell rather than the dot so a cell's dots agree.
                    let dx = (col * 2) as f32 + 0.5 - centre;
                    let dy = (row * 4) as f32 + 1.5 - centre;
                    let t = (1.0 - (dy.atan2(dx) + 2.3).cos()) / 2.0;
                    let glyph = char::from_u32(0x2800 + u32::from(bits)).unwrap_or(' ');
                    Span::styled(glyph.to_string(), Style::default().fg(rim_colour(t)))
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

/// The mark, built once: a static picture does not need re-deriving every frame.
pub fn mark() -> &'static [Line<'static>] {
    static MARK: OnceLock<Vec<Line<'static>>> = OnceLock::new();
    MARK.get_or_init(build)
}

/// The wordmark's colour per row: warm white at the top falling to amber at the foot, so the
/// letters catch the same light as the ring above them rather than sitting flat beside it.
pub fn wordmark_row_colour(row: usize, rows: usize) -> Color {
    const HEAD: [f32; 3] = [0xFF as f32, 0xE7 as f32, 0xC8 as f32];
    const FOOT: [f32; 3] = [0xE8 as f32, 0x93 as f32, 0x40 as f32];
    let t = if rows <= 1 {
        0.0
    } else {
        row as f32 / (rows - 1) as f32
    };
    colour([
        HEAD[0] + (FOOT[0] - HEAD[0]) * t,
        HEAD[1] + (FOOT[1] - HEAD[1]) * t,
        HEAD[2] + (FOOT[2] - HEAD[2]) * t,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered() -> String {
        mark()
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn inked() -> Vec<&'static Span<'static>> {
        mark()
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.content != " ")
            .collect()
    }

    #[test]
    fn the_mark_is_a_grid_of_braille_cells() {
        assert_eq!(mark().len(), MARK_ROWS);
        for line in mark() {
            assert_eq!(line.spans.len(), MARK_COLS, "every row is the full width");
            for span in &line.spans {
                let text = span.content.as_ref();
                assert_eq!(text.chars().count(), 1, "one cell, one character");
                let c = text.chars().next().unwrap();
                assert!(
                    c == ' ' || ('\u{2800}'..='\u{28FF}').contains(&c),
                    "a dot grid or nothing: {c:?}"
                );
            }
        }
    }

    /// The whole reason the mark is dots: a braille character is a foreground glyph, so there is no
    /// background to paint and therefore no tile carried onto a terminal of another colour.
    #[test]
    fn nothing_in_the_mark_paints_a_background() {
        for span in mark().iter().flat_map(|l| l.spans.iter()) {
            assert_eq!(span.style.bg, None, "no cell has a background: {:?}", span);
        }
    }

    /// The disc is the mark's dark centre, and on a terminal the dark centre is the background
    /// showing through: the middle of the mark draws nothing at all.
    #[test]
    fn the_disc_is_a_hole_and_the_corners_are_empty() {
        let middle = &mark()[MARK_ROWS / 2].spans[MARK_COLS / 2];
        assert_eq!(middle.content, " ", "the disc is not drawn");
        for line in [&mark()[0], &mark()[MARK_ROWS - 1]] {
            for span in [&line.spans[0], &line.spans[MARK_COLS - 1]] {
                assert_eq!(span.content, " ", "the corner is outside the rim");
            }
        }
        assert!(!inked().is_empty(), "and the rim between them is drawn");
    }

    /// A rim that runs to white disappears on a light terminal, one that runs to black disappears on
    /// a dark one, and either way the ring comes out as an arc with a gap in it. So both ends of the
    /// sweep stay amber — which is the property that makes this work on any background.
    #[test]
    fn the_rim_stays_amber_all_the_way_round() {
        for span in inked() {
            let (r, g, b) = match span.style.fg {
                Some(Color::Rgb(r, g, b)) => (r, g, b),
                other => panic!("expected an rgb foreground, got {other:?}"),
            };
            assert!(r > g && g > b, "warm, not grey: {:?}", (r, g, b));
            let sum = u16::from(r) + u16::from(g) + u16::from(b);
            assert!(
                (250..=620).contains(&sum),
                "never near-black and never near-white: {:?}",
                (r, g, b)
            );
        }
    }

    #[test]
    fn the_middle_row_of_the_rim_is_drawn() {
        let text = rendered();
        assert_eq!(text.lines().count(), MARK_ROWS);
        let middle = text.lines().nth(MARK_ROWS / 2).unwrap();
        assert_eq!(middle.chars().count(), MARK_COLS);
        assert!(
            middle.chars().any(|c| c != ' '),
            "the rim crosses the middle row: {middle:?}"
        );
    }

    #[test]
    fn the_wordmark_falls_from_warm_white_to_amber() {
        let head = wordmark_row_colour(0, 5);
        let foot = wordmark_row_colour(4, 5);
        assert_ne!(head, foot);
        match (head, foot) {
            (Color::Rgb(hr, _, _), Color::Rgb(fr, _, _)) => {
                assert!(hr > fr, "the head is the brighter row: {hr} vs {fr}")
            }
            other => panic!("expected rgb colours, got {other:?}"),
        }
        assert_eq!(wordmark_row_colour(0, 1), head, "one row is the head");
    }
}
