//! The Eclipse mark, drawn in half-blocks.
//!
//! The pane cannot show a PNG, so the mark is composed from the same geometry as
//! `assets/logo/build_logo.py` straight into cells: one `▀` per cell, the upper half in the
//! foreground colour and the lower half in the background, which is how a terminal gets two
//! subpixels of vertical resolution. A `MARK_SUBPX`-square grid of subpixels therefore draws as
//! a square mark `MARK_COLS` wide and `MARK_ROWS` tall.
//!
//! Two numbers are deliberately not the masters': the ring is thicker and the disc is smaller
//! than in the 512-unit SVGs, for the same reason `optics()` tunes the small rasters — a
//! 9-unit ring is a third of a subpixel here and the white line would break into beads. The
//! size, and the numbers with it, were picked by eye against the master at 26, 32 and 36
//! subpixels, which is how the build script's were picked too.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;

/// Subpixels across the mark. Cells are square once the two-per-cell rule is applied.
///
/// 28 rather than a rounder 32 so the whole splash — mark, gutter, seven-letter wordmark — fits
/// inside eighty columns, which is what a default terminal or a tmux pane gives you. At 32 the
/// wordmark is pushed into its narrower fallback for the sake of four columns.
pub const MARK_SUBPX: usize = 28;
/// Cells across the mark.
pub const MARK_COLS: usize = MARK_SUBPX;
/// Cells down the mark: two subpixels per cell.
pub const MARK_ROWS: usize = MARK_SUBPX / 2;

/// The dark the mark is designed against (see `assets/logo/README.md`). Every cell of the
/// bounding box is painted with it, so the corona fades into the near-black it was composed
/// for rather than into whatever the terminal's background happens to be. Painting it is a
/// choice with a cost: on a terminal whose background is much lighter the mark sits on a
/// visible tile. The TUI's palette is a dark one, so the tile is the honest backdrop.
const BACKDROP: [f32; 3] = [0x0B as f32, 0x0E as f32, 0x1A as f32];
const DISC: [f32; 3] = [0x05 as f32, 0x06 as f32, 0x0D as f32];
const RING: [f32; 3] = [0xFF as f32, 0xF7 as f32, 0xE8 as f32];
/// Just outside the ring. Lighter than the master's `#FFB45E` because at this size the band is
/// a cell wide and a straight composite of the bloom colour reads as brown.
const WARM: [f32; 3] = [0xFF as f32, 0xB8 as f32, 0x60 as f32];
const AMBER: [f32; 3] = [0xFF as f32, 0x7A as f32, 0x1E as f32];
/// Furthest out: what the corona fades through before it is dark. Redder than [`AMBER`], because
/// light falls off wavelength-first and a band that fades to the same hue reads as a flat disc.
const DEEP: [f32; 3] = [0xC2 as f32, 0x4A as f32, 0x12 as f32];

/// Radii and widths, in subpixels, for a mark `n` subpixels across.
///
/// These follow the masters but are not the masters: `DISC_R`/`BOX` is 0.287 and the bloom
/// reaches 0.34, which is where 0.280 and 0.460 come from. What cannot survive the drop to 26
/// subpixels is the ring — 9 of 512 units is a third of a subpixel — so it is drawn about five
/// times too thick, and the disc is cut a little small to leave the corona somewhere to live.
struct Optics {
    disc: f32,
    ring: f32,
    edge: f32,
}

fn optics(n: f32) -> Optics {
    // The master is a thin white ring inside a broad amber corona: the ring is about a sixtieth
    // of the diameter and the light reaches a third of the way out again. The ring here is still
    // several times the master's width — below about a subpixel it breaks into beads — but the
    // *balance* is now the master's: the corona carries more of the picture than the rim does.
    Optics {
        disc: 0.295 * n,
        ring: 0.030 * n,
        edge: 0.500 * n,
    }
}

/// One side of a glow: brightest at `inner`, gone by `outer`, `power` setting how fast.
///
/// The corona is built from these rather than from annuli because an annulus has two edges,
/// and at this resolution its inner edge leaves a dark seam between the ring and the glow —
/// the corona then reads as two rings with a gap in between.
fn glow(d: f32, inner: f32, outer: f32, alpha: f32, power: f32) -> f32 {
    let t = ((outer - d) / (outer - inner)).clamp(0.0, 1.0);
    alpha * t.powf(power)
}

/// Source-over one layer.
fn over(rgb: &mut [f32; 3], colour: [f32; 3], alpha: f32) {
    let a = alpha.clamp(0.0, 1.0);
    for (channel, source) in rgb.iter_mut().zip(colour) {
        *channel = source * a + *channel * (1.0 - a);
    }
}

/// The colour of one subpixel of the mark, composited over [`BACKDROP`].
fn shade(n: f32, x: f32, y: f32) -> [f32; 3] {
    let o = optics(n);
    let centre = n / 2.0 - 0.5;
    let dx = x - centre;
    let dy = y - centre;
    let d = (dx * dx + dy * dy).sqrt();
    // A real corona is not even: a gentle brightening on one side reads as light, where a
    // perfectly uniform ring reads as a UI circle with a hole in it.
    let bright = 1.0 + 0.07 * (dy.atan2(dx) - 0.7).cos();

    let ring_out = o.disc + o.ring;
    // Both bands start just under the ring's outer edge, so there is no seam at the join.
    let inner = ring_out - 0.4;
    let mut rgb = BACKDROP;
    // Three layers, as in the master: a deep orange that reaches furthest, a saturated orange
    // over it, and a pale one hugging the rim. Two alone read as a flat brown band at this size.
    over(&mut rgb, DEEP, glow(d, inner, o.edge, 0.75 * bright, 2.6));
    over(
        &mut rgb,
        AMBER,
        glow(d, inner, o.edge * 0.92, 0.85 * bright, 1.9),
    );
    over(
        &mut rgb,
        WARM,
        glow(d, inner, o.edge * 0.78, 0.95 * bright, 1.3),
    );
    // Hard disc, half a subpixel of edge so the disc is not a jagged polygon.
    over(&mut rgb, DISC, ((o.disc - d) + 0.5).clamp(0.0, 1.0));
    // The ring goes on last, overlapping the disc's softened rim by a subpixel. Drawn before
    // it, or starting exactly at its edge, every cell that straddles the rim shows as grey —
    // half ring, half disc — and the corona reads as beads.
    let rising = ((d - (o.disc - 0.4)) / 0.35).clamp(0.0, 1.0);
    let falling = ((ring_out - d) / 0.45).clamp(0.0, 1.0);
    over(&mut rgb, RING, rising.min(falling));
    rgb
}

fn colour(rgb: [f32; 3]) -> Color {
    Color::Rgb(
        rgb[0].clamp(0.0, 255.0).round() as u8,
        rgb[1].clamp(0.0, 255.0).round() as u8,
        rgb[2].clamp(0.0, 255.0).round() as u8,
    )
}

/// Whether a composited subpixel is still, to the eye, the backdrop. The outer edge of the
/// corona fades to nothing, and painting that nothing is what leaves a visible tile on a
/// terminal whose background is not the mark's.
fn is_backdrop(rgb: [f32; 3]) -> bool {
    rgb.iter().zip(BACKDROP).all(|(c, b)| (c - b).abs() < 3.0)
}

fn build() -> Vec<Line<'static>> {
    let n = MARK_SUBPX as f32;
    (0..MARK_ROWS)
        .map(|row| {
            let spans: Vec<Span<'static>> = (0..MARK_COLS)
                .map(|col| {
                    let x = col as f32;
                    let top = shade(n, x, (2 * row) as f32);
                    let bottom = shade(n, x, (2 * row + 1) as f32);
                    // Corners and the far edge of the corona are the backdrop, and painting the
                    // backdrop is what puts a visible tile behind the mark on a terminal whose
                    // background is a different dark. Those cells are left alone instead, and
                    // where only one half has colour the glyph flips to `▄` so the colour can
                    // still be said without a background to say it against.
                    match (is_backdrop(top), is_backdrop(bottom)) {
                        (true, true) => Span::raw(" "),
                        (true, false) => Span::styled("▄", Style::default().fg(colour(bottom))),
                        (false, true) => Span::styled("▀", Style::default().fg(colour(top))),
                        (false, false) => {
                            Span::styled("▀", Style::default().fg(colour(top)).bg(colour(bottom)))
                        }
                    }
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

/// The mark, composited once: a static picture does not need re-deriving every frame.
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

    #[test]
    fn the_mark_is_a_square_of_cells_the_pane_can_place() {
        assert_eq!(mark().len(), MARK_ROWS);
        for line in mark() {
            assert_eq!(line.spans.len(), MARK_COLS);
            for span in &line.spans {
                assert!(
                    matches!(span.content.as_ref(), "\u{2580}" | "\u{2584}" | " "),
                    "half-blocks or nothing: {:?}",
                    span.content
                );
            }
        }
    }

    #[test]
    fn the_corners_of_the_mark_are_left_unpainted() {
        // Painting the backdrop is what leaves a square of the wrong dark behind the mark on a
        // terminal whose background is not the one it was composed for.
        for line in [&mark()[0], &mark()[MARK_ROWS - 1]] {
            for span in [&line.spans[0], &line.spans[MARK_COLS - 1]] {
                assert_eq!(span.content, " ", "the corner is transparent");
                assert_eq!(span.style.bg, None, "and has no background");
            }
        }
    }

    #[test]
    fn a_half_coloured_cell_flips_the_glyph_rather_than_painting_a_backdrop() {
        // The edge of the corona: one half has light in it, the other is background. There is no
        // background colour to draw, so `▄` says it with the foreground half instead.
        let flipped = mark()
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.content == "\u{2584}")
            .collect::<Vec<_>>();
        assert!(!flipped.is_empty(), "the corona's edge flips its glyph");
        for span in flipped {
            assert_eq!(span.style.bg, None, "and paints no backdrop");
            assert!(
                span.style.fg.is_some(),
                "with the half that does have light"
            );
        }
    }

    #[test]
    fn the_middle_of_the_mark_is_the_dark_disc_and_the_edge_is_backdrop() {
        // The disc is the whole point: if the centre is not near-black the mark is a blob.
        let centre = &mark()[MARK_ROWS / 2].spans[MARK_COLS / 2];
        let top = match centre.style.fg {
            Some(Color::Rgb(r, g, b)) => [r, g, b],
            other => panic!("expected an rgb foreground, got {other:?}"),
        };
        assert!(
            top.iter().all(|c| *c < 20),
            "the disc should be near-black, got {top:?}"
        );

        // The corner is no longer painted at all — the backdrop is left to the terminal, which
        // is what keeps the mark from carrying a tile of its own onto every background.
        let corner = &mark()[0].spans[0];
        assert_eq!(corner.content, " ", "the corner draws nothing");
        assert_eq!(corner.style.fg, None);
    }

    #[test]
    fn the_ring_is_the_brightest_thing_in_the_mark() {
        let brightest = mark()
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter_map(|s| match s.style.fg {
                Some(Color::Rgb(r, g, b)) => Some(u16::from(r) + u16::from(g) + u16::from(b)),
                _ => None,
            })
            .max()
            .unwrap();
        // White-hot, near the ring colour 0xFFF7E8 — an amber-only mark is a different logo.
        assert!(brightest > 690, "brightest cell sums to {brightest}");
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

    #[test]
    fn the_mark_is_square_and_inked_in_the_middle() {
        let text = rendered();
        assert_eq!(text.lines().count(), MARK_ROWS);
        for line in text.lines() {
            assert_eq!(
                line.chars().count(),
                MARK_COLS,
                "every row is the full width"
            );
        }
        // The top and bottom rows are the far ends of the corona, which is now transparent; the
        // middle is the ring, and must have ink in it.
        let middle = text.lines().nth(MARK_ROWS / 2).unwrap();
        assert!(
            middle.contains('\u{2580}') || middle.contains('\u{2584}'),
            "the ring's row is drawn: {middle:?}"
        );
    }
}
